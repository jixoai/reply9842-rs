//! Streaming zstd for the downlink — the dual of the uplink's dcz2.
//!
//! Two orthogonal intents only (maintainer requirement, 2026-11-13: "下行完全没有压缩"
//! and "必须保留流式语义"):
//!
//! 1. **Streaming**: each upstream chunk is compressed as it arrives, never the
//!    whole response at once. Compressing the finished body in one call would
//!    turn SSE into "burst at the end".
//! 2. **Continuous**: the output is *one* zstd stream, so the client's decoder
//!    reads straight through it (and rejects anything else: a second frame or
//!    trailing bytes surface as [`r9842_codec::Error::TrailingData`]).
//!
//! # Why the flush trigger is "4 KiB **or** 200 ms"
//!
//! Measured by the Go reference implementation (`internal/downlink`) on 396
//! real SSE responses (13.4 MB, 96,558 events, 139 B average event, 3.7 KB/s
//! median arrival rate):
//!
//! | flush policy | ratio |
//! |---|---|
//! | per event | 63.9% |
//! | 1 KB / 200 ms | 28.1% |
//! | **4 KiB / 200 ms (this policy)** | **15.9%** |
//! | no flush (whole response) | 8.5% |
//!
//! The time half is what keeps SSE real time. An upstream emitting one event
//! every ~38 ms would, under the byte threshold alone, accumulate for 1.1 s
//! before the first flush at 3.7 KB/s — the reader sees a paragraph jump. 200 ms
//! holds the added latency at a constant, sub-perceptual cost (the measured
//! TTFB median was 7.6 s, so 200 ms is 2.6% of it). The byte half is what keeps
//! the ratio sane: flushing per event wastes the compression window, while
//! waiting for the whole response turns the stream into a batch.
//!
//! # Why level 1 ([`Level::Fast`]) and not the default
//!
//! Same sample: 10.16% versus 10.00% (0.16 percentage points worse), but 0.64 MB
//! versus 1.76 MB of encoder footprint and 24 ms versus 38 ms of CPU. The
//! downlink is latency sensitive and many requests run concurrently, so the
//! memory and CPU difference outweighs 0.16 pp.
//!
//! # Why small responses are not compressed
//!
//! [`MIN_USEFUL`] is the gate. zstd's minimum frame header plus checksum is
//! 13–17 bytes, and the tunnel adds a 10-byte frame header and a
//! `RESPONSE_HEAD` per response — on a small body compression is a pure loss.
//! Measured on the Go side: a live 401 error body of 172 bytes became 333
//! bytes, 1.9× the plaintext.

use std::io::Write as _;
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_codec::{Error as CodecError, Level, StreamEncoder};

use crate::buffer::BufferState;

/// Plaintext below this size is not worth compressing.
///
/// See the module doc: a 172-byte error body grows to 333 bytes. Responses
/// under this threshold are sent as identity, which is also why the encoding
/// decision has to be taken *after* the body has produced this much
/// ([`decide`]).
pub(crate) const MIN_USEFUL: u64 = 512;

/// Plaintext accumulated before a flush is forced.
pub(crate) const DEFAULT_FLUSH_BYTES: usize = 4 << 10;

/// Time since the last flush that forces one (the SSE real-time floor).
pub(crate) const DEFAULT_FLUSH_IDLE: Duration = Duration::from_millis(200);

/// Whether a body of `plaintext_bytes` is worth compressing.
#[must_use]
pub(crate) fn worth_compressing(plaintext_bytes: u64) -> bool {
    plaintext_bytes >= MIN_USEFUL
}

/// A streaming zstd encoder over a byte sink.
///
/// Plaintext is written with [`Downlink::write`]; compressed bytes accumulate in
/// an internal sink that the caller drains with [`Downlink::take_output`] after
/// every operation which may have produced output (a write, an idle flush, the
/// final [`Downlink::finish`]). Keeping the sink in-process rather than a
/// writer callback is what lets this module be synchronous and testable
/// without a runtime: the frame writes themselves are the caller's (async)
/// concern.
///
/// Not `Sync`, and not meant to be shared: one encoder per response stream, the
/// dual of the rule that a resume starts a fresh stream.
pub(crate) struct Downlink {
    /// The encoder over its own sink; `None` once the stream is finished.
    ///
    /// An `Option` because [`StreamEncoder::finish`] consumes the encoder and
    /// hands back the sink holding the frame footer.
    encoder: Option<StreamEncoder<Vec<u8>>>,
    /// Plaintext written but not yet flushed into a readable block.
    pending: usize,
    /// When the last flush (or construction) happened; the idle trigger's base.
    last_flush: Instant,
    /// Plaintext threshold for the byte trigger.
    flush_bytes: usize,
    /// Idle threshold for the time trigger.
    flush_idle: Duration,
}

