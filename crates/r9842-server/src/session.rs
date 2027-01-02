//! One client connection: handshake, requests, resume, cancel and errors.
//!
//! A session owns one tunnel connection and at most one exchange at a time
//! (v3 forbids multiplexing on a single TCP connection). An exchange runs as
//! three cooperating pieces:
//!
//! - the session loop, which keeps reading client frames (`PING`, `CANCEL`,
//!   `RESUME`) while a response streams;
//! - a pump task feeding the upstream body into a
//!   [`BufferState`](crate::buffer::BufferState);
//! - a writer task turning that buffer into `RESPONSE_CHUNK` frames.
//!
//! When the client disconnects and the response was retained, the pump is
//! detached and registered with [`PumpRegistry`](crate::PumpRegistry) so a
//! later `RESUME` can continue it (`docs/wire-v3.md` §5). Otherwise everything
//! is aborted at once.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_wire::{
    AuthMode, Cancel, DecodeError, DecodePayload, DeltaMiss, EncodePayload, ErrorCode, ErrorFrame,
    Feature, Frame, FrameType, Headers, Hello, HelloAck, PROTOCOL_VERSION, Ping, Pong, Request,
    RequestEncoding, RequestFlags, ResponseChunk, ResponseEncoding, ResponseEnd, ResponseFlags,
    ResponseHead, Resume, ResumeFlags, ResumeInfo, ResumeInfoFlags,
};
use tokio::task::JoinHandle;

use crate::Dictionary;
use crate::PumpRegistry;
use crate::UpstreamSet;
use crate::buffer::{BufferState, Cursor, Retained, Store, next_slice, next_spilled_slice};
use crate::downlink::{self, Downlink};
use crate::error::WireError;
use crate::framing::{
    BoxedStream, FrameReader, ReadFrameError, SharedWriter, WriteFrameError, split_stream,
};
use crate::options::ServerOptions;
use crate::replay::{LiveState, ReplayReject, judge};
use crate::stats::{RequestRecord, Stats};
use crate::upstream::{self, UpstreamRequest, UpstreamSettings};
use crate::wirecodes;

/// Bytes per `RESPONSE_CHUNK` write.
///
/// Large enough that frame overhead is negligible, small enough that the
/// session stays responsive to a `CANCEL` while a body streams.
const MAX_CHUNK_DATA: usize = 32 * 1024;

/// Upper bound on one `ERROR.message`, cut on a character boundary.
const MAX_ERROR_MESSAGE: usize = 512;

/// Deadline for a single frame write before the peer is treated as gone.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Smallest zstd window log accepted when decoding a request body.
///
/// The declared window is a **per-level encoder parameter**, not a function of
/// the input size: `zstd` reads it from a table keyed by compression level and
/// only grows it when it would not cover the data. Level 19 against a dictionary
/// of 256 KiB or more reaches 23 regardless of how small the body is — measured
/// as a 314-byte payload for a 48 KiB delta.
///
/// It therefore cannot be derived from `max_request_bytes` alone. With
/// `max_request_bytes = 64 KiB` the output-derived log is 16, and a cap pinned
/// there rejects every delta whose encoder chose log 17 or more — the decoder
/// refuses a frame this project's own encoder produced.
///
/// Only a limit that computes a log *below* the floor makes this constant
/// observable: at the 32 MiB default `needed_log` is 25, so the floor never
/// binds and the `delta` tests run above it. The value is pinned from **both**
/// sides by `tests/decode_limits.rs`:
///
/// - below, by `a_delta_declaring_window_log_23_survives_a_small_max_request_bytes`
///   (64 KiB limit, a frame declaring exactly 23): lowering the floor makes the
///   server reject a frame its own encoder produced;
/// - above, by `a_frame_declaring_an_absurd_window_is_rejected_before_allocating`.
///   Raising this to 27 makes it equal [`MAX_REQUEST_WINDOW_LOG`], so
///   `clamp(16, 27, 27)` no longer tightens a 64 KiB limit and the forged 2^27
///   frame stops being a window violation at all — the test then sees the
///   plaintext-size error instead and fails.
///
/// 23 is the tightest value that still accepts everything a conforming peer of
/// ours sends, and it is 16× tighter than the protocol maximum: the worst-case
/// window reservation drops from 128 MiB to 8 MiB.
const MIN_REQUEST_WINDOW_LOG: u32 = 23;

/// Largest zstd window log `docs/wire-v3.md` §9 allows (2^27 = 128 MiB).
const MAX_REQUEST_WINDOW_LOG: u32 = 27;

/// Why the session loop ended; reported for observability only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServeOutcome {
    /// The client closed the connection or the socket failed.
    pub(crate) peer_closed: bool,
    /// A connection-level `ERROR` was sent and the session stopped.
    pub(crate) protocol_error: bool,
}

/// The exchange currently owned by the session.
struct Active {
    /// Client request id naming this stream.
    request_id: u64,
    /// Logical request identity, used to match `RESUME`.
    idem_key: [u8; 32],
    /// Retained response bytes.
    buffer: Arc<BufferState>,
    /// Task pumping the upstream, absent when replaying an already-finished
    /// or orphaned buffer.
    pump: Option<JoinHandle<()>>,
    /// Task writing response frames.
    writer: JoinHandle<()>,
    /// Whether the response is retained for `RESUME`.
    retained: bool,
    /// Asks the writer to stop after the frame it is currently writing.
    ///
    /// Never abort a writer mid-frame: that could leave half a frame on the
    /// wire and corrupt every later frame. The flag is checked between
    /// frames, where the shared writer mutex is free.
    stop: Arc<AtomicBool>,
}

impl Active {
    /// Whether the writer task no longer touches this connection.
    fn writer_finished(&self) -> bool {
        self.writer.is_finished()
    }

    /// Stops the writer at a frame boundary and cancels the upstream.
    ///
    /// An interrupted response is never reusable: the entry is dropped and the
    /// buffer is marked cancelled, so a later `RESUME` answers `DELTA_MISS`
    /// instead of replaying a truncated body (`docs/wire-v3.md` §4.9/§6).
    /// Only a completed, retained response survives a cancel.
    fn abort(&mut self, store: &Store) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
        let done = self.buffer.lock().done;
        if !done || !self.retained {
            self.buffer.cancel();
            store.remove(&self.idem_key);
        }
    }
}

/// One tunnel connection handler.
pub(crate) struct Connection {
    reader: FrameReader,
    writer: Arc<SharedWriter>,
    options: Arc<ServerOptions>,
    store: Arc<Store>,
    upstream: Arc<UpstreamSet>,
    pumps: Arc<PumpRegistry>,
    /// Delta bases. `None` disables the delta layer: every dcz2 request is
    /// answered with `DELTA_MISS`.
    dictionary: Option<Arc<Dictionary>>,
    /// Per-request log and counters.
    stats: Arc<Stats>,
    /// Disk idempotency region. `None` when the deployment has no idem dir,
    /// in which case retention stays memory-only.
    idem: Option<Arc<crate::idem::IdemStore>>,
    /// Transport label recorded in the request log (`tcp` or `quic`).
    transport: &'static str,
    active: Option<Active>,
    /// Set when the peer must not be written to again.
    peer_gone: bool,
    /// Features actually agreed in `HELLO_ACK` (the intersection).
    ///
    /// Distinct from `options.features`, which is what this deployment *offers*.
    /// A plugin must gate on the negotiated set, not the offered one: serving a
    /// client from a cache it never asked for is invisible to it.
    negotiated: Feature,
}

impl Connection {
    /// Runs one connection until the peer leaves or a fatal error occurs.
    ///
    /// Takes the shared server state rather than seven separate handles, so the
    /// TCP and QUIC accept paths construct a session the same way. `transport`
    /// is only used for the request log.
    pub(crate) async fn serve(
        stream: BoxedStream,
        state: Arc<crate::ServerState>,
        transport: &'static str,
    ) -> ServeOutcome {
        let (reader, writer) = split_stream(stream, state.options.decode_limits(), WRITE_TIMEOUT);
        let mut connection = Self {
            reader,
            writer,
            options: Arc::clone(&state.options),
            store: Arc::clone(&state.store),
            upstream: Arc::clone(&state.upstream),
            pumps: Arc::clone(&state.pumps),
            dictionary: state.dictionary.clone(),
            stats: Arc::clone(&state.stats),
            idem: state.idem.clone(),
            transport,
            active: None,
            peer_gone: false,
            negotiated: Feature::NONE,
        };
        connection.run().await
    }

    /// Reads one frame under the server's idle deadline.
    ///
    /// Every server-side wait for a client frame is bounded by `idle_timeout`
    /// (`docs/wire-v3.md` §9), including the handshake and the quiet waits
    /// while an upstream response streams. Without this a peer that vanished
    /// without closing its socket held its `max_conns` permit forever and the
    /// server refused every new connection before TLS.
    async fn read_frame_idle(&mut self) -> Result<Frame, ReadFrameError> {
        loop {
            let writes_before = self.writer.write_seq();
            match self.reader.read_frame_idle(self.options.idle_timeout).await {
                Ok(frame) => return Ok(frame),
                // Outbound response frames count as activity: a long stream
                // may run for minutes without the client sending anything.
                Err(ReadFrameError::Idle) if self.writer.write_seq() != writes_before => {}
                Err(error) => return Err(error),
            }
        }
    }

