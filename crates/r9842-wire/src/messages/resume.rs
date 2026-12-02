//! Resume payloads: `RESUME` and `RESUME_INFO`.

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError, ResumeStructureError};
use crate::features::{ResumeFlags, ResumeInfoFlags};
use crate::frame::FrameType;
use crate::headers::Headers;
use crate::limits::DecodeLimits;
use crate::messages::{DecodePayload, EncodePayload};
use crate::primitives::{Reader, Writer};

/// Client resume request (`RESUME`, frame type 8).
///
/// `idem_key` identifies the logical request being resumed and is mandatory in
/// v3: a zero key is a protocol error (`docs/wire-v3.md` §6), and the new
/// `request_id` must be non-zero like a `REQUEST` id. Both decoding and
/// encoding enforce these invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    /// New request id for the resumed stream; non-zero.
    pub request_id: u64,
    /// Identity of the logical request being resumed; non-zero.
    pub idem_key: [u8; 32],
    /// Plaintext bytes already delivered downstream; authoritative offset.
    pub from: u64,
    /// Last SSE event id, or empty when unknown.
    pub event_id: String,
    /// Resume flags.
    pub flags: ResumeFlags,
}

impl Resume {
    /// Checks the v3 structural invariants of a resume request.
    ///
    /// # Errors
    ///
    /// Returns the first violated invariant.
    pub fn validate_structure(&self) -> Result<(), ResumeStructureError> {
        if self.request_id == 0 {
            return Err(ResumeStructureError::ZeroRequestId);
        }
        if self.idem_key == [0u8; 32] {
            return Err(ResumeStructureError::ZeroIdemKey);
        }
        Ok(())
    }
}

impl EncodePayload for Resume {
    const FRAME_TYPE: FrameType = FrameType::Resume;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        self.validate_structure()?;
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

    fn decode_payload_with_limits(
        payload: &[u8],
        _limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let idem_key = reader.bytes32()?;
        let from = reader.u64()?;
        let event_id = reader.str16("resume.event_id")?.to_owned();
        let flags = ResumeFlags::from_bits(reader.u32()?);
        reader.finish()?;
        let resume = Self {
            request_id,
            idem_key,
            from,
            event_id,
            flags,
        };
        resume.validate_structure()?;
        Ok(resume)
    }
}

/// Server resume information (`RESUME_INFO`, frame type 9).
///
/// v3 invariants (`docs/wire-v3.md` §4.9):
/// - `status == 0` requires empty `headers` and no [`ResumeInfoFlags::COMPLETE`];
/// - `COMPLETE` implies `status != 0`.
///
/// Both decoding and encoding enforce these invariants.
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

impl ResumeInfo {
    /// Checks the v3 status range and the `status == 0` invariants.
    fn validate(&self) -> Result<(), EncodeError> {
        if self.status != 0 && !(100..=599).contains(&self.status) {
            return Err(EncodeError::InvalidValue {
                field: "resume_info.status",
                value: i64::from(self.status),
            });
        }
        if self.status == 0 {
            if !self.headers.is_empty() {
                return Err(EncodeError::InvalidResumeInfo {
                    reason: "status 0 requires empty headers",
                });
            }
            if self.flags.contains(ResumeInfoFlags::COMPLETE) {
                return Err(EncodeError::InvalidResumeInfo {
                    reason: "status 0 must not be COMPLETE",
                });
            }
        }
        Ok(())
    }
}

impl EncodePayload for ResumeInfo {
    const FRAME_TYPE: FrameType = FrameType::ResumeInfo;

    fn encode_payload(&self) -> Result<Bytes, EncodeError> {
        self.validate()?;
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

    fn decode_payload_with_limits(
        payload: &[u8],
        limits: &DecodeLimits,
    ) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(payload);
        let request_id = reader.u64()?;
        let status = reader.u16()?;
        if status != 0 && !(100..=599).contains(&status) {
            return Err(DecodeError::InvalidStatus(status));
        }
        let flags = ResumeInfoFlags::from_bits(reader.u32()?);
        let written = reader.u64()?;
        let headers = reader.headers_with_limit(limits)?;
        let upstream_error = reader.str16("resume_info.upstream_error")?.to_owned();
        reader.finish()?;
        if status == 0 {
            if !headers.is_empty() {
                return Err(DecodeError::ResumeInfoHeadersWithoutStatus);
            }
            if flags.contains(ResumeInfoFlags::COMPLETE) {
                return Err(DecodeError::ResumeInfoCompleteWithoutStatus);
            }
        }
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
