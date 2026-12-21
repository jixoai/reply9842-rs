//! `up_wire` accounting between the real client and the real server (#21).
//!
//! The uplink twin of `downlink_e2e.rs`'s `down_wire` pairing: a real
//! `r9842-client` pipeline against a real `r9842-server`, with both sides'
//! records compared for the same logical request.
//!
//! The server has always counted `request.body.len()` — the `REQUEST` `body`
//! payload. The client used to count the whole frame (header, fixed fields,
//! method, path and header block included), so the same request could not be
//! compared across `client.jsonl` and `server.jsonl`. #17 fixed the downlink
//! half; this file pins the uplink half.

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

use common::{constant, start_fixture_stats};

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

/// Splits a `Connection: close` response into status and body, de-chunking it.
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
    (status, body)
}

fn client_config(
    server: SocketAddr,
    features: FeaturePolicy,
    history: std::path::PathBuf,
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
        history_dir: history,
        history_bytes: 8 * 1024 * 1024,
        local_addr: None,
        routes: vec![route],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

/// A JSON-ish body large enough for zstd to shrink it and for a delta base
/// to be worth picking.
fn delta_body() -> Vec<u8> {
    let mut body = String::from("{\"model\":\"claude-3\",\"messages\":[");
    for index in 0..400 {
        if index > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            "{{\"role\":\"user\",\"content\":\"block {index:03} lorem ipsum dolor sit amet\"}}"
        ));
    }
    body.push_str("]}");
    body.into_bytes()
}

/// Waits until the client's history holds at least `bodies` delta baselines.
async fn wait_for_history_bodies(dir: &std::path::Path, bodies: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.ends_with(".bin"))
                    })
                    .count()
            })
            .unwrap_or(0);
        if count >= bodies {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "history never reached {bodies} bodies (last count {count})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Collects `Completed` records and lets the caller wait for a count.
fn collecting_sink() -> (Arc<dyn EventSink>, Arc<Mutex<Vec<Record>>>) {
    let records: Arc<Mutex<Vec<Record>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&records);
    let sink = Arc::new(FnSink::new(move |event: Event| {
        if let Event::Completed { record } = event {
            capture.lock().expect("record slot").push(record);
        }
    })) as Arc<dyn EventSink>;
    (sink, records)
}

/// The identity case, stated alone because it is the decisive one: the client
/// used to report `up_raw + frame overhead` for a request with no encoding,
/// so a 2-byte body read as ~100 bytes. Under payload accounting the two
/// figures are equal — and the server's `up_wire` for that request is the same
/// number.
#[tokio::test]
async fn client_and_server_agree_on_up_wire_for_an_identity_request() {
    let (sink, records) = collecting_sink();
    let stats = Arc::new(Stats::open(None, None).expect("stats"));
    let fixture = start_fixture_stats(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
        None,
        None,
        Arc::clone(&stats),
    )
    .await;
    let handle = Client::start(
        client_config(fixture.addr, FeaturePolicy::plain(), Default::default()),
        sink,
    )
    .await
    .expect("the client must start");

    let body = b"{\"x\":1}";
    let (status, received) = http_post(handle.local_addr(), "/v1/messages", body).await;
    assert_eq!(status, 200);
    assert_eq!(received, b"ok");

    let completed = wait_for_records(&records, 1).await;
    let record = &completed[0];
    assert_eq!(record.request_encoding, "identity");
    assert_eq!(record.up_raw, body.len() as u64);
    assert_eq!(
        record.up_wire,
        body.len() as u64,
        "identity: the REQUEST payload is the plaintext, no frame overhead: {record:?}"
    );
    // The server books the same payload. One request, so the total is that
    // request's figure — this is the cross-side equality #21 asks for.
    let snapshot = stats.snapshot();
    assert_eq!(snapshot.requests, 1);
    assert_eq!(
        snapshot.up_wire, record.up_wire,
        "client and server must report the same uplink payload figure"
    );

    handle.shutdown().await;
    fixture.shutdown().await;
}

