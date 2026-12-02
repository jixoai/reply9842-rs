//! Plain zstd without a dictionary.
//!
//! The one-shot helpers use a standard zstd frame with CRC enabled. The
//! streaming encoder is intended for the SSE downlink: write plaintext, call
//! [`StreamEncoder::flush`] on the 4 KiB / 200 ms policy, and a decoder can
//! consume everything written before the flush without waiting for the frame
//! footer.

use std::io::{self, BufRead, Cursor, Read, Write};

use crate::limits::read_to_end_limited;
use crate::{DecodeLimits, Error, Level, Result};

/// Compresses `body` into one zstd frame with no dictionary and CRC enabled.
///
/// # Errors
///
/// Returns [`Error::Io`] if compression fails.
pub fn compress(body: &[u8], level: Level) -> Result<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(level.zstd())?;
    compressor.include_checksum(true)?;
    Ok(compressor.compress(body)?)
}

/// Decompresses plain zstd frames (no dictionary) using [`DecodeLimits::default`].
///
/// This is equivalent to [`decompress_with_limits`] with the default limits:
/// at most 32 MiB of plaintext and a window log of at most 27.
///
/// # Errors
///
/// See [`decompress_with_limits`].
pub fn decompress(payload: &[u8]) -> Result<Vec<u8>> {
    decompress_with_limits(payload, &DecodeLimits::default())
}

/// Decompresses plain zstd frames (no dictionary) with explicit limits.
///
/// Concatenated frames are decoded as one stream (this mirrors the downlink
/// rule that response chunks form one zstd stream). The zstd decoder verifies
/// each frame checksum. On any error the partially decoded output is dropped
/// and `Err` is returned instead.
///
/// `limits.max_window_log` is applied to the decoder before any input is
/// consumed, so a frame declaring a larger window is rejected without
/// allocating it.
///
/// # Errors
///
/// - [`Error::OutputTooLarge`] when the stream would produce more than
///   `limits.max_output_bytes` plaintext bytes.
/// - [`Error::WindowTooLarge`] is *not* produced here when zstd itself rejects
///   the window; that surfaces as [`Error::Io`]. The limit is still enforced.
/// - [`Error::BadZstdFrame`] for empty input (no frame at all).
/// - [`Error::Io`] for malformed or truncated input and checksum mismatches.
pub fn decompress_with_limits(payload: &[u8], limits: &DecodeLimits) -> Result<Vec<u8>> {
    if payload.is_empty() {
        return Err(Error::BadZstdFrame {
            reason: "empty zstd input",
        });
    }

    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(payload))?;
    decoder.window_log_max(limits.max_window_log)?;
    read_to_end_limited(&mut decoder, limits.max_output_bytes)
}

/// Streaming zstd encoder with CRC enabled and no dictionary.
///
/// Writes are buffered by zstd; [`StreamEncoder::flush`] ends the current block
/// so the bytes produced so far are independently decodable, while keeping the
/// frame open. [`StreamEncoder::finish`] terminates the frame.
pub struct StreamEncoder<W: Write> {
    inner: zstd::stream::write::Encoder<'static, W>,
}

impl<W: Write> StreamEncoder<W> {
    /// Creates an encoder writing to `writer`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the zstd context cannot be configured.
    pub fn new(writer: W, level: Level) -> Result<Self> {
        let mut inner = zstd::stream::write::Encoder::new(writer, level.zstd())?;
        inner.include_checksum(true)?;
        Ok(Self { inner })
    }

    /// Flushes all plaintext written so far into a complete zstd block and
    /// flushes the underlying writer.
    ///
    /// The frame stays open, so more [`write`](Write::write) calls may follow.
    /// A decoder reading the bytes emitted so far can return the plaintext
    /// written before this call (the frame footer is still missing).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if zstd or the underlying writer fails.
    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()?;
        Ok(())
    }

    /// Finishes the zstd frame and returns the underlying writer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the final block or writer flush fails.
    pub fn finish(self) -> Result<W> {
        Ok(self.inner.finish()?)
    }

    /// Returns a reference to the underlying writer.
    #[must_use]
    pub fn get_ref(&self) -> &W {
        self.inner.get_ref()
    }

    /// Returns a mutable reference to the underlying writer.
    #[must_use]
    pub fn get_mut(&mut self) -> &mut W {
        self.inner.get_mut()
    }
}

impl<W: Write> Write for StreamEncoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Streaming zstd decoder (no dictionary).
///
/// The decoder enforces a zstd window log limit of 27 by default, matching
/// `docs/wire-v3.md` §9. Use [`StreamDecoder::new_with_window_log_max`] to
/// tighten it (or to relax it for a trusted peer).
///
/// This type imposes no output limit: the session layer must count plaintext
/// bytes against `body_len`/`max_frame` and abort when they exceed it.
pub struct StreamDecoder<R: BufRead> {
    inner: zstd::stream::read::Decoder<'static, R>,
}

impl<R: BufRead> StreamDecoder<R> {
    /// Creates a decoder reading from `reader` with the default window log
    /// limit of 27.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the zstd context cannot be configured.
    pub fn new(reader: R) -> Result<Self> {
        Self::new_with_window_log_max(reader, DecodeLimits::DEFAULT_MAX_WINDOW_LOG)
    }

    /// Creates a decoder that rejects zstd windows larger than `2^max_window_log`.
    ///
    /// The limit is applied before any input is consumed, so an oversized
    /// window is rejected without allocating it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the zstd context cannot be configured or the
    /// window log value is invalid for zstd.
    pub fn new_with_window_log_max(reader: R, max_window_log: u32) -> Result<Self> {
        let mut inner = zstd::stream::read::Decoder::with_buffer(reader)?;
        inner.window_log_max(max_window_log)?;
        Ok(Self { inner })
    }

    /// Stops after the first frame instead of concatenating frames.
    #[must_use]
    pub fn single_frame(self) -> Self {
        Self {
            inner: self.inner.single_frame(),
        }
    }

    /// Returns the underlying reader without checking frame completeness.
    ///
    /// A truncated zstd frame is *not* detected here; use
    /// [`StreamDecoder::finish_checked`] when that matters. In the protocol,
    /// response completeness is authoritative from `RESPONSE_END`, not from
    /// this call.
    #[must_use]
    pub fn finish(self) -> R {
        self.inner.finish()
    }

    /// Drains the remaining plaintext, requires the zstd stream to end
    /// cleanly, and then returns the underlying reader.
    ///
    /// Remaining plaintext is discarded. A truncated frame yields
    /// [`Error::Io`] instead of silently succeeding; the decoder consumes input
    /// to EOF, so this can block on a live stream.
    ///
    /// This checks zstd framing only. Trailing bytes (a second frame, padding)
    /// are not rejected here, and protocol-level completeness is defined by
    /// `RESPONSE_END`. Use this on a stream that is known to be complete.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] when the stream ends before the zstd frame footer,
    /// or when the decoder or underlying reader fails.
    pub fn finish_checked(mut self) -> Result<R> {
        let mut sink = [0u8; 16 * 1024];
        loop {
            match self.inner.read(&mut sink) {
                Ok(0) => return Ok(self.inner.finish()),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(Error::Io(err)),
            }
        }
    }

    /// Returns a reference to the underlying reader.
    #[must_use]
    pub fn get_ref(&self) -> &R {
        self.inner.get_ref()
    }
}

impl<R: BufRead> Read for StreamDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}
