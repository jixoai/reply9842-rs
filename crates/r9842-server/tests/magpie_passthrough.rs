//! Magpie HTTP-level RFC 9842 negotiation must pass through the Rust relay
//! unchanged: the headers, duplicate header lines, `Content-Encoding: dcz`
//! body bytes, 400 + `X-Magpie-Dictionary-Miss`, and multi-value
//! `X-Magpie-Kept-Body` responses.
//!
//! The Rust tunnel's own wire-v3 `dcz2` encoding is a different layer: a
//! Magpie body is already opaque compressed bytes by the time it reaches the
//! client listener, so the client sends it identity and the server forwards
//! it byte for byte.

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse, StatusCode};
use hyper_util::rt::TokioIo;
use r9842_client::{Client, Config, FeaturePolicy, RouteConfig, TransportKind};
use r9842_server::{RelayServer, ServerConfig, ServerOptions, Stats};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use common::self_signed;

/// What the upstream actually received for one request.
#[derive(Debug, Clone)]
struct Captured {
    method: String,
    path: String,
    /// Every header line in arrival order (`name`, `value`).
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Captured {
    fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

/// A raw upstream that records the full request (headers and body) and
/// builds its reply from the captured request.
async fn start_capture_upstream<F>(respond: F) -> (SocketAddr, Arc<Mutex<Vec<Captured>>>)
where
    F: Fn(&Captured) -> (u16, Vec<(String, String)>, Bytes) + Send + Sync + Clone + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let slot = Arc::clone(&captured);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _peer)) = listener.accept().await else {
                return;
            };
            let respond = respond.clone();
            let slot = Arc::clone(&slot);
            tokio::spawn(async move {
                let service = service_fn(move |request: HttpRequest<Incoming>| {
                    let respond = respond.clone();
                    let slot = Arc::clone(&slot);
                    async move {
                        let method = request.method().as_str().to_owned();
                        let path = request.uri().to_string();
                        let mut headers = Vec::new();
                        for (name, value) in request.headers().iter() {
                            if let Ok(text) = value.to_str() {
                                headers.push((name.as_str().to_owned(), text.to_owned()));
                            }
                        }
                        let body = request
                            .into_body()
                            .collect()
                            .await
                            .expect("body")
                            .to_bytes();
                        let record = Captured {
                            method,
                            path,
                            headers,
                            body: body.to_vec(),
                        };
                        slot.lock().expect("capture").push(record.clone());
                        let (status, out_headers, out_body) = respond(&record);
                        let mut builder = HttpResponse::builder()
                            .status(StatusCode::from_u16(status).expect("status"));
                        for (name, value) in out_headers {
                            builder = builder.header(name, value);
                        }
                        Ok::<_, Infallible>(
                            builder.body(Full::new(out_body)).expect("response builds"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    (addr, captured)
}

/// One raw HTTP exchange against the client listener, preserving duplicate
/// request headers and returning status, every response header, and body.
async fn raw_http(
    addr: SocketAddr,
    request: &str,
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = timeout(Duration::from_secs(15), TcpStream::connect(addr))
        .await
        .expect("connect timeout")
        .expect("connect");
    stream.write_all(request.as_bytes()).await.expect("headers");
    stream.write_all(body).await.expect("body");
    stream.flush().await.expect("flush");
    let mut raw = Vec::new();
    timeout(Duration::from_secs(30), stream.read_to_end(&mut raw))
        .await
        .expect("response timeout")
        .expect("read");
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("head boundary");
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status");
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let mut body = Vec::new();
    let mut rest = &raw[split + 4..];
    loop {
        let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") else {
            body.extend_from_slice(rest);
            break;
        };
        let size_line = String::from_utf8_lossy(&rest[..line_end]);
        let size = match usize::from_str_radix(size_line.trim(), 16) {
            Ok(size) => size,
            Err(_) => {
                body.extend_from_slice(rest);
                break;
            }
        };
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        body.extend_from_slice(&rest[start..start + size]);
        rest = &rest[start + size + 2..];
    }
    (status, headers, body)
}

fn client_config(server: SocketAddr, history_dir: std::path::PathBuf) -> Config {
    client_config_with_features(server, history_dir, FeaturePolicy::delta_only())
}

fn client_config_with_features(
    server: SocketAddr,
    history_dir: std::path::PathBuf,
    features: FeaturePolicy,
) -> Config {
    let route = RouteConfig {
        insecure: true,
        ..RouteConfig::direct("route-a", format!("127.0.0.1:{}", server.port()))
    };
    Config {
        listen: "127.0.0.1:0".parse().expect("listen"),
        server: format!("localhost:{}", server.port()),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features,
        history_dir,
        history_bytes: 8 * 1024 * 1024,
        local_addr: None,
        routes: vec![route],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

async fn start_test_server(upstream: SocketAddr) -> (r9842_server::ServerHandle, SocketAddr) {
    start_test_server_with_dictionary(upstream, None).await
}

async fn start_test_server_with_dictionary(
    upstream: SocketAddr,
    dictionary: Option<Arc<r9842_server::Dictionary>>,
) -> (r9842_server::ServerHandle, SocketAddr) {
    let cert = self_signed();
    let server = RelayServer::start(
        "127.0.0.1:0",
        ServerConfig {
            cert_pem: cert.cert_pem.as_bytes().to_vec(),
            key_pem: cert.key_pem.as_bytes().to_vec(),
            upstream_base: format!("http://{upstream}"),
            options: ServerOptions::default(),
            dictionary,
            stats: Arc::new(Stats::null()),
            idem: None,
        },
    )
    .await
    .expect("server starts");
    let addr = server.local_addr();
    (server, addr)
}

const DCZ_MAGIC: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];

/// A fake Magpie dcz body: 40-byte RFC 9842 header (magic + SHA-256 dict)
/// followed by opaque bytes. The relay must not try to decode or re-encode
/// it.
fn fake_dcz_body() -> Vec<u8> {
    let mut body = Vec::with_capacity(40 + 4096);
    body.extend_from_slice(&DCZ_MAGIC);
    body.extend_from_slice(&[0xAB; 32]);
    // Deliberately compressible-looking so a wrongly zstd/delta path would
    // change it and the byte-for-byte assertion catches the corruption.
    for index in 0..4096u32 {
        body.push((index % 61) as u8);
    }
    body
}

fn magpie_request(body: &[u8]) -> String {
    format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\n\
         Host: localhost\r\n\
         User-Agent: magpie/0.9.0\r\n\
         Content-Type: application/json\r\n\
         Content-Encoding: dcz\r\n\
         X-Magpie-Keep-Body: dcz\r\n\
         X-Magpie-Kept-Body: :a2VwdC1vbmU=:\r\n\
         X-Magpie-Kept-Body: :a2VwdC10d28=:\r\n\
         Available-Dictionary: :ZGljdC1vbmU=:\r\n\
         X-Magpie-Body-Digest: :Ym9keS1vbmU=:\r\n\
         X-Magpie-Dictionary-Miss: 1\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )
}

#[tokio::test]
async fn the_tunnel_passes_magpie_negotiation_headers_and_dcz_body_byte_for_byte() {
    let response_body = b"magpie-upstream-ok".to_vec();
    let expected_body = response_body.clone();
    let (upstream_addr, captured) = start_capture_upstream(move |_request| {
        (
            200,
            vec![
                ("content-type".to_owned(), "text/plain".to_owned()),
                (
                    "x-magpie-kept-body".to_owned(),
                    ":cmVzcG9uc2Utb25l:".to_owned(),
                ),
                (
                    "x-magpie-kept-body".to_owned(),
                    ":cmVzcG9uc2UtdHdvOg==".to_owned(),
                ),
                ("x-magpie-dictionary-miss".to_owned(), "1".to_owned()),
                ("content-encoding".to_owned(), "dcz".to_owned()),
            ],
            Bytes::from(response_body.clone()),
        )
    })
    .await;

    let body = fake_dcz_body();
    let history = tempfile::tempdir().expect("history");
    let (server, server_addr) = start_test_server(upstream_addr).await;
    let handle = Client::start(
        client_config(server_addr, history.path().to_path_buf()),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");
    let (status, out_headers, out_body) =
        raw_http(handle.local_addr(), &magpie_request(&body), &body).await;

    assert_eq!(status, 200, "response status must pass through");
    assert_eq!(out_body, expected_body, "response body must pass through");
    let kept: Vec<&str> = out_headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-magpie-kept-body"))
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(
        kept,
        [":cmVzcG9uc2Utb25l:", ":cmVzcG9uc2UtdHdvOg=="],
        "both duplicate x-magpie-kept-body values must reach the downstream"
    );
    assert!(
        out_headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("x-magpie-dictionary-miss") && value == "1"
        }),
        "x-magpie-dictionary-miss must pass through"
    );
    assert!(
        out_headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-encoding") && value.eq_ignore_ascii_case("dcz")
        }),
        "response Content-Encoding: dcz must pass through"
    );

    let seen = captured.lock().expect("capture").clone();
    assert_eq!(seen.len(), 1, "exactly one upstream exchange");
    let request = &seen[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/messages?beta=true");
    assert_eq!(request.body, body, "dcz body must be byte-identical");
    assert_eq!(request.values("user-agent"), ["magpie/0.9.0"]);
    assert_eq!(request.values("content-encoding"), ["dcz"]);
    assert_eq!(request.values("x-magpie-keep-body"), ["dcz"]);
    assert_eq!(
        request.values("x-magpie-kept-body"),
        [":a2VwdC1vbmU=:", ":a2VwdC10d28=:"],
        "duplicate request header lines must survive"
    );
    assert_eq!(request.values("available-dictionary"), [":ZGljdC1vbmU=:"]);
    assert_eq!(request.values("x-magpie-body-digest"), [":Ym9keS1vbmU=:"]);
    assert_eq!(request.values("x-magpie-dictionary-miss"), ["1"]);

    handle.shutdown().await;
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn the_tunnel_passes_a_400_dictionary_miss_response_through() {
    let (upstream_addr, captured) = start_capture_upstream(|_request| {
        (
            400,
            vec![
                ("x-magpie-dictionary-miss".to_owned(), "1".to_owned()),
                ("x-magpie-kept-body".to_owned(), ":AQIDBA==:".to_owned()),
                ("content-type".to_owned(), "text/plain".to_owned()),
            ],
            Bytes::from_static(b"magpie doesn't hold the dictionary"),
        )
    })
    .await;

    let body = fake_dcz_body();
    let history = tempfile::tempdir().expect("history");
    let (server, server_addr) = start_test_server(upstream_addr).await;
    let handle = Client::start(
        client_config(server_addr, history.path().to_path_buf()),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");
    let (status, out_headers, out_body) =
        raw_http(handle.local_addr(), &magpie_request(&body), &body).await;

    assert_eq!(status, 400);
    assert!(
        out_body.starts_with(b"magpie doesn't hold the dictionary"),
        "400 body must pass through: {:?}",
        String::from_utf8_lossy(&out_body)
    );
    assert!(out_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-magpie-dictionary-miss") && value == "1"
    }));
    assert!(out_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-magpie-kept-body") && value == ":AQIDBA==:"
    }));

    let seen = captured.lock().expect("capture").clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body, body);
    assert_eq!(seen[0].values("content-encoding"), ["dcz"]);

    handle.shutdown().await;
    server.shutdown().await.expect("server shutdown");
}

