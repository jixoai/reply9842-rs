//! Frame header (`RF98`, version 3, type, u32 payload length) and raw frames.

use std::fmt;

use bytes::{BufMut, Bytes, BytesMut};

use crate::error::{DecodeError, EncodeError};
use crate::limits::DecodeLimits;
use crate::{DEFAULT_MAX_FRAME, MAGIC, WIRE_VERSION};

/// Number of bytes in a frame header.
pub const HEADER_LEN: usize = 10;

/// Frame type byte (`docs/wire-v3.md` §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum FrameType {
    /// 1: client hello.
    Hello = 1,
    /// 2: server hello acknowledgement.
    HelloAck = 2,
    /// 3: client request.
    Request = 3,
    /// 4: response head.
    ResponseHead = 4,
    /// 5: response body chunk.
    ResponseChunk = 5,
    /// 6: response terminator.
    ResponseEnd = 6,
    /// 7: request- or connection-level protocol error.
    Error = 7,
    /// 8: client resume.
    Resume = 8,
    /// 9: server resume information.
    ResumeInfo = 9,
    /// 10: server cannot continue from existing state.
    DeltaMiss = 10,
    /// 11: heartbeat request.
    Ping = 11,
    /// 12: heartbeat reply.
    Pong = 12,
    /// 13: client cancel.
    Cancel = 13,
}

impl FrameType {
    /// Parses the wire byte, returning `None` outside 1..=13.
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Hello),
            2 => Some(Self::HelloAck),
            3 => Some(Self::Request),
            4 => Some(Self::ResponseHead),
            5 => Some(Self::ResponseChunk),
            6 => Some(Self::ResponseEnd),
            7 => Some(Self::Error),
            8 => Some(Self::Resume),
            9 => Some(Self::ResumeInfo),
            10 => Some(Self::DeltaMiss),
            11 => Some(Self::Ping),
            12 => Some(Self::Pong),
            13 => Some(Self::Cancel),
            _ => None,
        }
    }

    /// Returns the wire byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns the permitted direction(s) of this frame type
    /// (`docs/wire-v3.md` §5.1).
    #[must_use]
    pub const fn direction(self) -> FrameDirection {
        match self {
            Self::Hello | Self::Request | Self::Resume | Self::Cancel => {
                FrameDirection::ClientToServer
            }
            Self::HelloAck
            | Self::ResponseHead
            | Self::ResponseChunk
            | Self::ResponseEnd
            | Self::ResumeInfo
            | Self::DeltaMiss => FrameDirection::ServerToClient,
            Self::Error | Self::Ping | Self::Pong => FrameDirection::Both,
        }
    }

    /// Whether a client may send this frame to a server.
    #[must_use]
    pub const fn is_client_to_server(self) -> bool {
        matches!(
            self.direction(),
            FrameDirection::ClientToServer | FrameDirection::Both
        )
    }

    /// Whether a server may send this frame to a client.
    #[must_use]
    pub const fn is_server_to_client(self) -> bool {
        matches!(
            self.direction(),
            FrameDirection::ServerToClient | FrameDirection::Both
        )
    }
}

/// Direction matrix entry for a [`FrameType`] (`docs/wire-v3.md` §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FrameDirection {
    /// Only a client may send this frame.
    ClientToServer,
    /// Only a server may send this frame.
    ServerToClient,
    /// Either side may send this frame.
    Both,
}

impl TryFrom<u8> for FrameType {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, u8> {
        Self::from_u8(value).ok_or(value)
    }
}

impl fmt::Display for FrameType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hello => "HELLO",
            Self::HelloAck => "HELLO_ACK",
            Self::Request => "REQUEST",
            Self::ResponseHead => "RESPONSE_HEAD",
            Self::ResponseChunk => "RESPONSE_CHUNK",
            Self::ResponseEnd => "RESPONSE_END",
            Self::Error => "ERROR",
            Self::Resume => "RESUME",
            Self::ResumeInfo => "RESUME_INFO",
            Self::DeltaMiss => "DELTA_MISS",
            Self::Ping => "PING",
            Self::Pong => "PONG",
            Self::Cancel => "CANCEL",
        })
    }
}

