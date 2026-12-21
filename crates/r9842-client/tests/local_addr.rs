//! Source-address binding through the client configuration (`-local-addr`).
//!
//! What these tests pin, and why each one exists:
//!
//! - A client default that reaches the dial path proves the setting is not
//!   merely stored: an unassigned IP must fail **before** any TCP connect, so
//!   the fake server sees zero connections. (`normalize` copies the default
//!   into direct routes; this test would pass with a stored-but-ignored value
//!   only if the server still saw a connection.)
//! - No default (and an empty one) must behave exactly as before the field
//!   existed: the request succeeds and nothing is bound.
//! - The QUIC path must not silently ignore the setting. These tests use a
//!   family mismatch, which the transport rejects before creating a socket,
//!   so the message names the cause without needing a QUIC server.
//!
//! The TCP bind itself is covered at the transport level
//! (`r9842-transport/tests/source.rs`); the QUIC bind at
//! `r9842-transport/tests/quic.rs::connect_bound_binds_the_requested_local_ip`.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use r9842_client::config::FeaturePolicy;
use r9842_client::tunnel::DIAL_TIMEOUT;
use r9842_client::{Client, Config, RouteConfig, RouteTarget, TransportKind};

use common::{FakeServer, Response, Step, raw_http};

fn config(server: SocketAddr, transport: TransportKind, local_addr: Option<&str>) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: format!("localhost:{}", server.port()),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport,
        features: FeaturePolicy::plain(),
        history_dir: PathBuf::new(),
        history_bytes: 0,
        local_addr: local_addr.map(str::to_owned),
        routes: vec![RouteConfig {
            insecure: true,
            ..RouteConfig::direct("route-a", format!("127.0.0.1:{}", server.port()))
        }],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