    async fn run(&mut self) -> ServeOutcome {
        let mut outcome = ServeOutcome::default();

        match self.handshake().await {
            HandshakeResult::Ok => {}
            HandshakeResult::Refused => {
                outcome.protocol_error = true;
                return outcome;
            }
            HandshakeResult::PeerGone => {
                outcome.peer_closed = true;
                return outcome;
            }
        }

        loop {
            let frame = match self.read_frame_idle().await {
                Ok(frame) => frame,
                Err(error) => {
                    outcome.peer_closed = error.is_peer_gone();
                    if !outcome.peer_closed {
                        // A frame over the negotiated limit is `1006`, not a
                        // generic bad frame; the codec reports it as a payload
                        // length error.
                        let code = match &error {
                            ReadFrameError::Decode(DecodeError::PayloadTooLarge { .. })
                            | ReadFrameError::TooLarge => wirecodes::FRAME_TOO_LARGE,
                            _ => wirecodes::BAD_FRAME,
                        };
                        self.send_error(0, code, &error.to_string()).await;
                        outcome.protocol_error = true;
                    }
                    break;
                }
            };

            if self.handle_frame(frame).await == FrameAction::Stop {
                outcome.protocol_error = true;
                break;
            }
        }

        self.finish();
        outcome
    }

    /// Releases the exchange when the connection ends.
    ///
    /// A retained, still-running response keeps pumping: the client may resume
    /// it on a new connection within the TTL.
    fn finish(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        active.stop.store(true, Ordering::SeqCst);
        let done = active.buffer.lock().done;
        match active.pump.take() {
            Some(pump) if active.retained && !done => {
                // Ownership moves to the server so shutdown can still abort it.
                self.pumps.track(pump);
            }
            Some(pump) => pump.abort(),
            None => {}
        }
        if !active.retained {
            active.buffer.cancel();
            self.store.remove(&active.idem_key);
        }
    }

    /// Rebuilds a retained entry from the disk idempotency region.
    ///
    /// Called when a `RESUME` misses in memory — the usual case after a restart.
    /// The body is **not read**: only a descriptor is opened, and the writer
    /// `pread`s it at the requested offset. Reading it into a `Vec` and pushing
    /// it back into a `BufferState` was the other half of the memory hole this
    /// change closes — a 16 MiB restart-resume cost 16 MiB of RSS, retained for
    /// the whole TTL, with a comment calling it "cheap".
    ///
    /// Returns the buffer and its retention handle so the caller can serve the
    /// resume and track the deadline. The entry is **not** inserted into the
    /// in-flight [`Store`]: that index bounds responses still being produced,
    /// and this body is already complete and charged to the region's own
    /// budget. Keeping it there would double-count the disk and, worse, invite
    /// a later edit to put the bytes back in RAM.
    fn rehydrate_from_disk(&self, idem_key: &[u8; 32]) -> Option<Arc<Retained>> {
        let store = self.idem.as_ref()?;
        let (meta, spill) = store.open_body(idem_key)?;
        let buffer = Arc::new(BufferState::spilled(Arc::new(spill)));
        let mut headers = Headers::new();
        for (name, value) in &meta.headers {
            headers.push(name, value);
        }
        buffer.set_head(meta.status, headers);
        // The persisted body was complete by construction; publishing its
        // length is what lets the writer read it (and a resume position below
        // it) without a separate "is this complete?" flag.
        buffer.publish_spilled(meta.body_len);
        buffer.finish();
        Some(Arc::new(Retained::new(buffer, self.options.resume_ttl)))
    }

