//! Plain zstd without a dictionary.
//!
//! The one-shot helpers use a standard zstd frame with CRC enabled. The
//! streaming encoder is intended for the SSE downlink: write plaintext, call
//! [`StreamEncoder::flush`] on the 4 KiB / 200 ms policy, and a decoder can
//! consume everything written before the flush without waiting for the frame
//! footer.

use std::io::{self, BufRead, Cursor, Read, Write};

use crate::{Level, Result};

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

/// Decompresses one or more plain zstd frames (no dictionary).
///
/// The zstd decoder verifies the frame checksum. On any error the partially
/// decoded output is dropped and `Err` is returned instead.
///
/// # Errors
///
/// Returns [`Error::Io`] for malformed or truncated input and checksum
/// mismatches.
pub fn decompress(payload: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(payload))?;
    let mut out = Vec::new();
    decoder.read_to_end(&mut out)?;
    Ok(out)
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
pub struct StreamDecoder<R: BufRead> {
    inner: zstd::stream::read::Decoder<'static, R>,
}

impl<R: BufRead> StreamDecoder<R> {
    /// Creates a decoder reading from `reader`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the zstd context cannot be configured.
    pub fn new(reader: R) -> Result<Self> {
        Ok(Self {
            inner: zstd::stream::read::Decoder::with_buffer(reader)?,
        })
    }

    /// Stops after the first frame instead of concatenating frames.
    #[must_use]
    pub fn single_frame(self) -> Self {
        Self {
            inner: self.inner.single_frame(),
        }
    }

    /// Returns the underlying reader.
    #[must_use]
    pub fn finish(self) -> R {
        self.inner.finish()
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
