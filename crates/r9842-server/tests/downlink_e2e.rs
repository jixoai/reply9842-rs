//! End-to-end downlink compression: the real client pipeline against the real
//! server.
//!
//! Every other downlink test speaks the wire directly, which pins the protocol
//! but not the pairing: a server that emitted a valid-looking stream no client
//! could decode would still pass them. Here the client is `r9842-client` — its
//! session, its `r9842-codec` zstd decoder, its local HTTP surface — and the
//! assertion is on the bytes a plain HTTP caller receives.
//!
//! The client's own tests cover decoding against a *fake* server
//! (`crates/r9842-client/tests/integration.rs::downlink_zstd_is_decoded_before_the_downstream`).
//! This file is the other half: a fake client is not what decodes in production.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use r9842_client::events::FnSink;
use r9842_client::{
    Client, Config, Event, EventSink, FeaturePolicy, Record, RouteConfig, TransportKind,
};
use r9842_server::{ServerOptions, Stats};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use common::{constant, pattern, start_fixture, start_fixture_stats};

/// One HTTP/1.1 exchange against the client's local listener.
async fn http_post(addr: SocketAddr, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let mut stream = timeout(Duration::from_secs(15), TcpStream::connect(addr))
        .await
        .expect("connect must not time out")
        .expect("connect");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("headers");
    stream.write_all(body).await.expect("body");
    stream.flush().await.expect("flush");
    let mut raw = Vec::new();
    timeout(Duration::from_secs(30), stream.read_to_end(&mut raw))
        .await
        .expect("the response must not time out")
        .expect("read");
    parse_status_and_body(&raw)
}

