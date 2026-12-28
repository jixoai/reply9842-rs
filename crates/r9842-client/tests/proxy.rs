//! Proxy-path dial attribution (#22).
//!
//! A routing proxy can answer `CONNECT 200` and then fail to
//! carry the flow to the target: the TLS handshake receives no bytes. Without
//! attribution the client reports that as `protocol violation: TLS handshake
//! timed out after 5s`, which reads like a server or certificate fault. These
//! tests pin the proxy route's own error and the direct route's unchanged one.
//!
//! The fake proxy here is a bare `TcpListener` rather than the suite's
//! `common::FakeServer`: that helper speaks the v3 frame protocol, and this
//! test's server role is HTTP `CONNECT` plus a dead end.
//!
//! Target-DNS attribution (proxy vs direct) is pinned by `tunnel.rs`'s unit
//! test `target_dns_failures_are_attributed_by_route_kind_not_as_protocol_violations`
//! instead of a full dial here: `RoutePool::take` plus a `.invalid` target
//! depended on how the **host** resolver fails, and on the Linux CI runner it
//! did not fail inside the dial budget (the proxy case even resolved and
//! reached the proxy). That is environment behaviour, not product behaviour.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use r9842_client::RouteConfig;
use r9842_client::TransportKind;
use r9842_client::config::{Config, FeaturePolicy};
use r9842_client::error::{SessionError, SessionErrorExt};
use r9842_client::session::DEFAULT_HEAD_TIMEOUT;
use r9842_client::tunnel::RoutePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

mod common;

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
        local_api_key: None,
        transport: TransportKind::Tcp,
        features: FeaturePolicy::resume_only(),
        history_dir: PathBuf::new(),
        history_bytes: 0,
        local_addr: None,
        routes: vec![route.clone()],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

/// Accepts one proxy connection, answers `CONNECT 200`, and closes without
/// forwarding a byte — a `MATCH`-into-a-node-that-cannot-reach-the-port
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
    let route = proxy_route(proxy_addr, "127.0.0.1:28443");
    let cfg = config_for(&route);
    let pool = RoutePool::with_limits(1, PROXY_TARGET_TIMEOUT);

    let error = pool
        .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
        .await
        .err()
        .expect("a dead-end proxy cannot complete a session");
    let head = proxy.await.expect("proxy task joins");
    assert!(
        head.starts_with("CONNECT 127.0.0.1:28443 HTTP/1.1\r\n"),
        "unexpected CONNECT request: {head:?}"
    );

    let SessionError::ProxyTunnel { message, hint } = &error else {
        panic!("expected ProxyTunnel, got {error:?}");
    };
    // The short line: what was observed. It fits a narrow row and never calls
    // itself a protocol violation.
    assert!(
        message.contains("proxy CONNECT to 127.0.0.1:28443"),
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

/// A proxy that is not running is attributed to the proxy (#23 item 1).
///
/// This is the case the GUI's own route hint anticipates ("the proxy must run on
/// 127.0.0.1:3128 before enabling it"), and the most common failure on that route. Before
/// #23 the client reported a bare TCP error (`Connection refused (os error
/// 61)`), which names no proxy; `shortError` cut it and `failureCause` filed
/// it under 「其它」. The error must now be a `Proxy` and its text must name
/// both the proxy and the fact that it is a proxy.
#[tokio::test]
async fn a_proxy_that_is_not_running_is_a_proxy_error_naming_the_proxy() {
    // Bind, learn the port, close: nothing listens there afterwards.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    drop(listener);

    let route = proxy_route(proxy_addr, "127.0.0.1:28443");
    let cfg = config_for(&route);
    let pool = RoutePool::with_limits(1, PROXY_TARGET_TIMEOUT);

    let error = pool
        .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
        .await
        .err()
        .expect("a stopped proxy cannot complete a session");
    let text = error.summary();
    assert!(
        matches!(error, SessionError::Proxy(_)),
        "a refused proxy is a proxy fault, got {error:?}"
    );
    assert!(text.starts_with("proxy error: "), "{text}");
    assert!(
        text.contains(&proxy_addr.to_string()),
        "the message must name the proxy address: {text}"
    );
    assert!(text.contains("the proxy"), "{text}");
    assert!(
        !text.contains("protocol violation"),
        "nothing was parsed off the wire: {text}"
    );
}

/// A `407` from the proxy is a proxy **refusal**, and the client's record text
/// carries both ends (target and proxy), so two proxy routes differ.
#[tokio::test]
async fn a_proxy_407_is_a_proxy_refusal_naming_both_ends() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut client, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut client).await;
        client
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                  Proxy-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let route = proxy_route(proxy_addr, "127.0.0.1:28443");
    let cfg = config_for(&route);
    let pool = RoutePool::with_limits(1, PROXY_TARGET_TIMEOUT);
    let error = pool
        .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
        .await
        .err()
        .expect("a 407 cannot complete a session");
    let text = error.summary();
    assert!(matches!(error, SessionError::Proxy(_)), "{error:?}");
    assert!(text.contains("407"), "{text}");
    assert!(text.contains("requires authentication"), "{text}");
    assert!(text.contains("127.0.0.1:28443"), "{text}");
    assert!(text.contains(&proxy_addr.to_string()), "{text}");
    assert!(!text.contains("protocol violation"), "{text}");
    server.await.expect("proxy task joins");
}

