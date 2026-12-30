//! Session state machine: framing, HELLO, request/resume/cancel/ping.
//!
//! See the crate-level documentation for lifecycle and cancellation rules.

use std::time::Instant;

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{Duration, timeout};

use r9842_wire::{
    AuthMode, Cancel, DEFAULT_MAX_FRAME, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT,
    DecodeError, DecodeLimits, DecodePayload, DeltaMiss, EncodePayload, ErrorFrame, Feature, Frame,
    FrameType, Hello, HelloAck, Ping, Pong, Request, RequestEncoding, RequestFlags,
    ResponseEncoding, ResponseHead, Resume, ResumeFlags, ResumeInfo, ResumeInfoFlags,
};

use crate::config::SessionConfig;
use crate::error::SessionError;
use crate::reader::ResponseReader;
use crate::types::{Negotiated, RequestSpec, ResumeOutcome, ResumeSpec};

/// Bytes reserved ahead of a frame read so `read_buf` does not grow by tiny
/// increments after a large frame was split off.
const READ_RESERVE: usize = 16 * 1024;

/// Internal session state.
#[derive(Debug, Clone, Copy)]
pub(crate) enum State {
    /// No request in flight; a new request, resume, cancel or ping may start.
    Idle,
    /// A response reader is alive (or was abandoned without finishing).
    InFlight { request_id: u64 },
    /// A partial frame may have been written or the frame stream is
    /// desynchronized; the session must be closed.
    Unusable(&'static str),
}

/// A tunnel session over one framed byte stream.
///
/// Obtain one with [`Session::handshake`]. All request-level operations borrow
/// `&mut self`, which statically prevents two concurrent readers.
pub struct Session<S> {
    stream: S,
    /// Buffered inbound bytes holding at most one frame plus read-ahead.
    read_buf: BytesMut,
    /// Reused outbound frame buffer.
    write_buf: Vec<u8>,
    state: State,
    head_timeout: Duration,
    idle_timeout: Duration,
    heartbeat_interval: Duration,
    /// Upper bound for one outbound frame (`write_all` + `flush`).
    write_timeout: Duration,
    max_frame: u32,
    /// Last heartbeat nonce issued; wraps, only used to correlate PONGs.
    nonce: u64,
    pub(crate) negotiated: Negotiated,
    pub(crate) server_name: String,
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    /// Sends `HELLO` (protocol 3) and processes `HELLO_ACK`.
    ///
    /// The effective feature set is the intersection of the client's and the
    /// server's bits, and `max_frame` is the smaller of the two advertised
    /// limits. The `HELLO_ACK` wait is bounded by
    /// [`SessionConfig::head_timeout`].
    ///
    /// # Errors
    ///
    /// - [`SessionError::AuthFailed`] for `1004`/`1005` `ERROR` frames, or when
    ///   the server reports `auth_mode=1` although no token was configured;
    /// - [`SessionError::UnsupportedFeature`] for a `1003` `ERROR`;
    /// - [`SessionError::Protocol`] for a bad protocol version, a bad
    ///   `auth_mode`, `max_frame=0`, an unexpected frame or a handshake-level
    ///   `1001`/`1002` `ERROR`;
    /// - [`SessionError::Timeouts`] with phase `hello ack`;
    /// - [`SessionError::Io`] / [`SessionError::Frame`] for transport and
    ///   decoding failures.
    pub async fn handshake(stream: S, cfg: SessionConfig) -> Result<Self, SessionError> {
        let max_frame = if cfg.max_frame == 0 {
            DEFAULT_MAX_FRAME
        } else {
            cfg.max_frame
        };
        let token = match cfg.auth_token {
            Some(token) => Bytes::from(token),
            None => Bytes::new(),
        };
        let mut session = Self {
            stream,
            read_buf: BytesMut::with_capacity(64 * 1024),
            write_buf: Vec::with_capacity(4 * 1024),
            state: State::Idle,
            head_timeout: cfg.head_timeout,
            idle_timeout: cfg.idle_timeout,
            heartbeat_interval: cfg.heartbeat_interval,
            write_timeout: cfg.write_timeout,
            max_frame,
            nonce: 0,
            negotiated: Negotiated {
                features: Feature::NONE,
                max_frame,
                ..Negotiated::default()
            },
            server_name: String::new(),
        };

        let hello = Hello {
            protocol_version: r9842_wire::PROTOCOL_VERSION,
            client: cfg.client_name,
            features: cfg.features,
            max_frame,
            auth_token: token.clone(),
        };
        let frame = hello.to_frame().map_err(SessionError::encode)?;
        session.write_frame(&frame).await?;

        let timeout_duration = session.head_timeout;
        let frame = match timeout(timeout_duration, session.read_frame()).await {
            Ok(result) => result?,
            Err(_) => return Err(SessionError::Timeouts { phase: "hello ack" }),
        };

        match frame.frame_type {
            FrameType::HelloAck => {
                let ack = HelloAck::from_frame(&frame).map_err(|err| match err {
                    DecodeError::UnsupportedProtocolVersion(found) => SessionError::Protocol(
                        format!("server negotiated unsupported protocol version {found}"),
                    ),
                    DecodeError::InvalidAuthMode(mode) => {
                        SessionError::Protocol(format!("server reported unknown auth_mode {mode}"))
                    }
                    other => SessionError::Frame(other),
                })?;
                if ack.max_frame == 0 {
                    return Err(SessionError::Protocol(
                        "server advertised max_frame=0".to_owned(),
                    ));
                }
                if ack.auth_mode == AuthMode::TokenRequired && token.is_empty() {
                    return Err(SessionError::AuthFailed);
                }
                let features = cfg.features.intersection(ack.features);
                // `max_frame` was normalized to DEFAULT_MAX_FRAME when the
                // caller passed 0, so the negotiated limit is always non-zero.
                let max_frame = max_frame.min(ack.max_frame);
                session.negotiated = Negotiated {
                    features,
                    max_frame,
                    max_request_bytes: ack.max_request_bytes,
                    resume_ttl_secs: ack.resume_ttl_secs,
                    auth_mode: ack.auth_mode,
                };
                session.max_frame = max_frame;
                session.server_name = ack.server;
                Ok(session)
            }
            FrameType::Error => {
                let error = ErrorFrame::from_frame(&frame)?;
                Err(SessionError::handshake_remote(error))
            }
            other => Err(SessionError::unexpected(other, "HELLO_ACK")),
        }
    }

