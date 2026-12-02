//! Wire-level session adapter.
//!
//! `docs/phase1-contracts.md` assigns HELLO/framing/one-request-at-a-time
//! exchange to `r9842-session`, which is being built in parallel and is not in
//! this worktree yet. So that the client can be compiled and tested now, this
//! module implements the same *client-facing* contract over [`r9842_wire`] plus
//! any `AsyncRead + AsyncWrite` stream:
//!
//! - [`Session::handshake`] sends `HELLO` and reads `HELLO_ACK`;
//! - [`Session::request`] sends `REQUEST` and returns a [`ResponseReader`];
//! - [`Session::resume`] sends `RESUME` and reads `RESUME_INFO`/`DELTA_MISS`;
//! - [`Session::cancel`] sends `CANCEL`;
//! - [`Session::ping`] sends `PING` and reads `PONG`.
//!
//! Reads are cancellation-safe from the caller's perspective: bytes only enter
//! the session buffer after a successful socket read, and a partially decoded
//! frame stays buffered until the rest arrives. Dropping a reader mid-response
//! leaves unread frames in the socket, so the client treats such a session as
//! unusable and closes it — the same rule the contract states for
//! `r9842-session`.
//!
//! Integration note: when `r9842-session` merges, the pipeline's
//! `tunnel` module should call `Session<S>` directly and this file becomes
//! redundant. Everything above `tunnel` already talks only to this surface.

use std::time::Duration;

use bytes::{Bytes, BytesMut};
use r9842_codec::BaseId;
use r9842_wire::{
    Cancel, DecodePayload, EncodePayload, Feature, Frame, FrameType, Headers, Hello, HelloAck,
    Ping, Pong, Request, RequestEncoding, RequestFlags, ResponseChunk, ResponseEncoding,
    ResponseEnd, ResponseHead, Resume, ResumeFlags, ResumeInfo, ResumeInfoFlags,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::error::SessionError;

/// Client identity sent in `HELLO`.
pub const CLIENT_NAME: &str = concat!("r9842-client/", env!("CARGO_PKG_VERSION"));

/// Feature bits this client can implement in Phase 1.
///
/// `RESUME` is wired. `DELTA` and `DOWNLINK_ZSTD` are not implemented yet, so
/// they are not advertised: a negotiated bit the client cannot honour would
/// invite responses it must then decode or reject.
pub const CLIENT_FEATURES: Feature = Feature::RESUME;

/// Default response-head deadline (`docs/wire-v3.md` §9).
pub const DEFAULT_HEAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Upper bound on the session read buffer before a failure is declared.
pub const MAX_BUFFER_BYTES: usize = 64 * 1024 * 1024;

/// Configuration for one tunnel session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Token carried in `HELLO`; `None` sends an empty blob.
    pub auth_token: Option<Vec<u8>>,
    /// Feature bits the client supports.
    pub features: Feature,
    /// Largest frame payload the client accepts.
    pub max_frame: u32,
    /// Client identifier sent in `HELLO`.
    pub client_name: String,
    /// Response-head deadline.
    pub head_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            features: CLIENT_FEATURES,
            max_frame: r9842_wire::DEFAULT_MAX_FRAME,
            client_name: CLIENT_NAME.to_owned(),
            head_timeout: DEFAULT_HEAD_TIMEOUT,
        }
    }
}

/// A `REQUEST` ready to be written.
#[derive(Debug, Clone)]
pub struct RequestSpec {
    /// Non-zero request id, unique among in-flight requests.
    pub request_id: u64,
    /// BLAKE3-256 over the request identity.
    pub idem_key: [u8; 32],
    /// BLAKE3-256 of the plaintext body.
    pub result_id: BaseId,
    /// Base body id when `encoding=dcz2`; `None` for identity/zstd.
    pub base_id: Option<BaseId>,
    /// Body encoding.
    pub encoding: RequestEncoding,
    /// HTTP method.
    pub method: String,
    /// Origin-form path including query.
    pub path: String,
    /// Filtered request headers.
    pub headers: Headers,
    /// Encoded body bytes.
    pub body: Bytes,
    /// Per-request flags.
    pub flags: RequestFlags,
}

