//! Resume and control-frame tests: RESUME_INFO paths, DELTA_MISS, CANCEL,
//! PING/PONG and SSE event-id tracking.

mod common;

use std::time::Duration;

use common::{FakeServer, split_chunks, zstd_compress};

use r9842_session::{
    Feature, RequestEncoding, RequestFlags, RequestSpec, ResumeSpec, Session, SessionConfig,
    SessionError,
};
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DecodePayload, FrameType, Header, Headers, ResponseEncoding,
    ResumeFlags,
};

use tokio::net::TcpStream;

const REQ_ID: u64 = 7;

fn cfg(features: Feature) -> SessionConfig {
    SessionConfig {
        auth_token: None,
        features,
        max_frame: DEFAULT_MAX_FRAME,
        client_name: "test-client/0.0".to_owned(),
        head_timeout: Duration::from_secs(5),
        ..SessionConfig::default()
    }
}

fn resume_spec(id: u64, from: u64, event_id: &str) -> ResumeSpec {
    ResumeSpec {
        request_id: id,
        idem_key: [0x11; 32],
        from,
        event_id: event_id.to_owned(),
        flags: ResumeFlags::NONE,
    }
}

async fn handshake(addr: std::net::SocketAddr, features: Feature) -> Session<TcpStream> {
    let stream = TcpStream::connect(addr).await.expect("connect");
    Session::handshake(stream, cfg(features))
        .await
        .expect("handshake")
}