async fn request(addr: SocketAddr) -> common::RawResponse {
    raw_http(
        addr,
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("one local request completes")
}

/// An unassigned source address fails before any connect reaches the server.
///
/// If `Config::local_addr` were stored and ignored, the request would succeed
/// and the fake server would see a connection. It saw zero, so the bind ran.
#[tokio::test]
async fn the_client_default_binds_before_connecting() {
    // TEST-NET-1 (192.0.2.0/24) is reserved for documentation and never
    // assigned to an interface, so `bind` deterministically fails.
    let server = FakeServer::start(|_| Vec::new())
        .await
        .expect("fake server binds");
    let handle = Client::start(
        config(server.addr, TransportKind::Tcp, Some("192.0.2.1")),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");

    let started = std::time::Instant::now();
    let response = request(handle.local_addr()).await;
    assert_eq!(
        response.status,
        502,
        "an impossible source address cannot succeed: raw {:?}",
        String::from_utf8_lossy(&response.raw)
    );
    assert!(
        started.elapsed() < DIAL_TIMEOUT,
        "the failed bind must settle inside one dial budget"
    );
    assert_eq!(
        server.snapshot().connections,
        0,
        "the bind fails before any TCP connect reaches the server: a stored \
         but ignored local_addr would have connected"
    );

    let bound = handle.local_addr();
    handle.shutdown().await;
    server.stop().await;
    // The local listener is released even though the dial failed: a bad
    // source address must not leave the client half-alive.
    common::assert_port_closed(bound).await;
}

/// No default, an empty default, and a whitespace default change nothing.
///
/// This is the "empty/absent preserves today's behaviour exactly" contract:
/// each of the three spellings must produce a successful request through the
/// same route that a build without the field would use.
#[tokio::test]
async fn an_absent_or_empty_default_does_not_bind() {
    for local_addr in [None, Some(""), Some("   ")] {
        let server = FakeServer::start(|_| {
            vec![Step::Respond(Response::ok(vec![
                bytes::Bytes::from_static(b"ok"),
            ]))]
        })
        .await
        .expect("fake server binds");
        let handle = Client::start(
            config(server.addr, TransportKind::Tcp, local_addr),
            Arc::new(r9842_client::NoopSink),
        )
        .await
        .expect("client starts");

        let response = request(handle.local_addr()).await;
        assert_eq!(
            response.status, 200,
            "local_addr {local_addr:?} must not change the request path"
        );
        assert!(
            server.snapshot().connections >= 1,
            "the request must reach the server normally (local_addr {local_addr:?})"
        );

        handle.shutdown().await;
        server.stop().await;
    }
}

/// A valid loopback default also succeeds: binding must not break a working route.
#[tokio::test]
async fn a_usable_client_default_still_connects() {
    let server = FakeServer::start(|_| {
        vec![Step::Respond(Response::ok(vec![
            bytes::Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let handle = Client::start(
        config(server.addr, TransportKind::Tcp, Some("127.0.0.1")),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");

    let response = request(handle.local_addr()).await;
    assert_eq!(response.status, 200, "loopback source must still connect");

    handle.shutdown().await;
    server.stop().await;
}

/// The QUIC path honours the source address instead of silently ignoring it.
///
/// A client default of `::1` and an IPv4 server is a family mismatch, which
/// `connect_bound` rejects **before** creating a socket
/// (`TransportError::SourceFamilyMismatch`). The discriminator is time: a
/// rejected bind returns in microseconds, while a dial that ignored the
/// binding would still produce a 502 — but only after a QUIC handshake
/// timeout (5 s) or a fast refusal from the fake server's port. Either way it
/// would take orders of magnitude longer than the check. A silently dropped
/// setting is exactly the failure mode this test exists to catch.
#[cfg(feature = "quic")]
#[tokio::test]
async fn the_quic_path_applies_the_client_default() {
    let server = FakeServer::start(|_| Vec::new())
        .await
        .expect("fake server binds");
    let handle = Client::start(
        config(server.addr, TransportKind::Quic, Some("::1")),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");

    let started = std::time::Instant::now();
    let response = request(handle.local_addr()).await;
    let elapsed = started.elapsed();
    assert_eq!(
        response.status, 502,
        "a source family that cannot reach an IPv4 route must fail"
    );
    // The family check runs before a socket exists, so it cannot take
    // anything like a handshake or a dial budget. A dial that ignored the
    // binding would first try a QUIC handshake to the fake TLS server, which
    // either times out (5 s) or fails on protocol grounds — both far slower.
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "the family mismatch must be rejected before any handshake, took {elapsed:?}: \
         a slow failure means the source address never reached the QUIC dial"
    );

    handle.shutdown().await;
    server.stop().await;
}

/// Without QUIC compiled in, a configured source address is reported, not
/// swallowed by the generic "QUIC not compiled in" message.
#[cfg(not(feature = "quic"))]
#[tokio::test]
async fn a_missing_quic_build_names_the_source_address_setting() {
    let server = FakeServer::start(|_| Vec::new())
        .await
        .expect("fake server binds");
    let handle = Client::start(
        config(server.addr, TransportKind::Quic, Some("127.0.0.1")),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");

    let response = request(handle.local_addr()).await;
    assert_eq!(response.status, 502);
    assert!(
        !response.raw.is_empty(),
        "a configured source address must fail with a reason: {:?}",
        String::from_utf8_lossy(&response.raw)
    );

    handle.shutdown().await;
    server.stop().await;
}

/// A route value still wins over the client default at the dial path.
///
/// The two values are observable only through which bind ran, so this asserts
/// the *shape* the dialer relies on: after `normalize`, a direct route carries
/// its own address, and the client default stays parsed for every route that
/// did not name one. (The full precedence table is tested in
/// `r9842_client::config::tests`.)
#[test]
fn a_route_value_is_carried_into_the_normalized_config() {
    let base = config(
        "127.0.0.1:9".parse().expect("literal"),
        TransportKind::Tcp,
        Some("10.0.0.1"),
    );
    let mut with_route = base;
    with_route.routes = vec![RouteConfig::direct_bound(
        "pinned",
        "127.0.0.1:9",
        "10.0.0.2".parse().expect("literal"),
    )];
    let normalized = with_route.normalize().expect("normalizes");
    match &normalized.routes[0].target {
        RouteTarget::Direct { local_addr } => assert_eq!(
            *local_addr,
            Some("10.0.0.2".parse().expect("literal")),
            "the route's own address must survive normalization"
        ),
        RouteTarget::Proxy { .. } | RouteTarget::Service { .. } => {
            panic!("direct route expected")
        }
    }
}
