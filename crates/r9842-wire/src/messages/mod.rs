//! Typed payloads for every frame type (1..=13).
//!
//! Each payload implements [`EncodePayload`] and [`DecodePayload`]. The
//! `to_frame`/`from_frame` helpers attach the correct [`FrameType`] and reject
//! a mismatched frame type. Decoding is strict: fixed-layout payloads reject
//! trailing bytes and variable-length fields are bounds-checked.

mod control;
mod handshake;
mod request;
mod response;
mod resume;

pub use control::{Cancel, Ping, Pong};
pub use handshake::{Hello, HelloAck};
pub use request::Request;
pub use response::{DeltaMiss, ErrorFrame, ResponseChunk, ResponseEnd, ResponseHead};
pub use resume::{Resume, ResumeInfo};

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError};
use crate::frame::{Frame, FrameType};
use crate::limits::DecodeLimits;

/// A typed frame payload that can be encoded as a whole frame.
pub trait EncodePayload {
    /// Frame type carried by this payload.
    const FRAME_TYPE: FrameType;

    /// Encodes only the payload bytes (without the 10-byte frame header).
    ///
    /// Implementations perform the same value-domain checks as decoding and
    /// enforce the fixed v3 header limits (256 KiB and 1024 lines), so a
    /// payload that encodes successfully passes every check the decoder
    /// applies to the payload bytes themselves. Limits that depend on the
    /// deployment stay the caller's responsibility: the negotiated `max_frame`
    /// bounds the whole frame, and a peer may tighten the header limits with
    /// [`DecodePayload::decode_payload_with_limits`].
    ///
    /// The encoder does not enforce the negotiated `max_frame`: payloads are
    /// limited only by the u32 frame length field, and [`Self::to_frame`]
    /// reports [`EncodeError::PayloadTooLarge`] when that field overflows.
    ///
    /// # Errors
    ///
    /// Returns an error for values that cannot be represented on the wire or
    /// violate a v3 value range (oversized fields, invalid status/version,
    /// invalid HTTP method/path, forbidden header bytes, header blocks over
    /// the fixed limits, broken resume invariants).
    fn encode_payload(&self) -> Result<Bytes, EncodeError>;

    /// Encodes the payload and wraps it in a [`Frame`] of the correct type.
    ///
    /// # Errors
    ///
    /// Same as [`EncodePayload::encode_payload`], plus
    /// [`EncodeError::PayloadTooLarge`] if the payload exceeds the u32 frame
    /// length field.
    fn to_frame(&self) -> Result<Frame, EncodeError> {
        let payload = self.encode_payload()?;
        let len = payload.len();
        if u32::try_from(len).is_err() {
            return Err(EncodeError::PayloadTooLarge { len });
        }
        Ok(Frame::new(Self::FRAME_TYPE, payload))
    }
}

/// A typed frame payload that can be decoded from a whole frame.
///
/// [`DecodePayload::decode_payload`] and [`DecodePayload::from_frame`] apply
/// [`DecodeLimits::default`]: a 256 KiB header block and 1024 header lines.
/// Use the `*_with_limits` variants to tighten the limits.
pub trait DecodePayload: Sized {
    /// Frame type carried by this payload.
    const FRAME_TYPE: FrameType;

    /// Decodes a payload from its frame payload bytes with explicit limits.
    ///
    /// # Errors
    ///
    /// Rejects truncated or malformed fields, invalid UTF-8, invalid header
    /// blocks, values outside the v3 ranges, violated structural invariants
    /// and trailing bytes in fixed-layout payloads.
    fn decode_payload_with_limits(
        payload: &[u8],
        limits: &DecodeLimits,
    ) -> Result<Self, DecodeError>;

    /// Decodes a payload from its frame payload bytes with the default
    /// [`DecodeLimits`].
    ///
    /// # Errors
    ///
    /// Same as [`DecodePayload::decode_payload_with_limits`].
    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        Self::decode_payload_with_limits(payload, &DecodeLimits::default())
    }

    /// Decodes a payload from a [`Bytes`] payload, allowing implementations to
    /// slice large variable-length fields (request body, response chunk)
    /// without copying.
    ///
    /// The default implementation delegates to
    /// [`DecodePayload::decode_payload_with_limits`].
    ///
    /// # Errors
    ///
    /// Same as [`DecodePayload::decode_payload_with_limits`].
    fn decode_payload_bytes(payload: &Bytes, limits: &DecodeLimits) -> Result<Self, DecodeError> {
        Self::decode_payload_with_limits(payload, limits)
    }

    /// Decodes a payload from a frame with explicit limits, checking the frame
    /// type first.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedFrameType`] for a different frame type,
    /// otherwise the same errors as
    /// [`DecodePayload::decode_payload_with_limits`].
    fn from_frame_with_limits(frame: &Frame, limits: &DecodeLimits) -> Result<Self, DecodeError> {
        if frame.frame_type != Self::FRAME_TYPE {
            return Err(DecodeError::UnexpectedFrameType {
                expected: Self::FRAME_TYPE,
                actual: frame.frame_type,
            });
        }
        Self::decode_payload_bytes(&frame.payload, limits)
    }

    /// Decodes a payload from a frame with the default [`DecodeLimits`],
    /// checking the frame type first.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedFrameType`] for a different frame type,
    /// otherwise the same errors as [`DecodePayload::decode_payload`].
    fn from_frame(frame: &Frame) -> Result<Self, DecodeError> {
        Self::from_frame_with_limits(frame, &DecodeLimits::default())
    }
}
