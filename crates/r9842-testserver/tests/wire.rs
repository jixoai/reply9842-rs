//! End-to-end wire v3 behaviour of the test server.

mod common;

use bytes::Bytes;
use r9842_testserver::ServerOptions;
use r9842_wire::{
    DEFAULT_MAX_FRAME, DecodePayload, DeltaMiss, Feature, Frame, FrameType, Headers, Hello,
    PROTOCOL_VERSION, Ping, Pong, Request, RequestEncoding, RequestFlags, ResponseFlags,
    ResponseHead, Resume, ResumeInfo, ResumeInfoFlags,
};

use common::{Client, constant, pattern, start_fixture};

#[tokio::test]
async fn identity_request_streams_head_chunks_and_end() {
    let body = pattern(64 * 1024);
    let fixture = start_fixture(constant(200, body.clone()), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    let (status, headers) = async {
        client
            .send_request(
                1,
                [0x11; 32],
                "/echo?x=1",
                Bytes::from_static(b"hello"),
                RequestFlags::NONE,
            )
            .await;
        client.read_head().await
    }
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers.get("x-upstream"), Some("fixture"));
    // Framing headers belong to this hop and must not be forwarded.
    assert_eq!(headers.get("content-length"), None);
    assert_eq!(headers.get("transfer-encoding"), None);

    let (chunks, total) = client.read_to_end().await;
    let assembled: Bytes = chunks
        .iter()
        .fold(Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(chunk);
            acc
        })
        .into();
    assert_eq!(assembled, body, "every byte must arrive unchanged");
    assert_eq!(
        total,
        body.len() as u64,
        "body_written must count plaintext"
    );
    assert!(
        chunks.len() > 1,
        "a 64 KiB body must arrive in several chunks, got {}",
        chunks.len()
    );

    fixture.shutdown().await;
    common::assert_no_leaked_tasks(1).await;
}

#[tokio::test]
async fn hello_ack_advertises_the_configured_features_and_limits() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::AI_SSE).await;
    let frame = client.read_frame().await;
    assert!(frame.is_err(), "HELLO_ACK was already consumed by connect");

    // Read the ack through a fresh connection so the payload is observable.
    let mut raw = Client::connect_raw(fixture.addr, &fixture.cert).await;
    let hello = Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "features-test".to_owned(),
        features: Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
        max_frame: DEFAULT_MAX_FRAME,
        auth_token: Bytes::new(),
    };
    raw.write_payload(&hello).await;
    let frame = raw.read_frame().await.expect("HELLO_ACK must arrive");
    let ack = r9842_wire::HelloAck::from_frame(&frame).expect("HELLO_ACK must decode");
    assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
    // The intersection drops IDEMPOTENT_REPLAY, which the server does not offer.
    assert_eq!(ack.features, Feature::AI_SSE);
    assert_eq!(ack.max_frame, DEFAULT_MAX_FRAME);
    assert_eq!(ack.max_request_bytes, 32 * 1024 * 1024);
    assert_eq!(ack.resume_ttl_secs, 600);
    assert_eq!(ack.auth_mode, r9842_wire::AuthMode::Anonymous);
    assert_eq!(ack.server, r9842_testserver::DEFAULT_SERVER_NAME);

    fixture.shutdown().await;
}

