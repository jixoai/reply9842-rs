//! Plain zstd without a dictionary.
//!
//! The one-shot helpers use a standard zstd frame with CRC enabled. The
//! streaming encoder is intended for the SSE downlink: write plaintext, call
//! [`StreamEncoder::flush`] on the 4 KiB / 200 ms policy, and a decoder can
//! consume everything written before the flush without waiting for the frame
//! footer.

use std::io::{self, BufRead, Cursor, Read, Write};

use crate::frame::{
    PrefixedReader, enforce_window_limit, parse_standard_frame_header, read_frame_prefix,
};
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
/// rule that response chunks form one zstd stream). Only the first frame's
/// header is inspected; later frames are left entirely to zstd, so
/// concatenation stays valid. A payload that begins with a skippable frame is
/// legal zstd and is passed through unchanged. The zstd decoder verifies each
/// frame checksum. On any error the partially decoded output is dropped and
/// `Err` is returned instead.
///
/// `limits.max_window_log` is enforced twice: the first standard frame's header
/// is parsed here and rejected with [`Error::WindowTooLarge`] before
/// decompression allocates anything, and the same limit is also applied to the
/// zstd decoder before any input is consumed.
///
/// # Errors
///
/// - [`Error::OutputTooLarge`] when the stream would produce more than
///   `limits.max_output_bytes` plaintext bytes.
/// - [`Error::WindowTooLarge`] when the first frame declares a window larger
///   than `2^limits.max_window_log`; this maps to `1006 FRAME_TOO_LARGE`.
/// - [`Error::BadZstdFrame`] for empty input, bad or truncated frame headers.
/// - [`Error::Io`] for malformed or truncated input, corrupt blocks, checksum
///   mismatches and oversized windows that zstd itself rejects (for example in
///   a later concatenated frame or behind a skippable prefix).
pub fn decompress_with_limits(payload: &[u8], limits: &DecodeLimits) -> Result<Vec<u8>> {
    if payload.is_empty() {
        return Err(Error::BadZstdFrame {
            reason: "empty zstd input",
        });
    }

    // A skippable prefix has no declared window, so it is left to zstd; the
    // zstd-level limit below still applies to every standard frame.
    if let Some(header) = parse_standard_frame_header(payload)? {
        enforce_window_limit(&header, limits.max_window_log)?;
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
/// [`StreamDecoder::new`] enforces a zstd window log limit of 27 by default,
/// matching `docs/wire-v3.md` §7/§9. Use
/// [`StreamDecoder::new_with_window_log_max`] to tighten it (or to relax it for
/// a trusted peer). The limit is checked when the first frame header arrives
/// (at construction for buffered readers with data already available) and
/// surfaces as [`Error::WindowTooLarge`] rather than an opaque zstd error.
///
/// This type imposes no output limit of its own: the session layer must count
/// plaintext bytes against the smaller of `RESPONSE_HEAD.body_len` (when it is
/// declared) and the protocol's `max decoded body` ceiling, and abort when they
/// exceed it. An unknown length (`body_len = -1`) is bounded by the ceiling
/// alone.
pub struct StreamDecoder<R: BufRead> {
    inner: zstd::stream::read::Decoder<'static, PrefixedReader<R>>,
}

impl<R: BufRead> StreamDecoder<R> {
    /// Creates a decoder reading from `reader` with the default window log
    /// limit of 27.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WindowTooLarge`] if the first frame declares a window
    /// larger than `2^27`, [`Error::BadZstdFrame`] if the input does not start
    /// with a zstd frame, or [`Error::Io`] if the zstd context cannot be
    /// configured.
    pub fn new(reader: R) -> Result<Self> {
        Self::new_with_window_log_max(reader, DecodeLimits::DEFAULT_MAX_WINDOW_LOG)
    }

    /// Creates a decoder that rejects zstd windows larger than `2^max_window_log`.
    ///
    /// The first frame's header is read (and buffered for replay) before the
    /// zstd decoder is created, so an oversized window is rejected without
    /// allocating for it. This may block until the header bytes or EOF arrive
    /// on a live stream.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WindowTooLarge`] if the first frame declares a window
    /// larger than `2^max_window_log`, [`Error::BadZstdFrame`] if the input does
    /// not start with a complete zstd frame header, or [`Error::Io`] if the
    /// reader or the zstd context fails.
    pub fn new_with_window_log_max(reader: R, max_window_log: u32) -> Result<Self> {
        let (header, prefixed) = read_frame_prefix(reader)?;
        if let Some(header) = &header {
            enforce_window_limit(header, max_window_log)?;
        }

        let mut inner = zstd::stream::read::Decoder::with_buffer(prefixed)?;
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
    ///
    /// The frame header inspected by [`StreamDecoder::new`] was taken from the
    /// underlying reader and is buffered here. It is replayed once zstd reads
    /// it, so the returned reader is positioned correctly after any `read`
    /// call; calling `finish` without reading discards those buffered header
    /// bytes (at most 18) instead of returning them.
    #[must_use]
    pub fn finish(self) -> R {
        self.inner.finish().into_inner()
    }

    /// Drains the remaining plaintext, requires the zstd stream to end
    /// cleanly, and then returns the underlying reader.
    ///
    /// Remaining plaintext is discarded. A truncated frame yields
    /// [`Error::Io`] instead of silently succeeding; the decoder consumes input
    /// to EOF, so this can block on a live stream.
    ///
    /// Trailing bytes are handled by zstd as it keeps reading: a second valid
    /// frame is decoded as a concatenated stream and this call waits for its
    /// footer, zero padding and any other non-frame trailing bytes fail with
    /// [`Error::Io`] (`Unknown frame descriptor`), and a truncated second frame
    /// fails with [`Error::Io`] (`incomplete frame`). A decoder put in
    /// [`StreamDecoder::single_frame`] mode stops at the first frame footer and
    /// leaves trailing bytes unread instead. Protocol-level completeness is
    /// defined by `RESPONSE_END`; use this on a stream that is known to be
    /// complete.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] when the stream ends before the zstd frame footer,
    /// when trailing bytes are not decodable frames, or when the decoder or
    /// underlying reader fails.
    pub fn finish_checked(mut self) -> Result<R> {
        let mut sink = [0u8; 16 * 1024];
        loop {
            match self.inner.read(&mut sink) {
                Ok(0) => return Ok(self.inner.finish().into_inner()),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(Error::Io(err)),
            }
        }
    }

    /// Returns a reference to the underlying reader.
    ///
    /// The same buffering caveat as [`StreamDecoder::finish`] applies: before
    /// the decoder has read the buffered frame header, this reader is already
    /// advanced past it.
    #[must_use]
    pub fn get_ref(&self) -> &R {
        self.inner.get_ref().inner()
    }
}

impl<R: BufRead> Read for StreamDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}
