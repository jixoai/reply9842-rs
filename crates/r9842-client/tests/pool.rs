//! Route-pool regression tests.
//!
//! A route pool must bound the number of **simultaneously open** tunnel
//! connections (in-flight included), not just the number of idle ones. The
//! hand-rolled pool only parked idle sessions on `release`, so a burst larger
//! than its idle slot count dialed a fresh TLS connection for every request
//! beyond those slots; that burns local ephemeral ports and surfaces as
//! `EADDRNOTAVAIL` 502s under load.
//!
//! Every test counts connections at the fake server: `ServerLog.connections`
//! increments once a TLS handshake completed, independent of how many requests
//! one connection carried.
//!
//! [`DEFAULT_MAX_CONNECTIONS_PER_ROUTE`] is the cap used by the client; a
//! direct [`RoutePool`] test pins a smaller cap to prove that requests beyond
//! the cap queue instead of dialing.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use r9842_client::config::FeaturePolicy;
use r9842_client::events::{Event, EventSink};
use r9842_client::session::DEFAULT_HEAD_TIMEOUT;
use r9842_client::tunnel::{
    DEFAULT_MAX_CONNECTIONS_PER_ROUTE, DIAL_TIMEOUT, IDLE_TIMEOUT, MAX_DIAL_ATTEMPTS,
    POOL_WAIT_TIMEOUT, RoutePool, dial_backoff,
};
use r9842_client::{Client, Config, RouteConfig, TransportKind};
use tokio::sync::Mutex;

use common::{FakeServer, RawResponse, Response, Step, assert_port_closed, raw_http};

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

fn config_for(server: SocketAddr, features: FeaturePolicy) -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: format!("localhost:{}", server.port()),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features,
        history_dir: PathBuf::new(),
        history_bytes: 0,
        local_addr: None,
        routes: vec![RouteConfig {
            insecure: true,
            ..RouteConfig::direct("route-a", format!("127.0.0.1:{}", server.port()))
        }],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

fn route_for(server: SocketAddr) -> RouteConfig {
    RouteConfig {
        insecure: true,
        ..RouteConfig::direct("route-a", format!("127.0.0.1:{}", server.port()))
    }
}

fn config_without_routes() -> Config {
    Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: "127.0.0.1:1".to_owned(),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features: FeaturePolicy::resume_only(),
        history_dir: PathBuf::new(),
        history_bytes: 0,
        local_addr: None,
        routes: Vec::new(),
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    }
}

/// One downstream request with `tag` in a selected header, so every request
/// carries a distinct idem key.
async fn request(addr: SocketAddr, tag: usize) -> RawResponse {
    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nX-Worker: {tag}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    raw_http(addr, &request).await.expect("request completes")
}

/// Pool constants must stay internally consistent.
#[test]
fn pool_defaults_are_consistent() {
    // The cap bounds open connections (in-flight included), not idle cache
    // entries; the idle deadline must be positive so `recycle` can compare.
    let default_pool = RoutePool::new();
    assert_eq!(
        default_pool.max_connections(),
        DEFAULT_MAX_CONNECTIONS_PER_ROUTE
    );
    assert!(
        IDLE_TIMEOUT > Duration::ZERO,
        "idle expiry must be positive"
    );
}

/// The headline regression: 10 concurrent workers, 20 requests each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_concurrent_workers_share_a_bounded_pool_of_sessions() {
    const WORKERS: usize = 10;
    const REQUESTS_PER_WORKER: usize = 20;
    // One connection per worker is the expected steady state; 20 allows for
    // races without letting the pool degenerate into "dial per request".
    const MAX_EXPECTED_CONNECTIONS: usize = 20;

    let server = FakeServer::start(|_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::resume_only()),
        sink.clone(),
    )
    .await
    .expect("client starts");
    let addr = handle.local_addr();

    let mut workers = Vec::new();
    for worker in 0..WORKERS {
        workers.push(tokio::spawn(async move {
            let mut statuses = Vec::new();
            for index in 0..REQUESTS_PER_WORKER {
                let tag = worker * REQUESTS_PER_WORKER + index;
                statuses.push(request(addr, tag).await.status);
            }
            statuses
        }));
    }
    let mut statuses = Vec::new();
    for worker in workers {
        statuses.extend(worker.await.expect("worker task joins"));
    }

    let snapshot = server.snapshot();
    let events = sink.snapshot().await;
    assert_eq!(statuses.len(), WORKERS * REQUESTS_PER_WORKER);
    assert!(
        statuses.iter().all(|status| *status == 200),
        "every request must succeed: {statuses:?} / {events:?}"
    );
    assert_eq!(
        snapshot.requests.len(),
        WORKERS * REQUESTS_PER_WORKER,
        "the fake server must see every request"
    );
    assert!(
        snapshot.connections <= MAX_EXPECTED_CONNECTIONS,
        "expected at most {MAX_EXPECTED_CONNECTIONS} tunnel connections for {} requests, saw {}",
        WORKERS * REQUESTS_PER_WORKER,
        snapshot.connections
    );

    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// The structural defect: a burst larger than the idle capacity must queue on