    /// Negotiated feature intersection.
    #[must_use]
    pub fn features(&self) -> Feature {
        self.negotiated.features
    }

    /// Negotiated frame payload limit (`min(client, server)`).
    #[must_use]
    pub fn max_frame(&self) -> u32 {
        self.negotiated.max_frame
    }

    /// Largest request body the server accepts (`HELLO_ACK`).
    #[must_use]
    pub fn max_request_bytes(&self) -> u64 {
        self.negotiated.max_request_bytes
    }

    /// Server-side resume retention in seconds (`HELLO_ACK`).
    #[must_use]
    pub fn resume_ttl_secs(&self) -> u32 {
        self.negotiated.resume_ttl_secs
    }

    /// Server auth mode from `HELLO_ACK`.
    #[must_use]
    pub fn auth_mode(&self) -> AuthMode {
        self.negotiated.auth_mode
    }

    /// Server identifier from `HELLO_ACK`.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Full negotiated capability set.
    #[must_use]
    pub fn negotiated(&self) -> &Negotiated {
        &self.negotiated
    }

    /// Sends `REQUEST` and waits for the first response frame.
    ///
    /// Returns a [`ResponseReader`] that already owns the response head. A
    /// `DELTA_MISS` is reported as [`SessionError::DeltaMiss`] once the
    /// connection has returned to idle, so the caller may immediately re-issue
    /// the same logical request. A request-level `ERROR` also leaves the
    /// session idle and is returned as [`SessionError::Remote`].
    ///
    /// # Errors
    ///
    /// [`SessionError::SessionBusy`] when a reader is still alive,
    /// [`SessionError::UnsupportedFeature`] when a request flag or encoding
    /// requires a feature that was not negotiated, [`SessionError::Timeouts`]
    /// with phase `response head`, plus the transport and protocol errors
    /// described by [`Session::handshake`].
    pub async fn request(
        &mut self,
        spec: RequestSpec,
    ) -> Result<ResponseReader<'_, S>, SessionError> {
        self.ensure_idle()?;
        self.check_request_features(&spec)?;
        self.check_request_limits(&spec)?;

        let request = Request {
            request_id: spec.request_id,
            idem_key: spec.idem_key,
            result_id: spec.result_id,
            base_id: spec.base_id.unwrap_or_default(),
            flags: spec.flags,
            encoding: spec.encoding,
            method: spec.method,
            path: spec.path,
            headers: spec.headers,
            body: spec.body,
        };
        let frame = request.to_frame().map_err(SessionError::encode)?;
        let write_started = Instant::now();
        self.write_frame(&frame).await?;
        let write_time = write_started.elapsed();
        self.state = State::InFlight {
            request_id: spec.request_id,
        };

