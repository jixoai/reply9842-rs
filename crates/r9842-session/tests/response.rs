//! Response-stream tests: identity, zstd, chunk boundaries, PING transparency,
//! ERROR/RESPONSE_END handling, DELTA_MISS and the head timeout.

mod common;

use std::time::Duration;

use common::{FakeServer, split_chunks, zstd_compress};

use bytes::Bytes;
use r9842_session::{
    Feature, RequestEncoding, RequestFlags, RequestSpec, Session, SessionConfig, SessionError,
};
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DecodePayload, ErrorCode, Headers, ResponseEncoding,
};

use tokio::net::TcpStream;

const REQ_ID: u64 = 42;

fn cfg(features: Feature, head_timeout: Duration) -> SessionConfig {
    SessionConfig {
        auth_token: None,
        features,
        max_frame: DEFAULT_MAX_FRAME,
        client_name: "test-client/0.0".to_owned(),
        head_timeout,
        ..SessionConfig::default()
    }
}

fn spec(request_id: u64) -> RequestSpec {
    RequestSpec {
        request_id,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "POST".to_owned(),
        path: "/v1/chat/completions?stream=true".to_owned(),
        headers: Headers::from(vec![r9842_wire::Header::new(
            "content-type",
            "application/json",
        )]),
        body: Bytes::from_static(b"{\"stream\":true}"),
        flags: RequestFlags::NONE,
    }
}

#[allow(dead_code)]
async fn connected() -> (Session<TcpStream>, FakeServer) {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let mut request = None;
        // Read frames until the client closes; a single request per test.
        while let Ok(frame) = conn.read_frame().await {
            if frame.frame_type == r9842_wire::FrameType::Request {
                request = Some(r9842_wire::Request::from_frame(&frame).expect("request"));
            }
        }
        conn.observed.requests.extend(request);
        conn.observed
    })
    .await;
    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    (session, server)
}

/// What a scripted response looks like on the wire.
struct ResponsePlan {
    request_id: u64,
    status: u16,
    encoding: ResponseEncoding,
    body_len: i64,
    chunks: Vec<Vec<u8>>,
    body_written: u64,
    /// When set, the server sends this PING before the first chunk and waits
    /// for the client's PONG.
    ping_before_first_chunk: Option<u64>,
}

impl ResponsePlan {
    fn new(request_id: u64, encoding: ResponseEncoding, body_len: i64) -> Self {
        Self {
            request_id,
            status: 200,
            encoding,
            body_len,
            chunks: Vec::new(),
            body_written: 0,
            ping_before_first_chunk: None,
        }
    }
}

/// A server script that reads one REQUEST and sends `head` then `chunks`.
async fn serve_response(mut conn: common::Conn, plan: ResponsePlan) -> common::Observed {
    let _hello = conn
        .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
        .await
        .expect("hello");
    let request = conn.read_request().await.expect("request");
    assert_eq!(request.request_id, plan.request_id);
    conn.send_head(
        plan.request_id,
        plan.status,
        plan.encoding,
        plan.body_len,
        Headers::from(vec![r9842_wire::Header::new(
            "content-type",
            "text/event-stream",
        )]),
    )
    .await
    .expect("head");

    for (index, chunk) in plan.chunks.iter().enumerate() {
        if index == 0
            && let Some(nonce) = plan.ping_before_first_chunk
        {
            conn.send_ping(nonce).await.expect("ping");
            conn.expect_pong().await.expect("pong");
        }
        conn.send_chunk(plan.request_id, chunk)
            .await
            .expect("chunk");
    }
    conn.send_pong(999).await.expect("stray pong");
    conn.send_end(plan.request_id, plan.body_written)
        .await
        .expect("end");
    conn.observed
}

#[tokio::test]
async fn identity_response_streams_chunks_until_end() {
    let body = b"hello streaming world";
    let server = FakeServer::start(move |conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks: split_chunks(body, 5),
                body_written: body.len() as u64,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Identity, body.len() as i64)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    assert_eq!(reader.status(), 200);
    assert_eq!(reader.encoding(), ResponseEncoding::Identity);
    assert_eq!(
        reader.headers().get("content-type"),
        Some("text/event-stream")
    );

    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, body);
    assert_eq!(reader.plaintext_written(), body.len() as u64);
    assert_eq!(
        reader.wire_payload(),
        body.len() as u64,
        "identity payload bytes are the plaintext chunk lengths"
    );
    drop(reader);

    // The session returns to idle and can carry another request. The fake
    // server has closed by now, so this request fails before reaching the
    // wire; which error surfaces depends on how the local close raced the
    // write — a clean FIN reads as EOF, a reset as `Io` (same flake class as
    // tests/resume.rs, seen on the macOS self-hosted runner 2026-12-03).
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::ConnectionClosed | SessionError::Io(_))
    ));
    server.finish().await;
}

