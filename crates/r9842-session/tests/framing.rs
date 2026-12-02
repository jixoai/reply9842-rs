//! Framing and buffering tests: partial frames, oversized payloads, foreign
//! request ids, forward progress under many small chunks and the contract's
//! single-reader rule.

mod common;

use std::time::Duration;

use common::{FakeServer, split_chunks};

use bytes::{Bytes, BytesMut};
use r9842_session::{
    Feature, RequestEncoding, RequestFlags, RequestSpec, Session, SessionConfig, SessionError,
};
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DecodePayload, EncodePayload, ErrorCode, Frame, FrameType, Header,
    Headers, ResponseEncoding,
};

use tokio::net::TcpStream;

const REQ_ID: u64 = 21;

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

fn spec(id: u64) -> RequestSpec {
    RequestSpec {
        request_id: id,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Headers::new(),
        body: Bytes::new(),
        flags: RequestFlags::NONE,
    }
}

#[tokio::test]
async fn partial_frames_are_reassembled() {
    let body = b"reassembled from byte-at-a-time writes";
    let encoded_end = r9842_wire::ResponseEnd {
        request_id: REQ_ID,
        body_written: body.len() as u64,
    }
    .to_frame()
    .expect("end")
    .encode()
    .expect("encode");
    let head = r9842_wire::ResponseHead {
        request_id: REQ_ID,
        status: 200,
        flags: r9842_wire::ResponseFlags::NONE,
        encoding: ResponseEncoding::Identity,
        body_len: body.len() as i64,
        headers: Headers::from(vec![Header::new("content-type", "text/plain")]),
    };
    let encoded_head = head.to_frame().expect("head").encode().expect("encode");
    let chunk = r9842_wire::ResponseChunk {
        request_id: REQ_ID,
        data: Bytes::copy_from_slice(body),
    };
    let encoded_chunk = chunk.to_frame().expect("chunk").encode().expect("encode");

    let server = FakeServer::start(move |mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _ = conn.read_request().await.expect("request");
        // Write every frame byte-by-byte with a small delay so the client's
        // frame reader must buffer partial headers and payloads.
        for encoded in [&encoded_head, &encoded_chunk, &encoded_end] {
            for byte in encoded.iter() {
                conn.write_raw(&[*byte]).await.expect("byte");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let got = reader.next_chunk().await.expect("chunk").expect("data");
    assert_eq!(&got[..], body);
    assert!(reader.next_chunk().await.expect("end").is_none());
    assert_eq!(reader.plaintext_written(), body.len() as u64);
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn oversized_frame_is_a_frame_error() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, 4096, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _ = conn.read_request().await.expect("request");
        // Build a chunk frame whose declared payload exceeds the negotiated
        // 4096-byte limit; only the 10-byte header is sent.
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&r9842_wire::MAGIC);
        bytes.extend_from_slice(&[r9842_wire::WIRE_VERSION, FrameType::ResponseChunk.as_u8()]);
        bytes.extend_from_slice(&(5000u32).to_be_bytes());
        conn.write_raw(&bytes).await.expect("header");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    // The negotiated limit is the smaller one (4096).
    assert_eq!(session.max_frame(), 4096);
    let err = match session.request(spec(REQ_ID)).await {
        Err(err) => err,
        Ok(_) => panic!("expected a frame error"),
    };
    match err {
        SessionError::Frame(r9842_wire::DecodeError::PayloadTooLarge { len, max }) => {
            assert_eq!(len, 5000);
            assert_eq!(max, 4096);
        }
        other => panic!("expected PayloadTooLarge, got {other:?}"),
    }
    let _ = server.finish().await;
}

#[tokio::test]
async fn foreign_sequence_number_is_a_protocol_error() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id + 1,
            200,
            ResponseEncoding::Identity,
            -1,
            Headers::new(),
        )
        .await
        .expect("head");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let err = match session.request(spec(REQ_ID)).await {
        Err(err) => err,
        Ok(_) => panic!("expected a protocol error"),
    };
    assert!(matches!(err, SessionError::Protocol(_)), "got {err:?}");
    let _ = server.finish().await;
}

#[tokio::test]
async fn many_small_chunks_and_empty_chunks_are_handled() {
    let body = b"0123456789".repeat(50);
    let body_len = body.len() as u64;
    let chunks = split_chunks(&body, 3);
    let server = FakeServer::start(move |mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id,
            200,
            ResponseEncoding::Identity,
            body_len as i64,
            Headers::new(),
        )
        .await
        .expect("head");
        // Interleave empty chunks: they are legal and must not surface.
        for chunk in &chunks {
            conn.send_chunk(request.request_id, &[])
                .await
                .expect("empty");
            conn.send_chunk(request.request_id, chunk)
                .await
                .expect("chunk");
        }
        conn.send_end(request.request_id, body_len)
            .await
            .expect("end");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        assert!(!chunk.is_empty(), "empty chunks must not be returned");
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, body);
    assert_eq!(reader.plaintext_written(), body_len);
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn declared_body_len_is_enforced() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        // Declare 5 bytes but send 10.
        conn.send_head(
            request.request_id,
            200,
            ResponseEncoding::Identity,
            5,
            Headers::new(),
        )
        .await
        .expect("head");
        conn.send_chunk(request.request_id, b"0123456789")
            .await
            .expect("chunk");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let mut reader = session.request(spec(REQ_ID)).await.expect("request");
    let err = reader.next_chunk().await.expect_err("body_len violated");
    assert!(matches!(err, SessionError::Protocol(_)), "got {err:?}");
    drop(reader);
    let _ = server.finish().await;
}