#[tokio::test]
async fn resume_with_known_status_streams_remaining_chunks() {
    let tail = b"third event";
    let server = FakeServer::start(move |mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let resume = conn.read_resume().await.expect("resume");
        assert_eq!(resume.from, 5);
        assert_eq!(resume.event_id, "7");
        conn.send_resume_info(
            resume.request_id,
            200,
            false,
            5,
            Headers::from(vec![Header::new("content-type", "text/event-stream")]),
        )
        .await
        .expect("info");
        conn.send_chunk(resume.request_id, tail)
            .await
            .expect("chunk");
        conn.send_end(resume.request_id, 5 + tail.len() as u64)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let mut outcome = session
        .resume(resume_spec(REQ_ID, 5, "7"))
        .await
        .expect("resume");
    assert_eq!(outcome.status, Some(200));
    assert_eq!(outcome.encoding, Some(ResponseEncoding::Identity));
    assert_eq!(outcome.written, 5);
    assert_eq!(
        outcome.headers.get("content-type"),
        Some("text/event-stream")
    );
    assert_eq!(outcome.reader.status(), 200);
    assert_eq!(outcome.reader.plaintext_written(), 5);

    let chunk = outcome
        .reader
        .next_chunk()
        .await
        .expect("chunk")
        .expect("data");
    assert_eq!(&chunk[..], tail);
    assert!(outcome.reader.next_chunk().await.expect("end").is_none());
    assert_eq!(outcome.reader.plaintext_written(), 5 + tail.len() as u64);
    drop(outcome);

    let observed = server.finish().await;
    assert_eq!(observed.resumes.len(), 1);
}

#[tokio::test]
async fn resume_with_compressed_flag_decodes_zstd() {
    let tail = b"compressed tail data".repeat(20);
    let compressed = zstd_compress(&tail);
    let tail_len = tail.len() as u64;
    let server = FakeServer::start(move |mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let resume = conn.read_resume().await.expect("resume");
        conn.send_resume_info(resume.request_id, 200, true, 100, Headers::new())
            .await
            .expect("info");
        for chunk in split_chunks(&compressed, 7) {
            conn.send_chunk(resume.request_id, &chunk)
                .await
                .expect("chunk");
        }
        conn.send_end(resume.request_id, 100 + tail_len)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let mut outcome = session
        .resume(resume_spec(REQ_ID, 100, ""))
        .await
        .expect("resume");
    assert_eq!(outcome.encoding, Some(ResponseEncoding::Zstd));
    let mut collected = Vec::new();
    while let Some(chunk) = outcome.reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, tail);
    assert_eq!(outcome.reader.plaintext_written(), 100 + tail.len() as u64);
    drop(outcome);
    server.finish().await;
}

#[tokio::test]
async fn resume_with_status_zero_waits_for_head_with_same_request_id() {
    let body = b"head arrived after resume";
    let server = FakeServer::start(move |mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let resume = conn.read_resume().await.expect("resume");
        conn.send_resume_info(resume.request_id, 0, false, 0, Headers::new())
            .await
            .expect("info");
        // The following head must reuse the RESUME request id.
        conn.send_head(
            resume.request_id,
            201,
            ResponseEncoding::Identity,
            body.len() as i64,
            Headers::from(vec![Header::new("x-resumed", "yes")]),
        )
        .await
        .expect("head");
        conn.send_chunk(resume.request_id, body)
            .await
            .expect("chunk");
        conn.send_end(resume.request_id, body.len() as u64)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let outcome = session
        .resume(resume_spec(REQ_ID, 0, ""))
        .await
        .expect("resume");
    assert_eq!(outcome.status, None);
    assert_eq!(outcome.encoding, None);
    let mut reader = outcome.reader;
    assert_eq!(reader.status(), 0);
    let head = reader.head().await.expect("head");
    assert_eq!(head.status, 201);
    assert_eq!(head.request_id, REQ_ID);
    assert_eq!(reader.headers().get("x-resumed"), Some("yes"));
    let chunk = reader.next_chunk().await.expect("chunk").expect("data");
    assert_eq!(&chunk[..], body);
    assert!(reader.next_chunk().await.expect("end").is_none());
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn resume_status_zero_head_is_fetched_lazily_by_next_chunk() {
    let body = b"lazy head";
    let server = FakeServer::start(move |mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let resume = conn.read_resume().await.expect("resume");
        conn.send_resume_info(resume.request_id, 0, false, 0, Headers::new())
            .await
            .expect("info");
        conn.send_head(
            resume.request_id,
            200,
            ResponseEncoding::Identity,
            -1,
            Headers::new(),
        )
        .await
        .expect("head");
        conn.send_chunk(resume.request_id, body)
            .await
            .expect("chunk");
        conn.send_end(resume.request_id, body.len() as u64)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let mut outcome = session
        .resume(resume_spec(REQ_ID, 0, ""))
        .await
        .expect("resume");
    // `next_chunk` fetches the missing head itself.
    let chunk = outcome
        .reader
        .next_chunk()
        .await
        .expect("chunk")
        .expect("data");
    assert_eq!(&chunk[..], body);
    assert_eq!(outcome.reader.status(), 200);
    assert!(outcome.reader.next_chunk().await.expect("end").is_none());
    drop(outcome);
    server.finish().await;
}

#[tokio::test]
async fn resume_delta_miss_is_reported_as_resume_miss() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let resume = conn.read_resume().await.expect("resume");
        conn.send_delta_miss(resume.request_id).await.expect("miss");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let err = match session.resume(resume_spec(REQ_ID, 10, "")).await {
        Err(err) => err,
        Ok(_) => panic!("expected resume miss"),
    };
    match err {
        SessionError::ResumeMiss { request_id } => assert_eq!(request_id, REQ_ID),
        other => panic!("expected ResumeMiss, got {other:?}"),
    }
    // The session is idle again: a full request may follow.
    let mut request = RequestSpec {
        request_id: REQ_ID + 1,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Headers::new(),
        body: bytes::Bytes::new(),
        flags: RequestFlags::NONE,
    };
    // The session is idle again but the peer has closed the connection. Which
    // error surfaces depends on how the TCP close raced the write: a clean FIN
    // reads as EOF (`ConnectionClosed`), a reset as `Io`. Both mean "this
    // session is unusable", which is what the test is about — asserting only
    // one of them was flaky on the macOS CI runner (2026-12-03).
    assert!(matches!(
        session.request(request).await,
        Err(SessionError::ConnectionClosed | SessionError::Io(_))
    ));
    let _ = server.finish().await;
}

#[tokio::test]
async fn resume_requires_negotiated_feature() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::NONE).await;
    let err = match session.resume(resume_spec(REQ_ID, 0, "")).await {
        Err(err) => err,
        Ok(_) => panic!("expected a feature error"),
    };
    assert!(
        matches!(err, SessionError::UnsupportedFeature(_)),
        "got {err:?}"
    );
    let _ = server.finish().await;
}

#[tokio::test]
async fn resume_rejects_foreign_request_id() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _resume = conn.read_resume().await.expect("resume");
        conn.send_resume_info(REQ_ID + 99, 200, false, 5, Headers::new())
            .await
            .expect("info");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let err = match session.resume(resume_spec(REQ_ID, 5, "")).await {
        Err(err) => err,
        Ok(_) => panic!("expected a protocol error"),
    };
    assert!(matches!(err, SessionError::Protocol(_)), "got {err:?}");
    let _ = server.finish().await;
}

#[tokio::test]
async fn cancel_sends_keep_upstream() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let cancel = conn.expect_cancel().await.expect("cancel");
        assert_eq!(cancel, (REQ_ID, true));
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    session.cancel(REQ_ID, true).await.expect("cancel");
    let observed = server.finish().await;
    assert_eq!(observed.cancels, vec![(REQ_ID, true)]);
}

