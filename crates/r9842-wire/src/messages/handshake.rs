//! Handshake payloads: `HELLO` and `HELLO_ACK`.

use bytes::Bytes;

use crate::PROTOCOL_VERSION;
use crate::error::{DecodeError, EncodeError};
use crate::features::{AuthMode, Feature};
use crate::frame::FrameType;
use crate::limits::DecodeLimits;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Client hello (`HELLO`, frame type 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// Protocol version; `docs/wire-v3.md` requires 3.
    pub protocol_version: u16,
    /// Client identifier, for example `reply9842-rs/0.1.0`.
    pub client: String,
    /// Feature bits supported by the client.
    pub features: Feature,
    /// Largest frame payload the client accepts.
    pub max_frame: u32,
    /// Opaque auth token; empty when none.
    pub auth_token: Bytes,
}

impl EncodePayload for Hello {
    const FRAME_TYPE: FrameType = FrameType::Hello;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(EncodeError::UnsupportedProtocolVersion(
                self.protocol_version,
            ));
        }
        let mut writer = Writer::new();
        writer.u16(self.protocol_version);
        writer.str16("hello.client", &self.client)?;
        writer.u32(self.features.bits());
        writer.u32(self.max_frame);
        writer.blob16("hello.auth_token", &self.auth_token)?;
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for Hello {
    const FRAME_TYPE: FrameType = FrameType::Hello;

    fn decode_payload_with_limits(
        payload: &[u8],
        _limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let protocol_version = reader.u16()?;
        if protocol_version != PROTOCOL_VERSION {
            return Err(DecodeError::UnsupportedProtocolVersion(protocol_version));
        }
        let client = reader.str16("hello.client")?.to_owned();
        let features = Feature::from_bits(reader.u32()?);
        let max_frame = reader.u32()?;
        let auth_token = Bytes::copy_from_slice(reader.blob16()?);
        reader.finish()?;
        Ok(Self {
            protocol_version,
            client,
            features,
            max_frame,
            auth_token,
        })
    }
}

/// Server hello acknowledgement (`HELLO_ACK`, frame type 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAck {
    /// Protocol version; must be 3.
    pub protocol_version: u16,
    /// Enabled feature intersection.
    pub features: Feature,
    /// Largest frame payload the server accepts.
    pub max_frame: u32,
    /// Largest request body the server accepts.
    pub max_request_bytes: u64,
    /// How long the server retains responses for resume.
    pub resume_ttl_secs: u32,
    /// Authentication policy applied to this connection.
    pub auth_mode: AuthMode,
    /// Server identifier.
    pub server: String,
}

impl EncodePayload for HelloAck {
    const FRAME_TYPE: FrameType = FrameType::HelloAck;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(EncodeError::UnsupportedProtocolVersion(
                self.protocol_version,
            ));
        }
        let mut writer = Writer::new();
        writer.u16(self.protocol_version);
        writer.u32(self.features.bits());
        writer.u32(self.max_frame);
        writer.u64(self.max_request_bytes);
        writer.u32(self.resume_ttl_secs);
        writer.u8(self.auth_mode.as_u8());
        writer.str16("hello_ack.server", &self.server)?;
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for HelloAck {
    const FRAME_TYPE: FrameType = FrameType::HelloAck;

    fn decode_payload_with_limits(
        payload: &[u8],
        _limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let protocol_version = reader.u16()?;
        if protocol_version != PROTOCOL_VERSION {
            return Err(DecodeError::UnsupportedProtocolVersion(protocol_version));
        }
        let features = Feature::from_bits(reader.u32()?);
        let max_frame = reader.u32()?;
        let max_request_bytes = reader.u64()?;
        let resume_ttl_secs = reader.u32()?;
        let auth_mode_byte = reader.u8()?;
        let auth_mode = AuthMode::from_u8(auth_mode_byte)
            .ok_or(DecodeError::InvalidAuthMode(auth_mode_byte))?;
        let server = reader.str16("hello_ack.server")?.to_owned();
        reader.finish()?;
        Ok(Self {
            protocol_version,
            features,
            max_frame,
            max_request_bytes,
            resume_ttl_secs,
            auth_mode,
            server,
        })
    }
}
