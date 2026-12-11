#![cfg(feature = "dcz2")]

//! dcz2 wire-format tests.

use std::io::Write as _;

use r9842_codec::{
    DCZ2_HEADER_LEN, DCZ2_MAGIC, DecodeLimits, DictSha, Error, Level, compress, decode_dcz2,
    decode_dcz2_with_limits, encode_dcz2, peek_dcz2_sha256, pick_delta_level,
};

/// Dictionary used by the fixed Go reference vector.
const GO_DICT: &str = "reply9842 dcz2 cross-implementation vector v1. The quick brown fox jumps over the lazy dog. Pack my box with five dozen liquor jugs. Sphinx of black quartz, judge my vow. 0123456789 abcdefghijklmnopqrstuvwxyz.";

/// Plaintext body of the fixed Go reference vector.
const GO_BODY: &str = "reply9842 dcz2 cross-implementation vector v1. The quick brown fox LEAPS over the lazy dog. Pack my box with five dozen liquor jugs. Sphinx of black quartz, judge my vow. 0123456789 abcdefghijklmnopqrstuvwxyz. Delta body adds one unique trailing sentence for the encoder to emit as literals.";

/// SHA-256(GO_DICT), computed with `shasum -a 256` (independent of this crate).
const GO_DICT_SHA256: &str = "4b589a9a14e5e57c6dcbabf50dd105b3e5ad3c70ddfd9dad60043528fdd1ea30";

/// `codec.EncodeDcz2(body, 9, dict)` from the Go reference implementation
/// (`github.com/jixoai/reply9842`, `internal/codec`, commit 8a87d91), run from
/// an unmodified temp copy of the package. The Go repository was not modified.
const GO_VECTOR_HEX: &str = "5e2a4d18200000004b589a9a14e5e57c6dcbabf50dd105b3e5ad3c70ddfd9dad60043528fdd1ea3028b52ffd4400230095020012c51017a03506003fc97d29910cad7d7a1ec5d559cfaa20803501831e99af9d95bc36b8736d5e59f019f00b7ef16a01da1999f50fc1f0f898d62a72a11260da7be104218c23031007801ba0814a2950d1204ccec710";

/// Dictionary of the fixed Rust encoding vector.
const RUST_VECTOR_BASE: &str = "reply9842 rust dcz2 cross-implementation vector v1. The quick brown fox jumps over the lazy dog. Pack my box with five dozen liquor jugs. 0123456789 abcdefghijklmnopqrstuvwxyz.";

/// Plaintext body of the fixed Rust encoding vector.
const RUST_VECTOR_BODY: &str = "reply9842 rust dcz2 cross-implementation vector v1. The quick brown fox LEAPS over the lazy dog. Pack my box with five dozen liquor jugs. 0123456789 abcdefghijklmnopqrstuvwxyz. Rust delta body adds one unique trailing sentence for the encoder to emit as literals.";

/// Payload produced by this crate's
/// `encode_dcz2(RUST_VECTOR_BODY, RUST_VECTOR_BASE, Level::Better)` (encoder
/// unchanged since commit `b3a2dd3`).
///
/// Independently verified (2026-12-02) by:
/// - the Go reference implementation (`github.com/jixoai/reply9842`,
///   `internal/codec.DecodeDcz2`, read-only `go test -overlay`; the Go
///   repository was not modified);
/// - `zstd -d -D <base file>` on the bytes after the 40-byte dcz2 header
///   (zstd CLI 1.5.7).
///
/// Both returned exactly RUST_VECTOR_BODY. Compressed bytes are nevertheless
/// **not normative**: this fixture pins one Rust output for cross-checking and
/// is decoded (not byte-compared) by the tests below.
const RUST_VECTOR_HEX: &str = "5e2a4d1820000000ad77141df54fa71a79ff42cd5a386341be163e0877ea1a0dadd1edcb7ba71ccc28b52ffd0420ad0200d2441017a0356d0049caf72d9f7cffd3a634a7b34bae1586aa5103831e99af9d95bc36b8b3b2e033e017fce2d502b43332eb1f82e1f131ad55e44225c0b477c4c94114460500230bda179ba2325703907ecd506305bf484cdd";

/// Dictionary of the Go v1/v2 empty-body vector.
const GO_EMPTY_DICT: &str = "reply9842 dcz2 empty-body vector v1 dictionary. The quick brown fox jumps over the lazy dog. 0123456789 abcdefghijklmnopqrstuvwxyz.";

