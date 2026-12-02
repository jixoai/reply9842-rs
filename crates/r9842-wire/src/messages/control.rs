//! Control payloads: `PING`, `PONG` and `CANCEL`.

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError};
use crate::frame::FrameType;
use crate::limits::DecodeLimits;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Heartbeat request (`PING`, frame type 11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ping {
    /// Echoed unchanged by the peer in `PONG`.
    pub nonce: u64,
}

impl EncodePayload for Ping {
    const FRAME_TYPE: FrameType = FrameType::Ping;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.nonce);
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for Ping {
    const FRAME_TYPE: FrameType = FrameType::Ping;

    fn decode_payload_with_limits(
        payload: &[u8],
        _limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let nonce = reader.u64()?;
        reader.finish()?;
        Ok(Self { nonce })
    }
}

/// Heartbeat reply (`PONG`, frame type 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pong {
    /// The nonce received in the corresponding `PING`.
    pub nonce: u64,
}

impl EncodePayload for Pong {
    const FRAME_TYPE: FrameType = FrameType::Pong;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.nonce);
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for Pong {
    const FRAME_TYPE: FrameType = FrameType::Pong;

    fn decode_payload_with_limits(
        payload: &[u8],
        _limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let nonce = reader.u64()?;
        reader.finish()?;
        Ok(Self { nonce })
    }
}

/// Client cancel (`CANCEL`, frame type 13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancel {
    /// Request to cancel.
    pub request_id: u64,
    /// `true` asks the server to finish and retain the response for resume;
    /// `false` aborts the upstream request.
    pub keep_upstream: bool,
}

impl EncodePayload for Cancel {
    const FRAME_TYPE: FrameType = FrameType::Cancel;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.u8(u8::from(self.keep_upstream));
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for Cancel {
    const FRAME_TYPE: FrameType = FrameType::Cancel;

    fn decode_payload_with_limits(
        payload: &[u8],
        _limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let keep_upstream_byte = reader.u8()?;
        let keep_upstream = match keep_upstream_byte {
            0 => false,
            1 => true,
            value => {
                return Err(DecodeError::InvalidBoolean {
                    field: "cancel.keep_upstream",
                    value,
                });
            }
        };
        reader.finish()?;
        Ok(Self {
            request_id,
            keep_upstream,
        })
    }
}
