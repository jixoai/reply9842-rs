//! End-to-end tests against a fake TLS tunnel server on loopback.
//!
//! Every test binds port 0, stops the fake server and the client listener at
//! the end, and asserts the port is no longer accepting connections.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use r9842_client::config::FeaturePolicy;
use r9842_client::events::{Event, EventSink, Record};
use r9842_client::{Client, Config, RouteConfig, TransportKind};
use r9842_wire::{Header, Headers};
use tokio::sync::Mutex;

use common::{FakeServer, RawResponse, Response, Step, assert_port_closed, raw_http};

/// Collects events for assertions.
#[derive(Default)]
struct CollectSink {
    events: Mutex<Vec<Event>>,
}

impl CollectSink {
    async fn snapshot(&self) -> Vec<Event> {
        self.events.lock().await.clone()
    }
}

impl EventSink for CollectSink {
    fn emit(&self, event: Event) {
        // `try_lock` keeps the sink non-blocking as the contract requires; a
        // contended lock drops the event, which tests tolerate because they
        // assert on the terminal record, not on every byte event.
        if let Ok(mut events) = self.events.try_lock() {
            events.push(event);
        }
    }
}

fn routes_for(server: SocketAddr) -> Vec<RouteConfig> {
    vec![RouteConfig {
        insecure: true,
        ..RouteConfig::direct("route-a", format!("127.0.0.1:{}", server.port()))
    }]
}

fn config_for(server: SocketAddr, features: FeaturePolicy, routes: Vec<RouteConfig>) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: format!("localhost:{}", server.port()),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features,
        history_dir: Default::default(),
        history_bytes: 0,
        local_addr: None,
        routes,
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

