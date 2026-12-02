//! Parsing of the zstd frame header.
//!
//! Both the plain zstd decoders and the dcz2 decoder reject a frame that
//! declares an oversized window *before* zstd starts allocating for it, and
//! report that as [`crate::Error::WindowTooLarge`] so the session layer maps it
//! to `1006 FRAME_TOO_LARGE` (`docs/wire-v3.md` §7). zstd itself reports the
//! same condition as an opaque `io::Error`, which the protocol maps to `1011`,
//! so the header is parsed here first.
//!
//! Only the frame header is parsed; block data is left to zstd. Plain zstd
//! payloads may concatenate frames and may begin with one or more skippable
//! frames, both of which zstd accepts, so the plain path never rejects them. A
//! payload whose first frame is skippable is handed to zstd unchanged and the
//! window limit is left to zstd, which reports it as `Io`; protocol payloads
//! always start with a standard frame.

use std::io::{self, BufRead, Read};

use crate::{Error, Result};

/// The four zstd frame magic bytes (`0xFD2FB528`, little endian on the wire).
pub(crate) const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The longest possible zstd frame header: four magic bytes, one descriptor,
/// one `Window_Descriptor`, a four-byte dictionary ID and an eight-byte
/// `Frame_Content_Size`.
pub(crate) const MAX_FRAME_HEADER_LEN: usize = 18;

/// Lowest skippable-frame magic (`0x184D2A50`); the high nibble of byte 0 is
/// free, so magics run through `0x184D2A5F`.
const SKIPPABLE_MAGIC_LO: u8 = 0x50;
/// Highest skippable-frame magic (`0x184D2A5F`).
const SKIPPABLE_MAGIC_HI: u8 = 0x5f;

/// `Single_Segment_flag`: the frame content size doubles as the window size.
const SINGLE_SEGMENT_BIT: u8 = 0b0010_0000;
/// `Reserved_bit`. Must be zero (RFC 8878 §3.1.1.1.1).
#[cfg(feature = "dcz2")]
const RESERVED_BIT: u8 = 0b0000_1000;
/// `Content_Checksum_flag`.
#[cfg(feature = "dcz2")]
const CONTENT_CHECKSUM_BIT: u8 = 0b0000_0100;
/// `Dict_ID_flag` occupies the two low bits.
const DICT_ID_MASK: u8 = 0b0000_0011;

/// Frame header fields that affect the codec's resource limits and, for dcz2,
/// the frame invariants.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameHeader {
    #[cfg(feature = "dcz2")]
    descriptor: u8,
    /// Declared window size in bytes, or `None` when the frame declares none.
    pub(crate) window_size: Option<u64>,
}

#[cfg(feature = "dcz2")]
impl FrameHeader {
    /// Returns the first violated dcz2 frame invariant, or `None` when the
    /// header satisfies all of them.
    ///
    /// v3 requires `Dict_ID_flag=0` and `Content_Checksum_flag=1`, and forbids
    /// the zstd `Reserved_bit` (`docs/wire-v3.md` §7). The `Unused_bit` (bit 4)
    /// is deliberately not checked: RFC 8878 says decoders must ignore it.
    #[cfg(feature = "dcz2")]
    pub(crate) fn dcz2_violation(&self) -> Option<&'static str> {
        if self.descriptor & RESERVED_BIT != 0 {
            return Some("zstd reserved bit is set");
        }
        if self.descriptor & DICT_ID_MASK != 0 {
            return Some("zstd frame declares a dictionary ID");
        }
        if self.descriptor & CONTENT_CHECKSUM_BIT == 0 {
            return Some("zstd frame has no content checksum");
        }
        None
    }
}

