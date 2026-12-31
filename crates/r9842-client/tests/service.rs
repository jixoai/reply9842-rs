//! Service-direct route (`RouteTarget::Service`) integration tests.
//!
//! A service route speaks ordinary HTTPS (ALPN `http/1.1`) to the upstream
//! instead of the reply9842 tunnel. These tests bind a loopback TLS HTTP/1.1
//! server with a self-signed certificate (`insecure: true` on the route) and
//! prove the kernel forwards the normalized request, returns the response, and
//! fails over from a dead tunnel route to the service line.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::BodyExt;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse};
use hyper_util::rt::TokioIo;
use r9842_client::config::FeaturePolicy;
use r9842_client::events::{Event, EventSink, Record};
use r9842_client::{Client, Config, RouteConfig, TransportKind};
use rustls::ServerConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_rustls::TlsAcceptor;

/// What the loopback service saw.
#[derive(Debug, Clone, Default)]
struct SeenRequest {
    method: String,
    path: String,
    host: Option<String>,
    authorization: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct ServiceServer {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ServiceServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_service_server() -> ServiceServer {
    start_service_server_with_status(200).await
}

/// Same as [`start_service_server`], but replies with `status`: 400 carries
/// `X-Magpie-Dictionary-Miss: 1` and the body a real Magpie miss would return.
async fn start_service_server_with_status(status: u16) -> ServiceServer {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_der = cert.der().clone();
    let key_der = rustls::pki_types::PrivateKeyDer::try_from(key_pair.serialize_der()).unwrap();
    let mut server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_config));

    let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<SeenRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);

    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let seen = Arc::clone(&seen_task);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let io = TokioIo::new(tls);
                let service = service_fn(move |req: HttpRequest<hyper::body::Incoming>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        let method = req.method().to_string();
                        let path = req
                            .uri()
                            .path_and_query()
                            .map(|p| p.as_str().to_owned())
                            .unwrap_or_else(|| req.uri().path().to_owned());
                        let mut host = None;
                        let mut authorization = None;
                        let mut headers = Vec::new();
                        for (name, value) in req.headers() {
                            let text = value.to_str().unwrap_or_default().to_owned();
                            headers.push((name.as_str().to_owned(), text.clone()));
                            if name.as_str() == "host" {
                                host = Some(text.clone());
                            }
                            if name.as_str() == "authorization" {
                                authorization = Some(text);
                            }
                        }
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes().to_vec())
                            .unwrap_or_default();
                        seen.lock().await.push(SeenRequest {
                            method: method.clone(),
                            path: path.clone(),
                            host,
                            authorization,
                            headers,
                            body,
                        });
                        let response = if status == 400 {
                            HttpResponse::builder()
                                .status(400)
                                .header("content-type", "text/plain")
                                .header("x-magpie-dictionary-miss", "1")
                                .header("x-magpie-kept-body", ":AQIDBA==:")
                                .body(http_body_util::Full::new(bytes::Bytes::from_static(
                                    b"magpie doesn't hold the dictionary",
                                )))
                                .unwrap()
                        } else {
                            HttpResponse::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .header("x-service-line", "yes")
                                .header("x-magpie-kept-body", ":b25l:")
                                .header("x-magpie-kept-body", ":dHdv:")
                                .header("content-encoding", "dcz")
                                .body(http_body_util::Full::new(bytes::Bytes::from_static(
                                    b"{\"served\":\"service\"}",
                                )))
                                .unwrap()
                        };
                        Ok::<_, std::convert::Infallible>(response)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, service)
                    .await;
            });
        }
    });

    ServiceServer { addr, seen, task }
}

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
        if let Ok(mut events) = self.events.try_lock() {
            events.push(event);
        }
    }
}

fn base_config(routes: Vec<RouteConfig>) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: "localhost".to_owned(),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features: FeaturePolicy::plain(),
        history_dir: Default::default(),
        history_bytes: 0,
        local_addr: None,
        routes,
        inject_headers: vec![("x-injected".to_owned(), "from-config".to_owned())],
        secrets: Arc::new(|| None),
    }
}

async fn raw_http(addr: SocketAddr, request: &str) -> Vec<u8> {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
    out
}

