//! Thin client-side adapter over [`r9842_session`].
//!
//! `r9842-session` owns tunnel framing, HELLO, one-request-at-a-time exchange,
//! response streaming (including downlink zstd decoding), resume frames and
//! PING/PONG. This module does not re-implement any of that; it only:
//!
//! - translates the client's [`RequestSpec`]/[`ResumeSpec`] (which use
//!   [`r9842_codec::BaseId`]) into the session crate's wire structs;
//! - keeps a shared health flag so a session that ended in a desynchronized
//!   state is never returned to the route pool;
//! - keeps the client-facing wire accounting (`up_wire`/`down_wire`) that the
//!   event record uses.
//!
//! The adapter exposes the same method surface the pipeline always used
//! (`handshake`, `request`, `resume`, `cancel`, `ping`) so the pipeline stays
//! independent of the session crate's concrete types.
//!
//! # Failure classification
//!
//! [`r9842_session::SessionError`] distinguishes recoverable state events
//! (`DELTA_MISS`, a request-level `ERROR`) from failures that leave the frame
//! stream desynchronized. The adapter mirrors that split: a desynchronized
//! session is marked broken and only ever released from the pool as non-
//! reusable. `cancel` always marks the session broken because frames already in
//! transit for the abandoned request can no longer be attributed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use r9842_codec::BaseId;
use r9842_wire::{
    Headers, RequestEncoding, RequestFlags, ResponseEncoding, ResponseHead, ResumeFlags,
};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::config::{FeaturePolicy, FeatureSwitch};
use crate::error::SessionError;

pub use r9842_session::SessionConfig;

/// Client identity sent in `HELLO`.
pub const CLIENT_NAME: &str = concat!("r9842-client/", env!("CARGO_PKG_VERSION"));

/// Default response-head deadline (`docs/wire-v3.md` §9).
pub const DEFAULT_HEAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Encoded frame header length (`docs/wire-v3.md` §3).
const FRAME_HEADER_LEN: u64 = 10;
/// `RESPONSE_CHUNK` fixed prefix: request id.
const CHUNK_PREFIX_LEN: u64 = 8;
/// `RESPONSE_END` payload: request id + body_written.
const END_PAYLOAD_LEN: u64 = 16;

/// Feature bits the client advertises for a feature policy.
///
/// `RESUME` is always advertised: it only says the client *can* continue a
/// response, and orchestration is gated separately by
/// [`FeaturePolicy::resume`]. `DELTA` and `DOWNLINK_ZSTD` are advertised only
/// when the corresponding layer is explicitly `On`; `Auto` stays off in Phase 1
/// because the traffic classifier has not landed yet.
///
/// `IDEMPOTENT_REPLAY` follows [`FeaturePolicy::replay_active`], where `Auto`
/// counts as on. Advertising it is what lets the server offer the bit back in
/// `HELLO_ACK`; the per-request flag is then set only when the negotiated
/// intersection contains it (see `pipeline::request_flags`).
#[must_use]
pub fn client_features(policy: &FeaturePolicy) -> r9842_session::Feature {
    let mut features = r9842_session::Feature::RESUME;
    if matches!(policy.delta, FeatureSwitch::On) {
        features.insert(r9842_session::Feature::DELTA);
    }
    if matches!(policy.downlink_zstd, FeatureSwitch::On) {
        features.insert(r9842_session::Feature::DOWNLINK_ZSTD);
    }
    if policy.replay_active() {
        features.insert(r9842_session::Feature::IDEMPOTENT_REPLAY);
    }
    features
}

/// Shared health state of one session and its response reader.
///
/// `clean` means "idle and the last exchange ended at `RESPONSE_END`" — the
/// only state a route pool may reuse. A freshly handshaken session is clean;
/// starting a request/resume marks it dirty until a clean terminator restores
/// it. Every error, dropped reader or `cancel` keeps it dirty, so a session
/// with unread frames or in-transit responses is never pooled, even if a
/// caller double-releases it.
pub(crate) struct Health {
    clean: AtomicBool,
}