/// Two similar fake-dcz bodies travel through the client's own delta layer
/// (the second becomes a dcz2 delta against the first) and still reach the
/// upstream byte-identical, with `Content-Encoding: dcz` intact.
#[tokio::test]
async fn two_similar_dcz_bodies_survive_client_delta_round_trip() {
    use r9842_client::Record;
    use r9842_client::events::FnSink;

    let (upstream_addr, captured) = start_capture_upstream(|_request| {
        (
            200,
            vec![
                ("content-type".to_owned(), "text/plain".to_owned()),
                ("content-encoding".to_owned(), "dcz".to_owned()),
            ],
            Bytes::from_static(b"ok"),
        )
    })
    .await;
    let mut first = fake_dcz_body();
    // Make the bodies large enough that both plain zstd and dcz2 shrink them.
    while first.len() < 128 * 1024 {
        first.extend_from_slice(&fake_dcz_body()[..70]);
    }
    let mut second = first.clone();
    let last = second.len() - 1;
    second[100] ^= 0xff;
    second[last] ^= 0x0f;

    let records: Arc<Mutex<Vec<Record>>> = Arc::new(Mutex::new(Vec::new()));
    let slot = Arc::clone(&records);
    let sink = Arc::new(FnSink::new(move |event: r9842_client::Event| {
        if let r9842_client::Event::Completed { record } = event {
            slot.lock().expect("record slot").push(record);
        }
    })) as Arc<dyn r9842_client::EventSink>;

    let history = tempfile::tempdir().expect("history");
    let dictionary_dir = tempfile::tempdir().expect("dictionary");
    let dictionary = Arc::new(
        r9842_server::Dictionary::open(dictionary_dir.path().to_path_buf(), 8 << 20)
            .expect("dictionary"),
    );
    let (server, server_addr) =
        start_test_server_with_dictionary(upstream_addr, Some(dictionary)).await;
    let handle = Client::start(
        client_config(server_addr, history.path().to_path_buf()),
        sink,
    )
    .await
    .expect("client starts");

    let (status, _headers, out_body) =
        raw_http(handle.local_addr(), &magpie_request(&first), &first).await;
    assert_eq!(status, 200);
    assert_eq!(out_body, b"ok");
    // The server retains a base for a completed 200 before answering, so the
    // next request can pick it; a short settle also covers the stats write.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (status, _headers, out_body) =
        raw_http(handle.local_addr(), &magpie_request(&second), &second).await;
    assert_eq!(status, 200);
    assert_eq!(out_body, b"ok");

    let seen = captured.lock().expect("capture").clone();
    assert_eq!(seen.len(), 2, "two upstream exchanges");
    assert_eq!(seen[0].body, first, "first body byte-identical");
    assert_eq!(seen[1].body, second, "second body byte-identical");
    assert_eq!(seen[0].values("content-encoding"), ["dcz"]);
    assert_eq!(seen[1].values("content-encoding"), ["dcz"]);

    let records = records.lock().expect("records").clone();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].request_encoding, "zstd", "{:?}", records[0]);
    assert_eq!(records[1].request_encoding, "dcz2", "{:?}", records[1]);
    assert!(records[1].delta_reused_bytes > 0);

    handle.shutdown().await;
    server.shutdown().await.expect("server shutdown");
}