#[tokio::test]
async fn cancel_during_response_aborts_in_flight_request() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id,
            200,
            ResponseEncoding::Identity,
            -1,
            Headers::new(),
        )
        .await
        .expect("head");
        // The client drops the reader then cancels.
        let cancel = conn.expect_cancel().await.expect("cancel");
        assert_eq!(cancel, (request.request_id, true));
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let request = RequestSpec {
        request_id: REQ_ID,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/sse".to_owned(),
        headers: Headers::new(),
        body: bytes::Bytes::new(),
        flags: RequestFlags::NONE,
    };
    let reader = session.request(request).await.expect("request");
    // Dropping a reader mid-response marks the session unusable...
    drop(reader);
    // ...and `cancel` still writes the frame (write-only operation).
    session.cancel(REQ_ID, true).await.expect("cancel");
    let _ = server.finish().await;
}

#[tokio::test]
async fn ping_returns_matching_nonce_and_skips_stray_pong() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let nonce = conn.expect_ping_and_reply().await.expect("ping");
        assert_eq!(nonce, 77);
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let reply = session.ping(77).await.expect("ping");
    assert_eq!(reply, 77);
    server.finish().await;
}

#[tokio::test]
async fn ping_answers_server_ping_before_pong() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        // Read the client PING but answer with our own PING first, so the
        // client must transparently answer it while waiting for its PONG.
        let frame = conn.read_frame().await.expect("client ping");
        assert_eq!(frame.frame_type, FrameType::Ping);
        let ping = r9842_wire::Ping::from_frame(&frame).expect("ping payload");
        assert_eq!(ping.nonce, 9);
        conn.send_ping(0x5150).await.expect("server ping");
        let pong = conn.expect_pong().await.expect("client pong");
        assert_eq!(pong, 0x5150);
        conn.send_pong(ping.nonce).await.expect("matching pong");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    assert_eq!(session.ping(9).await.expect("ping"), 9);
    let observed = server.finish().await;
    assert_eq!(observed.pongs, vec![0x5150]);
}

#[tokio::test]
async fn ping_timeout_is_reported() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _ = conn.read_frame().await.expect("ping");
        tokio::time::sleep(Duration::from_millis(600)).await;
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut short = cfg(Feature::AI_SSE);
    short.head_timeout = Duration::from_millis(200);
    let mut session = Session::handshake(stream, short).await.expect("handshake");
    let err = session.ping(1).await.expect_err("pong timeout");
    match err {
        SessionError::Timeouts { phase } => assert_eq!(phase, "pong"),
        other => panic!("expected Timeouts, got {other:?}"),
    }
    let _ = server.finish().await;
}

#[tokio::test]
async fn sse_event_id_tracking_survives_chunk_boundaries() {
    let body = concat!(
        "event: message\nid: 101\ndata: first\n\n",
        "id: 102\ndata: second\n\n",
        "data: third\nid: 103\ndata: more\n\n"
    );
    let server = FakeServer::start(move |mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id,
            200,
            ResponseEncoding::Identity,
            -1,
            Headers::new(),
        )
        .await
        .expect("head");
        // Split inside `id:` fields to exercise partial-line state.
        for chunk in split_chunks(body.as_bytes(), 7) {
            conn.send_chunk(request.request_id, &chunk)
                .await
                .expect("chunk");
        }
        conn.send_end(request.request_id, body.len() as u64)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let request = RequestSpec {
        request_id: REQ_ID,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/sse".to_owned(),
        headers: Headers::from(vec![Header::new("accept", "text/event-stream")]),
        body: bytes::Bytes::new(),
        flags: RequestFlags::STREAM_EXPECTED,
    };
    let mut reader = session.request(request).await.expect("request");
    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, body.as_bytes());
    assert_eq!(reader.last_event_id(), "103");
    assert_eq!(reader.plaintext_written(), body.len() as u64);
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn sse_event_id_tracking_works_for_compressed_streams() {
    let body = concat!(
        "id: a1\ndata: x\n\n",
        "id: a2\ndata: y\n\n",
        "id: b3\ndata: z\n\n"
    );
    let compressed = zstd_compress(body.as_bytes());
    let body_len = body.len() as u64;
    let server = FakeServer::start(move |mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id,
            200,
            ResponseEncoding::Zstd,
            -1,
            Headers::new(),
        )
        .await
        .expect("head");
        for chunk in split_chunks(&compressed, 11) {
            conn.send_chunk(request.request_id, &chunk)
                .await
                .expect("chunk");
        }
        conn.send_end(request.request_id, body_len)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let mut session = handshake(server.addr, Feature::AI_SSE).await;
    let request = RequestSpec {
        request_id: REQ_ID,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/sse".to_owned(),
        headers: Headers::new(),
        body: bytes::Bytes::new(),
        flags: RequestFlags::ACCEPT_DOWN_ZSTD,
    };
    let mut reader = session.request(request).await.expect("request");
    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, body.as_bytes());
    assert_eq!(reader.last_event_id(), "b3");
    drop(reader);
    server.finish().await;
}