        let timeout_duration = self.head_timeout;
        let head_started = Instant::now();
        let frame = match timeout(timeout_duration, self.read_frame_with_heartbeats()).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(err)) => return Err(self.fail_exchange(err)),
            Err(_) => {
                self.state = State::Unusable("response head timeout");
                return Err(SessionError::Timeouts {
                    phase: "response head",
                });
            }
        };
        let head_wait_time = head_started.elapsed();

        match frame.frame_type {
            FrameType::ResponseHead => {
                let head = match ResponseHead::from_frame(&frame) {
                    Ok(head) => head,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                if head.request_id != spec.request_id {
                    self.state = State::Unusable("response head carries a foreign request id");
                    return Err(SessionError::protocol(format!(
                        "RESPONSE_HEAD request_id {} does not match REQUEST {}",
                        head.request_id, spec.request_id
                    )));
                }
                let encoding = head.encoding;
                Ok(ResponseReader::new(
                    self,
                    spec.request_id,
                    Some(head),
                    encoding,
                    0,
                    write_time,
                    head_wait_time,
                ))
            }
            FrameType::DeltaMiss => {
                let miss = match DeltaMiss::from_frame(&frame) {
                    Ok(miss) => miss,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                self.state = State::Idle;
                if miss.request_id != spec.request_id {
                    self.state = State::Unusable("DELTA_MISS carries a foreign request id");
                    return Err(SessionError::protocol(format!(
                        "DELTA_MISS request_id {} does not match REQUEST {}",
                        miss.request_id, spec.request_id
                    )));
                }
                Err(SessionError::DeltaMiss {
                    request_id: spec.request_id,
                    idem_key: spec.idem_key,
                })
            }
            FrameType::Error => {
                let error = match ErrorFrame::from_frame(&frame) {
                    Ok(error) => error,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                Err(self.fail_exchange(SessionError::Remote(error)))
            }
            other => {
                self.state = State::Unusable("unexpected frame during request");
                Err(SessionError::unexpected(other, "RESPONSE_HEAD"))
            }
        }
    }

    /// Sends `RESUME` and reads `RESUME_INFO` or `DELTA_MISS`.
    ///
    /// When the server already knows the response head (`status != 0`) the
    /// returned outcome carries it and the reader streams the remaining
    /// chunks. When `status == 0` the following `RESPONSE_HEAD` keeps the new
    /// `RESUME` request id and must be read through
    /// [`ResponseReader::head`] (or implicitly by
    /// [`ResponseReader::next_chunk`]).
    ///
    /// The resumed offset starts at [`ResumeSpec::from`]: the server resends
    /// plaintext from that byte, so `from + resumed bytes` is the next resume
    /// offset.
    ///
    /// # Errors
    ///
    /// [`SessionError::ResumeMiss`] when the server answers `DELTA_MISS` (the
    /// caller re-issues a full request), plus the transport, feature and
    /// protocol errors described by [`Session::request`]. The head-like wait
    /// uses phase `resume info`.
    pub async fn resume(&mut self, spec: ResumeSpec) -> Result<ResumeOutcome<'_, S>, SessionError> {
        self.ensure_idle()?;
        if !self.negotiated.features.contains(Feature::RESUME) {
            return Err(SessionError::UnsupportedFeature(
                "RESUME requires the RESUME feature to be negotiated".to_owned(),
            ));
        }
        if spec.flags.contains(ResumeFlags::ACCEPT_DOWN_ZSTD)
            && !self.negotiated.features.contains(Feature::DOWNLINK_ZSTD)
        {
            return Err(SessionError::UnsupportedFeature(
                "RESUME.ACCEPT_DOWN_ZSTD requires DOWNLINK_ZSTD".to_owned(),
            ));
        }

        let resume = Resume {
            request_id: spec.request_id,
            idem_key: spec.idem_key,
            from: spec.from,
            event_id: spec.event_id.clone(),
            flags: spec.flags,
        };
        let frame = resume.to_frame().map_err(SessionError::encode)?;
        self.write_frame(&frame).await?;
        self.state = State::InFlight {
            request_id: spec.request_id,
        };

        let timeout_duration = self.head_timeout;
        let frame = match timeout(timeout_duration, self.read_frame_with_heartbeats()).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(err)) => return Err(self.fail_exchange(err)),
            Err(_) => {
                self.state = State::Unusable("resume info timeout");
                return Err(SessionError::Timeouts {
                    phase: "resume info",
                });
            }
        };

        match frame.frame_type {
            FrameType::ResumeInfo => {
                let info = match ResumeInfo::from_frame(&frame) {
                    Ok(info) => info,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                if info.request_id != spec.request_id {
                    self.state = State::Unusable("RESUME_INFO carries a foreign request id");
                    return Err(SessionError::protocol(format!(
                        "RESUME_INFO request_id {} does not match RESUME {}",
                        info.request_id, spec.request_id
                    )));
                }
                let encoding = if info.flags.contains(ResumeInfoFlags::COMPRESSED) {
                    ResponseEncoding::Zstd
                } else {
                    ResponseEncoding::Identity
                };
                let head = if info.status == 0 {
                    None
                } else {
                    Some(ResponseHead {
                        request_id: spec.request_id,
                        status: info.status,
                        flags: r9842_wire::ResponseFlags::NONE,
                        encoding,
                        body_len: -1,
                        headers: info.headers.clone(),
                    })
                };
                let status = head.as_ref().map(|head| head.status);
                Ok(ResumeOutcome {
                    request_id: spec.request_id,
                    status,
                    encoding: head.as_ref().map(|head| head.encoding),
                    written: info.written,
                    headers: info.headers,
                    info_flags: info.flags,
                    upstream_error: info.upstream_error,
                    reader: ResponseReader::new(
                        self,
                        spec.request_id,
                        head,
                        encoding,
                        spec.from,
                        Duration::ZERO,
                        Duration::ZERO,
                    ),
                })
            }
            FrameType::DeltaMiss => {
                let miss = match DeltaMiss::from_frame(&frame) {
                    Ok(miss) => miss,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                self.state = State::Idle;
                if miss.request_id != spec.request_id {
                    self.state = State::Unusable("DELTA_MISS carries a foreign request id");
                    return Err(SessionError::protocol(format!(
                        "DELTA_MISS request_id {} does not match RESUME {}",
                        miss.request_id, spec.request_id
                    )));
                }
                Err(SessionError::ResumeMiss {
                    request_id: spec.request_id,
                })
            }
            FrameType::Error => {
                let error = match ErrorFrame::from_frame(&frame) {
                    Ok(error) => error,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                Err(self.fail_exchange(SessionError::Remote(error)))
            }
            other => {
                self.state = State::Unusable("unexpected frame during resume");
                Err(SessionError::unexpected(other, "RESUME_INFO"))
            }
        }
    }

    /// Sends `CANCEL` for `request_id`.
    ///
    /// `keep_upstream` asks the server to retain the response for resume. The
    /// cancelled id stops counting as the request in flight, so a later
    /// exchange can start; however, frames the server already sent for it may
    /// still be in transit. A caller that cancels after a partial response is
    /// expected to close the session (as the client does when the downstream
    /// HTTP peer disappears) rather than reuse it.
    ///
    /// # Errors
    ///
    /// Transport errors only; cancel never reads from the stream, so it stays
    /// available even after a failed exchange.
    pub async fn cancel(
        &mut self,
        request_id: u64,
        keep_upstream: bool,
    ) -> Result<(), SessionError> {
        let cancel = Cancel {
            request_id,
            keep_upstream,
        };
        let frame = cancel.to_frame().map_err(SessionError::encode)?;
        self.write_frame(&frame).await?;
        if let State::InFlight { request_id: active } = self.state
            && active == request_id
        {
            self.state = State::Idle;
        }
        Ok(())
    }

    /// Sends `PING` and waits for the matching `PONG`.
    ///
    /// This is only valid while the session is otherwise idle (no response
    /// reader alive). Incoming `PING` frames are answered transparently;
    /// `PONG` frames with a different nonce are ignored. Any other frame while
    /// waiting is a protocol violation because frames belonging to another
    /// exchange would be consumed. The wait is bounded by
    /// [`SessionConfig::head_timeout`] with phase `pong`.
    ///
    /// # Errors
    ///
    /// [`SessionError::SessionBusy`] while a request is in flight,
    /// [`SessionError::Timeouts`] with phase `pong`, and protocol errors for
    /// unexpected frames or a nonce mismatch on the final `PONG`.
    pub async fn ping(&mut self, nonce: u64) -> Result<u64, SessionError> {
        match self.state {
            State::Idle => {}
            State::InFlight { .. } => return Err(SessionError::SessionBusy),
            State::Unusable(reason) => return Err(SessionError::Unusable(reason)),
        }

        let ping = Ping { nonce };
        let frame = ping.to_frame().map_err(SessionError::encode)?;
        self.write_frame(&frame).await?;

        let timeout_duration = self.head_timeout;
        match timeout(timeout_duration, self.ping_reply(nonce)).await {
            Ok(Ok(())) => Ok(nonce),
            Ok(Err(err)) => {
                self.state = State::Unusable("ping exchange failed");
                Err(err)
            }
            Err(_) => {
                self.state = State::Unusable("pong timeout");
                Err(SessionError::Timeouts { phase: "pong" })
            }
        }
    }

    /// Reads frames until the `PONG` matching `nonce` arrives.
    async fn ping_reply(&mut self, nonce: u64) -> Result<(), SessionError> {
        loop {
            let frame = self.read_frame().await?;
            match frame.frame_type {
                FrameType::Pong => {
                    let pong = Pong::from_frame(&frame)?;
                    if pong.nonce == nonce {
                        return Ok(());
                    }
                }
                FrameType::Ping => {
                    let incoming = Ping::from_frame(&frame)?;
                    let answer = Pong {
                        nonce: incoming.nonce,
                    }
                    .to_frame()
                    .map_err(SessionError::encode)?;
                    self.write_frame(&answer).await?;
                }
                other => return Err(SessionError::unexpected(other, "PONG")),
            }
        }
    }

    fn ensure_idle(&self) -> Result<(), SessionError> {
        match self.state {
            State::Idle => Ok(()),
            State::InFlight { .. } => Err(SessionError::SessionBusy),
            State::Unusable(reason) => Err(SessionError::Unusable(reason)),
        }
    }

    fn check_request_features(&self, spec: &RequestSpec) -> Result<(), SessionError> {
        let features = self.negotiated.features;
        if spec.encoding == RequestEncoding::Dcz2 && !features.contains(Feature::DELTA) {
            return Err(SessionError::UnsupportedFeature(
                "encoding=dcz2 requires the DELTA feature".to_owned(),
            ));
        }
        if spec.flags.contains(RequestFlags::ACCEPT_DOWN_ZSTD)
            && !features.contains(Feature::DOWNLINK_ZSTD)
        {
            return Err(SessionError::UnsupportedFeature(
                "ACCEPT_DOWN_ZSTD requires DOWNLINK_ZSTD".to_owned(),
            ));
        }
        if spec.flags.contains(RequestFlags::RESUME_ENABLED) && !features.contains(Feature::RESUME)
        {
            return Err(SessionError::UnsupportedFeature(
                "RESUME_ENABLED requires the RESUME feature".to_owned(),
            ));
        }
        if spec.flags.contains(RequestFlags::IDEMPOTENT_REPLAY)
            && !features.contains(Feature::IDEMPOTENT_REPLAY)
        {
            return Err(SessionError::UnsupportedFeature(
                "IDEMPOTENT_REPLAY requires the IDEMPOTENT_REPLAY feature".to_owned(),
            ));
        }
        Ok(())
    }

    /// Enforces the negotiated request-size limits before anything is written.
    ///
    /// `HELLO_ACK.max_request_bytes` bounds the *plaintext* body and
    /// `max_frame` bounds the encoded `REQUEST` frame. Both are checked here so
    /// a request the server would reject is never half-written: the session
    /// stays idle and the caller can re-plan as identity or a smaller body.
    fn check_request_limits(&self, spec: &RequestSpec) -> Result<(), SessionError> {
        let body_len = spec.body.len() as u64;
        if body_len > self.negotiated.max_request_bytes {
            return Err(SessionError::protocol(format!(
                "request body of {body_len} bytes exceeds the negotiated max_request_bytes of {}",
                self.negotiated.max_request_bytes
            )));
        }
        // The encoded frame length is deterministic: the fixed fields, method,
        // path, header block and a u64 body length prefix all add up exactly.
        let header_block = spec.headers.encoded_len() as u64;
        let frame_len = Frame::HEADER_LEN as u64
            + 8
            + 32
            + 32
            + 32
            + 4
            + 1
            + 2
            + spec.method.len() as u64
            + 2
            + spec.path.len() as u64
            + 4
            + header_block
            + 8
            + body_len;
        if frame_len > u64::from(self.max_frame) {
            return Err(SessionError::protocol(format!(
                "encoded REQUEST of {frame_len} bytes exceeds the negotiated max_frame of {}",
                self.max_frame
            )));
        }
        Ok(())
    }

    pub(crate) fn head_timeout(&self) -> Duration {
        self.head_timeout
    }

    /// Longest silence tolerated while a response streams.
    #[must_use]
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Interval between heartbeat `PING`s during a quiet response.
    #[must_use]
    pub fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// Records a request-level `ERROR` as recoverable (the connection returns
    /// to idle) and every other error as fatal for this session.
    ///
    /// Only an `ERROR` naming the exchange actually in flight may return the
    /// session to idle (§4.7: "a request-level error ends that request; the
    /// connection remains usable"). An `ERROR` with any other non-zero
    /// `request_id` proves that a frame belonging to a different exchange was
    /// consumed, so the stream is desynchronized and the session must be
    /// closed.
    pub(crate) fn fail_exchange(&mut self, err: SessionError) -> SessionError {
        match &err {
            SessionError::Remote(frame) if frame.request_id != 0 => match self.state {
                State::InFlight { request_id } if request_id == frame.request_id => {
                    self.state = State::Idle;
                }
                _ => {
                    self.state = State::Unusable("ERROR frame carries a foreign request id");
                }
            },
            SessionError::DeltaMiss { .. } | SessionError::ResumeMiss { .. } => {
                self.state = State::Idle;
            }
            _ => self.state = State::Unusable("exchange failed"),
        }
        err
    }

    pub(crate) fn fail_unusable(&mut self, err: SessionError) -> SessionError {
        self.state = State::Unusable("malformed frame payload");
        err
    }

    /// Reads the next frame, answering `PING` and ignoring `PONG`.
    pub(crate) async fn read_frame_with_heartbeats(&mut self) -> Result<Frame, SessionError> {
        // Silence since the last frame on this exchange. A dead peer is
        // detected by `idle_timeout`; a live but quiet one is pinged every
        // `heartbeat_interval` so the peer can prove it is alive.
        let mut silent_since = Duration::ZERO;
        let mut awaiting_pong = false;
        loop {
            if silent_since >= self.idle_timeout {
                self.state = State::Unusable("idle timeout while waiting for a frame");
                return Err(SessionError::Timeouts { phase: "idle" });
            }
            let wait = self
                .heartbeat_interval
                .min(self.idle_timeout - silent_since);
            // The read future is only polled here; `read_frame` keeps every
            // received byte in `read_buf`, so dropping it on a heartbeat tick
            // cannot lose data.
            let frame = match tokio::time::timeout(wait, self.read_frame()).await {
                Ok(result) => result?,
                Err(_) => {
                    silent_since = silent_since.saturating_add(wait);
                    // One heartbeat at a time: only ping again once the
                    // previous PONG arrived (or the ping itself failed).
                    if !awaiting_pong {
                        self.send_heartbeat().await?;
                        awaiting_pong = true;
                    }
                    continue;
                }
            };
            silent_since = Duration::ZERO;
            match frame.frame_type {
                FrameType::Ping => {
                    let ping = Ping::from_frame(&frame)?;
                    let pong = Pong { nonce: ping.nonce }
                        .to_frame()
                        .map_err(SessionError::encode)?;
                    self.write_frame(&pong).await?;
                }
                FrameType::Pong => {
                    awaiting_pong = false;
                }
                _ => return Ok(frame),
            }
        }
    }

    /// Sends one heartbeat `PING` without waiting for the `PONG`.
    ///
    /// The matching `PONG` is consumed by [`Self::read_frame_with_heartbeats`]
    /// on a later read, so a quiet-but-alive peer only costs one extra frame
    /// per interval.
    async fn send_heartbeat(&mut self) -> Result<(), SessionError> {
        let ping = Ping {
            nonce: self.next_nonce(),
        };
        let frame = ping.to_frame().map_err(SessionError::encode)?;
        self.write_frame(&frame).await
    }

    /// Monotonic nonce source for heartbeat pings.
    fn next_nonce(&mut self) -> u64 {
        self.nonce = self.nonce.wrapping_add(1);
        self.nonce
    }

    /// Reads one frame from the buffered stream.
    ///
    /// The returned payload is a zero-copy slice of the internal read buffer.
    async fn read_frame(&mut self) -> Result<Frame, SessionError> {
        loop {
            let header_len = self.read_buf.len().min(Frame::HEADER_LEN);
            let total =
                match Frame::decode_prefix_with_limit(&self.read_buf[..header_len], self.max_frame)
                {
                    Ok((_, consumed)) => consumed,
                    Err(DecodeError::TruncatedHeader { .. }) => Frame::HEADER_LEN,
                    Err(DecodeError::TruncatedPayload { declared, .. }) => {
                        let payload = usize::try_from(declared).map_err(|_| {
                            SessionError::Frame(DecodeError::PayloadTooLarge {
                                len: declared,
                                max: self.max_frame,
                            })
                        })?;
                        Frame::HEADER_LEN
                            .checked_add(payload)
                            .ok_or_else(|| SessionError::protocol("frame length overflow"))?
                    }
                    Err(err) => return Err(SessionError::Frame(err)),
                };

            if self.read_buf.len() >= total {
                let bytes = self.read_buf.split_to(total).freeze();
                let frame = Frame::decode_bytes(&bytes, &self.decode_limits())?;
                return Ok(frame);
            }

            if self.read_buf.capacity() - self.read_buf.len() < READ_RESERVE {
                self.read_buf.reserve(READ_RESERVE);
            }
            let read = self.stream.read_buf(&mut self.read_buf).await?;
            if read == 0 {
                return Err(SessionError::ConnectionClosed);
            }
        }
    }

    /// Writes one frame through the reused outbound buffer.
    ///
    /// The session is marked `Unusable` for the whole write and restored
    /// afterwards. `write_all` may have emitted a prefix of the frame when it
    /// fails, and the future may also be cancelled mid-write by an outer
    /// `select!`; either way the frame stream is desynchronized from that
    /// point on. Because the state is *already* `Unusable` when the await
    /// starts, a dropped future cannot leave a half-written frame behind a
    /// session that still claims to be `Idle`.
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), SessionError> {
        if frame.payload_len() > self.max_frame as usize {
            return Err(SessionError::protocol(format!(
                "outbound frame payload {} exceeds negotiated max_frame {}",
                frame.payload_len(),
                self.max_frame
            )));
        }
        self.write_buf.clear();
        frame
            .encode_into(&mut self.write_buf)
            .map_err(SessionError::encode)?;
        let state_before = self.state;
        self.state = State::Unusable("a frame write is in progress or failed");
        // A peer that stops reading (TCP zero window, QUIC flow control, a
        // wedged proxy) would otherwise park `write_all` forever, and the
        // heartbeat path would never return to the read loop, so
        // `idle_timeout` could not fire. `WIRE_WRITE_TIMEOUT` bounds one frame.
        let write_timeout = self.write_timeout;
        let write = async {
            self.stream.write_all(&self.write_buf).await?;
            self.stream.flush().await
        };
        match timeout(write_timeout, write).await {
            Ok(Ok(())) => {
                self.state = state_before;
                Ok(())
            }
            // A prefix of the frame may already be on the wire; the session
            // must stay unusable for every later operation.
            Ok(Err(err)) => Err(SessionError::Io(err)),
            Err(_) => Err(SessionError::Timeouts {
                phase: "frame write",
            }),
        }
    }

    fn decode_limits(&self) -> DecodeLimits {
        DecodeLimits::new(
            self.max_frame,
            DEFAULT_MAX_HEADER_BLOCK,
            DEFAULT_MAX_HEADER_COUNT,
        )
    }
}