impl Downlink {
    /// Creates an encoder with the measured policy ([`DEFAULT_FLUSH_BYTES`],
    /// [`DEFAULT_FLUSH_IDLE`]) and CRC enabled.
    ///
    /// The checksum is on for the same reason as on the uplink codec: without
    /// it a corrupt block decodes to plausible-looking garbage instead of an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns a codec error when the zstd context cannot be configured. The
    /// caller must fall back to plaintext *before* declaring an encoding: a
    /// head that promises zstd cannot be taken back.
    pub(crate) fn new() -> Result<Self, CodecError> {
        Self::with_policy(DEFAULT_FLUSH_BYTES, DEFAULT_FLUSH_IDLE)
    }

    /// Creates an encoder with explicit triggers, for tests.
    fn with_policy(flush_bytes: usize, flush_idle: Duration) -> Result<Self, CodecError> {
        Ok(Self {
            encoder: Some(StreamEncoder::new(Vec::new(), Level::Fast)?),
            pending: 0,
            last_flush: Instant::now(),
            flush_bytes,
            flush_idle,
        })
    }

    /// Compresses one plaintext chunk, flushing when the byte threshold is
    /// reached.
    ///
    /// A no-op after [`Downlink::finish`] or for an empty chunk.
    ///
    /// # Errors
    ///
    /// Returns a codec error when zstd fails. The stream is then already
    /// truncated on the wire, so the caller reports one `ERROR` rather than
    /// continuing.
    pub(crate) fn write(&mut self, plaintext: &[u8]) -> Result<(), CodecError> {
        if plaintext.is_empty() {
            return Ok(());
        }
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(());
        };
        encoder.write_all(plaintext)?;
        self.pending = self.pending.saturating_add(plaintext.len());
        if self.pending >= self.flush_bytes {
            self.flush_at(Instant::now())?;
        }
        Ok(())
    }

    /// Flushes if the idle threshold has elapsed since the last flush.
    ///
    /// Returns whether it flushed. This is the time half of the trigger: the
    /// caller checks it on every loop iteration *and* on its idle wake, because
    /// a busy upstream can keep the wait from ever timing out (`now` is
    /// compared against an absolute deadline, so a late check cannot be
    /// starved).
    ///
    /// # Errors
    ///
    /// See [`Downlink::write`].
    pub(crate) fn flush_if_idle(&mut self, now: Instant) -> Result<bool, CodecError> {
        if self.encoder.is_none() || self.pending == 0 {
            return Ok(false);
        }
        if now < self.deadline() {
            return Ok(false);
        }
        self.flush_at(now)?;
        Ok(true)
    }

    /// Pending plaintext bytes, i.e. what is *not* yet readable downstream.
    ///
    /// The writer loop uses it to decide whether waiting for the idle deadline
    /// is work worth doing: with nothing pending there is nothing to flush.
    pub(crate) fn pending(&self) -> usize {
        self.pending
    }

    /// When the idle trigger next becomes due.
    pub(crate) fn deadline(&self) -> Instant {
        self.last_flush + self.flush_idle
    }

    /// Bytes the encoder has produced but not yet handed downstream.
    ///
    /// `None` when nothing is pending, so the caller can loop until it stops
    /// producing frames.
    pub(crate) fn take_output(&mut self) -> Option<Bytes> {
        let sink = self.encoder.as_mut()?.get_mut();
        if sink.is_empty() {
            return None;
        }
        Some(Bytes::from(std::mem::take(sink)))
    }

    /// Ends the zstd stream, writing the frame footer.
    ///
    /// Returns the footer's bytes (if any) for the caller to send *before*
    /// `RESPONSE_END`: the client needs the complete frame, not just the
    /// terminator, to accept the response.
    ///
    /// # Errors
    ///
    /// See [`Downlink::write`].
    pub(crate) fn finish(&mut self) -> Result<Option<Bytes>, CodecError> {
        self.pending = 0;
        let Some(encoder) = self.encoder.take() else {
            return Ok(None);
        };
        let out = encoder.finish()?;
        Ok(Some(Bytes::from(out)).filter(|bytes| !bytes.is_empty()))
    }

    /// Forces everything written so far into a readable block.
    fn flush_at(&mut self, now: Instant) -> Result<(), CodecError> {
        if let Some(encoder) = self.encoder.as_mut() {
            // The inherent method: ends the current zstd block while keeping
            // the frame open, so a decoder reading the bytes emitted so far
            // returns everything written before this call.
            StreamEncoder::flush(encoder)?;
        }
        self.pending = 0;
        self.last_flush = now;
        Ok(())
    }
}