/// A raw frame: a known frame type plus its opaque payload.
///
/// [`Frame::decode`] and [`Frame::decode_with_limit`] require the input to
/// contain exactly one frame. Use [`Frame::decode_prefix`],
/// [`Frame::decode_prefix_with_limit`] or [`Frame::decode_prefix_bytes`] when
/// decoding from a stream buffer that may hold more bytes.
///
/// A partial frame yields [`DecodeError::TruncatedHeader`] or
/// [`DecodeError::TruncatedPayload`]; both report `true` from
/// [`DecodeError::is_incomplete`]. In that case no byte count is returned, so
/// the caller must buffer more bytes and decode again from the same offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Frame type byte.
    pub frame_type: FrameType,
    /// Opaque payload; typed decoding is provided by
    /// [`DecodePayload`](crate::messages::DecodePayload).
    pub payload: Bytes,
}

impl Frame {
    /// Size of the fixed frame header in bytes.
    pub const HEADER_LEN: usize = HEADER_LEN;

    /// Creates a frame from a type and payload.
    pub fn new(frame_type: FrameType, payload: impl Into<Bytes>) -> Self {
        Self {
            frame_type,
            payload: payload.into(),
        }
    }

    /// Creates a frame with an empty payload.
    #[must_use]
    pub fn empty(frame_type: FrameType) -> Self {
        Self {
            frame_type,
            payload: Bytes::new(),
        }
    }

    /// Payload length in bytes.
    #[must_use]
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// Whether the payload is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }

    /// Encodes the frame header and payload.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::PayloadTooLarge`] when the payload does not fit
    /// the u32 length field.
    pub fn encode(&self) -> Result<Bytes, EncodeError> {
        let mut buf = BytesMut::with_capacity(HEADER_LEN + self.payload.len());
        buf.extend_from_slice(&MAGIC);
        buf.put_u8(WIRE_VERSION);
        buf.put_u8(self.frame_type.as_u8());
        buf.put_u32(self.encoded_payload_len()?);
        buf.extend_from_slice(&self.payload);
        Ok(buf.freeze())
    }