/// The compressed cases: plain zstd (no base) and dcz2 (base reused). Both
/// are payloads, both are smaller than the plaintext, and the server's totals
/// are exactly the sum of the client's two figures.
#[tokio::test]
async fn client_and_server_agree_on_up_wire_for_zstd_and_dcz2() {
    let body = delta_body();
    assert!(
        body.len() > 16 * 1024,
        "the fixture must be large enough for zstd and a delta base"
    );

    let (sink, records) = collecting_sink();
    let stats = Arc::new(Stats::open(None, None).expect("stats"));
    // A dictionary is required: without one the server answers every dcz2
    // body with `DELTA_MISS`, and the client's re-issue is plain zstd — which
    // would test the fallback, not the delta encoding this case is about.
    let dict_dir = tempfile::tempdir().expect("dict dir");
    let dictionary = Arc::new(
        r9842_server::Dictionary::open(dict_dir.path().to_path_buf(), 8 << 20).expect("dictionary"),
    );
    let fixture = start_fixture_stats(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
        Some(Arc::clone(&dictionary)),
        None,
        Arc::clone(&stats),
    )
    .await;

    // Delta on so the second identical body goes out as dcz2. The first
    // request is the no-base path, which is plain zstd.
    let history = tempfile::tempdir().expect("history dir");
    let handle = Client::start(
        client_config(
            fixture.addr,
            FeaturePolicy::delta_only(),
            history.path().to_path_buf(),
        ),
        sink,
    )
    .await
    .expect("the client must start");

    for _ in 0..2 {
        let (status, received) = http_post(handle.local_addr(), "/v1/messages", &body).await;
        assert_eq!(status, 200);
        assert_eq!(received, b"ok");
        // The first body is retained as a base by a detached blocking task.
        wait_for_history_bodies(history.path(), 1).await;
    }

    let completed = wait_for_records(&records, 2).await;
    let (first, second) = (&completed[0], &completed[1]);
    assert_eq!(first.request_encoding, "zstd", "{first:?}");
    assert_eq!(second.request_encoding, "dcz2", "{second:?}");
    assert!(second.delta_reused_bytes > 0, "{second:?}");
    assert_eq!(first.delta_reused_bytes, 0, "{first:?}");

    // Payload accounting: a chosen encoding is smaller than the plaintext,
    // and never larger (the client only picks a plan that shrinks the body).
    assert_eq!(first.up_raw, body.len() as u64);
    assert_eq!(second.up_raw, body.len() as u64);
    assert!(
        first.up_wire < first.up_raw,
        "the zstd upload must be smaller than the plaintext: {first:?}"
    );
    assert!(
        second.up_wire < second.up_raw,
        "the delta upload must be smaller than the plaintext: {second:?}"
    );
    assert!(
        second.up_wire < first.up_wire,
        "the delta upload must be smaller than the plain zstd one: {first:?} vs {second:?}"
    );

    // The server's totals are the sum of the clients' payload figures — the
    // equality #21 asks for, stated on both requests at once.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while stats.snapshot().requests < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snapshot = stats.snapshot();
    assert_eq!(snapshot.requests, 2);
    assert_eq!(
        snapshot.up_wire,
        first.up_wire + second.up_wire,
        "client and server must sum to the same uplink payload figure"
    );
    assert_eq!(
        snapshot.up_raw,
        first.up_raw + second.up_raw,
        "the plaintext side must agree too"
    );

    handle.shutdown().await;
    fixture.shutdown().await;
}

/// Waits for at least `count` `Completed` records, then returns them.
async fn wait_for_records(records: &Arc<Mutex<Vec<Record>>>, count: usize) -> Vec<Record> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let held = records.lock().expect("record slot").clone();
        if held.len() >= count {
            return held;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never saw {count} completed records (last count {})",
            held.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
