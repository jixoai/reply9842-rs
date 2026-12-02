//! Bounds-checked readers and writers for wire primitives.
//!
//! All integers are big-endian. `str16`/`blob16` use a u16 byte length,
//! `bytes32` is exactly 32 bytes, `body` uses a u64 byte length and `headers`
//! is a u32-prefixed header block (see [`crate::headers`]).
//!
//! The reader never panics on malformed input: every access is length-checked
//! and reports [`DecodeError::UnexpectedEof`] when bytes are missing.

use bytes::Bytes;

use crate::error::{DecodeError, EncodeError};
use crate::headers::{self, BlockError, Headers};
use crate::limits::{DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT, DecodeLimits};

/// A cursor over a byte slice with bounds-checked primitive decoders.
#[derive(Debug, Clone, Copy)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Creates a reader positioned at the start of `buf`.
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Number of bytes consumed so far.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Number of bytes left.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Whether the reader is exhausted.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Takes exactly `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] when fewer bytes remain.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        let remaining = self.remaining();
        if len > remaining {
            return Err(DecodeError::UnexpectedEof {
                needed: len,
                remaining,
            });
        }
        let start = self.pos;
        let end = start + len;
        self.pos = end;
        Ok(&self.buf[start..end])
    }

    /// Reads a u8.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] at end of input.
    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    /// Reads a big-endian u16.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] at end of input.
    pub fn u16(&mut self) -> Result<u16, DecodeError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    /// Reads a big-endian u32.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] at end of input.
    pub fn u32(&mut self) -> Result<u32, DecodeError> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Reads a big-endian u64.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] at end of input.
    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_be_bytes(array))
    }

    /// Reads a big-endian i64.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] at end of input.
    pub fn i64(&mut self) -> Result<i64, DecodeError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(i64::from_be_bytes(array))
    }

    /// Reads a `str16`: u16 byte length + UTF-8 bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] when truncated and
    /// [`DecodeError::InvalidUtf8`] when the bytes are not valid UTF-8.
    /// `field` is used in the UTF-8 diagnostic.
    pub fn str16(&mut self, field: &'static str) -> Result<&'a str, DecodeError> {
        let len = usize::from(self.u16()?);
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).map_err(|_| DecodeError::InvalidUtf8 { field })
    }

    /// Reads a `blob16`: u16 byte length + arbitrary bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] when truncated.
    pub fn blob16(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = usize::from(self.u16()?);
        self.take(len)
    }

    /// Reads a `bytes32`: exactly 32 bytes.
    ///
    /// The specification calls this primitive `blob32`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnexpectedEof`] when fewer than 32 bytes remain.
    pub fn bytes32(&mut self) -> Result<[u8; 32], DecodeError> {
        let bytes = self.take(32)?;
        let mut array = [0u8; 32];
        array.copy_from_slice(bytes);
        Ok(array)
    }

    /// Reads a `headers` primitive (u32 length + header lines) with the
    /// default [`DecodeLimits`].
    ///
    /// # Errors
    ///
    /// Rejects an oversized declared block, too many lines, truncation,
    /// malformed lines, invalid UTF-8 and forbidden header bytes.
    pub fn headers(&mut self) -> Result<Headers, DecodeError> {
        self.headers_with_limit(&DecodeLimits::default())
    }

    /// Reads a `headers` primitive with explicit limits.
    ///
    /// The declared u32 length is compared with
    /// [`DecodeLimits::max_header_block`] **before** the block is sliced,
    /// parsed or allocated, so a malicious length cannot cause a large
    /// allocation. [`DecodeLimits::max_header_count`] bounds the number of
    /// parsed lines.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::HeaderBlockTooLarge`] for an oversized declared
    /// block, [`DecodeError::TooManyHeaders`] when the line limit is exceeded,
    /// and the usual truncation/UTF-8/header errors otherwise.
    pub fn headers_with_limit(&mut self, limits: &DecodeLimits) -> Result<Headers, DecodeError> {
        let declared = self.u32()?;
        if declared > limits.max_header_block {
            return Err(DecodeError::HeaderBlockTooLarge {
                len: declared,
                max: limits.max_header_block,
            });
        }
        let len = usize::try_from(declared).map_err(|_| DecodeError::LengthOverflow {
            field: "headers",
            len: u64::from(declared),
        })?;
        let block = self.take(len)?;
        headers::decode_block(block, limits.max_header_count).map_err(|error| match error {
            BlockError::Line { line, source } => DecodeError::InvalidHeader { line, source },
            BlockError::TooManyHeaders { max } => DecodeError::TooManyHeaders { max },
        })
    }

    /// Reads a `body`: u64 byte length + that many bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::LengthOverflow`] when the length does not fit the
    /// platform's address space and [`DecodeError::UnexpectedEof`] when
    /// truncated.
    pub fn body(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = self.u64()?;
        let len =
            usize::try_from(len).map_err(|_| DecodeError::LengthOverflow { field: "body", len })?;
        self.take(len)
    }

    /// Returns all remaining bytes and consumes them.
    pub fn rest(&mut self) -> &'a [u8] {
        let remaining = &self.buf[self.pos..];
        self.pos = self.buf.len();
        remaining
    }

    /// Verifies that no bytes remain.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::TrailingBytes`] when the reader is not exhausted.
    pub fn finish(&self) -> Result<(), DecodeError> {
        let remaining = self.remaining();
        if remaining == 0 {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes { remaining })
        }
    }
}

