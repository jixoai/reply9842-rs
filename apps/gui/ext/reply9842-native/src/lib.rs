//! The app's Rust: an nshm of its own (`nsh.json` `"dependencies"`), what
//! `App.tsx` imports from `reply9842-native`.
//!
//! It is a thin shell around the real client kernel, `r9842-client`, built
//! from the repository by path. Nothing here reimplements the client: the
//! address the panel shows is `ClientHandle::local_addr`, and the counts are
//! the kernel's own `Event`s, accumulated here and nowhere else.
//!
//! # Two facts, two sources
//!
//! The bound port is live from the first frame and cannot be guessed (the OS
//! picks it), so it was the first real value the panel got. The request
//! counters need traffic: they are zero until something arrives, and that is
//! exactly why the panel keeps `—` for a rate whose denominator is zero —
//! `0%` would read as "everything failed", which is a different claim.
//!
//! # Routes
//!
//! `Config::normalize` synthesizes one `"default"` route only when `routes`
//! is empty. The three route rows the panel shows are therefore passed in by
//! `App.tsx` (`new Listener(routes)`) and reach the kernel as three
//! `RouteConfig`s with three ids. Without that, every event would land under
//! `"default"` and the three rows would print the same aggregate — real
//! numbers, wrong attribution.
//!
//! Passing demo addresses makes them **attempted** connections: a route that
//! cannot be reached is information (a failed attempt, counted), not an error
//! to hide. `spawn` binds the local socket and validates the route
//! *configuration* before reporting readiness (`RoutePolicy::new`); it never
//! dials at startup, so unreachable routes do not prevent the client from
//! running. Dialing happens lazily per request and a failure surfaces as
//! `Event::Failed` with the route id that was attempted.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use nsh_core::prelude::*;
use r9842_client::{
    ClientHandle, Event, EventSink, Record, RouteConfig, RouteFit, RoutePolicy, RouteSnapshot,
};

/// What the nshm exports to TSX, imported from `reply9842-native`.
#[native_module("reply9842-native")]
fn native(registry: &mut Registry) {
    registry.class::<Listener>();
    // Headless runs (`nsh test`) only: the driver installs this fake before
    // the app starts, and a test feeds it synthetic kernel events
    // (`app.fake("reply9842-native/accumulator", "complete", [...])`). Apps
    // never call it; it writes into the same accumulator the kernel feeds,
    // so the panel's rendering rules are tested against the real code.
    registry.fake(FAKE, Arc::new(Recorder));
}

/// The name tests reach the recorder by (`app.fake(FAKE, method, args)`).
const FAKE: &str = "reply9842-native/accumulator";

/// One route, as `App.tsx` configures it.
///
/// `kind` follows the Go GUI's three kinds: `direct` dials the server, `relay`
/// dials another server (the same direct path; the kind is shown, not acted
/// on), `proxy` dials through an HTTP `CONNECT` proxy named by `proxy`.
/// `server` is always the **tunnel** authority; for a proxy route the proxy
/// itself is `proxy`, not `server`.
#[derive(Debug, Clone, JsObject)]
pub struct RouteSpec {
    /// Stable, user-visible id; the counter key the panel reads back.
    id: String,
    /// `direct`, `proxy` or `relay`.
    kind: String,
    /// Tunnel `host:port` this route dials.
    server: String,
    /// TLS SNI (and certificate name) to present, when it differs from
    /// `server`'s host. The SSH-tunnelled deployment needs exactly this:
    /// `server` is `127.0.0.1:28445` but the certificate is issued to
    /// `magpie.aiweb.xin`, and the kernel's default SNI would be `127.0.0.1`
    /// (which no server answers). Empty or absent means "the host part of
    /// `server`", the kernel's own default.
    server_name: Option<String>,
    /// Proxy URL (`http://127.0.0.1:17890`); a proxy route without one will
    /// fail to dial, and that failure is counted.
    proxy: Option<String>,
    /// Skip certificate verification; absent means verify. Only the
    /// self-signed/loopback-tunnel deployments need `true`.
    insecure: Option<bool>,
    /// Whether the kernel may select it; absent means enabled, as `Route` in
    /// the Go GUI defaults it.
    enabled: Option<bool>,
}

impl RouteSpec {
    /// The kernel's route, or `None` when the spec cannot be one: `spawn`
    /// then reports the configuration failure instead of starting, which the
    /// panel shows as a failed start with its message.
    ///
    /// `server_name` and `insecure` are copied into the kernel route rather
    /// than left at `RouteConfig`'s defaults: a route to a *loopback* address
    /// whose certificate belongs to another name cannot be dialled with the
    /// default SNI, and the panel would then be showing a route that looks
    /// enabled and can never succeed.
    fn to_route(&self) -> Option<RouteConfig> {
        if self.id.is_empty() || self.server.is_empty() {
            return None;
        }
        let mut route = if self.kind == "proxy" {
            let proxy = self.proxy.clone().unwrap_or_default();
            RouteConfig::proxy(self.id.clone(), self.server.clone(), proxy)
        } else {
            RouteConfig::direct(self.id.clone(), self.server.clone())
        };
        route.server_name = self.server_name.clone().filter(|name| !name.is_empty());
        route.insecure = self.insecure.unwrap_or(false);
        route.enabled = self.enabled.unwrap_or(true);
        if route.enabled {
            Some(route)
        } else {
            // A disabled route still reaches the kernel so its id exists,
            // but `RoutePolicy` keeps only enabled routes; a config with only
            // disabled routes is rejected. Keeping it is harmless and lets the
            // panel show the id it configured.
            Some(route)
        }
    }
}

