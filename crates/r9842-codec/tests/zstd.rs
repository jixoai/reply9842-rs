#![cfg(feature = "zstd")]

//! Plain zstd tests.

use std::io::{Cursor, Read, Write};

use r9842_codec::{
    DecodeLimits, Error, Level, StreamDecoder, StreamEncoder, compress, decompress,
    decompress_with_limits,
};

#[test]
fn round_trip() {
    let body = b"plain zstd round trip: the quick brown fox jumps over the lazy dog. \
                 the quick brown fox jumps over the lazy dog."
        .repeat(64);
    let compressed = compress(&body, Level::Better).expect("compress");
    assert_eq!(&compressed[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
    let descriptor = compressed[4];
    assert_eq!(descriptor & 0b11, 0, "plain zstd must not use a dictionary");
    assert_eq!(
        (descriptor >> 2) & 1,
        1,
        "plain zstd must carry a content checksum"
    );

    let got = decompress(&compressed).expect("decompress");
    assert_eq!(got, body);
}

#[test]
fn round_trip_empty_body() {
    let compressed = compress(&[], Level::Default).expect("compress");
    assert!(!compressed.is_empty());
    assert_eq!(decompress(&compressed).expect("decompress"), b"");
}

#[test]
fn crc_corruption_is_rejected() {
    let mut compressed =
        compress(b"some payload for checksum verification", Level::Better).expect("compress");
    let last = compressed.len() - 1;
    compressed[last] ^= 0xff;

    let err = decompress(&compressed).expect_err("corrupt checksum must fail");
    assert!(
        matches!(err, Error::Io(_)),
        "expected zstd error, got {err:?}"
    );
}

#[test]
fn decompress_empty_input_is_rejected() {
    assert!(matches!(decompress(&[]), Err(Error::BadZstdFrame { .. })));
}

#[test]
fn decompress_truncated_stream_is_rejected() {
    let compressed = compress(b"a frame that will be truncated", Level::Better).expect("compress");
    let truncated = &compressed[..compressed.len() - 1];
    assert!(decompress(truncated).is_err());

    // Cutting inside the frame body (not just the checksum) must also fail.
    let body_cut = &compressed[..compressed.len() / 2];
    assert!(decompress(body_cut).is_err());
}

#[test]
fn output_limit_rejects_decompression_bomb() {
    let bomb = vec![0u8; 64 * 1024 * 1024];
    let compressed = compress(&bomb, Level::Fast).expect("compress");

    let limits = DecodeLimits::new(1024 * 1024, 27);
    match decompress_with_limits(&compressed, &limits) {
        Err(Error::OutputTooLarge { limit }) => assert_eq!(limit, 1024 * 1024),
        other => panic!("expected OutputTooLarge, got {other:?}"),
    }
}

#[test]
fn output_limit_boundary_is_exact() {
    let body = sample(64 * 1024, 5);
    let compressed = compress(&body, Level::Fast).expect("compress");

    let exact = DecodeLimits::new(body.len(), 27);
    assert_eq!(
        decompress_with_limits(&compressed, &exact).expect("exactly at limit"),
        body
    );

    let one_short = DecodeLimits::new(body.len() - 1, 27);
    assert!(matches!(
        decompress_with_limits(&compressed, &one_short),
        Err(Error::OutputTooLarge { limit }) if limit == body.len() - 1
    ));
}

#[test]
fn streaming_round_trip() {
    let mut encoder = StreamEncoder::new(Vec::new(), Level::Default).expect("encoder");
    encoder.write_all(b"first chunk; ").expect("write");
    encoder.flush().expect("flush");
    encoder.write_all(b"second chunk; ").expect("write");
    encoder.write_all(b"third chunk").expect("write");
    let compressed = encoder.finish().expect("finish");

    let mut decoder = StreamDecoder::new(Cursor::new(compressed)).expect("decoder");
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).expect("read");
    assert_eq!(decoded, b"first chunk; second chunk; third chunk");
}

#[test]
fn streaming_flush_is_immediately_decodable() {
    let mut encoder = StreamEncoder::new(Vec::new(), Level::Better).expect("encoder");
    encoder.write_all(b"first ").expect("write");
    encoder.flush().expect("flush");

    // Clone the bytes emitted by flush. The frame footer is not written yet,
    // so a decoder can only consume the flushed block, not the whole frame.
    let flushed = encoder.get_ref().clone();
    assert!(!flushed.is_empty());

    let mut early_decoder = StreamDecoder::new(Cursor::new(flushed)).expect("decoder");
    let mut early = [0u8; 6];
    early_decoder
        .read_exact(&mut early)
        .expect("flushed block must decode immediately");
    assert_eq!(&early, b"first ");

    encoder.write_all(b"second").expect("write");
    let compressed = encoder.finish().expect("finish");

    let mut decoder = StreamDecoder::new(Cursor::new(compressed)).expect("decoder");
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).expect("read");
    assert_eq!(decoded, b"first second");
}

