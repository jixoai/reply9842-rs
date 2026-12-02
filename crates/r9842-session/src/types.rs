//! Request, resume and negotiation value types.

use bytes::Bytes;
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DEFAULT_MAX_REQUEST_BYTES, DEFAULT_RESUME_TTL_SECS, Feature,
    Headers, RequestEncoding, RequestFlags, ResponseEncoding, ResumeFlags, ResumeInfoFlags,
};

/// One tunnel request.
#[derive(Debug, Clone)]
pub struct RequestSpec {
    /// Non-zero request id, unique among in-flight requests.
    pub request_id: u64,
    /// BLAKE3-256 request identity (`docs/wire-v3.md` §6); non-zero.
    pub idem_key: [u8; 32],
    /// BLAKE3-256 of the plaintext body.
    pub result_id: [u8; 32],
    /// Base body hash for `encoding=dcz2`; `None` encodes as all-zero.
    pub base_id: Option<[u8; 32]>,
    /// Encoding of [`body`](RequestSpec::body).
    pub encoding: RequestEncoding,
    /// HTTP method (RFC 9110 token).
    pub method: String,
    /// Origin-form path including the query.
    pub path: String,
    /// Request headers in wire order.
    pub headers: Headers,
    /// Already-encoded body bytes.
    pub body: Bytes,
    /// Per-request flags.
    pub flags: RequestFlags,
}

impl Default for RequestSpec {
    fn default() -> Self {
        Self {
            request_id: 0,
            idem_key: [0; 32],
            result_id: [0; 32],
            base_id: None,
            encoding: RequestEncoding::Identity,
            method: String::new(),
            path: String::new(),
            headers: Headers::new(),
            body: Bytes::new(),
            flags: RequestFlags::NONE,
        }
    }
}

/// Resume parameters.
#[derive(Debug, Clone, Default)]
pub struct ResumeSpec {
    /// New non-zero request id for the resumed stream.
    pub request_id: u64,
    /// Identity of the logical request being resumed; non-zero.
    pub idem_key: [u8; 32],
    /// Plaintext bytes already delivered downstream; authoritative offset.
    pub from: u64,
    /// Last SSE event id seen; empty when none.
    pub event_id: String,
    /// Resume flags (`ACCEPT_DOWN_ZSTD` only in v3).
    pub flags: ResumeFlags,
}

/// Result of a successful `RESUME`.
///
/// `status` is `None` when the server has no response head yet; a following
/// `RESPONSE_HEAD` carrying the same request id then supplies it through
/// [`reader.head()`](crate::ResponseReader::head).
#[derive(Debug)]
pub struct ResumeOutcome<'a, S> {
    /// Request id that now names the resumed stream (the `RESUME` id).
    pub request_id: u64,
    /// Status already known by the server, or `None` when the client must
    /// wait for the following `RESPONSE_HEAD`.
    pub status: Option<u16>,
    /// Encoding already known by the server; `None` when unknown until the
    /// head arrives.
    pub encoding: Option<ResponseEncoding>,
    /// Plaintext bytes the server has stored for this response.
    pub written: u64,
    /// Retained headers; empty when the server has no head yet.
    pub headers: Headers,
    /// `RESUME_INFO` flags (compressed/complete bits).
    pub info_flags: ResumeInfoFlags,
    /// Upstream diagnostic text; empty when none.
    pub upstream_error: String,
    /// Reader for the continued response stream.
    pub reader: crate::ResponseReader<'a, S>,
}

/// Effective capabilities after `HELLO_ACK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    /// Intersection of client and server feature bits.
    pub features: Feature,
    /// Negotiated frame payload limit (`min(client, server)`).
    pub max_frame: u32,
    /// Largest request body the server accepts.
    pub max_request_bytes: u64,
    /// Resume retention in seconds.
    pub resume_ttl_secs: u32,
    /// Authentication mode reported by the server.
    pub auth_mode: AuthMode,
}

impl Default for Negotiated {
    fn default() -> Self {
        Self {
            features: Feature::NONE,
            max_frame: DEFAULT_MAX_FRAME,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            resume_ttl_secs: DEFAULT_RESUME_TTL_SECS,
            auth_mode: AuthMode::Anonymous,
        }
    }
}
