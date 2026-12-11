//! The delta round trip: the reason `r9842-server` exists.
//!
//! A client that sends body A, then sends body B compressed against A, must be
//! served without a `DELTA_MISS`. This is the behaviour `r9842-testserver`
//! cannot provide (it has no dictionary), and the reason every earlier Rust
//! benchmark measured a 0% delta hit rate.

mod common;

use bytes::Bytes;
use r9842_server::{Dictionary, ServerOptions};
use r9842_wire::{Feature, FrameType, RequestEncoding, RequestFlags};

use common::{Client, constant, pattern, start_fixture_with_dictionary};

fn dictionary_in(dir: &std::path::Path) -> std::sync::Arc<Dictionary> {
    std::sync::Arc::new(Dictionary::open(dir.to_path_buf(), 8 << 20).expect("dictionary"))
}

/// Bodies large enough to be dictionary-worthy (`MIN_DICT_BODY` is 4 KiB).
fn body_a() -> Vec<u8> {
    pattern(32 * 1024).to_vec()
}

fn body_b(base: &[u8]) -> Vec<u8> {
    // Same content with a small tail edit: highly delta-friendly, and the
    // dcz2 encoder still has to reference the base.
    let mut body = base.to_vec();
    body[0] = body[0].wrapping_add(1);
    body
}

#[tokio::test]
async fn a_second_body_compressed_against_the_first_is_served_without_a_miss() {
    let dir = tempfile::tempdir().expect("dict dir");
    let dictionary = dictionary_in(dir.path());
    let fixture = start_fixture_with_dictionary(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
        Some(std::sync::Arc::clone(&dictionary)),
    )
    .await;

    // 1) Body A goes out in full. The server retains it as a base.
    let base = body_a();
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;
    client
        .send_request(
            1,
            [0x21; 32],
            "/v1/chat",
            Bytes::from(base.clone()),
            RequestFlags::NONE,
        )
        .await;
    client.read_head().await;
    client.read_to_end().await;

    // The retain is a detached blocking task, so give it a moment to land
    // before the next request tries to resolve it. This is a test-only wait:
    // in production a racing miss is resolved by the full resend.
    for _ in 0..50 {
        if !dictionary.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !dictionary.is_empty(),
        "the server must have retained body A as a delta base"
    );

    // 2) Body B compressed against A must decode server-side and be forwarded.
    let delta_body = body_b(&base);
    client
        .send_delta_request(
            2,
            [0x22; 32],
            "/v1/chat",
            &delta_body,
            &base,
            RequestFlags::NONE,
        )
        .await;

    let (frame_type, head) = client.read_frame_type_and_head().await;
    assert_eq!(
        frame_type,
        FrameType::ResponseHead,
        "the server answered DELTA_MISS although the base was retained: \
         the dictionary path is not wired up"
    );
    assert_eq!(head.expect("a head").0, 200);

    let (chunks, total) = client.read_to_end().await;
    let assembled: Bytes = chunks
        .iter()
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(chunk);
            acc
        })
        .into();
    assert_eq!(assembled, Bytes::from_static(b"ok"));
    assert_eq!(total, 2);
}

#[tokio::test]
async fn a_delta_against_an_unknown_base_is_answered_with_delta_miss() {
    let dir = tempfile::tempdir().expect("dict dir");
    let dictionary = dictionary_in(dir.path());
    let fixture = start_fixture_with_dictionary(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
        Some(std::sync::Arc::clone(&dictionary)),
    )
    .await;

    // No prior request: the dictionary is empty, so the base cannot resolve.
    let base = body_a();
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;
    client
        .send_delta_request(
            1,
            [0x31; 32],
            "/v1/chat",
            &body_b(&base),
            &base,
            RequestFlags::NONE,
        )
        .await;

    assert_eq!(
        client.read_frame_type_and_head().await.0,
        FrameType::DeltaMiss,
        "an unresolvable base must be reported as DELTA_MISS, not an error"
    );
}

#[tokio::test]
async fn without_a_dictionary_every_delta_is_a_miss() {
    let fixture = start_fixture_with_dictionary(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
        None,
    )
    .await;

    let base = body_a();
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;
    client
        .send_delta_request(
            1,
            [0x41; 32],
            "/v1/chat",
            &body_b(&base),
            &base,
            RequestFlags::NONE,
        )
        .await;

    assert_eq!(
        client.read_frame_type_and_head().await.0,
        FrameType::DeltaMiss,
        "delta disabled by configuration must still answer DELTA_MISS cleanly"
    );
}

/// The server must retain the *decoded* plaintext, not the dcz2 payload.
///
/// If it stored the compressed bytes, a third request compressing against
/// body B would resolve a base whose SHA-256 does not match, and the decode
/// would fail.
#[tokio::test]
async fn a_delta_body_itself_becomes_a_base_for_the_next_request() {
    let dir = tempfile::tempdir().expect("dict dir");
    let dictionary = dictionary_in(dir.path());
    let fixture = start_fixture_with_dictionary(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
        Some(std::sync::Arc::clone(&dictionary)),
    )
    .await;

    let base = body_a();
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;

    // 1) A in full.
    client
        .send_request(
            1,
            [0x51; 32],
            "/v1/chat",
            Bytes::from(base.clone()),
            RequestFlags::NONE,
        )
        .await;
    client.read_head().await;
    client.read_to_end().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while dictionary.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 2) B as a delta against A.
    let delta_body = body_b(&base);
    client
        .send_delta_request(
            2,
            [0x52; 32],
            "/v1/chat",
            &delta_body,
            &base,
            RequestFlags::NONE,
        )
        .await;
    assert_eq!(
        client.read_frame_type_and_head().await.0,
        FrameType::ResponseHead
    );
    client.read_to_end().await;

    // 3) C as a delta against B. This only works if step 2 stored B's
    //    plaintext.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while dictionary.len() < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        dictionary.len() >= 2,
        "the delta body's plaintext must be retained as a new base \
         (the dictionary holds the compressed payload instead)"
    );

    let final_body = body_b(&delta_body);
    client
        .send_delta_request(
            3,
            [0x53; 32],
            "/v1/chat",
            &final_body,
            &delta_body,
            RequestFlags::NONE,
        )
        .await;
    assert_eq!(
        client.read_frame_type_and_head().await.0,
        FrameType::ResponseHead,
        "a delta against the previous delta's plaintext must resolve"
    );
}

/// Sanity: the client helper really produces a dcz2 frame.
#[test]
fn the_test_client_encodes_dcz2() {
    let base = body_a();
    let body = body_b(&base);
    let payload =
        r9842_codec::encode_dcz2(&body, &base, r9842_codec::Level::Default).expect("encode");
    let sha = r9842_codec::peek_dcz2_sha256(&payload).expect("header");
    assert_eq!(sha, r9842_codec::DictSha::hash(&base));
    let decoded = r9842_codec::decode_dcz2(&payload, &base).expect("decode");
    assert_eq!(decoded, body);
    // A delta of two near-identical 32 KiB bodies must be much smaller than
    // the body itself; otherwise this test would not exercise reuse.
    assert!(
        payload.len() < body.len() / 2,
        "delta payload {} is not meaningfully smaller than body {}",
        payload.len(),
        body.len()
    );
    let _ = RequestEncoding::Dcz2;
}