/// A proxy URL this build cannot parse is the **proxy route's** configuration
/// fault, and it must not print `protocol violation:` (#23 review, m2).
///
/// `dial_tcp` wrapped `ProxySpec::parse`'s `TransportError::Config` as
/// `SessionError::Protocol`, so a typo in 设置 read as a session-frame
/// violation:
///
/// ```text
/// protocol violation: invalid transport configuration: proxy URL must start
/// with http://, socks5:// or socks5h://: 127.0.0.1:3128
/// ```
///
/// It is now `SessionError::Proxy`: the `proxy error:` prefix says which
/// route's field is at fault, and the parser's own `invalid transport
/// configuration: …` sentence stays inside the text, where the GUI's failure
/// buckets read it as 配置 (that phrase is tested ahead of the prefix).
#[tokio::test]
async fn a_bad_proxy_url_is_a_proxy_error_not_a_protocol_violation() {
    // No scheme: `ProxySpec::parse` rejects it before any socket is opened.
    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::proxy("proxy-route", "127.0.0.1:28443", "127.0.0.1:3128")
    };
    let cfg = config_for(&route);
    let pool = RoutePool::with_limits(1, PROXY_TARGET_TIMEOUT);
    let error = pool
        .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
        .await
        .err()
        .expect("an unparsable proxy URL cannot complete a session");
    let text = error.summary();
    assert!(
        !text.contains("protocol violation"),
        "a configuration refusal is not a frame violation: {text}"
    );
    assert!(matches!(error, SessionError::Proxy(_)), "{error:?}");
    assert!(text.starts_with("proxy error: "), "{text}");
    // The parser's sentence survives inside the wrapper: the GUI reads it as
    // 配置 rather than 连接, and a reader learns which field to fix.
    assert!(text.contains("invalid transport configuration"), "{text}");
    assert!(text.contains("proxy URL"), "{text}");
}

/// A working local HTTP CONNECT proxy forwards a full v3 client request to a
/// FakeServer: proxy mode is not just error attribution, the data path works.
#[tokio::test]
async fn proxy_route_carries_a_request_through_a_working_connect_proxy() {
    use r9842_client::Client;
    use tokio::io::AsyncWriteExt as _;

    let server = common::FakeServer::start(|_| {
        vec![common::Step::Respond(common::Response::ok(vec![
            bytes::Bytes::from_static(b"via-proxy"),
        ]))]
    })
    .await
    .expect("fake server binds");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target = server.addr;
    let proxy_task = tokio::spawn(async move {
        let (mut client, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut client).await;
        assert!(
            head.starts_with("CONNECT tunnel.invalid-test-host:28443 HTTP/1.1\r\n"),
            "unexpected CONNECT: {head:?}"
        );
        let mut upstream = tokio::net::TcpStream::connect(target).await.unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    // The configured server is a hostname this machine cannot resolve: the
    // proxy route must hand the authority to the proxy (remote DNS) instead
    // of resolving locally first.
    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::proxy(
            "via-proxy",
            "tunnel.invalid-test-host:28443",
            format!("http://{proxy_addr}"),
        )
    };
    let handle = Client::start(
        config_for(&route),
        std::sync::Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");
    let response = common::raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"via-proxy");
    assert_eq!(server.snapshot().requests.len(), 1);
    handle.shutdown().await;
    server.stop().await;
    let _ = proxy_task.await;
}