/// Returns the total length of the frame header, magic bytes included, for a
/// frame whose descriptor byte is `descriptor`.
pub(crate) fn frame_header_len(descriptor: u8) -> usize {
    let single_segment = descriptor & SINGLE_SEGMENT_BIT != 0;
    // Dict_ID_flag: 0 = no ID, 1 = 1 byte, 2 = 2 bytes, 3 = 4 bytes.
    let dict_id_len = match descriptor & DICT_ID_MASK {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    // Frame_Content_Size length: flag 0 is one byte for single-segment frames
    // and absent otherwise (RFC 8878 §3.1.1.1.1).
    let fcs_len = match descriptor >> 6 {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    5 + usize::from(!single_segment) + dict_id_len + fcs_len
}

/// Parses the zstd frame header at the start of `stream`.
///
/// The whole header must be present; a short slice is rejected as a truncated
/// header rather than read out of bounds. `stream` may contain the rest of the
/// frame after the header; it is ignored.
pub(crate) fn parse_frame_header(stream: &[u8]) -> Result<FrameHeader> {
    if stream.len() < 5 {
        return Err(Error::BadZstdFrame {
            reason: "payload does not contain a zstd frame",
        });
    }
    if stream[..4] != ZSTD_MAGIC {
        return Err(Error::BadZstdFrame {
            reason: "bad zstd frame magic",
        });
    }

    let descriptor = stream[4];
    let needed = frame_header_len(descriptor);
    if stream.len() < needed {
        return Err(Error::BadZstdFrame {
            reason: "truncated zstd frame header",
        });
    }

    let single_segment = descriptor & SINGLE_SEGMENT_BIT != 0;
    let mut pos = 5usize;

    // Window_Descriptor is present unless the frame is single-segment. In that
    // case the frame content size doubles as the window size (RFC 8878
    // §3.1.1.1.2).
    let mut window_size = None;
    if !single_segment {
        let window_descriptor = stream[pos];
        pos += 1;

        let exponent = u32::from(window_descriptor >> 3);
        let mantissa = u64::from(window_descriptor & 0b111);
        let window_base = 1u64 << (10 + exponent);
        window_size = Some(window_base + (window_base / 8) * mantissa);
    }

    // The dictionary ID, if present, follows the window descriptor. Its value
    // is irrelevant here; it only affects where the content size starts.
    pos += match descriptor & DICT_ID_MASK {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };

    let fcs_len = match descriptor >> 6 {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    if single_segment {
        let mut fcs = read_le_u64(&stream[pos..pos + fcs_len]);
        if fcs_len == 2 {
            // Two-byte frame content sizes carry an implicit +256 offset.
            fcs += 256;
        }
        window_size = Some(fcs);
    }

    Ok(FrameHeader {
        #[cfg(feature = "dcz2")]
        descriptor,
        window_size,
    })
}

/// Parses the header of the first *standard* frame in `stream`, skipping the
/// check when the stream begins with a skippable frame.
///
/// Returns `Ok(None)` for a skippable prefix: such a frame declares no window,
/// and zstd consumes it (and any that follow) itself. Skippable frames are legal
/// zstd but never appear in protocol payloads, so leaving the window check to
/// zstd there is fine; the limit still applies to every standard frame zstd
/// decodes.
pub(crate) fn parse_standard_frame_header(stream: &[u8]) -> Result<Option<FrameHeader>> {
    if stream.len() >= 4 && is_skippable_magic(&stream[..4]) {
        return Ok(None);
    }
    parse_frame_header(stream).map(Some)
}

/// Fails with [`Error::WindowTooLarge`] when `header` declares a window larger
/// than `2^max_window_log`.
pub(crate) fn enforce_window_limit(header: &FrameHeader, max_window_log: u32) -> Result<()> {
    if let Some(window_size) = header.window_size {
        let max_window_size = max_window_size(max_window_log);
        if window_size > max_window_size {
            return Err(Error::WindowTooLarge {
                window_size,
                max_window_log,
            });
        }
    }
    Ok(())
}

/// Reads the first standard frame header from `reader` and returns it together
/// with a reader that replays the consumed bytes to zstd.
///
/// A stream that begins with a skippable frame yields `Ok(None)` and a reader
/// that replays the consumed prefix; the caller then leaves the stream entirely
/// to zstd. This blocks until the header (5 to 18 bytes) is available or the
/// reader hits EOF. Keeping the bytes for replay means the zstd decoder sees the
/// complete stream, so the early parse never observes bytes the decoder would
/// not.
pub(crate) fn read_frame_prefix<R: BufRead>(
    mut reader: R,
) -> Result<(Option<FrameHeader>, PrefixedReader<R>)> {
    let mut bytes = [0u8; MAX_FRAME_HEADER_LEN];
    let mut filled = 0usize;

    fill_to(&mut reader, &mut bytes[..5], &mut filled)?;
    if filled == 0 {
        return Err(Error::BadZstdFrame {
            reason: "empty zstd input",
        });
    }
    if filled < 5 {
        return Err(Error::BadZstdFrame {
            reason: "truncated zstd frame header",
        });
    }
    if is_skippable_magic(&bytes[..4]) {
        return Ok((
            None,
            PrefixedReader {
                prefix: bytes,
                prefix_len: filled,
                prefix_pos: 0,
                inner: reader,
            },
        ));
    }
    if bytes[..4] != ZSTD_MAGIC {
        return Err(Error::BadZstdFrame {
            reason: "bad zstd frame magic",
        });
    }

    let needed = frame_header_len(bytes[4]);
    if filled < needed {
        fill_to(&mut reader, &mut bytes[..needed], &mut filled)?;
    }
    if filled < needed {
        return Err(Error::BadZstdFrame {
            reason: "truncated zstd frame header",
        });
    }

    let header = parse_frame_header(&bytes[..needed])?;
    Ok((
        Some(header),
        PrefixedReader {
            prefix: bytes,
            prefix_len: needed,
            prefix_pos: 0,
            inner: reader,
        },
    ))
}

/// Returns `true` when `magic` is a zstd skippable frame magic.
///
/// Skippable magics are `0x184D2A50..=0x184D2A5F`, i.e. little-endian bytes
/// `[0x50..=0x5f, 0x2a, 0x4d, 0x18]`.
pub(crate) fn is_skippable_magic(magic: &[u8]) -> bool {
    magic.len() >= 4
        && (SKIPPABLE_MAGIC_LO..=SKIPPABLE_MAGIC_HI).contains(&magic[0])
        && magic[1..4] == [0x2a, 0x4d, 0x18]
}

/// Fills `buf` from `reader` starting at `*filled`, retrying `Interrupted` and
/// stopping at EOF (which leaves `*filled` short).
fn fill_to<R: Read>(reader: &mut R, buf: &mut [u8], filled: &mut usize) -> io::Result<()> {
    while *filled < buf.len() {
        match reader.read(&mut buf[*filled..]) {
            Ok(0) => break,
            Ok(n) => *filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// A `BufRead` that first replays bytes already consumed from `inner`.
///
/// Used to hand a frame header that was peeked for limit enforcement back to
/// the zstd decoder without rewinding the caller's reader.
pub(crate) struct PrefixedReader<R> {
    prefix: [u8; MAX_FRAME_HEADER_LEN],
    prefix_len: usize,
    prefix_pos: usize,
    inner: R,
}

impl<R> PrefixedReader<R> {
    /// Returns a reference to the wrapped reader.
    pub(crate) fn inner(&self) -> &R {
        &self.inner
    }

    /// Returns the wrapped reader, discarding any unreplayed prefix bytes.
    ///
    /// The prefix is fully replayed once zstd has consumed it, which happens
    /// before `Read` returns EOF.
    pub(crate) fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Read for PrefixedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.prefix_pos < self.prefix_len {
            let remaining = &self.prefix[self.prefix_pos..self.prefix_len];
            let len = remaining.len().min(buf.len());
            buf[..len].copy_from_slice(&remaining[..len]);
            self.prefix_pos += len;
            return Ok(len);
        }
        self.inner.read(buf)
    }
}

impl<R: BufRead> BufRead for PrefixedReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.prefix_pos < self.prefix_len {
            Ok(&self.prefix[self.prefix_pos..self.prefix_len])
        } else {
            self.inner.fill_buf()
        }
    }

    fn consume(&mut self, amount: usize) {
        if self.prefix_pos < self.prefix_len {
            self.prefix_pos += amount.min(self.prefix_len - self.prefix_pos);
        } else {
            self.inner.consume(amount);
        }
    }
}

/// Reads up to eight little-endian bytes into a `u64`.
fn read_le_u64(bytes: &[u8]) -> u64 {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().enumerate() {
        value |= u64::from(byte) << (8 * index);
    }
    value
}

/// Returns the largest window size allowed by `max_window_log`.
fn max_window_size(max_window_log: u32) -> u64 {
    if max_window_log >= 64 {
        u64::MAX
    } else {
        1u64 << max_window_log
    }
}
