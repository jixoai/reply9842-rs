//! `REQUEST` payload (frame type 3).

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError, RequestStructureError};
use crate::features::{RequestEncoding, RequestFlags};
use crate::frame::FrameType;
use crate::headers::{self, Headers};
use crate::limits::DecodeLimits;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Client request (`REQUEST`, frame type 3).
///
/// Field order on the wire is exactly the declaration order:
/// `request_id`, `idem_key`, `result_id`, `base_id`, `flags`, `encoding`,
/// `method`, `path`, `headers`, `body`.
///
/// Decoding rejects structural violations (`request_id`/`idem_key` zero,
/// broken dcz2 base rules) and malformed HTTP method/path syntax. Digest
/// verification and feature negotiation remain upper-layer checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Non-zero request identifier, unique among in-flight requests.
    pub request_id: u64,
    /// BLAKE3-256 over the request identity (`docs/wire-v3.md` §6); non-zero.
    pub idem_key: [u8; 32],
    /// BLAKE3-256 of the plaintext body.
    pub result_id: [u8; 32],
    /// BLAKE3-256 of the plaintext base body; all-zero when none.
    pub base_id: [u8; 32],
    /// Per-request flags.
    pub flags: RequestFlags,
    /// Body encoding.
    pub encoding: RequestEncoding,
    /// HTTP method, an RFC 9110 token.
    pub method: String,
    /// Origin-form path, including the query string.
    pub path: String,
    /// Request headers in wire order.
    pub headers: Headers,
    /// Encoded body (dcz2/zstd/identity depending on `encoding`).
    pub body: Bytes,
}

impl Request {
    /// Checks the structural invariants of a v3 request.
    ///
    /// - `request_id` and `idem_key` must be non-zero;
    /// - `encoding=dcz2` requires a non-zero `base_id`;
    /// - any other encoding requires an all-zero `base_id`;
    /// - `method` and `path` must satisfy [`Self::validate_http_syntax`].
    ///
    /// It does **not** verify `result_id`/`base_id` digests (that needs
    /// `r9842-codec`) or that a flag's feature was negotiated.
    ///
    /// # Errors
    ///
    /// Returns the first violated invariant.
    pub fn validate_structure(&self) -> Result<(), RequestStructureError> {
        if self.request_id == 0 {
            return Err(RequestStructureError::ZeroRequestId);
        }
        if self.idem_key == [0u8; 32] {
            return Err(RequestStructureError::ZeroIdemKey);
        }
        let has_base = self.base_id != [0u8; 32];
        match self.encoding {
            RequestEncoding::Dcz2 if !has_base => {
                return Err(RequestStructureError::MissingDeltaBase);
            }
            RequestEncoding::Identity | RequestEncoding::Zstd if has_base => {
                return Err(RequestStructureError::UnexpectedDeltaBase);
            }
            _ => {}
        }
        self.validate_http_syntax()
    }

    /// Validates the HTTP method and origin-form path.
    ///
    /// `method` must be a non-empty RFC 9110 token. `path` must be
    /// origin-form per `docs/wire-v3.md` §4.3: it starts with `/` and contains
    /// no SP, HTAB, CR, LF, other C0 control, DEL or `#`. Absolute-form,
    /// authority-form and `*` are rejected. This is deliberately narrower than
    /// full RFC 3986: percent-encoded and non-ASCII UTF-8 paths are accepted
    /// unchanged, and the server owns any further forwarding restrictions.
    ///
    /// # Errors
    ///
    /// Returns [`RequestStructureError::InvalidMethod`] or
    /// [`RequestStructureError::InvalidPath`].
    pub fn validate_http_syntax(&self) -> Result<(), RequestStructureError> {
        if self.method.is_empty() || !self.method.bytes().all(headers::is_token_byte) {
            return Err(RequestStructureError::InvalidMethod);
        }
        if !is_origin_form(&self.path) {
            return Err(RequestStructureError::InvalidPath);
        }
        Ok(())
    }
}

/// Whether `path` is a valid origin-form request target.
///
/// This is the narrow v3 rule from `docs/wire-v3.md` §4.3, not the full RFC
/// 3986 `absolute-path` grammar: the path must start with `/` and contain no
/// SP, HTAB, CR, LF, other C0 control, DEL or `#`. Printable ASCII such as
/// `\`, `"`, `<`, `>`, `{`, `|` or `}` and non-ASCII UTF-8 are therefore
/// accepted, and percent-encoding is passed through untouched. Rejecting the
/// control characters is what prevents request-line injection; the remaining
/// character set is a forwarding decision for the server.
fn is_origin_form(path: &str) -> bool {
    path.starts_with('/')
        && path
            .bytes()
            .all(|byte| byte > 0x20 && byte != 0x7f && byte != b'#')
}

impl EncodePayload for Request {
    const FRAME_TYPE: FrameType = FrameType::Request;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        self.validate_structure()?;
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.bytes32(&self.idem_key);
        writer.bytes32(&self.result_id);
        writer.bytes32(&self.base_id);
        writer.u32(self.flags.bits());
        writer.u8(self.encoding.as_u8());
        writer.str16("request.method", &self.method)?;
        writer.str16("request.path", &self.path)?;
        writer.headers(&self.headers)?;
        writer.body(&self.body)?;
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for Request {
    const FRAME_TYPE: FrameType = FrameType::Request;

    fn decode_payload_with_limits(
        payload: &[u8],
        limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let (mut request, body_start, body_len) = Self::decode_fields(payload, limits)?;
        request.body = Bytes::copy_from_slice(&payload[body_start..body_start + body_len]);
        Ok(request)
    }

    fn decode_payload_bytes(payload: &Bytes, limits: &DecodeLimits) -> Result<Self, DecodeError> {
        let (mut request, body_start, body_len) = Self::decode_fields(payload, limits)?;
        request.body = payload.slice(body_start..body_start + body_len);
        Ok(request)
    }
}

impl Request {
    /// Parses every field except the body bytes.
    ///
    /// Returns the request with an empty `body` plus the range of the body
    /// inside `payload`. The range has been checked against the input so both
    /// callers can slice/copy without panicking.
    fn decode_fields(
        payload: &[u8],
        limits: &DecodeLimits,
    ) -> Result<(Self, usize, usize), DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let idem_key = reader.bytes32()?;
        let result_id = reader.bytes32()?;
        let base_id = reader.bytes32()?;
        let flags = RequestFlags::from_bits(reader.u32()?);
        let encoding_byte = reader.u8()?;
        let encoding = RequestEncoding::from_u8(encoding_byte)
            .ok_or(DecodeError::UnknownEncoding(encoding_byte))?;
        let method = reader.str16("request.method")?.to_owned();
        let path = reader.str16("request.path")?.to_owned();
        let headers = reader.headers_with_limit(limits)?;

        let body_len = reader.u64()?;
        let body_start = reader.position();
        let body_len = usize::try_from(body_len).map_err(|_| DecodeError::LengthOverflow {
            field: "body",
            len: body_len,
        })?;
        let remaining = reader.remaining();
        if body_len > remaining {
            return Err(DecodeError::UnexpectedEof {
                needed: body_len,
                remaining,
            });
        }
        let body_end = body_start + body_len;
        if body_end != payload.len() {
            return Err(DecodeError::TrailingBytes {
                remaining: payload.len() - body_end,
            });
        }

        let request = Self {
            request_id,
            idem_key,
            result_id,
            base_id,
            flags,
            encoding,
            method,
            path,
            headers,
            body: Bytes::new(),
        };
        request.validate_structure()?;
        Ok((request, body_start, body_len))
    }
}
