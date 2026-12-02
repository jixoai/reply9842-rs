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

/// A typed frame payload that can be encoded as a whole frame.
pub trait EncodePayload {
    /// Frame type carried by this payload.
    const FRAME_TYPE: FrameType;

    /// Encodes only the payload bytes (without the 10-byte frame header).
    ///
    /// # Errors
    ///
    /// Returns an error for values that cannot be represented on the wire
    /// (oversized string/blob/header fields, forbidden header bytes).
    fn encode_payload(&self) -> Result<Bytes, EncodeError>;

    /// Encodes the payload and wraps it in a [`Frame`] of the correct type.
    ///
    /// # Errors
    ///
    /// Same as [`EncodePayload::encode_payload`].
    fn to_frame(&self) -> Result<Frame, EncodeError> {
        Ok(Frame::new(Self::FRAME_TYPE, self.encode_payload()?))
    }
}

/// A typed frame payload that can be decoded from a whole frame.
pub trait DecodePayload: Sized {
    /// Frame type carried by this payload.
    const FRAME_TYPE: FrameType;

    /// Decodes a payload from its frame payload bytes.
    ///
    /// # Errors
    ///
    /// Rejects truncated or malformed fields, invalid UTF-8, invalid header
    /// blocks and trailing bytes in fixed-layout payloads.
    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError>;

    /// Decodes a payload from a frame, checking the frame type first.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedFrameType`] for a different frame type,
    /// otherwise the same errors as [`DecodePayload::decode_payload`].
    fn from_frame(frame: &Frame) -> Result<Self, DecodeError> {
        if frame.frame_type != Self::FRAME_TYPE {
            return Err(DecodeError::UnexpectedFrameType {
                expected: Self::FRAME_TYPE,
                actual: frame.frame_type,
            });
        }
        Self::decode_payload(&frame.payload)
    }
}