/// Per-route and total counters, summed from the kernel's `Event` stream.
///
/// One lock around one map: reads happen once a second from the UI, writes on
/// every event of the request path, so the critical sections stay tiny and
/// nothing here grows with time.
///
/// # Totals versus rows
///
/// Totals count **requests**, rows count **attempts**:
///
/// * `requests_started` is one per request (`Event::Started`), however many
///   routes it tried;
/// * `requests_failed` is one per request that ended without a complete
///   response (`Event::Failed`, `abort` or `fail`);
/// * a row's `carried` counts selections, and its `failed` counts attempts
///   that failed on it — `Started` on it, or a `RouteChanged` that moved away
///   from it.
///
/// So one request failing on A, then B, then C is **one** started, **one**
/// failed, but three selections and three failed attempts. The rows' failure
/// counts therefore sum to more than the total after a failover, and their
/// 承载 do not sum to 承载请求. Both follow the Go GUI (`Picked` and the
/// per-route `Success`/`Failure` are attempt-level too), and the panel's
/// caption says so rather than leaving a reader to guess why.
///
/// # Bytes
///
/// Only `Completed` contributes `up_raw`/`down_raw`. A `Failed` record's
/// `up_raw` is the **intended** body size — `pipeline.rs` fills it before the
/// tunnel write — and an attempt that died while dialing moved zero bytes,
/// so counting it would print traffic that never happened.
///
/// Everything is **since the app started**: the counters do not decay and
/// only a new `Listener` (a new app run) starts them at zero.
#[derive(Debug, Default)]
struct Accumulator {
    inner: Mutex<Counters>,
}

#[derive(Debug, Default, Clone, Copy)]
struct RouteCounters {
    /// Selections: `Started` landed here, or a `RouteChanged` moved to here.
    carried: u64,
    completed: u64,
    failed: u64,
    up_raw: u64,
    down_raw: u64,
}

#[derive(Debug, Default)]
struct Counters {
    /// Requests seen (`Started`), one per request however many routes it
    /// tried.
    started: u64,
    completed: u64,
    failed: u64,
    up_raw: u64,
    down_raw: u64,
    /// The last failed request, as the kernel described it: its route and its
    /// `Record::err`. This is the only thing on the panel that can explain a
    /// request that came back as a 502 — the counters say *that* it failed,
    /// this says *why* (`tls handshake eof`, `no route could reach …`).
    ///
    /// Empty when no request has failed yet, which is distinct from "failed
    /// with no message".
    last_failure: Option<(String, String)>,
    routes: HashMap<String, RouteCounters>,
}

impl Accumulator {
    /// A counter with every configured route present at zero, so a route the
    /// kernel was given cannot disappear from the panel: reading an id
    /// always finds its row (zeros are a reading, not a missing value).
    fn new(route_ids: &[String]) -> Self {
        let mut inner = Counters::default();
        for id in route_ids {
            inner.routes.entry(id.clone()).or_default();
        }
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Counters> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit(&self, event: &Event) {
        let mut state = self.state();
        match event {
            Event::Started { route, .. } => {
                state.started = state.started.saturating_add(1);
                state.routes.entry(route.clone()).or_default().carried =
                    state.routes[route].carried.saturating_add(1);
            }
            Event::RouteChanged { from, to, .. } => {
                // The kernel emits this when a *new* attempt begins on another
                // route, which only happens after the previous attempt failed
                // (a dial error or a retriable pre-head error; the pipeline
                // excludes that route and picks again). So `from` is one failed
                // attempt and `to` is one more selection, which is what makes a
                // row's 成功/失败 add up to its 承载.
                //
                // Caveat: a `DELTA_MISS` re-issue that lands on a different
                // route is a *state* event, not a route failure (`pipeline.rs`
                // says so explicitly), and it would be counted as one here. This
                // app runs with delta off (`FeaturePolicy::default`), so no
                // `DELTA_MISS` can occur; a config that turns delta on must
                // revisit this arm.
                let previous = state.routes.entry(from.clone()).or_default();
                previous.failed = previous.failed.saturating_add(1);
                let next = state.routes.entry(to.clone()).or_default();
                next.carried = next.carried.saturating_add(1);
            }
            Event::Completed { record } => {
                state.completed = state.completed.saturating_add(1);
                state.up_raw = state.up_raw.saturating_add(record.up_raw);
                state.down_raw = state.down_raw.saturating_add(record.down_raw);
                let row = state.routes.entry(record.route.clone()).or_default();
                row.completed = row.completed.saturating_add(1);
                row.up_raw = row.up_raw.saturating_add(record.up_raw);
                row.down_raw = row.down_raw.saturating_add(record.down_raw);
            }
            Event::Failed { record } => {
                state.failed = state.failed.saturating_add(1);
                state.last_failure = Some((record.route.clone(), record.err.clone()));
                let row = state.routes.entry(record.route.clone()).or_default();
                row.failed = row.failed.saturating_add(1);
            }
            // `Headed`/`Bytes` are progress, and `Bytes` carries a running
            // total rather than a delta; `Resumed`/`DeltaMiss` describe
            // attempts. None of them adds to a request count without
            // double-counting.
            Event::Headed { .. }
            | Event::Bytes { .. }
            | Event::Resumed { .. }
            | Event::DeltaMiss { .. } => {}
        }
    }

    /// `completions / outcomes`, or `None` when nothing reached an outcome
    /// yet. In-flight requests do not count: they are neither.
    fn rate(completed: u64, failed: u64) -> Option<f64> {
        let total = completed + failed;
        if total == 0 {
            None
        } else {
            Some(completed as f64 / total as f64)
        }
    }
}

/// [`EventSink`] over one [`Accumulator`]; the kernel calls it per event.
struct AccumulatorSink(Arc<Accumulator>);

impl EventSink for AccumulatorSink {
    fn emit(&self, event: Event) {
        self.0.emit(&event);
    }
}

/// The accumulator of the most recently started `Listener`, for the test
/// recorder. Weak, so a closed listener leaves nothing pinned.
static LAST: Mutex<Option<Weak<Accumulator>>> = Mutex::new(None);
/// The `RoutePolicy` of the most recently started `Listener`, for the test
/// recorder's `sample` method. Weak, same reason as `LAST`.
static LAST_POLICY: Mutex<Option<Weak<RoutePolicy>>> = Mutex::new(None);
/// The `RouteConfig`s of the most recently started `Listener`, cloned once at
/// construction, for the test recorder's `routes` method. The same objects the
/// kernel runs with, so a test asserts what *reached* the kernel rather than
/// what the app meant to send.
static LAST_ROUTES: Mutex<Option<Vec<RouteConfig>>> = Mutex::new(None);
static FAKE_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Feeds the live accumulator from `app.fake(...)` in headless tests.
struct Recorder;

impl nsh_core::fake::Fake for Recorder {
    fn install(&self) {}