/// the pool instead of dialing extra connections.
///
/// 40 concurrent workers against the default cap: a bounded pool opens at most
/// [`DEFAULT_MAX_CONNECTIONS_PER_ROUTE`] connections and makes the rest wait
/// for a lease. An idle-only pool opens one connection per request beyond its
/// idle slots, so this is the assertion that fails before the pool rewrite.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_above_the_cap_queues_instead_of_dialing() {
    const WORKERS: usize = 40;
    const REQUESTS_PER_WORKER: usize = 4;

    let server = FakeServer::start(|_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::resume_only()),
        sink.clone(),
    )
    .await
    .expect("client starts");
    let addr = handle.local_addr();

    let mut workers = Vec::new();
    for worker in 0..WORKERS {
        workers.push(tokio::spawn(async move {
            let mut statuses = Vec::new();
            for index in 0..REQUESTS_PER_WORKER {
                let tag = worker * REQUESTS_PER_WORKER + index;
                statuses.push(request(addr, tag).await.status);
            }
            statuses
        }));
    }
    let mut statuses = Vec::new();
    for worker in workers {
        statuses.extend(worker.await.expect("worker task joins"));
    }

    let snapshot = server.snapshot();
    let events = sink.snapshot().await;
    assert!(
        statuses.iter().all(|status| *status == 200),
        "requests above the cap must wait for a lease, not fail: {statuses:?} / {events:?}"
    );
    assert_eq!(
        snapshot.requests.len(),
        WORKERS * REQUESTS_PER_WORKER,
        "every request must reach the server"
    );
    assert!(
        snapshot.connections <= DEFAULT_MAX_CONNECTIONS_PER_ROUTE,
        "a {WORKERS}-way burst must stay within the \
         {DEFAULT_MAX_CONNECTIONS_PER_ROUTE}-connection cap, saw {} connections",
        snapshot.connections
    );

    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}

/// A [`RoutePool`] with an explicit cap: concurrent takes beyond it must wait
/// for a returned lease and reuse the same connection, never dial a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn takes_beyond_the_cap_reuse_the_same_connection() {
    const CAP: usize = 2;
    const TAKERS: usize = 6;

    let server = FakeServer::start(|_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let cfg = config_without_routes();
    let route = route_for(server.addr);
    let pool = Arc::new(RoutePool::with_max_connections(CAP));

    let mut tasks = Vec::new();
    for _ in 0..TAKERS {
        let pool = Arc::clone(&pool);
        let cfg = cfg.clone();
        let route = route.clone();
        tasks.push(tokio::spawn(async move {
            let lease = pool
                .take(&route, &cfg, DEFAULT_HEAD_TIMEOUT)
                .await
                .expect("take succeeds within the pool budget");
            let reused = lease.reused;
            // Hold the lease briefly so every other taker has to queue.
            tokio::time::sleep(Duration::from_millis(30)).await;
            lease.release(true);
            reused
        }));
    }
    let mut reused_count = 0usize;
    for task in tasks {
        if task.await.expect("taker joins") {
            reused_count += 1;
        }
    }

    let snapshot = server.snapshot();
    // All six takes were served, but only `CAP` connections were ever opened:
    // the extra four took a queued lease instead of dialing.
    assert!(
        snapshot.connections <= CAP,
        "only {CAP} connections may exist, saw {}",
        snapshot.connections
    );
    assert_eq!(
        snapshot.hellos.len(),
        snapshot.connections,
        "each opened connection performed exactly one HELLO: {snapshot:?}"
    );
    assert!(
        reused_count >= TAKERS - CAP,
        "at least {} of {TAKERS} takes must reuse a pooled session, saw {reused_count}",
        TAKERS - CAP
    );

    server.stop().await;
}

/// Sequential requests reuse one connection: the baseline every pooling
/// strategy must preserve.
#[tokio::test]
async fn sequential_requests_reuse_one_session() {
    let server = FakeServer::start(|_| {
        vec![Step::ServeRepeatedly(Response::ok(vec![
            Bytes::from_static(b"ok"),
        ]))]
    })
    .await
    .expect("fake server binds");
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(
        config_for(server.addr, FeaturePolicy::resume_only()),
        sink.clone(),
    )
    .await
    .expect("client starts");

    for tag in 0..5 {
        let response = request(handle.local_addr(), tag).await;
        assert_eq!(response.status, 200, "raw: {:?}", response.raw);
    }

    let snapshot = server.snapshot();
    assert_eq!(snapshot.requests.len(), 5, "{snapshot:?}");
    assert_eq!(
        snapshot.connections, 1,
        "five sequential requests must share one tunnel connection"
    );

    handle.shutdown().await;
    server.stop().await;
}

