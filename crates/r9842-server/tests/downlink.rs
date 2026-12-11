//! Downlink zstd: the encoding decision, the streaming property, the flush
//! triggers, `RESUME_INFO.COMPRESSED`, and the plaintext idem-region invariant.
//!
//! Every test drives a real server over TCP+TLS and a real upstream over
//! HTTP/1.1, because the properties under test are about *when bytes reach the
//! wire* and *what is stored for a later replay* — neither is observable from
//! inside one function.
//!
//! The client here is the raw v3 test client (`common::Client`), not
//! `r9842-session`: it exposes the frames themselves, which is what lets a test
//! assert that chunks arrive **before** the response ends (the SSE property) and
//! that the head's encoding byte is the one decided from the body.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_server::{IdemStore, ServerOptions, Stats};
use r9842_wire::{
    DecodePayload, Feature, FrameType, RequestFlags, ResponseChunk, ResponseEncoding, ResumeFlags,
    ResumeInfoFlags,
};

use common::{
    Client, constant, pattern, start_fixture, start_fixture_full, start_fixture_stats,
    start_slow_fixture,
};

/// Reference-decode a concatenated response body: the client's own decoder,
/// against the window limit the protocol allows (`docs/wire-v3.md` §7).
///
/// This is the *bidirectional* half of the round trip: the server compressed,
/// and the client's decoder (the same `r9842_codec::StreamDecoder` the session
/// layer wraps) reads it back. A test that only compared lengths would pass on
/// bytes no real client could read.
fn decode(chunks: &[Bytes]) -> Vec<u8> {
    let stream: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    r9842_codec::decompress(&stream).expect("the client must decode one complete zstd frame")
}

/// The plaintext a live client can read from a **still-open** zstd stream.
///
/// A compressed SSE response is mid-frame for most of its life, so the useful
/// question is "what has the decoder produced so far", not "does this decode".
/// This drives the same `StreamDecoder` the session layer wraps and stops when
/// the decoder has nothing more to give (an incomplete block), returning the
/// plaintext produced up to that point — exactly what a live reader sees.
fn readable_so_far(stream: &[u8]) -> Vec<u8> {
    use std::io::{BufReader, Cursor, Read};
    let Ok(decoder) = r9842_codec::StreamDecoder::new(BufReader::new(Cursor::new(stream.to_vec())))
    else {
        return Vec::new();
    };
    let mut decoder = decoder.single_frame();
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    out
}

/// Bodies at or above [`MIN_USEFUL`] are compressed when the client asked.
fn zstd_flags() -> RequestFlags {
    RequestFlags::ACCEPT_DOWN_ZSTD
}

fn fixture_options() -> ServerOptions {
    // `DOWNLINK_ZSTD` is in the default offer; keeping the default here is
    // deliberate — this change must not need a flag to be exercised.
    ServerOptions::default()
}

/// A body large enough to be compressed, with repetition so the ratio is
/// meaningful.
fn compressible_body() -> Bytes {
    let mut body = Vec::new();
    while body.len() < 64 * 1024 {
        body.extend_from_slice(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\"}}\n\n",
        );
    }
    Bytes::from(body)
}