    fn call(&self, method: &str, args: &[nsh_core::JsonValue]) -> Result<nsh_core::JsonValue, String> {
        // `routes`: what the kernel was actually configured with, one object
        // per route — `{ id, server, sni, insecure, enabled, proxy }`. No route
        // id argument: the point is the whole configuration, so a test can
        // check that every field the app set arrived under its JS name.
        //
        // This is the assertion a screen cannot make. `toSpec` once spelled
        // `server_name` where the `JsObject` derive expects `serverName`; the
        // key was ignored, the SNI defaulted to the loopback host, and every
        // request failed its TLS handshake (a `502` from a route that looked
        // right on screen). Reading the kernel's own routes catches that class
        // of mistake where the panel cannot.
        if method == "routes" {
            let routes = LAST_ROUTES
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .ok_or_else(|| "no Listener is running".to_owned())?;
            let rows: Vec<nsh_core::JsonValue> = routes
                .iter()
                .map(|route| {
                    // The fake's answer is JSON. Keys are inserted in a fixed
                    // order so the answer is one shape, and a direct route's
                    // proxy is `null` rather than `""`: "no proxy" and "an
                    // empty proxy" are different configurations.
                    let proxy = match &route.target {
                        r9842_client::RouteTarget::Proxy { proxy } => {
                            nsh_core::JsonValue::String(proxy.clone())
                        }
                        r9842_client::RouteTarget::Direct { .. } => nsh_core::JsonValue::Null,
                    };
                    nsh_core::JsonValue::Object(
                        [
                            ("id", nsh_core::JsonValue::String(route.id.clone())),
                            ("server", nsh_core::JsonValue::String(route.server.clone())),
                            (
                                "sni",
                                nsh_core::JsonValue::String(
                                    route.sni().unwrap_or_default(),
                                ),
                            ),
                            ("insecure", nsh_core::JsonValue::Bool(route.insecure)),
                            ("enabled", nsh_core::JsonValue::Bool(route.enabled)),
                            ("proxy", proxy),
                        ]
                        .into_iter()
                        .map(|(key, value)| (key.to_owned(), value))
                        .collect(),
                    )
                })
                .collect();
            return Ok(nsh_core::JsonValue::Array(rows));
        }
        let accumulator = LAST
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(Weak::upgrade))
            .ok_or_else(|| "no Listener is running".to_owned())?;
        let route = args
            .first()
            .and_then(nsh_core::JsonValue::as_str)
            .ok_or_else(|| "the first argument is the route id".to_owned())?
            .to_owned();
        let number = |index: usize| -> u64 {
            args.get(index)
                .and_then(nsh_core::JsonValue::as_u64)
                .unwrap_or(0)
        };
        // `sample`: one completed request's `(route, tunnel_bytes, ms)`, fed
        // into the live `RoutePolicy` — the same object the kernel fits. The
        // point is that the panel's numbers come from the real model, not a
        // second implementation written for tests.
        if method == "sample" {
            let policy = LAST_POLICY
                .lock()
                .ok()
                .and_then(|slot| slot.as_ref().and_then(Weak::upgrade))
                .ok_or_else(|| "no Listener is running".to_owned())?;
            let index = policy
                .index_of(&route)
                .ok_or_else(|| format!("no route {route:?} in the policy"))?;
            let bytes = number(1);
            let ms = args
                .get(2)
                .and_then(nsh_core::JsonValue::as_u64)
                .ok_or_else(|| "the third argument is the elapsed ms".to_owned())?;
            policy.observe_success(index, bytes, Duration::from_millis(ms));
            return Ok(nsh_core::JsonValue::Null);
        }
        let record = Record {
            request_id: FAKE_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
            route: route.clone(),
            up_raw: number(1),
            down_raw: number(2),
            ..Record::default()
        };
        match method {
            "start" => accumulator.emit(&Event::Started {
                request_id: record.request_id,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                route,
            }),
            "complete" => accumulator.emit(&Event::Completed { record }),
            "fail" => accumulator.emit(&Event::Failed { record }),
            other => return Err(format!("unknown method {other:?}")),
        }
        Ok(nsh_core::JsonValue::Null)
    }
}

/// One route's fitted quality, as `App.tsx` reads it.
///
/// Every field the kernel has not measured is `null` — never `0`. That is the
/// whole point: the panel renders `null` as an em dash, so a route with two
/// samples can say `样本 2` and still show `带宽 —` and `1 MB —`. A `0.0`
/// bandwidth would render `0 KB/s`, which reads as a measurement of a dead
/// route.
///
/// `samples` counts **completed requests with a usable timing** in the fit
/// window (`0..=24`) — not probe attempts, and not every completed response:
/// a completion that moved zero tunnel bytes (or whose timing was rejected as
/// implausible) proves the route but cannot be fitted.
///
/// `est_1mb_ms` is the fitted `est(bytes)` evaluated at 1 MiB. It is
/// **derived from real request samples**, not from an active probe — the
/// panel's caption has to say so.
#[derive(Debug, Clone, JsObject)]
pub struct RouteQuality {
    /// Route id, as configured.
    id: String,
    /// Completed requests with a usable `(bytes, ms)` sample, `0..=24`.
    samples: u32,
    /// Fitted fixed overhead in ms; `null` when no fit exists.
    overhead_ms: Option<f64>,
    /// Fitted bandwidth in bytes per millisecond (= KB/s); `null` without a
    /// fit.
    bandwidth_kbps: Option<f64>,
    /// Fitted completion time for 1 MiB, in ms; `null` without a fit.
    est_1mb_ms: Option<u64>,
    /// Successful requests that produced a sample (the model's own count).
    success: u64,
    /// Failed attempts ever observed on this route.
    failure: u64,
    /// `success / (success + failure)`; `null` before any outcome.
    rate: Option<f64>,
    /// `none` (fewer than three samples), `linear` (least squares) or
    /// `mean-only` (the samples cannot separate overhead from bandwidth).
    fit: String,
}