/// A refused connection is *not* a transient local-resource failure: the route
/// is tried once and the request fails with a 502, keeping the pre-existing
/// semantics for non-transient dial errors.
#[tokio::test]
async fn a_refused_dial_is_not_retried_as_transient() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("probe port binds");
    let port = listener.local_addr().expect("probe address").port();
    drop(listener);

    let cfg = Config {
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        server: format!("localhost:{port}"),
        server_name: Some("localhost".to_owned()),
        auth_token: None,
        local_api_key: None,
        transport: TransportKind::Tcp,
        features: FeaturePolicy::resume_only(),
        history_dir: PathBuf::new(),
        history_bytes: 0,
        local_addr: None,
        routes: vec![RouteConfig {
            insecure: true,
            ..RouteConfig::direct("route-a", format!("127.0.0.1:{port}"))
        }],
        inject_headers: Vec::new(),
        secrets: Arc::new(|| None),
    };
    let sink = Arc::new(CollectSink::default());
    let handle = Client::start(cfg, sink.clone())
        .await
        .expect("client starts");

    let started = std::time::Instant::now();
    let response = request(handle.local_addr(), 0).await;
    assert_eq!(response.status, 502, "raw: {:?}", response.raw);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a refused dial must not spend the retry budget: {:?}",
        started.elapsed()
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
}

/// The pool wait must stay bounded and must not outlive the dial budget it
/// replaces, so a saturated pool fails fast instead of hanging a request.
#[test]
fn the_pool_wait_is_bounded_and_shorter_than_a_dial() {
    assert!(
        POOL_WAIT_TIMEOUT >= Duration::from_millis(100),
        "a pool wait shorter than a scheduling hiccup would fail healthy requests"
    );
    assert!(
        POOL_WAIT_TIMEOUT <= DIAL_TIMEOUT,
        "waiting for a slot must never outlive the dial budget it replaces"
    );
}

/// Transient retries are bounded and share the dial deadline: the whole
/// backoff sequence must fit well inside it, so three attempts can never stack
/// into 3 × `DIAL_TIMEOUT`.
#[test]
fn transient_retries_share_one_dial_budget() {
    assert_eq!(MAX_DIAL_ATTEMPTS, 3);
    let total_backoff: Duration = (1..MAX_DIAL_ATTEMPTS).map(dial_backoff).sum();
    assert!(
        total_backoff < DIAL_TIMEOUT / 2,
        "backoff {total_backoff:?} leaves no room for actual dial attempts"
    );
}

/// A genuine `EADDRNOTAVAIL` is retried in place.
///
/// Binding the outbound socket to an address no interface owns fails with
/// `EADDRNOTAVAIL` before any TCP connect — the same class of local resource
/// failure that exhausted ephemeral ports produced. The retry is observable
/// through elapsed time: a single failed bind returns in microseconds, while
/// two backoffs (≈20 ms then ≈100 ms) take noticeably longer.
#[cfg(feature = "bind-source")]
#[tokio::test]
async fn an_exhausted_local_address_is_retried_with_backoff() {
    // TEST-NET-1 (192.0.2.0/24) is reserved for documentation and never
    // assigned to an interface, so `bind` deterministically fails.
    let unassigned: IpAddr = "192.0.2.1".parse().expect("literal parses");

    let server = FakeServer::start(|_| Vec::new())
        .await
        .expect("fake server binds");
    let handle = Client::start(
        Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            server: format!("localhost:{}", server.addr.port()),
            server_name: Some("localhost".to_owned()),
            auth_token: None,
            local_api_key: None,
            transport: TransportKind::Tcp,
            features: FeaturePolicy::resume_only(),
            history_dir: PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: vec![RouteConfig::direct_bound(
                "route-a",
                format!("127.0.0.1:{}", server.addr.port()),
                unassigned,
            )],
            inject_headers: Vec::new(),
            secrets: Arc::new(|| None),
        },
        Arc::new(CollectSink::default()),
    )
    .await
    .expect("client starts");

    let started = std::time::Instant::now();
    let response = request(handle.local_addr(), 0).await;
    let elapsed = started.elapsed();
    assert_eq!(
        response.status, 502,
        "an impossible source address cannot succeed: raw: {:?}",
        response.raw
    );
    assert!(
        elapsed >= Duration::from_millis(120),
        "a transient EADDRNOTAVAIL must be retried with backoff, took {elapsed:?}"
    );
    assert!(
        elapsed < DIAL_TIMEOUT,
        "the retry loop must stay inside one dial budget, took {elapsed:?}"
    );
    assert_eq!(
        server.snapshot().connections,
        0,
        "the bind fails before any TCP connect reaches the server"
    );

    let addr = handle.local_addr();
    handle.shutdown().await;
    assert_port_closed(addr).await;
    server.stop().await;
}
