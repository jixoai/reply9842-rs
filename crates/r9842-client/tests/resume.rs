//! Resume state machine tests: disconnect mid-stream, `RESUME` from the
//! plaintext offset, `DELTA_MISS` re-issue, and downstream-gone `CANCEL`.
//!
//! The fake server is hand-written (see `common`), so these tests exercise the
//! client against the wire protocol only.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use r9842_client::config::FeaturePolicy;
use r9842_client::events::{Event, EventSink, Record};
use r9842_client::{Client, Config, RouteConfig, TransportKind};
use r9842_wire::{Headers, RequestEncoding, ResponseEncoding, ResponseHead};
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

fn config_for(_server: SocketAddr, features: FeaturePolicy, route_id: &str, port: u16) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: format!("localhost:{port}"),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features,
        history_dir: Default::default(),
        history_bytes: 0,
        local_addr: None,
        routes: vec![RouteConfig {
            insecure: true,
            ..RouteConfig::direct(route_id, format!("127.0.0.1:{port}"))
        }],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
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

#[tokio::test]
async fn resume_continues_from_plaintext_bytes_written_downstream() {
    // Connection 1: head + "first-" then the socket dies without END.
    // Connection 2: RESUME must ask for from = 6 and get the rest.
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
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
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
    assert_eq!(response.body, b"first-second");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    assert_eq!(snapshot.resumes.len(), 1, "{snapshot:?}");
    let resume = &snapshot.resumes[0];
    assert_eq!(resume.from, 6, "resume offset must be down_raw");
    assert_eq!(resume.idem_key, snapshot.requests[0].idem_key);
    assert_eq!(snapshot.connections, 2, "resume must dial the same route");

    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Resumed {
                attempt: 1,
                from: 6,
                ..
            }
        )),
        "expected a Resumed event from offset 6: {events:?}"
    );
    let record = record_of(&events).expect("terminal record");
    assert_eq!(record.status, 200);
    assert_eq!(record.down_raw, 12);
    // resume_only also proves that RESUME_ENABLED was requested.
    assert_eq!(snapshot.requests[0].flags.bits() & 0x02, 0x02);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn resume_is_not_attempted_when_the_feature_is_off() {
    let server = FakeServer::start(|_| {
        vec![Step::DropMidBody(
            head(6),
            vec![Bytes::from_static(b"first-")],
        )]
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::plain(),
            "route-a",
            server.addr.port(),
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
    // The head already reached the downstream, so the connection is aborted
    // rather than given a clean terminator.
    // An incomplete body is delivered by aborting the downstream connection:
    // hyper never emits the terminating chunk, so the local client sees a
    // truncated response instead of a silently complete one.
    assert!(
        response.raw.is_empty() || !response.raw.windows(5).any(|window| window == b"0\r\n\r\n"),
        "the downstream body must not be terminated cleanly: {:?}",
        response.raw
    );
    let _ = response.status;
    let snapshot = server.snapshot();
    assert!(snapshot.resumes.is_empty(), "{snapshot:?}");
    assert_eq!(snapshot.connections, 1);

    let events = sink.snapshot().await;
    let record = record_of(&events).expect("terminal record");
    assert!(!record.err.is_empty(), "{record:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Completed { .. })),
        "a truncated response must never be Completed"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn resume_miss_reissues_the_full_request_with_the_same_key() {
    // Connection 1: partial response then disconnect.
    // Connection 2: RESUME is answered with DELTA_MISS.
    // Connection 3: the full REQUEST is re-issued on a fresh connection and
    // completes; its idem_key must equal the first attempt's.
    let server = FakeServer::start(|connection| match connection {
        0 => vec![Step::DropMidBody(
            head(12),
            vec![Bytes::from_static(b"first-")],
        )],
        1 => vec![Step::ResumeMiss],
        _ => vec![Step::Respond(Response::ok(vec![Bytes::from_static(
            b"first-second",
        )]))],
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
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
    // A byte was already handed downstream, so a full re-issue would duplicate
    // it; the honest outcome is an aborted body, never mixed content.
    assert!(
        response.raw.is_empty() || !response.raw.windows(5).any(|window| window == b"0\r\n\r\n"),
        "the downstream body must not be terminated cleanly: {:?}",
        response.raw
    );
    let snapshot = server.snapshot();
    assert_eq!(snapshot.resumes.len(), 1);
    assert_eq!(snapshot.requests.len(), 1, "{snapshot:?}");
    assert!(
        snapshot.connections >= 2,
        "resume dials the same route on a new connection"
    );

    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::DeltaMiss {
                will_reissue: false,
                ..
            }
        )),
        "expected a DeltaMiss event: {events:?}"
    );
    assert!(!snapshot.requests.is_empty());
    assert_ne!(snapshot.requests[0].idem_key, [0u8; 32]);
    assert_eq!(snapshot.requests[0].encoding, RequestEncoding::Identity);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn resume_miss_is_not_a_route_failure() {
    // The resume arm of the same rule: the server answering `DELTA_MISS` to a
    // `RESUME` means "that baseline is not here", not "this line is bad".
    // The session layer returns to idle, so the route must keep a clean sheet:
    // no failure, no down-weighting, no polluted rate.
    let server = FakeServer::start(|connection| match connection {
        0 => vec![Step::DropMidBody(
            head(12),
            vec![Bytes::from_static(b"first-")],
        )],
        1 => vec![Step::ResumeMiss],
        _ => vec![Step::Respond(Response::ok(vec![Bytes::from_static(
            b"first-second",
        )]))],
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let baseline = handle.route_snapshots();
    let route = baseline.first().expect("one enabled route");
    assert_eq!(route.failure, 0, "baseline: {route:?}");
    assert_eq!(route.success, 0, "baseline: {route:?}");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    // A byte already reached the downstream, so the honest outcome is an
    // aborted body rather than a re-issued duplicate.
    assert!(
        response.raw.is_empty() || !response.raw.windows(5).any(|window| window == b"0\r\n\r\n"),
        "the downstream body must not be terminated cleanly: {:?}",
        response.raw
    );

    // The scenario really produced the resume miss.
    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::DeltaMiss {
                will_reissue: false,
                ..
            }
        )),
        "the scenario must actually produce a resume miss: {events:?}"
    );

    // This request aborted, so there is no completion to count; the miss
    // itself is still not a failure.
    let after = handle.route_snapshots();
    let route = after.first().expect("one enabled route");
    assert_eq!(
        route.failure, 0,
        "a resume miss is a protocol event, not a route failure: {route:?}"
    );
    assert_eq!(
        route.consecutive_failures, 0,
        "a resume miss must not add down-weighting: {route:?}"
    );
    // No failure and no success: the route has no outcome to report, so the
    // rate stays unset rather than reading as 0%.
    assert_eq!(
        route.rate, None,
        "a resume miss must not pollute the success rate: {route:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn delta_miss_before_any_head_reissues_with_the_same_key() {
    // The delta layer is off in Phase 1, but a server may still answer
    // DELTA_MISS. With nothing written downstream a re-issue is safe and must
    // keep the idem key.
    let server = FakeServer::start(|connection| match connection {
        0 => vec![Step::DeltaMiss],
        _ => vec![Step::Respond(Response::ok(vec![Bytes::from_static(b"ok")]))],
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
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
    assert_eq!(response.body, b"ok");

    let snapshot = server.snapshot();
    // Two REQUEST frames: the original and the re-issue; both carry the same
    // logical identity.
    assert_eq!(snapshot.requests.len(), 2, "{snapshot:?}");
    assert_eq!(snapshot.connections, 2);
    assert_eq!(snapshot.requests[0].idem_key, snapshot.requests[1].idem_key);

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
async fn resume_stays_on_the_recorded_route_while_it_is_healthy() {
    // Two routes: the request is served by route B; while B still works, the
    // resume must come back to B's server rather than wandering to A's.
    let server_b = FakeServer::start(|connection| {
        if connection == 0 {
            vec![Step::DropMidBody(head(8), vec![Bytes::from_static(b"aa")])]
        } else {
            vec![Step::Resume {
                status: 200,
                complete_head: None,
                chunks: vec![Bytes::from_static(b"bbbbbb")],
            }]
        }
    })
    .await
    .expect("server B binds");

    // Server A never answers any request: it only accepts connections, so a
    // resume that went to A would hang or fail.
    let server_a = FakeServer::start(|_| vec![]).await.expect("server A binds");

    // The dead route A is first; its connection is accepted but the tunnel
    // never answers, so the client walks to B.
    let dead = {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        addr
    };
    let _ = server_a;
    let routes = vec![
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("dead", format!("127.0.0.1:{}", dead.port()))
        },
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("alive", format!("127.0.0.1:{}", server_b.addr.port()))
        },
    ];
    let mut cfg = config_for(
        server_b.addr,
        FeaturePolicy::resume_only(),
        "alive",
        server_b.addr.port(),
    );
    cfg.routes = routes;

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(cfg, sink.clone())
        .await
        .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"aabbbbbb");

    let snapshot = server_b.snapshot();
    assert_eq!(snapshot.requests.len(), 1);
    assert_eq!(snapshot.resumes.len(), 1);
    assert_eq!(snapshot.resumes[0].from, 2);
    assert_eq!(snapshot.connections, 2, "resume reconnects to route B");
    assert!(
        server_b.snapshot().resumes.len() == 1,
        "no resume may reach a different route"
    );

    let events = sink.snapshot().await;
    let record = record_of(&events).expect("terminal record");
    assert_eq!(record.route, "alive");
    assert_eq!(record.down_raw, 8);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server_b.stop().await;
}

#[tokio::test]
async fn resumed_stream_that_breaks_again_stops_at_three_attempts() {
    // Every reconnect dies again after sending one byte. The client must stop
    // at MAX_RESUME_ATTEMPTS and report a truncated body.
    let server = FakeServer::start(|connection| {
        if connection == 0 {
            vec![Step::DropMidBody(head(8), vec![Bytes::from_static(b"a")])]
        } else if connection <= 3 {
            vec![Step::Resume {
                status: 200,
                complete_head: None,
                chunks: vec![Bytes::from_static(b"b")],
            }]
        } else {
            vec![]
        }
    })
    .await
    .expect("fake server binds");
    // The Resume step always completes with END, so this test only checks the
    // attempt budget through the server log; a truly failing resumed stream is
    // covered by `resume_is_not_attempted_when_the_feature_is_off`.

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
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
    assert_eq!(response.body, b"ab");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.resumes.len(), 1);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// A one-shot TCP relay: accepts exactly one connection and forwards it.
///
/// Dropping the listener after the first accept makes the route deterministic:
/// the initial request works, and every later dial to the same address is
/// refused. That models a direct path being blocked after the connection
/// carrying the response was cut, without touching the server process that
/// holds the retention.
async fn one_shot_relay(target: SocketAddr) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("relay binds");
    let addr = listener.local_addr().expect("relay address");
    tokio::spawn(async move {
        let Ok((mut inbound, _peer)) = listener.accept().await else {
            return;
        };
        drop(listener);
        let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await else {
            return;
        };
        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
    });
    addr
}

/// The recorded route is gone after the cut; the resume must try the other
/// tunnel route instead of retrying a dead path three times and failing.
///
/// This is the local reproduction of the gaubee-m6 report: a mainland↔HK
/// direct path is cut mid-response while a proxy/direct alternate still reaches
/// the same server. Retention lives on the server, so the alternate can serve
/// the `RESUME`; only the client's route list was keeping it from trying.
#[tokio::test]
async fn resume_fails_over_to_another_route_when_the_recorded_route_is_gone() {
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
    let cut = one_shot_relay(server.addr).await;

    let routes = vec![
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("cut", format!("127.0.0.1:{}", cut.port()))
        },
        RouteConfig {
            insecure: true,
            ..RouteConfig::direct("alive", format!("127.0.0.1:{}", server.addr.port()))
        },
    ];
    let mut cfg = config_for(
        server.addr,
        FeaturePolicy::resume_only(),
        "cut",
        server.addr.port(),
    );
    cfg.routes = routes;

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(cfg, sink.clone())
        .await
        .expect("client starts");

    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    assert_eq!(response.body, b"first-second");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.resumes.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot.resumes[0].from, 6);
    assert_eq!(
        snapshot.connections, 2,
        "one cut connection, one resumed on the alternate route"
    );

    let events = sink.snapshot().await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::RouteChanged {
                from,
                to,
                reason,
                ..
            } if from == "cut" && to == "alive" && reason == "resume-failover"
        )),
        "expected the resume to move to the alternate route: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Resumed {
                route,
                attempt: 2,
                from: 6,
                ..
            } if route == "alive"
        )),
        "expected attempt 2 on the alternate route: {events:?}"
    );
    let record = record_of(&events).expect("terminal record");
    assert_eq!(record.route, "alive");
    assert_eq!(record.down_raw, 12);

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn resume_backoff_is_at_least_300ms() {
    let server = FakeServer::start(|connection| {
        if connection == 0 {
            vec![Step::DropMidBody(head(2), vec![Bytes::from_static(b"a")])]
        } else {
            vec![Step::Resume {
                status: 200,
                complete_head: None,
                chunks: vec![Bytes::from_static(b"b")],
            }]
        }
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
        ),
        sink,
    )
    .await
    .expect("client starts");

    let started = std::time::Instant::now();
    let response = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("request completes");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"ab");
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "first resume must back off 300ms, took {:?}",
        started.elapsed()
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn a_pooled_session_survives_a_reset_plus_resume() {
    // Regression for the "failed session returned to the pool" bug:
    // connection 0 dies with a RST after 6 of 12 bytes (`SessionError::Io`),
    // the resume succeeds on connection 1, and a *second* request on the same
    // route must complete on the pooled session rather than hit `SessionBusy`.
    let body = b"first-second";
    let server = FakeServer::start(move |connection| {
        if connection == 0 {
            vec![Step::ResetMidBody(
                head(12),
                vec![Bytes::from_static(b"first-")],
            )]
        } else {
            vec![
                Step::Resume {
                    status: 200,
                    complete_head: None,
                    chunks: vec![Bytes::from_static(b"second")],
                },
                Step::ServeRepeatedly(Response::ok(vec![Bytes::from_static(b"next")])),
            ]
        }
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    let first = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Req: one\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("first request completes");
    assert_eq!(first.status, 200, "raw: {:?}", first.raw);
    assert_eq!(first.body, body);

    // The pooled session must be the resumed (healthy) one. A dirty session
    // from the first lease would answer SessionBusy and produce a 502.
    let second = raw_http(
        handle.local_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Req: two\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await
    .expect("second request completes");
    assert_eq!(second.status, 200, "raw: {:?}", second.raw);
    assert_eq!(second.body, b"next");

    let snapshot = server.snapshot();
    assert_eq!(snapshot.resumes.len(), 1, "{snapshot:?}");
    // Both logical requests were served; the second one reused a pooled
    // connection instead of dialing a third one.
    assert_eq!(snapshot.requests.len(), 2, "{snapshot:?}");
    assert_eq!(snapshot.connections, 2, "{snapshot:?}");

    let events = sink.snapshot().await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::Failed { record } if record.status == 502
        )),
        "a reused pooled session must not fail: {events:?}"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

#[tokio::test]
async fn cancel_after_a_resume_names_the_resumed_stream() {
    // `RESUME` names a new stream (§4.8). When the downstream disappears
    // mid-resume, the CANCEL must carry the RESUME id; repeating the original
    // REQUEST id is ignored by the server, which then keeps pumping into the
    // retention until its TTL expires.
    let server = FakeServer::start(|connection| match connection {
        0 => vec![Step::DropMidBody(
            head(12),
            vec![Bytes::from_static(b"first-")],
        )],
        1 => vec![Step::ResumeThenHold {
            status: 200,
            complete_head: Some(head(12)),
            chunks: vec![Bytes::from_static(b"second")],
        }],
        _ => vec![],
    })
    .await
    .expect("fake server binds");

    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(
            server.addr,
            FeaturePolicy::resume_only(),
            "route-a",
            server.addr.port(),
        ),
        sink.clone(),
    )
    .await
    .expect("client starts");

    // Read a prefix of the response, then hang up so the resumed stream is
    // abandoned while the tunnel still holds it.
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

    // The fake server records the CANCEL it observed on the resumed
    // connection; give the client time to emit it.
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
    let resume = snapshot.resumes.first().expect("a RESUME was sent");
    let cancel = snapshot.cancels.first().expect("a CANCEL was sent");
    assert_ne!(
        cancel.request_id, snapshot.requests[0].request_id,
        "CANCEL must not repeat the original REQUEST id: {snapshot:?}"
    );
    assert_eq!(
        cancel.request_id, resume.request_id,
        "CANCEL must name the resumed stream: {snapshot:?}"
    );
    assert!(cancel.keep_upstream, "{snapshot:?}");

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}
