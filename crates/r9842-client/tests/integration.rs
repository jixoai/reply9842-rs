//! Integration tests over the real `r9842-session` crate.
//!
//! These tests drive a real TLS fake server (the same scripted framing helper
//! the e2e/resume suites use) through the client, and they assert the
//! cross-crate seams that unit tests cannot: session framing, base history,
//! dcz2 request encoding, downlink zstd decoding and history degradation.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use r9842_client::config::FeaturePolicy;
use r9842_client::events::{Event, EventSink, Record};
use r9842_client::{Client, Config, RouteConfig, TransportKind};
use r9842_wire::{Feature, Headers, RequestEncoding, ResponseEncoding, ResponseHead};
use tokio::sync::Mutex;

use common::{FakeServer, Response, Step, assert_port_closed, raw_http};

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

fn head(body_len: i64) -> ResponseHead {
    ResponseHead {
        request_id: 1,
        status: 200,
        flags: r9842_wire::ResponseFlags::NONE,
        encoding: ResponseEncoding::Identity,
        body_len,
        headers: Headers::new(),
    }
}

fn record_of(events: &[Event]) -> Option<Record> {
    events.iter().find_map(|event| match event {
        Event::Completed { record } | Event::Failed { record } => Some(record.clone()),
        _ => None,
    })
}

fn config_for(
    server: SocketAddr,
    features: FeaturePolicy,
    history: PathBuf,
    history_bytes: u64,
) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: format!("localhost:{}", server.port()),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features,
        history_dir: history,
        history_bytes,
        local_addr: None,
        routes: vec![RouteConfig {
            insecure: true,
            ..RouteConfig::direct("route-a", format!("127.0.0.1:{}", server.port()))
        }],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

/// A history directory that lives exactly as long as the test.
fn history_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(tag)
        .tempdir()
        .expect("history dir")
}

const DELTA_ALL: Feature = Feature::DELTA.union(Feature::RESUME);