#[tokio::test]
async fn service_probe_reports_https_handshake_and_head() {
    let server = start_service_server().await;
    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("https-probe", server.addr.to_string())
    };
    let cfg = base_config(vec![route.clone()]);
    let report = r9842_client::service::probe(&route, &cfg, Duration::from_secs(2))
        .await
        .expect("the HTTPS service answers one HEAD request");
    assert_eq!(report.protocol, "http/1.1");
    assert_eq!(report.transport, "https");
    assert_eq!(report.status, 200);
    assert!(report.rtt_ms < 10_000, "a loopback response head is fast");

    let seen = server.seen.lock().await.clone();
    assert_eq!(seen.len(), 1, "one probe request reached the service");
    assert_eq!(seen[0].method, "HEAD");
    assert_eq!(seen[0].path, "/");
}

#[tokio::test]
async fn service_route_forwards_over_https_with_edge_vhost() {
    let server = start_service_server().await;
    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", server.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![route]), sink.clone())
        .await
        .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/magpie/me?x=1 HTTP/1.1\r\nHost: tunnel.example.com\r\nAuthorization: Bearer example-bearer\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await;
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200"), "response: {text}");
    assert!(
        text.to_ascii_lowercase().contains("x-service-line: yes"),
        "{text}"
    );
    assert!(text.contains("{\"served\":\"service\"}"), "{text}");

    let seen = server.seen.lock().await.clone();
    assert_eq!(seen.len(), 1, "one upstream request");
    let request = &seen[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/magpie/me?x=1");
    // Host is the route authority (serverName), not the local listener's Host
    // and not the configured tunnel `server`.
    assert_eq!(
        request.host.as_deref(),
        Some(format!("localhost:{}", server.addr.port()).as_str())
    );
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer example-bearer")
    );
    assert_eq!(request.body, b"{}");

    let events = sink.snapshot().await;
    let record: &Record = events
        .iter()
        .find_map(|event| match event {
            Event::Completed { record } => Some(record),
            _ => None,
        })
        .expect("completed event");
    assert_eq!(record.status, 200);
    assert_eq!(record.route, "service-direct");
    assert_eq!(record.transport, "https");
    assert_eq!(record.down_raw, 20);
    // The HTTPS route forwards the plaintext body unchanged: it must not
    // report a delta plan prepared for the tunnel or claim compression it
    // never applied.
    assert_eq!(record.request_encoding, "identity");
    assert_eq!(record.delta_reused_bytes, 0);
    assert_eq!(record.response_encoding, "identity");

    handle.shutdown().await;
}

#[tokio::test]
async fn dead_tunnel_primary_falls_back_to_service_route() {
    let server = start_service_server().await;
    // A port that accepts nothing: the primary tunnel route fails before head.
    let dead = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);

    let primary = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::direct("ip-direct", dead_addr.to_string())
    };
    let fallback = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", server.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![primary, fallback]), sink.clone())
        .await
        .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "GET /v1/models HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n",
    )
    .await;
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "fallback response: {text}"
    );
    assert!(text.contains("{\"served\":\"service\"}"), "{text}");
    assert_eq!(server.seen.lock().await.len(), 1, "service line served it");

    let events = sink.snapshot().await;
    let changed = events
        .iter()
        .find_map(|event| match event {
            Event::RouteChanged { from, to, .. } => Some((from.clone(), to.clone())),
            _ => None,
        })
        .expect("route changed event");
    assert_eq!(
        changed,
        ("ip-direct".to_owned(), "service-direct".to_owned())
    );
    let record = events
        .iter()
        .find_map(|event| match event {
            Event::Completed { record } => Some(record),
            _ => None,
        })
        .expect("completed event");
    assert_eq!(record.route, "service-direct");
    assert_eq!(record.status, 200);

    handle.shutdown().await;
}