/// A `RESUME` ready to be written.
#[derive(Debug, Clone)]
pub struct ResumeSpec {
    /// New non-zero request id for the resumed stream.
    pub request_id: u64,
    /// Identity of the logical request.
    pub idem_key: [u8; 32],
    /// Plaintext bytes already delivered downstream.
    pub from: u64,
    /// Last SSE event id, empty when unknown.
    pub event_id: String,
    /// Resume flags.
    pub flags: ResumeFlags,
}

/// Outcome of a `RESUME`, borrowing the session for the continued stream.
pub enum ResumeOutcome<'a, S> {
    /// The server retains the response. `info.status != 0` means the head was
    /// already known before the disconnect (the reader is then already
    /// `Headed`); otherwise a `RESPONSE_HEAD` with the same request id follows.
    Info {
        /// Decoded `RESUME_INFO`.
        info: ResumeInfo,
        /// Reader positioned for the remaining chunks.
        reader: Box<ResponseReader<'a, S>>,
    },
    /// The retention is gone; the caller must re-issue the full request.
    Miss {
        /// Request id that missed.
        request_id: u64,
    },
}

/// One framed tunnel session over a byte stream.
pub struct Session<S> {
    io: S,
    buffer: Bytes,
    features: Feature,
    max_frame: u32,
    head_timeout: Duration,
    /// Set once a read/decode failure left the frame stream desynchronized.
    broken: bool,
    /// True while a [`ResponseReader`] borrows the session.
    busy: bool,
    /// Total bytes read from the tunnel socket.
    bytes_read: u64,
    /// Total bytes written to the tunnel socket.
    bytes_written: u64,
    /// Encoded bytes of every frame decoded so far (response wire accounting).
    wire_consumed: u64,
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    /// Sends `HELLO` (protocol 3) and validates `HELLO_ACK`.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::AuthFailed`] for `1004`/`1005`, `Remote` for
    /// other `ERROR` frames, and `Protocol`/`Frame` for malformed replies.
    pub async fn handshake(mut io: S, cfg: SessionConfig) -> Result<Self, SessionError> {
        let hello = Hello {
            protocol_version: r9842_wire::PROTOCOL_VERSION,
            client: cfg.client_name,
            features: cfg.features,
            max_frame: cfg.max_frame,
            auth_token: cfg.auth_token.map(Bytes::from).unwrap_or_default(),
        };
        let frame = hello
            .to_frame()
            .map_err(|source| SessionError::Encode { source })?;
        let encoded = encode_frame(&frame)?;
        io.write_all(&encoded).await?;
        io.flush().await?;

        let mut session = Self {
            io,
            buffer: Bytes::new(),
            features: Feature::NONE,
            max_frame: cfg.max_frame,
            head_timeout: cfg.head_timeout,
            broken: false,
            busy: false,
            bytes_read: 0,
            bytes_written: encoded.len() as u64,
            wire_consumed: 0,
        };
        let frame = timeout(session.head_timeout, session.read_frame_untracked())
            .await
            .map_err(|_| SessionError::Timeout { phase: "HELLO_ACK" })??;
        match frame.frame_type {
            FrameType::HelloAck => {
                let ack = HelloAck::from_frame(&frame)
                    .map_err(|source| SessionError::Frame { source })?;
                session.features = ack.features.intersection(cfg.features);
                session.max_frame = ack.max_frame;
                Ok(session)
            }
            FrameType::Error => {
                let error = r9842_wire::ErrorFrame::from_frame(&frame)
                    .map_err(|source| SessionError::Frame { source })?;
                Err(remote_error(error))
            }
            other => Err(SessionError::Protocol {
                message: format!("expected HELLO_ACK, got {other}"),
            }),
        }
    }

    /// Feature set negotiated with the server.
    #[must_use]
    pub fn features(&self) -> Feature {
        self.features
    }

    /// Largest frame payload accepted by both peers.
    #[must_use]
    pub fn max_frame(&self) -> u32 {
        self.max_frame
    }