#[tokio::test]
async fn identity_response_streams_to_the_downstream() {
    let server = FakeServer::start(|_| {
        vec![Step::Respond(Response::ok(vec![
            Bytes::from_static(b"alpha"),
            Bytes::from_static(b"beta"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"alphabeta");

    let events = sink.snapshot().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Headed { status: 200, .. })),
        "missing Headed event: {events:?}"
    );
    let completed: Vec<&Record> = events
        .iter()
        .filter_map(|event| match event {
            Event::Completed { record } => Some(record),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1, "missing Completed event: {events:?}");
    let record = completed[0];
    assert_eq!(record.status, 200);
    assert_eq!(record.down_raw, 9);
    assert_eq!(record.route, "route-a");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    let request = &snapshot.requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(&request.body[..], b"{}");
    // `Host` is owned by the configured tunnel authority, never the client's
    // value; the client sent `localhost` without a port, and the tunnel gets
    // the full `server` authority.
    assert_eq!(
        request.headers.get("host"),
        Some(format!("localhost:{}", server.addr.port()).as_str())
    );
    assert_ne!(request.idem_key, [0u8; 32]);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn hop_by_hop_headers_are_stripped_and_duplicates_preserved() {
    let server =
        FakeServer::start(|_| vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))])
            .await
            .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\n\
         Host: localhost\r\n\
         Connection: keep-alive, x-drop-me\r\n\
         Keep-Alive: timeout=5\r\n\
         X-Drop-Me: gone\r\n\
         Proxy-Authorization: secret\r\n\
         TE: trailers\r\n\
         Trailer: x-t\r\n\
         Upgrade: h2\r\n\
         X-Multi: one\r\n\
         X-Multi: two\r\n\
         Content-Type: application/json\r\n\
         Content-Length: 2\r\n\
         \r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200);

    let snapshot = server.snapshot();
    let headers = &snapshot.requests[0].headers;
    let names: Vec<String> = headers
        .iter()
        .map(|header| header.name.to_ascii_lowercase())
        .collect();
    for hop in [
        "connection",
        "keep-alive",
        "x-drop-me",
        "proxy-authorization",
        "te",
        "trailer",
        "upgrade",
        "content-length",
    ] {
        assert!(
            !names.contains(&hop.to_owned()),
            "{hop} forwarded: {names:?}"
        );
    }
    assert_eq!(names, vec!["x-multi", "x-multi", "content-type", "host"]);
    assert_eq!(
        headers.get("host"),
        Some(format!("localhost:{}", server.addr.port()).as_str()),
        "Host must be the tunnel authority, not the client value"
    );
    let values: Vec<&str> = headers.get_all("x-multi").collect();
    assert_eq!(values, ["one", "two"]);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn absolute_form_targets_are_rejected() {
    let server =
        FakeServer::start(|_| vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))])
            .await
            .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response: RawResponse = raw_http(
        handle.local_addr(),
        "POST http://evil.example/v1/messages HTTP/1.1\r\nHost: evil.example\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 400, "raw: {:?}", response.raw);
    assert!(
        server.snapshot().requests.is_empty(),
        "tunnel must not see an absolute-form request"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn foreign_host_is_accepted_and_overwritten() {
    // The real deployment shape (and the 2026-12 pressure-test regression):
    // an agent talks to the local proxy at 127.0.0.1 but keeps its own
    // upstream `Host`. The client must not reject it; it must overwrite it
    // with the configured tunnel authority, exactly like the Go client.
    let server =
        FakeServer::start(|_| vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))])
            .await
            .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: api.anthropic.com\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"ok");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    let request = &snapshot.requests[0];
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(
        request.headers.get("host"),
        Some(format!("localhost:{}", server.addr.port()).as_str()),
        "the upstream must see the configured authority, not api.anthropic.com"
    );
    assert_eq!(
        request.headers.get_all("host").count(),
        1,
        "exactly one Host header must survive normalization"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn request_without_host_is_accepted() {
    // HTTP/1.1 clients normally send `Host`, but a harness or a malformed
    // client may not. The normalizer supplies the configured authority.
    let server =
        FakeServer::start(|_| vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))])
            .await
            .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    assert_eq!(
        snapshot.requests[0].headers.get("host"),
        Some(format!("localhost:{}", server.addr.port()).as_str())
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn oversized_body_gets_413_and_never_reaches_the_tunnel() {
    let server = FakeServer::start(|_| vec![])
        .await
        .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    // 32 MiB + 1 byte; sent in one chunk so hyper sees a Content-Length over
    // the cap before reading the whole body.
    let limit = r9842_client::MAX_REQUEST_BODY;
    let body = vec![b'x'; limit + 1];
    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    let response = raw_http(handle.local_addr(), &request)
        .await
        .expect("request completes");
    assert_eq!(response.status, 413, "raw: {:?}", response.raw);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn dropped_connection_sends_cancel_and_reports_failure() {
    // A head claiming 7 bytes while only 7 are sent without END: the downstream
    // sees a truncated body.
    let mut head = Response::ok(vec![]).head;
    head.body_len = 7;
    let server = FakeServer::start(move |_| {
        vec![Step::HoldForCancel(
            head.clone(),
            vec![Bytes::from_static(b"partial")],
        )]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            routes_for(server.addr),
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    // Read a bounded prefix and hang up: the body is truncated, which must
    // produce CANCEL(keep_upstream=1).
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(handle.local_addr())
        .await
        .expect("connect");
    stream
        .write_all(b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .expect("write request");
    let mut prefix = vec![0u8; 4096];
    let _ = stream.read(&mut prefix).await;
    drop(stream);

    // The fake server reads until CANCEL; wait for it to record one rather
    // than sleeping a fixed amount.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !server.snapshot().cancels.is_empty() {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let snapshot = server.snapshot();
    assert_eq!(
        snapshot.cancels.len(),
        1,
        "expected one CANCEL: {snapshot:?}"
    );
    assert!(snapshot.cancels[0].keep_upstream);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn route_policy_switches_after_failure() {
    // Route B is the fallback: the first connection is a dead port, the
    // second serves the response.
    let server = FakeServer::start(|_| {
        vec![Step::Respond(Response::ok(vec![Bytes::from_static(
            b"fallback",
        )]))]
    })
    .await
    .expect("fake server binds");

    // A definitely-closed port: bind and immediately drop the listener.
    let dead = {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        addr
    };

    let routes = vec![
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("dead", format!("127.0.0.1:{}", dead.port()))
        },
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("alive", format!("127.0.0.1:{}", server.addr.port()))
        },
    ];
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"fallback");

    let events = sink.snapshot().await;
    // The dead route fails before any head, so its `Started` already names the
    // alive route; the durable evidence is the terminal record plus the dead
    // route's failure count.
    let completed = events.iter().find_map(|event| match event {
        Event::Completed { record } => Some(record.clone()),
        _ => None,
    });
    let record = completed.expect("completed record");
    assert_eq!(record.route, "alive");
    assert!(record.err.is_empty(), "{record:?}");
    assert_eq!(server.snapshot().requests.len(), 1);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// A local source-address shortage on one route must not fail the request.
///
/// `EADDRNOTAVAIL` says the *host* could not bind, not that the other line is
/// bad. Before this regression test, the transient branch returned a 502
/// immediately even though a healthy route was configured — the Rust client
/// behaved worse than Go's `getConn`, which walks every route. The first route
/// is deliberately the broken one (equal prior weight, configuration order);
/// the request must succeed on the second.
#[cfg(feature = "bind-source")]
#[tokio::test]
async fn a_transient_local_dial_failure_falls_back_to_the_next_route() {
    // TEST-NET-1 is never assigned, so binding it deterministically fails.
    let unassigned: IpAddr = "192.0.2.1".parse().expect("literal parses");
    let server = FakeServer::start(|_| {
        vec![Step::Respond(Response::ok(vec![Bytes::from_static(
            b"fallback",
        )]))]
    })
    .await
    .expect("fake server binds");

    let routes = vec![
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct_bound(
                "bind-broken",
                format!("127.0.0.1:{}", server.addr.port()),
                unassigned,
            )
        },
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("alive", format!("127.0.0.1:{}", server.addr.port()))
        },
    ];
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"fallback");

    let events = sink.snapshot().await;
    let record = events
        .iter()
        .find_map(|event| match event {
            Event::Completed { record } => Some(record.clone()),
            _ => None,
        })
        .expect("completed record");
    assert_eq!(record.route, "alive");

    let snapshots = handle.route_snapshots();
    let broken = snapshots
        .iter()
        .find(|route| route.id == "bind-broken")
        .expect("broken route row");
    assert_eq!(
        broken.failure, 0,
        "a local bind shortage is not a route failure: {broken:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn gateway_failure_when_nothing_is_written() {
    let sink = Arc::new(CollectSink::default());
    // Every route points at a closed port; no tunnel ever answers.
    let dead = {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        addr
    };
    let routes = vec![RouteConfig {
        insecure: true,
        ..RouteConfig::direct("dead", format!("127.0.0.1:{}", dead.port()))
    }];
    let handle = Client::start(
        config_for(dead, FeaturePolicy::plain(), routes),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 502, "raw: {:?}", response.raw);

    let events = sink.snapshot().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Failed { record } if record.status == 502)),
        "expected a 502 failure event: {events:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
}