/// Magpie HTTP-level RFC 9842 negotiation headers and body pass through the
/// service-direct (HTTPS) line unchanged, including duplicates and response
/// headers (a CDN edge path to an upstream).
#[tokio::test]
async fn service_route_preserves_magpie_negotiation_headers_and_body() {
    let server = start_service_server().await;
    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", server.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![route]), sink.clone())
        .await
        .expect("client starts");

    let mut fake_dcz = vec![0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];
    fake_dcz.extend_from_slice(&[0xab; 32]);
    fake_dcz.extend(std::iter::repeat_n(0x55, 4096));
    let request = format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\nHost: edge.example\r\n\
         Content-Type: application/json\r\n\
         Content-Encoding: dcz\r\n\
         X-Magpie-Keep-Body: dcz\r\n\
         X-Magpie-Kept-Body: :raw1:\r\n\
         X-Magpie-Kept-Body: :raw2:\r\n\
         Available-Dictionary: :ZGljdA==:\r\n\
         X-Magpie-Body-Digest: :ZGlnZXN0:\r\n\
         X-Magpie-Dictionary-Miss: 1\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        fake_dcz.len()
    );
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(&fake_dcz);
    let mut stream = tokio::net::TcpStream::connect(handle.local_addr())
        .await
        .unwrap();
    stream.write_all(&bytes).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
    let text = String::from_utf8_lossy(&out);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("content-encoding: dcz"), "{text}");
    assert!(text.contains("x-magpie-kept-body: :b25l:"), "{text}");
    assert!(text.contains("x-magpie-kept-body: :dHdv:"), "{text}");

    let seen = server.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    let req = &seen[0];
    assert_eq!(req.path, "/v1/messages?beta=true");
    let content_encodings: Vec<_> = req
        .headers
        .iter()
        .filter(|(n, _)| n == "content-encoding")
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    assert_eq!(content_encodings, vec![("content-encoding", "dcz")]);
    for (name, value) in [
        ("x-magpie-keep-body", "dcz"),
        ("x-magpie-kept-body", ":raw1:"),
        ("x-magpie-kept-body", ":raw2:"),
        ("available-dictionary", ":ZGljdA==:"),
        ("x-magpie-body-digest", ":ZGlnZXN0:"),
        ("x-magpie-dictionary-miss", "1"),
    ] {
        assert!(
            req.headers.iter().any(|(n, v)| n == name && v == value),
            "missing {name}: {value} in {:?}",
            req.headers
        );
    }
    assert_eq!(req.body, fake_dcz, "body bytes must be byte-identical");
    handle.shutdown().await;
}

/// A Magpie upstream 400 + `X-Magpie-Dictionary-Miss: 1` passes through the
/// service (HTTPS) line with status, headers and body unchanged.
#[tokio::test]
async fn service_route_preserves_magpie_400_dictionary_miss() {
    let server = start_service_server_with_status(400).await;
    let route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", server.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![route]), sink.clone())
        .await
        .expect("client starts");

    let mut fake_dcz = vec![0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];
    fake_dcz.extend_from_slice(&[0xab; 32]);
    fake_dcz.extend(std::iter::repeat_n(0x66, 1024));
    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: edge.example\r\n\
         Content-Type: application/json\r\n\
         Content-Encoding: dcz\r\n\
         X-Magpie-Keep-Body: dcz\r\n\
         Available-Dictionary: :ZGljdA==:\r\n\
         X-Magpie-Body-Digest: :ZGlnZXN0:\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        fake_dcz.len()
    );
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(&fake_dcz);
    let mut stream = tokio::net::TcpStream::connect(handle.local_addr())
        .await
        .unwrap();
    stream.write_all(&bytes).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
    let text = String::from_utf8_lossy(&out);
    assert!(text.starts_with("HTTP/1.1 400"), "{text}");
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("x-magpie-dictionary-miss: 1"), "{text}");
    assert!(lower.contains("x-magpie-kept-body: :aqidba==:"), "{text}");
    assert!(
        text.contains("magpie doesn't hold the dictionary"),
        "{text}"
    );

    let seen = server.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages");
    assert_eq!(seen[0].body, fake_dcz, "dcz body must be byte-identical");
    assert!(
        seen[0]
            .headers
            .iter()
            .any(|(name, value)| name == "content-encoding" && value == "dcz")
    );
    handle.shutdown().await;
}

/// A healthy tunnel line with a lower completion-time estimate carries the
/// requests; the service line is not explored while that cheaper tunnel route
/// is available. Only after the tunnel line fails does the service line take
/// over.
#[tokio::test]
async fn healthy_direct_line_wins_when_its_completion_time_is_lower() {
    use r9842_client::events::Event;

    let fake_primary = common::FakeServer::start(|_| {
        vec![common::Step::ServeRepeatedly(common::Response::ok(vec![
            bytes::Bytes::from_static(b"primary-ok"),
        ]))]
    })
    .await
    .expect("fake primary starts");
    let toggle = start_toggle_endpoint(fake_primary.addr).await;
    let service = start_service_server().await;

    let primary = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::direct("ip-direct", toggle.addr.to_string())
    };
    let service_route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", service.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![primary, service_route]), sink.clone())
        .await
        .expect("client starts");

    for _ in 0..4 {
        let response = raw_http(
            handle.local_addr(),
            "GET /v1/models HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n",
        )
        .await;
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 200"), "response: {text}");
        assert!(text.contains("primary-ok"), "response: {text}");
    }
    let events = sink.snapshot().await;
    let primary_hits = events
        .iter()
        .filter(|event| matches!(event, Event::Completed { record } if record.route == "ip-direct"))
        .count();
    let service_hits = events
        .iter()
        .filter(|event| matches!(event, Event::Completed { record } if record.route == "service-direct"))
        .count();
    assert_eq!(
        primary_hits, 4,
        "direct line must carry every request while its estimate is lower"
    );
    assert_eq!(
        service_hits, 0,
        "service line must not be scheduled while the tunnel route is cheaper"
    );

    handle.shutdown().await;
    drop(toggle);
    let _ = fake_primary.stop().await;
    drop(service);
}