impl Health {
    const fn new() -> Self {
        // A handshaken session has no exchange in flight.
        Self {
            clean: AtomicBool::new(true),
        }
    }

    fn mark_dirty(&self) {
        self.clean.store(false, Ordering::Release);
    }

    /// Marks the session reusable: an exchange reached `RESPONSE_END`.
    fn mark_clean(&self) {
        self.clean.store(true, Ordering::Release);
    }

    fn is_broken(&self) -> bool {
        !self.clean.load(Ordering::Acquire)
    }
}

/// A client-facing tunnel session over one byte stream.
///
/// Obtain one with [`Session::handshake`]. The wrapper is deliberately thin:
/// every protocol decision lives in `r9842_session`; only wire accounting and
/// pool health bookkeeping are added here.
pub struct Session<S> {
    inner: r9842_session::Session<S>,
    health: Arc<Health>,
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    /// Sends `HELLO` (protocol 3) and processes `HELLO_ACK`.
    ///
    /// # Errors
    ///
    /// Returns the session crate's handshake errors, converted to the client's
    /// [`SessionError`]: authentication, unsupported feature, protocol, timeout
    /// and transport failures.
    pub async fn handshake(stream: S, cfg: SessionConfig) -> Result<Self, SessionError> {
        let inner = r9842_session::Session::handshake(stream, cfg).await?;
        Ok(Self {
            inner,
            health: Arc::new(Health::new()),
        })
    }

    /// Negotiated feature intersection.
    #[must_use]
    pub fn features(&self) -> r9842_session::Feature {
        self.inner.features()
    }

    /// Negotiated frame payload limit (`min(client, server)`).
    #[must_use]
    pub fn max_frame(&self) -> u32 {
        self.inner.max_frame()
    }

    /// Whether an earlier failure desynchronized the frame stream.
    #[must_use]
    pub fn is_broken(&self) -> bool {
        self.health.is_broken()
    }

    /// Sends `REQUEST` and returns a reader positioned at the response head.
    ///
    /// Only a session whose last exchange ended at `RESPONSE_END` may start a
    /// new request; everything else reports `Unusable`, which keeps a
    /// half-finished session out of the pool even if a caller ignores
    /// [`Session::is_broken`].
    ///
    /// # Errors
    ///
    /// [`SessionError::DeltaMiss`] when the server cannot resolve the base
    /// (the session returns to idle, so the caller may re-issue), plus the
    /// converted session errors. A desynchronizing error also marks the session
    /// unusable for pooling.
    pub async fn request(
        &mut self,
        spec: RequestSpec,
    ) -> Result<ResponseReader<'_, S>, SessionError> {
        if self.health.is_broken() {
            return Err(SessionError::Unusable(
                "the session was closed after an earlier failure",
            ));
        }
        // The exchange is in flight from here on: only a clean RESPONSE_END
        // may make the session reusable again.
        self.health.mark_dirty();
        let up_wire = spec.up_wire();
        let wire = spec.into_wire();
        match self.inner.request(wire).await {
            Ok(reader) => Ok(ResponseReader::new(
                Arc::clone(&self.health),
                reader,
                up_wire,
                0,
                false,
            )),
            Err(error) => Err(error),
        }
    }

    /// Sends `RESUME` and reads `RESUME_INFO` or `DELTA_MISS`.
    ///
    /// A server-side `RESUME` miss is reported as [`ResumeOutcome::Miss`] (the
    /// pipeline re-issues the full request); every other failure is an error.
    ///
    /// # Errors
    ///
    /// Transport, protocol, codec and feature errors from the session layer.
    pub async fn resume(&mut self, spec: ResumeSpec) -> Result<ResumeOutcome<'_, S>, SessionError> {
        if self.health.is_broken() {
            return Err(SessionError::Unusable(
                "the session was closed after an earlier failure",
            ));
        }
        // A resume is an in-flight exchange too; a frame already in transit for
        // the interrupted request keeps the session dirty until a clean end.
        self.health.mark_dirty();
        let up_wire = spec.up_wire();
        let wire = spec.into_wire();
        match self.inner.resume(wire).await {
            Ok(outcome) => {
                let r9842_session::ResumeOutcome {
                    request_id,
                    status,
                    encoding,
                    written,
                    headers,
                    info_flags,
                    upstream_error,
                    reader,
                } = outcome;
                let headed = status.is_some();
                let info_wire = resume_info_wire(&headers, &upstream_error);
                let reader = ResponseReader::new(
                    Arc::clone(&self.health),
                    reader,
                    up_wire,
                    info_wire,
                    headed,
                );
                Ok(ResumeOutcome::Info {
                    request_id,
                    status,
                    encoding,
                    written,
                    headers,
                    info_flags,
                    upstream_error,
                    reader: Box::new(reader),
                })
            }
            Err(r9842_session::SessionError::ResumeMiss { request_id }) => {
                Ok(ResumeOutcome::Miss { request_id })
            }
            Err(error) => Err(error),
        }
    }

    /// Sends `CANCEL`; the session is never reused afterwards.
    ///
    /// # Errors
    ///
    /// Transport and encoding failures. A failed cancel is not retried.
    pub async fn cancel(
        &mut self,
        request_id: u64,
        keep_upstream: bool,
    ) -> Result<(), SessionError> {
        let result = self.inner.cancel(request_id, keep_upstream).await;
        // Frames already in transit for the abandoned request cannot be
        // attributed to a later exchange, so the session is not pooled again.
        self.health.mark_dirty();
        result
    }

    /// Sends `PING` and returns the echoed nonce.
    ///
    /// # Errors
    ///
    /// Protocol, timeout and transport errors from the session layer.
    pub async fn ping(&mut self, nonce: u64) -> Result<u64, SessionError> {
        self.inner.ping(nonce).await
    }
}