#[tokio::test]
async fn connection_level_error_marks_session_unusable() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_error(0, ErrorCode::BadFrame, "frame error")
            .await
            .expect("error");
        // Keep the TCP connection open so the client observes the frame.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = request;
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let err = match session.request(spec(REQ_ID)).await {
        Err(err) => err,
        Ok(_) => panic!("expected a remote error"),
    };
    match err {
        SessionError::Remote(frame) => assert_eq!(frame.request_id, 0),
        other => panic!("expected Remote, got {other:?}"),
    }
    // Connection-level errors are fatal: no further exchanges.
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    let _ = server.finish().await;
}

#[tokio::test]
async fn dropping_reader_mid_response_marks_session_unusable() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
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
        tokio::time::sleep(Duration::from_millis(400)).await;
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let reader = session.request(spec(REQ_ID)).await.expect("request");
    drop(reader);
    assert!(matches!(
        session.request(spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    let _ = server.finish().await;
}

#[tokio::test]
async fn response_head_decodes_with_default_wire_values() {
    // Sanity: the fake server and the client agree on frame types and the
    // head's reserved flags stay zero through the session.
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let request = conn.read_request().await.expect("request");
        conn.send_head(
            request.request_id,
            204,
            ResponseEncoding::Identity,
            0,
            Headers::from(vec![Header::new("x-empty", "1")]),
        )
        .await
        .expect("head");
        conn.send_end(request.request_id, 0).await.expect("end");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let reader = session.request(spec(REQ_ID)).await.expect("request");
    assert_eq!(reader.status(), 204);
    assert_eq!(reader.headers().get("x-empty"), Some("1"));
    assert_eq!(reader.encoding(), ResponseEncoding::Identity);
    drop(reader);
    server.finish().await;
}

#[tokio::test]
async fn request_frame_matches_the_contract_fields() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn
            .accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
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
        conn.send_end(request.request_id, 0).await.expect("end");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::NONE))
        .await
        .expect("handshake");
    let request = RequestSpec {
        request_id: REQ_ID,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Identity,
        method: "POST".to_owned(),
        path: "/v1/messages?beta=true".to_owned(),
        headers: Headers::from(vec![
            Header::new("content-type", "application/json"),
            Header::new("x-dup", "one"),
            Header::new("x-dup", "two"),
        ]),
        body: Bytes::from_static(b"{\"hello\":true}"),
        flags: RequestFlags::STREAM_EXPECTED,
    };
    let mut reader = session.request(request).await.expect("request");
    assert!(reader.next_chunk().await.expect("end").is_none());
    drop(reader);

    let observed = server.finish().await;
    let got = &observed.requests[0];
    assert_eq!(got.request_id, REQ_ID);
    assert_eq!(got.idem_key, [0x11; 32]);
    assert_eq!(got.result_id, [0x22; 32]);
    assert_eq!(got.base_id, [0; 32]);
    assert_eq!(got.flags, RequestFlags::STREAM_EXPECTED);
    assert_eq!(got.method, "POST");
    assert_eq!(got.path, "/v1/messages?beta=true");
    assert_eq!(
        got.headers.get_all("x-dup").collect::<Vec<_>>(),
        vec!["one", "two"]
    );
    assert_eq!(&got.body[..], b"{\"hello\":true}");
}

#[tokio::test]
async fn frame_decode_helper_accepts_the_session_frames() {
    // Guards the exact wire helper the session uses for framing.
    let head = r9842_wire::ResponseHead {
        request_id: 1,
        status: 200,
        flags: r9842_wire::ResponseFlags::NONE,
        encoding: ResponseEncoding::Identity,
        body_len: 3,
        headers: Headers::new(),
    };
    let frame: Frame = head.to_frame().expect("frame");
    let encoded = frame.encode().expect("encode");
    let (decoded, used) =
        Frame::decode_prefix_with_limit(&encoded, DEFAULT_MAX_FRAME).expect("decode");
    assert_eq!(used, encoded.len());
    assert_eq!(decoded.frame_type, FrameType::ResponseHead);
    assert_eq!(
        r9842_wire::ResponseHead::from_frame(&decoded).expect("head"),
        head
    );
}