/// State helpers usable without the stream trait bounds (the reader's `Drop`
/// impl calls them).
impl<S> Session<S> {
    /// Marks the session idle.
    pub(crate) fn mark_idle(&mut self) {
        self.state = State::Idle;
    }

    /// Marks the session unusable.
    pub(crate) fn mark_unusable(&mut self, reason: &'static str) {
        self.state = State::Unusable(reason);
    }

    /// Marks the session unusable after a reader was dropped early.
    pub(crate) fn mark_unusable_dropped(&mut self) {
        self.state = State::Unusable("response reader dropped before the response ended");
    }
}

#[cfg(test)]
mod tests {
    //! Deterministic state-machine tests over a scripted in-memory stream.
    //!
    //! They assert the rule from the crate-level cancellation-safety notes:
    //! a failed write, a foreign `ERROR`/`DELTA_MISS`, or an interrupted
    //! exchange must leave the session `Unusable`, never `Idle` with an
    //! unknown frame position.

    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use r9842_wire::{
        AuthMode, DEFAULT_MAX_REQUEST_BYTES, DeltaMiss, EncodePayload, ErrorCode, ErrorFrame,
        Frame, Headers, RequestEncoding, RequestFlags, ResponseEncoding, ResumeFlags,
    };
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    use super::*;
    use crate::types::{Negotiated, ResumeSpec};