#[test]
fn streaming_single_frame() {
    let a = compress(b"frame-a", Level::Default).expect("compress");
    let b = compress(b"frame-b", Level::Default).expect("compress");
    let mut concatenated = a;
    concatenated.extend_from_slice(&b);

    let mut decoder = StreamDecoder::new(Cursor::new(&concatenated))
        .expect("decoder")
        .single_frame();
    let mut first = Vec::new();
    decoder.read_to_end(&mut first).expect("read first frame");
    assert_eq!(first, b"frame-a");
}

#[test]
fn stream_decoder_window_log_can_be_selected() {
    let body = b"window limit selection".repeat(64);
    let compressed = compress(&body, Level::Default).expect("compress");

    let mut decoder =
        StreamDecoder::new_with_window_log_max(Cursor::new(compressed), 27).expect("decoder");
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).expect("read");
    assert_eq!(decoded, body);
}

#[test]
fn stream_decoder_rejects_oversized_window() {
    // The first frame header is parsed when the decoder is created, so the
    // oversized window surfaces here as a typed error (1006), not as an
    // opaque zstd I/O error on the first read.
    match StreamDecoder::new(Cursor::new(frame_with_512mib_window())) {
        Err(Error::WindowTooLarge {
            window_size,
            max_window_log,
        }) => {
            assert_eq!(window_size, 1 << 29);
            assert_eq!(max_window_log, 27);
        }
        Err(other) => panic!("expected WindowTooLarge, got {other:?}"),
        Ok(_) => panic!("expected WindowTooLarge, got a decoder"),
    }
}

#[test]
fn stream_decoder_rejects_bad_frame_magic() {
    let compressed = compress(b"frame with a corrupted magic", Level::Default).expect("compress");
    let mut corrupted = compressed;
    corrupted[0] ^= 0xff;

    match StreamDecoder::new(Cursor::new(corrupted)) {
        Err(Error::BadZstdFrame { reason }) => assert_eq!(reason, "bad zstd frame magic"),
        Err(other) => panic!("expected BadZstdFrame, got {other:?}"),
        Ok(_) => panic!("expected BadZstdFrame, got a decoder"),
    }
}

#[test]
fn stream_decoder_rejects_empty_input() {
    match StreamDecoder::new(Cursor::new(Vec::new())) {
        Err(Error::BadZstdFrame { reason }) => assert_eq!(reason, "empty zstd input"),
        Err(other) => panic!("expected BadZstdFrame, got {other:?}"),
        Ok(_) => panic!("expected BadZstdFrame, got a decoder"),
    }
}

#[test]
fn decompress_rejects_bad_frame_magic() {
    let compressed = compress(b"frame with a corrupted magic", Level::Default).expect("compress");
    let mut corrupted = compressed;
    corrupted[0] ^= 0xff;

    match decompress(&corrupted) {
        Err(Error::BadZstdFrame { reason }) => assert_eq!(reason, "bad zstd frame magic"),
        other => panic!("expected BadZstdFrame, got {other:?}"),
    }

    // Only the frame magic is checked; a data prefix that is not a zstd frame
    // at all is rejected the same way.
    match decompress(b"not a zstd frame at all") {
        Err(Error::BadZstdFrame { reason }) => assert_eq!(reason, "bad zstd frame magic"),
        other => panic!("expected BadZstdFrame, got {other:?}"),
    }
}

#[test]
fn decompress_rejects_oversized_window() {
    let err = decompress_with_limits(&frame_with_512mib_window(), &DecodeLimits::default())
        .expect_err("oversized window must fail");
    match err {
        Error::WindowTooLarge {
            window_size,
            max_window_log,
        } => {
            assert_eq!(window_size, 1 << 29);
            assert_eq!(max_window_log, 27);
        }
        other => panic!("expected WindowTooLarge, got {other:?}"),
    }
}

#[test]
fn decompress_allows_concatenated_frames() {
    // Plain zstd response chunks concatenate into one stream, so only the first
    // frame header is subject to the dcz2 invariants and the frame count is
    // never a reason to reject.
    let mut concatenated = compress(b"frame one", Level::Default).expect("compress");
    concatenated.extend_from_slice(&compress(b"frame two", Level::Default).expect("compress"));

    assert_eq!(
        decompress(&concatenated).expect("concatenated frames"),
        b"frame oneframe two"
    );
}

#[test]
fn decompress_allows_skippable_prefix() {
    // A skippable frame may legally precede the first standard frame. The
    // pre-parse must not turn that into a rejection.
    let mut stream = skippable_frame(b"skip");
    stream.extend_from_slice(&compress(b"payload", Level::Default).expect("compress"));
    assert_eq!(decompress(&stream).expect("skippable prefix"), b"payload");

    let mut decoder = StreamDecoder::new(Cursor::new(stream)).expect("decoder");
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).expect("read");
    assert_eq!(decoded, b"payload");
}