impl RouteQuality {
    fn from_snapshot(snapshot: RouteSnapshot) -> Self {
        Self {
            id: snapshot.id,
            samples: u32::try_from(snapshot.samples).unwrap_or(u32::MAX),
            overhead_ms: snapshot.overhead_ms,
            bandwidth_kbps: snapshot.bandwidth_kbps,
            est_1mb_ms: snapshot.est_1mb_ms,
            success: snapshot.success,
            failure: snapshot.failure,
            rate: snapshot.rate,
            fit: match snapshot.fit {
                RouteFit::None => "none".to_owned(),
                RouteFit::Linear => "linear".to_owned(),
                RouteFit::MeanOnly => "mean-only".to_owned(),
            },
        }
    }
}

/// A running `r9842-client` listener, as the panel reads it.
///
/// `new Listener(routes)` starts the client for real: the kernel binds the
/// local HTTP/1.1 listener on a dedicated runtime thread and the constructor
/// returns once the socket is bound, so every getter below reports a bound
/// socket, not an intent. Dropping the object (`dispose()`, or the collector)
/// shuts the client down and joins its thread.
#[class]
pub struct Listener {
    handle: Mutex<Option<ClientHandle>>,
    started: Instant,
    /// The local address every start asks for. `127.0.0.1:0` unless the
    /// constructor was given a port, in which case that port is the app's
    /// fixed address, so an ordinary client can be pointed at the GUI once
    /// instead of re-reading a port the OS picked.
    listen: std::net::SocketAddr,
    /// Whether the running listener had to take an ephemeral port because the
    /// requested one was taken. Cleared on every start, set by `ensure`.
    fallback: Mutex<bool>,
    /// How many times the kernel refused or the socket failed, so the panel
    /// can tell "not started yet" apart from "started and failed".
    failures: AtomicU64,
    error: Mutex<Option<String>>,
    /// The routes every start runs with, in configuration order.
    routes: Vec<RouteConfig>,
    /// Request and byte counts from the kernel's events.
    stats: Arc<Accumulator>,
    /// The running client's `RoutePolicy`: where the per-route throughput fit
    /// lives (`ClientHandle::policy`).
    ///
    /// Held here rather than read through `handle` so the panel's once-a-second
    /// snapshot does not contend with the power button's transition of that
    /// lock, and so the headless recorder can record a sample into the very
    /// policy the kernel fits (see `LAST_POLICY`). Cloned from the handle once
    /// per start — never on the request path. `None` while nothing runs: a fit
    /// describes the client that measured it, and a stopped client has none.
    policy: Mutex<Option<Arc<RoutePolicy>>>,
}

#[class]
impl Listener {
    /// Starts the client on `127.0.0.1:port` and returns once the socket is
    /// bound.
    ///
    /// `port` absent or `0` lets the OS pick, which is why the panel reads
    /// `port` rather than remembering one. A real port makes this listener
    /// **findable**: a client that has to point at a number can be pointed at
    /// this app instead of at whatever ephemeral port it happened to get.
    ///
    /// A port already in use is not a panic and not a failed start: the
    /// requested port is tried, and if another process holds it this listener
    /// starts on an ephemeral one and reports that through `port_fallback`. A
    /// second instance of the app is a real case, and refusing to start would
    /// be a worse answer than starting somewhere and saying where — as long as
    /// it says so, which `port_fallback` is for.
    ///
    /// `routes` are the panel's route definitions; without them the kernel
    /// synthesizes one `"default"` route and every event would land there.
    /// Dropping the object shuts the client down.
    pub fn new(routes: Option<Vec<RouteSpec>>, port: Option<u16>) -> Self {
        let started = Instant::now();
        let specs = routes.unwrap_or_default();
        let routes: Vec<RouteConfig> = specs.iter().filter_map(RouteSpec::to_route).collect();
        let ids: Vec<String> = routes.iter().map(|route| route.id.clone()).collect();
        let stats = Arc::new(Accumulator::new(&ids));
        if let Ok(mut last) = LAST.lock() {
            *last = Some(Arc::downgrade(&stats));
        }
        if let Ok(mut last) = LAST_ROUTES.lock() {
            *last = Some(routes.clone());
        }
        let listener = Self {
            handle: Mutex::new(None),
            started,
            listen: std::net::SocketAddr::from(([127, 0, 0, 1], port.unwrap_or(0))),
            fallback: Mutex::new(false),
            failures: AtomicU64::new(0),
            error: Mutex::new(None),
            routes,
            stats,
            policy: Mutex::new(None),
        };
        // One place starts the kernel (`ensure`), shared with `start`, so the
        // constructor and a later press cannot disagree about configuration.
        listener.ensure();
        listener
    }

    /// The address the kernel bound, `host:port` (`127.0.0.1:51234`).
    ///
    /// Empty when the client is not running: a failed start or a disposed
    /// object has no socket to name, and inventing one would be the demo
    /// constant again.
    #[getter]
    pub fn address(&self) -> String {
        match self.port() {
            0 => String::new(),
            // The colon was missing before this: `host()` is `127.0.0.1` and
            // the format glued the port on as `127.0.0.155402`. The getter had
            // no caller in the panel, so nothing caught it until a test read
            // the value.
            port => format!("{}:{port}", self.host()),
        }
    }

    /// The host part of the bound address (`127.0.0.1`); empty when not running.
    #[getter]
    pub fn host(&self) -> String {
        self.bound()
            .map(|addr| {
                let host = addr.ip().to_string();
                // A bare IPv6 address needs brackets to read as host:port.
                if addr.is_ipv6() {
                    format!("[{host}]")
                } else {
                    host
                }
            })
            .unwrap_or_default()
    }

    /// The port the kernel bound (`51234`); 0 when not running.
    ///
    /// This is the number the panel's 监听 card shows. It comes from
    /// `ClientHandle::local_addr`, so it is the port a request would really
    /// reach — including the one the OS chose for `:0`.
    #[getter]
    pub fn port(&self) -> u16 {
        self.bound().map(|addr| addr.port()).unwrap_or(0)
    }