/// A growable encoder for wire primitives.
#[derive(Debug, Clone, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Creates an empty writer.
    #[must_use]
    pub const fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Creates an empty writer with the given capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Number of bytes written so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing has been written.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Returns the bytes written so far.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns the encoded bytes.
    #[must_use]
    pub fn into_bytes(self) -> Bytes {
        Bytes::from(self.buf)
    }

    /// Writes a u8.
    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// Writes a big-endian u16.
    pub fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a big-endian u32.
    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a big-endian u64.
    pub fn u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a big-endian i64.
    pub fn i64(&mut self, value: i64) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a `str16`: u16 byte length + UTF-8 bytes.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::FieldTooLong`] when the UTF-8 encoding exceeds
    /// 65535 bytes.
    pub fn str16(&mut self, field: &'static str, value: &str) -> Result<(), EncodeError> {
        let bytes = value.as_bytes();
        let len = u16::try_from(bytes.len()).map_err(|_| EncodeError::FieldTooLong {
            field,
            len: bytes.len(),
        })?;
        self.u16(len);
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Writes a `blob16`: u16 byte length + arbitrary bytes.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::FieldTooLong`] when `value` exceeds 65535 bytes.
    pub fn blob16(&mut self, field: &'static str, value: &[u8]) -> Result<(), EncodeError> {
        let len = u16::try_from(value.len()).map_err(|_| EncodeError::FieldTooLong {
            field,
            len: value.len(),
        })?;
        self.u16(len);
        self.buf.extend_from_slice(value);
        Ok(())
    }

    /// Writes a `bytes32`: exactly 32 bytes.
    ///
    /// The specification calls this primitive `blob32`.
    pub fn bytes32(&mut self, value: &[u8; 32]) {
        self.buf.extend_from_slice(value);
    }

    /// Writes arbitrary bytes without a length prefix.
    pub fn raw(&mut self, value: &[u8]) {
        self.buf.extend_from_slice(value);
    }

    /// Writes a `body`: u64 byte length + that many bytes.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::BodyTooLarge`] when the length does not fit a u64.
    pub fn body(&mut self, value: &[u8]) -> Result<(), EncodeError> {
        let len = u64::try_from(value.len())
            .map_err(|_| EncodeError::BodyTooLarge { len: value.len() })?;
        self.u64(len);
        self.buf.extend_from_slice(value);
        Ok(())
    }

    /// Writes a `headers` primitive (u32 length + header lines).
    ///
    /// Names must be RFC 9110 tokens; values must be UTF-8 without CR, LF,
    /// NUL, other C0 controls (HTAB is allowed) or DEL, and must not begin
    /// with SP/HTAB.
    ///
    /// The v3 header limits are enforced before anything is allocated: at most
    /// [`DEFAULT_MAX_HEADER_COUNT`] lines and an encoded block of at most
    /// [`DEFAULT_MAX_HEADER_BLOCK`] bytes. The specification makes both limits
    /// fixed and requires every side to enforce them, so an encoder never
    /// produces a frame that a conforming peer must reject.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::Header`] for invalid names/values,
    /// [`EncodeError::TooManyHeaders`] above the line limit,
    /// [`EncodeError::HeaderBlockExceedsLimit`] above the block limit and
    /// [`EncodeError::HeaderBlockTooLarge`] if the block somehow exceeds
    /// `u32::MAX`.
    pub fn headers(&mut self, headers: &Headers) -> Result<(), EncodeError> {
        let count = headers.len();
        if count > DEFAULT_MAX_HEADER_COUNT as usize {
            return Err(EncodeError::TooManyHeaders {
                count,
                max: DEFAULT_MAX_HEADER_COUNT,
            });
        }
        for header in headers.iter() {
            headers::validate_name(&header.name)?;
            headers::validate_value(&header.value)?;
        }
        let block_len = headers.encoded_len();
        if block_len > DEFAULT_MAX_HEADER_BLOCK as usize {
            return Err(EncodeError::HeaderBlockExceedsLimit {
                len: block_len,
                max: DEFAULT_MAX_HEADER_BLOCK,
            });
        }

        let mut block = Vec::with_capacity(block_len);
        for header in headers.iter() {
            block.extend_from_slice(header.name.as_bytes());
            block.extend_from_slice(b": ");
            block.extend_from_slice(header.value.as_bytes());
            block.push(b'\n');
        }
        let len = u32::try_from(block.len())
            .map_err(|_| EncodeError::HeaderBlockTooLarge { len: block.len() })?;
        self.u32(len);
        self.buf.extend_from_slice(&block);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_round_trip() {
        let mut writer = Writer::new();
        writer.u8(0xab);
        writer.u16(0x1234);
        writer.u32(0xdead_beef);
        writer.u64(0x0123_4567_89ab_cdef);
        writer.i64(-2);
        let bytes = writer.into_bytes();

        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.u8().unwrap(), 0xab);
        assert_eq!(reader.u16().unwrap(), 0x1234);
        assert_eq!(reader.u32().unwrap(), 0xdead_beef);
        assert_eq!(reader.u64().unwrap(), 0x0123_4567_89ab_cdef);
        assert_eq!(reader.i64().unwrap(), -2);
        reader.finish().unwrap();
    }

    #[test]
    fn big_endian_layout() {
        let mut writer = Writer::new();
        writer.u16(0x0102);
        writer.u32(0x0304_0506);
        writer.u64(0x0708_090a_0b0c_0d0e);
        assert_eq!(
            writer.as_slice(),
            b"\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e"
        );
    }

    #[test]
    fn strings_and_blobs_round_trip() {
        let mut writer = Writer::new();
        writer.str16("s", "héllo").unwrap();
        writer.blob16("b", &[0, 1, 2, 3]).unwrap();
        writer.bytes32(&[7; 32]);
        writer.body(b"payload").unwrap();
        writer.raw(b"tail");
        let bytes = writer.into_bytes();

        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.str16("s").unwrap(), "héllo");
        assert_eq!(reader.blob16().unwrap(), [0, 1, 2, 3]);
        assert_eq!(reader.bytes32().unwrap(), [7; 32]);
        assert_eq!(reader.body().unwrap(), b"payload");
        assert_eq!(reader.rest(), b"tail");
        reader.finish().unwrap();
    }

    #[test]
    fn string16_limits() {
        let max = "a".repeat(usize::from(u16::MAX));
        let mut writer = Writer::new();
        writer.str16("s", &max).unwrap();

        let too_long = "a".repeat(usize::from(u16::MAX) + 1);
        let mut writer = Writer::new();
        assert_eq!(
            writer.str16("s", &too_long).unwrap_err(),
            EncodeError::FieldTooLong {
                field: "s",
                len: 65_536,
            }
        );

        let mut writer = Writer::new();
        assert_eq!(
            writer.blob16("b", too_long.as_bytes()).unwrap_err(),
            EncodeError::FieldTooLong {
                field: "b",
                len: 65_536,
            }
        );
    }

    #[test]
    fn reader_rejects_truncation() {
        let mut reader = Reader::new(b"\x00");
        assert_eq!(
            reader.u16().unwrap_err(),
            DecodeError::UnexpectedEof {
                needed: 2,
                remaining: 1,
            }
        );

        let mut reader = Reader::new(b"\x00\x05abc");
        assert_eq!(
            reader.blob16().unwrap_err(),
            DecodeError::UnexpectedEof {
                needed: 5,
                remaining: 3,
            }
        );

        let mut reader = Reader::new(b"\x00\x05ab");
        assert_eq!(
            reader.str16("field").unwrap_err(),
            DecodeError::UnexpectedEof {
                needed: 5,
                remaining: 2,
            }
        );

        let mut reader = Reader::new(b"\0\0\0\0\0\0\0\x05ab");
        assert_eq!(
            reader.body().unwrap_err(),
            DecodeError::UnexpectedEof {
                needed: 5,
                remaining: 2,
            }
        );
    }

    #[test]
    fn reader_rejects_invalid_utf8() {
        let mut reader = Reader::new(b"\x00\x02\xff\xfe");
        assert_eq!(
            reader.str16("client").unwrap_err(),
            DecodeError::InvalidUtf8 { field: "client" }
        );
    }

    #[test]
    fn finish_rejects_trailing_bytes() {
        let reader = Reader::new(b"x");
        assert_eq!(
            reader.finish().unwrap_err(),
            DecodeError::TrailingBytes { remaining: 1 }
        );
    }

    #[test]
    fn empty_body() {
        let mut writer = Writer::new();
        writer.body(b"").unwrap();
        assert_eq!(writer.as_slice(), b"\0\0\0\0\0\0\0\0");

        let bytes = writer.into_bytes();
        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.body().unwrap(), b"");
        reader.finish().unwrap();
    }
}