/// A Magpie `Content-Encoding: dcz` response larger than the downlink
/// compression threshold survives the server's downlink zstd layer and the
/// client decoder byte for byte, with its headers intact.
#[tokio::test]
async fn a_large_dcz_response_survives_downlink_compression() {
    let mut response_body = Vec::new();
    while response_body.len() < 128 * 1024 {
        response_body.extend_from_slice(
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0}\n\n",
        );
    }
    let response_body = Bytes::from(response_body);
    let expected = response_body.clone();
    let (upstream_addr, _captured) = start_capture_upstream(move |_request| {
        (
            200,
            vec![
                ("content-type".to_owned(), "text/event-stream".to_owned()),
                ("content-encoding".to_owned(), "dcz".to_owned()),
                ("x-magpie-kept-body".to_owned(), ":b25l:".to_owned()),
            ],
            response_body.clone(),
        )
    })
    .await;

    let history = tempfile::tempdir().expect("history");
    let (server, server_addr) = start_test_server(upstream_addr).await;
    let features = FeaturePolicy {
        delta: r9842_client::config::Toggle::On,
        downlink_zstd: r9842_client::config::Toggle::On,
        resume: r9842_client::config::Toggle::Off,
        replay: r9842_client::config::Toggle::Off,
    };
    let handle = Client::start(
        client_config_with_features(server_addr, history.path().to_path_buf(), features),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("client starts");
    let body = fake_dcz_body();
    let (status, out_headers, out_body) =
        raw_http(handle.local_addr(), &magpie_request(&body), &body).await;

    assert_eq!(status, 200);
    assert_eq!(
        out_body, expected,
        "large dcz response must be byte-identical"
    );
    assert!(out_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-encoding") && value.eq_ignore_ascii_case("dcz")
    }));
    assert!(out_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-magpie-kept-body") && value == ":b25l:"
    }));

    handle.shutdown().await;
    server.shutdown().await.expect("server shutdown");
}