    /// Whether an earlier failure desynchronized the frame stream.
    #[must_use]
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Total bytes read from the tunnel so far.
    #[must_use]
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Total bytes written to the tunnel so far.
    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Encoded bytes of all frames decoded so far.
    #[must_use]
    pub fn wire_consumed(&self) -> u64 {
        self.wire_consumed
    }

    /// Writes one frame, tracking socket bytes.
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), SessionError> {
        let encoded = encode_frame(frame)?;
        let len = encoded.len() as u64;
        self.io.write_all(&encoded).await?;
        self.io.flush().await?;
        self.bytes_written = self.bytes_written.saturating_add(len);
        Ok(())
    }

    /// Sends `REQUEST` and returns a reader positioned before the head.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::SessionBusy`] if another reader is alive; I/O
    /// and encoding failures otherwise.
    pub async fn request(
        &mut self,
        spec: RequestSpec,
    ) -> Result<ResponseReader<'_, S>, SessionError> {
        if self.busy {
            return Err(SessionError::SessionBusy);
        }
        let request = Request {
            request_id: spec.request_id,
            idem_key: spec.idem_key,
            result_id: *spec.result_id.as_array(),
            base_id: spec.base_id.map(|id| *id.as_array()).unwrap_or([0u8; 32]),
            flags: spec.flags,
            encoding: spec.encoding,
            method: spec.method,
            path: spec.path,
            headers: spec.headers,
            body: spec.body,
        };
        let frame = request
            .to_frame()
            .map_err(|source| SessionError::Encode { source })?;
        let up_wire_before = self.bytes_written;
        self.write_frame(&frame).await?;
        self.busy = true;
        Ok(ResponseReader::new(
            self,
            spec.request_id,
            spec.idem_key,
            self.bytes_written.saturating_sub(up_wire_before),
            self.wire_consumed,
        ))
    }

    /// Sends `RESUME` and reads `RESUME_INFO` or `DELTA_MISS`.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::SessionBusy`] if another reader is alive,
    /// `Protocol` for unexpected frames, `Remote`/`AuthFailed` for `ERROR`
    /// frames. A `DELTA_MISS` reply is an [`ResumeOutcome::Miss`], not an
    /// error, because the caller must re-issue rather than fail.
    pub async fn resume(&mut self, spec: ResumeSpec) -> Result<ResumeOutcome<'_, S>, SessionError> {
        if self.busy {
            return Err(SessionError::SessionBusy);
        }
        let resume = Resume {
            request_id: spec.request_id,
            idem_key: spec.idem_key,
            from: spec.from,
            event_id: spec.event_id.clone(),
            flags: spec.flags,
        };
        let frame = resume
            .to_frame()
            .map_err(|source| SessionError::Encode { source })?;
        self.write_frame(&frame).await?;

        let frame = self.read_frame_with_deadline().await?;
        match frame.frame_type {
            FrameType::ResumeInfo => {
                let info = ResumeInfo::from_frame(&frame)
                    .map_err(|source| SessionError::Frame { source })?;
                if info.request_id != spec.request_id {
                    return Err(SessionError::Protocol {
                        message: format!(
                            "RESUME_INFO belongs to {}, expected {}",
                            info.request_id, spec.request_id
                        ),
                    });
                }
                // The head is only "already known" when the server reports a
                // status; otherwise the reader waits for RESPONSE_HEAD.
                let head = if info.status != 0 {
                    let encoding = if info.flags.contains(ResumeInfoFlags::COMPRESSED) {
                        ResponseEncoding::Zstd
                    } else {
                        ResponseEncoding::Identity
                    };
                    Some(ResponseHead {
                        request_id: info.request_id,
                        status: info.status,
                        flags: r9842_wire::ResponseFlags::NONE,
                        encoding,
                        body_len: -1,
                        headers: info.headers.clone(),
                    })
                } else {
                    None
                };
                let wire_start = self.wire_consumed;
                self.busy = true;
                Ok(ResumeOutcome::Info {
                    info,
                    reader: Box::new(ResponseReader {
                        session: self,
                        request_id: spec.request_id,
                        idem_key: spec.idem_key,
                        head,
                        cursor: CursorTracker::new(spec.from, spec.event_id),
                        finished: false,
                        up_wire: 0,
                        wire_start,
                    }),
                })
            }
            FrameType::DeltaMiss => {
                let miss = r9842_wire::DeltaMiss::from_frame(&frame)
                    .map_err(|source| SessionError::Frame { source })?;
                Ok(ResumeOutcome::Miss {
                    request_id: miss.request_id,
                })
            }
            FrameType::Error => {
                let error = r9842_wire::ErrorFrame::from_frame(&frame)
                    .map_err(|source| SessionError::Frame { source })?;
                Err(remote_error(error))
            }
            other => Err(SessionError::Protocol {
                message: format!("expected RESUME_INFO or DELTA_MISS, got {other}"),
            }),
        }
    }

    /// Sends `CANCEL` and marks the session unusable for further requests.
    ///
    /// Cancel does not wait for an acknowledgement; a `keep_upstream=1` cancel
    /// leaves the request in the server's resume region.
    ///
    /// # Errors
    ///
    /// Returns an I/O/encoding error; the caller reports it as a request
    /// failure but need not retry.
    pub async fn cancel(
        &mut self,
        request_id: u64,
        keep_upstream: bool,
    ) -> Result<(), SessionError> {
        let cancel = Cancel {
            request_id,
            keep_upstream,
        };
        let frame = cancel
            .to_frame()
            .map_err(|source| SessionError::Encode { source })?;
        self.write_frame(&frame).await?;
        self.busy = false;
        self.broken = true;
        Ok(())
    }

    /// Sends `PING` and returns the echoed nonce.
    ///
    /// # Errors
    ///
    /// Returns `Protocol` for a mismatched nonce, `Remote` for `ERROR` frames.
    pub async fn ping(&mut self, nonce: u64) -> Result<u64, SessionError> {
        let ping = Ping { nonce };
        let frame = ping
            .to_frame()
            .map_err(|source| SessionError::Encode { source })?;
        self.write_frame(&frame).await?;
        let frame = self.read_frame_with_deadline().await?;
        match frame.frame_type {
            FrameType::Pong => {
                let pong =
                    Pong::from_frame(&frame).map_err(|source| SessionError::Frame { source })?;
                if pong.nonce != nonce {
                    return Err(SessionError::Protocol {
                        message: "PONG nonce does not match PING".to_owned(),
                    });
                }
                Ok(pong.nonce)
            }
            FrameType::Error => {
                let error = r9842_wire::ErrorFrame::from_frame(&frame)
                    .map_err(|source| SessionError::Frame { source })?;
                Err(remote_error(error))
            }
            other => Err(SessionError::Protocol {
                message: format!("expected PONG, got {other}"),
            }),
        }
    }

    /// Releases the session after a completed exchange.
    fn release(&mut self) {
        self.busy = false;
    }

    fn decode_limits(&self) -> r9842_wire::DecodeLimits {
        r9842_wire::DecodeLimits {
            max_frame: self.max_frame,
            ..r9842_wire::DecodeLimits::default()
        }
    }

    /// Reads one frame, tracking socket bytes.
    async fn read_frame(&mut self) -> Result<Frame, SessionError> {
        self.read_frame_tracked(true).await
    }

    async fn read_frame_untracked(&mut self) -> Result<Frame, SessionError> {
        self.read_frame_tracked(false).await
    }

    async fn read_frame_tracked(&mut self, track: bool) -> Result<Frame, SessionError> {
        if self.broken {
            return Err(SessionError::Closed);
        }
        loop {
            let limits = self.decode_limits();
            match Frame::decode_prefix_bytes(&self.buffer, &limits) {
                Ok((frame, consumed)) => {
                    self.buffer = self.buffer.slice(consumed..);
                    self.wire_consumed = self.wire_consumed.saturating_add(consumed as u64);
                    return Ok(frame);
                }
                Err(error) if error.is_incomplete() => {
                    if self.buffer.len() >= MAX_BUFFER_BYTES {
                        self.broken = true;
                        return Err(SessionError::Protocol {
                            message: format!(
                                "frame buffer exceeded {MAX_BUFFER_BYTES} bytes without a whole frame"
                            ),
                        });
                    }
                    let mut chunk = BytesMut::with_capacity(16 * 1024);
                    let read = self.io.read_buf(&mut chunk).await?;
                    if read == 0 {
                        self.broken = true;
                        return Err(SessionError::Closed);
                    }
                    if track {
                        self.bytes_read = self.bytes_read.saturating_add(read as u64);
                    }
                    let mut merged =
                        BytesMut::with_capacity(self.buffer.len().saturating_add(read));
                    merged.extend_from_slice(&self.buffer);
                    merged.extend_from_slice(&chunk);
                    self.buffer = merged.freeze();
                }
                Err(source) => {
                    self.broken = true;
                    return Err(SessionError::Frame { source });
                }
            }
        }
    }

    /// Reads one frame with the head deadline.
    async fn read_frame_with_deadline(&mut self) -> Result<Frame, SessionError> {
        let deadline = self.head_timeout;
        match timeout(deadline, self.read_frame()).await {
            Ok(result) => result,
            Err(_) => {
                self.broken = true;
                Err(SessionError::Timeout {
                    phase: "response head",
                })
            }
        }
    }
}