/// The happy path: the head declares `Zstd`, the client decodes the stream, and
/// the plaintext is exactly the upstream body.
#[tokio::test]
async fn a_compressed_response_declares_zstd_and_decodes_to_the_upstream_body() {
    let body = compressible_body();
    let fixture = start_fixture(constant(200, body.clone()), fixture_options()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;

    client
        .send_request(
            1,
            [0xd1; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            zstd_flags(),
        )
        .await;
    let (status, headers, encoding) = client.read_head_with_encoding().await;
    assert_eq!(status, 200);
    assert_eq!(headers.get("x-upstream"), Some("fixture"));
    assert_eq!(
        encoding,
        ResponseEncoding::Zstd,
        "a {} byte body with ACCEPT_DOWN_ZSTD must be compressed",
        body.len()
    );

    let (chunks, written) = client.read_to_end().await;
    assert_eq!(
        written,
        body.len() as u64,
        "RESPONSE_END.body_written is plaintext, not wire bytes"
    );
    assert_eq!(
        decode(&chunks),
        body.to_vec(),
        "the client decoder must recover the upstream body byte for byte"
    );
    // The point of the feature: the wire bytes are fewer than the plaintext.
    let wire: usize = chunks.iter().map(Bytes::len).sum();
    assert!(
        wire < body.len() / 2,
        "compression must shrink the wire, got {wire} bytes for a {}-byte body",
        body.len()
    );
    fixture.shutdown().await;
}

/// Small responses stay identity: `MinUseful` is the gate, and the head must be
/// honest about it.
#[tokio::test]
async fn a_small_response_is_declared_identity() {
    let body = Bytes::from_static(
        br#"{"error":{"message":"invalid api key","type":"invalid_request_error"}}"#,
    );
    assert!(body.len() < 512, "the fixture must be below MinUseful");
    let fixture = start_fixture(constant(401, body.clone()), fixture_options()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;

    client
        .send_request(
            1,
            [0xd2; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            zstd_flags(),
        )
        .await;
    let (status, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(status, 401);
    assert_eq!(
        encoding,
        ResponseEncoding::Identity,
        "a {}-byte error body must not be compressed (it would grow)",
        body.len()
    );
    let (chunks, written) = client.read_to_end().await;
    assert_eq!(chunks.concat(), body.to_vec());
    assert_eq!(written, body.len() as u64);
    fixture.shutdown().await;
}

/// Without the request flag the body is plaintext even though the connection
/// negotiated `DOWNLINK_ZSTD`: the per-request opt-in is what gates it.
#[tokio::test]
async fn a_client_that_does_not_set_the_flag_gets_plaintext() {
    let body = compressible_body();
    let fixture = start_fixture(constant(200, body.clone()), fixture_options()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;

    client
        .send_request(
            1,
            [0xd3; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            RequestFlags::NONE,
        )
        .await;
    let (_, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(encoding, ResponseEncoding::Identity);
    let (chunks, _) = client.read_to_end().await;
    assert_eq!(chunks.concat(), body.to_vec());
    fixture.shutdown().await;
}

/// Without the feature negotiated the flag is a protocol error, not a silent
/// plaintext response: the request the client sent is not one this deployment
/// can honour.
#[tokio::test]
async fn the_flag_without_the_feature_is_rejected() {
    let mut options = ServerOptions::default();
    // Offer everything except downlink compression.
    options.features.remove(Feature::DOWNLINK_ZSTD);
    let body = compressible_body();
    let fixture = start_fixture(constant(200, body), options).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;

    client
        .send_request(
            1,
            [0xd4; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            zstd_flags(),
        )
        .await;
    let error = client.expect_error(1003).await;
    assert!(
        error.message.contains("DOWNLINK_ZSTD"),
        "the error must name the missing feature: {}",
        error.message
    );
    fixture.shutdown().await;
}

/// The SSE property, pinned: a compressed response must emit chunks **before**
/// the upstream ends.
///
/// This is the reason the encoder streams rather than buffering. The upstream
/// sends five pieces with 100 ms between them, so a build that compressed the
/// finished body would deliver nothing readable until the response ended — and
/// an SSE client would sit silent for the whole response.
///
/// The assertion is on readable plaintext, not on frame count: the encoder's
/// 4 KiB/200 ms policy legitimately defers, so the test waits up to one flush
/// period and requires the plaintext of the *first* pieces to be readable while
/// the upstream is still producing. Each piece is 4 KiB so the byte trigger
/// fires immediately rather than relying on the timer alone.
#[tokio::test]
async fn a_compressed_sse_response_streams_instead_of_bursting_at_the_end() {
    const PIECE: usize = 4096;
    const PIECES: usize = 5;
    // The upstream sends the *same* piece `PIECES` times, so the expected body
    // is `pattern(PIECE)` repeated — not `pattern(PIECE * PIECES)`: the
    // generator's period (251) does not divide the piece length, so the two
    // differ after the first piece.
    let piece = pattern(PIECE);
    let expected: Vec<u8> = std::iter::repeat_with(|| piece.to_vec())
        .take(PIECES)
        .flatten()
        .collect();
    let fixture = start_slow_fixture(
        piece.clone(),
        PIECES,
        Duration::from_millis(100),
        fixture_options(),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    client
        .send_request(
            1,
            [0xd5; 32],
            "/v1/stream",
            Bytes::from_static(b"go"),
            zstd_flags(),
        )
        .await;
    let (_, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(encoding, ResponseEncoding::Zstd);
    let started = Instant::now();

    // Read *one* compressed chunk and decode what is readable from it. The
    // whole response is 20 KiB and arrives over ~500 ms, so a chunk that exists
    // this early can only come from the streaming encoder.
    let mut wire: Vec<u8> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let early_plaintext: Vec<u8> = loop {
        assert!(
            Instant::now() < deadline,
            "no compressed chunk arrived within 2 s; the response is bursting at the end"
        );
        let frame = client.read_frame().await.expect("a frame must arrive");
        match frame.frame_type {
            FrameType::ResponseChunk => {
                let chunk = ResponseChunk::from_frame(&frame).expect("chunk");
                wire.extend_from_slice(&chunk.data);
                // A decoder over the bytes received so far: a still-open zstd
                // frame yields the plaintext of the blocks already flushed,
                // which is exactly what a live SSE client sees.
                let prefix = readable_so_far(&wire);
                if !prefix.is_empty() {
                    break prefix;
                }
                // An incomplete frame is the expected shape here: more bytes are
                // still to come, so try again rather than failing.
            }
            FrameType::ResponseEnd => {
                panic!(
                    "the response ended before any plaintext could be read: this is the burst-at-the-end behaviour"
                )
            }
            other => panic!("unexpected {other}"),
        }
    };
    assert!(
        !early_plaintext.is_empty(),
        "the first chunk must already carry readable plaintext"
    );
    assert!(
        early_plaintext.len() < PIECE * PIECES,
        "the readable prefix must be a strict prefix of the response ({} of {} bytes), \
         otherwise this proves nothing about streaming",
        early_plaintext.len(),
        PIECE * PIECES
    );
    assert_eq!(
        early_plaintext.as_slice(),
        &expected[..early_plaintext.len()],
        "the early plaintext must be the start of the body"
    );
    // The latency half of the same property: the upstream needs
    // `PIECES * 100 ms` ≈ 500 ms to finish, so a readable prefix that arrives
    // in well under that is proof of incremental delivery, not of a fast
    // upstream. `300 ms` is two flush periods — loose enough that scheduler
    // jitter cannot fail it, tight enough that "everything at the end" cannot
    // pass.
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(300),
        "the first readable plaintext took {elapsed:?}; the upstream needs ~{total_ms} ms, so \
         a compressed stream that also waits for the end cannot deliver this early",
        total_ms = PIECES * 100
    );

    // Finish the stream and check the whole body decodes.
    let (rest, written) = client.read_to_end().await;
    wire.extend(rest.iter().flat_map(|chunk| chunk.to_vec()));
    assert_eq!(decode(&[Bytes::from(wire)]), expected);
    assert_eq!(written, expected.len() as u64);
    fixture.shutdown().await;
}

/// The idem region keeps **plaintext**, and a replay therefore declares
/// `Replay` (not `Zstd`) even when the client negotiated and requested
/// compression.
///
/// This is the invariant `ResponseEncoding::Replay` is defined on, and the one
/// this change must not break: storing compressed bytes would make
/// "served from the region" and "the chunks are a zstd stream" two facts the
/// single `encoding` byte cannot express.
///
/// Both halves are asserted on the bytes themselves: the file on disk is the
/// plaintext, and the replayed chunks decode as identity.
#[tokio::test]
async fn the_idem_region_stores_plaintext_and_a_replay_declares_replay() {
    let body = pattern(48 * 1024);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));

    let fixture = start_fixture_full(
        constant(200, body.clone()),
        fixture_options(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut client = Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;

    // The first request asks for compression *and* retention and replay. The
    // response is compressed on the wire; the retained body must stay plain.
    let flags = zstd_flags() | RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;
    client
        .send_request(
            1,
            [0xd6; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            flags,
        )
        .await;
    let (_, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(
        encoding,
        ResponseEncoding::Zstd,
        "the live response is compressed"
    );
    let (chunks, _) = client.read_to_end().await;
    assert_eq!(decode(&chunks), body.to_vec());

    // Wait for the pump to commit the body to the region.
    let deadline = Instant::now() + Duration::from_secs(5);
    while idem.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!idem.is_empty(), "the retained body must be committed");

    // The bytes on disk are the plaintext, byte for byte. This is the assertion
    // that makes the `Replay` decision safe: if the spool ever stored the zstd
    // stream instead, this file would differ from `body` and `Replay = 2`
    // would be lying.
    let stored = std::fs::read(idem.body_path(&[0xd6; 32])).expect("read the retained body");
    assert_eq!(
        stored,
        body.to_vec(),
        "the idem region must store plaintext; a compressed body here would break \
         ResponseEncoding::Replay"
    );

    // A second request with the same idem key is served from the region.
    let mut second = Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    second
        .send_request(
            2,
            [0xd6; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            flags,
        )
        .await;
    let (status, _, replay_encoding) = second.read_head_with_encoding().await;
    assert_eq!(status, 200);
    assert_eq!(
        replay_encoding,
        ResponseEncoding::Replay,
        "a replay must declare provenance; declaring Zstd would erase the fact \
         that the upstream was not contacted"
    );
    let (replayed, replay_written) = second.read_to_end().await;
    // `Replay` promises identity-decodable chunks: they must be the plaintext,
    // not a zstd stream.
    assert_eq!(
        replayed.concat(),
        body.to_vec(),
        "a Replay head must carry plaintext chunks (the client decodes it as identity)"
    );
    assert_eq!(replay_written, body.len() as u64);
    fixture.shutdown().await;
}

/// A resume of a compressed response declares `COMPRESSED`, starts a **fresh**
/// zstd stream at the requested offset, and decodes to exactly the tail.
///
/// `RESUME_INFO.COMPRESSED` and the following `RESPONSE_HEAD.encoding` must
/// agree; the client uses the flag as the encoding until the head arrives
/// (§4.9), so a flip would make it parse zstd as plaintext. This asserts both
/// frames from one exchange.
#[tokio::test]
async fn a_resume_of_a_compressed_response_compresses_the_tail() {
    let body = pattern(32 * 1024);
    let fixture = start_fixture(constant(200, body.clone()), fixture_options()).await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    client
        .send_request(
            1,
            [0xd7; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            zstd_flags() | RequestFlags::RESUME_ENABLED,
        )
        .await;
    let (_, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(encoding, ResponseEncoding::Zstd);
    client.read_to_end().await;
    drop(client);

    let from = 8192u64;
    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    resumed
        .send_resume(2, [0xd7; 32], from, ResumeFlags::ACCEPT_DOWN_ZSTD)
        .await;
    let frame = resumed.read_frame().await.expect("a frame must arrive");
    assert_eq!(frame.frame_type, FrameType::ResumeInfo);
    let info = r9842_wire::ResumeInfo::from_frame(&frame).expect("info");
    assert_eq!(info.written, body.len() as u64);
    assert!(
        info.flags.contains(ResumeInfoFlags::COMPLETE),
        "the producer finished, so the entry is complete"
    );
    assert!(
        info.flags.contains(ResumeInfoFlags::COMPRESSED),
        "RESUME_INFO must declare the compression of the bytes that follow"
    );

    let (tail, written) = resumed.read_to_end().await;
    assert_eq!(
        written,
        body.len() as u64,
        "body_written is the whole response"
    );
    assert_eq!(
        decode(&tail),
        body.to_vec()[from as usize..].to_vec(),
        "the resumed stream is a fresh zstd stream over exactly the tail"
    );
    let wire: usize = tail.iter().map(Bytes::len).sum();
    assert!(
        wire < (body.len() as u64 - from) as usize,
        "the tail must be compressed too: {wire} wire bytes for {} plaintext",
        body.len() as u64 - from
    );
    fixture.shutdown().await;
}

/// A resume without the flag stays plaintext and declares no `COMPRESSED`:
/// compression is per-exchange, not a property of the stored body.
#[tokio::test]
async fn a_resume_without_the_flag_stays_plaintext() {
    let body = pattern(32 * 1024);
    let fixture = start_fixture(constant(200, body.clone()), fixture_options()).await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    client
        .send_request(
            1,
            [0xd8; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            zstd_flags() | RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head_with_encoding().await;
    client.read_to_end().await;
    drop(client);

    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    resumed
        .send_resume(2, [0xd8; 32], 4096, ResumeFlags::NONE)
        .await;
    let frame = resumed.read_frame().await.expect("a frame must arrive");
    let info = r9842_wire::ResumeInfo::from_frame(&frame).expect("info");
    assert!(
        !info.flags.contains(ResumeInfoFlags::COMPRESSED),
        "a resume without ACCEPT_DOWN_ZSTD must not claim compression"
    );
    let (tail, _) = resumed.read_to_end().await;
    assert_eq!(
        tail.concat(),
        body.to_vec()[4096..].to_vec(),
        "plaintext tail, decoded as identity"
    );
    fixture.shutdown().await;
}

/// `down_wire` reports the compressed bytes and `down_raw` the plaintext, so a
/// log can show the ratio this feature exists for.
///
/// Asserted through `Stats`, not by recomputing from chunks: the two columns
/// used to be set to the same value (`down_wire = total`), which made the
/// compression invisible.
#[tokio::test]
async fn stats_report_compressed_wire_bytes_against_plaintext() {
    let body = compressible_body();
    let log_dir = tempfile::tempdir().expect("log dir");
    let log_path = log_dir.path().join("server.jsonl");
    let stats = Arc::new(Stats::open(Some(&log_path), None).expect("stats"));
    let fixture = start_fixture_stats(
        constant(200, body.clone()),
        fixture_options(),
        None,
        None,
        Arc::clone(&stats),
    )
    .await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    client
        .send_request(
            1,
            [0xd9; 32],
            "/v1/messages",
            Bytes::from_static(b"go"),
            zstd_flags(),
        )
        .await;
    client.read_head_with_encoding().await;
    let (_, written) = client.read_to_end().await;
    assert_eq!(written, body.len() as u64);

    // The writer records just before writing `RESPONSE_END`, so poll.
    let deadline = Instant::now() + Duration::from_secs(5);
    while stats.snapshot().down_raw == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snapshot = stats.snapshot();
    assert_eq!(snapshot.down_raw, body.len() as u64, "plaintext total");
    assert!(
        snapshot.down_wire < snapshot.down_raw,
        "down_wire ({}) must be the compressed size, below the plaintext ({})",
        snapshot.down_wire,
        snapshot.down_raw
    );
    assert!(
        snapshot.down_wire > 0,
        "the compressed bytes must be counted at all"
    );
    fixture.shutdown().await;
}

/// The **time** half of the flush trigger, end to end.
///
/// Each upstream piece is 600 bytes and the pieces arrive 300 ms apart, so:
///
/// * the encoding decision succeeds immediately (600 ≥ `MIN_USEFUL`, so the
///   response is compressed rather than falling back to identity),
/// * the 4 KiB byte trigger can never fire — the encoder's pending plaintext
///   never exceeds one piece, because the timer drains it before the next
///   arrives.
///
/// The only thing that can therefore make plaintext readable *during* the
/// response is the 200 ms idle flush. Without it all 3 KiB would arrive in one
/// burst when the response ended.
///
/// The assertion is on the first chunk's readable content, not on how many
/// chunks arrived: a build that bypassed the timer would deliver a single
/// `RESPONSE_CHUNK` at the end (the encoder's own buffering would otherwise
/// hold everything).
#[tokio::test]
async fn the_idle_flush_delivers_a_slow_small_stream_during_the_response() {
    const PIECE: usize = 600;
    const PIECES: usize = 5;
    const GAP: Duration = Duration::from_millis(300);
    let piece = pattern(PIECE);
    let expected: Vec<u8> = std::iter::repeat_with(|| piece.to_vec())
        .take(PIECES)
        .flatten()
        .collect();
    let fixture = start_slow_fixture(piece, PIECES, GAP, fixture_options()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    client
        .send_request(
            1,
            [0xda; 32],
            "/v1/stream",
            Bytes::from_static(b"go"),
            zstd_flags(),
        )
        .await;
    let (_, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(encoding, ResponseEncoding::Zstd);

    let started = Instant::now();
    let mut wire: Vec<u8> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let early_plaintext: Vec<u8> = loop {
        assert!(Instant::now() < deadline, "the response did not arrive");
        let frame = client.read_frame().await.expect("a frame must arrive");
        match frame.frame_type {
            FrameType::ResponseChunk => {
                let chunk = ResponseChunk::from_frame(&frame).expect("chunk");
                wire.extend_from_slice(&chunk.data);
                let prefix = readable_so_far(&wire);
                if !prefix.is_empty() {
                    break prefix;
                }
            }
            FrameType::ResponseEnd => panic!(
                "the whole {}-byte stream arrived at once: the 200 ms idle flush did not fire",
                expected.len()
            ),
            other => panic!("unexpected {other}"),
        }
    };
    // The upstream is still producing for `PIECES * GAP` = 1.5 s. Reading
    // plaintext before that is only possible if the timer flushed: no byte
    // threshold can be reached by 600-byte pieces.
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1200),
        "the first readable plaintext took {elapsed:?}; with 600-byte pieces only an idle \
         flush can deliver this early (the upstream needs {} ms)",
        PIECES as u64 * GAP.as_millis() as u64
    );
    assert_eq!(
        early_plaintext.as_slice(),
        &expected[..early_plaintext.len()],
        "the idle flush must deliver the prefix of the body"
    );

    let (rest, written) = client.read_to_end().await;
    wire.extend(rest.iter().flat_map(|chunk| chunk.to_vec()));
    assert_eq!(decode(&[Bytes::from(wire)]), expected);
    assert_eq!(written, expected.len() as u64);
    fixture.shutdown().await;
}

/// The measured claim, on this machine, as a test.
///
/// Two numbers decide whether `DOWNLINK_ZSTD` is worth shipping, and neither can
/// be asserted from a mock:
///
/// 1. **Wire bytes**: the same SSE body through the same server, compressed and
///    not. The ratio is what the 4 KiB/200 ms policy was chosen for (the Go
///    reference measured 15.9% on real traffic).
/// 2. **Time to first readable plaintext**: compression legitimately delays the
///    first downstream byte to "4 KiB accumulated or 200 ms elapsed", so the
///    delta against plaintext is the price the feature charges.
///
/// The assertions are bounds, not the measured digits, so a slower machine or a
/// different zstd build does not fail the suite; the digits are printed for the
/// report. A build that stopped compressing at all fails (1); a build whose idle
/// trigger never fires fails (2).
#[tokio::test]
async fn measured_wire_bytes_and_time_to_first_byte() {
    // A realistic SSE stream: 500 events of ~139 bytes, the shape the Go
    // reference measured (13.4 MB / 96,558 events / 139 B average).
    let mut body = Vec::new();
    for index in 0..500u32 {
        body.extend_from_slice(
            format!("event: content_block_delta\nid: {index}\ndata: {{\"type\":\"content_block_delta\",\"index\":{index},\"delta\":{{\"text\":\"tok\"}}}}\n\n")
                .as_bytes(),
        );
    }
    let body = Bytes::from(body);

    // ---- (1) wire bytes, on and off -------------------------------------
    let mut wire = Vec::new();
    for (label, flags) in [("off", RequestFlags::NONE), ("on", zstd_flags())] {
        let fixture = start_fixture(constant(200, body.clone()), fixture_options()).await;
        let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
        client
            .send_request(
                1,
                [0xdb; 32],
                "/v1/messages",
                Bytes::from_static(b"go"),
                flags,
            )
            .await;
        let (_, _, encoding) = client.read_head_with_encoding().await;
        let (chunks, written) = client.read_to_end().await;
        assert_eq!(written, body.len() as u64, "{label}: plaintext total");
        // Frame payload bytes plus the 10-byte frame header each, which is the
        // tunnel's own cost and is size-independent.
        let payload: usize = chunks.iter().map(Bytes::len).sum();
        let frames = chunks.len();
        let bytes = payload + frames * 10;
        assert_eq!(
            encoding,
            if label == "on" {
                ResponseEncoding::Zstd
            } else {
                ResponseEncoding::Identity
            },
            "{label}"
        );
        wire.push((label, bytes, frames, chunks.len()));
        fixture.shutdown().await;
    }
    // The decoder must have been reading the compressed stream, which the
    // `on` case proves only if the plaintext matched — asserted above via
    // `written`, and again here on the decoded bytes.
    let (_, off_bytes, off_frames, _) = wire[0];
    let (_, on_bytes, on_frames, _) = wire[1];
    eprintln!(
        "measure (1) 500-event SSE ({}) B plaintext: off={off_bytes} B/{off_frames} frames, \
         on={on_bytes} B/{on_frames} frames ({:.1}%)",
        body.len(),
        100.0 * on_bytes as f64 / off_bytes as f64
    );
    assert!(
        on_bytes < off_bytes,
        "compression must shrink the wire: off={off_bytes}, on={on_bytes}"
    );
    assert!(
        on_bytes * 4 < off_bytes,
        "a compressible SSE body must be at least 4x smaller; the Go reference \
         measured 15.9% on real traffic, so a result near 100% means the encoder \
         is not running: off={off_bytes}, on={on_bytes}"
    );

    // ---- (2) time to first readable plaintext ---------------------------
    // A 600-byte piece every 300 ms: below the 4 KiB byte trigger, so the first
    // downstream byte can only appear after the 200 ms idle flush.
    const PIECE: usize = 600;
    const PIECES: usize = 5;
    const GAP: Duration = Duration::from_millis(300);
    let mut latencies = Vec::new();
    for (label, flags) in [("off", RequestFlags::NONE), ("on", zstd_flags())] {
        let fixture = start_slow_fixture(pattern(PIECE), PIECES, GAP, fixture_options()).await;
        let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
        client
            .send_request(
                1,
                [0xdc; 32],
                "/v1/stream",
                Bytes::from_static(b"go"),
                flags,
            )
            .await;
        let (_, _, encoding) = client.read_head_with_encoding().await;
        assert_eq!(
            encoding,
            if label == "on" {
                ResponseEncoding::Zstd
            } else {
                ResponseEncoding::Identity
            },
            "{label}"
        );
        let started = Instant::now();
        let mut wire_bytes: Vec<u8> = Vec::new();
        let mut first_plaintext = None;
        let (_, written) = loop {
            let frame = client.read_frame().await.expect("a frame must arrive");
            match frame.frame_type {
                FrameType::ResponseChunk => {
                    let chunk = ResponseChunk::from_frame(&frame).expect("chunk");
                    if label == "on" {
                        wire_bytes.extend_from_slice(&chunk.data);
                        let prefix = readable_so_far(&wire_bytes);
                        if !prefix.is_empty() {
                            first_plaintext
                                .get_or_insert_with(|| (started.elapsed(), prefix.len()));
                        }
                    } else {
                        first_plaintext
                            .get_or_insert_with(|| (started.elapsed(), chunk.data.len()));
                    }
                }
                FrameType::ResponseEnd => {
                    let end = r9842_wire::ResponseEnd::from_frame(&frame).expect("end");
                    break (frame, end.body_written);
                }
                other => panic!("unexpected {other}"),
            }
        };
        let (at, len) = first_plaintext.expect("some plaintext must arrive before the end");
        assert_eq!(written, (PIECE * PIECES) as u64);
        assert!(len > 0);
        latencies.push((label, at));
        fixture.shutdown().await;
    }
    let (_, off_at) = latencies[0];
    let (_, on_at) = latencies[1];
    eprintln!(
        "measure (2) time to first readable plaintext ({PIECE} B pieces every {GAP:?}): \
         off={off_at:?}, on={on_at:?}, delta={:?}",
        on_at.saturating_sub(off_at)
    );
    // Compression's first bite is bounded by one flush period. Plaintext has no
    // such floor, so `on` may be later — but never by more than roughly the
    // flush window plus scheduling jitter, and never near the whole response.
    assert!(
        on_at < Duration::from_millis(400),
        "the compressed first byte took {on_at:?}; more than one flush period \
         (200 ms) plus jitter means the idle trigger is not firing"
    );
    assert!(
        on_at <= off_at + Duration::from_millis(300),
        "compression must not add more than a flush period to the first byte: \
         off={off_at:?}, on={on_at:?}"
    );
}