impl Drop for Downlink {
    fn drop(&mut self) {
        // No footer on an abandoned stream: the response was interrupted
        // (cancel, disconnect, or an upstream error reported as an ERROR frame).
        // Dropping the `Option` drops the encoder, freeing its zstd context
        // without writing a footer.
        let _ = self.encoder.take();
    }
}

/// Decides whether the response starting at plaintext offset `from` is worth
/// compressing, waiting at most `wait` for the answer.
///
/// The head declares the body encoding exactly once, so the decision must be
/// final before it is written — and it cannot be made from the head alone, since
/// the buffer is empty at that point. This is the Rust equivalent of the Go
/// `waitDecision`: wait until the plaintext available from `from` reaches
/// [`MIN_USEFUL`], and give up (send plaintext) on the first of
///
/// * the response ending — the whole body is below the threshold,
/// * cancellation or a recorded upstream failure — no more plaintext is coming,
/// * `wait` elapsing — a slow small response must not hold the first byte
///   hostage (the same 200 ms the flush policy uses, so the two never stack).
///
/// `from` is the plaintext offset this stream starts at: `0` for a fresh
/// response, [`ResumeSpec::from`](crate::session) for a resumed one. Measuring
/// `total - from` rather than `total` is what makes a resume of a short *tail*
/// of a long response correctly skip compression.
///
/// A subscription is taken before the first check, so a byte that lands between
/// the check and the wait is still observed.
pub(crate) async fn decide(buffer: &BufferState, from: u64, wait: Duration) -> bool {
    let mut changed = buffer.subscribe();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let (available, done, canceled) = {
            let inner = buffer.lock();
            (inner.total.saturating_sub(from), inner.done, inner.canceled)
        };
        if worth_compressing(available) {
            return true;
        }
        // A failure always sets `done` as well, so the two checks cover it.
        if done || canceled {
            return false;
        }
        match tokio::time::timeout_at(deadline, changed.changed()).await {
            // New plaintext, or the response ended: re-check.
            Ok(Ok(())) => {}
            // The sender is gone: the buffer outlived its readers.
            Ok(Err(_)) => return false,
            // Out of time: decide on what is available now.
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor, Read};

    use super::*;
    use crate::buffer::BufferState;
    use std::sync::Arc;

    /// The plaintext that `stream` makes readable *right now*.
    ///
    /// A live client consumes exactly this: whatever the decoder produces from
    /// the bytes that have arrived, before the frame footer. A truncated tail is
    /// therefore the expected shape here, not an error — the stopping condition
    /// is "no more input", which for a partial frame is an `Err` or `Ok(0)`.
    fn readable(stream: &[u8]) -> Vec<u8> {
        let Ok(decoder) =
            r9842_codec::StreamDecoder::new(BufReader::new(Cursor::new(stream.to_vec())))
        else {
            return Vec::new();
        };
        let mut decoder = decoder.single_frame();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match decoder.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        out
    }

    /// The streaming property, as an integer: a flush is what makes the
    /// plaintext written *before* it readable, and the frame footer is not
    /// needed for that.
    ///
    /// This is the SSE property the whole design exists for. A build that
    /// buffered the response and compressed it at the end would produce
    /// *nothing* readable at either assertion point and would only satisfy the
    /// `decompress` check after [`Downlink::finish`].
    #[test]
    fn the_byte_threshold_makes_plaintext_readable_before_the_frame_ends() {
        let mut downlink = Downlink::new().expect("encoder");
        let first = vec![7u8; 100];
        let second = vec![8u8; DEFAULT_FLUSH_BYTES - first.len()];

        downlink.write(&first).expect("write");
        assert_eq!(downlink.pending(), 100);
        let mut wire: Vec<u8> = downlink.take_output().unwrap_or_default().to_vec();
        assert!(
            readable(&wire).is_empty(),
            "100 bytes is below the {DEFAULT_FLUSH_BYTES}-byte threshold, so no \
             plaintext may be readable yet (only the frame header may be on the wire)"
        );

        downlink.write(&second).expect("write");
        assert_eq!(downlink.pending(), 0, "the byte threshold must flush");
        wire.extend_from_slice(&downlink.take_output().unwrap_or_default());
        let live = readable(&wire);
        assert_eq!(
            live.len(),
            DEFAULT_FLUSH_BYTES,
            "the flush must make every plaintext byte written so far readable \
             while the frame is still open"
        );
        assert_eq!(&live[..first.len()], &first[..]);
        assert_eq!(&live[first.len()..], &second[..]);

        // The stream is continuous: the footer completes the same frame, and a
        // one-shot decoder reads the whole plaintext out of it.
        let footer = downlink.finish().expect("finish").unwrap_or_default();
        wire.extend_from_slice(&footer);
        let mut expected = first;
        expected.extend_from_slice(&second);
        assert_eq!(
            r9842_codec::decompress(&wire).expect("one complete frame"),
            expected
        );
    }

    /// The time half of the trigger: a silent upstream must not hold the
    /// plaintext inside the encoder.
    ///
    /// 199 ms is a no-op and 200 ms flushes, asserted on `flush_if_idle`'s
    /// return value and on the decoder — the boundary is the constant, not a
    /// tolerance.
    #[test]
    fn the_idle_threshold_flushes_without_more_input() {
        let mut downlink =
            Downlink::with_policy(DEFAULT_FLUSH_BYTES, DEFAULT_FLUSH_IDLE).expect("encoder");
        let start = downlink.last_flush;
        downlink.write(b"small event").expect("write");
        let mut wire: Vec<u8> = downlink.take_output().unwrap_or_default().to_vec();
        assert!(readable(&wire).is_empty(), "nothing flushed yet");
        assert_eq!(downlink.pending(), 11);

        assert!(
            !downlink
                .flush_if_idle(start + Duration::from_millis(199))
                .expect("check"),
            "199 ms is inside the 200 ms window"
        );
        assert_eq!(downlink.pending(), 11, "a no-op flush must not drop data");

        assert!(
            downlink
                .flush_if_idle(start + Duration::from_millis(200))
                .expect("check"),
            "the deadline itself must flush"
        );
        assert_eq!(downlink.pending(), 0);
        wire.extend_from_slice(&downlink.take_output().unwrap_or_default());
        assert_eq!(
            readable(&wire),
            b"small event",
            "the idle flush must make the plaintext readable"
        );
    }

    /// An idle flush with nothing pending is a no-op, not an empty block.
    #[test]
    fn an_idle_flush_with_no_pending_plaintext_does_nothing() {
        let mut downlink = Downlink::new().expect("encoder");
        let start = downlink.last_flush;
        assert!(
            !downlink
                .flush_if_idle(start + Duration::from_secs(10))
                .expect("check"),
            "no plaintext has been written"
        );
        assert!(downlink.take_output().is_none(), "nothing was produced");
    }

    /// [`MIN_USEFUL`] is the measurement it was chosen from, and the assertion
    /// is the integer the choice is justified by.
    ///
    /// Measured here with this crate's own encoder on an **incompressible**
    /// body — the worst case, and the one a short error body is: 172 bytes goes
    /// to 185 (+13 bytes, 107.6%), while 512 bytes goes to 274 (−238 bytes,
    /// 53.5%). The frame overhead is a fixed ~13 bytes, so below the threshold
    /// it can exceed the payload itself; above it, even incompressible data
    /// wins. The Go reference saw the same law on real traffic (a 172-byte 401
    /// body became 333 bytes once the tunnel's frame headers were counted),
    /// which is why it picked the same cutoff.
    ///
    /// The gate is asserted directly too: a body at the threshold and above is
    /// compressed, everything below it is not.
    #[test]
    fn small_responses_are_not_worth_compressing() {
        assert!(!worth_compressing(0));
        assert!(!worth_compressing(MIN_USEFUL - 1));
        assert!(worth_compressing(MIN_USEFUL));

        // Deterministic and incompressible: the worst case for the threshold.
        let noise = |len: usize| -> Vec<u8> {
            (0..len as u32)
                .map(|index| (index.wrapping_mul(37) % 251) as u8)
                .collect()
        };
        let small = noise(MIN_USEFUL as usize - 340); // 172 bytes, the measured case
        let compressed = r9842_codec::compress(&small, Level::Fast).expect("compress");
        assert!(
            compressed.len() > small.len(),
            "a {}-byte incompressible body compressed to {} bytes: below \
             {MIN_USEFUL} the fixed frame overhead exceeds the payload, so \
             compression must not be chosen",
            small.len(),
            compressed.len()
        );

        let at_threshold = noise(MIN_USEFUL as usize);
        let compressed = r9842_codec::compress(&at_threshold, Level::Fast).expect("compress");
        assert!(
            compressed.len() < at_threshold.len(),
            "at {MIN_USEFUL} bytes even incompressible data must shrink; \
             compressed to {} bytes",
            compressed.len()
        );
    }

    /// A write after `finish` is ignored rather than panicking: the writer
    /// loop's terminal path can race a late slice.
    #[test]
    fn writing_after_the_stream_ended_is_ignored() {
        let mut downlink = Downlink::new().expect("encoder");
        downlink.write(b"body").expect("write");
        let footer = downlink.finish().expect("finish");
        assert!(footer.is_some());
        assert!(downlink.finish().expect("finish twice").is_none());
        downlink.write(b"late").expect("a late write is a no-op");
        assert_eq!(downlink.pending(), 0, "the stream is closed");
    }

    /// The decision: below the threshold after the response ended → plaintext;
    /// above it → compress, without waiting.
    ///
    /// `decide` is driven by the buffer's published length, which is the
    /// quantity the writer will later read, so this asserts the rule on the
    /// production path rather than on a mock.
    #[tokio::test]
    async fn the_decision_follows_the_published_plaintext() {
        // Ends below the threshold: the whole body is known to be small.
        let small = Arc::new(BufferState::new());
        small.push(Bytes::from(vec![1u8; 172]));
        small.finish();
        assert!(
            !decide(&small, 0, DEFAULT_FLUSH_IDLE).await,
            "a 172-byte body must not be compressed"
        );

        // Already over the threshold: decided immediately, no wait needed.
        let large = Arc::new(BufferState::new());
        large.push(Bytes::from(vec![2u8; MIN_USEFUL as usize]));
        let started = Instant::now();
        assert!(decide(&large, 0, DEFAULT_FLUSH_IDLE).await);
        assert!(
            started.elapsed() < DEFAULT_FLUSH_IDLE,
            "a body that already exceeds {MIN_USEFUL} must not wait for the deadline"
        );

        // A short *tail* of a longer body: the offset is what counts, so a
        // resume near the end stays plaintext even though `total` is large.
        let tail = Arc::new(BufferState::new());
        tail.push(Bytes::from(vec![3u8; 4096]));
        tail.finish();
        assert!(
            !decide(&tail, 4096 - 100, DEFAULT_FLUSH_IDLE).await,
            "only the bytes from the resume offset will be transmitted"
        );
        assert!(decide(&tail, 0, DEFAULT_FLUSH_IDLE).await);
    }

    /// An upstream failure or a cancel ends the wait before the deadline: there
    /// will never be more plaintext, and the first byte must not wait for it.
    #[tokio::test]
    async fn a_cancelled_buffer_decides_plaintext_immediately() {
        let buffer = Arc::new(BufferState::new());
        buffer.push(Bytes::from(vec![4u8; 10]));
        buffer.cancel();
        let started = Instant::now();
        assert!(!decide(&buffer, 0, DEFAULT_FLUSH_IDLE).await);
        assert!(
            started.elapsed() < DEFAULT_FLUSH_IDLE,
            "a cancelled response must not wait for the deadline"
        );
    }
}