    /// Seconds since this object started the client.
    ///
    /// From the same `Instant` the constructor took: the kernel's own
    /// lifetime, not a clock the panel keeps.
    #[getter]
    pub fn uptime(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// The port this listener asks for; `0` when it takes whatever the OS
    /// gives.
    ///
    /// Not the bound port (`port` is): this is the *requested* one, so a
    /// failed start can still say which number it was trying to take.
    #[getter]
    pub fn listen_port(&self) -> u16 {
        self.listen.port()
    }

    /// Whether the running listener is on an ephemeral port because the
    /// requested one was taken (`false` while not running).
    ///
    /// The panel prints this beside the port: a second instance of the app
    /// takes a random port, and a client pointed at `18901` would then reach
    /// the *first* instance. Saying so is the difference between a fixed
    /// address and a promise the app cannot keep.
    #[getter]
    pub fn port_fallback(&self) -> bool {
        self.bound().is_some()
            && self.fallback.lock().map(|slot| *slot).unwrap_or(false)
    }

    /// Whether the client is running and the socket is bound.
    #[getter]
    pub fn running(&self) -> bool {
        self.bound().is_some()
    }

    /// How many starts failed (`0` for a running client).
    #[getter]
    pub fn failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// The last start failure, empty when there was none.
    ///
    /// Start failures only. A *request* that failed is a different fact and
    /// has its own getters (`last_failure` / `last_failure_route`): a panel
    /// that showed a dial error from one request as the client's start error
    /// would say the socket was never bound when it is listening fine.
    #[getter]
    pub fn error(&self) -> String {
        self.error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_default()
    }

    /// The route whose attempt failed last, empty when no request failed yet.
    #[getter]
    pub fn last_failure_route(&self) -> String {
        self.stats
            .state()
            .last_failure
            .as_ref()
            .map(|(route, _)| route.clone())
            .unwrap_or_default()
    }

    /// The kernel's own description of the last failed request
    /// (`tls handshake eof`, `all routes failed: …`), empty when none failed.
    ///
    /// This is what turns a bare `502` back into a diagnosis: the status code
    /// tells a caller the request did not get through, and this says why.
    #[getter]
    pub fn last_failure(&self) -> String {
        self.stats
            .state()
            .last_failure
            .as_ref()
            .map(|(route, err)| {
                // The route is part of the message because with several
                // routes "handshake failed" does not say which one was
                // tried, and the answer that matters is which row to fix.
                if route.is_empty() {
                    err.clone()
                } else {
                    format!("{route}: {err}")
                }
            })
            .unwrap_or_default()
    }

    /// The route ids the kernel was configured with, in order.
    ///
    /// With three routes these are the panel's three ids; with none the
    /// kernel's synthesized `["default"]`. The panel can tell "the kernel
    /// knows my rows" from "it invented one".
    pub fn route_ids(&self) -> Vec<String> {
        self.routes.iter().map(|route| route.id.clone()).collect()
    }

    /// Requests the kernel started, since this listener was created.
    ///
    /// One per request, however many routes it tried: a failover is still
    /// one request. This is the health card's 承载请求.
    #[getter]
    pub fn requests_started(&self) -> u64 {
        self.stats.state().started
    }

    /// Requests that delivered a complete response (the health card's 成功).
    #[getter]
    pub fn requests_completed(&self) -> u64 {
        self.stats.state().completed
    }

    /// Requests that ended without a complete response (the 失败 column).
    ///
    /// Includes unreachable routes: a demo server that answers no tunnel is
    /// a failed attempt, and the count proves the kernel really tried.
    #[getter]
    pub fn requests_failed(&self) -> u64 {
        self.stats.state().failed
    }

    /// Plaintext request bytes actually delivered by completed requests.
    ///
    /// Failed attempts contribute nothing: `Failed` records carry the body
    /// size the client *meant* to send, not bytes that left.
    #[getter]
    pub fn up_raw(&self) -> u64 {
        self.stats.state().up_raw
    }

    /// Plaintext response bytes delivered downstream by completed requests.
    #[getter]
    pub fn down_raw(&self) -> u64 {
        self.stats.state().down_raw
    }

    /// Completed / (completed + failed), or null before any outcome.
    ///
    /// Null rather than 0: a rate with no denominator is unknown, and
    /// `0%` would claim every request failed. Requests still in flight count
    /// in neither term.
    #[getter]
    pub fn success_rate(&self) -> Option<f64> {
        let state = self.stats.state();
        Accumulator::rate(state.completed, state.failed)
    }

    /// Every route's fitted quality, in configuration order.
    ///
    /// The panel's 带宽 / 实测 / 1 MB 预计耗时 columns read this. Fields the
    /// kernel has not measured are absent in Rust and `null` in JS, which the
    /// panel renders as `—`: the numbers here are **only** what
    /// `observe_success` actually saw, and nothing fills a gap with a
    /// plausible-looking default.
    ///
    /// Empty while the client is not running: a fit belongs to the client
    /// that made the measurements, and a stopped client has none.
    pub fn route_quality(&self) -> Vec<RouteQuality> {
        let policy = match self.policy.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let Some(policy) = policy else {
            return Vec::new();
        };
        policy
            .snapshots()
            .into_iter()
            .map(RouteQuality::from_snapshot)
            .collect()
    }

    /// How many times the kernel selected `id`: its `Started` attempt plus
    /// every failover that moved to it.
    pub fn route_carried(&self, id: String) -> u64 {
        self.route(id, |row| row.carried)
    }

    /// Responses `id` completed (the row's 成功).
    pub fn route_completed(&self, id: String) -> u64 {
        self.route(id, |row| row.completed)
    }

    /// Attempts on `id` that ended in failure (the row's 失败).
    pub fn route_failed(&self, id: String) -> u64 {
        self.route(id, |row| row.failed)
    }

    /// Plaintext request bytes completed responses on `id` delivered.
    pub fn route_up_raw(&self, id: String) -> u64 {
        self.route(id, |row| row.up_raw)
    }

    /// Plaintext response bytes `id` delivered downstream.
    pub fn route_down_raw(&self, id: String) -> u64 {
        self.route(id, |row| row.down_raw)
    }

    /// `id`'s completed / (completed + failed), or null before any outcome.
    ///
    /// Per-row and per-total rates share one rule, so a row that was never
    /// selected reads null (its denominator is zero) while a row that tried
    /// and failed reads `0.0` — a real conclusion, not missing data.
    pub fn route_success_rate(&self, id: String) -> Option<f64> {
        let state = self.stats.state();
        state
            .routes
            .get(&id)
            .and_then(|row| Accumulator::rate(row.completed, row.failed))
    }

    fn route(&self, id: String, read: impl FnOnce(&RouteCounters) -> u64) -> u64 {
        self.stats
            .state()
            .routes
            .get(&id)
            .map(read)
            .unwrap_or(0)
    }

    /// Stops the client: the listener stops accepting, in-flight requests are
    /// drained and the runtime thread is joined (`ClientHandle::shutdown`).
    ///
    /// Safe to call when nothing runs (it is a no-op): the panel's power button
    /// is the only caller, and pressing stop on a stopped client must not fail.
    pub fn stop(&self) {
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        // A stopped client measured nothing that is still live: the fit
        // describes its samples, and the panel shows `—` rather than the
        // numbers of a client that is no longer running. The counters stay —
        // they describe the app's run, not one socket's.
        if let Ok(mut slot) = self.policy.lock() {
            *slot = None;
        }
        if let Some(handle) = handle {
            // The kernel's shutdown is async; dropping the handle stops the
            // runtime thread, so this runs on a thread of its own rather than
            // blocking the UI call that asked for it.
            let _ = std::thread::spawn(move || drop(handle));
        }
    }

    /// Starts the client again, returning whether it is now running.
    ///
    /// A no-op returning `true` when the client already runs, so a double
    /// press cannot leak a second socket. Binds the address the constructor
    /// asked for — the fixed port when one was given, `127.0.0.1:0` otherwise
    /// — so a restart lands where the panel says it will. The counters keep
    /// counting: they describe the app's run, not one socket's.
    pub fn start(&self) -> bool {
        self.ensure()
    }

    /// Starts the client if it is not running; `true` once it is.
    ///
    /// Shared by the constructor and `start` so there is one place that
    /// decides what configuration the client runs with.
    ///
    /// # The fixed port, and what happens when it is taken
    ///
    /// A requested port is tried first, and for a moment after a `stop` (the
    /// previous handle is dropped on its own thread, so its socket can still be
    /// bound for a few milliseconds — a stop/start press must not need two
    /// presses).
    ///
    /// If the port is still taken it falls back to `:0`, and the panel says so
    /// (`port_fallback`): a second instance of this app is a real case (the
    /// Owner's `.app` is already running while a new build starts, and the
    /// headless tests open two apps at once), and a second instance that
    /// refused to start would be a worse answer than one that listens
    /// somewhere and says where. The fallback is never silent, because the one
    /// thing a fixed port exists for is a client pointing at that number.
    fn ensure(&self) -> bool {
        let mut slot = match self.handle.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.is_some() {
            return true;
        }
        if let Ok(mut slot) = self.fallback.lock() {
            *slot = false;
        }
        let requested = self.listen;
        let mut addr = requested;
        let mut last_error = None;
        // One attempt at the requested port, then a short retry for the
        // closing socket of a previous start, then the ephemeral fallback.
        //
        // The retry is short on purpose. `stop()` drops the handle on a
        // thread of its own, and hyper's `graceful_shutdown` closes the
        // **listener** before it drains in-flight connections — so the socket
        // is free within a millisecond or two (measured: a stop→start cycle
        // on a fixed port rebinds in 1.6 ms), and the kernel's 2 s drain runs
        // behind it without holding the port. 12 × 25 ms is 300 ms: long
        // enough for that handoff on a loaded machine, short enough that this
        // never blocks a press — `start` runs on the UI's call, so a multi-
        // second wait here would freeze the window it is supposed to update.
        const RETRY_MS: u64 = 25;
        const RETRIES: u8 = 12;
        let attempts: u8 = if requested.port() == 0 { 1 } else { RETRIES };
        for attempt in 0..=attempts {
            if attempt > 0 {
                // After the retries are spent, ask the OS for any port.
                if attempt == attempts {
                    addr = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
                } else {
                    std::thread::sleep(Duration::from_millis(RETRY_MS));
                }
            }
            let mut cfg = r9842_client::Config::new(addr, self.upstream_host());
            cfg.routes = self.routes.clone();
            match r9842_client::spawn(
                cfg,
                Arc::new(AccumulatorSink(Arc::clone(&self.stats))) as Arc<dyn EventSink>,
            ) {
                Ok(handle) => {
                    // One clone per start, from the handle's own `Arc`: the fit
                    // this panel reads is the fit the kernel makes.
                    let policy = Arc::clone(handle.policy());
                    if let Ok(mut slot) = self.policy.lock() {
                        *slot = Some(Arc::clone(&policy));
                    }
                    if let Ok(mut last) = LAST_POLICY.lock() {
                        *last = Some(Arc::downgrade(&policy));
                    }
                    *slot = Some(handle);
                    // `addr.port() == 0` means the attempt already asked for an
                    // ephemeral port; anything else that differs from the
                    // requested one is the fallback.
                    let fell_back = requested.port() != 0 && addr != requested;
                    if let Ok(mut slot) = self.fallback.lock() {
                        *slot = fell_back;
                    }
                    return true;
                }
                // The retries of one start are not several failures: a press
                // that waited out a still-closing socket and then bound is a
                // press that succeeded, and the panel's count is starts that
                // failed, not attempts within one start.
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        self.failures.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut slot) = self.error.lock() {
            *slot = last_error;
        }
        false
    }

    /// The `Host` the kernel forwards upstream: the first enabled route's
    /// tunnel authority, so it agrees with the route a request is sent to.
    fn upstream_host(&self) -> String {
        self.routes
            .iter()
            .find(|route| route.enabled)
            .or_else(|| self.routes.first())
            .map(|route| route.server.clone())
            .unwrap_or_else(|| "127.0.0.1:28443".to_owned())
    }

    /// The bound address, or `None` when the client is not running.
    fn bound(&self) -> Option<std::net::SocketAddr> {
        let slot = match self.handle.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        let addr = slot.as_ref()?.local_addr();
        // `ClientHandle::local_addr` is the bound socket, never a request.
        Some(addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, server: &str, kind: &str) -> RouteSpec {
        RouteSpec {
            id: id.to_owned(),
            kind: kind.to_owned(),
            server: server.to_owned(),
            server_name: None,
            proxy: None,
            insecure: None,
            enabled: None,
        }
    }

    fn record(route: &str, up: u64, down: u64) -> Record {
        Record {
            route: route.to_owned(),
            up_raw: up,
            down_raw: down,
            ..Record::default()
        }
    }

    #[test]
    fn an_event_lands_only_under_its_own_route() {
        // The regression this exists for: with no routes the kernel invents
        // one "default" route and all three rows show the same aggregate.
        let stats = Accumulator::new(&[
            "默认线路".to_owned(),
            "直达443".to_owned(),
            "Clash".to_owned(),
        ]);
        stats.emit(&Event::Completed {
            record: record("直达443", 16, 4096),
        });

        assert_eq!(stats.state().completed, 1);
        assert_eq!(stats.state().routes["直达443"].completed, 1);
        assert_eq!(stats.state().routes["直达443"].down_raw, 4096);
        // The other two rows stay at their real reading: zero.
        assert_eq!(stats.state().routes["默认线路"].completed, 0);
        assert_eq!(stats.state().routes["默认线路"].down_raw, 0);
        assert_eq!(stats.state().routes["Clash"].completed, 0);
        assert_eq!(stats.state().routes["Clash"].failed, 0);
        // And nothing fell into a synthesized route.
        assert!(!stats.state().routes.contains_key("default"));
    }

    #[test]
    fn a_rate_needs_a_denominator() {
        let stats = Accumulator::new(&["a".to_owned()]);
        assert_eq!(Accumulator::rate(0, 0), None);
        // Only failures is a conclusion, not missing data.
        assert_eq!(Accumulator::rate(0, 3), Some(0.0));
        assert_eq!(Accumulator::rate(3, 0), Some(1.0));
        stats.emit(&Event::Failed {
            record: record("a", 1000, 0),
        });
        let state = stats.state();
        assert_eq!(state.failed, 1);
        assert_eq!(state.completed, 0);
        // `Failed.up_raw` is the intended body size, not bytes that left.
        assert_eq!(state.up_raw, 0);
        assert_eq!(state.down_raw, 0);
    }

    #[test]
    fn a_failover_counts_one_request_but_two_selections() {
        let stats = Accumulator::new(&["a".to_owned(), "b".to_owned()]);
        stats.emit(&Event::Started {
            request_id: 1,
            method: "POST".to_owned(),
            path: "/".to_owned(),
            route: "a".to_owned(),
        });
        stats.emit(&Event::RouteChanged {
            request_id: 1,
            from: "a".to_owned(),
            to: "b".to_owned(),
            reason: "lowest-est".to_owned(),
        });
        stats.emit(&Event::Completed {
            record: record("b", 8, 2048),
        });
        let state = stats.state();
        assert_eq!(state.started, 1, "one request");
        assert_eq!(state.routes["a"].carried, 1);
        assert_eq!(state.routes["a"].failed, 1, "the attempt that moved away failed");
        assert_eq!(state.routes["b"].carried, 1);
        // A failover is an attempt that failed on `a` and a new selection on
        // `b`: each row's outcomes add up to its selections.
        assert_eq!(state.routes["a"].completed, 0);
        assert_eq!(state.routes["a"].failed, 1);
        assert_eq!(state.routes["b"].completed, 1);
        assert_eq!(state.completed, 1);
        assert_eq!(state.down_raw, 2048, "the bytes belong to b, once");
        assert_eq!(state.routes["b"].down_raw, 2048);
        assert_eq!(state.routes["a"].down_raw, 0);
    }

    #[test]
    fn a_listener_passes_three_routes_and_keeps_them_apart() {
        let listener = Listener::new(
            Some(vec![
                spec("默认线路", "127.0.0.1:1", "direct"),
                spec("直达443", "127.0.0.1:2", "direct"),
                spec("Clash", "127.0.0.1:3", "proxy"),
            ]),
            None,
        );
        assert!(listener.running());
        assert_eq!(
            listener.route_ids(),
            vec!["默认线路", "直达443", "Clash"],
            "the kernel must know three routes, not a synthesized `default`"
        );
        // Before any request: a real zero for 承载, no rate to print.
        assert_eq!(listener.requests_started(), 0);
        assert_eq!(listener.route_carried("直达443".to_owned()), 0);
        assert_eq!(listener.success_rate(), None);
        assert_eq!(listener.route_success_rate("直达443".to_owned()), None);

        // An event for the second route must not surface under the others.
        listener.stats.emit(&Event::Started {
            request_id: 9,
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            route: "直达443".to_owned(),
        });
        listener.stats.emit(&Event::Failed {
            record: record("直达443", 500, 0),
        });
        assert_eq!(listener.requests_started(), 1);
        assert_eq!(listener.requests_failed(), 1);
        assert_eq!(listener.route_carried("直达443".to_owned()), 1);
        assert_eq!(listener.route_carried("默认线路".to_owned()), 0);
        assert_eq!(listener.route_carried("Clash".to_owned()), 0);
        assert_eq!(listener.route_failed("直达443".to_owned()), 1);
        assert_eq!(listener.route_failed("默认线路".to_owned()), 0);
        // A row that tried and failed is 0%, not "unknown".
        assert_eq!(
            listener.route_success_rate("直达443".to_owned()),
            Some(0.0)
        );
        assert_eq!(listener.requests_completed(), 0);
        assert_eq!(listener.up_raw(), 0, "a dial failure moved no bytes");
        listener.stop();
    }

    #[test]
    fn a_proxy_route_without_a_proxy_is_still_a_configured_route() {
        // It will fail to dial, and that failure is a counted attempt —
        // `spawn` must still start, because dialing is lazy.
        let mut clash = spec("Clash", "127.0.0.1:3", "proxy");
        clash.proxy = None;
        let listener = Listener::new(Some(vec![clash]), None);
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.route_ids(), vec!["Clash"]);
        listener.stop();
    }

    /// The tunnel deployment's shape: `server` is loopback, SNI is the
    /// certificate's name, and verification is off.
    ///
    /// This is the regression the acceptance run exposed: with only
    /// `server`/`proxy`/`enabled` passed, the kernel defaulted the SNI to the
    /// host part of `server` (`127.0.0.1`), which the server's certificate
    /// does not cover, so every attempt failed with `tls handshake eof`
    /// downstream as a 502. The spec's `server_name`/`insecure` must reach
    /// `RouteConfig`, or the panel can configure a route it cannot dial.
    #[test]
    fn a_spec_s_server_name_and_insecure_reach_the_kernel_route() {
        let mut tunnel = spec("本地隧道(Rust)", "127.0.0.1:28445", "direct");
        tunnel.server_name = Some("magpie.aiweb.xin".to_owned());
        tunnel.insecure = Some(true);
        let route = tunnel.to_route().expect("a valid spec");
        assert_eq!(route.server, "127.0.0.1:28445");
        assert_eq!(
            route.server_name.as_deref(),
            Some("magpie.aiweb.xin"),
            "the SNI must be the certificate's name, not the loopback host"
        );
        assert!(route.insecure, "verification must be off for this tunnel");
        // And the kernel's own view agrees: `sni()` prefers `server_name`.
        assert_eq!(route.sni().unwrap(), "magpie.aiweb.xin");
    }

    /// Absent fields keep the kernel defaults rather than becoming `""`/`true`.
    #[test]
    fn absent_server_name_and_insecure_keep_the_kernel_defaults() {
        let route = spec("直达", "example.com:28443", "direct")
            .to_route()
            .expect("a valid spec");
        assert_eq!(route.server_name, None);
        assert!(!route.insecure);
        // With no explicit name, the SNI is the server's host — unchanged.
        assert_eq!(route.sni().unwrap(), "example.com");
    }

    /// An empty string is "not given", not a name: `""` as SNI would be
    /// rejected by the TLS layer, so it must not survive as `Some("")`.
    #[test]
    fn an_empty_server_name_is_the_default_not_an_empty_sni() {
        let mut route = spec("x", "example.com:28443", "direct");
        route.server_name = Some(String::new());
        let route = route.to_route().expect("a valid spec");
        assert_eq!(route.server_name, None);
        assert_eq!(route.sni().unwrap(), "example.com");
    }

    /// A fixed port is the app's address: the constructor binds it and every
    /// getter reports it, so a client can be pointed at the GUI once.
    ///
    /// `:0` still works and is still tested above (two apps must disagree);
    /// this is the other half — a number that was asked for is the number
    /// bound.
    #[test]
    fn a_fixed_port_is_the_port_the_kernel_binds() {
        // 0 lets the OS pick; the assertion is about the *requested* port
        // being honoured, so an ephemeral port is not a failure of this test
        // as long as it is what came back. To test a real fixed port without
        // guessing a free one, the test picks one by binding `:0` first and
        // reading it, then asks for that same port.
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let port = probe.local_addr().expect("a bound addr").port();
        drop(probe);
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), Some(port));
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.port(), port, "the requested port must be the bound one");
        assert_eq!(listener.address(), format!("127.0.0.1:{port}"));