#[tokio::test]
async fn zstd_response_is_decoded_across_chunk_boundaries() {
    // Compress one plaintext and split the compressed stream at arbitrary
    // points so the decoder sees many small chunks.
    let plaintext = b"data: {\"delta\":\"compressed bytes are not normative\"}\n\n".repeat(40);
    let compressed = zstd_compress(&plaintext);
    let compressed_len = compressed.len();
    let plaintext_len = plaintext.len() as i64;

    let server = FakeServer::start(move |conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks: split_chunks(&compressed, 13),
                body_written: plaintext_len as u64,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Zstd, plaintext_len)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut request = spec(REQ_ID);
    request.encoding = RequestEncoding::Zstd;
    request.body = Bytes::from(zstd_compress(b"request body"));
    request.flags = RequestFlags::ACCEPT_DOWN_ZSTD;
    let mut reader = session.request(request).await.expect("request");
    assert_eq!(reader.encoding(), ResponseEncoding::Zstd);

    let mut collected = Vec::new();
    let mut chunks_seen = 0usize;
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
        chunks_seen += 1;
    }
    assert_eq!(collected, plaintext);
    assert_eq!(reader.plaintext_written(), plaintext.len() as u64);
    assert_eq!(
        reader.wire_payload(),
        compressed_len as u64,
        "compressed responses count the zstd payload, not the decoded plaintext"
    );
    // The compressed stream spanned several RESPONSE_CHUNK frames (13 bytes
    // each); the decoder must reassemble them before yielding plaintext.
    assert!(
        compressed_len > 13 * 4,
        "test needs a multi-frame compressed stream"
    );
    assert!(chunks_seen >= 1);
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn zstd_short_stream_is_decoded_once_the_header_arrives() {
    // The full compressed stream is shorter than 18 bytes per chunk, so the
    // decoder must wait until enough header bytes accumulate mid-stream.
    let plaintext: &[u8] = b"0123456789abcdefghijklmnopqrstuv";
    let compressed = zstd_compress(plaintext);
    let compressed_len = compressed.len();
    let chunks = split_chunks(&compressed, 5);
    let plaintext_len = plaintext.len() as u64;
    let body_len = plaintext.len() as i64;
    assert!(chunks.len() > 1);
    assert!(
        compressed_len >= 18,
        "compressed stream must exceed the header peek budget"
    );

    let server = FakeServer::start(move |mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _ = conn.read_request().await.expect("request");
        conn.send_head(
            REQ_ID,
            200,
            ResponseEncoding::Zstd,
            body_len,
            Headers::new(),
        )
        .await
        .expect("head");
        for chunk in &chunks {
            conn.send_chunk(REQ_ID, chunk).await.expect("chunk");
        }
        conn.send_end(REQ_ID, plaintext_len).await.expect("end");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let mut request = spec(REQ_ID);
    request.flags = RequestFlags::ACCEPT_DOWN_ZSTD;
    let mut reader = session.request(request).await.expect("request");
    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, plaintext);
    assert_eq!(reader.plaintext_written(), plaintext_len);
    let _ = compressed_len;
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn zstd_trailing_frame_after_end_is_rejected() {
    // Two concatenated zstd frames must not be accepted as one response
    // stream: the single_frame decoder stops after the first frame and the
    // leftover bytes are trailing data.
    let plaintext = b"one frame only".repeat(8);
    let mut compressed = zstd_compress(&plaintext);
    compressed.extend_from_slice(&zstd_compress(b"second frame"));
    let plaintext_len = plaintext.len() as i64;
    let chunks = split_chunks(&compressed, 16);

    let server = FakeServer::start(move |conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks,
                body_written: plaintext_len as u64,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Zstd, plaintext_len)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let request = spec(REQ_ID);
    let mut reader = session.request(request).await.expect("request");
    let mut collected = Vec::new();
    let mut saw_trailing = false;
    loop {
        match reader.next_chunk().await {
            Ok(Some(chunk)) => collected.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(err) => {
                // Either the leftover bytes are already buffered when the
                // first frame ends (`Codec(TrailingData)`) or they arrive as a
                // further RESPONSE_CHUNK after the stream completed
                // (`Protocol`). Both reject the concatenated frame.
                assert!(
                    matches!(err, SessionError::Codec(_) | SessionError::Protocol(_)),
                    "expected a codec/protocol error, got {err:?}"
                );
                saw_trailing = true;
                break;
            }
        }
    }
    assert!(saw_trailing, "concatenated frames must not pass silently");
    assert_eq!(collected, plaintext, "the first frame still decodes");
    drop(reader);
    let _ = server.finish().await;
}

#[tokio::test]
async fn zstd_header_only_response_is_rejected() {
    // A compressed response that ends before even one full zstd header is a
    // codec error, never a silent empty body.
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _ = conn.read_request().await.expect("request");
        conn.send_head(REQ_ID, 200, ResponseEncoding::Zstd, 0, Headers::new())
            .await
            .expect("head");
        conn.send_chunk(REQ_ID, &[0x28, 0xb5, 0x2f, 0xfd])
            .await
            .expect("c1");
        conn.send_end(REQ_ID, 0).await.expect("end");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let mut request = spec(REQ_ID);
    request.flags = RequestFlags::ACCEPT_DOWN_ZSTD;
    let mut reader = session.request(request).await.expect("request");
    let err = reader.next_chunk().await.expect_err("short zstd");
    assert!(matches!(err, SessionError::Codec(_)), "got {err:?}");
    drop(reader);
    let _ = server.finish().await;
}

#[tokio::test]
async fn zstd_truncated_stream_is_rejected() {
    let plaintext = b"a complete plaintext that is compressed then cut".repeat(4);
    let mut compressed = zstd_compress(&plaintext);
    compressed.truncate(compressed.len() - 4);
    let plaintext_len = plaintext.len() as i64;
    let chunks = split_chunks(&compressed, 9);

    let server = FakeServer::start(move |conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks,
                body_written: plaintext_len as u64,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Zstd, plaintext_len)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let mut request = spec(REQ_ID);
    request.flags = RequestFlags::ACCEPT_DOWN_ZSTD;
    let mut reader = session.request(request).await.expect("request");
    let mut saw_error = false;
    loop {
        match reader.next_chunk().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(err) => {
                assert!(
                    matches!(err, SessionError::Codec(_)),
                    "expected a codec error, got {err:?}"
                );
                saw_error = true;
                break;
            }
        }
    }
    assert!(saw_error, "a truncated zstd stream must not complete");
    drop(reader);
    let _ = server.finish().await;
}

