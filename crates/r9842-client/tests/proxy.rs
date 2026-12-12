//! Proxy-path dial attribution (#22).
//!
//! A routing proxy such as Clash can answer `CONNECT 200` and then fail to
//! carry the flow to the target: the TLS handshake receives no bytes. Without
//! attribution the client reports that as `protocol violation: TLS handshake
//! timed out after 5s`, which reads like a server or certificate fault. These
//! tests pin the proxy route's own error and the direct route's unchanged one.
//!
//! The fake proxy here is a bare `TcpListener` rather than the suite's
//! `common::FakeServer`: that helper speaks the v3 frame protocol, and this
//! test's server role is HTTP `CONNECT` plus a dead end.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use r9842_client::RouteConfig;
use r9842_client::TransportKind;
use r9842_client::config::{Config, FeaturePolicy};
use r9842_client::error::SessionError;
use r9842_client::session::DEFAULT_HEAD_TIMEOUT;
use r9842_client::tunnel::RoutePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PROXY_TARGET_TIMEOUT: Duration = Duration::from_millis(500);

/// Reads the proxy request head byte by byte, like a real proxy must, so the
/// client is not left waiting for a partial line.
async fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).await.unwrap();
        assert!(read > 0, "client closed before sending CONNECT");
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

fn proxy_route(proxy_addr: SocketAddr, server: &str) -> RouteConfig {
    RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::proxy("proxy-route", server, format!("http://{proxy_addr}"))
    }
}

fn config_for(route: &RouteConfig) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: route.server.clone(),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        transport: TransportKind::Tcp,
        features: FeaturePolicy::resume_only(),
        history_dir: PathBuf::new(),
        history_bytes: 0,
        local_addr: None,
        routes: vec![route.clone()],
        secrets: Arc::new(|| None),
    }
}

/// Accepts one proxy connection, answers `CONNECT 200`, and closes without
/// forwarding a byte — the Clash `MATCH`-into-a-node-that-cannot-reach-the-port
/// failure, reduced to its observable shape.
async fn start_dead_end_proxy() -> (SocketAddr, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut client, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut client).await;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        // Dropping `client` here is the failure: no TLS bytes are ever relayed.
        drop(client);
        head
    });
    (addr, server)
}

/// A proxy that acknowledges `CONNECT` and then closes yields the dedicated
/// proxy-path error, and no `protocol violation:` prefix.
#[tokio::test]
async fn a_proxy_that_acknowledges_connect_and_closes_is_a_proxy_tunnel_error() {
    let (proxy_addr, proxy) = start_dead_end_proxy().await;
    let route = proxy_route(proxy_addr, "127.0.0.1:28444");
    let cfg = config_for(&route);
    let pool = RoutePool::with_limits(1, PROXY_TARGET_TIMEOUT);

    let error = pool
        .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
        .await
        .err()
        .expect("a dead-end proxy cannot complete a session");
    let head = proxy.await.expect("proxy task joins");
    assert!(
        head.starts_with("CONNECT 127.0.0.1:28444 HTTP/1.1\r\n"),
        "unexpected CONNECT request: {head:?}"
    );

    let SessionError::ProxyTunnel { message, hint } = &error else {
        panic!("expected ProxyTunnel, got {error:?}");
    };
    // The short line: what was observed. It fits a narrow row and never calls
    // itself a protocol violation.
    assert!(
        message.contains("proxy CONNECT to 127.0.0.1:28444"),
        "{message}"
    );
    assert!(message.contains("no TLS handshake followed"), "{message}");
    assert!(!message.contains("protocol violation"), "{message}");
    assert!(
        !message.contains("not a server or certificate failure"),
        "CONNECT 200 does not prove the target was reached: {message}"
    );
    // The long explanation: several causes and a verification order, not one
    // asserted cause. It is the hint (diagnostics), never the record column.
    assert!(
        hint.contains("does not prove the flow reached the target"),
        "{hint}"
    );
    assert!(hint.contains("target port is closed"), "{hint}");
    assert!(hint.contains("extra hop"), "{hint}");
    assert!(hint.contains("something on the path resets"), "{hint}");
    assert!(
        hint.contains("Check in this order: (1) dial the same target with a direct route"),
        "the direct dial must be the first verification step: {hint}"
    );
    assert!(
        hint.contains("IP-CIDR,127.0.0.1/32,DIRECT"),
        "an IP target gets an IP-CIDR rule: {hint}"
    );
    // The error's Display keeps both paragraphs, so a non-record consumer
    // (the CLI probe, a log) still sees the explanation.
    let text = error.to_string();
    assert_eq!(text, format!("{message}\n{hint}"));
}

/// The direct path must never acquire the proxy attribution: a server that
/// accepts TCP and never answers the ClientHello is a plain dial timeout (the
/// transport's own wording at its 5 s deadline; here the compressed pool
/// budget cuts the dial first, so the phase is `dial`). The unit test in
/// `tunnel.rs` pins the exact old text for the transport level.
#[tokio::test]
async fn a_direct_handshake_timeout_is_never_a_proxy_tunnel_error() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let target = listener.local_addr().unwrap();
    let hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });

    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::direct("direct", format!("127.0.0.1:{}", target.port()))
    };
    let cfg = config_for(&route);
    let pool = RoutePool::with_limits(1, PROXY_TARGET_TIMEOUT);

    let error = pool
        .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
        .await
        .err()
        .expect("a silent server cannot complete a session");
    assert!(
        !matches!(error, SessionError::ProxyTunnel { .. }),
        "a direct dial has no proxy to blame: {error:?}"
    );
    assert!(
        matches!(error, SessionError::Timeouts { phase: "dial" }),
        "{error:?}"
    );

    hold.abort();
    let _ = hold.await;
}