#[tokio::test]
async fn shutdown_drains_and_stops_listening() {
    let server =
        FakeServer::start(|_| vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))])
            .await
            .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink,
    )
    .await
    .expect("client starts");
    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn spawn_and_shutdown_from_a_runtime_thread() {
    let server =
        FakeServer::start(|_| vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))])
            .await
            .expect("fake server binds");
    let cfg = config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr));
    let sink: Arc<dyn EventSink> = Arc::new(r9842_client::NoopSink);
    let handle = r9842_client::spawn(cfg, sink).expect("spawn succeeds");
    let addr = handle.local_addr();
    assert_ne!(addr.port(), 0);
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn headers_preserve_duplicate_response_values() {
    let mut headers = Headers::new();
    headers.push_header(Header::new("Set-Cookie", "a=1"));
    headers.push_header(Header::new("Set-Cookie", "b=2"));
    headers.push_header(Header::new("X-Single", "v"));
    let server = FakeServer::start(move |_| {
        vec![Step::Respond(
            Response::ok(vec![Bytes::from_static(b"ok")]).with_headers(headers.clone()),
        )]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink,
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200);
    assert_eq!(response.header_all("set-cookie"), ["a=1", "b=2"]);
    assert_eq!(response.header("x-single"), Some("v"));

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn head_committed_then_reset_never_reissues_on_another_route() {
    // Route A sends a 200 head and dies before its first chunk. The client has
    // already handed that head to hyper, so a retry on route B would append B's
    // body to A's 200 status. The only honest outcome is an aborted body.
    let server_b = FakeServer::start(|_| {
        vec![Step::Respond(Response::ok(vec![Bytes::from_static(
            b"different-body",
        )]))]
    })
    .await
    .expect("server B binds");
    let server_a = FakeServer::start(move |_| {
        let mut header_set = Headers::new();
        header_set.push("content-type", "text/event-stream");
        vec![Step::ResetAfterHead(r9842_wire::ResponseHead {
            request_id: 1,
            status: 200,
            flags: r9842_wire::ResponseFlags::NONE,
            encoding: r9842_wire::ResponseEncoding::Identity,
            body_len: 14,
            headers: header_set,
        })]
    })
    .await
    .expect("server A binds");
    let _ = &server_b;

    let routes = vec![
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("a", format!("127.0.0.1:{}", server_a.addr.port()))
        },
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("b", format!("127.0.0.1:{}", server_b.addr.port()))
        },
    ];
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server_a.addr, FeaturePolicy::plain(), routes),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    // The head is legitimate (A sent it), but the body must be aborted: no
    // clean chunked terminator and no content from route B.
    assert!(
        response.raw.is_empty() || !response.raw.windows(5).any(|window| window == b"0\r\n\r\n"),
        "the body must not end cleanly: {:?}",
        response.raw
    );
    assert!(
        !response.body.windows(14).any(|w| w == b"different-body"),
        "route B's body must never follow route A's 200: {:?}",
        response.raw
    );
    assert_eq!(
        server_b.snapshot().requests.len(),
        0,
        "no re-issue may reach another route once the head was delivered"
    );
    assert_eq!(server_a.snapshot().requests.len(), 1);

    let events = sink.snapshot().await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Completed { .. })),
        "a truncated response must never be Completed: {events:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server_a.stop().await;
    server_b.stop().await;
}