#[tokio::test]
async fn ping_frames_are_answered_transparently() {
    let body = b"ping transparent";
    let server = FakeServer::start(move |conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks: split_chunks(body, 4),
                body_written: body.len() as u64,
                ping_before_first_chunk: Some(0xabcdef),
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Identity, body.len() as i64)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(
        collected, body,
        "PING/PONG frames must not leak into plaintext"
    );

    let observed = server.finish().await;
    assert_eq!(observed.pongs, vec![0xabcdef]);
}

#[tokio::test]
async fn request_error_is_remote_and_session_stays_idle() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_error(request.request_id, ErrorCode::InvalidRequest, "bad path")
            .await
            .expect("error");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    // A syntactically valid request the server rejects on policy grounds
    // (the wire encoder would reject a malformed path locally first).
    let bad = spec(REQ_ID);
    let err = match session.request(bad).await {
        Err(err) => err,
        Ok(_) => panic!("expected a remote error"),
    };
    match err {
        SessionError::Remote(frame) => {
            assert_eq!(frame.code, ErrorCode::InvalidRequest);
            assert_eq!(frame.request_id, REQ_ID);
        }
        other => panic!("expected Remote, got {other:?}"),
    }
    // A request-level ERROR returns the session to idle: a second request
    // is accepted (and then fails on a closed connection — EOF or `Io`,
    // whichever way the peer's close races the write).
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::ConnectionClosed | SessionError::Io(_))
    ));
    server.finish().await;
}

