//! Response and error payloads: `RESPONSE_HEAD`, `RESPONSE_CHUNK`,
//! `RESPONSE_END`, `ERROR` and `DELTA_MISS`.

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError, ErrorCode};
use crate::features::{ResponseEncoding, ResponseFlags};
use crate::frame::FrameType;
use crate::headers::Headers;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Response head (`RESPONSE_HEAD`, frame type 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    /// Request this response belongs to.
    pub request_id: u64,
    /// HTTP status, 100–599.
    pub status: u16,
    /// Response flags.
    pub flags: ResponseFlags,
    /// Body encoding.
    pub encoding: ResponseEncoding,
    /// Plaintext body length, or −1 when unknown.
    pub body_len: i64,
    /// Response headers in wire order.
    pub headers: Headers,
}

impl EncodePayload for ResponseHead {
    const FRAME_TYPE: FrameType = FrameType::ResponseHead;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.u16(self.status);
        writer.u32(self.flags.bits());
        writer.u8(self.encoding.as_u8());
        writer.i64(self.body_len);
        writer.headers(&self.headers)?;
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for ResponseHead {
    const FRAME_TYPE: FrameType = FrameType::ResponseHead;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let status = reader.u16()?;
        if !(100..=599).contains(&status) {
            return Err(DecodeError::InvalidStatus(status));
        }
        let flags = ResponseFlags::from_bits(reader.u32()?);
        let encoding_byte = reader.u8()?;
        let encoding = ResponseEncoding::from_u8(encoding_byte)
            .ok_or(DecodeError::UnknownEncoding(encoding_byte))?;
        let body_len = reader.i64()?;
        if body_len < -1 {
            return Err(DecodeError::InvalidBodyLen(body_len));
        }
        let headers = reader.headers()?;
        reader.finish()?;
        Ok(Self {
            request_id,
            status,
            flags,
            encoding,
            body_len,
            headers,
        })
    }
}

/// Response body chunk (`RESPONSE_CHUNK`, frame type 5).
///
/// `data` is all payload bytes after `request_id`; an empty chunk is valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseChunk {
    /// Request this chunk belongs to.
    pub request_id: u64,
    /// Plaintext bytes, or a slice of the zstd stream when `COMPRESSED` is set.
    pub data: Bytes,
}

impl EncodePayload for ResponseChunk {
    const FRAME_TYPE: FrameType = FrameType::ResponseChunk;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.raw(&self.data);
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for ResponseChunk {
    const FRAME_TYPE: FrameType = FrameType::ResponseChunk;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let data = Bytes::copy_from_slice(reader.rest());
        Ok(Self { request_id, data })
    }
}

/// Normal response terminator (`RESPONSE_END`, frame type 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseEnd {
    /// Request this terminator belongs to.
    pub request_id: u64,
    /// Plaintext bytes produced for this response.
    pub body_written: u64,
}

impl EncodePayload for ResponseEnd {
    const FRAME_TYPE: FrameType = FrameType::ResponseEnd;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.u64(self.body_written);
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for ResponseEnd {
    const FRAME_TYPE: FrameType = FrameType::ResponseEnd;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let body_written = reader.u64()?;
        reader.finish()?;
        Ok(Self {
            request_id,
            body_written,
        })
    }
}

/// Protocol error (`ERROR`, frame type 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorFrame {
    /// Request id, or 0 for a connection-level fatal error.
    pub request_id: u64,
    /// Numeric protocol error code.
    pub code: ErrorCode,
    /// Retryable hint exactly as carried on the wire.
    ///
    /// [`ErrorFrame::new`] derives it from [`ErrorCode::is_retryable`]. The
    /// specification does not say whether a peer's byte must match the code
    /// mapping, so decoding preserves the wire value instead of overriding it.
    pub retryable: bool,
    /// Human-readable diagnostic.
    pub message: String,
}

impl ErrorFrame {
    /// Creates an error frame whose `retryable` flag follows the code mapping.
    pub fn new(request_id: u64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            request_id,
            code,
            retryable: code.is_retryable(),
            message: message.into(),
        }
    }
}

impl EncodePayload for ErrorFrame {
    const FRAME_TYPE: FrameType = FrameType::Error;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.u16(self.code.as_u16());
        writer.u8(u8::from(self.retryable));
        writer.str16("error.message", &self.message)?;
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for ErrorFrame {
    const FRAME_TYPE: FrameType = FrameType::Error;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let code = ErrorCode::from_u16(reader.u16()?);
        let retryable_byte = reader.u8()?;
        let retryable = match retryable_byte {
            0 => false,
            1 => true,
            value => {
                return Err(DecodeError::InvalidBoolean {
                    field: "error.retryable",
                    value,
                });
            }
        };
        let message = reader.str16("error.message")?.to_owned();
        reader.finish()?;
        Ok(Self {
            request_id,
            code,
            retryable,
            message,
        })
    }
}

/// "Cannot continue this request from existing state" (`DELTA_MISS`, type 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaMiss {
    /// Request that must be re-issued in full.
    pub request_id: u64,
}

impl EncodePayload for DeltaMiss {
    const FRAME_TYPE: FrameType = FrameType::DeltaMiss;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for DeltaMiss {
    const FRAME_TYPE: FrameType = FrameType::DeltaMiss;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        reader.finish()?;
        Ok(Self { request_id })
    }
}