/// Whether a session error desynchronizes the frame stream.
/// A `REQUEST` ready to be written.
#[derive(Debug, Clone)]
pub struct RequestSpec {
    /// Non-zero request id, unique among in-flight requests.
    pub request_id: u64,
    /// BLAKE3-256 over the request identity.
    pub idem_key: [u8; 32],
    /// BLAKE3-256 of the plaintext body.
    pub result_id: BaseId,
    /// Base body id when `encoding=dcz2`; `None` for identity.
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

impl RequestSpec {
    /// Wire bytes this exchange will write: frame header plus payload.
    fn up_wire(&self) -> u64 {
        let payload = 8u64
            .saturating_add(32)
            .saturating_add(32)
            .saturating_add(32)
            .saturating_add(4)
            .saturating_add(1)
            .saturating_add(2)
            .saturating_add(self.method.len() as u64)
            .saturating_add(2)
            .saturating_add(self.path.len() as u64)
            .saturating_add(4)
            .saturating_add(self.headers.encoded_len() as u64)
            .saturating_add(8)
            .saturating_add(self.body.len() as u64);
        FRAME_HEADER_LEN.saturating_add(payload)
    }

    fn into_wire(self) -> r9842_session::RequestSpec {
        r9842_session::RequestSpec {
            request_id: self.request_id,
            idem_key: self.idem_key,
            result_id: *self.result_id.as_array(),
            base_id: self.base_id.map(|id| *id.as_array()),
            encoding: self.encoding,
            method: self.method,
            path: self.path,
            headers: self.headers,
            body: self.body,
            flags: self.flags,
        }
    }
}

/// A `RESUME` ready to be written.
#[derive(Debug, Clone)]
pub struct ResumeSpec {
    /// Request id that names the resumed stream.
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

impl ResumeSpec {
    fn up_wire(&self) -> u64 {
        let payload = 8u64
            .saturating_add(32)
            .saturating_add(8)
            .saturating_add(2)
            .saturating_add(self.event_id.len() as u64)
            .saturating_add(4);
        FRAME_HEADER_LEN.saturating_add(payload)
    }