    /// Appends the encoded frame to an existing buffer.
    ///
    /// This avoids the intermediate [`Bytes`] allocation of
    /// [`Frame::encode`] when the caller already owns an output buffer.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::PayloadTooLarge`] when the payload does not fit
    /// the u32 length field.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let payload_len = self.encoded_payload_len()?;
        out.reserve(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&MAGIC);
        out.push(WIRE_VERSION);
        out.push(self.frame_type.as_u8());
        out.extend_from_slice(&payload_len.to_be_bytes());
        out.extend_from_slice(&self.payload);
        Ok(())
    }

    fn encoded_payload_len(&self) -> Result<u32, EncodeError> {
        u32::try_from(self.payload.len()).map_err(|_| EncodeError::PayloadTooLarge {
            len: self.payload.len(),
        })
    }

    /// Decodes exactly one frame with the default 32 MiB payload limit.
    ///
    /// # Errors
    ///
    /// Rejects truncated input, bad magic/version, unknown frame types,
    /// oversized payloads and trailing bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        Self::decode_with_limit(buf, DEFAULT_MAX_FRAME)
    }

    /// Decodes exactly one frame with an explicit payload limit.
    ///
    /// # Errors
    ///
    /// Same as [`Frame::decode`]; the limit is compared with the declared
    /// `payload_len` before any payload bytes are read.
    pub fn decode_with_limit(buf: &[u8], max_payload: u32) -> Result<Self, DecodeError> {
        let (frame, consumed) = Self::decode_prefix_with_limit(buf, max_payload)?;
        if consumed != buf.len() {
            return Err(DecodeError::TrailingBytes {
                remaining: buf.len() - consumed,
            });
        }
        Ok(frame)
    }

    /// Decodes exactly one frame with explicit [`DecodeLimits`].
    ///
    /// # Errors
    ///
    /// Same as [`Frame::decode`], using `limits.max_frame` for the payload
    /// budget. Header limits in `limits` apply to typed payload decoding, not
    /// to the raw frame.
    pub fn decode_with_limits(buf: &[u8], limits: &DecodeLimits) -> Result<Self, DecodeError> {
        let (frame, consumed) = Self::decode_prefix_with_limits(buf, limits)?;
        if consumed != buf.len() {
            return Err(DecodeError::TrailingBytes {
                remaining: buf.len() - consumed,
            });
        }
        Ok(frame)
    }

    /// Decodes exactly one frame from a [`Bytes`] buffer, copying no payload
    /// bytes.
    ///
    /// The returned payload is a zero-copy slice of `buf`.
    ///
    /// # Errors
    ///
    /// Same as [`Frame::decode_with_limits`].
    pub fn decode_bytes(buf: &Bytes, limits: &DecodeLimits) -> Result<Self, DecodeError> {
        let (frame, consumed) = Self::decode_prefix_bytes(buf, limits)?;
        if consumed != buf.len() {
            return Err(DecodeError::TrailingBytes {
                remaining: buf.len() - consumed,
            });
        }
        Ok(frame)
    }

    /// Decodes one frame from the start of `buf` with the default limit.
    ///
    /// Returns the frame and the number of bytes consumed. Any bytes after the
    /// frame are left for the caller. When the buffer holds only part of a
    /// frame, the error reports [`DecodeError::is_incomplete`] and the caller
    /// must retry with more bytes.
    ///
    /// # Errors
    ///
    /// Rejects truncated input, bad magic/version, unknown frame types and
    /// oversized payloads.
    pub fn decode_prefix(buf: &[u8]) -> Result<(Self, usize), DecodeError> {
        Self::decode_prefix_with_limit(buf, DEFAULT_MAX_FRAME)
    }

    /// Decodes one frame from the start of `buf` with an explicit payload
    /// limit.
    ///
    /// The limit applies to the payload only; it does not include the 10-byte
    /// header.
    ///
    /// # Errors
    ///
    /// Rejects truncated input, bad magic/version, unknown frame types and
    /// payloads larger than `max_payload`. Truncation errors report `true`
    /// from [`DecodeError::is_incomplete`].
    pub fn decode_prefix_with_limit(
        buf: &[u8],
        max_payload: u32,
    ) -> Result<(Self, usize), DecodeError> {
        let (frame_type, payload_len) = parse_header(buf, max_payload)?;
        let payload_len_usize =
            usize::try_from(payload_len).map_err(|_| DecodeError::LengthOverflow {
                field: "frame payload",
                len: u64::from(payload_len),
            })?;

        let available = buf.len() - HEADER_LEN;
        if payload_len_usize > available {
            return Err(DecodeError::TruncatedPayload {
                declared: payload_len,
                available,
            });
        }
        let payload_end = HEADER_LEN + payload_len_usize;
        let payload = Bytes::copy_from_slice(&buf[HEADER_LEN..payload_end]);

        Ok((
            Self {
                frame_type,
                payload,
            },
            payload_end,
        ))
    }

    /// Decodes one frame from the start of `buf` with explicit
    /// [`DecodeLimits`].
    ///
    /// # Errors
    ///
    /// Same as [`Frame::decode_prefix_with_limit`], using `limits.max_frame`.
    pub fn decode_prefix_with_limits(
        buf: &[u8],
        limits: &DecodeLimits,
    ) -> Result<(Self, usize), DecodeError> {
        Self::decode_prefix_with_limit(buf, limits.max_frame)
    }

    /// Decodes one frame from the start of a [`Bytes`] buffer, slicing the
    /// payload without copying it.
    ///
    /// Returns the frame and the number of bytes consumed. Bytes after the
    /// frame are left for the caller.
    ///
    /// # Errors
    ///
    /// Same as [`Frame::decode_prefix_with_limits`].
    pub fn decode_prefix_bytes(
        buf: &Bytes,
        limits: &DecodeLimits,
    ) -> Result<(Self, usize), DecodeError> {
        let (frame_type, payload_len) = parse_header(buf, limits.max_frame)?;
        let payload_len_usize =
            usize::try_from(payload_len).map_err(|_| DecodeError::LengthOverflow {
                field: "frame payload",
                len: u64::from(payload_len),
            })?;

        let available = buf.len() - HEADER_LEN;
        if payload_len_usize > available {
            return Err(DecodeError::TruncatedPayload {
                declared: payload_len,
                available,
            });
        }
        let payload_end = HEADER_LEN + payload_len_usize;
        let payload = buf.slice(HEADER_LEN..payload_end);

        Ok((
            Self {
                frame_type,
                payload,
            },
            payload_end,
        ))
    }
}