/// The same completion-time model spills overflow to the service line while a
/// tunnel line is still healthy: the direct line's in-flight backlog raises its
/// predicted finish time above the service line, so concurrent requests do
/// not all queue behind one bandwidth-capped tunnel.
#[tokio::test]
async fn direct_backlog_spills_overflow_to_service() {
    let held_body = b"primary-held";
    let mut held_head = common::Response::ok(vec![]).head;
    held_head.body_len = held_body.len() as i64;
    let fake_primary = common::FakeServer::start(move |_| {
        vec![common::Step::HoldForCancel(
            held_head.clone(),
            vec![bytes::Bytes::from_static(held_body)],
        )]
    })
    .await
    .expect("fake primary starts");
    let service = start_service_server().await;

    let primary = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::direct("ip-direct", fake_primary.addr.to_string())
    };
    let service_route = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", service.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![primary, service_route]), sink.clone())
        .await
        .expect("client starts");
    let policy = Arc::clone(handle.policy());

    // Fit the live policy through its own observation path. With the plain
    // feature policy the request is sent as identity, so the tunnel route
    // carries the full 2 MB plaintext (not a 20% compression estimate):
    // direct: 100 ms overhead, 1024 B/ms
    // service: 100 ms overhead, 819.2 B/ms
    // For the 2 MB request:
    // cost_direct_1 = 100 + 2_000_000/1024 ≈ 2.05 s,
    // cost_service  = 100 + 2_000_000/819.2 ≈ 2.54 s -> direct first.
    // Once the first 2 MB is in flight, direct's next cost ≈ 4.01 s,
    // above service, so the second request spills over.
    for kb in [64_u64, 128, 256] {
        policy.observe_success(
            0,
            kb * 1024,
            Duration::from_secs_f64((100.0 + kb as f64 / 1.0) / 1000.0),
        );
        policy.observe_success(
            1,
            kb * 1024,
            Duration::from_secs_f64((100.0 + kb as f64 / 0.8) / 1000.0),
        );
    }
    let body = vec![b'x'; 2_000_000];
    let request = |body: Vec<u8>| {
        let mut bytes = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: ignored\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(&body);
        bytes
    };

    // First request picks direct and stays inside HoldForCancel: its
    // reservation is held in flight on the policy.
    let first = request(body.clone());
    let first_task = tokio::spawn({
        let addr = handle.local_addr();
        async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(&first).await.unwrap();
            let mut out = Vec::new();
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut out),
            )
            .await;
            String::from_utf8_lossy(&out).into_owned()
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fake_primary.log.lock().unwrap().requests.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "primary never received the first request"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let second = raw_http_bytes(handle.local_addr(), request(body)).await;
    let second_text = String::from_utf8_lossy(&second);
    assert!(
        second_text.contains("{\"served\":\"service\"}"),
        "overflow should go to service while direct is backlogged: {second_text}"
    );
    let events = sink.snapshot().await;
    let completed_on_service = events.iter().any(
        |event| matches!(event, Event::Completed { record } if record.route == "service-direct"),
    );
    assert!(
        completed_on_service,
        "the overflow request must complete on service: {events:?}"
    );

    first_task.abort();
    let _ = first_task.await;
    handle.shutdown().await;
    let _ = fake_primary.stop().await;
    drop(service);
}

async fn raw_http_bytes(addr: SocketAddr, bytes: Vec<u8>) -> Vec<u8> {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(&bytes).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
    out
}

/// Toggleable TCP forwarder used as the primary route's endpoint: it forwards
/// to `upstream` while "alive" and resets accepted sockets while "dead".
struct ToggleEndpoint {
    addr: SocketAddr,
    alive: Arc<std::sync::atomic::AtomicBool>,
    accepts: Arc<std::sync::atomic::AtomicU64>,
    connections: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl ToggleEndpoint {
    /// Kills all live forwarded connections as well as refusing new ones.
    fn kill(&self) {
        use std::sync::atomic::Ordering;
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut conns) = self.connections.lock() {
            for handle in conns.drain(..) {
                handle.abort();
            }
        }
    }
}