    fn into_wire(self) -> r9842_session::ResumeSpec {
        r9842_session::ResumeSpec {
            request_id: self.request_id,
            idem_key: self.idem_key,
            from: self.from,
            event_id: self.event_id,
            flags: self.flags,
        }
    }
}

/// Outcome of a `RESUME`, borrowing the session for the continued stream.
pub enum ResumeOutcome<'a, S> {
    /// The server retained the response and the reader continues it.
    Info {
        /// Request id that now names the resumed stream.
        request_id: u64,
        /// Status already known by the server, or `None` when a following
        /// `RESPONSE_HEAD` supplies it.
        status: Option<u16>,
        /// Encoding already known by the server.
        encoding: Option<ResponseEncoding>,
        /// Plaintext bytes the server retains for this response.
        written: u64,
        /// Retained headers; empty when the server has no head yet.
        headers: Headers,
        /// `RESUME_INFO` flags.
        info_flags: r9842_wire::ResumeInfoFlags,
        /// Upstream diagnostic text; empty when none.
        upstream_error: String,
        /// Reader for the continued response stream.
        reader: Box<ResponseReader<'a, S>>,
    },
    /// The retention is gone (server answered `DELTA_MISS`); re-issue fully.
    Miss {
        /// Request id that missed.
        request_id: u64,
    },
}

/// A reader for one in-flight response; borrows the session.
pub struct ResponseReader<'a, S> {
    health: Arc<Health>,
    inner: r9842_session::ResponseReader<'a, S>,
    /// Wire bytes written for the request (or resume) that started this stream.
    up_wire: u64,
    /// Wire bytes consumed for this response so far.
    down_wire: u64,
    /// Head frame accounted for in `down_wire`.
    head_accounted: bool,
    /// The response head is available (fresh request, or a resumed head).
    headed: bool,
    /// The stream ended normally or with a reported error.
    terminal: bool,
    /// Head snapshot used for the client-facing accessors.
    head: Option<ResponseHead>,
}

