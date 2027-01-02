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

use crate::config::{FeaturePolicy, Toggle};
use crate::error::SessionError;

pub use r9842_session::SessionConfig;

/// Client identity sent in `HELLO`.
pub const CLIENT_NAME: &str = concat!("r9842-client/", env!("CARGO_PKG_VERSION"));

/// Default response-head deadline.
///
/// The server gives a request at or above 1 MiB up to 180 s to produce its
/// first token (the Go server's large-context tier), so the client's own
/// session deadline must sit just above it; a 120 s client cut would kill a
/// response the server is still legitimately producing.
pub const DEFAULT_HEAD_TIMEOUT: Duration = Duration::from_secs(190);

/// Feature bits the client advertises for a feature policy.
///
/// `RESUME` is always advertised: it only says the client *can* continue a
/// response, and orchestration is gated separately by
/// [`FeaturePolicy::resume`]. `DELTA` and `DOWNLINK_ZSTD` are advertised only
/// when the corresponding layer is `On`.
///
/// `IDEMPOTENT_REPLAY` follows [`FeaturePolicy::replay_active`]. Advertising it
/// is what lets the server offer the bit back in `HELLO_ACK`; the per-request
/// flag is then set only when the negotiated intersection contains it (see
/// `pipeline::request_flags`).
#[must_use]
pub fn client_features(policy: &FeaturePolicy) -> r9842_session::Feature {
    let mut features = r9842_session::Feature::RESUME;
    if matches!(policy.delta, Toggle::On) {
        features.insert(r9842_session::Feature::DELTA);
    }
    if matches!(policy.downlink_zstd, Toggle::On) {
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
                let reader = ResponseReader::new(Arc::clone(&self.health), reader, up_wire, headed);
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
    /// The `REQUEST` body bytes this exchange will write.
    ///
    /// One `REQUEST` frame carries the whole encoded body as its `body`
    /// payload field (there is no per-chunk upload frame in v3), so this is
    /// exactly the quantity the server records as `up_wire`
    /// (`r9842-server`'s `request.body.len()`). Frame headers, the fixed
    /// fields, the method, the path and the header block are **excluded**:
    /// counting them here made the client's figure larger than the server's
    /// for the same request (#21), the uplink twin of the `down_wire`
    /// mismatch fixed in #17.
    fn up_wire(&self) -> u64 {
        self.body.len() as u64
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
    /// Payload bytes this `RESUME` writes, without the frame header.
    ///
    /// The same convention as [`RequestSpec::up_wire`]: a `RESUME` carries no
    /// body, so its payload is the fixed fields plus `event_id`. Frame
    /// overhead is excluded everywhere, which is what keeps the client's
    /// figure comparable to the server's counters.
    fn up_wire(&self) -> u64 {
        8u64.saturating_add(32)
            .saturating_add(8)
            .saturating_add(2)
            .saturating_add(self.event_id.len() as u64)
            .saturating_add(4)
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
    /// Payload bytes written for the request (or resume) that started this
    /// stream; see [`Self::up_wire`].
    up_wire: u64,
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
        headed: bool,
    ) -> Self {
        Self {
            health,
            inner,
            up_wire,
            headed,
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
            let head = match self.inner.head().await {
                Ok(head) => head.clone(),
                Err(error) => {
                    self.fail(&error);
                    return Err(error);
                }
            };
            self.head = Some(head);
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
            self.headed = true;
        }
        let result = self.inner.next_chunk().await;
        match result {
            Ok(Some(chunk)) => Ok(Some(chunk)),
            Ok(None) => {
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

    /// Encoded request body bytes written for the request (or resume) that
    /// started this stream.
    ///
    /// The `REQUEST` `body` payload for a fresh request — what the server
    /// records as `up_wire`; the fixed `RESUME` payload for a resumed leg.
    /// Frame headers and the request's fixed fields are excluded (#21).
    #[must_use]
    pub fn up_wire(&self) -> u64 {
        self.up_wire
    }

    /// Time to encode and write the request frame on the tunnel.
    #[must_use]
    pub fn request_write_time(&self) -> Duration {
        self.inner.request_write_time()
    }

    /// Time from the request write finishing to the response head.
    #[must_use]
    pub fn head_wait_time(&self) -> Duration {
        self.inner.head_wait_time()
    }

    /// Response payload bytes consumed so far.
    ///
    /// This is the sum of `RESPONSE_CHUNK` payload lengths: the compressed
    /// zstd stream for `encoding=zstd`, plaintext otherwise. Frame headers,
    /// the per-chunk request id and the `RESPONSE_HEAD`/`RESPONSE_END` frames
    /// are excluded, which makes it the same quantity the server records as
    /// `down_wire`.
    #[must_use]
    pub fn down_wire(&self) -> u64 {
        self.inner.wire_payload()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_features_follow_the_policy() {
        let plain = FeaturePolicy::plain();
        assert_eq!(client_features(&plain), r9842_session::Feature::RESUME);

        let mut delta = plain;
        delta.delta = Toggle::On;
        let features = client_features(&delta);
        assert!(features.contains(r9842_session::Feature::DELTA));
        assert!(!features.contains(r9842_session::Feature::DOWNLINK_ZSTD));

        let mut downlink = plain;
        downlink.downlink_zstd = Toggle::On;
        let features = client_features(&downlink);
        assert!(features.contains(r9842_session::Feature::DOWNLINK_ZSTD));
        assert!(!features.contains(r9842_session::Feature::DELTA));

        // `Off` is the only other position, and it advertises nothing extra.
        let mut off = plain;
        off.delta = Toggle::Off;
        off.downlink_zstd = Toggle::Off;
        assert_eq!(client_features(&off), r9842_session::Feature::RESUME);
    }

    #[test]
    fn replay_is_advertised_when_on_and_never_when_off() {
        let on = FeaturePolicy {
            replay: Toggle::On,
            ..FeaturePolicy::plain()
        };
        assert!(
            client_features(&on).contains(r9842_session::Feature::IDEMPOTENT_REPLAY),
            "replay=On must advertise IDEMPOTENT_REPLAY"
        );
        assert!(on.replay_active());

        // `Off` must not advertise: a server that sees the bit would offer it
        // back, and the client would then set the request flag — which is
        // exactly the state `Off` exists to prevent.
        let off = FeaturePolicy {
            replay: Toggle::Off,
            ..FeaturePolicy::plain()
        };
        assert!(!client_features(&off).contains(r9842_session::Feature::IDEMPOTENT_REPLAY));
        assert!(!off.replay_active());
    }

    #[test]
    fn the_default_policy_advertises_replay_but_not_the_data_layers() {
        let features = client_features(&FeaturePolicy::default());
        assert!(features.contains(r9842_session::Feature::IDEMPOTENT_REPLAY));
        assert!(!features.contains(r9842_session::Feature::DELTA));
        assert!(!features.contains(r9842_session::Feature::DOWNLINK_ZSTD));
    }

    #[test]
    fn replay_off_is_byte_identical_to_the_pre_plugin_behaviour() {
        // The maintainer's requirement: turning the plugin off must be fully
        // equivalent to how the client behaved before it existed. The only
        // enforceable form of that claim is "the same advertised feature bits
        // and the same request flags", because those are what go on the wire.
        let off = FeaturePolicy {
            replay: Toggle::Off,
            ..FeaturePolicy::plain()
        };
        assert_eq!(client_features(&off), r9842_session::Feature::RESUME);

        // With `On` (the default) the only difference is the extra bit — no
        // other feature changes state.
        let on = FeaturePolicy {
            replay: Toggle::On,
            ..FeaturePolicy::plain()
        };
        let with_replay = client_features(&on);
        assert_eq!(
            with_replay.difference(r9842_session::Feature::IDEMPOTENT_REPLAY),
            r9842_session::Feature::RESUME,
            "replay must not drag any other feature bit along with it"
        );
    }

    #[test]
    fn request_wire_length_counts_the_encoded_body_only() {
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
        // The server counts `request.body.len()`; the client must report the
        // same number for the same request (#21).
        let encoded_body_len = spec.body.len() as u64;
        assert_eq!(spec.up_wire(), encoded_body_len);
        // And it is strictly less than the whole frame, which is what the
        // pre-#21 figure counted: the difference is the frame header, the
        // fixed fields, the method, the path and the header block. Pinned
        // through the canonical encoder so the assertion cannot drift into
        // "both happen to be 3".
        let client_up_wire = spec.up_wire();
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
            .map(|frame| frame.encode().unwrap().len())
            .expect("the fixture frame encodes");
        assert_eq!(client_up_wire, request.body.len() as u64);
        assert!(
            frame_bytes > request.body.len(),
            "the whole frame ({frame_bytes}) must be larger than its body payload ({})",
            request.body.len()
        );
    }

    #[test]
    fn resume_wire_length_counts_the_event_id_field() {
        let spec = ResumeSpec {
            request_id: 7,
            idem_key: [2u8; 32],
            from: 4096,
            event_id: "evt-1".to_owned(),
            flags: ResumeFlags::NONE,
        };
        // A resume has no body; the only variable-length field is `event_id`.
        // Its payload is fixed (54) plus the event id, and frame/header
        // overhead is excluded — the same convention as `up_wire`.
        assert_eq!(spec.up_wire(), 54 + 5);
    }
}