#[tokio::test]
async fn error_mid_stream_is_remote() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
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
        conn.send_chunk(request.request_id, b"partial")
            .await
            .expect("chunk");
        conn.send_error(request.request_id, ErrorCode::UpstreamReset, "reset")
            .await
            .expect("error");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let first = reader.next_chunk().await.expect("chunk").expect("data");
    assert_eq!(&first[..], b"partial");
    let err = reader.next_chunk().await.expect_err("remote error");
    match err {
        SessionError::Remote(frame) => {
            assert_eq!(frame.code, ErrorCode::UpstreamReset);
            assert!(frame.is_retryable());
        }
        other => panic!("expected Remote, got {other:?}"),
    }
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn delta_miss_is_surfaced_before_head() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let first = conn.read_request().await.expect("request");
        conn.send_delta_miss(first.request_id).await.expect("miss");
        // The caller re-issues the same logical request with a new id.
        let second = conn.read_request().await.expect("request");
        assert_eq!(second.idem_key, first.idem_key);
        conn.send_head(
            second.request_id,
            200,
            ResponseEncoding::Identity,
            -1,
            Headers::new(),
        )
        .await
        .expect("head");
        conn.send_chunk(second.request_id, b"second try")
            .await
            .expect("chunk");
        conn.send_end(second.request_id, 10).await.expect("end");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    let mut delta = spec(REQ_ID);
    delta.encoding = RequestEncoding::Dcz2;
    delta.base_id = Some([0x33; 32]);
    let err = match session.request(delta).await {
        Err(err) => err,
        Ok(_) => panic!("expected delta miss"),
    };
    match err {
        SessionError::DeltaMiss {
            request_id,
            idem_key,
        } => {
            assert_eq!(request_id, REQ_ID);
            assert_eq!(idem_key, [0x11; 32]);
        }
        other => panic!("expected DeltaMiss, got {other:?}"),
    }

    // DELTA_MISS is not a failure: the same logical request can be re-issued.
    let mut retry = spec(REQ_ID + 1);
    retry.idem_key = [0x11; 32];
    let mut reader = session.request(retry).await.expect("retry");
    let chunk = reader.next_chunk().await.expect("chunk").expect("data");
    assert_eq!(&chunk[..], b"second try");
    assert!(reader.next_chunk().await.expect("end").is_none());
    drop(reader);
    let observed = server.finish().await;
    assert_eq!(observed.requests.len(), 2);
}

#[tokio::test]
async fn delta_miss_request_keeps_session_usable() {
    // Two DELTA_MISS answers in a row must both be surfaced (the connection
    // returns to idle after each).
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let first = conn.read_request().await.expect("request");
        conn.send_delta_miss(first.request_id).await.expect("miss");
        let second = conn.read_request().await.expect("request");
        conn.send_delta_miss(second.request_id).await.expect("miss");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");
    for id in [REQ_ID, REQ_ID + 1] {
        let mut delta = spec(id);
        delta.encoding = RequestEncoding::Dcz2;
        delta.base_id = Some([0x33; 32]);
        let err = match session.request(delta).await {
            Err(err) => err,
            Ok(_) => panic!("expected delta miss"),
        };
        assert!(matches!(err, SessionError::DeltaMiss { .. }), "got {err:?}");
    }
    server.finish().await;
}

#[tokio::test]
async fn head_timeout_is_reported_as_response_head_phase() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _request = conn.read_request().await.expect("request");
        // No response head, just silence.
        tokio::time::sleep(Duration::from_millis(800)).await;
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_millis(200)))
        .await
        .expect("handshake");
    let err = match session.request(spec(REQ_ID)).await {
        Err(err) => err,
        Ok(_) => panic!("expected a head timeout"),
    };
    match err {
        SessionError::Timeouts { phase } => assert_eq!(phase, "response head"),
        other => panic!("expected Timeouts, got {other:?}"),
    }
    // After a head timeout the session is desynchronized and unusable.
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    let _ = server.finish().await;
}

#[tokio::test]
async fn unsupported_request_flags_are_rejected_locally() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut zstd_flag = spec(REQ_ID);
    zstd_flag.flags = RequestFlags::ACCEPT_DOWN_ZSTD;
    let err = match session.request(zstd_flag).await {
        Err(err) => err,
        Ok(_) => panic!("expected a local feature error"),
    };
    assert!(
        matches!(err, SessionError::UnsupportedFeature(_)),
        "got {err:?}"
    );

    let mut delta = spec(REQ_ID + 1);
    delta.encoding = RequestEncoding::Dcz2;
    delta.base_id = Some([0x44; 32]);
    let err = match session.request(delta).await {
        Err(err) => err,
        Ok(_) => panic!("expected a local feature error"),
    };
    assert!(
        matches!(err, SessionError::UnsupportedFeature(_)),
        "got {err:?}"
    );
    let _ = server.finish().await;
}

#[tokio::test]
async fn short_identity_response_with_end_is_a_protocol_error() {
    // body_len=11 but only 3 plaintext bytes and an END claiming 3: the END
    // agrees with what was produced, so only the declared body_len exposes
    // the truncation.
    let server = FakeServer::start(|conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks: vec![b"abc".to_vec()],
                body_written: 3,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Identity, 11)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let chunk = reader.next_chunk().await.expect("chunk");
    assert_eq!(chunk.as_deref(), Some(&b"abc"[..]));
    let error = reader.next_chunk().await.expect_err("truncated end");
    assert!(
        matches!(error, SessionError::Protocol(ref message) if message.contains("body_len")),
        "unexpected error: {error}"
    );
    drop(reader);
    // A truncated response poisons the session: its state is unknown.
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    server.finish().await;
}

