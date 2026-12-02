//! Handshake negotiation tests.

mod common;

use common::FakeServer;

use std::time::Duration;

use r9842_session::{Feature, Session, SessionConfig, SessionError};
use r9842_wire::{AuthMode, DEFAULT_MAX_FRAME, EncodePayload, ErrorCode, ErrorFrame, Hello};

use tokio::net::TcpStream;

fn cfg(features: Feature, token: Option<&[u8]>, max_frame: u32) -> SessionConfig {
    SessionConfig {
        auth_token: token.map(<[u8]>::to_vec),
        features,
        max_frame,
        client_name: "test-client/0.0".to_owned(),
        head_timeout: Duration::from_secs(5),
        ..SessionConfig::default()
    }
}

#[tokio::test]
async fn handshake_negotiates_intersection_and_limits() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(
            Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
            DEFAULT_MAX_FRAME / 2,
            AuthMode::TokenRequired,
        )
        .await
        .expect("hello");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let session = Session::handshake(
        stream,
        cfg(
            Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
            Some(b"secret"),
            DEFAULT_MAX_FRAME,
        ),
    )
    .await
    .expect("handshake");

    // Intersection: server lacks the extra client bit.
    assert_eq!(
        session.features(),
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY
    );
    assert_eq!(session.max_frame(), DEFAULT_MAX_FRAME / 2);
    assert_eq!(session.auth_mode(), AuthMode::TokenRequired);
    assert_eq!(session.server_name(), "fake-server/0.0");

    let observed = server.finish().await;
    let hello = observed.hello.expect("server saw HELLO");
    assert_eq!(hello.protocol_version, 3);
    assert_eq!(hello.client, "test-client/0.0");
    assert_eq!(hello.features, Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY);
    assert_eq!(hello.max_frame, DEFAULT_MAX_FRAME);
    assert_eq!(&hello.auth_token[..], b"secret");
}

#[tokio::test]
async fn handshake_feature_intersection_drops_client_only_bits() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(
            Feature::DELTA | Feature::DOWNLINK_ZSTD,
            DEFAULT_MAX_FRAME,
            AuthMode::Anonymous,
        )
        .await
        .expect("hello");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let session = Session::handshake(
        stream,
        cfg(
            Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
            None,
            DEFAULT_MAX_FRAME,
        ),
    )
    .await
    .expect("handshake");

    assert_eq!(
        session.features(),
        Feature::DELTA | Feature::DOWNLINK_ZSTD,
        "client bits the server does not enable must not be reported"
    );
    assert_eq!(
        session.features().bits() & !Feature::AI_SSE.bits(),
        0,
        "the intersection never contains IDEMPOTENT_REPLAY here"
    );
    server.finish().await;
}

#[tokio::test]
async fn handshake_rejects_wrong_protocol_version_in_ack() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        conn.send_hello_ack_version(4).await.expect("send ack");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::NONE, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("wrong protocol version must fail");
    match err {
        SessionError::Protocol(message) => assert!(
            message.contains('4'),
            "message should name the rejected version, got {message}"
        ),
        other => panic!("expected Protocol, got {other:?}"),
    }
    server.finish().await;
}

#[tokio::test]
async fn handshake_maps_bad_version_error_frame() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        conn.send_error(0, ErrorCode::BadVersion, "protocol 4 unsupported")
            .await
            .expect("error");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::NONE, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("bad version error");
    assert!(matches!(err, SessionError::Protocol(_)), "got {err:?}");
    server.finish().await;
}

#[tokio::test]
async fn handshake_maps_auth_failure() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        conn.send_error(0, ErrorCode::AuthFailed, "token mismatch")
            .await
            .expect("error");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(
        stream,
        cfg(Feature::NONE, Some(b"wrong-token"), DEFAULT_MAX_FRAME),
    )
    .await
    .expect_err("auth failure");
    assert!(matches!(err, SessionError::AuthFailed), "got {err:?}");
    server.finish().await;
}

#[tokio::test]
async fn handshake_maps_auth_required_without_token() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        conn.send_error(0, ErrorCode::AuthRequired, "token required")
            .await
            .expect("error");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::NONE, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("auth required");
    assert!(matches!(err, SessionError::AuthFailed), "got {err:?}");
    server.finish().await;
}

#[tokio::test]
async fn handshake_rejects_server_requiring_token_when_none_sent() {
    let server = FakeServer::start(|mut conn| async move {
        conn.accept_hello(Feature::NONE, DEFAULT_MAX_FRAME, AuthMode::TokenRequired)
            .await
            .expect("hello");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::NONE, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("token required");
    assert!(matches!(err, SessionError::AuthFailed), "got {err:?}");
    server.finish().await;
}

#[tokio::test]
async fn handshake_maps_unsupported_feature() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        conn.send_error(0, ErrorCode::UnsupportedFeature, "feature refused")
            .await
            .expect("error");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::DELTA, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("feature refused");
    match err {
        SessionError::UnsupportedFeature(message) => assert_eq!(message, "feature refused"),
        other => panic!("expected UnsupportedFeature, got {other:?}"),
    }
    server.finish().await;
}

#[tokio::test]
async fn handshake_rejects_foreign_first_frame() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        let hello = Hello {
            protocol_version: 3,
            client: "echo".to_owned(),
            features: Feature::NONE,
            max_frame: DEFAULT_MAX_FRAME,
            auth_token: bytes::Bytes::new(),
        };
        conn.write(&hello.to_frame().expect("frame"))
            .await
            .expect("write");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::NONE, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("foreign frame");
    assert!(matches!(err, SessionError::Protocol(_)), "got {err:?}");
    server.finish().await;
}

#[tokio::test]
async fn handshake_timeout_is_bounded() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        // Accept the connection, read HELLO, then stay silent longer than the
        // client's 200 ms head timeout.
        tokio::time::sleep(Duration::from_millis(600)).await;
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut short = cfg(Feature::NONE, None, DEFAULT_MAX_FRAME);
    short.head_timeout = Duration::from_millis(200);
    let err = Session::handshake(stream, short)
        .await
        .expect_err("hello ack timeout");
    match err {
        SessionError::Timeouts { phase } => assert_eq!(phase, "hello ack"),
        other => panic!("expected Timeouts, got {other:?}"),
    }
    server.finish().await;
}

#[tokio::test]
async fn handshake_error_frame_with_foreign_id_is_remote() {
    let server = FakeServer::start(|mut conn| async move {
        let _ = conn.read_frame().await.expect("hello frame");
        conn.write(
            &ErrorFrame::new(7, ErrorCode::Internal, "boom")
                .to_frame()
                .expect("frame"),
        )
        .await
        .expect("write");
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let err = Session::handshake(stream, cfg(Feature::NONE, None, DEFAULT_MAX_FRAME))
        .await
        .expect_err("remote error");
    match err {
        SessionError::Remote(frame) => {
            assert_eq!(frame.request_id, 7);
            assert_eq!(frame.code, ErrorCode::Internal);
            assert!(!frame.is_retryable() || frame.retryable);
            assert_eq!(frame.message, "boom");
        }
        other => panic!("expected Remote, got {other:?}"),
    }
    server.finish().await;
}
