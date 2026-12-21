//! Service-direct route (`RouteTarget::Service`) integration tests.
//!
//! A service route speaks ordinary HTTPS (ALPN `http/1.1`) to the upstream
//! instead of the reply9842 tunnel. These tests bind a loopback TLS HTTP/1.1
//! server with a self-signed certificate (`insecure: true` on the route) and
//! prove the kernel forwards the normalized request, returns the response, and
//! fails over from a dead tunnel route to the service line.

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
                        for (name, value) in req.headers() {
                            if name.as_str() == "host" {
                                host = Some(value.to_str().unwrap_or_default().to_owned());
                            }
                            if name.as_str() == "authorization" {
                                authorization = Some(value.to_str().unwrap_or_default().to_owned());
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
                            body,
                        });
                        let response = HttpResponse::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .header("x-service-line", "yes")
                            .body(http_body_util::Full::new(bytes::Bytes::from_static(
                                b"{\"served\":\"service\"}",
                            )))
                            .unwrap();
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
        &format!(
            "POST /v1/magpie/me?x=1 HTTP/1.1\r\nHost: magpie.aiweb.xin\r\nAuthorization: Bearer token-api-test\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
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
        Some("Bearer token-api-test")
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
    assert_eq!(server.seen.lock().await.len(), 1, "fallback line served it");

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