impl<'a, S> ResponseReader<'a, S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    fn new(
        health: Arc<Health>,
        inner: r9842_session::ResponseReader<'a, S>,
        up_wire: u64,
        initial_down_wire: u64,
        head_accounted: bool,
    ) -> Self {
        Self {
            health,
            inner,
            up_wire,
            down_wire: initial_down_wire,
            head_accounted,
            headed: head_accounted,
            terminal: false,
            head: None,
        }
    }

    /// Response head, waiting for it when a resumed stream has none yet.
    ///
    /// # Errors
    ///
    /// Converted session errors: a request-level `ERROR`, a timeout, a
    /// protocol violation or a transport failure.
    pub async fn head(&mut self) -> Result<&ResponseHead, SessionError> {
        if self.head.is_none() {
            let (head, wire) = match self.inner.head().await {
                Ok(head) => (head.clone(), head_wire(head)),
                Err(error) => {
                    self.fail(&error);
                    return Err(error);
                }
            };
            self.head = Some(head);
            self.account_head(wire);
            self.headed = true;
        }
        match self.head.as_ref() {
            Some(head) => Ok(head),
            None => Err(SessionError::Protocol(
                "response head is unavailable".to_owned(),
            )),
        }
    }

    /// Status from the known head; `0` when a resumed head is still pending.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self.head.as_ref() {
            Some(head) => head.status,
            None => self.inner.status(),
        }
    }

    /// Response headers; empty while a resumed stream has no head yet.
    #[must_use]
    pub fn headers(&self) -> &Headers {
        match self.head.as_ref() {
            Some(head) => &head.headers,
            None => self.inner.headers(),
        }
    }

    /// Response body encoding.
    #[must_use]
    pub fn encoding(&self) -> ResponseEncoding {
        match self.head.as_ref() {
            Some(head) => head.encoding,
            None => self.inner.encoding(),
        }
    }

    /// Whether a head is already known (fresh request or `RESUME_INFO` status).
    #[must_use]
    pub fn is_headed(&self) -> bool {
        self.headed
    }

    /// Whether `RESPONSE_END` has been observed.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.terminal
    }

    /// Next plaintext chunk, or `None` after `RESPONSE_END`.
    ///
    /// # Errors
    ///
    /// Converted session errors: request-level `ERROR`, protocol violations,
    /// codec failures for compressed responses and transport failures.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, SessionError> {
        if self.terminal {
            return Ok(None);
        }
        if !self.headed {
            // The head is implicitly consumed by the first chunk read; the
            // session reader returns it with the response it belongs to.
            self.account_head_if_needed();
            self.headed = true;
        }
        let result = self.inner.next_chunk().await;
        match result {
            Ok(Some(chunk)) => {
                self.down_wire = self
                    .down_wire
                    .saturating_add(FRAME_HEADER_LEN)
                    .saturating_add(CHUNK_PREFIX_LEN)
                    .saturating_add(chunk.len() as u64);
                Ok(Some(chunk))
            }
            Ok(None) => {
                self.down_wire = self
                    .down_wire
                    .saturating_add(FRAME_HEADER_LEN)
                    .saturating_add(END_PAYLOAD_LEN);
                self.terminal = true;
                // The exchange ended at RESPONSE_END: the only state in which
                // the session may be pooled again.
                self.health.mark_clean();
                Ok(None)
            }
            Err(error) => {
                self.fail(&error);
                Err(error)
            }
        }
    }

    /// Plaintext bytes produced so far; resume offset authority.
    #[must_use]
    pub fn plaintext_written(&self) -> u64 {
        self.inner.plaintext_written()
    }

    /// Last SSE event id seen in the stream, empty when none.
    #[must_use]
    pub fn last_event_id(&self) -> &str {
        self.inner.last_event_id()
    }

    /// Wire bytes written for the request that started this stream.
    #[must_use]
    pub fn up_wire(&self) -> u64 {
        self.up_wire
    }

    /// Wire bytes consumed for this response so far.
    ///
    /// Compressed responses are accounted by their plaintext chunk sizes; the
    /// session layer decodes them and does not expose the compressed byte
    /// count, so this is a lower bound for `encoding=zstd`.
    #[must_use]
    pub fn down_wire(&self) -> u64 {
        self.down_wire
    }

    fn account_head_if_needed(&mut self) {
        if self.head_accounted {
            return;
        }
        if let Some(head) = self.head.clone() {
            self.account_head(head_wire(&head));
        }
        self.head_accounted = true;
    }

    fn account_head(&mut self, wire: u64) {
        if !self.head_accounted {
            self.down_wire = self.down_wire.saturating_add(wire);
            self.head_accounted = true;
        }
    }

    fn fail(&mut self, _error: &r9842_session::SessionError) {
        self.terminal = true;
        // Already dirty since the exchange started; an error can only confirm
        // it is not reusable.
        self.health.mark_dirty();
    }
}

impl<S> Drop for ResponseReader<'_, S> {
    fn drop(&mut self) {
        if !self.terminal {
            // Dropping a reader mid-response leaves unread frames in the
            // stream; the session must not be pooled again.
            self.health.mark_dirty();
        }
    }
}

/// Wire length of a `RESPONSE_HEAD` frame.
fn head_wire(head: &ResponseHead) -> u64 {
    let payload = 8u64
        .saturating_add(2)
        .saturating_add(4)
        .saturating_add(1)
        .saturating_add(8)
        .saturating_add(4)
        .saturating_add(head.headers.encoded_len() as u64);
    FRAME_HEADER_LEN.saturating_add(payload)
}

