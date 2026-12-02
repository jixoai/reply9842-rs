//! Session state machine: framing, HELLO, request/resume/cancel/ping.
//!
//! See the crate-level documentation for lifecycle and cancellation rules.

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
        self.write_frame(&frame).await?;
        self.state = State::InFlight {
            request_id: spec.request_id,
        };

        let timeout_duration = self.head_timeout;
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
                ))
            }
            FrameType::DeltaMiss => {
                let miss = match DeltaMiss::from_frame(&frame) {
                    Ok(miss) => miss,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                self.state = State::Idle;
                if miss.request_id != spec.request_id {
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
                    reader: ResponseReader::new(self, spec.request_id, head, encoding, spec.from),
                })
            }
            FrameType::DeltaMiss => {
                let miss = match DeltaMiss::from_frame(&frame) {
                    Ok(miss) => miss,
                    Err(err) => return Err(self.fail_unusable(SessionError::Frame(err))),
                };
                self.state = State::Idle;
                if miss.request_id != spec.request_id {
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
    pub(crate) fn fail_exchange(&mut self, err: SessionError) -> SessionError {
        match &err {
            SessionError::Remote(frame) if frame.request_id != 0 => {
                self.state = State::Idle;
            }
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
        self.stream.write_all(&self.write_buf).await?;
        self.stream.flush().await?;
        Ok(())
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