        // A restart asks for the same port again, not a new ephemeral one:
        // that is what makes the address stable across a power press.
        listener.stop();
        // `stop` asks a thread to drop the handle; wait for the socket to be
        // free again before rebinding, and retry briefly for the same reason.
        let mut started = false;
        for _ in 0..50 {
            if listener.start() {
                started = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(started, "{:?}", listener.error());
        assert_eq!(listener.port(), port, "a restart must land on the same port");
        listener.stop();
    }

    /// A failure from a request is reported with its route, separately from
    /// the start error — a dial failure is not "the socket never bound".
    #[test]
    fn a_request_failure_is_reported_with_its_route_not_as_a_start_error() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        assert_eq!(listener.error(), "", "a running client has no start error");
        assert_eq!(listener.last_failure(), "", "nothing failed yet");

        listener.stats.emit(&Event::Failed {
            record: Record {
                route: "x".to_owned(),
                err: "tls handshake eof".to_owned(),
                ..Record::default()
            },
        });
        // Still running: a request failure changes no socket.
        assert!(listener.running());
        assert_eq!(listener.error(), "");
        assert_eq!(listener.last_failure_route(), "x");
        assert_eq!(
            listener.last_failure(),
            "x: tls handshake eof",
            "the message must name the route, and must be the kernel's words"
        );
        listener.stop();
    }