fn remote_error(frame: r9842_wire::ErrorFrame) -> SessionError {
    match frame.code {
        r9842_wire::ErrorCode::AuthFailed | r9842_wire::ErrorCode::AuthRequired => {
            SessionError::AuthFailed
        }
        r9842_wire::ErrorCode::UnsupportedFeature => SessionError::UnsupportedFeature {
            message: frame.message.clone(),
        },
        _ if frame.request_id != 0 => SessionError::Remote {
            frame: frame.clone(),
        },
        _ => SessionError::Remote { frame },
    }
}

fn encode_frame(frame: &Frame) -> Result<Bytes, SessionError> {
    frame
        .encode()
        .map_err(|source| SessionError::Encode { source })
}

/// Tracks the SSE `id:` cursor and plaintext offset while chunks stream.
///
/// A chunk boundary is **not** a line boundary: a partial trailing line is
/// carried in `pending` until its newline arrives, so `id: 13` split across two
/// chunks still updates the cursor. This mirrors what a downstream SSE client
/// sees, where the same bytes arrive in one piece.
struct CursorTracker {
    plaintext: u64,
    id: String,
    pending: Vec<u8>,
}

impl CursorTracker {
    fn new(plaintext: u64, id: String) -> Self {
        Self {
            plaintext,
            id,
            pending: Vec::new(),
        }
    }