impl Drop for ToggleEndpoint {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_toggle_endpoint(upstream: SocketAddr) -> ToggleEndpoint {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let listener = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let alive = Arc::new(AtomicBool::new(true));
    let accepts = Arc::new(AtomicU64::new(0));
    let connections = Arc::new(std::sync::Mutex::new(Vec::new()));
    let alive_task = Arc::clone(&alive);
    let accepts_task = Arc::clone(&accepts);
    let connections_task = Arc::clone(&connections);
    let task = tokio::spawn(async move {
        while let Ok((mut client, _peer)) = listener.accept().await {
            accepts_task.fetch_add(1, Ordering::SeqCst);
            if !alive_task.load(Ordering::SeqCst) {
                // Dead line: close immediately so the client sees a pre-head
                // transport failure without waiting for any timeout.
                drop(client);
                continue;
            }
            let handle = tokio::spawn(async move {
                if let Ok(mut target) = tokio::net::TcpStream::connect(upstream).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
                }
            });
            if let Ok(mut conns) = connections_task.lock() {
                conns.push(handle);
            }
        }
    });
    ToggleEndpoint {
        addr,
        alive,
        accepts,
        connections,
        task,
    }
}

/// A healthy direct line carries requests until it dies; the failed request
/// retries on the service line (route_changed) and subsequent requests stay
/// on service while the dead primary is cooling down.
#[tokio::test]
async fn live_primary_then_dead_switches_to_service_and_stays_there() {
    use r9842_client::events::Event;
    use std::sync::atomic::Ordering;

    let fake_primary = common::FakeServer::start(|_| {
        vec![common::Step::ServeRepeatedly(common::Response::ok(vec![
            bytes::Bytes::from_static(b"primary-ok"),
        ]))]
    })
    .await
    .expect("fake primary starts");
    let toggle = start_toggle_endpoint(fake_primary.addr).await;
    let service = start_service_server().await;

    let primary = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::direct("ip-direct", toggle.addr.to_string())
    };
    let fallback = RouteConfig {
        insecure: true,
        server_name: Some("localhost".to_owned()),
        ..RouteConfig::service("service-direct", service.addr.to_string())
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(base_config(vec![primary, fallback]), sink.clone())
        .await
        .expect("client starts");

    let first = raw_http(
        handle.local_addr(),
        "GET /v1/models HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n",
    )
    .await;
    let first = String::from_utf8_lossy(&first);
    assert!(
        first.contains("primary-ok"),
        "first request must use primary: {first}"
    );
    let second = raw_http(
        handle.local_addr(),
        "GET /v1/models HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n",
    )
    .await;
    let second = String::from_utf8_lossy(&second);
    assert!(
        second.contains("primary-ok"),
        "healthy direct line must keep owning requests: {second}"
    );

    // Kill the primary line (sockets reset), keep the service line alive.
    toggle.kill();

    // The next pick is primary, which fails before the head; the same request
    // switches to service (the route_changed event).
    let third = raw_http(
        handle.local_addr(),
        "GET /v1/models HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n",
    )
    .await;
    let third = String::from_utf8_lossy(&third);
    assert!(
        third.contains("{\"served\":\"service\"}"),
        "failed primary request must fail over to service: {third}"
    );
    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::RouteChanged { from, to, .. } if from == "ip-direct" && to == "service-direct"
        )),
        "route_changed event missing: {events:?}"
    );
    let completed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Completed { record } if record.route == "service-direct" => Some(record.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1, "{events:?}");

    // A later request must go directly to the service line: the primary is in
    // its failure cooldown, so the dead endpoint is not dialed again.
    let accepts_before = toggle.accepts.load(Ordering::SeqCst);
    let fourth = raw_http(
        handle.local_addr(),
        "GET /v1/models HTTP/1.1\r\nHost: ignored\r\nConnection: close\r\n\r\n",
    )
    .await;
    let fourth = String::from_utf8_lossy(&fourth);
    assert!(fourth.contains("{\"served\":\"service\"}"), "{fourth}");
    assert_eq!(
        toggle.accepts.load(Ordering::SeqCst),
        accepts_before,
        "a cooled-down primary must not be dialed for a subsequent request"
    );

    handle.shutdown().await;
    drop(toggle);
    let _ = fake_primary.stop().await;
    drop(service);
}
