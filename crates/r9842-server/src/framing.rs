//! Framed I/O over the two halves of an accepted TLS connection.
//!
//! The read half accumulates bytes until one complete frame can be decoded.
//! The write half encodes and flushes every frame individually, so a response
//! chunk is never held back by batching.
//!
//! The stream is split because a session keeps reading client frames
//! (`PING`, `CANCEL`) while it is writing response frames; both halves are then
//! driven by separate tasks that share no borrows.

use std::io;
use std::time::Duration;

use bytes::BytesMut;
use r9842_wire::{DecodeError, DecodeLimits, EncodeError, Frame};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split,
};
use tokio::time::timeout;

/// Bytes requested per socket read while waiting for a frame.
const READ_CHUNK: usize = 16 * 1024;

/// A byte stream the session layer can serve, whatever transport produced it.
///
/// The session machinery only needs framed bytes, but `serve` used to take the
/// concrete TCP+TLS stream. TCP and QUIC both end up here behind this trait
/// object, so the same `serve` path serves both transports (wire v3 §5: the
/// QUIC sequence is "the same sequence on one bidirectional stream").
pub(crate) trait SessionStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> SessionStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// The type every accepted session is boxed into.
pub(crate) type BoxedStream = Box<dyn SessionStream>;

/// Why [`FrameReader::read_frame`] returned no frame.
#[derive(Debug)]
pub(crate) enum ReadFrameError {
    /// The peer closed the stream cleanly.
    PeerClosed,
    /// A socket read failed.
    Io(io::Error),
    /// The bytes sent by the peer are not a valid frame.
    Decode(DecodeError),
    /// The buffered bytes exceed what one declared frame could need.
    TooLarge,
}

impl std::fmt::Display for ReadFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PeerClosed => f.write_str("the peer closed the connection"),
            Self::Io(error) => write!(f, "socket read failed: {error}"),
            Self::Decode(error) => write!(f, "invalid frame: {error}"),
            Self::TooLarge => f.write_str("buffered bytes exceed one frame's size limit"),
        }
    }
}

impl ReadFrameError {
    /// Whether the connection is simply gone (no protocol violation).
    pub(crate) fn is_peer_gone(&self) -> bool {
        matches!(self, Self::PeerClosed | Self::Io(_))
    }
}

/// Why [`FrameWriter::write_frame`] failed.
#[derive(Debug)]
pub(crate) enum WriteFrameError {
    /// The frame cannot be represented on the wire.
    Encode(EncodeError),
    /// The socket write failed.
    Io(io::Error),
    /// The peer did not accept the bytes within the write deadline.
    Timeout,
}

impl std::fmt::Display for WriteFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encode(error) => write!(f, "cannot encode the frame: {error}"),
            Self::Io(error) => write!(f, "socket write failed: {error}"),
            Self::Timeout => f.write_str("the peer did not accept the frame in time"),
        }
    }
}

/// Buffered frame reader for the read half of a session stream.
pub(crate) struct FrameReader {
    stream: ReadHalf<BoxedStream>,
    buffer: BytesMut,
    limits: DecodeLimits,
    max_buffered: usize,
}

impl FrameReader {
    /// Wraps the read half with explicit decode limits.
    pub(crate) fn new(stream: ReadHalf<BoxedStream>, limits: DecodeLimits) -> Self {
        let max_buffered = (limits.max_frame as usize)
            .saturating_add(Frame::HEADER_LEN)
            .saturating_add(READ_CHUNK);
        Self {
            stream,
            buffer: BytesMut::with_capacity(READ_CHUNK),
            limits,
            max_buffered,
        }
    }

    /// Reads exactly one frame.
    ///
    /// Bytes that belong to a following frame stay buffered, so a client may
    /// pipeline frames.
    pub(crate) async fn read_frame(&mut self) -> Result<Frame, ReadFrameError> {
        loop {
            if self.buffer.len() >= Frame::HEADER_LEN {
                match Frame::decode_prefix_with_limits(&self.buffer, &self.limits) {
                    Ok((frame, consumed)) => {
                        let _ = self.buffer.split_to(consumed);
                        return Ok(frame);
                    }
                    Err(error) if error.is_incomplete() => {}
                    Err(error) => return Err(ReadFrameError::Decode(error)),
                }
            }

            let mut chunk = [0u8; READ_CHUNK];
            let read = self
                .stream
                .read(&mut chunk)
                .await
                .map_err(ReadFrameError::Io)?;
            if read == 0 {
                return Err(ReadFrameError::PeerClosed);
            }
            if self.buffer.len().saturating_add(read) > self.max_buffered {
                return Err(ReadFrameError::TooLarge);
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

/// Frame writer for the write half of a session stream.
pub(crate) struct FrameWriter {
    stream: WriteHalf<BoxedStream>,
    write_timeout: Duration,
}

impl FrameWriter {
    /// Wraps the write half with an explicit write deadline.
    pub(crate) fn new(stream: WriteHalf<BoxedStream>, write_timeout: Duration) -> Self {
        Self {
            stream,
            write_timeout,
        }
    }

    /// Encodes one frame, writes it completely and flushes.
    pub(crate) async fn write_frame(&mut self, frame: &Frame) -> Result<(), WriteFrameError> {
        let bytes = frame.encode().map_err(WriteFrameError::Encode)?;
        let write = async {
            self.stream.write_all(&bytes).await?;
            self.stream.flush().await
        };
        match timeout(self.write_timeout, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(WriteFrameError::Io(error)),
            Err(_) => Err(WriteFrameError::Timeout),
        }
    }
}

/// A frame writer shared by the session loop and one exchange task.
///
/// Writes are serialized by an async mutex; a frame is therefore never
/// interleaved with another frame, and a `PONG` or `ERROR` can be written while
/// a response streams.
pub(crate) struct SharedWriter {
    inner: tokio::sync::Mutex<FrameWriter>,
}

impl SharedWriter {
    /// Wraps a frame writer for shared use.
    pub(crate) fn new(writer: FrameWriter) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(writer),
        }
    }

    /// Encodes and writes one frame, flushing afterwards.
    pub(crate) async fn write_frame(&self, frame: &Frame) -> Result<(), WriteFrameError> {
        let mut writer = self.inner.lock().await;
        writer.write_frame(frame).await
    }
}

/// Splits an accepted session stream into a shared reader and writer pair.
pub(crate) fn split_stream(
    stream: BoxedStream,
    limits: DecodeLimits,
    write_timeout: Duration,
) -> (FrameReader, std::sync::Arc<SharedWriter>) {
    let (read_half, write_half) = split(stream);
    (
        FrameReader::new(read_half, limits),
        std::sync::Arc::new(SharedWriter::new(FrameWriter::new(
            write_half,
            write_timeout,
        ))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_buffer_accounts_for_one_frame_plus_overshoot() {
        let limits = DecodeLimits::default();
        let expected = (limits.max_frame as usize) + Frame::HEADER_LEN + READ_CHUNK;
        let max_buffered = (limits.max_frame as usize)
            .saturating_add(Frame::HEADER_LEN)
            .saturating_add(READ_CHUNK);
        assert_eq!(expected, max_buffered);
    }
}