#[tokio::test]
async fn identity_stream_and_resume_over_the_real_session() {
    // Connection 1 is cut after 6 of 12 plaintext bytes; connection 2 serves
    // the rest through RESUME. This is the full identity + resume path through
    // `r9842_session::Session`, not the old handwritten adapter.
    let server = FakeServer::start(|connection| {
        if connection == 0 {
            vec![Step::DropMidBody(
                head(12),
                vec![Bytes::from_static(b"first-")],
            )]
        } else {
            vec![Step::Resume {
                status: 200,
                complete_head: None,
                chunks: vec![Bytes::from_static(b"second")],
            }]
        }
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::resume_only(), PathBuf::new(), 0),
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
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"first-second");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    assert_eq!(snapshot.resumes.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot.resumes[0].from, 6);
    assert_eq!(snapshot.resumes[0].idem_key, snapshot.requests[0].idem_key);
    assert_eq!(snapshot.connections, 2);
    // The real session advertises RESUME; the server's RESUME feature was
    // negotiated and the request asked for retention.
    assert_eq!(snapshot.requests[0].flags.bits() & 0x02, 0x02);

    let events = sink.snapshot().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Resumed { from: 6, .. })),
        "expected a Resume event from 6: {events:?}"
    );
    let record = record_of(&events).expect("terminal record");
    assert_eq!(record.down_raw, 12);
    // `down_wire` is the sum of `RESPONSE_CHUNK` payload lengths, the same
    // quantity the server logs. Both legs count: six bytes in the severed
    // first response plus six in the resumed one. Frame headers, the head and
    // `RESPONSE_END` are deliberately excluded.
    assert_eq!(
        record.down_wire, 12,
        "down_wire counts chunk payload bytes: {record:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn delta_miss_reissues_identity_and_forgets_the_base() {
    // Connection 1 serves the warm-up identity request and then answers
    // DELTA_MISS for the delta request on the same pooled session. Connection
    // 2 serves the identity re-issue.
    let body = delta_body();
    let server = FakeServer::start_with_features(DELTA_ALL, |connection| {
        if connection == 0 {
            vec![
                Step::Respond(Response::ok(vec![Bytes::from_static(b"warm")])),
                Step::DeltaMiss,
            ]
        } else {
            vec![Step::ServeRepeatedly(Response::ok(vec![
                Bytes::from_static(b"payload"),
            ]))]
        }
    })
    .await
    .expect("fake server binds");

    let dir = history_dir("r9842-delta-miss");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    // Warm-up: nothing is in history yet, so it goes out as identity and its
    // body is remembered afterwards.
    let warm_up = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Case: warm-up\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    let first = raw_http(handle.local_addr(), &warm_up)
        .await
        .expect("warm-up request completes");
    assert_eq!(first.status, 200);
    wait_for_history_bodies(dir.path(), 1).await;

    // Same body, different idem key: the history base applies, so the request
    // is dcz2. The server answers DELTA_MISS before any head.
    let delta_request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Case: delta\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    let second = raw_http(handle.local_addr(), &delta_request)
        .await
        .expect("second request completes");
    assert_eq!(second.status, 200);

    // The second logical request produced a dcz2 attempt and then a
    // no-base re-issue on a fresh connection, keeping the idem key.
    //
    // Both no-base requests (the empty-history warm-up and the post-miss
    // re-issue) are plain zstd, not identity: the 26 KiB body compresses well
    // and `RequestEncoding::Zstd` needs no `DELTA` negotiation. The dcz2
    // attempt in the middle is unchanged.
    let snapshot = server.snapshot();
    assert_eq!(
        snapshot.requests.len(),
        3,
        "second logical request must produce a delta attempt plus a re-issue: {snapshot:?}"
    );
    assert_eq!(snapshot.requests[0].encoding, RequestEncoding::Zstd);
    assert_eq!(snapshot.requests[1].encoding, RequestEncoding::Dcz2);
    assert_eq!(snapshot.requests[2].encoding, RequestEncoding::Zstd);
    assert_eq!(
        snapshot.requests[1].idem_key, snapshot.requests[2].idem_key,
        "a delta-miss re-issue keeps the logical request identity"
    );
    assert_eq!(snapshot.requests[2].base_id, [0u8; 32]);
    // The re-issue must be a decodable, byte-exact frame, not just another
    // blob: this server applies no dictionary, exactly like a peer that
    // rejected the delta base.
    assert_eq!(snapshot.zstds.len(), 2, "{snapshot:?}");
    for decoded in &snapshot.zstds {
        assert_eq!(
            decoded.plaintext.as_deref(),
            Ok(&body[..]),
            "the no-base fallback must round-trip the plaintext: {snapshot:?}"
        );
    }
    let deltas = &snapshot.deltas;
    assert_eq!(deltas.len(), 1, "{snapshot:?}");
    assert_eq!(
        deltas[0].plaintext.as_deref(),
        Ok(&body[..]),
        "the fake server must recover the plaintext from the picked base"
    );

    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::DeltaMiss {
                will_reissue: true,
                ..
            }
        )),
        "expected a re-issuing DeltaMiss event: {events:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn delta_miss_is_not_a_route_failure() {
    // Same scenario as `delta_miss_reissues_identity_and_forgets_the_base`,
    // but the assertion is about route health: the miss is a protocol event
    // on a healthy line, so it must not count as a failure, must not enter
    // the success rate and must not add down-weighting.
    let body = delta_body();
    let server = FakeServer::start_with_features(DELTA_ALL, |connection| {
        if connection == 0 {
            vec![
                Step::Respond(Response::ok(vec![Bytes::from_static(b"warm")])),
                Step::DeltaMiss,
            ]
        } else {
            vec![Step::ServeRepeatedly(Response::ok(vec![
                Bytes::from_static(b"payload"),
            ]))]
        }
    })
    .await
    .expect("fake server binds");

    let dir = history_dir("r9842-delta-miss-health");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let warm_up = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Case: warm-up\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    let first = raw_http(handle.local_addr(), &warm_up)
        .await
        .expect("warm-up request completes");
    assert_eq!(first.status, 200);
    wait_for_history_bodies(dir.path(), 1).await;

    // Before the delta attempt: one completion, no failures. The warm-up is
    // the only recorded outcome, so this is the baseline the miss must leave
    // untouched.
    let before = handle.route_snapshots();
    let route = before.first().expect("one enabled route");
    assert_eq!(route.failure, 0, "baseline: {route:?}");
    assert_eq!(route.success, 1, "baseline: {route:?}");
    assert_eq!(route.rate, Some(1.0), "baseline: {route:?}");
    assert_eq!(route.consecutive_failures, 0, "baseline: {route:?}");

    let delta_request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Case: delta\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    let second = raw_http(handle.local_addr(), &delta_request)
        .await
        .expect("second request completes");
    assert_eq!(second.status, 200);

    // The miss happened: the delta attempt was answered with DELTA_MISS and
    // the identity re-issue completed.
    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::DeltaMiss {
                will_reissue: true,
                ..
            }
        )),
        "the scenario must actually produce a miss: {events:?}"
    );

    // The delta attempt did not complete, so it adds no completion and no
    // sample of its own; the identity re-issue did complete, so the totals are
    // two real completions and still zero failures. What matters is `failure`,
    // the consecutive count and the rate the GUI renders.
    let after = handle.route_snapshots();
    let route = after.first().expect("one enabled route");
    assert_eq!(
        route.failure, 0,
        "a miss is a protocol event, not a route failure: {route:?}"
    );
    assert_eq!(
        route.consecutive_failures, 0,
        "a miss must not add down-weighting: {route:?}"
    );
    assert_eq!(
        route.rate,
        Some(1.0),
        "a miss must not pollute the success rate: {route:?}"
    );
    // Two completions, two samples: the warm-up and the identity re-issue.
    // The failed delta attempt contributes neither (it transferred nothing).
    assert_eq!(
        route.success, 2,
        "only the two completed responses may count as successes: {route:?}"
    );
    // The delta attempt failed with DELTA_MISS and must not contribute a
    // sample of its own; only the two completed exchanges may be eligible.
    // Whether each exchange is large/slow enough to enter the bandwidth
    // sample window is timing- and size-dependent, so assert the upper bound
    // rather than a brittle exact count.
    assert!(
        route.samples <= 2,
        "the miss may not contribute a timing sample: {route:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn second_identical_body_uses_a_delta_base_and_shrinks_up_wire() {
    let body = delta_body();
    let server = FakeServer::start_with_features(DELTA_ALL, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");

    let dir = history_dir("r9842-delta-hit");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );

    // First request: empty history, so no base, and the body is remembered.
    // With no base and a 26 KiB body the plan is plain zstd, which already
    // shrinks the upload — the figure the delta below must beat.
    let first = raw_http(handle.local_addr(), &request)
        .await
        .expect("first request completes");
    assert_eq!(first.status, 200);
    wait_for_history_bodies(dir.path(), 1).await;
    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    assert_eq!(snapshot.requests[0].encoding, RequestEncoding::Zstd);
    assert_eq!(
        snapshot.zstds[0].plaintext.as_deref(),
        Ok(&body[..]),
        "the no-base fallback must be a decodable frame: {snapshot:?}"
    );
    let identity_wire = wire_len(&snapshot.requests[0]);

    // Second request with the same body: a delta base is available.
    let second = raw_http(handle.local_addr(), &request)
        .await
        .expect("second request completes");
    assert_eq!(second.status, 200);
    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 2, "{snapshot:?}");
    assert_eq!(snapshot.requests[1].encoding, RequestEncoding::Dcz2);
    assert_eq!(
        snapshot.requests[1].result_id, snapshot.requests[0].result_id,
        "both requests carry the same plaintext result id"
    );
    assert_eq!(
        snapshot.requests[1].base_id, snapshot.requests[0].result_id,
        "the base is the body id of the first request"
    );
    assert_eq!(snapshot.deltas.len(), 1, "{snapshot:?}");
    let recovered = snapshot.deltas[0]
        .plaintext
        .as_deref()
        .expect("server decodes the delta");
    assert_eq!(recovered, &body[..]);

    let delta_wire = wire_len(&snapshot.requests[1]);
    assert!(
        delta_wire < identity_wire,
        "delta must shrink the upload against the zstd fallback: no-base={identity_wire} delta={delta_wire}"
    );
    assert!(
        delta_wire * 2 < identity_wire,
        "the repeated JSON body must compress well below half the plain-zstd upload: no-base={identity_wire} delta={delta_wire}"
    );

    let events = sink.snapshot().await;
    let completed: Vec<&Record> = events
        .iter()
        .filter_map(|event| match event {
            Event::Completed { record } => Some(record),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 2, "{events:?}");
    assert_eq!(completed[0].request_encoding, "zstd");
    assert_eq!(completed[1].request_encoding, "dcz2");
    assert!(completed[1].delta_reused_bytes > 0, "{:?}", completed[1]);
    assert_eq!(
        completed[0].delta_reused_bytes, 0,
        "a no-base plan must not claim reused bytes: {:?}",
        completed[0]
    );
    assert!(
        completed[0].up_wire < completed[0].up_raw,
        "the zstd fallback must be smaller than the plaintext: {:?}",
        completed[0]
    );
    assert!(
        completed[1].up_wire < completed[0].up_wire,
        "the delta upload must be smaller: {:?} vs {:?}",
        completed[0],
        completed[1]
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn a_different_body_does_not_use_the_history_base() {
    let first_body = delta_body();
    let mut second_body = first_body.clone();
    // Replace every byte so no 4 KiB block can match.
    second_body.fill(b'z');

    let server = FakeServer::start_with_features(DELTA_ALL, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let dir = history_dir("r9842-no-hit");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        sink,
    )
    .await
    .expect("client starts");

    for body in [&first_body, &second_body] {
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            String::from_utf8_lossy(body),
        );
        let response = raw_http(handle.local_addr(), &request)
            .await
            .expect("request completes");
        assert_eq!(response.status, 200);
    }

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 2, "{snapshot:?}");
    for request in &snapshot.requests {
        assert_eq!(
            request.encoding,
            RequestEncoding::Zstd,
            "a body with no reusable block must fall back to plain zstd: {snapshot:?}"
        );
        assert_eq!(request.base_id, [0u8; 32]);
    }
    assert!(snapshot.deltas.is_empty(), "{snapshot:?}");
    // Neither body is a base hit, so neither may claim one: the upload has to
    // be a frame the peer can inflate with no dictionary at all.
    assert_eq!(snapshot.zstds.len(), 2, "{snapshot:?}");
    for decoded in &snapshot.zstds {
        assert!(
            decoded.plaintext.is_ok(),
            "the no-base frame must decode without a dictionary: {snapshot:?}"
        );
    }

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn downlink_zstd_is_decoded_before_the_downstream() {
    let plaintext = b"event: delta\ndata: hello world\n\n";
    let server =
        FakeServer::start_with_features(Feature::RESUME.union(Feature::DOWNLINK_ZSTD), |_| {
            vec![Step::Respond(Response::zstd(plaintext))]
        })
        .await
        .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::downlink_only(),
            PathBuf::new(),
            0,
        ),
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
    assert_eq!(response.body, plaintext, "the body must be plaintext");
    // The client did not add a content-encoding of its own: it decoded the
    // stream itself.
    assert!(response.header("content-encoding").is_none());

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x01,
        0x01,
        "downlink-zstd=On must ask for a compressed response"
    );
    assert_eq!(
        snapshot.hellos[0].features & Feature::DOWNLINK_ZSTD,
        Feature::DOWNLINK_ZSTD
    );

    let events = sink.snapshot().await;
    let record = record_of(&events).expect("terminal record");
    assert_eq!(record.response_encoding, "zstd");
    assert_eq!(record.down_raw, plaintext.len() as u64);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn downlink_zstd_off_does_not_request_compression() {
    let server = FakeServer::start(|_| {
        vec![Step::Respond(Response::ok(vec![Bytes::from_static(
            b"plain",
        )]))]
    })
    .await
    .expect("fake server binds");
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::plain(), PathBuf::new(), 0),
        Arc::new(CollectSink::default()),
    )
    .await
    .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.body, b"plain");

    let snapshot = server.snapshot();
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x01,
        0x00,
        "Off must not request a compressed response"
    );
    assert_eq!(
        snapshot.hellos[0].features & Feature::DOWNLINK_ZSTD,
        Feature::NONE,
        "Off must not advertise DOWNLINK_ZSTD"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn delta_with_unusable_history_directory_degrades_to_identity() {
    // A path under a regular file can never become a directory, so
    // `DiskHistory::open` fails and the delta layer must fall back to identity
    // instead of failing requests.
    let file = tempfile::NamedTempFile::new().expect("temp file");
    let blocked = file.path().join("history");
    let server = FakeServer::start_with_features(DELTA_ALL, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");

    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            blocked,
            8 * 1024 * 1024,
        ),
        Arc::new(CollectSink::default()),
    )
    .await
    .expect("client starts even with an unusable history directory");

    for _ in 0..2 {
        let response = raw_http(
            handle.local_addr(),
            "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await
        .expect("request completes");
        assert_eq!(response.status, 200, "raw: {:?}", response.raw);
        assert_eq!(response.body, b"ok");
    }

    let snapshot = server.snapshot();
    // The client still advertises DELTA (the layer is On), but no base can be
    // picked, so both bodies go out as identity.
    assert_eq!(snapshot.hellos[0].features & Feature::DELTA, Feature::DELTA);
    assert_eq!(snapshot.requests.len(), 2);
    for request in &snapshot.requests {
        assert_eq!(request.encoding, RequestEncoding::Identity);
    }
    assert!(snapshot.deltas.is_empty());

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn server_without_delta_feature_gets_identity_even_with_delta_on() {
    // The client enables delta and the history has a base ready, but the
    // server only advertises RESUME. The request must fall back rather than
    // send a dcz2 body the server cannot decode.
    //
    // The fallback is plain zstd, not identity: `RequestEncoding::Zstd` is the
    // base wire encoding and needs no `DELTA` negotiation at all, so a peer
    // that advertises `RESUME` alone still accepts and decodes it. Identity
    // here would re-send 26 KiB in the clear for no reason.
    let body = delta_body();
    let server = FakeServer::start_with_features(Feature::RESUME, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let dir = history_dir("r9842-not-negotiated");
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        Arc::new(CollectSink::default()),
    )
    .await
    .expect("client starts");

    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    for _ in 0..2 {
        let response = raw_http(handle.local_addr(), &request)
            .await
            .expect("request completes");
        assert_eq!(response.status, 200);
    }

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 2);
    for request in &snapshot.requests {
        assert_eq!(
            request.encoding,
            RequestEncoding::Zstd,
            "a peer without DELTA must still take a plain zstd body: {snapshot:?}"
        );
        assert_eq!(request.base_id, [0u8; 32]);
    }
    assert!(snapshot.deltas.is_empty());
    assert_eq!(snapshot.zstds.len(), 2, "{snapshot:?}");
    for decoded in &snapshot.zstds {
        assert_eq!(
            decoded.plaintext.as_deref(),
            Ok(&body[..]),
            "the no-DELTA fallback must round-trip without a dictionary: {snapshot:?}"
        );
    }

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn history_survives_a_client_restart() {
    // A body remembered by one client instance is picked by the next one from
    // the same directory: the on-disk index is the only shared state.
    let dir = history_dir("r9842-restart");
    let body = delta_body();
    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );

    let server = FakeServer::start_with_features(DELTA_ALL, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");

    {
        let handle = Client::start(
            config_for(
                server.addr,
                FeaturePolicy::delta_only(),
                dir.path().to_path_buf(),
                8 * 1024 * 1024,
            ),
            Arc::new(CollectSink::default()),
        )
        .await
        .expect("first client starts");
        let response = raw_http(handle.local_addr(), &request)
            .await
            .expect("warm-up request completes");
        assert_eq!(response.status, 200);
        wait_for_history_bodies(dir.path(), 1).await;
        handle.shutdown().await;
    }

    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        Arc::new(CollectSink::default()),
    )
    .await
    .expect("second client starts");
    let response = raw_http(handle.local_addr(), &request)
        .await
        .expect("second request completes");
    assert_eq!(response.status, 200);

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 2, "{snapshot:?}");
    // The first client's empty history means no base, so plain zstd; the
    // second client's persisted base means dcz2. Both shrink the upload, but
    // only the second is a delta.
    assert_eq!(snapshot.requests[0].encoding, RequestEncoding::Zstd);
    assert_eq!(
        snapshot.requests[1].encoding,
        RequestEncoding::Dcz2,
        "a fresh client must find the base persisted by the previous one"
    );
    assert_eq!(snapshot.deltas.len(), 1);
    assert_eq!(
        snapshot.deltas[0].plaintext.as_deref(),
        Ok(&body[..]),
        "the persisted body must still decode"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// Waits until the history directory contains at least `bodies` body files.
///
/// `remember` runs after `Completed` is emitted, so a test that asserts on the
/// *next* request has to observe the write instead of racing it.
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

/// A JSON-ish request body large enough to hold several 4 KiB blocks.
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

/// A no-base request goes out as plain zstd and measurably shrinks.
///
/// This is the size half of `#9` item 1: a fresh client has no history, so no
/// base can be picked, and before the fallback the whole body went out in the
/// clear. The assertions are numeric, not structural — `up_wire` and `up_raw`
/// from the completion record are what the tunnel actually moved, and the
/// fake server's decode proves the frame is valid without a dictionary.
#[tokio::test]
async fn a_no_base_request_is_zstd_and_shrinks_up_wire() {
    let body = delta_body();
    assert!(
        body.len() >= 16 * 1024,
        "the fixture must be well above the threshold, got {}",
        body.len()
    );

    let server = FakeServer::start_with_features(DELTA_ALL, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");

    let dir = history_dir("r9842-no-base-zstd");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    let response = raw_http(handle.local_addr(), &request)
        .await
        .expect("request completes");
    assert_eq!(response.status, 200);

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1, "{snapshot:?}");
    assert_eq!(
        snapshot.requests[0].encoding,
        RequestEncoding::Zstd,
        "an empty history means no base, so the plan must be plain zstd: {snapshot:?}"
    );
    assert_eq!(
        snapshot.requests[0].base_id, [0u8; 32],
        "a zstd plan must not carry a delta base"
    );
    // Nothing was remembered before this request, so there is no delta to
    // decode — only the frame.
    assert!(snapshot.deltas.is_empty(), "{snapshot:?}");
    assert_eq!(snapshot.zstds.len(), 1, "{snapshot:?}");
    assert_eq!(
        snapshot.zstds[0].plaintext.as_deref(),
        Ok(&body[..]),
        "the frame must round-trip the exact plaintext: {snapshot:?}"
    );

    let events = sink.snapshot().await;
    let record = events
        .iter()
        .find_map(|event| match event {
            Event::Completed { record } => Some(record.clone()),
            _ => None,
        })
        .expect("the request completed");
    assert_eq!(record.request_encoding, "zstd");
    assert_eq!(record.up_raw, body.len() as u64);
    assert!(
        record.up_wire < record.up_raw,
        "the zstd upload must be smaller than the plaintext: up_wire={} up_raw={}",
        record.up_wire,
        record.up_raw
    );
    // The fixture is redundant JSON, so the real ratio is far below half;
    // asserting half keeps the test honest about "measurably", not a
    // threshold-tuning accident.
    assert!(
        record.up_wire * 2 < record.up_raw,
        "plain zstd must at least halve this body: up_wire={} up_raw={}",
        record.up_wire,
        record.up_raw
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// A body under the measured threshold stays identity even with no base.
///
/// The complement of the test above: the fallback must not fire for a body
/// short enough that the ~13–14 B zstd frame header dominates. A 2-byte body
/// is far under [`r9842_client`]'s threshold, so this pins "don't zstd just to
/// have zstd".
#[tokio::test]
async fn a_short_no_base_request_stays_identity() {
    let server = FakeServer::start_with_features(DELTA_ALL, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");

    let dir = history_dir("r9842-no-base-short");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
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
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"ok");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1, "{snapshot:?}");
    assert_eq!(
        snapshot.requests[0].encoding,
        RequestEncoding::Identity,
        "a 2-byte body must not be zstd-encoded: {snapshot:?}"
    );
    assert_eq!(snapshot.requests[0].body.as_ref(), b"{}");
    assert!(
        snapshot.zstds.is_empty(),
        "no frame may be produced below the threshold: {snapshot:?}"
    );

    let events = sink.snapshot().await;
    let record = events
        .iter()
        .find_map(|event| match event {
            Event::Completed { record } => Some(record.clone()),
            _ => None,
        })
        .expect("the request completed");
    assert_eq!(record.request_encoding, "identity");
    // `up_wire` is the `REQUEST` body payload only (#21), so an identity body
    // equals `up_raw` exactly: no frame overhead is counted on either side.
    assert_eq!(record.up_raw, 2);
    assert_eq!(
        record.up_wire, record.up_raw,
        "an identity body is the whole wire figure under payload accounting: {record:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// A delta hit on a peer that did not negotiate `DELTA` degrades to plain zstd.
///
/// This is the case that is easy to get wrong: `RequestEncoding::Zstd` needs no
/// `DELTA` negotiation, so a base hit on a `RESUME`-only peer must not silently
/// become identity. The dcz2 payload is unusable (its frame was compressed
/// against a dictionary the peer will not apply), so the client re-encodes the
/// plaintext without one. Asserting `Zstd` *and* a smaller `up_wire` proves the
/// re-encode actually happened rather than a fallback to the raw body.
#[tokio::test]
async fn a_delta_hit_on_a_no_delta_peer_degrades_to_zstd() {
    let body = delta_body();
    let server = FakeServer::start_with_features(Feature::RESUME, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");

    let dir = history_dir("r9842-nodelta-zstd");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::delta_only(),
            dir.path().to_path_buf(),
            8 * 1024 * 1024,
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body),
    );
    // Two requests: the first is a no-base zstd, the second is a history hit
    // that this peer cannot take as dcz2.
    for _ in 0..2 {
        let response = raw_http(handle.local_addr(), &request)
            .await
            .expect("request completes");
        assert_eq!(response.status, 200);
    }

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 2, "{snapshot:?}");
    for request in &snapshot.requests {
        assert_eq!(
            request.encoding,
            RequestEncoding::Zstd,
            "a base hit on a no-DELTA peer must still be compressed: {snapshot:?}"
        );
        assert_eq!(request.base_id, [0u8; 32]);
    }
    assert!(
        snapshot.deltas.is_empty(),
        "no dcz2 body may reach a peer that did not negotiate DELTA: {snapshot:?}"
    );
    assert_eq!(snapshot.zstds.len(), 2, "{snapshot:?}");
    for decoded in &snapshot.zstds {
        assert_eq!(
            decoded.plaintext.as_deref(),
            Ok(&body[..]),
            "every frame must round-trip: {snapshot:?}"
        );
    }

    let events = sink.snapshot().await;
    let completed: Vec<&Record> = events
        .iter()
        .filter_map(|event| match event {
            Event::Completed { record } => Some(record),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 2, "{events:?}");
    for record in &completed {
        assert_eq!(record.request_encoding, "zstd");
        assert!(
            record.up_wire < record.up_raw,
            "the degraded hit must still shrink: {record:?}"
        );
    }

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// Encoded frame length of a request, computed from the canonical encoder.
fn wire_len(request: &r9842_wire::Request) -> usize {
    use r9842_wire::EncodePayload;
    request
        .to_frame()
        .and_then(|frame| frame.encode())
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

/// The integration suite must not leave background tasks behind; this keeps
/// `Duration` in use for the shared helpers even when no test needs it directly.
#[allow(dead_code)]
const _ASSERT_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn resume_on_without_negotiated_resume_still_streams() {
    // resume=On and a server that advertises no RESUME: the client must not set
    // RESUME_ENABLED (the server would answer 1003) and must simply stream.
    let server = FakeServer::start_with_features(Feature::NONE, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"plain"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::resume_only(), PathBuf::new(), 0),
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
    assert_eq!(response.body, b"plain");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1, "{snapshot:?}");
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x02,
        0x00,
        "RESUME_ENABLED must not be set when the server did not negotiate RESUME"
    );
    let events = sink.snapshot().await;
    let record = record_of(&events).expect("terminal record");
    assert!(record.err.is_empty(), "{record:?}");

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn downlink_on_without_negotiated_downlink_does_not_ask_for_compression() {
    let server = FakeServer::start_with_features(Feature::RESUME, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"plain"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::downlink_only(),
            PathBuf::new(),
            0,
        ),
        Arc::new(CollectSink::default()),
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

    let snapshot = server.snapshot();
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x01,
        0x00,
        "ACCEPT_DOWN_ZSTD must not be set when the server did not negotiate it"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// The replay plugin's compatibility trap, which is the reason the flag is
/// conditional rather than optimistic.
///
/// A server that does not offer `IDEMPOTENT_REPLAY` answers a request carrying
/// that flag with `1003 UNSUPPORTED_FEATURE` and **rejects it outright** — the
/// request does not degrade, it fails. So `replay = On` (the default) on a
/// deployment without the plugin must produce exactly the traffic of a client
/// that never heard of replay.
#[tokio::test]
async fn replay_on_without_negotiated_replay_does_not_set_the_flag() {
    let server = FakeServer::start_with_features(Feature::RESUME, |_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"plain"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let policy = FeaturePolicy {
        replay: r9842_client::Toggle::On,
        ..FeaturePolicy::default()
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, policy, PathBuf::new(), 0),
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
    assert_eq!(response.body, b"plain");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1, "{snapshot:?}");
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x04,
        0x00,
        "IDEMPOTENT_REPLAY must not be set when the server did not negotiate it"
    );
    // The HELLO still advertises it: that is how the server learns it may
    // offer the bit back. Only the per-request flag is conditional.
    assert_eq!(
        snapshot.hellos[0].features & Feature::IDEMPOTENT_REPLAY,
        Feature::IDEMPOTENT_REPLAY,
        "the client must advertise replay so a server that has it can offer it"
    );

    let events = sink.snapshot().await;
    let record = record_of(&events).expect("terminal record");
    assert!(record.err.is_empty(), "{record:?}");

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// The positive half: when the server does offer the bit, the request carries
/// the flag. Without this the conditional above could pass by never setting it
/// at all.
#[tokio::test]
async fn replay_on_with_negotiated_replay_sets_the_flag() {
    let server =
        FakeServer::start_with_features(Feature::RESUME | Feature::IDEMPOTENT_REPLAY, |_| {
            vec![Step::ServeRepeatedly(Response::ok(vec![
                Bytes::from_static(b"plain"),
            ]))]
        })
        .await
        .expect("fake server binds");
    let policy = FeaturePolicy {
        replay: r9842_client::Toggle::On,
        ..FeaturePolicy::default()
    };
    let handle = Client::start(
        config_for(server.addr, policy, PathBuf::new(), 0),
        Arc::new(CollectSink::default()),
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

    let snapshot = server.snapshot();
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x04,
        0x04,
        "a negotiated replay feature must be asked for on the request"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// `replay = Off` must not advertise the feature at all, so a server that has
/// it never offers it back — the switch has to work before the first byte.
#[tokio::test]
async fn replay_off_does_not_advertise_the_feature() {
    let server =
        FakeServer::start_with_features(Feature::RESUME | Feature::IDEMPOTENT_REPLAY, |_| {
            vec![Step::ServeRepeatedly(Response::ok(vec![
                Bytes::from_static(b"plain"),
            ]))]
        })
        .await
        .expect("fake server binds");
    let policy = FeaturePolicy {
        replay: r9842_client::Toggle::Off,
        ..FeaturePolicy::default()
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, policy, PathBuf::new(), 0),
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

    let snapshot = server.snapshot();
    assert_eq!(
        snapshot.hellos[0].features & Feature::IDEMPOTENT_REPLAY,
        Feature::NONE,
        "replay=Off must not put the bit in HELLO"
    );
    assert_eq!(
        snapshot.requests[0].flags.bits() & 0x04,
        0x00,
        "replay=Off must not set the request flag"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}
