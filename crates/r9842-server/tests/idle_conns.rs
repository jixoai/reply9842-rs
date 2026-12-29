//! Idle connections must not hold the server's connection cap forever.
//!
//! The cap is `max_conns` simultaneous sessions. A client that completes
//! `HELLO` and then disappears without closing its socket used to keep a permit
//! forever, so a long-running server eventually accepted no new connection:
//! every socket was closed before TLS, which looks like a dead server or a
//! broken proxy path from the outside. These tests pin both halves of the
//! contract from `docs/wire-v3.md` §9: a session silent for `idle_timeout` is
//! reclaimed, while frames such as `PING` keep a live session alive.

mod common;

use std::time::Duration;

use bytes::Bytes;
use r9842_server::ServerOptions;
use r9842_wire::{Feature, FrameType};

use common::{Client, constant, start_fixture, start_slow_fixture};

/// One idle authenticated session is reclaimed after `idle_timeout`, so the
/// only permit is available to the next client.
#[tokio::test]
async fn idle_sessions_release_their_connection_permit() {
    let options = ServerOptions {
        max_conns: 1,
        idle_timeout: Duration::from_millis(300),
        ..ServerOptions::default()
    };
    let fixture = start_fixture(constant(200, Bytes::from_static(b"ok")), options).await;

    // Hold the only permit: connect, complete HELLO, then send nothing.
    let _idle = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // Well past the deadline: the server must close the silent session and
    // release its permit.
    tokio::time::sleep(Duration::from_millis(550)).await;

    let second = tokio::time::timeout(
        Duration::from_secs(2),
        Client::connect(fixture.addr, &fixture.cert, Feature::NONE),
    )
    .await;
    assert!(
        second.is_ok(),
        "a silent session must release its max_conns permit after idle_timeout"
    );

    fixture.shutdown().await;
}

/// `PING` frames count as activity: a live session is not killed just because
/// the peer has no request in flight.
#[tokio::test]
async fn heartbeat_frames_keep_an_idle_session_alive() {
    let options = ServerOptions {
        max_conns: 1,
        idle_timeout: Duration::from_millis(500),
        ..ServerOptions::default()
    };
    let fixture = start_fixture(constant(200, Bytes::from_static(b"ok")), options).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // Stay connected for longer than idle_timeout while exchanging `PING`
    // frames with gaps shorter than the deadline.
    for nonce in 1..=4 {
        tokio::time::sleep(Duration::from_millis(180)).await;
        client.write_payload(&r9842_wire::Ping { nonce }).await;
        let frame = tokio::time::timeout(Duration::from_secs(2), client.read_frame())
            .await
            .expect("PONG must arrive before the idle timeout")
            .expect("the server must answer PING with PONG");
        assert_eq!(frame.frame_type, FrameType::Pong, "expected PONG");
    }

    // One more gap past the idle deadline with no frame: now the server closes
    // it and frees the permit.
    tokio::time::sleep(Duration::from_millis(650)).await;
    let second = tokio::time::timeout(
        Duration::from_secs(2),
        Client::connect(fixture.addr, &fixture.cert, Feature::NONE),
    )
    .await;
    assert!(
        second.is_ok(),
        "after the peer stops sending frames it must be reclaimed"
    );

    fixture.shutdown().await;
}

/// A slow response that outlives `idle_timeout` must not be killed while the
/// server is still writing response frames: outbound traffic is activity too.
#[tokio::test]
async fn a_streaming_response_outlives_the_client_idle_window() {
    let options = ServerOptions {
        max_conns: 1,
        idle_timeout: Duration::from_millis(200),
        ..ServerOptions::default()
    };
    let fixture = start_slow_fixture(
        Bytes::from_static(b"x"),
        8,
        Duration::from_millis(80),
        options,
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(
            1,
            [0x55; 32],
            "/v1/stream",
            Bytes::from_static(b"go"),
            r9842_wire::RequestFlags::NONE,
        )
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 200);
    let (chunks, written) = client.read_to_end().await;
    let body: usize = chunks.iter().map(Bytes::len).sum();
    assert_eq!(body, 8, "the whole stream must arrive");
    assert_eq!(written, 8);
    fixture.shutdown().await;
}