    /// Reads `HELLO`, validates it and answers `HELLO_ACK`.
    async fn handshake(&mut self) -> HandshakeResult {
        let frame = match self.read_frame_idle().await {
            Ok(frame) => frame,
            Err(error) => {
                if error.is_peer_gone() {
                    return HandshakeResult::PeerGone;
                }
                self.send_error(0, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
                return HandshakeResult::Refused;
            }
        };

        if frame.frame_type != FrameType::Hello {
            self.send_error(
                0,
                wirecodes::BAD_FRAME,
                &format!("expected HELLO, got {}", frame.frame_type),
            )
            .await;
            return HandshakeResult::Refused;
        }

        let hello = match Hello::from_frame(&frame) {
            Ok(hello) => hello,
            Err(error) => {
                let code = match &error {
                    DecodeError::UnsupportedProtocolVersion(_) => wirecodes::BAD_VERSION,
                    other => crate::error::decode_error(other).code,
                };
                self.send_error(0, code, &error.to_string()).await;
                return HandshakeResult::Refused;
            }
        };

        // `Hello` decoding rejects other versions already; the explicit check
        // keeps the requirement visible and independent of the codec.
        if hello.protocol_version != PROTOCOL_VERSION {
            self.send_error(0, wirecodes::BAD_VERSION, "protocol_version must be 3")
                .await;
            return HandshakeResult::Refused;
        }

        let negotiated = self.options.features.intersection(hello.features);
        let ack = HelloAck {
            protocol_version: PROTOCOL_VERSION,
            features: negotiated,
            max_frame: self.options.max_frame,
            max_request_bytes: self.options.max_request_bytes,
            resume_ttl_secs: self.options.resume_ttl_secs(),
            auth_mode: AuthMode::Anonymous,
            server: self.options.server_name.clone(),
        };
        match ack.to_frame() {
            Ok(frame) => {
                if self.write(&frame).await.is_err() {
                    return HandshakeResult::PeerGone;
                }
                self.negotiated = negotiated;
                HandshakeResult::Ok
            }
            Err(error) => {
                self.send_error(0, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
                HandshakeResult::Refused
            }
        }
    }

    async fn handle_frame(&mut self, frame: Frame) -> FrameAction {
        match frame.frame_type {
            FrameType::Request => self.on_request(frame).await,
            FrameType::Resume => self.on_resume(frame).await,
            FrameType::Cancel => self.on_cancel(frame).await,
            FrameType::Ping => self.on_ping(frame).await,
            FrameType::Error => {
                // A client `ERROR` ends the connection; nothing is echoed.
                FrameAction::Stop
            }
            FrameType::Hello => {
                self.send_error(0, wirecodes::BAD_FRAME, "second HELLO on one connection")
                    .await;
                FrameAction::Stop
            }
            other => {
                self.send_error(
                    0,
                    wirecodes::BAD_FRAME,
                    &format!("{other} is not valid in the client-to-server direction"),
                )
                .await;
                FrameAction::Stop
            }
        }
    }

    async fn on_request(&mut self, frame: Frame) -> FrameAction {
        let started = Instant::now();
        let request = match Request::from_frame_with_limits(&frame, &self.options.decode_limits()) {
            Ok(request) => request,
            Err(error) => return self.reject_request(&frame, &error).await,
        };

        // The previous exchange freed the connection once its writer stopped.
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.writer_finished())
        {
            self.release_finished();
        }

        if self.active.is_some() {
            self.send_error(
                request.request_id,
                wirecodes::SESSION_BUSY,
                "a request is already in flight on this connection",
            )
            .await;
            return FrameAction::Continue;
        }

        if let Err(wire) = self.validate_request(&request) {
            self.send_error(request.request_id, wire.code, &wire.message)
                .await;
            return FrameAction::Continue;
        }

        // Delta uplink. The client compressed this body against a base it sent
        // earlier and put that base's BLAKE3 in `base_id`. Decoding needs the
        // *exact* same plaintext; `decode_dcz2` then verifies the SHA-256 in
        // the dcz2 header against it, so a wrong base is rejected rather than
        // silently producing garbage.
        //
        // A missing base is a normal protocol event, not an error:
        // `DELTA_MISS` tells the client to resend in full. That covers a fresh
        // server, an evicted entry, and a client that never sent this body.
        let plaintext = if request.encoding == RequestEncoding::Dcz2 {
            let Some(dictionary) = self.dictionary.as_ref().cloned() else {
                // Delta disabled by configuration.
                return self.send_delta_miss(request.request_id).await;
            };
            let base_id = r9842_codec::BaseId::from_array(request.base_id);
            let payload = request.body.clone();
            // `get` reads the body off disk and the dcz2 decode inflates it;
            // both are CPU/IO work, so they run on the blocking pool rather
            // than on an async worker (invariant I1). `get` takes and releases
            // its own lock, so the dictionary mutex is never held across the
            // inflate.
            //
            // The decode is bounded by `max_request_bytes` — the same value
            // `HELLO_ACK` advertised — and stops inflating as soon as the
            // output would exceed it, so a high-ratio payload cannot make the
            // server allocate first and measure afterwards.
            let limits = request_decode_limits(&self.options);
            let decoded = tokio::task::spawn_blocking(move || {
                let Some(base) = dictionary.get(&base_id) else {
                    return Ok(None);
                };
                match r9842_codec::decode_dcz2_with_limits(&payload, &base, &limits) {
                    Ok(plaintext) => Ok(Some(plaintext)),
                    // A wrong or stale base is a normal protocol event. The
                    // codec reports it before touching the zstd stream, so
                    // `Err` here means the base resolved but is not the one
                    // the client compressed against.
                    Err(error) if !is_limit_violation(&error) => Ok(None),
                    Err(error) => Err(decode_limit_error(&error)),
                }
            })
            .await;
            match decoded {
                Ok(Ok(Some(plaintext))) => Bytes::from(plaintext),
                Ok(Ok(None)) => return self.send_delta_miss(request.request_id).await,
                Ok(Err(wire)) => {
                    self.send_error(request.request_id, wire.code, &wire.message)
                        .await;
                    return FrameAction::Continue;
                }
                // The blocking task panicked or was cancelled; treat it as a
                // miss so the client resends in full.
                Err(_) => return self.send_delta_miss(request.request_id).await,
            }
        } else {
            let limits = request_decode_limits(&self.options);
            match decode_body(&request, &limits) {
                Ok(body) => body,
                Err(wire) => {
                    self.send_error(request.request_id, wire.code, &wire.message)
                        .await;
                    return FrameAction::Continue;
                }
            }
        };
        // Defence in depth: the decoders above already cap the output, but the
        // `Identity` arm never reaches a decoder — its body arrives already
        // plaintext and only the frame limit guards it — so the plaintext is
        // measured here as well rather than trusting the encoding.
        if plaintext.len() as u64 > self.options.max_request_bytes {
            self.send_error(
                request.request_id,
                wirecodes::FRAME_TOO_LARGE,
                &format!(
                    "request body exceeds max_request_bytes of {} bytes",
                    self.options.max_request_bytes
                ),
            )
            .await;
            return FrameAction::Continue;
        }

        let method = match request.method.parse::<hyper::Method>() {
            Ok(method) => method,
            Err(_) => {
                self.send_error(
                    request.request_id,
                    wirecodes::INVALID_REQUEST,
                    "method is not an HTTP method token",
                )
                .await;
                return FrameAction::Continue;
            }
        };

        // ---- Idempotent replay (the plugin) ----
        //
        // Placed **before** the buffer and retention are constructed: a replay
        // is a read of an existing entry, so allocating a fresh buffer and a
        // fresh spool file for it would be pure waste — and would leave an
        // empty `.part` behind for every replayed request.
        //
        // Gated on all three of: the feature is negotiated for this
        // connection, the client set the per-request flag, and a usable entry
        // exists. Any of the three missing is a normal upstream call.
        if self.replay_enabled() && request.flags.contains(RequestFlags::IDEMPOTENT_REPLAY) {
            match self.try_replay(&request, plaintext.len(), started).await {
                ReplayOutcome::Replayed => return FrameAction::Continue,
                ReplayOutcome::Proceed => {}
                ReplayOutcome::Continue => return FrameAction::Continue,
                ReplayOutcome::Stop => return FrameAction::Stop,
            }
        }

        // Retention decides the buffer's lifetime policy, so it must be known
        // before the buffer exists.
        //
        // A retained response is immutable once written, so with a disk region
        // its body is spooled as the pump produces it and read back with
        // `pread`. That keeps the resident cost at the index instead of the
        // body — the maintainer's rule, "持久化后，后续就是流式读取而已". Without a
        // region there is nothing to spool to, so retention falls back to
        // keeping chunks in RAM, bounded by the clamped budget.
        //
        // A non-retained response is a pure stream: nothing will ever ask for
        // an earlier byte, so the writer releases chunks as it sends them and
        // the resident set stays at one chunk, not the whole body.
        //
        // Retention is also required for replay, and that coupling is
        // deliberate rather than incidental: a response can only be replayed
        // if its body was kept, and the only mechanism that keeps one is
        // retention. The two flags are therefore **implications**, not
        // independent options —
        //
        //   RESUME_ENABLED      → retain (whether or not replay is asked for)
        //   IDEMPOTENT_REPLAY   → retain (a replayable response must be kept)
        //
        // A client asking only for replay still pays the retention cost, which
        // is the honest accounting: it is asking the server to hold a body on
        // its behalf. The alternative — replay without retention — could only
        // "work" for a response the server happened to keep for someone else,
        // i.e. it would be a silent no-op that looked like a feature.
        //
        // Note the `RESUME` bit is **not** required for the replay arm: a
        // deployment may offer replay without offering resumption (both are
        // separate bits), and replay still needs a retained body.
        let wants_replay =
            self.replay_enabled() && request.flags.contains(RequestFlags::IDEMPOTENT_REPLAY);
        let resume_retains = self.options.features.contains(Feature::RESUME)
            && request.flags.contains(RequestFlags::RESUME_ENABLED);
        let retains = resume_retains || wants_replay;
        // A retention handle exists for **every** retained response, with or
        // without a disk region. It is what routes each chunk and keeps the
        // store's byte accounting current as the body grows; constructing it
        // only when a region exists left the memory-only path appending
        // straight into the buffer, so `used_bytes` stayed zero and the RAM
        // ceiling never evicted anything.
        let retention = if retains {
            Some(Arc::new(crate::spill::Retain::new(
                Arc::clone(&self.store),
                self.idem.clone(),
                request.idem_key,
            )))
        } else {
            None
        };
        // Spooling can fail (a full disk, a bad directory); then the handle
        // exists but has no file, and the body stays in RAM. `spill()` is the
        // single source of truth for which mode this response is in.
        let spilled = retention.as_ref().and_then(|retain| retain.spill());
        let buffer = Arc::new(match (&retention, spilled) {
            (_, Some(spill)) => BufferState::spilled(Arc::clone(&spill)),
            _ if retains => BufferState::new(),
            _ => BufferState::streaming(),
        });
        if retains {
            let retained = Arc::new(Retained::new(Arc::clone(&buffer), self.options.resume_ttl));
            self.store.insert(request.idem_key, retained);
        } else {
            self.store.remove(&request.idem_key);
        }

        // Capture the plaintext length before `plaintext` is moved into the
        // upstream request; the log line needs it.
        let plaintext_len = plaintext.len();

        // Retain this plaintext as a future delta base.
        //
        // Detached on purpose: the dictionary write must not extend the
        // request. Dropping the `JoinHandle` does not cancel the blocking
        // task; it finishes on the blocking pool, never on an async worker.
        // `insert` is idempotent (content addressing), so the request that
        // just used this body as its base writes nothing new.
        //
        // `Bytes::clone` is a refcount bump, not a copy: `plaintext.to_vec()`
        // here duplicated the whole body at the exact moment the request
        // completed, which measured +31 MB for a 31 MiB request — a doubling
        // of the largest single allocation the process makes. The upstream
        // request and the blocking write now share one buffer.
        if let Some(dictionary) = self.dictionary.as_ref().cloned() {
            let body = plaintext.clone();
            drop(tokio::task::spawn_blocking(move || {
                dictionary.insert(&body)
            }));
        }

        let upstream_request = UpstreamRequest {
            method,
            path: request.path.clone(),
            headers: filter_request_headers(&request.headers),
            body: plaintext,
        };
        let settings = UpstreamSettings {
            connect_timeout: self.options.upstream_connect_timeout,
            head_timeout: self.options.head_timeout_for(plaintext_len as u64),
        };

        // Wait for the upstream head while staying responsive to client
        // frames. The upstream handle is cloned so the exchange future does
        // not borrow `self`, which lets the loop call `&mut self` methods.
        // Everything that borrows `buffer` lives inside this block, so the
        // buffer can be moved into `Active` afterwards.
        let upstream = Arc::clone(&self.upstream);
        let request_id = request.request_id;
        let idem_key = request.idem_key;
        let response = {
            let exchange = upstream::execute(&upstream, upstream_request, settings, &buffer);
            tokio::pin!(exchange);
            loop {
                tokio::select! {
                    result = &mut exchange => {
                        break match result {
                            Ok(response) => Some(response),
                            Err(failure) => {
                                self.store.remove(&idem_key);
                                self.send_error(request_id, failure.code(), &failure.message()).await;
                                None
                            }
                        };
                    }
                    frame = self.read_frame_idle() => {
                        let frame = match frame {
                            Ok(frame) => frame,
                            Err(error) => {
                                self.store.remove(&idem_key);
                                self.peer_gone = error.is_peer_gone();
                                return FrameAction::Stop;
                            }
                        };
                        match frame.frame_type {
                            FrameType::Ping => {
                                if self.on_ping(frame).await == FrameAction::Stop {
                                    self.store.remove(&idem_key);
                                    return FrameAction::Stop;
                                }
                            }
                            FrameType::Cancel => {
                                match Cancel::from_frame(&frame) {
                                    Ok(cancel)
                                        if cancel.request_id == request_id
                                            || cancel.request_id == 0 =>
                                    {
                                        // Dropping the pinned exchange aborts
                                        // the dial and closes any upstream
                                        // socket already open.
                                        self.store.remove(&idem_key);
                                        break None;
                                    }
                                    _ => {
                                        self.send_error(
                                            0,
                                            wirecodes::BAD_FRAME,
                                            "CANCEL does not name the in-flight request",
                                        ).await;
                                        self.store.remove(&idem_key);
                                        return FrameAction::Stop;
                                    }
                                }
                            }
                            FrameType::Request | FrameType::Resume => {
                                self.send_error(
                                    0,
                                    wirecodes::SESSION_BUSY,
                                    "a request head is still pending on this connection",
                                ).await;
                            }
                            other => {
                                self.send_error(
                                    0,
                                    wirecodes::BAD_FRAME,
                                    &format!("{other} is not valid while a request is pending"),
                                ).await;
                                self.store.remove(&idem_key);
                                return FrameAction::Stop;
                            }
                        }
                    }
                }
            }
        };
        let Some(response) = response else {
            return FrameAction::Continue;
        };

        // Record the exchange now that the status is known. `down_raw` is the
        // bytes produced so far; the pump keeps appending afterwards, so this
        // is a lower bound for a streamed body — the same way the Go server
        // logs the head-time figure and lets `server-stats.json` carry the
        // totals.
        let record = RequestRecord {
            method: request.method.clone(),
            path: request.path.clone(),
            status: response.status,
            enc: match request.encoding {
                RequestEncoding::Dcz2 => "dcz2",
                RequestEncoding::Zstd => "zstd",
                _ => "identity",
            },
            base_hit: request.encoding == RequestEncoding::Dcz2,
            up_raw: plaintext_len as u64,
            up_wire: request.body.len() as u64,
            down_raw: 0,
            down_wire: 0,
            ms_total: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            ms_upstream: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            transport: self.transport,
            err: String::new(),
            replay: false,
            replay_reject: None,
            not_a_request: false,
            replay_saved_bytes: 0,
        };

        // Both are needed for the head, which is written *after* the encoding
        // decision below, so they are captured before `response` is moved into
        // the pump task.
        let status = response.status;
        let headers = response.headers.clone();

        // The pump owns the retention handle: it decides where each chunk goes
        // and commits the finished body. A response with no region retains in
        // memory, which is the behaviour before the spool existed.
        //
        // Started **before** the head is written when compression is on the
        // table: the encoding decision is made from the produced plaintext
        // (`DOWNLINK_ZSTD`'s `MIN_USEFUL` gate), so the body must be able to
        // arrive while the head waits. Without compression the head goes out
        // immediately and the pump start is only a task-spawn order detail.
        let pump = tokio::spawn(response.pump(
            Arc::clone(&buffer),
            self.options.upstream_idle_timeout,
            retention,
        ));

        // The downlink encoding decision.
        //
        // Both gates are required: the deployment offers `DOWNLINK_ZSTD` (via
        // `HELLO_ACK`) *and* the client set `ACCEPT_DOWN_ZSTD` on this request.
        // The per-request flag is what makes a client able to decline a
        // compressed body even on a connection that negotiated the feature.
        let wants_downlink_zstd = self.negotiated.contains(Feature::DOWNLINK_ZSTD)
            && request.flags.contains(RequestFlags::ACCEPT_DOWN_ZSTD);
        let encoder = if wants_downlink_zstd {
            // Wait at most one flush period for the body to prove it is worth
            // compressing; a small or slow-starting response falls back to
            // identity, which is also what keeps the head honest — an encoding
            // declared once cannot be taken back.
            if downlink::decide(&buffer, 0, downlink::DEFAULT_FLUSH_IDLE).await {
                // A zstd context that cannot be created is not a request
                // failure: the response goes out as identity, which every
                // client can read. Declaring `Zstd` and then failing would
                // turn a local resource problem into a broken response.
                Downlink::new().ok()
            } else {
                None
            }
        } else {
            None
        };

        let encoding = if encoder.is_some() {
            ResponseEncoding::Zstd
        } else {
            ResponseEncoding::Identity
        };
        let head = ResponseHead {
            request_id: request.request_id,
            status,
            flags: ResponseFlags::NONE,
            encoding,
            body_len: -1,
            headers,
        };
        let frame = match head.to_frame() {
            Ok(frame) => frame,
            Err(error) => {
                self.store.remove(&request.idem_key);
                self.send_error(request.request_id, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
                return FrameAction::Continue;
            }
        };
        if self.write(&frame).await.is_err() {
            self.store.remove(&request.idem_key);
            return FrameAction::Stop;
        }

        let retained_entry = self.store.get_live(&request.idem_key, Instant::now());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = tokio::spawn(stream_frames(FrameSink {
            buffer: Arc::clone(&buffer),
            writer: Arc::clone(&self.writer),
            request_id: request.request_id,
            ticker: RetainTicker {
                retained: retained_entry,
                ttl: self.options.resume_ttl,
            },
            cursor: Cursor::default(),
            stop: Arc::clone(&stop),
            encoder,
            stats: Arc::clone(&self.stats),
            record,
        }));

        let buffer = buffer;
        self.active = Some(Active {
            request_id: request.request_id,
            idem_key: request.idem_key,
            buffer,
            pump: Some(pump),
            writer,
            retained: retains,
            stop,
        });
        FrameAction::Continue
    }

    /// Whether the idempotent-replay plugin is active on this connection.
    ///
    /// Two gates, both required: the deployment advertises the feature and the
    /// client negotiated it. A client that never asked for replay must not have
    /// its responses silently served from a cache — it asked for a fresh
    /// upstream call and would have no way to tell the difference.
    fn replay_enabled(&self) -> bool {
        self.options.features.contains(Feature::IDEMPOTENT_REPLAY)
            && self.negotiated.contains(Feature::IDEMPOTENT_REPLAY)
    }

    /// Serves a repeated request from the idempotency region, or steps aside.
    ///
    /// A `Proceed` result is the common case and is not an error: no entry, or
    /// one that the criteria refuse. The refusal is recorded so the counters
    /// can explain a low hit rate, then the request continues down the normal
    /// upstream path.
    async fn try_replay(
        &mut self,
        request: &Request,
        plaintext_len: usize,
        started: Instant,
    ) -> ReplayOutcome {
        // Memory first (an entry this process is still producing or finished),
        // then the disk region (the blue-green / restart case). This is the
        // same lookup order `on_resume` uses, for the same reason.
        let Some(retained) = self.live_entry_or_disk(&request.idem_key) else {
            return ReplayOutcome::Proceed;
        };
        let (status, headers, total, done, canceled, failed) = {
            let inner = retained.buffer.lock();
            (
                inner.status,
                inner.headers.clone(),
                inner.total,
                inner.done,
                inner.canceled,
                inner.error.is_some(),
            )
        };

        // An entry still being produced is *attachable*, not replayable: the
        // caller would get the first half now and the rest as it arrives, which
        // is exactly what `RESUME` is for. Idempotent replay answers a
        // **completed** response, so an unfinished one is a miss rather than a
        // rejection — nothing is wrong with it, it is just early.
        if !done {
            return ReplayOutcome::Proceed;
        }

        let Some(status) = status else {
            // No head is a rejection, not a miss: the entry exists and is
            // complete but describes nothing. Treat as non-2xx (status 0).
            self.record_replay_reject(request, started, ReplayReject::NonSuccess(0));
            // Drop it so the next identical request does not re-read it.
            self.store.remove(&request.idem_key);
            if let Some(idem) = self.idem.as_ref() {
                idem.remove(&request.idem_key);
            }
            return ReplayOutcome::Proceed;
        };

        // The criteria. `Meta` is what a restart would have to rely on, so the
        // judge takes it rather than the live buffer's fields: an entry that
        // passes here also passes after a blue-green handover.
        let meta = crate::Meta {
            idem_key: crate::idem::hex(&request.idem_key),
            status,
            headers: headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect(),
            body_len: total,
            final_: done,
            created_at: 0,
        };
        let live = LiveState {
            canceled,
            upstream_error: failed,
        };
        if let Err(reason) = judge(&meta, live) {
            self.record_replay_reject(request, started, reason);
            // Rejected entries are **removed**, not merely flagged. Go only
            // sets `uncacheable` (spool.go:871) and leaves the body to occupy
            // the region until LRU eviction; repeating that here would keep
            // paying the read cost of a body that can never be served.
            self.store.remove(&request.idem_key);
            if let Some(idem) = self.idem.as_ref() {
                idem.remove(&request.idem_key);
            }
            return ReplayOutcome::Proceed;
        }

        self.serve_replay(request, retained, plaintext_len, status, total, started)
            .await
    }

    /// Looks up a retained entry in memory, then on disk.
    ///
    /// A disk hit is **not** inserted into the in-flight store: its bytes are
    /// already committed and charged to the region's budget, and putting it
    /// back would double-count and invite the bytes back into RAM.
    fn live_entry_or_disk(&self, idem_key: &[u8; 32]) -> Option<Arc<Retained>> {
        if let Some(retained) = self.store.get_live(idem_key, Instant::now()) {
            return Some(retained);
        }
        self.rehydrate_from_disk(idem_key)
    }

    /// Writes a judged-good stored response to the client.
    ///
    /// Structurally this is the `RESUME` writer with `from = 0`: the same
    /// `RESPONSE_HEAD` → `RESPONSE_CHUNK`* → `RESPONSE_END` sequence, so a
    /// client that can decode one can decode the other. Two things differ: the
    /// head declares [`ResponseEncoding::Replay`], and the record it leaves
    /// behind (`enc: "replay"`, `replay: true`) makes the plugin's work
    /// visible.
    ///
    /// `Replay` is honest about the bytes: the retained body is plaintext by
    /// design (`idem.rs`), and this writer emits it verbatim through
    /// [`stream_frames`], so the client decodes it exactly like identity. The
    /// only thing `Replay` adds is provenance — the upstream was not
    /// contacted (see the `Replay` variant's doc for when that stops being
    /// expressible in one byte).
    async fn serve_replay(
        &mut self,
        request: &Request,
        retained: Arc<Retained>,
        plaintext_len: usize,
        status: u16,
        total: u64,
        started: Instant,
    ) -> ReplayOutcome {
        let state = Arc::clone(&retained.buffer);
        let spilled = state.spill();
        let headers = state.lock().headers.clone();

        // ---- Replay **and** downlink zstd: the case one byte cannot express ----
        //
        // The stored body is plaintext (`idem.rs`), so the only way to compress
        // it is to wrap it on the way out — which is what `stream_frames` does
        // for every response. That leaves the head with two facts to declare
        // (origin = replay, decode = zstd) and one field, and `Replay = 2` is
        // defined as "plaintext, served from the region".
        //
        // The decision here is: **never compress a replay**, and declare
        // `Replay`. The reasoning, in order of weight:
        //
        // 1. `Replay`'s doc and `docs/wire-v3.md` §4.4 both state the break
        //    condition explicitly, and it is met exactly here: the client
        //    would be asked to decode a zstd stream AND told the bytes came
        //    from a region that stores plaintext. Declaring `Zstd` instead
        //    would be honest about the decode but would silently erase the
        //    provenance the byte exists for, and the GUI counts replays from
        //    that string (`pipeline::encoding_name`) — a replay that suddenly
        //    reads as `zstd` is an observability regression in the one place
        //    replay is visible at all.
        // 2. Replay is 0.19% of traffic (maintainer's figure, issue #16). Compressing
        //    it buys a rounding error of bandwidth and costs a protocol
        //    decision, which the maintainer explicitly reserved for themselves.
        // 3. The alternative is not "compress then lie": it is a head flag
        //    (`RESPONSE_HEAD.flags` carries the provenance bit, `encoding`
        //    answers only "how do I decode"), which is a wire change. That is
        //    the maintainer's call, not this change's.
        //
        // So `encoder: None` here is deliberate, not an oversight: this is the
        // one response path whose encoding is pinned to plaintext. A future
        // change that adds compressed replay must move provenance to a flags
        // bit first; the assertion in `docs/wire-v3.md` §4.4 and the `Replay`
        // variant doc both say so.
        let head = ResponseHead {
            request_id: request.request_id,
            status,
            flags: ResponseFlags::NONE,
            // Not `Identity`: a client that sees this must be able to tell a
            // replay from a fresh upstream call. The chunk payloads are the
            // stored plaintext, unchanged (see the method doc), so the decode
            // path stays the identity one.
            encoding: ResponseEncoding::Replay,
            // `-1` (length unknown) like every other response this server
            // emits, including the normal upstream path and the Go server
            // (`main.go:537`). The real total is carried by `RESPONSE_END`.
            // Sending the known length here would be a second convention for
            // the same field, and the client's reader is written for the
            // streaming one.
            body_len: -1,
            headers,
        };
        let frame = match head.to_frame() {
            Ok(frame) => frame,
            Err(error) => {
                self.send_error(request.request_id, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
                return ReplayOutcome::Continue;
            }
        };
        if self.write(&frame).await.is_err() {
            return ReplayOutcome::Stop;
        }

        // A replayed body is already counted: the request that produced it
        // recorded the upstream bytes. Recording `up_raw`/`down_raw` again
        // would double-count the traffic, so only the replay facts are kept —
        // the same rule `on_resume` follows.
        let record = RequestRecord {
            method: request.method.clone(),
            path: request.path.clone(),
            status,
            enc: "replay",
            base_hit: false,
            up_raw: plaintext_len as u64,
            up_wire: request.body.len() as u64,
            down_raw: total,
            down_wire: total,
            ms_total: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            // No upstream call happened, so this is genuinely zero. It is also
            // the one honest way to *detect* a replay from a log: Go logs the
            // producing request's encoding here, so its replays look like
            // fresh calls with an implausibly small `ms_upstream`.
            ms_upstream: 0,
            transport: self.transport,
            err: String::new(),
            replay: true,
            replay_reject: None,
            not_a_request: false,
            replay_saved_bytes: total,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let cursor = match &spilled {
            // A spilled body has an empty chunk list; the offset is the only
            // position that works.
            Some(_) => Cursor {
                offset: 0,
                ..Cursor::default()
            },
            None => Cursor::from_offset(&state.lock().chunks, 0),
        };
        let writer = tokio::spawn(stream_frames(FrameSink {
            buffer: Arc::clone(&state),
            writer: Arc::clone(&self.writer),
            request_id: request.request_id,
            // The TTL window belongs to this read: a replay must not extend a
            // deadline indefinitely just because it was served again.
            ticker: RetainTicker {
                retained: None,
                ttl: self.options.resume_ttl,
            },
            cursor,
            stop: Arc::clone(&stop),
            // Pinned to plaintext: the head declares `Replay`, which promises
            // identity-decodable chunks. See the decision documented above.
            encoder: None,
            stats: Arc::clone(&self.stats),
            record,
        }));
        self.active = Some(Active {
            request_id: request.request_id,
            idem_key: request.idem_key,
            buffer: state,
            pump: None,
            writer,
            retained: true,
            stop,
        });
        ReplayOutcome::Replayed
    }

    /// Books a refusal into the stats as a decision record.
    ///
    /// The request continues to the upstream, so it will produce its own
    /// record. This one exists purely so the plugin's counters see the refusal
    /// (a request that is rejected and then succeeds must not look like a
    /// plain miss). `stats.rs::record` recognises it by `replay_reject` and
    /// keeps it out of `requests`/`ok`/`failed`: a rejection is the plugin's
    /// judgement, not the request's outcome, and its `status: 0` must not read
    /// as a transport failure.
    fn record_replay_reject(&self, request: &Request, started: Instant, reason: ReplayReject) {
        self.stats.record(&RequestRecord {
            method: request.method.clone(),
            path: request.path.clone(),
            status: 0,
            enc: "replay-reject",
            base_hit: false,
            up_raw: 0,
            up_wire: 0,
            down_raw: 0,
            down_wire: 0,
            ms_total: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            ms_upstream: 0,
            transport: self.transport,
            err: String::new(),
            replay: false,
            replay_reject: Some(reason.as_str()),
            not_a_request: false,
            replay_saved_bytes: 0,
        });
    }

    async fn on_resume(&mut self, frame: Frame) -> FrameAction {
        let resume = match Resume::from_frame(&frame) {
            Ok(resume) => resume,
            Err(error) => {
                let request_id = leading_u64(&frame).unwrap_or(0);
                let wire = crate::error::decode_error(&error);
                let code = if matches!(error, DecodeError::InvalidResume(_)) {
                    wirecodes::INVALID_REQUEST
                } else {
                    wire.code
                };
                self.send_error(request_id, code, &wire.message).await;
                return FrameAction::Continue;
            }
        };

        if !self.options.features.contains(Feature::RESUME) {
            self.send_error(
                resume.request_id,
                wirecodes::UNSUPPORTED_FEATURE,
                "RESUME requires the RESUME feature",
            )
            .await;
            return FrameAction::Continue;
        }
        if resume.flags.contains(ResumeFlags::ACCEPT_DOWN_ZSTD)
            && !self.options.features.contains(Feature::DOWNLINK_ZSTD)
        {
            self.send_error(
                resume.request_id,
                wirecodes::UNSUPPORTED_FEATURE,
                "RESUME.ACCEPT_DOWN_ZSTD requires DOWNLINK_ZSTD",
            )
            .await;
            return FrameAction::Continue;
        }

        // A live writer may be mid-frame on this stream; replacing it could
        // interleave bytes and corrupt framing. Only a finished exchange may be
        // resumed on the same connection. The normal resume path is a new
        // connection, where the old exchange is already gone.
        if self.active.is_some() {
            if self
                .active
                .as_ref()
                .is_some_and(|active| active.writer_finished())
            {
                self.release_finished();
            } else {
                self.send_error(
                    resume.request_id,
                    wirecodes::SESSION_BUSY,
                    "a response is still being written on this connection",
                )
                .await;
                return FrameAction::Continue;
            }
        }

        // Memory first: an entry still being produced by this process is the
        // cheapest hit. A restart empties memory, so fall back to the disk
        // region — that is what makes a blue-green handover resumable. The
        // rehydrated entry is **not** inserted into the in-flight store: its
        // body is already committed and charged to the region.
        let retained = match self.store.get_live(&resume.idem_key, Instant::now()) {
            Some(retained) => retained,
            None => match self.rehydrate_from_disk(&resume.idem_key) {
                Some(retained) => retained,
                None => return self.send_delta_miss(resume.request_id).await,
            },
        };

        let state = Arc::clone(&retained.buffer);
        let spilled = state.spill();
        let (status, headers, total, done, canceled, upstream_error) = {
            let inner = state.lock();
            (
                inner.status,
                inner.headers.clone(),
                inner.total,
                inner.done,
                inner.canceled,
                inner.error.as_ref().map(|error| error.message.clone()),
            )
        };
        // `from` beyond what is stored, a cancelled entry and a missing head
        // all mean the retention cannot serve this offset.
        if canceled || resume.from > total {
            return self.send_delta_miss(resume.request_id).await;
        }
        let Some(status) = status else {
            return self.send_delta_miss(resume.request_id).await;
        };

        retained.extend(self.options.resume_ttl);
        // An entry this process is still producing stays charged; a rehydrated
        // one is already the region's.
        if !spilled.as_ref().is_some_and(|spill| spill.is_committed()) {
            self.store.insert(resume.idem_key, Arc::clone(&retained));
        }

        // ---- Downlink zstd on a resume ----
        //
        // A resume is a *new connection's* read of bytes this server already
        // produced, so it starts a **fresh zstd stream** at `resume.from` rather
        // than continuing the producer's encoder. That is what
        // `docs/wire-v3.md` §7 requires ("a resume starts a fresh zstd stream at
        // the requested plaintext offset") and it is the only workable choice:
        // the encoder state of the connection that produced these bytes is gone
        // (that connection may have been a different process), and no client
        // decoder could be expected to hold it across a reconnect.
        //
        // The decision is taken here, before `RESUME_INFO` is written, because
        // `RESUME_INFO.COMPRESSED` is the *only* encoding declaration this path
        // sends: unlike a fresh response there is no separate `RESPONSE_HEAD`
        // frame, and the client synthesizes one from `RESUME_INFO`, taking its
        // encoding from this bit (`r9842-session/src/session.rs`,
        // `FrameType::ResumeInfo`). Flipping it after the fact would make the
        // client parse zstd as plaintext.
        //
        // `decide` measures `total - from` — the plaintext this stream will
        // actually send — not `total`. A resume of a short tail of a long
        // response is therefore plaintext, which is the same `MIN_USEFUL` rule
        // the fresh path applies, and it keeps the two consistent.
        //
        // §4.9 phrases the flag as agreeing with the `encoding` of a head "that
        // may come after it" because the client cannot distinguish the two
        // shapes. Here the bit and the chunks agree by construction: both come
        // from the single `encoder` value below.
        let encoder = if resume.flags.contains(ResumeFlags::ACCEPT_DOWN_ZSTD)
            && self.negotiated.contains(Feature::DOWNLINK_ZSTD)
        {
            // An entry that is already complete needs no wait: the plaintext is
            // all there. One still being produced waits at most one flush period,
            // exactly like the fresh path.
            let wait = if done {
                std::time::Duration::ZERO
            } else {
                downlink::DEFAULT_FLUSH_IDLE
            };
            if downlink::decide(&state, resume.from, wait).await {
                Downlink::new().ok()
            } else {
                None
            }
        } else {
            None
        };

        let mut info_flags = ResumeInfoFlags::NONE;
        if done {
            info_flags.insert(ResumeInfoFlags::COMPLETE);
        }
        if encoder.is_some() {
            // §4.9 bit 0x01: "the retained stream is zstd-compressed". For a
            // resume that means *this* stream, not the stored body — the
            // stored body is plaintext by design (see the replay decision
            // above). There is no separate head on this path, so this bit is
            // what tells the client how to decode the chunks that follow.
            info_flags.insert(ResumeInfoFlags::COMPRESSED);
        }
        let info = ResumeInfo {
            request_id: resume.request_id,
            status,
            flags: info_flags,
            written: total,
            headers,
            // If the pump already failed, this resume cannot ever complete:
            // the retained prefix is all there will be. Carry the upstream
            // failure in the frame (the Go server does) so the client can
            // stop instead of resuming a doomed stream three times.
            upstream_error: upstream_error.unwrap_or_default(),
        };
        let frame = match info.to_frame() {
            Ok(frame) => frame,
            Err(error) => {
                self.send_error(resume.request_id, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
                return FrameAction::Continue;
            }
        };
        if self.write(&frame).await.is_err() {
            return FrameAction::Stop;
        }

        // The replay position. A spilled entry has an empty chunk list, so
        // this is the **byte offset** `resume.from` and nothing else: deriving
        // an index by walking an empty list would silently answer 0 and
        // resend the whole body from the start.
        let cursor = match &spilled {
            Some(_) => Cursor {
                offset: resume.from,
                ..Cursor::default()
            },
            None => {
                let inner = state.lock();
                Cursor::from_offset(&inner.chunks, resume.from)
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let writer = tokio::spawn(stream_frames(FrameSink {
            buffer: Arc::clone(&state),
            writer: Arc::clone(&self.writer),
            request_id: resume.request_id,
            ticker: RetainTicker {
                retained: Some(Arc::clone(&retained)),
                ttl: self.options.resume_ttl,
            },
            cursor,
            stop: Arc::clone(&stop),
            encoder,
            // A resume replays an already-counted response; it must not add
            // another request to the counters. The discarding is done by
            // `stats.rs::record`, which treats a record with `not_a_request`
            // as a note rather than an outcome (`RequestRecord::
            // is_request_outcome`). The record still reaches the JSONL log —
            // that line is the only server-side evidence a resume happened —
            // and increments `resume_replays`.
            stats: Arc::clone(&self.stats),
            record: RequestRecord {
                method: "RESUME".to_owned(),
                path: String::new(),
                status: 0,
                enc: "resume-replay",
                base_hit: false,
                up_raw: 0,
                up_wire: 0,
                down_raw: 0,
                down_wire: 0,
                ms_total: 0,
                ms_upstream: 0,
                transport: self.transport,
                err: String::new(),
                replay: false,
                replay_reject: None,
                // Bytes already counted, status already reported: this record
                // is evidence of the resume, not a second request outcome.
                not_a_request: true,
                replay_saved_bytes: 0,
            },
        }));

        // The upstream pump (if it is still running) belongs to whoever owns
        // the retained entry: this connection only replays stored bytes.
        self.active = Some(Active {
            request_id: resume.request_id,
            idem_key: resume.idem_key,
            buffer: state,
            pump: None,
            writer,
            retained: true,
            stop,
        });
        FrameAction::Continue
    }

    async fn on_cancel(&mut self, frame: Frame) -> FrameAction {
        let cancel = match Cancel::from_frame(&frame) {
            Ok(cancel) => cancel,
            Err(error) => {
                let wire = crate::error::decode_error(&error);
                self.send_error(0, wire.code, &wire.message).await;
                return FrameAction::Continue;
            }
        };

        let matches = self
            .active
            .as_ref()
            .is_some_and(|active| active.request_id == cancel.request_id || cancel.request_id == 0);
        if matches && let Some(mut active) = self.active.take() {
            // `abort` sets the stop flag; the writer returns between frames.
            active.abort(&self.store);
            // Give it a short window to finish the current frame so later
            // frames on this connection stay aligned, then abort as a last
            // resort (a peer that stopped reading can block forever).
            let deadline = Instant::now() + Duration::from_millis(250);
            while !active.writer.is_finished() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if !active.writer.is_finished() {
                active.writer.abort();
            }
        }
        FrameAction::Continue
    }

    async fn on_ping(&mut self, frame: Frame) -> FrameAction {
        let ping = match Ping::from_frame(&frame) {
            Ok(ping) => ping,
            Err(error) => {
                let wire = crate::error::decode_error(&error);
                self.send_error(0, wire.code, &wire.message).await;
                return FrameAction::Continue;
            }
        };
        let pong = Pong { nonce: ping.nonce };
        match pong.to_frame() {
            Ok(frame) => {
                if self.write(&frame).await.is_err() {
                    return FrameAction::Stop;
                }
            }
            Err(error) => {
                self.send_error(0, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
            }
        }
        FrameAction::Continue
    }

    async fn send_delta_miss(&mut self, request_id: u64) -> FrameAction {
        let miss = DeltaMiss { request_id };
        match miss.to_frame() {
            Ok(frame) => {
                if self.write(&frame).await.is_err() {
                    return FrameAction::Stop;
                }
                FrameAction::Continue
            }
            Err(error) => {
                self.send_error(request_id, wirecodes::BAD_FRAME, &error.to_string())
                    .await;
                FrameAction::Continue
            }
        }
    }

    /// Frees an exchange whose writer already stopped.
    fn release_finished(&mut self) {
        if let Some(mut active) = self.active.take() {
            if let Some(pump) = active.pump.take() {
                if active.buffer.lock().done {
                    pump.abort();
                } else {
                    self.pumps.track(pump);
                }
            }
            if !active.retained {
                self.store.remove(&active.idem_key);
            }
        }
    }

    /// Rejects a `REQUEST` whose payload could not be decoded.
    async fn reject_request(&mut self, frame: &Frame, error: &DecodeError) -> FrameAction {
        let request_id = leading_u64(frame).unwrap_or(0);
        let wire = crate::error::decode_error(error);
        let code = match error {
            DecodeError::InvalidRequest(_) => wirecodes::INVALID_REQUEST,
            DecodeError::HeaderBlockTooLarge { .. } | DecodeError::TooManyHeaders { .. } => {
                wirecodes::FRAME_TOO_LARGE
            }
            _ => wire.code,
        };
        // A structural request error ends that request only when the id survived
        // decoding; an unreadable payload is a connection-level `1001`.
        if request_id == 0 {
            self.send_error(0, code, &wire.message).await;
            FrameAction::Stop
        } else {
            self.send_error(request_id, code, &wire.message).await;
            FrameAction::Continue
        }
    }

    /// Applies feature checks `Request::validate_structure` does not cover.
    fn validate_request(&self, request: &Request) -> Result<(), WireError> {
        let known = RequestFlags::from_bits(0x0f);
        if !request.flags.difference(known).is_empty() {
            return Err(WireError::new(
                wirecodes::UNSUPPORTED_FEATURE,
                "unknown request flag bits",
            ));
        }
        if request.flags.contains(RequestFlags::ACCEPT_DOWN_ZSTD)
            && !self.options.features.contains(Feature::DOWNLINK_ZSTD)
        {
            return Err(WireError::new(
                wirecodes::UNSUPPORTED_FEATURE,
                "ACCEPT_DOWN_ZSTD requires DOWNLINK_ZSTD",
            ));
        }
        if request.flags.contains(RequestFlags::RESUME_ENABLED)
            && !self.options.features.contains(Feature::RESUME)
        {
            return Err(WireError::new(
                wirecodes::UNSUPPORTED_FEATURE,
                "RESUME_ENABLED requires RESUME",
            ));
        }
        Ok(())
    }

    /// Writes one frame through the shared writer.
    async fn write(&mut self, frame: &Frame) -> Result<(), WriteFrameError> {
        let result = self.writer.write_frame(frame).await;
        if result.is_err() {
            self.peer_gone = true;
        }
        result
    }

    async fn send_error(&mut self, request_id: u64, code: u16, message: &str) {
        if self.peer_gone {
            return;
        }
        let message = truncate_message(message);
        let error = ErrorFrame::new(request_id, ErrorCode::from_u16(code), message);
        if let Ok(frame) = error.to_frame() {
            let _ = self.write(&frame).await;
        }
    }
}

/// Outcome of the handshake phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandshakeResult {
    /// `HELLO_ACK` was written.
    Ok,
    /// The connection was refused after an `ERROR`.
    Refused,
    /// The peer disappeared before the handshake completed.
    PeerGone,
}

/// What the session loop does after one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameAction {
    /// Keep the connection open.
    Continue,
    /// Close the connection.
    Stop,
}

/// How far [`Connection::try_replay`] got.
///
/// Its own enum rather than [`FrameAction`] because "the upstream path should
/// proceed" is a distinct outcome from "keep the connection" — conflating them
/// would make the caller's `match` read as if a miss were a protocol event.
enum ReplayOutcome {
    /// The stored response was served; the upstream path must not run.
    Replayed,
    /// No usable entry (absent, unfinished, or refused): continue normally.
    Proceed,
    /// The write failed or the frame was unrepresentable; stop the connection.
    Stop,
    /// The replay itself failed in a recoverable way; keep the connection but
    /// do not also start an upstream call (the client saw a head).
    Continue,
}

/// Retained entry whose deadline advances as frames are written.
#[derive(Clone)]
struct RetainTicker {
    retained: Option<Arc<Retained>>,
    ttl: Duration,
}

impl RetainTicker {
    /// Extends the entry's deadline, if any.
    fn tick(&self) {
        if let Some(retained) = &self.retained {
            retained.extend(self.ttl);
        }
    }
}

/// Everything one response writer needs to run.
///
/// Grouped instead of passed as eight positional arguments: three of them
/// (`Arc<Stats>`, `RequestRecord`, `Cursor`) are easy to transpose silently, and
/// the group has no behaviour of its own.
struct FrameSink {
    /// Retained bytes being replayed or streamed.
    buffer: Arc<BufferState>,
    /// Connection-wide writer shared with the session loop.
    writer: Arc<SharedWriter>,
    /// Client request id stamped on every frame.
    request_id: u64,
    /// Keeps a retained entry alive while frames are written.
    ticker: RetainTicker,
    /// Read position in `buffer`.
    cursor: Cursor,
    /// Asks the writer to stop at the next frame boundary.
    stop: Arc<AtomicBool>,
    /// Downlink encoder, present exactly when the head declared `Zstd`.
    ///
    /// It is the *wire-side* layer: the bytes the cursor reads stay the plain
    /// text stored in the buffer (and in the idem region for a retained body),
    /// and this encoder wraps them on their way into `RESPONSE_CHUNK`. That
    /// split is what keeps `ResponseEncoding::Replay` representable — see the
    /// variant's doc and [`ResponseEncoding::Replay`]'s break condition.
    encoder: Option<Downlink>,
    /// Request log.
    stats: Arc<Stats>,
    /// Row being completed as the response proceeds.
    record: RequestRecord,
}

/// Follows a buffer and writes its chunks, then `RESPONSE_END`.
///
/// Ends silently when the client goes away, and reports a pump failure as a
/// request-level `ERROR`.
///
/// One loop serves both body homes. A resident body is sliced from
/// `chunks`; a spilled body is `pread` from its file at the cursor's byte
/// offset. The two share the cursor's `offset`, which is what makes a resume
/// position mean the same thing in both modes.
async fn stream_frames(sink: FrameSink) {
    // Split the sink into its long-lived handles and the two pieces the loop
    // mutates; keeping them separate lets the borrow checker see that the
    // cursor is only touched between frame writes.
    let FrameSink {
        buffer,
        writer,
        request_id,
        ticker,
        cursor,
        stop,
        encoder,
        stats,
        mut record,
    } = sink;
    let mut cursor = cursor;
    let spilled = buffer.spill();
    let mut changed = buffer.subscribe();
    let mut encoder = encoder;
    // Compressed payload bytes actually written, for `down_wire`. `down_raw`
    // keeps meaning plaintext (`total`): the two columns differ exactly by the
    // compression, and reporting the plaintext figure on both was what made
    // `down_wire` unable to say anything about the downlink.
    let mut down_wire: u64 = 0;
    loop {
        // Checked between frames only: aborting inside a write would corrupt
        // the stream.
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let (slices, done, error, canceled, total) =
            read_next(&buffer, spilled.as_ref(), &mut cursor);

        if !slices.is_empty() {
            ticker.tick();
            match encoder.as_mut() {
                Some(downlink) => {
                    // One frame per drain, not one per read batch: the encoder
                    // flushes every 4 KiB, so draining after each slice turns
                    // those flushes into frames of roughly that size instead of
                    // collecting sixteen 32 KiB slices into one large frame.
                    for data in slices {
                        // The slices are plaintext; the encoder is the only
                        // thing that turns them into wire bytes. This is the
                        // invariant that keeps `ResponseEncoding::Replay`
                        // representable: what the cursor reads is what the
                        // buffer (and the idem region) stores.
                        if let Err(codec) = downlink.write(&data) {
                            fail_stream(
                                &writer,
                                &stats,
                                &mut record,
                                request_id,
                                total,
                                down_wire,
                                codec,
                            )
                            .await;
                            return;
                        }
                        if let Some(bytes) = downlink.take_output() {
                            down_wire = down_wire.saturating_add(bytes.len() as u64);
                            let chunk = ResponseChunk {
                                request_id,
                                data: bytes,
                            };
                            let Ok(frame) = chunk.to_frame() else {
                                return;
                            };
                            if writer.write_frame(&frame).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                None => {
                    for data in slices {
                        down_wire = down_wire.saturating_add(data.len() as u64);
                        let chunk = ResponseChunk { request_id, data };
                        let Ok(frame) = chunk.to_frame() else {
                            return;
                        };
                        if writer.write_frame(&frame).await.is_err() {
                            return;
                        }
                    }
                }
            }
            // Streaming mode: those bytes are downstream now, so drop them.
            // This is what keeps a non-retained 32 MiB body from occupying
            // 32 MiB of RAM. It is a no-op for a retained buffer, where the
            // same chunks are the replay index.
            buffer.release_sent(&mut cursor);
            continue;
        }

        if canceled {
            return;
        }
        if let Some(error) = error {
            record.err = error.message.clone();
            record.down_raw = total;
            record.down_wire = down_wire;
            stats.record(&record);
            let message = truncate_message(&error.message);
            if let Ok(frame) =
                ErrorFrame::new(request_id, ErrorCode::from_u16(error.code), message).to_frame()
            {
                let _ = writer.write_frame(&frame).await;
            }
            return;
        }
        if done {
            // Finish the compressed stream before the terminator. The client
            // needs the frame footer to accept the response; without it the
            // decoder never reaches the end of the stream and a complete
            // response reads as truncated.
            if let Some(mut downlink) = encoder.take() {
                match downlink.finish() {
                    Ok(Some(bytes)) => {
                        down_wire = down_wire.saturating_add(bytes.len() as u64);
                        let chunk = ResponseChunk {
                            request_id,
                            data: bytes,
                        };
                        let Ok(frame) = chunk.to_frame() else {
                            return;
                        };
                        if writer.write_frame(&frame).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(codec) => {
                        fail_stream(
                            &writer,
                            &stats,
                            &mut record,
                            request_id,
                            total,
                            down_wire,
                            codec,
                        )
                        .await;
                        return;
                    }
                }
            }
            let end = ResponseEnd {
                request_id,
                body_written: total,
            };
            let Ok(frame) = end.to_frame() else {
                return;
            };
            // Record here, not at the head: `total` is only final once the
            // upstream ended. The Go server has the same split and its
            // `down_raw` figures come from this point.
            record.down_raw = total;
            record.down_wire = down_wire;
            record.ms_total = record.ms_total.max(record.ms_upstream);
            stats.record(&record);
            let _ = writer.write_frame(&frame).await;
            return;
        }

        // A notification that arrived between the snapshot and this await is
        // still observed: the receiver remembers its own seen version.
        //
        // When compressing, the wait is bounded by the encoder's deadline: the
        // time trigger has to fire even though no byte arrives, and the
        // silent-upstream case is exactly what it exists for (an SSE stream
        // that pauses must still deliver what it already produced).
        //
        // Three outcomes, and they are not interchangeable: a *change* means
        // new plaintext (loop and compress it), a *deadline* means flush what
        // is already pending, and a *closed channel* means the response was
        // dropped, so the writer must stop rather than spin.
        let woke = match encoder.as_ref() {
            // Only wait against the timer while there is plaintext inside the
            // encoder. With nothing pending there is nothing to flush, and a
            // silent upstream would otherwise wake the task five times a second
            // for no work.
            Some(downlink) if downlink.pending() > 0 => {
                let deadline = tokio::time::Instant::from_std(downlink.deadline());
                match tokio::time::timeout_at(deadline, changed.changed()).await {
                    Ok(Ok(())) => Wake::Changed,
                    // The timer fired: no more input for a while, so flush.
                    Err(_) => Wake::Deadline,
                    Ok(Err(_)) => return,
                }
            }
            _ => {
                if changed.changed().await.is_err() {
                    return;
                }
                Wake::Changed
            }
        };
        // A flush is only due on a deadline wake; after a change the next
        // iteration reads the new plaintext first, which keeps the bytes in
        // arrival order.
        if let Wake::Deadline = woke
            && let Some(downlink) = encoder.as_mut()
        {
            match downlink.flush_if_idle(Instant::now()) {
                Ok(true) => {
                    if let Some(bytes) = downlink.take_output() {
                        down_wire = down_wire.saturating_add(bytes.len() as u64);
                        let chunk = ResponseChunk {
                            request_id,
                            data: bytes,
                        };
                        let Ok(frame) = chunk.to_frame() else {
                            return;
                        };
                        if writer.write_frame(&frame).await.is_err() {
                            return;
                        }
                    }
                }
                // Not due yet: the next iteration re-reads the buffer first,
                // which is what lets a byte that arrived during the wait be
                // compressed before the deadline is checked again.
                Ok(false) => {}
                Err(codec) => {
                    fail_stream(
                        &writer,
                        &stats,
                        &mut record,
                        request_id,
                        total,
                        down_wire,
                        codec,
                    )
                    .await;
                    return;
                }
            }
        }
    }
}

/// Why the writer's idle wait woke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    /// The buffer changed: new plaintext is available.
    Changed,
    /// The downlink encoder's idle deadline elapsed with nothing new arriving.
    Deadline,
}

/// Reports a mid-stream encoder failure as one request-level `ERROR`.
///
/// A zstd failure is local and not retryable by re-sending bytes: the stream is
/// already truncated, so the honest outcome is an `ERROR` frame rather than a
/// `RESPONSE_END` that claims the body arrived. Reported as `9001 INTERNAL`
/// because no upstream or client behaviour caused it.
async fn fail_stream(
    writer: &SharedWriter,
    stats: &Stats,
    record: &mut RequestRecord,
    request_id: u64,
    total: u64,
    down_wire: u64,
    error: r9842_codec::Error,
) {
    record.err = format!("downlink zstd: {error}");
    record.down_raw = total;
    record.down_wire = down_wire;
    record.ms_total = record.ms_total.max(record.ms_upstream);
    stats.record(record);
    let message = truncate_message(&record.err);
    if let Ok(frame) = ErrorFrame::new(
        request_id,
        ErrorCode::from_u16(wirecodes::INTERNAL),
        message,
    )
    .to_frame()
    {
        let _ = writer.write_frame(&frame).await;
    }
}

/// Reads the next slices plus the state the writer needs.
///
/// Split out of [`stream_frames`] because the spilled branch cannot hold the
/// buffer's lock across its `pread` (`docs/concurrency-invariants.md` I1): it
/// snapshots the state, releases, reads, and reports a short read as a pump
/// error rather than as a gap.
///
/// Returns `(slices, done, error, canceled, total)`. A read failure on the
/// spilled path yields a `PumpError` and no slices, which the caller reports
/// as one `ERROR` — a body that cannot be read must not be silently truncated.
fn read_next(
    buffer: &BufferState,
    spill: Option<&std::sync::Arc<crate::spill::SpillFile>>,
    cursor: &mut Cursor,
) -> (
    Vec<Bytes>,
    bool,
    Option<crate::buffer::PumpError>,
    bool,
    u64,
) {
    let (done, canceled, total, error) = {
        let inner = buffer.lock();
        (inner.done, inner.canceled, inner.total, inner.error.clone())
    };
    let Some(spill) = spill else {
        let inner = buffer.lock();
        let mut slices = Vec::new();
        while let Some(data) = next_slice(&inner.chunks, cursor, MAX_CHUNK_DATA) {
            slices.push(data);
            if slices.len() >= 16 {
                // Bound the work done under the lock.
                break;
            }
        }
        return (slices, done, error, canceled, total);
    };

    // Spilled: read at the cursor's offset with no lock held. `total` is the
    // published length, so this can never return bytes the pump has written
    // but not yet made visible.
    if error.is_some() || canceled {
        return (Vec::new(), done, error, canceled, total);
    }
    let mut slices = Vec::new();
    while slices.len() < 16 {
        match next_spilled_slice(spill, cursor, MAX_CHUNK_DATA, total) {
            Ok(Some(data)) => slices.push(data),
            Ok(None) => break,
            Err(detail) => {
                let failure = crate::buffer::PumpError {
                    code: wirecodes::INTEGRITY_MISMATCH,
                    message: format!("the retained body could not be read back: {detail}"),
                };
                return (Vec::new(), true, Some(failure), canceled, total);
            }
        }
    }
    (slices, done, error, canceled, total)
}

/// Reads the leading `u64` of a payload, used for diagnostics only.
fn leading_u64(frame: &Frame) -> Option<u64> {
    let bytes = frame.payload.get(..8)?;
    let mut array = [0u8; 8];
    array.copy_from_slice(bytes);
    Some(u64::from_be_bytes(array))
}

/// Removes hop-by-hop headers from a client request.
fn filter_request_headers(headers: &Headers) -> Headers {
    let mut connection_tokens: Vec<String> = Vec::new();
    for value in headers.get_all("connection") {
        for token in value.split(',') {
            let token = token.trim();
            if !token.is_empty() {
                connection_tokens.push(token.to_ascii_lowercase());
            }
        }
    }
    let mut out = Headers::with_capacity(headers.len());
    for header in headers.iter() {
        let name = header.name.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "content-length"
                | "host"
        ) || connection_tokens.iter().any(|token| token == &name)
        {
            continue;
        }
        out.push_header(header.clone());
    }
    out
}

/// Decode limits for one request body, derived from the negotiated options.
///
/// The output cap is `max_request_bytes` — the value `HELLO_ACK` advertises, so
/// the server never decodes (or reserves memory for) more than it promised the
/// client may send. The window cap bounds the zstd back-reference distance,
/// which is memory the *decoder* reserves before it emits the first byte:
/// `zstd` sizes its internal output buffer as `min(frame content size, window +
/// 2 blocks)`, so a hand-built 275-byte frame declaring a 2^27 window makes the
/// decoder reserve 128 MiB of address space per connection. Legitimate frames
/// never ask for that (see [`MIN_REQUEST_WINDOW_LOG`]).
fn request_decode_limits(options: &ServerOptions) -> r9842_codec::DecodeLimits {
    // `max_request_bytes` is u64; the codec counts in `usize`. On a 32-bit
    // target the cast could truncate, which would silently *loosen* the cap, so
    // saturate instead.
    let max_output_bytes = usize::try_from(options.max_request_bytes)
        .unwrap_or(usize::MAX)
        .max(1);
    let max_window_log = window_log_for(max_output_bytes);
    r9842_codec::DecodeLimits::new(max_output_bytes, max_window_log)
}

/// Window log accepted for a body of up to `max_output_bytes` plaintext.
///
/// The plain-zstd window can never usefully exceed the decoded size, so the cap
/// tracks the output cap (rounded up to a power of two). It never drops below
/// [`MIN_REQUEST_WINDOW_LOG`], which is what keeps a small `max_request_bytes`
/// from rejecting a delta whose encoder chose a wider window than its body —
/// see that constant for the measurements.
fn window_log_for(max_output_bytes: usize) -> u32 {
    let needed = usize::BITS - max_output_bytes.saturating_sub(1).leading_zeros();
    needed.clamp(MIN_REQUEST_WINDOW_LOG, MAX_REQUEST_WINDOW_LOG)
}

/// Whether a codec failure is a resource limit rather than bad input.
fn is_limit_violation(error: &r9842_codec::Error) -> bool {
    matches!(
        error,
        r9842_codec::Error::OutputTooLarge { .. } | r9842_codec::Error::WindowTooLarge { .. }
    )
}

/// Maps a codec limit violation onto `1006 FRAME_TOO_LARGE`.
///
/// The message names the limit that was hit, because the client's next move
/// depends on it: an output overflow means "resend smaller", a window overflow
/// means "recompress without a long-range window".
fn decode_limit_error(error: &r9842_codec::Error) -> WireError {
    let detail = match error {
        r9842_codec::Error::OutputTooLarge { limit } => {
            format!("decoded request body exceeds max_request_bytes of {limit} bytes")
        }
        r9842_codec::Error::WindowTooLarge {
            window_size,
            max_window_log,
        } => format!(
            "request zstd frame declares a {window_size}-byte window, above the accepted \
             maximum of 2^{max_window_log} bytes"
        ),
        other => other.to_string(),
    };
    WireError::new(wirecodes::FRAME_TOO_LARGE, detail)
}

/// Decodes a request body to plaintext, stopping at `limits.max_output_bytes`.
fn decode_body(request: &Request, limits: &r9842_codec::DecodeLimits) -> Result<Bytes, WireError> {
    match request.encoding {
        RequestEncoding::Identity => Ok(request.body.clone()),
        RequestEncoding::Zstd => r9842_codec::decompress_with_limits(&request.body, limits)
            .map(Bytes::from)
            .map_err(|error| {
                if is_limit_violation(&error) {
                    decode_limit_error(&error)
                } else {
                    WireError::new(
                        wirecodes::INTEGRITY_MISMATCH,
                        format!("invalid zstd body: {error}"),
                    )
                }
            }),
        // `RequestEncoding` is `#[non_exhaustive]`: a future encoding is one
        // this server cannot decode.
        _ => Err(WireError::new(
            wirecodes::INTEGRITY_MISMATCH,
            "unsupported request body encoding",
        )),
    }
}

/// Caps a diagnostic at [`MAX_ERROR_MESSAGE`] bytes on a character boundary.
fn truncate_message(message: &str) -> String {
    if message.len() <= MAX_ERROR_MESSAGE {
        return message.to_owned();
    }
    let mut end = MAX_ERROR_MESSAGE;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_messages_on_char_boundaries() {
        let message = "é".repeat(MAX_ERROR_MESSAGE);
        let truncated = truncate_message(&message);
        assert!(truncated.len() <= MAX_ERROR_MESSAGE);
        assert!(message.is_char_boundary(truncated.len()));
        assert_eq!(truncate_message("short"), "short");
    }

    #[test]
    fn strips_hop_by_hop_request_headers() {
        let mut headers = Headers::new();
        headers.push("Host", "example");
        headers.push("Connection", "keep-alive, x-noise");
        headers.push("X-Noise", "1");
        headers.push("Content-Type", "application/json");
        headers.push("Transfer-Encoding", "chunked");
        let filtered = filter_request_headers(&headers);
        let names: Vec<&str> = filtered.iter().map(|header| header.name.as_str()).collect();
        assert_eq!(names, ["Content-Type"]);
    }

    #[test]
    fn reads_leading_ids_from_raw_payloads() {
        let payload = Bytes::from(vec![0, 0, 0, 0, 0, 0, 0, 7, 1, 2]);
        let frame = Frame::new(FrameType::Request, payload);
        assert_eq!(leading_u64(&frame), Some(7));
        let frame = Frame::empty(FrameType::Request);
        assert_eq!(leading_u64(&frame), None);
    }
}