#[tokio::test]
async fn resume_after_disconnect_delivers_only_the_remaining_bytes() {
    let body = pattern(256 * 1024);
    // A small retained buffer is enough: the fixture body is written whole.
    let options = ServerOptions {
        features: Feature::RESUME,
        ..ServerOptions::default()
    };
    let fixture = start_fixture(constant(200, body.clone()), options).await;
    let idem_key = [0x22; 32];

    // First connection: read the head and part of the body, then vanish.
    let mut first = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    first
        .send_request(
            1,
            idem_key,
            "/stream",
            Bytes::new(),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    let (status, _headers) = first.read_head().await;
    assert_eq!(status, 200);

    let mut received = Vec::new();
    while received.len() < 32 * 1024 {
        let frame = first.read_frame().await.expect("a chunk must arrive");
        assert_eq!(frame.frame_type, FrameType::ResponseChunk);
        let chunk = r9842_wire::ResponseChunk::from_frame(&frame).expect("chunk must decode");
        received.extend_from_slice(&chunk.data);
    }
    let read_len = received.len() as u64;
    drop(first);

    // Second connection: resume from exactly the bytes already delivered.
    let mut second = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    let resume = Resume {
        request_id: 2,
        idem_key,
        from: read_len,
        event_id: String::new(),
        flags: r9842_wire::ResumeFlags::NONE,
    };
    second.write_payload(&resume).await;
    let frame = second.read_frame().await.expect("RESUME_INFO must arrive");
    assert_eq!(frame.frame_type, FrameType::ResumeInfo);
    let info = ResumeInfo::from_frame(&frame).expect("RESUME_INFO must decode");
    assert_eq!(info.request_id, 2);
    assert_eq!(info.status, 200);
    assert!(
        info.written >= read_len,
        "the retained prefix must cover `from`"
    );

    let (chunks, total) = second.read_to_end().await;
    let resumed: Vec<u8> = chunks
        .iter()
        .flat_map(|chunk| chunk.as_ref().to_vec())
        .collect();

    // No duplication and no gap: `received + resumed` must be exactly the body.
    let mut all = received;
    all.extend_from_slice(&resumed);
    assert_eq!(
        Bytes::from(all),
        body,
        "the concatenation must be the body with no duplicated bytes"
    );
    assert_eq!(
        total,
        body.len() as u64,
        "body_written counts the whole body"
    );
    assert_eq!(
        resumed.len(),
        body.len() - read_len as usize,
        "the resumed stream must start at `from`"
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn resume_of_an_unknown_key_is_a_delta_miss() {
    let fixture = start_fixture(constant(200, pattern(1024)), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;

    let resume = Resume {
        request_id: 5,
        idem_key: [0x33; 32],
        from: 0,
        event_id: String::new(),
        flags: r9842_wire::ResumeFlags::NONE,
    };
    client.write_payload(&resume).await;
    let frame = client.read_frame().await.expect("DELTA_MISS must arrive");
    assert_eq!(frame.frame_type, FrameType::DeltaMiss);
    let miss = DeltaMiss::from_frame(&frame).expect("DELTA_MISS must decode");
    assert_eq!(miss.request_id, 5);

    // The connection stays usable after a conditional miss.
    client
        .send_request(6, [0x34; 32], "/ok", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 200);

    fixture.shutdown().await;
}

#[tokio::test]
async fn dcz2_requests_answer_delta_miss_without_an_upstream_call() {
    // The upstream would fail loudly if it were contacted.
    let fixture = start_fixture(
        constant(500, Bytes::from_static(b"must not happen")),
        ServerOptions::default(),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;

    let request = Request {
        request_id: 9,
        idem_key: [0x44; 32],
        result_id: *blake3::hash(b"delta body").as_bytes(),
        base_id: [0x55; 32],
        flags: RequestFlags::NONE,
        encoding: RequestEncoding::Dcz2,
        method: "POST".to_owned(),
        path: "/delta".to_owned(),
        headers: Headers::new(),
        body: Bytes::from_static(b"not really dcz2"),
    };
    client.write_payload(&request).await;

    let frame = client.read_frame().await.expect("DELTA_MISS must arrive");
    assert_eq!(frame.frame_type, FrameType::DeltaMiss);
    let miss = DeltaMiss::from_frame(&frame).expect("DELTA_MISS must decode");
    assert_eq!(miss.request_id, 9);

    fixture.shutdown().await;
}

#[tokio::test]
async fn bad_hello_version_is_a_fatal_error() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;

    // `Hello` refuses to encode version 2, so the payload is built by hand:
    // u16 version, str16 client, u32 features, u32 max_frame, blob16 token.
    let mut payload = Vec::new();
    payload.extend_from_slice(&2u16.to_be_bytes());
    payload.extend_from_slice(&5u16.to_be_bytes());
    payload.extend_from_slice(b"hello");
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&DEFAULT_MAX_FRAME.to_be_bytes());
    payload.extend_from_slice(&0u16.to_be_bytes());
    let frame = Frame::new(FrameType::Hello, payload);

    let mut client = Client::connect_raw(fixture.addr, &fixture.cert).await;
    client.write_frame(&frame).await;
    let error = client.expect_error(1002).await;
    assert_eq!(error.request_id, 0, "a handshake error is connection-level");
    client.expect_closed().await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn unknown_frame_type_closes_the_connection_with_bad_frame() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // Frame type 14 is outside 1..=13.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RF98");
    bytes.push(3);
    bytes.push(14);
    bytes.extend_from_slice(&0u32.to_be_bytes());
    client.raw_write(&bytes).await;

    let error = client.expect_error(1001).await;
    assert_eq!(error.request_id, 0);
    client.expect_closed().await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn wrong_direction_frame_closes_the_connection_with_bad_frame() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // A client may never send RESPONSE_HEAD.
    let head = ResponseHead {
        request_id: 1,
        status: 200,
        flags: ResponseFlags::NONE,
        encoding: r9842_wire::ResponseEncoding::Identity,
        body_len: -1,
        headers: Headers::new(),
    };
    client.write_payload(&head).await;

    let error = client.expect_error(1001).await;
    assert_eq!(error.request_id, 0, "a direction error is connection-level");
    client.expect_closed().await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn ping_is_answered_with_pong() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    let ping = Ping {
        nonce: 0xfeed_face_dead_beef,
    };
    client.write_payload(&ping).await;
    let frame = client.read_frame().await.expect("PONG must arrive");
    assert_eq!(frame.frame_type, FrameType::Pong);
    let pong = Pong::from_frame(&frame).expect("PONG must decode");
    assert_eq!(pong.nonce, ping.nonce);

    fixture.shutdown().await;
}

#[tokio::test]
async fn request_body_is_forwarded_and_result_id_may_be_arbitrary() {
    // The server checks the structure but does not verify `result_id`.
    let fixture = start_fixture(
        |method, path, headers| {
            let mut summary = format!("{method} {path}");
            if let Some(host) = headers.get("host") {
                summary.push_str(&format!(" host={host}"));
            }
            (200, Bytes::from(summary))
        },
        ServerOptions::default(),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(
            1,
            [0x66; 32],
            "/describe?q=1",
            Bytes::from_static(b"payload"),
            RequestFlags::NONE,
        )
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 200);
    let (chunks, total) = client.read_to_end().await;
    let text: String = chunks
        .iter()
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect();
    let upstream = fixture.upstream.addr;
    assert!(text.starts_with("POST /describe?q=1"), "got {text:?}");
    assert!(
        text.contains(&format!("host={upstream}")),
        "the server must set Host to the upstream authority, got {text:?}"
    );
    assert_eq!(total, text.len() as u64);

    fixture.shutdown().await;
}

#[tokio::test]
async fn oversized_request_frames_are_rejected_by_the_frame_limit() {
    // A 1 KiB frame limit makes a large REQUEST impossible to deliver.
    let options = ServerOptions {
        max_frame: 1024,
        ..ServerOptions::default()
    };
    let fixture = start_fixture(constant(200, pattern(8 * 1024)), options).await;

    // The client must advertise a large max_frame, since the server limit is
    // what the frame header is checked against.
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(1, [0x77; 32], "/big", pattern(4096), RequestFlags::NONE)
        .await;
    let error = client.expect_error(1006).await;
    client.expect_closed().await;
    assert!(
        !error.message.is_empty(),
        "the error must carry a diagnostic"
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn resume_info_reports_complete_for_a_finished_retained_response() {
    let body = pattern(16 * 1024);
    let options = ServerOptions {
        features: Feature::RESUME,
        ..ServerOptions::default()
    };
    let fixture = start_fixture(constant(200, body.clone()), options).await;
    let idem_key = [0x88; 32];

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            idem_key,
            "/complete",
            Bytes::new(),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    let (status, _) = client.read_head().await;
    assert_eq!(status, 200);
    let (chunks, total) = client.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|c| c.as_ref().to_vec()).collect();
    assert_eq!(Bytes::from(assembled.clone()), body);
    assert_eq!(total, body.len() as u64);

    // The retained response is complete; a resume from its end receives
    // RESUME_INFO with COMPLETE and no chunks.
    let resume = Resume {
        request_id: 2,
        idem_key,
        from: total,
        event_id: String::new(),
        flags: r9842_wire::ResumeFlags::NONE,
    };
    client.write_payload(&resume).await;
    let frame = client.read_frame().await.expect("RESUME_INFO must arrive");
    assert_eq!(frame.frame_type, FrameType::ResumeInfo);
    let info = ResumeInfo::from_frame(&frame).expect("RESUME_INFO must decode");
    assert_eq!(info.status, 200);
    assert_eq!(info.written, total);
    assert!(
        info.flags.contains(ResumeInfoFlags::COMPLETE),
        "a finished retained response must be COMPLETE"
    );

    let (chunks, end) = client.read_to_end().await;
    assert!(chunks.is_empty(), "a completed resume sends no chunks");
    assert_eq!(end, total);

    fixture.shutdown().await;
}

#[tokio::test]
async fn cancel_aborts_the_upstream_and_drops_the_retention() {
    // A slow upstream keeps the response mid-stream so CANCEL arrives while it
    // is still being written, which is the case the spec describes.
    let options = ServerOptions::default();
    let fixture = common::start_slow_fixture(
        pattern(1024),
        64,
        std::time::Duration::from_millis(20),
        options,
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    let idem_key = [0x99; 32];

    client
        .send_request(
            1,
            idem_key,
            "/cancel-me",
            Bytes::new(),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    let (status, _) = client.read_head().await;
    assert_eq!(status, 200);

    // Wait until at least one chunk has arrived, then cancel mid-stream.
    let frame = client
        .read_frame()
        .await
        .expect("a first chunk must arrive");
    assert_eq!(frame.frame_type, FrameType::ResponseChunk);

    let cancel = r9842_wire::Cancel {
        request_id: 1,
        keep_upstream: false,
    };
    client.write_payload(&cancel).await;

    // Give the server a moment to process the CANCEL before asking to resume.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // The retention is abandoned, so a RESUME for the cancelled key answers
    // DELTA_MISS. Chunks written before the cancel may arrive first.
    let mut resume_client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    let resume = Resume {
        request_id: 2,
        idem_key,
        from: 0,
        event_id: String::new(),
        flags: r9842_wire::ResumeFlags::NONE,
    };
    resume_client.write_payload(&resume).await;

    let mut saw_miss = false;
    for _ in 0..100 {
        let frame = match resume_client.read_frame().await {
            Ok(frame) => frame,
            Err(_) => break,
        };
        match frame.frame_type {
            FrameType::ResponseChunk => continue,
            FrameType::ResponseEnd => {
                panic!("a cancelled stream must not be replayable end-to-end")
            }
            FrameType::DeltaMiss => {
                let miss = DeltaMiss::from_frame(&frame).expect("DELTA_MISS must decode");
                assert_eq!(miss.request_id, 2);
                saw_miss = true;
                break;
            }
            other => panic!("unexpected {other} after CANCEL"),
        }
    }
    assert!(saw_miss, "CANCEL must drop the retained response");

    fixture.shutdown().await;
}

#[tokio::test]
async fn chunks_are_flushed_while_the_upstream_is_still_writing() {
    // The upstream emits 32 pieces 25 ms apart (~800 ms total). If the server
    // buffered the whole body, the first chunk could not arrive before the
    // upstream finished; assert it arrives well before that.
    let fixture = common::start_slow_fixture(
        pattern(256),
        32,
        std::time::Duration::from_millis(25),
        ServerOptions::default(),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    let started = tokio::time::Instant::now();
    client
        .send_request(1, [0x0b; 32], "/slow", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _) = client.read_head().await;
    assert_eq!(status, 200);

    let frame = client
        .read_frame()
        .await
        .expect("the first chunk must arrive");
    assert_eq!(frame.frame_type, FrameType::ResponseChunk);
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(400),
        "the first chunk took {elapsed:?}; a buffered server would take ~800 ms"
    );

    // Drain the rest so the connection ends cleanly.
    let (rest, total) = client.read_to_end().await;
    let len = 256 + rest.iter().map(Bytes::len).sum::<usize>();
    assert_eq!(total, len as u64);

    fixture.shutdown().await;
}