/// Splits a `Connection: close` response into status and body.
///
/// The body may be chunked, so it is de-chunked here: the bytes that matter are
/// the plaintext the HTTP caller sees, not the transfer framing.
fn parse_status_and_body(raw: &[u8]) -> (u16, Vec<u8>) {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a header/body boundary");
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status code");
    let mut body = Vec::new();
    let mut rest = &raw[split + 4..];
    loop {
        let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") else {
            // Not chunked: the rest is the body.
            body.extend_from_slice(rest);
            break;
        };
        let size_line = &rest[..line_end];
        let hex = String::from_utf8_lossy(size_line);
        let size = match usize::from_str_radix(hex.trim(), 16) {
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
    (status, body)
}

fn client_config(server: SocketAddr, features: FeaturePolicy) -> Config {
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
        history_dir: Default::default(),
        history_bytes: 0,
        local_addr: None,
        routes: vec![route],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

/// The pairing: a real client asks for compression, a real server produces it,
/// and the HTTP caller receives the exact upstream bytes.
#[tokio::test]
async fn a_real_client_decodes_a_real_servers_compressed_response() {
    let mut body = Vec::new();
    while body.len() < 200 * 1024 {
        body.extend_from_slice(
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0}\n\n",
        );
    }
    let body = Bytes::from(body);
    let fixture = start_fixture(constant(200, body.clone()), ServerOptions::default()).await;
    let handle = Client::start(
        client_config(fixture.addr, FeaturePolicy::downlink_only()),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("the client must start");

    let (status, received) = http_post(handle.local_addr(), "/v1/messages", b"{\"x\":1}").await;
    assert_eq!(status, 200);
    assert_eq!(
        received,
        body.to_vec(),
        "the real client decoder must recover the upstream body byte for byte"
    );

    handle.shutdown().await;
    fixture.shutdown().await;
}

/// A response below `MinUseful` stays identity through the real client too: the
/// layer must never make a small response larger.
#[tokio::test]
async fn a_small_response_is_not_compressed_end_to_end() {
    let body = Bytes::from_static(
        br#"{"error":{"message":"invalid api key","type":"invalid_request_error"}}"#,
    );
    let fixture = start_fixture(constant(401, body.clone()), ServerOptions::default()).await;
    let handle = Client::start(
        client_config(fixture.addr, FeaturePolicy::downlink_only()),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("the client must start");

    let (status, received) = http_post(handle.local_addr(), "/v1/messages", b"{\"x\":1}").await;
    assert_eq!(status, 401);
    assert_eq!(received, body.to_vec());

    handle.shutdown().await;
    fixture.shutdown().await;
}

/// The body must still be exact when the upstream streams it in pieces: the
/// encoder's flush boundaries must not change a single byte of the plaintext.
#[tokio::test]
async fn a_streamed_body_arrives_intact_through_the_real_client() {
    const PIECE: usize = 1500;
    const PIECES: usize = 8;
    let piece = pattern(PIECE);
    let expected: Vec<u8> = std::iter::repeat_with(|| piece.to_vec())
        .take(PIECES)
        .flatten()
        .collect();
    let fixture = common::start_slow_fixture(
        piece,
        PIECES,
        Duration::from_millis(20),
        ServerOptions::default(),
    )
    .await;
    let handle = Client::start(
        client_config(fixture.addr, FeaturePolicy::downlink_only()),
        Arc::new(r9842_client::NoopSink),
    )
    .await
    .expect("the client must start");

    let (status, received) = http_post(handle.local_addr(), "/v1/messages", b"{\"x\":1}").await;
    assert_eq!(status, 200);
    assert_eq!(
        received, expected,
        "flush boundaries must not perturb the plaintext"
    );

    handle.shutdown().await;
    fixture.shutdown().await;
}

/// The client's `down_wire` must count the same bytes the server does:
/// `RESPONSE_CHUNK` payload lengths, not decoded plaintext plus frame headers.
///
/// Before this test the client added `10 + 8 + plaintext` per chunk and the
/// exact head/end frame sizes, while the server counted only the compressed
/// payload. For a compressed response that made the client figure larger than
/// the plaintext it was meant to describe and unusable next to `server.jsonl`.
#[tokio::test]
async fn client_and_server_agree_on_down_wire_for_a_compressed_response() {
    let mut body = Vec::new();
    while body.len() < 64 * 1024 {
        body.extend_from_slice(
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0}\n\n",
        );
    }
    let body = Bytes::from(body);

    let captured: Arc<Mutex<Option<Record>>> = Arc::new(Mutex::new(None));
    let sink = {
        let captured = Arc::clone(&captured);
        Arc::new(FnSink::new(move |event: Event| {
            if let Event::Completed { record } = event {
                *captured.lock().expect("record slot") = Some(record);
            }
        })) as Arc<dyn EventSink>
    };

    let stats = Arc::new(Stats::open(None, None).expect("stats"));
    let fixture = start_fixture_stats(
        constant(200, body.clone()),
        ServerOptions::default(),
        None,
        None,
        Arc::clone(&stats),
    )
    .await;
    let handle = Client::start(
        client_config(fixture.addr, FeaturePolicy::downlink_only()),
        sink,
    )
    .await
    .expect("the client must start");

    let (status, received) = http_post(handle.local_addr(), "/v1/messages", b"{\"x\":1}").await;
    assert_eq!(status, 200);
    assert_eq!(received, body.to_vec());

    // The client emits `Completed` after `RESPONSE_END`; the server records
    // just before writing that frame, so the snapshot is already final.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while stats.snapshot().down_raw == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let record = captured
        .lock()
        .expect("record slot")
        .clone()
        .expect("the request must complete");
    let snapshot = stats.snapshot();

    assert_eq!(record.response_encoding, "zstd");
    assert_eq!(record.down_raw, body.len() as u64, "plaintext delivered");
    assert_eq!(snapshot.down_raw, body.len() as u64, "plaintext served");
    assert_eq!(
        record.down_wire, snapshot.down_wire,
        "client and server must report the same downlink wire figure"
    );
    assert!(
        record.down_wire < record.down_raw,
        "a compressed response's payload must be smaller than its plaintext: {} vs {}",
        record.down_wire,
        record.down_raw
    );

    handle.shutdown().await;
    fixture.shutdown().await;
}