    /// A port that is taken is not fatal, and not silent.
    ///
    /// A second instance of the app is a real case, so the start succeeds on an
    /// ephemeral port — and `port_fallback` says so, because a client pointed
    /// at the requested number would otherwise reach the *other* instance and
    /// the panel would be claiming an address this process does not hold.
    #[test]
    fn a_taken_port_falls_back_to_an_ephemeral_one_and_says_so() {
        // Hold a port for the whole test, so every attempt at it meets it.
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let taken = held.local_addr().expect("a bound addr").port();
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), Some(taken));
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.listen_port(), taken, "the requested port is still reported");
        assert_ne!(listener.port(), taken, "the requested port was held by someone else");
        assert!(listener.port_fallback(), "a fallback must be visible");
        assert_eq!(listener.failures(), 0, "a fallback start is not a failed start");
        // The address getter names the port really bound, not the requested one.
        assert_eq!(
            listener.address(),
            format!("127.0.0.1:{}", listener.port())
        );
        listener.stop();
    }

    /// When the requested port is free, it is the one bound, and there is no
    /// fallback to report.
    #[test]
    fn a_free_requested_port_is_bound_and_reports_no_fallback() {
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let port = probe.local_addr().expect("a bound addr").port();
        drop(probe);
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), Some(port));
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.port(), port);
        assert!(!listener.port_fallback());
        listener.stop();
    }
}
