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
    /// Proxy URL (`http://127.0.0.1:7890`); a proxy route without one will
    /// fail to dial, and that failure is counted.
    proxy: Option<String>,
    /// Whether the kernel may select it; absent means enabled, as `Route` in
    /// the Go GUI defaults it.
    enabled: Option<bool>,
}

impl RouteSpec {
    /// The kernel's route, or `None` when the spec cannot be one: `spawn`
    /// then reports the configuration failure instead of starting, which the
    /// panel shows as a failed start with its message.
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
static FAKE_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Feeds the live accumulator from `app.fake(...)` in headless tests.
struct Recorder;

impl nsh_core::fake::Fake for Recorder {
    fn install(&self) {}

    fn call(&self, method: &str, args: &[nsh_core::JsonValue]) -> Result<nsh_core::JsonValue, String> {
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
    /// Starts the client on `localhost:0` and returns once the socket is bound.
    ///
    /// The OS picks the port: the panel shows the port the kernel actually
    /// bound, which is why `:0` is safe here. `routes` are the panel's route
    /// definitions; without them the kernel synthesizes one `"default"` route
    /// and every event would land there. A bind or configuration failure is
    /// not thrown: the object records it (`failures` and `error`) and reports
    /// no address, so the panel can show the failure as a failure instead of
    /// disappearing. Dropping the object shuts the client down.
    pub fn new(routes: Option<Vec<RouteSpec>>) -> Self {
        let started = Instant::now();
        let specs = routes.unwrap_or_default();
        let routes: Vec<RouteConfig> = specs.iter().filter_map(RouteSpec::to_route).collect();
        let ids: Vec<String> = routes.iter().map(|route| route.id.clone()).collect();
        let stats = Arc::new(Accumulator::new(&ids));
        if let Ok(mut last) = LAST.lock() {
            *last = Some(Arc::downgrade(&stats));
        }
        let listener = Self {
            handle: Mutex::new(None),
            started,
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
            port => format!("{}{port}", self.host()),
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
    #[getter]
    pub fn error(&self) -> String {
        self.error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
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
    /// press cannot leak a second socket. Binds `127.0.0.1:0` again: the OS
    /// may hand a *different* port than before, which is exactly why the panel
    /// must read `port` rather than remember one. The counters keep counting:
    /// they describe the app's run, not one socket's.
    pub fn start(&self) -> bool {
        self.ensure()
    }

    /// Starts the client if it is not running; `true` once it is.
    ///
    /// Shared by the constructor and `start` so there is one place that
    /// decides what configuration the client runs with.
    fn ensure(&self) -> bool {
        let mut slot = match self.handle.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.is_some() {
            return true;
        }
        let mut cfg = r9842_client::Config::new(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            self.upstream_host(),
        );
        cfg.routes = self.routes.clone();
        match r9842_client::spawn(cfg, Arc::new(AccumulatorSink(Arc::clone(&self.stats))) as Arc<dyn EventSink>)
        {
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
                true
            }
            Err(error) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut slot) = self.error.lock() {
                    *slot = Some(error.to_string());
                }
                false
            }
        }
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
            proxy: None,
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
        let listener = Listener::new(Some(vec![
            spec("默认线路", "127.0.0.1:1", "direct"),
            spec("直达443", "127.0.0.1:2", "direct"),
            spec("Clash", "127.0.0.1:3", "proxy"),
        ]));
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
        let listener = Listener::new(Some(vec![clash]));
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.route_ids(), vec!["Clash"]);
        listener.stop();
    }
}
