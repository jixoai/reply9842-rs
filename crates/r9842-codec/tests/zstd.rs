#![cfg(feature = "zstd")]

//! Plain zstd tests.

use std::io::{Cursor, Read, Write};

use r9842_codec::{Error, Level, StreamDecoder, StreamEncoder, compress, decompress};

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