    /// Scripted duplex stream: inbound frames, recorded outbound bytes, and
    /// injectable write failures.
    #[derive(Debug)]
    struct MockStream {
        inbound: Vec<u8>,
        written: Vec<u8>,
        /// Remaining byte budget for writes; `None` = unlimited.
        write_budget: Option<usize>,
        /// Whether `flush` fails (a write that never completes on the wire).
        fail_flush: bool,
        /// Allow this many successful writes, then keep `poll_write`
        /// `Pending` forever (a peer that stopped reading: TCP zero window).
        /// `Some(0)` stalls the very first write.
        stall_writes_after: Option<usize>,
        /// Whether `poll_read` stays `Pending` forever (a silent peer).
        stall_reads: bool,
    }

    impl MockStream {
        fn with_inbound(frames: &[Frame]) -> Self {
            let mut inbound = Vec::new();
            for frame in frames {
                inbound.extend_from_slice(&frame.encode().expect("encode test frame"));
            }
            Self {
                inbound,
                written: Vec::new(),
                write_budget: None,
                fail_flush: false,
                stall_writes_after: None,
                stall_reads: false,
            }
        }

        fn failing_writes() -> Self {
            Self {
                inbound: Vec::new(),
                written: Vec::new(),
                write_budget: Some(0),
                fail_flush: false,
                stall_writes_after: None,
                stall_reads: false,
            }
        }