    /// Applies one plaintext chunk.
    fn apply(&mut self, data: &[u8]) {
        self.plaintext = self.plaintext.saturating_add(data.len() as u64);
        let pending = std::mem::take(&mut self.pending);
        let mut line_start = 0usize;
        if !pending.is_empty() {
            match data.iter().position(|&byte| byte == b'\n') {
                Some(newline) => {
                    let mut line = pending;
                    line.extend_from_slice(&data[..newline]);
                    self.record_line(&line);
                    line_start = newline + 1;
                }
                None => {
                    let mut line = pending;
                    line.extend_from_slice(data);
                    self.pending = line;
                    return;
                }
            }
        }
        for (index, byte) in data.iter().enumerate().skip(line_start) {
            if *byte != b'\n' {
                continue;
            }
            self.record_line(&data[line_start..index]);
            line_start = index + 1;
        }
        if line_start < data.len() {
            self.pending = data[line_start..].to_vec();
        }
    }

    fn record_line(&mut self, line: &[u8]) {
        if let Some(rest) = line.strip_prefix(b"id:") {
            let value = trim_spaces(rest);
            if let Ok(text) = std::str::from_utf8(value) {
                self.id = text.to_owned();
            }
        }
    }
}

fn trim_spaces(mut value: &[u8]) -> &[u8] {
    while let Some(first) = value.first() {
        if *first != b' ' {
            break;
        }
        value = &value[1..];
    }
    value
}