#[tokio::test]
async fn end_body_written_that_disagrees_with_plaintext_is_a_protocol_error() {
    // No declared body_len, but END claims 100 while 3 bytes arrived.
    let server = FakeServer::start(|conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks: vec![b"abc".to_vec()],
                body_written: 100,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Identity, -1)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let _ = reader.next_chunk().await.expect("chunk");
    let error = reader.next_chunk().await.expect_err("mismatched end");
    assert!(
        matches!(error, SessionError::Protocol(ref message) if message.contains("RESPONSE_END")),
        "unexpected error: {error}"
    );
    drop(reader);
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    server.finish().await;
}

#[tokio::test]
async fn zstd_short_plaintext_against_body_len_is_a_protocol_error() {
    // The zstd frame is complete but decodes to fewer bytes than declared.
    let plaintext = b"abc";
    let compressed = zstd_compress(plaintext);
    let server = FakeServer::start(move |conn| async move {
        serve_response(
            conn,
            ResponsePlan {
                chunks: vec![compressed.clone()],
                body_written: 11,
                ..ResponsePlan::new(REQ_ID, ResponseEncoding::Zstd, 11)
            },
        )
        .await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    assert_eq!(
        reader.next_chunk().await.expect("chunk").as_deref(),
        Some(&b"abc"[..])
    );
    let error = reader.next_chunk().await.expect_err("short zstd stream");
    assert!(
        matches!(error, SessionError::Protocol(ref message) if message.contains("plaintext")),
        "unexpected error: {error}"
    );
    drop(reader);
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    server.finish().await;
}

#[tokio::test]
async fn request_body_over_max_request_bytes_is_rejected_locally() {
    // The fake server advertises a tiny max_request_bytes; a request with a
    // larger plaintext body must be refused before anything is written.
    let server = FakeServer::start(|mut conn| async move {
        let frame = conn.read_frame().await.expect("hello");
        let hello = r9842_wire::Hello::from_frame(&frame).expect("hello payload");
        conn.observed.hello = Some(hello);
        let ack = r9842_wire::HelloAck {
            protocol_version: r9842_wire::PROTOCOL_VERSION,
            features: Feature::AI_SSE,
            max_frame: DEFAULT_MAX_FRAME,
            max_request_bytes: 16,
            resume_ttl_secs: r9842_wire::DEFAULT_RESUME_TTL_SECS,
            auth_mode: AuthMode::Anonymous,
            server: "fake-server/0.0".to_owned(),
        };
        use r9842_wire::EncodePayload;
        conn.write(&ack.to_frame().expect("ack"))
            .await
            .expect("ack");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE, Duration::from_secs(5)))
        .await
        .expect("handshake");

    let mut oversized = spec(REQ_ID);
    oversized.body = Bytes::from_static(b"this body is far too large for the negotiated limit");
    let error = session
        .request(oversized)
        .await
        .expect_err("oversized body");
    assert!(
        matches!(error, SessionError::Protocol(ref message) if message.contains("max_request_bytes")),
        "unexpected error: {error}"
    );
    server.finish().await;
}

#[tokio::test]
async fn silent_upstream_times_out_after_the_idle_deadline() {
    // The server sends a head and then goes silent. With a 200 ms idle
    // deadline, `next_chunk` must fail with phase `idle` and leave the session
    // unusable instead of waiting forever.
    let server = FakeServer::start(|mut conn| async move {
        let _hello = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id,
            200,
            ResponseEncoding::Identity,
            -1,
            Headers::default(),
        )
        .await
        .expect("head");
        // Stay silent and keep the connection open until the test tears it
        // down; the socket must not close before the client's idle deadline.
        tokio::time::sleep(Duration::from_secs(3)).await;
        conn.observed
    })
    .await;

    let mut config = cfg(Feature::AI_SSE, Duration::from_secs(5));
    config.idle_timeout = Duration::from_millis(200);
    config.heartbeat_interval = Duration::from_millis(100);
    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, config).await.expect("handshake");

    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    assert_eq!(reader.status(), 200);
    let error = reader
        .next_chunk()
        .await
        .expect_err("silent upstream must time out");
    assert!(
        matches!(error, SessionError::Timeouts { phase: "idle" }),
        "unexpected error: {error}"
    );
    drop(reader);
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    server.finish().await;
}
