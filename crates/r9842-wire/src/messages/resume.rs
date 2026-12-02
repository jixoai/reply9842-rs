//! Resume payloads: `RESUME` and `RESUME_INFO`.

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError};
use crate::features::{ResumeFlags, ResumeInfoFlags};
use crate::frame::FrameType;
use crate::headers::Headers;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Client resume request (`RESUME`, frame type 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    /// New request id for the resumed stream.
    pub request_id: u64,
    /// Identity of the logical request being resumed.
    pub idem_key: [u8; 32],
    /// Plaintext bytes already delivered downstream; authoritative offset.
    pub from: u64,
    /// Last SSE event id, or empty when unknown.
    pub event_id: String,
    /// Resume flags.
    pub flags: ResumeFlags,
}

impl EncodePayload for Resume {
    const FRAME_TYPE: FrameType = FrameType::Resume;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.bytes32(&self.idem_key);
        writer.u64(self.from);
        writer.str16("resume.event_id", &self.event_id)?;
        writer.u32(self.flags.bits());
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for Resume {
    const FRAME_TYPE: FrameType = FrameType::Resume;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let idem_key = reader.bytes32()?;
        let from = reader.u64()?;
        let event_id = reader.str16("resume.event_id")?.to_owned();
        let flags = ResumeFlags::from_bits(reader.u32()?);
        reader.finish()?;
        Ok(Self {
            request_id,
            idem_key,
            from,
            event_id,
            flags,
        })
    }
}

/// Server resume information (`RESUME_INFO`, frame type 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeInfo {
    /// Request id assigned to the resumed stream.
    pub request_id: u64,
    /// Status when headers are already known, or 0 when the client must wait
    /// for a `RESPONSE_HEAD`.
    pub status: u16,
    /// Resume information flags.
    pub flags: ResumeInfoFlags,
    /// Plaintext bytes stored so far.
    pub written: u64,
    /// Headers retained with the response; empty when `status == 0`.
    pub headers: Headers,
    /// Upstream diagnostic; empty when none.
    pub upstream_error: String,
}

impl EncodePayload for ResumeInfo {
    const FRAME_TYPE: FrameType = FrameType::ResumeInfo;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        let mut writer = Writer::new();
        writer.u64(self.request_id);
        writer.u16(self.status);
        writer.u32(self.flags.bits());
        writer.u64(self.written);
        writer.headers(&self.headers)?;
        writer.str16("resume_info.upstream_error", &self.upstream_error)?;
        Ok(writer.into_bytes())
    }
}

impl DecodePayload for ResumeInfo {
    const FRAME_TYPE: FrameType = FrameType::ResumeInfo;

    fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let status = reader.u16()?;
        if status != 0 && !(100..=599).contains(&status) {
            return Err(DecodeError::InvalidStatus(status));
        }
        let flags = ResumeInfoFlags::from_bits(reader.u32()?);
        let written = reader.u64()?;
        let headers = reader.headers()?;
        let upstream_error = reader.str16("resume_info.upstream_error")?.to_owned();
        reader.finish()?;
        Ok(Self {
            request_id,
            status,
            flags,
            written,
            headers,
            upstream_error,
        })
    }
}