#[test]
fn decompress_default_output_limit_boundary() {
    // The default 32 MiB cap, exercised at the exact boundary through the
    // `decompress` entry point that applies `DecodeLimits::default()`.
    let exact_body = sample(DecodeLimits::DEFAULT_MAX_OUTPUT_BYTES, 17);
    let compressed = compress(&exact_body, Level::Fast).expect("compress");
    assert_eq!(
        decompress(&compressed).expect("exactly at the default limit"),
        exact_body
    );

    let mut one_more = exact_body;
    one_more.push(0x7f);
    let compressed = compress(&one_more, Level::Fast).expect("compress");
    match decompress(&compressed) {
        Err(Error::OutputTooLarge { limit }) => {
            assert_eq!(limit, DecodeLimits::DEFAULT_MAX_OUTPUT_BYTES);
        }
        other => panic!("expected OutputTooLarge, got {other:?}"),
    }
}

#[test]
fn finish_checked_accepts_complete_stream() {
    let compressed = compress(b"complete stream", Level::Default).expect("compress");
    let expected_len = compressed.len();

    let mut decoder = StreamDecoder::new(Cursor::new(compressed)).expect("decoder");
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).expect("read");
    assert_eq!(decoded, b"complete stream");

    let cursor = decoder.finish_checked().expect("complete stream");
    assert_eq!(cursor.position() as usize, expected_len);
}

#[test]
fn finish_checked_drains_remaining_output() {
    let compressed = compress(&b"drained".repeat(1024), Level::Default).expect("compress");
    let mut decoder = StreamDecoder::new(Cursor::new(compressed)).expect("decoder");

    let mut first = [0u8; 3];
    decoder.read_exact(&mut first).expect("read prefix");
    assert_eq!(&first, b"dra");

    decoder.finish_checked().expect("drain to EOF");
}

#[test]
fn finish_checked_rejects_truncated_stream() {
    let compressed =
        compress(b"this frame will lose its last byte", Level::Default).expect("compress");
    let truncated = &compressed[..compressed.len() - 1];

    let decoder = StreamDecoder::new(Cursor::new(truncated)).expect("decoder");
    match decoder.finish_checked() {
        Err(Error::Io(_)) => {}
        other => panic!("expected Io error, got {other:?}"),
    }
}

#[test]
fn finish_checked_rejects_zero_padding() {
    // Zero padding after a complete frame is not a decodable frame, so zstd
    // fails while finish_checked keeps reading. This pins the wording in
    // `finish_checked`'s documentation.
    let mut padded = compress(b"padded stream", Level::Default).expect("compress");
    padded.extend_from_slice(&[0u8; 8]);

    let decoder = StreamDecoder::new(Cursor::new(padded)).expect("decoder");
    match decoder.finish_checked() {
        Err(Error::Io(_)) => {}
        other => panic!("expected Io error, got {other:?}"),
    }
}

#[test]
fn finish_checked_decodes_second_frame_as_concatenation() {
    // A second valid frame is a concatenated stream, not an error.
    let mut concatenated = compress(b"first", Level::Default).expect("compress");
    concatenated.extend_from_slice(&compress(b"second", Level::Default).expect("compress"));
    let total = concatenated.len();

    let decoder = StreamDecoder::new(Cursor::new(concatenated)).expect("decoder");
    let cursor = decoder
        .finish_checked()
        .expect("both frames are valid zstd");
    assert_eq!(cursor.position() as usize, total, "both frames consumed");
}

/// Builds a complete zstd frame that declares a 512 MiB window.
///
/// A streaming encoder does not know the final size, so it writes a
/// `Window_Descriptor` instead of a single-segment frame. Byte 5 is that
/// descriptor: `0x98` => exponent 19 => `2^29` = 512 MiB.
fn frame_with_512mib_window() -> Vec<u8> {
    let mut encoder = StreamEncoder::new(Vec::new(), Level::Default).expect("encoder");
    encoder
        .write_all(b"data with a patched window")
        .expect("write");
    let mut frame = encoder.finish().expect("finish");
    assert_eq!(frame[4] & 0b0010_0000, 0, "expected a Window_Descriptor");
    frame[5] = 0x98;
    frame
}

/// Builds a skippable zstd frame carrying `payload`.
///
/// Skippable frames use magic `0x184D2A5_` (low nibble free) and a 4-byte
/// payload length, little endian.
fn skippable_frame(payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).expect("small skippable payload");
    let mut frame = vec![0x50, 0x2a, 0x4d, 0x18];
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn sample(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u64 * 31 + u64::from(salt)) % 251) as u8)
        .collect()
}