/// SHA-256(GO_EMPTY_DICT), computed with `shasum -a 256` (independent of this
/// crate).
const GO_EMPTY_DICT_SHA256: &str =
    "e8981966c3becdfe93c106d77c9ba4c7d5cc93b4ca0311154fcfd5ca5e33ee56";

/// `codec.EncodeDcz2(nil, 19, dict)` from the Go reference implementation
/// (`github.com/jixoai/reply9842`, `internal/codec`, commit 8a87d91), run from
/// an unmodified temp copy of the package via `go test -overlay`; the Go
/// repository was not modified.
///
/// Bytes 40.. are a 9-byte single-segment frame (`descriptor = 0x20`) with
/// `Content_Checksum_flag=0`, i.e. the non-conforming empty-body form that
/// `docs/wire-v3.md` §7 requires v3 decoders to reject.
const GO_EMPTY_VECTOR_HEX: &str = "5e2a4d1820000000e8981966c3becdfe93c106d77c9ba4c7d5cc93b4ca0311154fcfd5ca5e33ee5628b52ffd2000010000";

fn decode_hex(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0, "odd hex length");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("valid hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn sample(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u64 * 31 + u64::from(salt)) % 251) as u8)
        .collect()
}

/// Declared zstd window **size in bytes** of a dcz2 payload's single frame.
///
/// Read from the frame header, so it is an exact integer rather than a claim
/// about zstd's internals. A single-segment frame carries its content size and
/// uses that as the window; a frame with no content size carries an explicit
/// window descriptor, decoded here the same way the codec parses it.
fn declared_window_bytes(payload: &[u8]) -> u64 {
    let frame = &payload[DCZ2_HEADER_LEN..];
    assert_eq!(
        &frame[..4],
        &[0x28, 0xb5, 0x2f, 0xfd],
        "expected a zstd frame after the dcz2 header"
    );
    let descriptor = frame[4];
    let single = descriptor & 0b0010_0000 != 0;
    let fcs_len = match descriptor >> 6 {
        0 => usize::from(single),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut pos = 5usize;
    let mut window = None;
    if !single {
        let window_descriptor = frame[pos];
        pos += 1;
        let exponent = (window_descriptor >> 3) as u32;
        let mantissa = u64::from(window_descriptor & 0b111);
        let window_base = 1u64 << (10 + exponent);
        window = Some(window_base + (window_base / 8) * mantissa);
    }
    pos += match descriptor & 0b11 {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    if single {
        let mut fcs = 0u64;
        for index in 0..fcs_len {
            fcs |= (frame[pos + index] as u64) << (8 * index);
        }
        if fcs_len == 2 {
            // Two-byte content sizes carry an implicit +256 offset.
            fcs += 256;
        }
        return fcs;
    }
    window.expect("a non-single-segment frame must declare a window")
}

/// `ceil(log2(n))`, the window log zstd needs to cover `n` bytes.
fn ceil_log2(n: u64) -> u32 {
    if n <= 1 {
        return 0;
    }
    u64::BITS - (n - 1).leading_zeros()
}

/// The encoder must declare the body size, which caps the window at the body.
///
/// This is the dcz2 memory gate. `encode_dcz2` used to leave
/// `Frame_Content_Size` unset, so zstd wrote the compression level's window log
/// verbatim: level 19 says 23, which is an 8.25 MiB window ring on the decoder
/// side for a body that may be one megabyte. Pledging the exact length makes
/// zstd emit a single-segment frame whose window **is** the content size, so
/// the ring is proportional to the body.
///
/// The assertion is the exact header value, not a measurement: a 1 MiB body at
/// `Level::Best` must declare exactly `2^20` bytes (window log 20). Unfixed,
/// this frame declares `2^23` — measured on the unfixed encoder, every body
/// size at level 19 reads window log 23.
#[test]
fn the_encoder_declares_a_content_size_so_the_window_tracks_the_body() {
    const BODY: u64 = 1 << 20; // 1 MiB
    let base = sample(1 << 20, 5);
    let body = sample(BODY as usize, 7);
    for &level in &[Level::Better, Level::Best] {
        let payload = encode_dcz2(&body, &base, level).expect("encode");
        let window = declared_window_bytes(&payload);
        assert_eq!(
            window,
            BODY,
            "a {BODY}-byte body at {level:?} must declare a {BODY}-byte window \
             (window log {}); the frame declared {window} bytes. Without a \
             pledged content size zstd writes the level's default 2^23 and \
             every decode reserves 8.25 MiB",
            ceil_log2(BODY)
        );
        // The frame must still be single-segment (that is *how* the window
        // became the content size) and must still carry the required checksum.
        let descriptor = payload[DCZ2_HEADER_LEN + 4];
        assert!(
            descriptor & 0b0010_0000 != 0,
            "a pledged size must produce a single-segment frame, descriptor {descriptor:#x}"
        );
        assert!(
            descriptor & 0b0000_0100 != 0,
            "the content checksum invariant must survive the pledged size"
        );
        assert!(
            descriptor & 0b0000_0011 == 0,
            "the frame must still declare no dictionary ID"
        );
    }
}

/// The declared window must match the body size exactly, at every size.
///
/// A tiny body must not declare a large window (the hole), and a body must not
/// declare a window *smaller* than its data (an incorrect frame). zstd caps the
/// single-segment window at the content size, and the content size is what the
/// encoder pledged — so the window is exactly `len` bytes.
#[test]
fn the_declared_window_matches_the_body_size() {
    let base = sample(64 * 1024, 9);
    for &len in &[1u64, 1024, 4096, 1 << 16, 1 << 18, 1 << 20, 8 << 20] {
        let body = sample(len as usize, (len % 251) as u8);
        let payload = encode_dcz2(&body, &base, Level::Best).expect("encode");
        let window = declared_window_bytes(&payload);
        assert_eq!(
            window, len,
            "a {len}-byte body must declare a {len}-byte window, declared {window}"
        );
        assert_eq!(
            ceil_log2(window),
            ceil_log2(len),
            "the window log the decoder sizes from must cover the body"
        );
    }
}

/// The acceptance floor must still admit everything this encoder produces.
///
/// `MIN_REQUEST_WINDOW_LOG = 23` is an **accept-side** bound: it stops the
/// server rejecting a frame whose encoder legitimately chose a wide window.
/// Pledging the content size lowers the *produced* window (to
/// `min(23, ceil(log2 len))`), so every output this encoder emits must still
/// declare a log the floor accepts. The widest case is the largest body at the
/// highest level — 32 MiB, where zstd stops using single-segment and falls back
/// to a window descriptor — and it must land at exactly 23, never 24.
#[test]
fn no_output_of_this_encoder_exceeds_the_acceptance_floor() {
    const FLOOR: u32 = 23;
    let base = sample(1 << 20, 11);
    for &len in &[1u64, 1 << 10, 1 << 20, 8 << 20, 32 << 20] {
        let body = sample(len as usize, 3);
        let payload = encode_dcz2(&body, &base, Level::Best).expect("encode");
        let log = ceil_log2(declared_window_bytes(&payload));
        assert!(
            log <= FLOOR,
            "a {len}-byte body at level 19 declared window log {log}, above the \
             accept floor {FLOOR}; the server would reject its own encoder's output"
        );
        // And the floor itself must be reachable: a 32 MiB body is the shape
        // that uses it.
        if len == 32 << 20 {
            assert_eq!(
                log, FLOOR,
                "a 32 MiB body at level 19 must declare exactly window log {FLOOR}"
            );
        }
    }
}

/// Builds a dcz2 payload around an arbitrary zstd frame.
fn wrap(base: &[u8], frame: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(DCZ2_HEADER_LEN + frame.len());
    payload.extend_from_slice(&DCZ2_MAGIC);
    payload.extend_from_slice(DictSha::hash(base).as_array());
    payload.extend_from_slice(frame);
    payload
}

#[test]
fn header_layout_and_frame_flags() {
    let base = b"the base body acts as a raw content dictionary for this test";
    let body = b"the base body acts as a raw content dictionary for this test, plus a delta tail";

    let payload = encode_dcz2(body, base, Level::Better).expect("encode");
    assert_eq!(&payload[..8], &DCZ2_MAGIC);
    assert_eq!(&payload[8..DCZ2_HEADER_LEN], DictSha::hash(base).as_array());

    let frame = &payload[DCZ2_HEADER_LEN..];
    assert_eq!(&frame[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd frame magic");
    let descriptor = frame[4];
    assert_eq!(descriptor & 0b11, 0, "Dict_ID_flag must be 0");
    assert_eq!((descriptor >> 2) & 1, 1, "Content_Checksum_flag must be 1");
}

#[test]
fn round_trip_small() {
    let base = b"reply9842 small dcz2 test dictionary with repeated words: alpha beta gamma";
    let body = b"reply9842 small dcz2 test dictionary with repeated words: alpha beta gamma and a short unique tail";
    let payload = encode_dcz2(body, base, Level::Best).expect("encode");
    let got = decode_dcz2(&payload, base).expect("decode");
    assert_eq!(got, body);
    assert_eq!(
        peek_dcz2_sha256(&payload).expect("peek"),
        DictSha::hash(base)
    );
}

#[test]
fn round_trip_one_mib() {
    let mut base = sample(1 << 20, 3);
    base.extend_from_slice(b"tail-of-base");
    let mut body = base.clone();
    for i in (1_000..2_000).step_by(7) {
        body[i] ^= 0x5a;
    }
    body.extend_from_slice(b"\nunique body tail that is not in the base dictionary");

    let level = pick_delta_level(body.len());
    assert_eq!(level, Level::Better);
    let payload = encode_dcz2(&body, &base, level).expect("encode");
    let got = decode_dcz2(&payload, &base).expect("decode");
    assert_eq!(got, body);
}

#[test]
fn round_trip_empty_body() {
    let base = b"empty body still needs a dictionary and a valid frame";
    let payload = encode_dcz2(&[], base, Level::Better).expect("encode");
    assert!(
        payload.len() > DCZ2_HEADER_LEN,
        "empty body must still produce a zstd frame"
    );
    assert_eq!(decode_dcz2(&payload, base).expect("decode"), b"");
}

#[test]
fn empty_dictionary_is_rejected() {
    assert!(matches!(
        encode_dcz2(b"body", &[], Level::Better),
        Err(Error::EmptyDictionary)
    ));

    let payload = encode_dcz2(b"body", b"base", Level::Better).expect("encode");
    assert!(matches!(
        decode_dcz2(&payload, &[]),
        Err(Error::EmptyDictionary)
    ));
}

#[test]
fn wrong_dictionary_is_rejected() {
    let base = b"the dictionary that was actually used";
    let other = b"a different dictionary";
    let payload = encode_dcz2(b"plaintext body", base, Level::Better).expect("encode");

    match decode_dcz2(&payload, other) {
        Err(Error::DictionaryMismatch { declared, computed }) => {
            assert_eq!(declared, DictSha::hash(base));
            assert_eq!(computed, DictSha::hash(other));
        }
        other => panic!("expected DictionaryMismatch, got {other:?}"),
    }
}

#[test]
fn bad_magic_is_rejected() {
    let base = b"base";
    let mut payload = encode_dcz2(b"body", base, Level::Better).expect("encode");
    payload[7] ^= 0xff;

    match decode_dcz2(&payload, base) {
        Err(Error::BadDcz2Magic { magic }) => {
            assert_eq!(&magic[..7], &DCZ2_MAGIC[..7]);
            assert_eq!(magic[7], payload[7]);
        }
        other => panic!("expected BadDcz2Magic, got {other:?}"),
    }
}

#[test]
fn truncated_header_is_rejected() {
    let base = b"base";
    let payload = encode_dcz2(b"body", base, Level::Better).expect("encode");

    assert!(matches!(
        decode_dcz2(&[], base),
        Err(Error::TruncatedDcz2Header {
            got: 0,
            needed: DCZ2_HEADER_LEN
        })
    ));
    assert!(matches!(
        decode_dcz2(&payload[..DCZ2_HEADER_LEN - 1], base),
        Err(Error::TruncatedDcz2Header { .. })
    ));
    assert!(matches!(
        peek_dcz2_sha256(&payload[..DCZ2_HEADER_LEN - 1]),
        Err(Error::TruncatedDcz2Header { .. })
    ));
}

#[test]
fn header_only_payload_is_rejected() {
    let base = b"header-only payloads have no zstd frame in v3";
    let payload = wrap(base, &[]);
    assert_eq!(payload.len(), DCZ2_HEADER_LEN);

    match decode_dcz2(&payload, base) {
        Err(Error::BadZstdFrame { .. }) => {}
        other => panic!("expected BadZstdFrame, got {other:?}"),
    }
}

#[test]
fn truncated_frame_header_is_rejected() {
    let base = b"base for a truncated zstd frame header";
    let payload = encode_dcz2(b"body", base, Level::Better).expect("encode");

    // Four zstd magic bytes but no descriptor byte.
    let cut = &payload[..DCZ2_HEADER_LEN + 4];
    assert!(matches!(
        decode_dcz2(cut, base),
        Err(Error::BadZstdFrame { .. })
    ));

    // Descriptor present, but the Window_Descriptor byte is missing.
    let cut = &payload[..DCZ2_HEADER_LEN + 5];
    assert!(matches!(
        decode_dcz2(cut, base),
        Err(Error::BadZstdFrame { .. })
    ));
}

#[test]
fn truncated_frame_body_is_rejected() {
    let base = b"base for a truncated zstd frame body";
    let payload = encode_dcz2(
        b"a body long enough that cutting the end removes real block data or the checksum",
        base,
        Level::Better,
    )
    .expect("encode");

    let truncated = &payload[..payload.len() - 1];
    assert!(decode_dcz2(truncated, base).is_err());

    let truncated = &payload[..DCZ2_HEADER_LEN + 12];
    assert!(decode_dcz2(truncated, base).is_err());
}

#[test]
fn crc_corruption_is_rejected_without_output() {
    let base = b"base dictionary for the CRC corruption test";
    let mut payload = encode_dcz2(
        b"a body long enough that corruption reaches the checksum path",
        base,
        Level::Better,
    )
    .expect("encode");

    // The final four bytes of a zstd frame are the content checksum.
    let last = payload.len() - 1;
    payload[last] ^= 0xff;

    let err = decode_dcz2(&payload, base).expect_err("corrupt checksum must fail");
    assert!(
        matches!(err, Error::Io(_)),
        "expected zstd error, got {err:?}"
    );
}

#[test]
fn corrupt_stream_is_rejected_without_output() {
    let base = b"base dictionary for mid-stream corruption";
    let mut payload = encode_dcz2(
        b"another body that is long enough to have compressed blocks",
        base,
        Level::Better,
    )
    .expect("encode");

    // Flip a byte inside the zstd stream (after the header and frame magic).
    let index = DCZ2_HEADER_LEN + 6;
    payload[index] ^= 0xff;

    let err = decode_dcz2(&payload, base).expect_err("corruption must fail");
    assert!(
        matches!(err, Error::Io(_)),
        "expected zstd error, got {err:?}"
    );
}

#[test]
fn trailing_zero_bytes_are_rejected() {
    let base = b"base for trailing zero bytes";
    let mut payload = encode_dcz2(b"body", base, Level::Better).expect("encode");
    payload.extend_from_slice(&[0u8; 8]);

    match decode_dcz2(&payload, base) {
        Err(Error::TrailingData { trailing }) => assert_eq!(trailing, 8),
        other => panic!("expected TrailingData, got {other:?}"),
    }
}

#[test]
fn trailing_second_frame_is_rejected() {
    let base = b"base for a concatenated second frame";
    let mut payload = encode_dcz2(b"first frame", base, Level::Better).expect("encode");
    let second = compress(b"second frame", Level::Default).expect("compress");
    payload.extend_from_slice(&second);

    match decode_dcz2(&payload, base) {
        Err(Error::TrailingData { trailing }) => assert_eq!(trailing, second.len()),
        other => panic!("expected TrailingData, got {other:?}"),
    }
}

#[test]
fn frame_without_content_checksum_is_rejected() {
    let base = b"base for a frame without a checksum";
    let body = b"a zstd frame written with checksum disabled";

    let mut encoder =
        zstd::stream::write::Encoder::new(Vec::new(), Level::Better.zstd()).expect("encoder");
    encoder.include_checksum(false).expect("disable checksum");
    encoder.write_all(body).expect("write");
    let frame = encoder.finish().expect("finish");
    assert_eq!(
        (frame[4] >> 2) & 1,
        0,
        "fixture frame must not carry a checksum"
    );

    let payload = wrap(base, &frame);
    assert!(matches!(
        decode_dcz2(&payload, base),
        Err(Error::BadZstdFrame { .. })
    ));
}

#[test]
fn frame_with_dictionary_id_is_rejected() {
    let base = b"base for a frame that declares a dictionary ID";
    let mut payload = encode_dcz2(b"body", base, Level::Better).expect("encode");
    // Dict_ID_flag = 1 (a one-byte dictionary ID follows the descriptor).
    payload[DCZ2_HEADER_LEN + 4] |= 0b0000_0001;

    assert!(matches!(
        decode_dcz2(&payload, base),
        Err(Error::BadZstdFrame { .. })
    ));
}

#[test]
fn frame_with_reserved_bit_is_rejected() {
    let base = b"base for a frame with a reserved bit set";
    let mut payload = encode_dcz2(b"body", base, Level::Better).expect("encode");
    // Reserved_bit is bit 3 of the frame header descriptor.
    payload[DCZ2_HEADER_LEN + 4] |= 0b0000_1000;

    assert!(matches!(
        decode_dcz2(&payload, base),
        Err(Error::BadZstdFrame { .. })
    ));
}

/// A frame declaring an absurd window must be rejected before decompressing.
///
/// The encoder now pledges its content size, which makes its output
/// **single-segment** — no window descriptor at all, the content size doubles as
/// the window. A forged frame therefore has to be normalised to the
/// non-single-segment form first (replacing the header, keeping the blocks and
/// checksum) and then given an explicit 2^29 window descriptor. That is the
/// shape an attacker builds by hand; the payload still decodes when nothing
/// enforces the window, so this cannot pass by the bytes merely being corrupt.
#[test]
fn frame_with_oversized_window_is_rejected() {
    let base = b"base for an oversized window declaration";
    let payload = encode_dcz2(b"body", base, Level::Better).expect("encode");

    let frame = &payload[DCZ2_HEADER_LEN..];
    let descriptor = frame[4];
    let single = descriptor & 0b0010_0000 != 0;
    // `single` is asserted separately by the encoder tests; here both shapes
    // must be normalised, because the frame is rewritten anyway.
    let fcs_len = match descriptor >> 6 {
        0 => usize::from(single),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let blocks_at = 5 + usize::from(!single) + fcs_len;

    let mut forged = Vec::with_capacity(frame.len() + 1);
    forged.extend_from_slice(&frame[..4]);
    // fcs flag 0 => no content size, which keeps the header minimal.
    forged.push(0x04);
    // 0x98 => exponent 19 => 2^29 = 512 MiB declared window.
    forged.push(0x98);
    forged.extend_from_slice(&frame[blocks_at..]);

    let mut payload = payload[..DCZ2_HEADER_LEN].to_vec();
    payload.extend_from_slice(&forged);

    match decode_dcz2(&payload, base) {
        Err(Error::WindowTooLarge {
            window_size,
            max_window_log,
        }) => {
            assert_eq!(window_size, 1 << 29);
            assert_eq!(max_window_log, 27);
        }
        other => panic!("expected WindowTooLarge, got {other:?}"),
    }
}

#[test]
fn output_limit_rejects_decompression_bomb() {
    let base = b"dictionary for the decompression bomb";
    let bomb = vec![0u8; 64 * 1024 * 1024];
    let payload = encode_dcz2(&bomb, base, Level::Fast).expect("encode");

    let limits = DecodeLimits::new(1024 * 1024, 27);
    match decode_dcz2_with_limits(&payload, base, &limits) {
        Err(Error::OutputTooLarge { limit }) => assert_eq!(limit, 1024 * 1024),
        other => panic!("expected OutputTooLarge, got {other:?}"),
    }
}

#[test]
fn output_limit_boundary_is_exact() {
    let base = b"dictionary for the output limit boundary";
    let body = sample(64 * 1024, 11);
    let payload = encode_dcz2(&body, base, Level::Fast).expect("encode");

    let exact = DecodeLimits::new(body.len(), 27);
    assert_eq!(
        decode_dcz2_with_limits(&payload, base, &exact).expect("exactly at limit"),
        body
    );

    let one_short = DecodeLimits::new(body.len() - 1, 27);
    assert!(matches!(
        decode_dcz2_with_limits(&payload, base, &one_short),
        Err(Error::OutputTooLarge { limit }) if limit == body.len() - 1
    ));
}

#[test]
fn go_reference_vector_decodes() {
    // Lengths catch accidental whitespace changes in the copied literals.
    assert_eq!(GO_DICT.len(), 209);
    assert_eq!(GO_BODY.len(), 291);

    let payload = decode_hex(GO_VECTOR_HEX);
    assert_eq!(payload.len(), 137);
    assert_eq!(&payload[..8], &DCZ2_MAGIC);
    assert_eq!(hex(&payload[8..DCZ2_HEADER_LEN]), GO_DICT_SHA256);
    assert_eq!(
        peek_dcz2_sha256(&payload).expect("peek"),
        DictSha::hash(GO_DICT.as_bytes())
    );

    let frame = &payload[DCZ2_HEADER_LEN..];
    assert_eq!(&frame[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
    let descriptor = frame[4];
    assert_eq!(descriptor & 0b11, 0, "Go vector must not write a dict ID");
    assert_eq!(
        (descriptor >> 2) & 1,
        1,
        "Go vector must carry a content checksum"
    );

    let got = decode_dcz2(&payload, GO_DICT.as_bytes()).expect("decode Go vector");
    assert_eq!(got, GO_BODY.as_bytes());
}

#[test]
fn rust_encoding_vector_decodes() {
    assert_eq!(RUST_VECTOR_BASE.len(), 176);
    assert_eq!(RUST_VECTOR_BODY.len(), 263);

    let payload = decode_hex(RUST_VECTOR_HEX);
    assert!(!payload.is_empty(), "regenerate the Rust vector");
    assert_eq!(&payload[..8], &DCZ2_MAGIC);
    assert_eq!(
        peek_dcz2_sha256(&payload).expect("peek"),
        DictSha::hash(RUST_VECTOR_BASE.as_bytes())
    );

    let frame = &payload[DCZ2_HEADER_LEN..];
    assert_eq!(&frame[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
    let descriptor = frame[4];
    assert_eq!(descriptor & 0b11, 0, "no dictionary ID");
    assert_eq!((descriptor >> 2) & 1, 1, "content checksum enabled");

    let got = decode_dcz2(&payload, RUST_VECTOR_BASE.as_bytes()).expect("decode Rust vector");
    assert_eq!(got, RUST_VECTOR_BODY.as_bytes());
}

#[test]
fn go_empty_body_vector_is_rejected() {
    // The Go v1/v2 reference implementation writes empty-body dcz2 frames
    // without a content checksum (`dcz2.go` uses `WithEncoderCRC(true)`, but
    // klauspost/compress only writes the checksum for non-empty input; the
    // resulting descriptor here is 0x20 = single-segment, checksum flag clear).
    // docs/wire-v3.md §7's compatibility note says v3 MUST NOT accept this form.
    assert_eq!(GO_EMPTY_DICT.len(), 131);

    let payload = decode_hex(GO_EMPTY_VECTOR_HEX);
    assert_eq!(payload.len(), 49);
    assert_eq!(&payload[..8], &DCZ2_MAGIC);
    assert_eq!(hex(&payload[8..DCZ2_HEADER_LEN]), GO_EMPTY_DICT_SHA256);
    assert_eq!(
        peek_dcz2_sha256(&payload).expect("peek"),
        DictSha::hash(GO_EMPTY_DICT.as_bytes())
    );

    let frame = &payload[DCZ2_HEADER_LEN..];
    assert_eq!(frame.len(), 9, "Go writes a header-only, 9-byte frame");
    assert_eq!(&frame[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
    assert_eq!(
        (frame[4] >> 2) & 1,
        0,
        "fixture must reproduce the Go missing-checksum shape"
    );

    match decode_dcz2(&payload, GO_EMPTY_DICT.as_bytes()) {
        Err(Error::BadZstdFrame { reason }) => {
            assert_eq!(reason, "zstd frame has no content checksum");
        }
        other => panic!("v3 must reject the Go empty-body form, got {other:?}"),
    }
}

#[test]
fn output_limit_default_boundary() {
    // The default 32 MiB cap, exercised at the exact boundary through
    // `decode_dcz2`, which applies `DecodeLimits::default()`.
    let base = b"dictionary for the default output limit boundary";
    let exact_body = sample(DecodeLimits::DEFAULT_MAX_OUTPUT_BYTES, 23);
    let payload = encode_dcz2(&exact_body, base, Level::Fast).expect("encode");
    assert_eq!(
        decode_dcz2(&payload, base).expect("exactly at the default limit"),
        exact_body
    );

    let mut one_more = exact_body;
    one_more.push(0x5a);
    let payload = encode_dcz2(&one_more, base, Level::Fast).expect("encode");
    match decode_dcz2(&payload, base) {
        Err(Error::OutputTooLarge { limit }) => {
            assert_eq!(limit, DecodeLimits::DEFAULT_MAX_OUTPUT_BYTES);
        }
        other => panic!("expected OutputTooLarge, got {other:?}"),
    }
}
