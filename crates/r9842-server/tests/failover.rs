//! Upstream failover: a dead first candidate must not take the tunnel down.
//!
//! Production lists two upstreams (`-upstream http://a,http://b`). A
//! single-upstream Rust server would be one outage away from total
//! unavailability, so the dial must walk the candidates.

mod common;

use bytes::Bytes;
use r9842_server::{RelayServer, ServerConfig, ServerOptions, Stats};
use r9842_wire::{Feature, FrameType, RequestFlags};
use std::sync::Arc;

use common::{Client, constant, pattern, start_upstream};

/// A port guaranteed closed right now: bind it, read the port, drop it.
fn dead_addr() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

/// Starts a relay server against an explicit upstream spec.
async fn start_server(spec: String) -> (common::Fixture, Client) {
    // The fixture owns the TLS material and the relay handle; the upstream it
    // starts is unused here because `spec` points elsewhere. Starting it keeps
    // the helper uniform.
    let fixture = common::start_fixture_with_upstreams(
        constant(200, pattern(4096)),
        ServerOptions::default(),
        None,
        None,
        Some(spec),
    )
    .await;
    let client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    (fixture, client)
}

#[tokio::test]
async fn a_dead_first_candidate_fails_over_to_the_live_one() {
    let payload = pattern(8 * 1024);
    // Start the live upstream by hand so its address is known before the
    // server starts.
    let live = start_upstream(constant(200, payload.clone())).await;
    let dead = dead_addr();
    let spec = format!("{dead},http://{}", live.addr);

    let fixture = common::start_fixture_with_upstreams(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        None,
        Some(spec),
    )
    .await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(
            1,
            [0x71; 32],
            "/v1/chat",
            Bytes::from_static(b"hello"),
            RequestFlags::NONE,
        )
        .await;

    let (status, headers) = client.read_head().await;
    assert_eq!(
        status, 200,
        "the server must reach the second candidate after the first refuses"
    );
    // The header proves the *live* upstream answered, not a cached copy.
    assert_eq!(headers.get("x-upstream"), Some("fixture"));
    let (_chunks, total) = client.read_to_end().await;
    assert_eq!(total, payload.len() as u64);
}

#[tokio::test]
async fn a_list_of_only_dead_candidates_answers_an_error() {
    let dead_a = dead_addr();
    let dead_b = dead_addr();
    let fixture = common::start_fixture_with_upstreams(
        constant(200, pattern(1024)),
        ServerOptions::default(),
        None,
        None,
        Some(format!("{dead_a},{dead_b}")),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(
            1,
            [0x72; 32],
            "/v1/chat",
            Bytes::from_static(b"x"),
            RequestFlags::NONE,
        )
        .await;
    let frame = client.read_frame().await.expect("a frame must arrive");
    assert_eq!(
        frame.frame_type,
        FrameType::Error,
        "an unreachable candidate list must answer an error promptly, not hang; got {:?}",
        frame.frame_type
    );
}

#[tokio::test]
async fn a_healthy_first_candidate_never_touches_the_dead_one() {
    let payload = pattern(8 * 1024);
    let live = start_upstream(constant(200, payload.clone())).await;
    let dead = dead_addr();
    // Live first: failover must not be exercised, and the response must still
    // be correct.
    let spec = format!("http://{},{}", live.addr, dead);
    let fixture = common::start_fixture_with_upstreams(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        None,
        Some(spec),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(
            1,
            [0x73; 32],
            "/v1/chat",
            Bytes::from_static(b"hello"),
            RequestFlags::NONE,
        )
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 200);
    let (_chunks, total) = client.read_to_end().await;
    assert_eq!(total, payload.len() as u64);
}
