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
    let mut decoder = StreamDecoder::new(Cursor::new(frame_with_512mib_window())).expect("decoder");
    let mut decoded = Vec::new();
    assert!(decoder.read_to_end(&mut decoded).is_err());
}

#[test]
fn decompress_rejects_oversized_window() {
    let err = decompress_with_limits(&frame_with_512mib_window(), &DecodeLimits::default())
        .expect_err("oversized window must fail");
    assert!(
        matches!(err, Error::Io(_)),
        "expected zstd window error, got {err:?}"
    );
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

fn sample(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u64 * 31 + u64::from(salt)) % 251) as u8)
        .collect()
}