/// Parses and validates the fixed 10-byte frame header.
fn parse_header(buf: &[u8], max_payload: u32) -> Result<(FrameType, u32), DecodeError> {
    if buf.len() < HEADER_LEN {
        return Err(DecodeError::TruncatedHeader {
            available: buf.len(),
        });
    }

    let mut magic = [0u8; 4];
    magic.copy_from_slice(&buf[..4]);
    if magic != MAGIC {
        return Err(DecodeError::BadMagic { found: magic });
    }

    let version = buf[4];
    if version != WIRE_VERSION {
        return Err(DecodeError::UnsupportedVersion { found: version });
    }

    let frame_type = FrameType::from_u8(buf[5]).ok_or(DecodeError::UnknownFrameType(buf[5]))?;

    let payload_len = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]);
    if payload_len > max_payload {
        return Err(DecodeError::PayloadTooLarge {
            len: payload_len,
            max: max_payload,
        });
    }

    Ok((frame_type, payload_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello_frame() -> Frame {
        Frame::new(FrameType::Hello, Bytes::from_static(b"payload"))
    }

    #[test]
    fn round_trip() {
        let frame = hello_frame();
        let encoded = frame.encode().unwrap();
        assert_eq!(&encoded[..4], b"RF98");
        assert_eq!(encoded[4], 3);
        assert_eq!(encoded[5], 1);
        assert_eq!(&encoded[6..10], &[0, 0, 0, 7]);
        assert_eq!(&encoded[10..], b"payload");
        assert_eq!(Frame::decode(&encoded).unwrap(), frame);
    }

    #[test]
    fn prefix_decoding_consumes_one_frame() {
        let first = hello_frame();
        let second = Frame::new(FrameType::Ping, Bytes::from_static(b"ping"));
        let mut bytes = first.encode().unwrap().to_vec();
        bytes.extend_from_slice(&second.encode().unwrap());
        let (decoded, consumed) = Frame::decode_prefix(&bytes).unwrap();
        assert_eq!(decoded, first);
        assert_eq!(consumed, 17);
        let (decoded, second_consumed) = Frame::decode_prefix(&bytes[consumed..]).unwrap();
        assert_eq!(decoded, second);
        assert_eq!(second_consumed, 14);
    }

    #[test]
    fn rejects_short_header() {
        assert_eq!(
            Frame::decode(b"RF9").unwrap_err(),
            DecodeError::TruncatedHeader { available: 3 }
        );
    }

    #[test]
    fn rejects_bad_magic() {
        let mut bytes = hello_frame().encode().unwrap().to_vec();
        bytes[0] = b'X';
        assert_eq!(
            Frame::decode(&bytes).unwrap_err(),
            DecodeError::BadMagic { found: *b"XF98" }
        );
    }

    #[test]
    fn rejects_bad_version() {
        let mut bytes = hello_frame().encode().unwrap().to_vec();
        bytes[4] = 2;
        assert_eq!(
            Frame::decode(&bytes).unwrap_err(),
            DecodeError::UnsupportedVersion { found: 2 }
        );
    }

    #[test]
    fn rejects_unknown_type() {
        let mut bytes = hello_frame().encode().unwrap().to_vec();
        bytes[5] = 0x7f;
        assert_eq!(
            Frame::decode(&bytes).unwrap_err(),
            DecodeError::UnknownFrameType(0x7f)
        );
        assert_eq!(FrameType::from_u8(0), None);
        assert_eq!(FrameType::from_u8(14), None);
        assert_eq!(FrameType::try_from(3), Ok(FrameType::Request));
        assert_eq!(FrameType::try_from(14), Err(14));
    }

    #[test]
    fn rejects_oversized_declared_payload() {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&[WIRE_VERSION, 1]);
        bytes.extend_from_slice(&(DEFAULT_MAX_FRAME + 1).to_be_bytes());
        assert_eq!(
            Frame::decode(&bytes).unwrap_err(),
            DecodeError::PayloadTooLarge {
                len: DEFAULT_MAX_FRAME + 1,
                max: DEFAULT_MAX_FRAME,
            }
        );
    }

    #[test]
    fn custom_limit() {
        let bytes = hello_frame().encode().unwrap();
        assert_eq!(
            Frame::decode_with_limit(&bytes, 6).unwrap_err(),
            DecodeError::PayloadTooLarge { len: 7, max: 6 }
        );
        assert!(Frame::decode_with_limit(&bytes, 7).is_ok());
    }

    #[test]
    fn rejects_truncated_payload() {
        let bytes = hello_frame().encode().unwrap();
        assert_eq!(
            Frame::decode(&bytes[..12]).unwrap_err(),
            DecodeError::TruncatedPayload {
                declared: 7,
                available: 2,
            }
        );
    }

    #[test]
    fn exact_decode_rejects_trailing_bytes() {
        let mut bytes = hello_frame().encode().unwrap().to_vec();
        bytes.push(0);
        assert_eq!(
            Frame::decode(&bytes).unwrap_err(),
            DecodeError::TrailingBytes { remaining: 1 }
        );
    }

    #[test]
    fn empty_payload() {
        let frame = Frame::empty(FrameType::Ping);
        let encoded = frame.encode().unwrap();
        assert_eq!(&encoded[..], b"RF98\x03\x0b\0\0\0\0");
        assert_eq!(Frame::decode(&encoded).unwrap(), frame);
    }
}
