//! `REQUEST` payload (frame type 3).

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError, RequestStructureError};
use crate::features::{RequestEncoding, RequestFlags};
use crate::frame::FrameType;
use crate::headers::Headers;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Client request (`REQUEST`, frame type 3).
///
/// Field order on the wire is exactly the declaration order:
/// `request_id`, `idem_key`, `result_id`, `base_id`, `flags`, `encoding`,
/// `method`, `path`, `headers`, `body`.
///
/// Decoding checks bytes and fixed widths only. Call
/// [`Request::validate_structure`] to enforce the v3 request invariants before
/// using the request; feature negotiation, method/path syntax and digest
/// verification belong to upper layers.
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
    /// HTTP method.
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
    /// This is intentionally shallow:
    /// - `request_id` and `idem_key` must be non-zero;
    /// - `encoding=dcz2` requires a non-zero `base_id`;
    /// - any other encoding requires an all-zero `base_id`.
    ///
    /// It does **not** verify `result_id`/`base_id` digests (that needs
    /// `r9842-codec`), does not check that a flag's feature was negotiated and
    /// does not validate HTTP syntax. Those are semantic checks for the client
    /// or server state machine.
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
            RequestEncoding::Dcz2 if !has_base => Err(RequestStructureError::MissingDeltaBase),
            RequestEncoding::Identity | RequestEncoding::Zstd if has_base => {
                Err(RequestStructureError::UnexpectedDeltaBase)
            }
            _ => Ok(()),
        }
    }
}

impl EncodePayload for Request {
    const FRAME_TYPE: FrameType = FrameType::Request;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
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

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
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
        let headers = reader.headers()?;
        let body = Bytes::copy_from_slice(reader.body()?);
        reader.finish()?;
        Ok(Self {
            request_id,
            idem_key,
            result_id,
            base_id,
            flags,
            encoding,
            method,
            path,
            headers,
            body,
        })
    }
}