/// Wire length of a `RESUME_INFO` frame.
fn resume_info_wire(headers: &Headers, upstream_error: &str) -> u64 {
    let payload = 8u64
        .saturating_add(2)
        .saturating_add(4)
        .saturating_add(8)
        .saturating_add(4)
        .saturating_add(headers.encoded_len() as u64)
        .saturating_add(2)
        .saturating_add(upstream_error.len() as u64);
    FRAME_HEADER_LEN.saturating_add(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_features_follow_the_policy() {
        let plain = FeaturePolicy::plain();
        assert_eq!(client_features(&plain), r9842_session::Feature::RESUME);

        let mut delta = plain;
        delta.delta = FeatureSwitch::On;
        let features = client_features(&delta);
        assert!(features.contains(r9842_session::Feature::DELTA));
        assert!(!features.contains(r9842_session::Feature::DOWNLINK_ZSTD));

        let mut downlink = plain;
        downlink.downlink_zstd = FeatureSwitch::On;
        let features = client_features(&downlink);
        assert!(features.contains(r9842_session::Feature::DOWNLINK_ZSTD));
        assert!(!features.contains(r9842_session::Feature::DELTA));

        let mut auto = plain;
        auto.delta = FeatureSwitch::Auto;
        auto.downlink_zstd = FeatureSwitch::Auto;
        // Phase 1 has no classifier: Auto does not advertise the layer.
        assert_eq!(client_features(&auto), r9842_session::Feature::RESUME);
    }

    #[test]
    fn replay_is_advertised_when_auto_or_on_and_never_when_off() {
        // `Auto` is the default and the Owner's "on by default": the plugin has
        // no traffic classifier, so there is no shape to detect.
        for switch in [FeatureSwitch::Auto, FeatureSwitch::On] {
            let policy = FeaturePolicy {
                replay: switch,
                ..FeaturePolicy::plain()
            };
            assert!(
                client_features(&policy).contains(r9842_session::Feature::IDEMPOTENT_REPLAY),
                "{switch} must advertise IDEMPOTENT_REPLAY"
            );
        }

        // `Off` must not advertise: a server that sees the bit would offer it
        // back, and the client would then set the request flag — which is
        // exactly the state `Off` exists to prevent.
        let policy = FeaturePolicy {
            replay: FeatureSwitch::Off,
            ..FeaturePolicy::plain()
        };
        assert!(!client_features(&policy).contains(r9842_session::Feature::IDEMPOTENT_REPLAY));
        assert!(!policy.replay_active());
    }

    #[test]
    fn replay_off_is_byte_identical_to_the_pre_plugin_behaviour() {
        // The Owner's requirement: turning the plugin off must be fully
        // equivalent to how the client behaved before it existed. The only
        // enforceable form of that claim is "the same advertised feature bits
        // and the same request flags", because those are what go on the wire.
        let off = FeaturePolicy {
            replay: FeatureSwitch::Off,
            ..FeaturePolicy::plain()
        };
        assert_eq!(client_features(&off), r9842_session::Feature::RESUME);

        // And with `Auto` (the default) the only difference is the extra bit —
        // no other feature changes state.
        let auto = FeaturePolicy {
            replay: FeatureSwitch::Auto,
            ..FeaturePolicy::plain()
        };
        let with_replay = client_features(&auto);
        assert_eq!(
            with_replay.difference(r9842_session::Feature::IDEMPOTENT_REPLAY),
            r9842_session::Feature::RESUME,
            "replay must not drag any other feature bit along with it"
        );
    }

    #[test]
    fn request_wire_length_tracks_the_encoded_body() {
        let mut headers = Headers::new();
        headers.push("Host", "localhost:28443");
        let body = Bytes::from_static(b"abc");
        let spec = RequestSpec {
            request_id: 1,
            idem_key: [1u8; 32],
            result_id: BaseId::hash(&body),
            base_id: None,
            encoding: RequestEncoding::Identity,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers,
            body,
            flags: RequestFlags::NONE,
        };
        let wire = spec.up_wire();
        // Compare with the canonical encoder: the adapter must not drift from
        // the wire format.
        let encoded = spec.into_wire();
        let request = r9842_wire::Request {
            request_id: encoded.request_id,
            idem_key: encoded.idem_key,
            result_id: encoded.result_id,
            base_id: encoded.base_id.unwrap_or_default(),
            flags: encoded.flags,
            encoding: encoded.encoding,
            method: encoded.method,
            path: encoded.path,
            headers: encoded.headers,
            body: encoded.body,
        };
        use r9842_wire::EncodePayload;
        let frame_bytes = request
            .to_frame()
            .map(|frame| frame.encode().unwrap().len());
        assert_eq!(frame_bytes, Ok(wire as usize));
    }
}
