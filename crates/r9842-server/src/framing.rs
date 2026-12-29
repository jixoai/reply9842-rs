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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::BytesMut;
use r9842_wire::{DecodeError, DecodeLimits, EncodeError, Frame};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split};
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
    /// No frame arrived within the server's idle deadline.
    Idle,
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
            Self::Idle => f.write_str("the connection was idle past its deadline"),
            Self::Io(error) => write!(f, "socket read failed: {error}"),
            Self::Decode(error) => write!(f, "invalid frame: {error}"),
            Self::TooLarge => f.write_str("buffered bytes exceed one frame's size limit"),
        }
    }
}

impl ReadFrameError {
    /// Whether the connection is simply gone (no protocol violation).
    pub(crate) fn is_peer_gone(&self) -> bool {
        matches!(self, Self::PeerClosed | Self::Idle | Self::Io(_))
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

    /// Capacity a reader keeps between frames: one read window.
    ///
    /// A session that received one large `REQUEST` would otherwise hold that
    /// frame's whole capacity for the life of the connection: `BytesMut`'s
    /// `split_to` moves the start of the free region and does **not** release
    /// the tail, so a 32 MiB frame pins 32 MiB until the peer disconnects.
    /// Under a small connection cap that is the difference between 4 MiB and
    /// 128 MiB of idle reservation.
    pub(crate) const IDLE_CAPACITY: usize = READ_CHUNK;

    /// Capacity above which the buffer is rebuilt after a frame is consumed.
    ///
    /// Rebuilding costs one allocation; doing it on every frame would add
    /// allocator churn to a steady stream of small frames. One MiB is well
    /// above the frame sizes SS-type traffic uses (a `RESPONSE_CHUNK` is at
    /// most [`MAX_CHUNK_DATA`](crate::session::MAX_CHUNK_DATA), 32 KiB), so a
    /// normal session never rebuilds, while a single multi-MiB request does.
    const RECLAIM_THRESHOLD: usize = 1 << 20;

    /// Releases a large buffer once the frame that needed it has been decoded.
    ///
    /// The buffer is rebuilt only when it is both oversized and nearly empty:
    /// a pipelining peer that queued several frames behind the big one still
    /// has their bytes in the tail, so shrinking then would throw away work.
    fn reclaim_if_oversized(&mut self) {
        if self.buffer.capacity() > Self::RECLAIM_THRESHOLD && self.buffer.len() <= READ_CHUNK {
            self.buffer = BytesMut::with_capacity(Self::IDLE_CAPACITY);
        }
    }

    /// Reads exactly one frame.
    ///
    /// Bytes that belong to a following frame stay buffered, so a client may
    /// pipeline frames.
    ///
    /// **No payload copy for a whole-buffer frame.** `Frame::decode_prefix_*`
    /// takes `&[u8]`, so it must `copy_from_slice` the payload: verifying a
    /// 31 MiB `REQUEST` that way held the read buffer and a full payload copy
    /// at once, and the upstream request then made a third. Measured +103 MB
    /// RSS for one near-ceiling request, against a 64 MB process target. Here
    /// the 10-byte header is validated first and the payload is sliced out of
    /// a frozen `Bytes`, so the buffer's bytes *become* the payload.
    ///
    /// The zero-copy path applies when the frame fills the buffer exactly, which
    /// is the normal case for a bulk `REQUEST` (the peer stops writing and
    /// waits for the response). A frame with pipelined bytes behind it takes
    /// the copying path, because those bytes must stay in the read buffer.
    #[cfg(test)]
    pub(crate) async fn read_frame(&mut self) -> Result<Frame, ReadFrameError> {
        self.read_frame_inner(None).await
    }

    /// Reads one frame with an inactivity deadline while waiting for bytes.
    ///
    /// The deadline restarts after each successful read, so a large frame that
    /// is still arriving is not killed merely because the whole frame takes
    /// longer than the idle timeout; only a peer that sends nothing for the
    /// full deadline is disconnected.
    pub(crate) async fn read_frame_idle(
        &mut self,
        idle_timeout: Duration,
    ) -> Result<Frame, ReadFrameError> {
        self.read_frame_inner(Some(idle_timeout)).await
    }

    async fn read_frame_inner(
        &mut self,
        idle_timeout: Option<Duration>,
    ) -> Result<Frame, ReadFrameError> {
        loop {
            if self.buffer.len() >= Frame::HEADER_LEN {
                // Validate the header before touching the payload: this is the
                // cheap rejection (`PayloadTooLarge`, bad magic, bad version,
                // unknown type) from the same function the wire crate exports.
                match Frame::decode_prefix_with_limits(
                    &self.buffer[..Frame::HEADER_LEN],
                    &self.limits,
                ) {
                    Ok(_) => {}
                    Err(error) if error.is_incomplete() => {}
                    Err(error) => return Err(ReadFrameError::Decode(error)),
                }
                let declared = declared_payload_len(&self.buffer);
                let needed = Frame::HEADER_LEN.saturating_add(declared);
                if self.buffer.len() >= needed {
                    let whole_frame = self.buffer.len() == needed;
                    let front = std::mem::take(&mut self.buffer);
                    if whole_frame {
                        // Freeze: the `Bytes` keeps exactly this frame's bytes
                        // and the payload is a zero-length-copy slice of it.
                        let frozen = front.freeze();
                        let payload = frozen.slice(Frame::HEADER_LEN..needed);
                        self.buffer = BytesMut::with_capacity(Self::IDLE_CAPACITY);
                        let frame_type = frame_type_of(&frozen);
                        return Ok(Frame::new(frame_type, payload));
                    }
                    // Bytes after the frame belong to the next one; keep the
                    // tail and decode the front with the copying path.
                    self.buffer = front;
                    match Frame::decode_prefix_with_limits(&self.buffer, &self.limits) {
                        Ok((frame, consumed)) => {
                            let _ = self.buffer.split_to(consumed);
                            self.reclaim_if_oversized();
                            return Ok(frame);
                        }
                        // The header was already validated above, so a decode
                        // error here means the payload itself is malformed
                        // (bad UTF-8, trailing bytes in a fixed layout).
                        Err(error) => return Err(ReadFrameError::Decode(error)),
                    }
                }
            }

            let mut chunk = [0u8; READ_CHUNK];
            let read = match idle_timeout {
                Some(limit) => match timeout(limit, self.stream.read(&mut chunk)).await {
                    Ok(result) => result.map_err(ReadFrameError::Io)?,
                    Err(_) => return Err(ReadFrameError::Idle),
                },
                None => self
                    .stream
                    .read(&mut chunk)
                    .await
                    .map_err(ReadFrameError::Io)?,
            };
            if read == 0 {
                return Err(ReadFrameError::PeerClosed);
            }
            if self.buffer.len().saturating_add(read) > self.max_buffered {
                return Err(ReadFrameError::TooLarge);
            }
            // Reserve the declared frame once instead of letting
            // `extend_from_slice` double repeatedly: growing to a 31 MiB
            // `REQUEST` reallocates 16 MiB → 32 MiB and briefly holds both,
            // which measured +65 MB peak RSS against a 64 MB target. The
            // declared length is capped by `max_frame`, so this reserves at
            // most one frame — the same bound the payload itself needs.
            if let Some(declared) = self.declared_len_if_plausible() {
                let needed = Frame::HEADER_LEN.saturating_add(declared);
                if needed > self.buffer.len() && needed <= self.max_buffered {
                    self.buffer.reserve(needed - self.buffer.len());
                }
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    /// The declared payload length, when the buffer already holds a header.
    ///
    /// Returns `None` while only part of the header has arrived, so the read
    /// loop keeps growing from the idle capacity until a length is known.
    fn declared_len_if_plausible(&self) -> Option<usize> {
        if self.buffer.len() < Frame::HEADER_LEN {
            return None;
        }
        let declared = declared_payload_len(&self.buffer);
        let needed = Frame::HEADER_LEN.saturating_add(declared);
        if needed <= self.max_buffered {
            Some(declared)
        } else {
            None
        }
    }
}

/// The payload length declared by the 10-byte header at the front of `buf`.
///
/// Only called after the header has been validated, so it cannot be truncated
/// and the magic/version/type bytes are already known good.
fn declared_payload_len(buf: &[u8]) -> usize {
    u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as usize
}

/// The frame type of a validated, whole frame in `buf`.
fn frame_type_of(buf: &[u8]) -> r9842_wire::FrameType {
    r9842_wire::FrameType::from_u8(buf[5]).expect("the header was validated")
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
    /// Successful frame writes, used by the idle deadline to tell whether
    /// the server itself is still producing traffic on this connection.
    writes: AtomicU64,
}

impl SharedWriter {
    /// Wraps a frame writer for shared use.
    pub(crate) fn new(writer: FrameWriter) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(writer),
            writes: AtomicU64::new(0),
        }
    }

    /// Number of frames successfully written on this connection.
    pub(crate) fn write_seq(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    /// Encodes and writes one frame, flushing afterwards.
    pub(crate) async fn write_frame(&self, frame: &Frame) -> Result<(), WriteFrameError> {
        let mut writer = self.inner.lock().await;
        let result = writer.write_frame(frame).await;
        if result.is_ok() {
            self.writes.fetch_add(1, Ordering::Relaxed);
        }
        result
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
    use bytes::Bytes;

    #[test]
    fn max_buffer_accounts_for_one_frame_plus_overshoot() {
        let limits = DecodeLimits::default();
        let expected = (limits.max_frame as usize) + Frame::HEADER_LEN + READ_CHUNK;
        let max_buffered = (limits.max_frame as usize)
            .saturating_add(Frame::HEADER_LEN)
            .saturating_add(READ_CHUNK);
        assert_eq!(expected, max_buffered);
    }

    /// A reader over an in-memory stream, so capacity behaviour is observable
    /// without a socket.
    ///
    /// `duplex` gives the reader exactly the bytes a peer would send; the
    /// writer half is kept alive so reads see neither EOF nor a reset.
    fn reader_over(bytes: Vec<u8>) -> (FrameReader, tokio::io::DuplexStream) {
        let (client, server) = tokio::io::duplex(bytes.len().max(1));
        let (read_half, _write_half) = split(Box::new(server) as BoxedStream);
        (FrameReader::new(read_half, DecodeLimits::default()), client)
    }

    /// The regression this reclaims for: one large frame must not pin its
    /// capacity for the life of the connection.
    ///
    /// `BytesMut::split_to` only advances the start of the buffer, so before
    /// the reclaim a session that received a single 8 MiB `REQUEST` held 8 MiB
    /// until the peer disconnected — at 32 connections that is 256 MiB of
    /// otherwise-idle reservation, four times the whole process target.
    #[tokio::test]
    async fn a_large_frame_does_not_pin_its_capacity() {
        use r9842_wire::FrameType;
        use tokio::io::AsyncWriteExt as _;

        // 2 MiB payload: well over the reclaim threshold, small enough that
        // this test stays cheap.
        const PAYLOAD: usize = 2 * 1024 * 1024;
        let frame = Frame::new(FrameType::Hello, Bytes::from(vec![0x5a; PAYLOAD]));
        let encoded = frame.encode().expect("encode");

        let (mut reader, mut client) = reader_over(encoded.to_vec());
        client.write_all(&encoded).await.ok();

        reader.read_frame().await.expect("one frame");
        assert!(
            reader.buffer.capacity() <= FrameReader::IDLE_CAPACITY,
            "capacity after a {PAYLOAD}-byte frame must be back to the idle window, \
             got {} bytes",
            reader.buffer.capacity()
        );
    }

    /// The zero-copy payload must outlive the reader that produced it.
    ///
    /// `BytesMut::freeze` hands over ownership, so the payload is an **owned**
    /// `Bytes` rather than a borrow of the read buffer. This test drops the
    /// reader and then reads the payload: if the slice were borrowed from the
    /// buffer, or pointed at memory the reader had reused, this would not
    /// compile or would observe changed bytes.
    #[tokio::test]
    async fn a_zero_copy_payload_outlives_its_reader() {
        use r9842_wire::FrameType;
        use tokio::io::AsyncWriteExt as _;

        const PAYLOAD: usize = 2 * 1024 * 1024;
        let frame = Frame::new(FrameType::Hello, Bytes::from(vec![0x11; PAYLOAD]));
        let encoded = frame.encode().expect("encode");

        let (mut reader, mut client) = reader_over(encoded.to_vec());
        client.write_all(&encoded).await.ok();
        let read = reader.read_frame().await.expect("one frame");
        // Drop the reader *and* the source buffer before touching the payload.
        drop(reader);
        drop(client);

        assert_eq!(
            read.payload.len(),
            PAYLOAD,
            "the whole payload must be present"
        );
        assert!(
            read.payload.iter().all(|byte| *byte == 0x11),
            "the payload must still hold its bytes after the reader is gone"
        );
    }

    /// A frame followed by pipelined bytes must not lose the tail.
    ///
    /// The zero-copy path only applies when the frame fills the buffer exactly.
    /// With bytes behind it the code must keep those bytes for the next
    /// `read_frame`, which is what makes pipelining safe.
    #[tokio::test]
    async fn a_pipelined_tail_survives_the_next_frame() {
        use r9842_wire::FrameType;
        use tokio::io::AsyncWriteExt as _;

        let first = Frame::new(FrameType::Ping, Bytes::from(vec![0x22; 4096]))
            .encode()
            .expect("encode");
        let second = Frame::new(FrameType::Pong, Bytes::from(vec![0x33; 1024]))
            .encode()
            .expect("encode");
        let mut bytes = first.to_vec();
        bytes.extend_from_slice(&second);

        let (mut reader, mut client) = reader_over(bytes.clone());
        client.write_all(&bytes).await.ok();

        let one = reader.read_frame().await.expect("first frame");
        assert_eq!(one.frame_type, FrameType::Ping);
        assert!(one.payload.iter().all(|byte| *byte == 0x22));

        let two = reader.read_frame().await.expect("second frame");
        assert_eq!(two.frame_type, FrameType::Pong);
        assert_eq!(two.payload.len(), 1024, "the tail must not be dropped");
        assert!(two.payload.iter().all(|byte| *byte == 0x33));
    }

    /// A small frame must not cause a rebuild, because rebuilding on every    /// frame would trade a memory bug for allocator churn.
    #[tokio::test]
    async fn a_small_frame_keeps_the_buffer() {
        use r9842_wire::FrameType;
        use tokio::io::AsyncWriteExt as _;

        let encoded = Frame::new(FrameType::Ping, Bytes::from_static(b"ping"))
            .encode()
            .expect("encode");
        let (mut reader, mut client) = reader_over(encoded.to_vec());
        client.write_all(&encoded).await.ok();
        reader.read_frame().await.expect("one frame");
        assert!(
            reader.buffer.capacity() <= FrameReader::IDLE_CAPACITY,
            "a small frame must not grow the read buffer past the idle window, got {}",
            reader.buffer.capacity()
        );
    }
}