        /// A peer that reads nothing (writes stay pending) and says nothing.
        fn wedged() -> Self {
            Self {
                inbound: Vec::new(),
                written: Vec::new(),
                write_budget: None,
                fail_flush: false,
                stall_writes_after: Some(0),
                stall_reads: true,
            }
        }
    }

    impl AsyncRead for MockStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.stall_reads {
                return Poll::Pending;
            }
            if self.inbound.is_empty() {
                // EOF: the session reports ConnectionClosed.
                return Poll::Ready(Ok(()));
            }
            let take = buf.remaining().min(self.inbound.len());
            let rest = self.inbound.split_off(take);
            let head = std::mem::replace(&mut self.inbound, rest);
            buf.put_slice(&head);
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for MockStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            if let Some(remaining_writes) = self.stall_writes_after {
                if remaining_writes == 0 {
                    return Poll::Pending;
                }
                self.stall_writes_after = Some(remaining_writes - 1);
            }
            match self.write_budget {
                Some(0) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "mock stream refuses writes",
                ))),
                Some(remaining) => {
                    let take = remaining.min(bytes.len());
                    self.written.extend_from_slice(&bytes[..take]);
                    self.write_budget = Some(remaining - take);
                    Poll::Ready(Ok(take))
                }
                None => {
                    self.written.extend_from_slice(bytes);
                    Poll::Ready(Ok(bytes.len()))
                }
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.fail_flush {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "mock flush never completes",
                )));
            }
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn session_over(stream: MockStream, features: Feature) -> Session<MockStream> {
        Session {
            stream,
            read_buf: BytesMut::with_capacity(64 * 1024),
            write_buf: Vec::with_capacity(4 * 1024),
            state: State::Idle,
            head_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(120),
            heartbeat_interval: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            max_frame: DEFAULT_MAX_FRAME,
            nonce: 0,
            negotiated: Negotiated {
                features,
                max_frame: DEFAULT_MAX_FRAME,
                max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
                resume_ttl_secs: 600,
                auth_mode: AuthMode::Anonymous,
            },
            server_name: "mock".to_owned(),
        }
    }

    fn request_spec(id: u64) -> RequestSpec {
        RequestSpec {
            request_id: id,
            idem_key: [0x11; 32],
            result_id: [0x22; 32],
            base_id: None,
            encoding: RequestEncoding::Identity,
            method: "GET".to_owned(),
            path: "/sse".to_owned(),
            headers: Headers::new(),
            body: bytes::Bytes::new(),
            flags: RequestFlags::NONE,
        }
    }

    fn resume_spec(id: u64) -> ResumeSpec {
        ResumeSpec {
            request_id: id,
            idem_key: [0x11; 32],
            from: 0,
            event_id: String::new(),
            flags: ResumeFlags::NONE,
        }
    }

    /// Asserts the session is closed for every later operation.
    async fn assert_unusable(session: &mut Session<MockStream>, expected: &str) {
        match session.request(request_spec(90)).await {
            Err(SessionError::Unusable(_)) => {}
            other => panic!("expected Unusable({expected}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn failed_write_leaves_the_session_unusable() {
        let mut session = session_over(MockStream::failing_writes(), Feature::NONE);
        let error = session.cancel(7, true).await.expect_err("write must fail");
        assert!(matches!(error, SessionError::Io(_)), "{error:?}");
        // A later request must be refused, not queued behind a partial frame.
        assert_unusable(&mut session, "cancel write failure").await;
        // `ping` must refuse too (it checks the same state).
        assert!(matches!(
            session.ping(1).await,
            Err(SessionError::Unusable(_))
        ));
    }

    #[tokio::test]
    async fn a_write_that_fails_after_a_prefix_keeps_the_session_unusable() {
        let mut stream = MockStream::with_inbound(&[]);
        // Allow one byte of the CANCEL frame, then fail: a half frame is on
        // the wire, so the session can never be reused.
        stream.write_budget = Some(1);
        let mut session = session_over(stream, Feature::NONE);
        let error = session.cancel(7, true).await.expect_err("write must fail");
        assert!(matches!(error, SessionError::Io(_)), "{error:?}");
        assert_unusable(&mut session, "partial write").await;
    }

    #[tokio::test]
    async fn a_failed_flush_keeps_the_session_unusable() {
        let mut stream = MockStream::with_inbound(&[]);
        stream.fail_flush = true;
        let mut session = session_over(stream, Feature::NONE);
        let error = session.ping(5).await.expect_err("flush must fail");
        assert!(matches!(error, SessionError::Io(_)), "{error:?}");
        assert_unusable(&mut session, "flush failure").await;
    }

    #[tokio::test]
    async fn an_error_for_a_foreign_request_id_closes_the_session() {
        // The server answers REQUEST 7 with an ERROR naming request 9: a frame
        // from another exchange was consumed, so idle is not safe.
        let error_frame = ErrorFrame::new(9, ErrorCode::BadFrame, "foreign".to_owned())
            .to_frame()
            .expect("error frame");
        let mut session = session_over(MockStream::with_inbound(&[error_frame]), Feature::NONE);
        let error = session
            .request(request_spec(7))
            .await
            .expect_err("foreign ERROR");
        assert!(matches!(error, SessionError::Remote(_)), "{error:?}");
        assert_unusable(&mut session, "foreign ERROR").await;
    }

    #[tokio::test]
    async fn an_error_for_the_in_flight_request_returns_the_session_to_idle() {
        // Control case: the ERROR names the exchange in flight, so §4.7 lets
        // the connection carry another request.
        let error_frame = ErrorFrame::new(7, ErrorCode::InvalidRequest, "bad".to_owned())
            .to_frame()
            .expect("error frame");
        let head = ResponseHead {
            request_id: 8,
            status: 200,
            flags: r9842_wire::ResponseFlags::NONE,
            encoding: ResponseEncoding::Identity,
            body_len: 0,
            headers: Headers::new(),
        }
        .to_frame()
        .expect("head frame");
        let end = r9842_wire::ResponseEnd {
            request_id: 8,
            body_written: 0,
        }
        .to_frame()
        .expect("end frame");
        let mut session = session_over(
            MockStream::with_inbound(&[error_frame, head, end]),
            Feature::NONE,
        );
        let error = session
            .request(request_spec(7))
            .await
            .expect_err("request-level ERROR");
        assert!(matches!(error, SessionError::Remote(_)), "{error:?}");
        // The next request must go through (no Unusable).
        let _reader = session
            .request(request_spec(8))
            .await
            .expect("second request");
    }

    #[tokio::test]
    async fn a_delta_miss_for_a_foreign_request_id_closes_the_session() {
        let miss = DeltaMiss { request_id: 999 }
            .to_frame()
            .expect("miss frame");
        let mut session = session_over(MockStream::with_inbound(&[miss]), Feature::NONE);
        let error = session
            .request(request_spec(7))
            .await
            .expect_err("foreign DELTA_MISS");
        assert!(matches!(error, SessionError::Protocol(_)), "{error:?}");
        assert_unusable(&mut session, "foreign DELTA_MISS").await;
    }

    #[tokio::test]
    async fn a_delta_miss_for_a_foreign_resume_id_closes_the_session() {
        let miss = DeltaMiss { request_id: 999 }
            .to_frame()
            .expect("miss frame");
        let mut session = session_over(MockStream::with_inbound(&[miss]), Feature::RESUME);
        let error = match session.resume(resume_spec(7)).await {
            Err(error) => error,
            Ok(_) => panic!("a foreign DELTA_MISS must fail the resume"),
        };
        assert!(matches!(error, SessionError::Protocol(_)), "{error:?}");
        assert_unusable(&mut session, "foreign resume DELTA_MISS").await;
    }

    /// A session whose write timeout is short enough for tests.
    fn with_write_timeout(
        mut session: Session<MockStream>,
        write_timeout: Duration,
    ) -> Session<MockStream> {
        session.write_timeout = write_timeout;
        session
    }

    #[tokio::test]
    async fn a_stalled_write_times_out_instead_of_parking_forever() {
        // The peer stops reading: `poll_write` stays Pending, so without the
        // deadline `cancel` would hang forever.
        let mut session = with_write_timeout(
            session_over(MockStream::wedged(), Feature::NONE),
            Duration::from_millis(50),
        );
        let error = session
            .cancel(7, true)
            .await
            .expect_err("a stalled write must time out");
        match error {
            SessionError::Timeouts { phase } => assert_eq!(phase, "frame write"),
            other => panic!("expected Timeouts(frame write), got {other:?}"),
        }
        assert_unusable(&mut session, "stalled write").await;
    }

    #[tokio::test]
    async fn a_stalled_heartbeat_write_cannot_park_the_read_loop() {
        // The regression this batch exists for: a server PING arrives while
        // the peer also stopped reading, so answering it must not block the
        // read loop past the write deadline. The first write (the client's
        // own PING) succeeds; the PONG answer then stalls. Before the fix this
        // hung forever because nothing bounded the PONG write.
        let ping = r9842_wire::Ping { nonce: 0x1234 }
            .to_frame()
            .expect("ping frame");
        let mut stream = MockStream::with_inbound(&[ping]);
        stream.stall_writes_after = Some(1);
        let mut session = with_write_timeout(
            session_over(stream, Feature::NONE),
            Duration::from_millis(50),
        );
        let error = session
            .ping(7)
            .await
            .expect_err("the PONG write must be bounded");
        assert!(
            matches!(error, SessionError::Timeouts { phase } if phase == "frame write"),
            "{error:?}"
        );
        assert_unusable(&mut session, "stalled pong").await;
    }

    #[tokio::test]
    async fn the_write_deadline_does_not_affect_a_live_peer() {
        // Sanity: a live peer that answers the PING normally must not be
        // affected by the new bound.
        let pong = r9842_wire::Pong { nonce: 7 }.to_frame().expect("pong");
        let mut session = session_over(MockStream::with_inbound(&[pong]), Feature::NONE);
        assert_eq!(session.ping(7).await.expect("ping succeeds"), 7);
    }
}