/// Local API key: no key configured preserves the existing unauthenticated
/// behavior (all other e2e tests run with `local_api_key = None`), while a
/// configured key gates the listener and never reaches the tunnel.
#[tokio::test]
async fn local_api_key_auth_gates_requests_and_is_never_forwarded() {
    let server = FakeServer::start(|_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());

    let mut cfg = config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr));
    cfg.local_api_key = Some("local-secret-key".to_owned());
    cfg.inject_headers = vec![
        (
            "Authorization".to_owned(),
            "Bearer upstream-secret".to_owned(),
        ),
        ("x-api-key".to_owned(), "upstream-key".to_owned()),
    ];
    let handle = Client::start(cfg, sink.clone())
        .await
        .expect("client starts");
    let addr = handle.local_addr();

    // Missing key -> 401 with a fixed body that never echoes the expected key.
    let response = raw_http(
        addr,
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 401, "raw: {:?}", response.raw);
    assert_eq!(
        response.body,
        b"unauthorized: invalid or missing local API key".to_vec()
    );
    assert!(
        !response
            .raw
            .windows(b"local-secret-key".len())
            .any(|w| w == b"local-secret-key"),
        "401 body must not echo the expected key: {:?}",
        response.raw
    );

    // Wrong key -> 401.
    let response = raw_http(
        addr,
        "POST /v1/messages HTTP/1.1\r\nAuthorization: Bearer wrong-key\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 401, "raw: {:?}", response.raw);

    // No key has reached the tunnel yet.
    assert!(
        server.snapshot().requests.is_empty(),
        "unauthenticated requests must never reach the tunnel"
    );

    // Bearer (case-insensitive scheme) accepted; upstream receives injected
    // headers and never the local key.
    let response = raw_http(
        addr,
        "POST /v1/messages HTTP/1.1\r\nAuthorization: bearer local-secret-key\r\nX-Custom: keep\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"ok");

    // x-api-key accepted too.
    let response = raw_http(
        addr,
        "POST /v1/messages HTTP/1.1\r\nx-api-key: local-secret-key\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"ok");

    let requests = server.snapshot().requests;
    assert_eq!(
        requests.len(),
        2,
        "only the two authorized requests reach the tunnel"
    );
    for request in &requests {
        assert_eq!(
            request.headers.get("authorization"),
            Some("Bearer upstream-secret"),
            "injected upstream Authorization must be present"
        );
        assert_eq!(
            request.headers.get("x-api-key"),
            Some("upstream-key"),
            "injected upstream x-api-key must be present"
        );
        for header in request.headers.iter() {
            assert!(
                !header.value.contains("local-secret-key"),
                "local key leaked upstream in {}: {:?}",
                header.name,
                header.value
            );
        }
    }
    assert_eq!(requests[0].headers.get("x-custom"), Some("keep"));

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// When no local key is configured, incoming credential headers pass through
/// unchanged (and injected headers, if any, still apply).
#[tokio::test]
async fn no_local_api_key_preserves_credential_passthrough() {
    let server = FakeServer::start(|_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nAuthorization: Bearer client-value\r\nx-api-key: client-key\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);

    let requests = server.snapshot().requests;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get("authorization"),
        Some("Bearer client-value")
    );
    assert_eq!(requests[0].headers.get("x-api-key"), Some("client-key"));

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn short_body_with_end_is_aborted_as_a_protocol_error() {
    // body_len=18 but only "abc" plus an END claiming 3 arrive: the END
    // matches what was produced, so only the declared body_len reveals the
    // truncation. The downstream must see an aborted body, not a short 200.
    let server = FakeServer::start(|_| {
        let mut header_set = Headers::new();
        header_set.push("content-type", "text/plain");
        vec![Step::Respond(Response {
            head: r9842_wire::ResponseHead {
                request_id: 1,
                status: 200,
                flags: r9842_wire::ResponseFlags::NONE,
                encoding: r9842_wire::ResponseEncoding::Identity,
                body_len: 18,
                headers: header_set,
            },
            chunks: vec![Bytes::from_static(b"abc")],
        })]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), routes_for(server.addr)),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert!(
        response.raw.is_empty() || !response.raw.windows(5).any(|window| window == b"0\r\n\r\n"),
        "a short response must not end cleanly: {:?}",
        response.raw
    );
    let events = sink.snapshot().await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Completed { .. })),
        "a short response must never be Completed: {events:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}