/// A reader for one in-flight response; borrows the session.
pub struct ResponseReader<'a, S> {
    session: &'a mut Session<S>,
    request_id: u64,
    idem_key: [u8; 32],
    head: Option<ResponseHead>,
    cursor: CursorTracker,
    finished: bool,
    /// REQUEST frame bytes written for this reader.
    up_wire: u64,
    /// Session wire-consumed value when the reader started.
    wire_start: u64,
}

impl<'a, S> ResponseReader<'a, S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    fn new(
        session: &'a mut Session<S>,
        request_id: u64,
        idem_key: [u8; 32],
        up_wire: u64,
        wire_start: u64,
    ) -> Self {
        Self {
            session,
            request_id,
            idem_key,
            head: None,
            cursor: CursorTracker::new(0, String::new()),
            finished: false,
            up_wire,
            wire_start,
        }
    }

    /// Waits for and returns the response head.
    ///
    /// # Errors
    ///
    /// `Remote` for request-level `ERROR` frames, `DeltaMiss` for a miss before
    /// any head, `Timeout` for the head deadline, `Protocol` for out-of-order
    /// frames.
    pub async fn head(&mut self) -> Result<&ResponseHead, SessionError> {
        if self.head.is_none() {
            let head = self.read_head_frame().await?;
            self.head = Some(head);
        }
        match self.head.as_ref() {
            Some(head) => Ok(head),
            None => Err(SessionError::Protocol {
                message: "response head missing".to_owned(),
            }),
        }
    }

    async fn read_head_frame(&mut self) -> Result<ResponseHead, SessionError> {
        loop {
            let frame = self.session.read_frame_with_deadline().await?;
            match frame.frame_type {
                FrameType::ResponseHead => {
                    let head = ResponseHead::from_frame(&frame)
                        .map_err(|source| SessionError::Frame { source })?;
                    if head.request_id != self.request_id {
                        self.session.broken = true;
                        return Err(SessionError::Protocol {
                            message: format!(
                                "response head belongs to request {}, expected {}",
                                head.request_id, self.request_id
                            ),
                        });
                    }
                    return Ok(head);
                }
                FrameType::Error => {
                    let error = r9842_wire::ErrorFrame::from_frame(&frame)
                        .map_err(|source| SessionError::Frame { source })?;
                    self.session.broken = true;
                    return Err(remote_error(error));
                }
                FrameType::DeltaMiss => {
                    let miss = r9842_wire::DeltaMiss::from_frame(&frame)
                        .map_err(|source| SessionError::Frame { source })?;
                    self.session.release();
                    return Err(SessionError::DeltaMiss {
                        request_id: miss.request_id,
                        idem_key: self.idem_key,
                    });
                }
                FrameType::Ping => self.answer_ping(frame).await?,
                FrameType::ResponseChunk | FrameType::ResponseEnd => {
                    self.session.broken = true;
                    return Err(SessionError::Protocol {
                        message: format!("{} before RESPONSE_HEAD", frame.frame_type),
                    });
                }
                other => {
                    self.session.broken = true;
                    return Err(SessionError::Protocol {
                        message: format!("unexpected {other} while waiting for the response head"),
                    });
                }
            }
        }
    }

    /// Status from the already-received head; 0 when no head is known.
    #[must_use]
    pub fn status(&self) -> u16 {
        self.head.as_ref().map(|head| head.status).unwrap_or(0)
    }

    /// Headers from the already-received head.
    #[must_use]
    pub fn headers(&self) -> Option<&Headers> {
        self.head.as_ref().map(|head| &head.headers)
    }

    /// Encoding declared by the head.
    #[must_use]
    pub fn encoding(&self) -> Option<ResponseEncoding> {
        self.head.as_ref().map(|head| head.encoding)
    }

    /// Whether a head has been received (or synthesized from `RESUME_INFO`).
    #[must_use]
    pub fn is_headed(&self) -> bool {
        self.head.is_some()
    }

    /// Next plaintext chunk, or `None` on `RESPONSE_END`.
    ///
    /// # Errors
    ///
    /// `Remote` for request-level errors, `Protocol` for out-of-order frames,
    /// `Io`/`Closed` for a disconnect without a terminator.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, SessionError> {
        if self.finished {
            return Ok(None);
        }
        let request_id = self.request_id;
        loop {
            let frame = self.session.read_frame().await?;
            match frame.frame_type {
                FrameType::ResponseChunk => {
                    let chunk = ResponseChunk::from_frame(&frame)
                        .map_err(|source| SessionError::Frame { source })?;
                    if chunk.request_id != request_id {
                        self.session.broken = true;
                        return Err(SessionError::Protocol {
                            message: format!(
                                "chunk belongs to request {}, expected {request_id}",
                                chunk.request_id
                            ),
                        });
                    }
                    if chunk.data.is_empty() {
                        continue;
                    }
                    self.cursor.apply(&chunk.data);
                    return Ok(Some(chunk.data));
                }
                FrameType::ResponseEnd => {
                    let end = ResponseEnd::from_frame(&frame)
                        .map_err(|source| SessionError::Frame { source })?;
                    if end.request_id != request_id {
                        self.session.broken = true;
                        return Err(SessionError::Protocol {
                            message: format!(
                                "end belongs to request {}, expected {request_id}",
                                end.request_id
                            ),
                        });
                    }
                    self.finished = true;
                    self.session.release();
                    return Ok(None);
                }
                FrameType::Ping => self.answer_ping(frame).await?,
                FrameType::Error => {
                    let error = r9842_wire::ErrorFrame::from_frame(&frame)
                        .map_err(|source| SessionError::Frame { source })?;
                    self.session.broken = true;
                    return Err(remote_error(error));
                }
                other => {
                    self.session.broken = true;
                    return Err(SessionError::Protocol {
                        message: format!("unexpected {other} while streaming the response"),
                    });
                }
            }
        }
    }

    /// Whether `RESPONSE_END` has been observed.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Plaintext bytes produced so far; resume offset authority.
    #[must_use]
    pub fn plaintext_written(&self) -> u64 {
        self.cursor.plaintext
    }

    /// Last SSE event id seen in the stream, empty when none.
    #[must_use]
    pub fn last_event_id(&self) -> &str {
        &self.cursor.id
    }

    /// REQUEST frame bytes written for this exchange.
    #[must_use]
    pub fn up_wire(&self) -> u64 {
        self.up_wire
    }

    /// Encoded response frame bytes consumed so far.
    #[must_use]
    pub fn down_wire(&self) -> u64 {
        self.session.wire_consumed.saturating_sub(self.wire_start)
    }

    async fn answer_ping(&mut self, frame: Frame) -> Result<(), SessionError> {
        let ping = Ping::from_frame(&frame).map_err(|source| SessionError::Frame { source })?;
        let pong = Pong { nonce: ping.nonce };
        let encoded = pong
            .to_frame()
            .map_err(|source| SessionError::Encode { source })?;
        self.session.write_frame(&encoded).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_event_id_tracks_whole_lines_only() {
        let mut tracker = CursorTracker::new(0, String::new());
        tracker.apply(b"event: message\nid: 12\n");
        assert_eq!(tracker.id, "12");
        tracker.apply(b"id: 13");
        assert_eq!(tracker.id, "12");
        tracker.apply(b"\n");
        assert_eq!(tracker.id, "13");
        assert_eq!(tracker.plaintext, 29);
    }

    #[test]
    fn sse_event_id_ignores_other_lines() {
        let mut tracker = CursorTracker::new(0, "5".to_owned());
        tracker.apply(b"data: id: 6\n");
        assert_eq!(tracker.id, "5");
        tracker.apply(b"id:  9 \n");
        assert_eq!(tracker.id, "9 ");
    }

    #[test]
    fn client_features_exclude_unimplemented_layers() {
        assert_eq!(CLIENT_FEATURES.bits(), 0x04);
        assert!(CLIENT_FEATURES.contains(Feature::RESUME));
        assert!(!CLIENT_FEATURES.contains(Feature::DELTA));
        assert!(!CLIENT_FEATURES.contains(Feature::DOWNLINK_ZSTD));
        assert!(!CLIENT_FEATURES.contains(Feature::IDEMPOTENT_REPLAY));
    }
}
