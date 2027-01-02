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

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use nsh_core::prelude::*;
use r9842_client::{
    ClientHandle, Event, EventSink, FeaturePolicy, Record, RouteConfig, RouteFit, RoutePolicy,
    RouteSnapshot, Toggle,
};

mod install_native;
mod tray_native;

/// Deadline for the one-shot probe's dial (DNS, TCP, TLS and `HELLO`).
///
/// The CLI's own startup probe uses ten seconds (`r9842-cli`'s
/// `PROBE_HEAD_TIMEOUT`); the GUI's 测试连接 must bound the same work, because
/// a black-holed address would otherwise sit on the panel's promise forever
/// with no way to tell "slow" from "dead".
const PROBE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// The `DELTA` feature bit (`docs/wire-v3.md` §5): `dcz2` request encoding.
///
/// Written as the wire value rather than a re-exported constant so this module
/// keeps its two-dependency surface (`nsh-core` and the client kernel).
const DELTA_BIT: u32 = 0x01;

/// The ALPN every v3 peer negotiates (`r9842-transport`'s `ALPN`).
///
/// The handshake fails without it, so a probe that got this far is talking to
/// a wire-v3 peer — a protocol label that is a measurement, not a promise.
const PROTOCOL_LABEL: &str = "reply9842/3";

/// What the nshm exports to TSX, imported from `reply9842-native`.
#[native_module("reply9842-native")]
fn native(registry: &mut Registry) {
    registry.class::<Listener>();
    registry.module::<install_native::InstallNative>();
    registry.module::<tray_native::TrayNative>();
    // Headless runs (`nsh test`) only: the driver installs this fake before
    // the app starts, and a test feeds it synthetic kernel events
    // (`app.fake("reply9842-native/accumulator", "complete", [...])`). Apps
    // never call it; it writes into the same accumulator the kernel feeds,
    // so the panel's rendering rules are tested against the real code.
    registry.fake(FAKE, Arc::new(Recorder));
}

/// The name tests reach the recorder by (`app.fake(FAKE, method, args)`).
const FAKE: &str = "reply9842-native/accumulator";

/// The delta history's byte budget: 64 MiB, the CLI's own default
/// (`DEFAULT_HISTORY_MB` in `r9842-cli`).
///
/// Big enough to hold a day of codex request bodies (a few hundred KB each)
/// and small enough that a GUI left running cannot fill a laptop's disk.
const HISTORY_BYTES: u64 = 64 * 1024 * 1024;

/// The feature policy every live listener starts with.
///
/// One definition instead of an inline literal at the start site, so a test
/// can assert the same object the app runs. Resume is **on**: the server keeps
/// a response while it is produced, and a mid-stream cut on a cross-border
/// line is exactly what `RESUME` exists to recover. Leaving it off made the
/// GUI the one client that never asked for retention, so every cut line became
/// a truncated reply even though delta/replay were on and the server was
/// already retaining for replay.
///
/// Delta needs a history directory (`FeaturePolicy::validate` rejects
/// `delta = On` without one), which the listener sets. Downlink zstd stays off
/// because it changes `down_wire`, a figure this panel does not headline;
/// replay is the maintainer's on-by-default plugin.
fn live_features() -> FeaturePolicy {
    FeaturePolicy {
        delta: Toggle::On,
        downlink_zstd: Toggle::Off,
        resume: Toggle::On,
        replay: Toggle::On,
    }
}

/// One route, as `App.tsx` configures it.
///
/// `kind` is `direct` (reply9842 tunnel, including IP direct), `proxy`
/// (reply9842 tunnel through an HTTP/SOCKS proxy named by `proxy`), `relay`
/// (the same direct tunnel path; kept as a label for imported configs), or
/// `service` (plain HTTPS/ALPN `http/1.1` to the endpoint). `server` is always
/// the remote authority; for a proxy route the proxy itself is `proxy`, not
/// `server`.
#[derive(Debug, Clone, JsObject)]
pub struct RouteSpec {
    /// Stable, user-visible id; the counter key the panel reads back.
    id: String,
    /// `direct`, `proxy`, `relay` or `service`.
    kind: String,
    /// Server `host:port` this route dials.
    server: String,
    /// TLS SNI (and certificate name) to present, when it differs from
    /// `server`'s host. Empty or absent means "the host part of `server`",
    /// the kernel's own default.
    server_name: Option<String>,
    /// Proxy URL (`http://127.0.0.1:3128`); a proxy route without one will
    /// fail to dial, and that failure is counted.
    proxy: Option<String>,
    /// Skip certificate verification; absent means verify. Only a
    /// self-signed deployment needs `true`.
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
    /// than left at `RouteConfig`'s defaults: a route whose `server` is an IP
    /// address (or a loopback one) while the certificate belongs to a DNS
    /// name cannot be dialled with the default SNI, and the panel would then
    /// be showing a route that looks enabled and can never succeed.
    fn to_route(&self) -> Option<RouteConfig> {
        if self.id.is_empty() || self.server.is_empty() {
            return None;
        }
        let mut route = if self.kind == "proxy" {
            let proxy = self.proxy.clone().unwrap_or_default();
            RouteConfig::proxy(self.id.clone(), self.server.clone(), proxy)
        } else if self.kind == "service" {
            RouteConfig::service(self.id.clone(), self.server.clone())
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

    /// [`Self::to_route`] with the reason it cannot be one.
    ///
    /// `new` may silently drop a spec (`filter_map`), because a constructor
    /// cannot report and a half-configured app still has to start. An
    /// **edit** is different: `apply`/`probe` are user actions that must say
    /// what is wrong with what was typed, not drop a field and run with
    /// something else. So this variant names the field **and what to type**,
    /// and the panel prints it beside the button that refused.
    ///
    /// # The texts' rule
    ///
    /// A message here has to answer two questions: *which* field is wrong, and
    /// *what a correct value looks like*. 「不能为空」 alone leaves a first-time
    /// user with the same question they had before the press (the maintainer's
    /// 「中级程序员要能自己基于直觉或错误信息实现配置」), so every message names the
    /// field, the mistake, and an example — and the kernel's own parse errors
    /// are re-worded into the same shape rather than passed through with
    /// `route \`x\`: server must be host:port, got …` (which names the route
    /// the way the config file does and says nothing about the fix).
    fn checked_route(&self) -> Result<RouteConfig, String> {
        let route = self.to_route().ok_or_else(|| {
            if self.id.is_empty() {
                "线路名称不能为空：填一个在统计里认得出的名字，如「IP 直连」".to_owned()
            } else {
                format!(
                    "「{}」的服务器地址不能为空：填服务器地址，host:port 格式，如 198.51.100.10:28443",
                    self.id
                )
            }
        })?;
        if self.server.trim() != self.server {
            return Err(format!(
                "「{}」的服务器地址前后有空格：去掉空格，只留 host:port",
                self.id
            ));
        }
        // A scheme is a proxy URL's shape, not a tunnel authority's. The
        // kernel's parser would read `http://127.0.0.1` as a host name (it
        // accepts bare IPv6 literals by the same rule), so the address would
        // pass validation and fail at dial time as DNS. Catch it here, where
        // the sentence can say what to remove.
        if self.server.contains("://") {
            return Err(format!(
                "「{}」的服务器地址不能带协议头：去掉 http:// 之类，只写 host:port，如 198.51.100.10:28443",
                self.id
            ));
        }
        // The kernel parses `server` itself at spawn; asking it here means the
        // message lands on the field the user typed instead of in a start
        // failure the panel shows somewhere else. Its text is kept **and**
        // translated: the parse failure names what it got, and `explain_target`
        // adds what to type instead.
        route.host_port().map_err(|_kernel| {
            format!("「{}」的服务器地址不可用：{}", self.id, explain_target(&self.server))
        })?;
        if self.kind == "proxy" {
            let proxy = self.proxy.clone().unwrap_or_default();
            if proxy.is_empty() {
                return Err(format!(
                    "「{}」是代理线路，代理地址不能为空：填本机代理的完整 URL，\
                     如 http://127.0.0.1:3128",
                    self.id
                ));
            }
            if let Some(problem) = explain_proxy(&proxy) {
                return Err(format!("「{}」的代理地址不可用：{problem}", self.id));
            }
        }
        Ok(route)
    }
}

/// What a wrong `server` value should be, in the words of the field's own
/// two-part shape (`host:port`).///
/// The kernel's `host_port` says `server must be host:port, got "x"`; this
/// says what the reader has to change. The three cases that actually happen
/// are named, because a generic "invalid" is what sends a user to the docs.
fn explain_target(server: &str) -> String {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return "它是空的。填 host:port，如 198.51.100.10:28443".to_owned();
    }
    if !trimmed.contains(':') {
        return format!(
            "{server:?} 少了端口。写成 host:port，如 198.51.100.10:28443（只写主机名时内核按 28443，\
             但显式写端口更清楚）"
        );
    }
    if let Some((_, port)) = trimmed.rsplit_once(':') {
        if port.is_empty() {
            return format!("{server:?} 的冒号后面没有端口。写成 host:port，如 198.51.100.10:28443");
        }
        if port.parse::<u16>().is_err() {
            return format!(
                "{server:?} 的端口 {port:?} 不是 1–65535 的数字（0 也不接受）"
            );
        }
        if port == "0" {
            return format!("{server:?} 的端口是 0，但 0 表示「随便挑一个」，拨号没有意义");
        }
    }
    format!("{server:?} 不是 host:port：前缀不能带协议（去掉 http:// 之类），如 198.51.100.10:28443")
}

/// What is wrong with a proxy URL, or `None` when the parser would accept it.
///
/// The transport's own parser (`r9842_transport::proxy::ProxySpec`) is the
/// authority; this mirrors its rejections in the field's words. Supported
/// schemes are `http://`, `https://`, `socks5://` and `socks5h://`, with
/// optional `user:pass@` credentials.
fn explain_proxy(proxy: &str) -> Option<String> {
    let Some((scheme, rest)) = proxy.split_once("://") else {
        return Some(format!(
            "{proxy:?} 少了协议头：写成 http:// 、https:// 、socks5:// 或 socks5h:// 开头，如 http://127.0.0.1:3128"
        ));
    };
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "socks5" | "socks5h"
    ) {
        return Some(format!(
            "协议 {scheme:?} 不支持：只接受 http:// 、https:// 、socks5:// 或 socks5h://"
        ));
    }
    if rest.is_empty() {
        return Some(format!("{proxy:?} 没有 host:port，如 http://127.0.0.1:3128"));
    }
    if rest.matches('@').count() > 1 {
        return Some("代理 URL 里用户名/密码中的 @ 要写成 %40，只保留一个 @".to_owned());
    }
    let hostpart = rest.rsplit_once('@').map(|(_, host)| host).unwrap_or(rest);
    if hostpart.is_empty() {
        return Some(format!("{proxy:?} 没有 host:port，如 http://127.0.0.1:3128"));
    }
    if hostpart.contains('/') || hostpart.contains('?') || hostpart.contains('#') {
        return Some(format!(
            "{proxy:?} 带了路径/查询：只写协议 + host:port，如 http://127.0.0.1:3128"
        ));
    }
    if let Some((user, _)) = rest.split_once('@').map(|(u, _)| (u, ())) {
        if user.starts_with(':') {
            return Some("代理用户名不能为空：写成 user:pass@host:port 或去掉 @ 部分".to_owned());
        }
    }
    None
}

/// One route as the **kernel** holds it after an `apply`, read back for the
/// panel and for tests.
///
/// This is the assertion a screen cannot make: `toSpec` once spelled
/// `server_name` where the `JsObject` derive expects `serverName`, and the
/// SNI silently defaulted to the host part of `server`. Reading the kernel's
/// routes catches that class of mistake where the panel cannot.
#[derive(Debug, Clone, JsObject)]
pub struct RouteReading {
    /// Stable, user-visible id; the counter key the panel reads back.
    id: String,
    /// `direct`, `proxy`, `relay` or `service`.
    kind: String,
    /// Server `host:port` this route dials.
    server: String,
    /// TLS SNI the kernel presents (the route's own, or its default).
    server_name: Option<String>,
    /// HTTP `CONNECT` proxy of a proxy route; absent for a direct one.
    proxy: Option<String>,
    /// Certificate verification off.
    insecure: bool,
    /// Whether the kernel may select it.
    enabled: bool,
}

/// What one `apply` did: whether the new configuration is the one the kernel
/// now runs with, and why not when it is not.
///
/// `applied` is false only when a start refused the configuration after
/// `spawn` (the routes were validated before the client was touched, so a
/// rejected *edit* throws instead of returning this).
#[derive(Debug, Clone, Default, JsObject)]
pub struct ApplyOutcome {
    /// The new configuration is what the kernel runs with (or, while
    /// stopped, what the next `start` will run with).
    applied: bool,
    /// The client was stopped and started again with the new configuration.
    /// `false` when it was stopped: nothing to restart.
    restarted: bool,
    /// The kernel's start failure after an apply; empty when none.
    error: String,
}

/// What one 测试连接 really measured.
///
/// Every field is a reading of a real dial through `r9842-client`'s own
/// transport: the handshake time is measured around `RoutePool::take`, the
/// round trip around `Session::ping`, and the protocol is the ALPN the TLS
/// layer required — not a promise copied from configuration.
#[derive(Debug, Clone, JsObject)]
pub struct ProbeReport {
    /// Negotiated protocol (`reply9842/3`).
    protocol: String,
    /// Dial + TLS + `HELLO`, in milliseconds.
    handshake_ms: u64,
    /// `PING` round trip, in milliseconds.
    rtt_ms: u64,
    /// Transport actually used (`tcp`/`quic`).
    transport: String,
    /// Whether the server and this client negotiated the `DELTA` (dcz2) bit.
    dcz2: bool,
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
/// Only `Completed` contributes `up_raw`/`up_wire`/`down_raw`. A `Failed`
/// record's `up_raw` is the **intended** body size — `pipeline.rs` fills it
/// before the tunnel write — and an attempt that died while dialing moved
/// zero bytes, so counting it would print traffic that never happened.
///
/// `up_wire` is the encoded request body's byte count — the `REQUEST`
/// `body` payload, which is what the server books as `up_wire` too (#21).
/// Frame headers and the request's fixed fields are excluded on both sides.
/// Its difference from `up_raw` is the saving the panel exists to show. Under
/// payload accounting a chosen plan never exceeds the plaintext, so a
/// **negative** difference is no longer produced by the client; the panel
/// still reports it as overhead if a record ever carries one, rather than
/// clamping it or hiding it.
///
/// Everything is **since the app started**: the counters do not decay and
/// only a new `Listener` (a new app run) starts them at zero. The hour window
/// (`last_hour`) is derived from the ring's own timestamps, so it is a
/// different question answered from the same evidence, not a second counter.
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

/// How many recent requests the panel can list.
///
/// A ring, not a log: the stream shows the last 50 requests and the oldest
/// falls off. It is bounded because the kernel emits an event per request and
/// an app that ran for a week must not grow one struct per request — the
/// totals are the unbounded fact, this is the evidence for the recent past.
const RECENT_CAPACITY: usize = 50;

/// One request, as TSX reads it: the kernel's `Record`, field for field.
///
/// Every byte field is copied, not derived: the panel's own formatting
/// (`ledger.ts`) computes the ratio and the signed delta, so a row and the
/// headline cannot disagree about what a request saved. `ok` is
/// `Event::Completed` vs `Event::Failed`, kept separate from `status` because
/// a failed attempt has the status the client meant to return (usually 502)
/// and no body.
#[derive(Debug, Clone, JsObject)]
pub struct RecordView {
    /// Local request id.
    request_id: u64,
    /// Unix timestamp in milliseconds at request start.
    time_ms: u64,
    /// HTTP method.
    method: String,
    /// Origin-form path including query.
    path: String,
    /// Upstream status; 0 when no head was produced.
    status: u16,
    /// Whether a complete response was delivered (`Completed`, not `Failed`).
    ok: bool,
    /// Request body encoding actually used: `identity`, `zstd` or `dcz2`.
    request_encoding: String,
    /// Response body encoding (`identity`/`zstd`/`replay`), empty when no head.
    ///
    /// `replay` is a distinct value rather than folded into `identity`: it
    /// means the response came from the server's idempotency region, and the
    /// health card counts replay hits by this string.
    response_encoding: String,
    /// Plaintext request body bytes.
    up_raw: u64,
    /// Bytes of the request body covered by the delta base (0 for identity).
    delta_reused_bytes: u64,
    /// Encoded request body bytes written to the tunnel.
    ///
    /// The `REQUEST` payload only, which is what the server books as
    /// `up_wire` too (#21); frame headers are excluded on both sides.
    up_wire: u64,
    /// Plaintext response bytes delivered downstream.
    down_raw: u64,
    /// Tunnel payload bytes consumed for the response.
    down_wire: u64,
    /// Total wall time in milliseconds.
    ms_total: u64,
    /// Route id of the final attempt.
    route: String,
    /// Transport actually used (`tcp`/`quic`).
    transport: String,
    /// Failure description; empty on success.
    ///
    /// Short: a row has one line and the error column is 56 points wide. A
    /// failure with a long explanation (a proxy path's possible causes) keeps
    /// it in `err_hint`.
    err: String,
    /// The long explanation behind `err`, empty when there is none.
    ///
    /// The row's tooltip and the 诊断 pane read it; the row's own text stays
    /// `err`, so a 600-character hint is never cut to `proxy CO…`.
    err_hint: String,
}

impl RecordView {
    /// The kernel's record as the panel reads it; `ok` says which event it
    /// came from, because the two events carry the same struct.
    fn from_record(record: &Record, ok: bool) -> Self {
        Self {
            request_id: record.request_id,
            time_ms: record.time_ms,
            method: record.method.clone(),
            path: record.path.clone(),
            status: record.status,
            ok,
            request_encoding: record.request_encoding.to_owned(),
            response_encoding: record.response_encoding.to_owned(),
            up_raw: record.up_raw,
            delta_reused_bytes: record.delta_reused_bytes,
            up_wire: record.up_wire,
            down_raw: record.down_raw,
            down_wire: record.down_wire,
            ms_total: record.ms_total,
            route: record.route.clone(),
            transport: record.transport.to_owned(),
            err: record.err.clone(),
            err_hint: record.err_hint.clone(),
        }
    }
}

/// The three totals the stream and the headline share.
///
/// One struct for the two scales the ring can answer (`since_start`, the
/// `last_hour` window) so a caller sums the same fields the same way; the
/// single-request scale is one `RecordView`, not a fourth shape.
#[derive(Debug, Clone, Copy, Default, JsObject)]
pub struct TotalsView {
    /// Completed requests folded in.
    requests: u64,
    /// Plaintext request bytes.
    up_raw: u64,
    /// Encoded request body bytes written to the tunnel (the `REQUEST`
    /// payload; the server's `up_wire` is the same figure, #21).
    up_wire: u64,
}

#[derive(Debug, Default)]
struct Counters {
    /// Requests seen (`Started`), one per request however many routes it
    /// tried.
    started: u64,
    completed: u64,
    failed: u64,
    up_raw: u64,
    up_wire: u64,
    down_raw: u64,
    /// Tunnel bytes consumed for responses, since this listener was created.
    ///
    /// The footer's downlink rate is the slope of this counter, the same way
    /// the Go panel's `rateLabel` differenced `stats.Agg`'s two cumulative
    /// counters: a live rate must be differenced from cumulative tunnel bytes,
    /// not from the 50-entry ring, whose span is a bounded sample rather than
    /// the socket's own clock.
    down_wire: u64,
    /// The last failed request, as the kernel described it: `(route, err,
    /// err_hint)` — its route, its short line, and the long explanation when
    /// the error has one.
    ///
    /// This is the only thing on the panel that can explain a request that
    /// came back as a 502 — the counters say *that* it failed, this says
    /// *why* (`tls handshake eof`, `no route could reach …`). Empty when no
    /// request has failed yet, which is distinct from "failed with no
    /// message".
    last_failure: Option<(String, String, String)>,
    routes: HashMap<String, RouteCounters>,
    /// The last [`RECENT_CAPACITY`] completed or failed requests, newest
    /// first. A ring: the panel's stream reads it, and the hour window sums
    /// the entries whose own `time_ms` is inside it.
    recent: VecDeque<RecordView>,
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

    /// Adds rows for ids the accumulator has not seen yet, leaving every
    /// existing row's counts alone.
    ///
    /// `apply` may rename, add or drop routes while the app runs. The
    /// counters describe the app's run, not one configuration, so they stay;
    /// only the *rows* follow the configuration, and a new id must be present
    /// at zero rather than missing from the panel (`route_carried` on an
    /// unknown id reads 0 either way, but `activeRoutes` and the row list do
    /// not).
    fn ensure_routes(&self, ids: &[String]) {
        let mut state = self.state();
        for id in ids {
            state.routes.entry(id.clone()).or_default();
        }
    }

    fn emit(&self, event: &Event) {
        let mut state = self.state();
        match event {
            Event::Started { route, .. } => {
                state.started = state.started.saturating_add(1);
                let row = state.routes.entry(route.clone()).or_default();
                row.carried = row.carried.saturating_add(1);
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
                state.up_wire = state.up_wire.saturating_add(record.up_wire);
                state.down_raw = state.down_raw.saturating_add(record.down_raw);
                state.down_wire = state.down_wire.saturating_add(record.down_wire);
                let row = state.routes.entry(record.route.clone()).or_default();
                row.completed = row.completed.saturating_add(1);
                row.up_raw = row.up_raw.saturating_add(record.up_raw);
                row.down_raw = row.down_raw.saturating_add(record.down_raw);
                push_recent(&mut state.recent, RecordView::from_record(record, true));
            }
            Event::Failed { record } => {
                state.failed = state.failed.saturating_add(1);
                state.last_failure = Some((
                    record.route.clone(),
                    record.err.clone(),
                    record.err_hint.clone(),
                ));
                let row = state.routes.entry(record.route.clone()).or_default();
                row.failed = row.failed.saturating_add(1);
                // A failed request is part of the stream — a reader must see
                // the attempt and its reason, not only the ones that worked —
                // but it contributes no bytes anywhere: the ring keeps it so
                // `sumRecords` can skip it by `ok`, and the totals never saw
                // it.
                push_recent(&mut state.recent, RecordView::from_record(record, false));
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

    /// The hour window over the ring: completed requests whose own start
    /// stamp is within `window` of `now`.
    ///
    /// Derived, never accumulated: `since_start` is the kernel's running
    /// total (it never decays), and this is the same question asked of a
    /// bounded window. A request older than the window is simply not summed,
    /// so the number is a real "the last hour" and not "the last 50, which
    /// may be a different length of time".
    ///
    /// The ring holds 50 requests: a client busier than that in an hour
    /// reports the 50 it kept, and the panel's caption says the window is
    /// bounded by the ring rather than by the clock alone.
    fn window_totals(recent: &VecDeque<RecordView>, now_ms: u64, window_ms: u64) -> TotalsView {
        let mut totals = TotalsView::default();
        for record in recent {
            if !record.ok {
                continue;
            }
            // `time_ms` is the request's start; a clock that went backwards
            // (an NTP step) would make it "in the future" — still within the
            // hour as far as this reading can tell, so it counts rather than
            // silently vanishing.
            if record.time_ms.saturating_add(window_ms) < now_ms && record.time_ms <= now_ms {
                continue;
            }
            totals.requests = totals.requests.saturating_add(1);
            totals.up_raw = totals.up_raw.saturating_add(record.up_raw);
            totals.up_wire = totals.up_wire.saturating_add(record.up_wire);
        }
        totals
    }
}

/// Pushes one record onto the ring, dropping the oldest past capacity.
fn push_recent(recent: &mut VecDeque<RecordView>, record: RecordView) {
    recent.push_front(record);
    while recent.len() > RECENT_CAPACITY {
        recent.pop_back();
    }
}

/// Wall-clock milliseconds, for the hour window's comparison.
///
/// `Record::time_ms` is set by the kernel from its own `SystemTime`, so the
/// window must be compared against the same clock; a monotonic `Instant`
/// would be a different scale entirely.
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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
/// The `RouteConfig`s of the most recently started `Listener`, rewritten by
/// every `apply`, for the test recorder's `routes`/`activeRoutes` methods.
///
/// **The same objects the kernel runs with**, not a copy of the app's intent:
/// `apply` replaces this slot with the validated routes it handed the next
/// `spawn`, so a test asserts what *reached* the kernel. That is the assertion
/// the maintainer's complaint needs — 「看着能输入但实际不生效」 is exactly the
/// difference between this slot and the panel's text.
static LAST_ROUTES: Mutex<Option<Vec<RouteConfig>>> = Mutex::new(None);
static FAKE_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// A route list as the fake's JSON answer: one object per route, keys in a
/// fixed order, a direct route's proxy `null` rather than `""` — "no proxy"
/// and "an empty proxy" are different configurations.
fn route_rows(routes: &[RouteConfig]) -> Vec<nsh_core::JsonValue> {
    routes
        .iter()
        .map(|route| {
            let proxy = match &route.target {
                r9842_client::RouteTarget::Proxy { proxy } => {
                    nsh_core::JsonValue::String(proxy.clone())
                }
                r9842_client::RouteTarget::Direct { .. }
                | r9842_client::RouteTarget::Service { .. } => nsh_core::JsonValue::Null,
            };
            nsh_core::JsonValue::Object(
                [
                    ("id", nsh_core::JsonValue::String(route.id.clone())),
                    (
                        "kind",
                        nsh_core::JsonValue::String(route.target.kind_str().to_owned()),
                    ),
                    ("server", nsh_core::JsonValue::String(route.server.clone())),
                    (
                        "sni",
                        nsh_core::JsonValue::String(route.sni().unwrap_or_default()),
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
        .collect()
}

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
        // key was ignored, the SNI defaulted to the host part of `server`, and
        // every request failed its TLS handshake (a `502` from a route that
        // looked right on screen). Reading the kernel's own routes catches that
        // class of mistake where the panel cannot.
        if method == "routes" {
            let routes = LAST_ROUTES
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .ok_or_else(|| "no Listener is running".to_owned())?;
            return Ok(nsh_core::JsonValue::Array(route_rows(&routes)));
        }
        // `activeRoutes`: what the kernel is configured with **now**, which
        // `LAST_ROUTES` is updated to by every `apply`. The settings tests
        // read this after pressing 立即应用: a screen cannot prove the
        // kernel's configuration changed, and this method is the kernel's
        // own answer.
        if method == "activeRoutes" {
            let routes = LAST_ROUTES
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .ok_or_else(|| "no Listener is running".to_owned())?;
            return Ok(nsh_core::JsonValue::Array(route_rows(&routes)));
        }
        let accumulator = LAST
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(Weak::upgrade))
            .ok_or_else(|| "no Listener is running".to_owned())?;
        // `push`: one whole `Record` as an object, the shape `RecordView` has
        // on the JS side. Unlike `complete` (whose arguments are the three
        // numbers the old tests pass), this carries the fields that make a
        // row evidence: both byte ends, the encoding, and the request's own
        // timestamp. A test that asserts `103,883 B → 1,801 B · 57.7×` has to
        // be able to *say* 1,801 and `dcz2`, and this is how.
        //
        // Absent fields keep the record's defaults, except `time_ms` (now:
        // a zero stamp would be outside the hour window and a test would be
        // asserting the window, not the row) and `ok` (true).
        if method == "push" {
            let object = args
                .first()
                .and_then(nsh_core::JsonValue::as_object)
                .ok_or_else(|| "the first argument is a record object".to_owned())?;
            let text = |key: &str| -> String {
                object
                    .get(key)
                    .and_then(nsh_core::JsonValue::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let count = |key: &str| -> u64 {
                object
                    .get(key)
                    .and_then(nsh_core::JsonValue::as_u64)
                    .unwrap_or(0)
            };
            let route = text("route");
            let record = Record {
                request_id: FAKE_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
                time_ms: object
                    .get("timeMs")
                    .and_then(nsh_core::JsonValue::as_u64)
                    .unwrap_or_else(now_millis),
                method: {
                    let method = text("method");
                    if method.is_empty() { "POST".to_owned() } else { method }
                },
                path: {
                    let path = text("path");
                    if path.is_empty() { "/v1/messages".to_owned() } else { path }
                },
                status: u16::try_from(count("status")).unwrap_or(0),
                request_encoding: leak(&text("requestEncoding")),
                response_encoding: leak(&text("responseEncoding")),
                up_raw: count("upRaw"),
                delta_reused_bytes: count("deltaReusedBytes"),
                up_wire: count("upWire"),
                down_raw: count("downRaw"),
                down_wire: count("downWire"),
                ms_total: count("msTotal"),
                route,
                transport: leak(&text("transport")),
                err: text("err"),
                err_hint: text("errHint"),
                ..Record::default()
            };
            let ok = object
                .get("ok")
                .and_then(nsh_core::JsonValue::as_bool)
                .unwrap_or(true);
            // The kernel always emits `Started` before it can emit either
            // outcome (`pipeline.rs`: one `Started` per request, however many
            // routes it tries). A fake that pushed only the outcome would
            // leave the panel's 请求 counter at zero beside a non-zero
            // saving — a state the real kernel can never produce.
            accumulator.emit(&Event::Started {
                request_id: record.request_id,
                method: record.method.clone(),
                path: record.path.clone(),
                route: record.route.clone(),
            });
            if ok {
                accumulator.emit(&Event::Completed { record });
            } else {
                accumulator.emit(&Event::Failed { record });
            }
            return Ok(nsh_core::JsonValue::Null);
        }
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

/// A `&'static str` from a test's string, for `Record`'s encoding fields.
/// `Record` stores encodings as `&'static str` (the kernel's set is fixed and
/// small), so a fake's arbitrary string has to be interned. The set is
/// bounded — a test names one of three encodings — and the fake only runs in
/// headless tests, so a small leak per call is the price of writing into the
/// kernel's own type rather than a parallel one.
fn leak(value: &str) -> &'static str {
    if value.is_empty() {
        return "";
    }
    Box::leak(value.to_owned().into_boxed_str())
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
///
/// # The configuration is writable
///
/// `routes`, `listen` and `history_bytes` are **configuration**, and the
/// panel edits them: `apply` replaces them, restarts the kernel when it
/// runs, and reports what the kernel is now configured with
/// ([`Listener::active_routes`], [`Listener::listen_address`]). Before this,
/// the values were fixed at construction and 「立即应用」 could only restart
/// the same configuration — a button whose name promised an edit that did
/// not exist.
///
/// They sit behind mutexes for one reason: every method is `&self` (a class
/// member), while `apply` rewrites all three. The locks are taken for the
/// length of one field read or write, never across a start, because `ensure`
/// holds the handle's lock while it reads the configuration it is about to
/// load.
#[class]
pub struct Listener {
    handle: Mutex<Option<ClientHandle>>,
    started: Instant,
    /// The local address every start asks for. `127.0.0.1:0` unless the
    /// constructor was given a port, in which case that port is the app's
    /// fixed address, so an ordinary client can be pointed at the GUI once
    /// instead of re-reading a port the OS picked.
    ///
    /// Writable through [`Listener::apply`]: a new listen address only takes
    /// effect on the next start, which is why the apply restarts a running
    /// client.
    listen: Mutex<SocketAddr>,
    /// How many times the kernel refused or the socket failed, so the panel
    /// can tell "not started yet" apart from "started and failed".
    failures: AtomicU64,
    error: Mutex<Option<String>>,
    /// The routes every start runs with, in configuration order.
    ///
    /// Writable through [`Listener::apply`]: the kernel is handed this
    /// vector by value at every `spawn` (`cfg.routes = self.routes.clone()`),
    /// so a replaced vector is the configuration the next start runs.
    routes: Mutex<Vec<RouteConfig>>,
    /// The delta base history's byte budget (`Config::history_bytes`).
    ///
    /// Writable through [`Listener::apply`] for the same reason as the
    /// routes: it is read at `spawn`, so a new budget is the one the next
    /// start enforces.
    history_bytes: Mutex<u64>,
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
    /// A requested port is the address this app promises to hold. If it is
    /// held by another process, the start fails with the kernel's reason
    /// after a bounded handover retry; it never silently binds `:0`, because
    /// a client pointed at the fixed address would otherwise reach the other
    /// process while the panel claimed a different one.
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
            listen: Mutex::new(std::net::SocketAddr::from(([127, 0, 0, 1], port.unwrap_or(0)))),
            failures: AtomicU64::new(0),
            error: Mutex::new(None),
            routes: Mutex::new(routes),
            history_bytes: Mutex::new(HISTORY_BYTES),
            stats,
            policy: Mutex::new(None),
        };
        // One place starts the kernel (`ensure`), shared with `start`, so the
        // constructor and a later press cannot disagree about configuration.
        listener.ensure();
        listener
    }

    /// The routes the kernel is configured with **now**, in order.
    ///
    /// The panel's readback after 「立即应用」: not the draft the inputs
    /// hold, not the defaults the app started with — the `RouteConfig`s the
    /// last successful `apply` (or the constructor) installed, which the
    /// next `spawn` passes to the kernel. A test asserts this changed, and
    /// with what.
    pub fn active_routes(&self) -> Vec<RouteReading> {
        self.route_list()
            .iter()
            .map(|route| RouteReading {
                id: route.id.clone(),
                kind: route.target.kind_str().to_owned(),
                server: route.server.clone(),
                server_name: route.server_name.clone(),
                proxy: match &route.target {
                    r9842_client::RouteTarget::Proxy { proxy } => Some(proxy.clone()),
                    r9842_client::RouteTarget::Direct { .. }
                    | r9842_client::RouteTarget::Service { .. } => None,
                },
                insecure: route.insecure,
                enabled: route.enabled,
            })
            .collect()
    }

    /// The listen address the next start will ask for, `host:port`.
    ///
    /// It is `0`'s port when the kernel takes whatever the OS gives — the
    /// panel prints the bound port from `port` instead, and this is what an
    /// edited 监听地址 becomes before the apply's restart.
    #[getter]
    pub fn listen_address(&self) -> String {
        let listen = self
            .listen
            .lock()
            .map(|addr| *addr)
            .unwrap_or_else(|poisoned| *poisoned.into_inner());
        listen.to_string()
    }

    /// The delta history's byte budget the kernel runs with, in bytes.
    ///
    /// Read back by the panel's 保留期 row: a value the apply accepted is the
    /// one the next start enforces, and the panel shows the number the kernel
    /// will use rather than the one the user meant to type.
    #[getter]
    pub fn history_bytes(&self) -> u64 {
        *self
            .history_bytes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Applies an edited configuration: replaces the routes, the listen
    /// address and the history budget, then restarts a running client with
    /// them.
    ///
    /// # What "apply" means, exactly
    ///
    /// 1. Every spec is validated first ([`RouteSpec::checked_route`]): an
    ///    invalid edit refuses **before** the running kernel is touched, so a
    ///    typo cannot take the tunnel down for a configuration that will
    ///    disappear (the panel keeps the user's edit and shows the message).
    /// 2. The new configuration replaces the old one.
    /// 3. A running client is stopped and started again; a stopped client is
    ///    left stopped (the next `start` runs the new configuration).
    /// 4. The outcome names what happened, including a start failure: the
    ///    panel prints the kernel's own words instead of "applied".
    ///
    /// # The counters survive
    ///
    /// The accumulator is the app's run, not one socket's, so `requests`
    /// keeps counting across an apply — the Go GUI's `applyRoutes` restarts
    /// its Runner the same way. A new route id starts at zero because it
    /// never carried anything, which is a reading, not a gap.
    ///
    /// # Errors
    ///
    /// A string for the panel when any spec is invalid, or when the restart
    /// cannot bind (the kernel's message). The configuration is **kept** in
    /// the second case: the user's edit is what a retry should use, and
    /// silently reverting it would lose work.
    pub fn apply(
        &self,
        routes: Vec<RouteSpec>,
        listen: Option<String>,
        history_bytes: Option<u64>,
    ) -> Result<ApplyOutcome, String> {
        if routes.is_empty() {
            return Err("至少保留一条线路（没有线路就连不上了）".to_owned());
        }
        // Validate everything before changing anything: a refused edit must
        // leave the running kernel exactly as it was.
        let mut next = Vec::with_capacity(routes.len());
        for spec in &routes {
            next.push(spec.checked_route()?);
        }
        let mut ids = std::collections::HashSet::new();
        for route in &next {
            if !ids.insert(route.id.clone()) {
                return Err(format!("已有一条线路叫「{}」，换个名字", route.id));
            }
        }
        if !next.iter().any(|route| route.enabled) {
            return Err("至少要启用一条线路，否则内核不会启动".to_owned());
        }
        let next_listen = match listen {
            Some(text) => parse_listen(&text)?,
            None => *self
                .listen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        };
        let next_history = history_bytes.unwrap_or_else(|| self.history_bytes());

        // A listening kernel must see the new configuration, and `Config` is
        // read once at `spawn`; restarting is the only way to change it.
        let was_running = self.running();
        if was_running {
            self.stop();
        }
        let new_ids: Vec<String> = next.iter().map(|route| route.id.clone()).collect();
        *self.routes.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
        *self.listen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = next_listen;
        *self
            .history_bytes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_history;
        if let Ok(mut last) = LAST_ROUTES.lock() {
            *last = Some(self.route_list());
        }
        // The accumulator keeps what it saw, but the rows are the configured
        // routes: a new id must appear at zero rather than be missing.
        self.stats.ensure_routes(&new_ids);

        if !was_running {
            return Ok(ApplyOutcome {
                applied: true,
                restarted: false,
                error: String::new(),
            });
        }
        // The stop dropped the previous handle on a thread of its own; `ensure`
        // already waits out the closing socket (12 × 25 ms) before falling
        // back, which is why a press that rebinds the same port succeeds.
        let started = self.ensure();
        Ok(ApplyOutcome {
            applied: started,
            restarted: true,
            error: self.error(),
        })
    }

    /// Does one real dial through the kernel's own transport to `spec`.
    ///
    /// This is the Go `ProbeRoute` (`routes_pane.go`'s 测试连接) rebuilt on
    /// this side's client: a **fresh** `RoutePool` and one lease, i.e. DNS,
    /// TCP, TLS and `HELLO` exactly as a request would do them, then one
    /// `PING` for the round trip. It never touches the running listener:
    /// a probe is a question about a draft, and a draft must not disturb the
    /// tunnel that carries traffic.
    ///
    /// The dial rejects with the kernel's own error text (`tls handshake
    /// eof`, `connection closed by peer`, `remote error 1003: …`), which the
    /// panel prints verbatim — the Go panel's rule.
    ///
    /// # Why it resolves instead of blocking
    ///
    /// A dial's budget is ten seconds; running it in the JS call would freeze
    /// the window that has to show the result. The call returns a promise
    /// whose work runs on a **plain thread** that builds its own current-
    /// thread runtime — not the core's blocking pool, because the app's event
    /// loop is not tokio and `spawn_blocking` would need a runtime it does not
    /// have. The Go GUI's `probeAsync` returns a goroutine for the same reason.
    ///
    /// # Errors
    ///
    /// The call returns `Err` when the spec is invalid (before anything runs).
    /// The promise rejects with the kernel's message when the dial fails or
    /// the ping times out; a success resolves with the measurements.
    pub fn probe(&self, spec: RouteSpec) -> Result<Later<ProbeReport>, String> {
        let receiver = self.probe_channel(spec)?;
        Ok(Later::new(async move {
            receiver.await.map_err(|_| "探测已取消".to_owned())?
        }))
    }

    /// The promise's actual wiring: validate, dial on a thread of its own,
    /// and hand the result to a one-shot channel.
    ///
    /// Split out of `probe` so a test can drive the same thread hop and the
    /// same `run_probe` without `nsh`'s private `Later::into_future`: the
    /// test awaits this receiver, which is what the promise awaits.
    fn probe_channel(
        &self,
        spec: RouteSpec,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<ProbeReport, String>>, String> {
        let route = spec.checked_route()?;
        let listen = *self
            .listen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut cfg = r9842_client::Config::new(listen, route.server.clone());
        cfg.routes = vec![route];
        // A probe sends one request and measures the round trip. Replay is
        // irrelevant to it by construction: there is no second request with the
        // same key, and a stored response would measure a cache hit instead of
        // the path the probe exists to time.
        cfg.features = FeaturePolicy {
            delta: Toggle::On,
            downlink_zstd: Toggle::Off,
            resume: Toggle::Off,
            replay: Toggle::Off,
        };
        cfg.history_dir = self.history_dir();
        cfg.history_bytes = self.history_bytes();
        let (sender, receiver) = tokio::sync::oneshot::channel::<Result<ProbeReport, String>>();
        std::thread::Builder::new()
            .name("r9842-probe".to_owned())
            .spawn(move || {
                // `send` fails only when the caller dropped the promise
                // (a test that ended, a component that unmounted): the probe
                // still ran, and its result has nowhere to go.
                let _ = sender.send(run_probe(cfg, PROBE_DIAL_TIMEOUT));
            })
            .map_err(|error| format!("无法启动探测线程：{error}"))?;
        Ok(receiver)
    }

    /// The routes the kernel runs with, in configuration order (one copy).
    fn route_list(&self) -> Vec<RouteConfig> {
        self.routes
            .lock()
            .map(|routes| routes.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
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
        self.listen
            .lock()
            .map(|addr| addr.port())
            .unwrap_or_else(|poisoned| poisoned.into_inner().port())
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
            .map(|(route, _, _)| route.clone())
            .unwrap_or_default()
    }

    /// The kernel's own description of the last failed request
    /// (`tls handshake eof`, `all routes failed: …`), empty when none failed.
    ///
    /// This is what turns a bare `502` back into a diagnosis: the status code
    /// tells a caller the request did not get through, and this says why. The
    /// short observation only; the long explanation of a proxy-path failure is
    /// [`Self::last_failure_hint`].
    #[getter]
    pub fn last_failure(&self) -> String {
        self.stats
            .state()
            .last_failure
            .as_ref()
            .map(|failure| self.failure_line(failure))
            .unwrap_or_default()
    }

    /// The long explanation behind [`Self::last_failure`], empty when it has
    /// none.
    ///
    /// 诊断 prints it under the short line: a proxy path's possible causes
    /// and the order to verify them do not fit (and would not be honest) in a
    /// one-line column.
    #[getter]
    pub fn last_failure_hint(&self) -> String {
        self.stats
            .state()
            .last_failure
            .as_ref()
            .map(|(_, _, hint)| hint.clone())
            .unwrap_or_default()
    }

    /// `route: observation`, the panel's one-line failure.
    fn failure_line(&self, failure: &(String, String, String)) -> String {
        let (route, err, _) = failure;
        // The route is part of the message because with several routes
        // "handshake failed" does not say which one was tried, and the answer
        // that matters is which row to fix.
        if route.is_empty() {
            err.clone()
        } else {
            format!("{route}: {err}")
        }
    }

    /// The route ids the kernel was configured with, in order.
    ///
    /// With three routes these are the panel's three ids; with none the
    /// kernel's synthesized `["default"]`. The panel can tell "the kernel
    /// knows my rows" from "it invented one".
    pub fn route_ids(&self) -> Vec<String> {
        self.route_list().iter().map(|route| route.id.clone()).collect()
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

    /// Encoded request body bytes written to the tunnel, since this listener
    /// was created.
    ///
    /// The other end of the comparison `up_raw` starts: the `REQUEST` body
    /// payload, which is the same figure the server books as `up_wire` (#21),
    /// so `up_raw - up_wire` is the saving. It is 0 before a request completes
    /// — and 0 for the brief window of a request whose `Completed` event has
    /// not arrived — which the panel distinguishes by printing nothing rather
    /// than a zero.
    #[getter]
    pub fn up_wire(&self) -> u64 {
        self.stats.state().up_wire
    }

    /// The same totals over the **last hour**, summed from the record ring.
    ///
    /// A derived reading, not a counter: it walks the ring (`50` entries) and
    /// keeps completed requests whose own `time_ms` is inside the window. A
    /// client that sent more than 50 requests in the hour reports the 50 it
    /// kept; the panel's caption says so instead of implying a full hour was
    /// counted.
    #[getter]
    pub fn last_hour(&self) -> TotalsView {
        let state = self.stats.state();
        Accumulator::window_totals(&state.recent, now_millis(), 60 * 60 * 1000)
    }

    /// The recent requests, newest first: the panel's evidence stream.
    ///
    /// Bounded by [`RECENT_CAPACITY`]. A `Vec` of `RecordView`s rather than an
    /// iterator: the panel reads the whole list each refresh, and a list of
    /// ≤50 plain objects is cheap to copy across the bridge.
    pub fn recent(&self) -> Vec<RecordView> {
        self.stats.state().recent.iter().cloned().collect()
    }

    /// Plaintext response bytes delivered downstream by completed requests.
    #[getter]
    pub fn down_raw(&self) -> u64 {
        self.stats.state().down_raw
    }

    /// Tunnel bytes consumed for responses, since this listener was created.
    ///
    /// The footer's downlink rate is the difference of this counter between
    /// two samples (the Go panel's `sampleStats`): a live rate read off
    /// cumulative tunnel bytes, not off the bounded record ring.
    #[getter]
    pub fn down_wire(&self) -> u64 {
        self.stats.state().down_wire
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
    /// A requested port is an address the app promises to hold. The handover
    /// from a stop/apply or a replaced app can leave the previous socket
    /// closing for a moment, so an `AddrInUse` is retried for up to 2 s; a
    /// free port is bound on the first attempt. If it is still held after the
    /// retries, the start fails with a visible reason and the listener stays
    /// stopped. It never silently asks the OS for an ephemeral port: that
    /// would let the panel display one address while a client reaches another
    /// process on the fixed one.
    fn ensure(&self) -> bool {
        let mut slot = match self.handle.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.is_some() {
            return true;
        }
        let requested = *self
            .listen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // One copy of the configuration this start loads: `apply` may replace
        // it while this runs, and one start must run one configuration,
        // not a mix of an old listen address with new routes.
        let routes = self.route_list();
        let history_bytes = self.history_bytes();
        let upstream = routes
            .iter()
            .find(|route| route.enabled)
            .or_else(|| routes.first())
            .map(|route| route.server.clone())
            .unwrap_or_else(|| "127.0.0.1:28443".to_owned());
        let addr = requested;
        let mut last_error = None;
        // A requested port is retried across a short handover window (a
        // previous listener may still be closing, or the replaced app may
        // still be exiting after an upgrade). A non-address-in-use failure
        // (permission, invalid address) fails at once. Port 0 means "let the
        // OS choose" and is attempted once.
        //
        // The listener releases its socket before draining in-flight
        // connections (`HttpListener::serve`), so an ordinary stop/apply
        // rebinds immediately; the 2 s window covers process replacement.
        const RETRY_MS: u64 = 25;
        const RETRIES: u8 = 80;
        let attempts: u8 = if requested.port() == 0 { 0 } else { RETRIES };
        for attempt in 0..=attempts {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(RETRY_MS));
            }
            let mut cfg = r9842_client::Config::new(addr, upstream.clone());
            cfg.routes = routes.clone();
            // The delta layer on, which is what this panel exists to show.
            //
            // Without it every request is `identity` — delta defaults to
            // `Toggle::Off` — and the figure the maintainer asked for ("how many
            // bytes did the tunnel save") would be structurally impossible to
            // produce: a panel that can only ever show `identity` is a panel
            // about a passthrough socket. `dcz2` needs a history directory to
            // pick a base from (`FeaturePolicy::validate` rejects `delta = On`
            // without one), so this sets both.
            //
            // Downlink zstd stays off: it changes `down_wire`, which this
            // screen does not headline, and leaving it on would make the
            // response half of a row differ for no gain the panel shows.
            //
            // Resume is on for the same reason the server retains: a
            // mid-stream cut is recoverable, and the GUI must not be the one
            // client that never asks. See `live_features`.
            //
            // Replay is on, which is the maintainer's requirement ("可选功能，在设置
            // 默认开启"). It is a plugin whose per-request flag is set only
            // when the *server* offers the bit back, so a deployment without it
            // costs nothing and never rejects the request.
            cfg.features = live_features();
            cfg.history_dir = self.history_dir();
            cfg.history_bytes = history_bytes;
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
                    return true;
                }
                // Retry only while the address is in use (a closing socket
                // or an old instance on its way out). Other bind failures
                // are final.
                Err(error) => {
                    let in_use = matches!(
                        &error,
                        r9842_client::ClientError::Bind { source, .. }
                            if source.kind() == std::io::ErrorKind::AddrInUse
                    );
                    last_error = Some(error.to_string());
                    if !in_use {
                        break;
                    }
                }
            }
        }
        self.failures.fetch_add(1, Ordering::Relaxed);
        let error = if requested.port() != 0
            && last_error
                .as_deref()
                .is_some_and(|e| e.contains("in use") || e.contains("AddrInUse"))
        {
            format!(
                "端口 {} 已被占用，未启动：请退出另一个 reply9842 实例后重试",
                requested
            )
        } else {
            last_error.unwrap_or_else(|| "内核没有绑定监听端口".to_owned())
        };
        if let Ok(mut slot) = self.error.lock() {
            *slot = Some(error);
        }
        false
    }

    /// The `Host` the kernel forwards upstream: the first enabled route's
    /// tunnel authority, so it agrees with the route a request is sent to.
    ///
    /// Kept out of the start path (which copies the whole configuration once)
    /// for callers that only want the host, and for the tests' clarity.
    #[allow(dead_code)]
    fn upstream_host(&self) -> String {
        let routes = self.route_list();
        routes
            .iter()
            .find(|route| route.enabled)
            .or_else(|| routes.first())
            .map(|route| route.server.clone())
            .unwrap_or_else(|| "127.0.0.1:28443".to_owned())
    }

    /// Where the delta layer keeps its base history.
    ///
    /// `$HOME/.r9842-rs/gui-history`, beside the CLI's own
    /// `$HOME/.r9842-rs/history` but **not** the same directory: the two
    /// clients are separate processes with separate budgets, and sharing a
    /// FIFO-evicting store would let one client's writes evict the other's
    /// bases. A missing `$HOME` degrades to the temp directory, the same
    /// fallback `r9842-cli`'s `default_history_dir` uses; a directory that
    /// cannot be created simply leaves `DiskHistory::open` with no store
    /// (`Engine::open_history` treats that as "no baseline", and requests
    /// still complete as identity).
    ///
    /// The kernel validates only that the path is non-empty; it is this
    /// module's job to name a writable place, because a bare `""` would be
    /// rejected at `spawn` and the panel would report a failed start instead
    /// of a client.
    fn history_dir(&self) -> std::path::PathBuf {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        match home {
            Some(home) => home.join(".r9842-rs").join("gui-history"),
            None => std::env::temp_dir().join("r9842-gui-history"),
        }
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

/// Parses the panel's 监听地址 field into the address a start would bind.
///
/// Accepts `host:port` where the host is `127.0.0.1`, `0.0.0.0` or `localhost`
/// — the three a local HTTP entry point is ever given — and resolves
/// `localhost` to IPv4, because the kernel binds a `SocketAddr` and a name
/// that resolved differently on two systems would make the fixed port a
/// promise this app cannot keep. A `0` port asks the OS for one, which is what
/// the kernel does anyway; anything else must be the app's real port.
///
/// # Errors
///
/// A sentence naming what is wrong, for the row's own message rather than a
/// generic "invalid address".
fn parse_listen(text: &str) -> Result<SocketAddr, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("监听地址不能为空，例如 127.0.0.1:18901".to_owned());
    }
    let (host, port) = trimmed
        .rsplit_once(':')
        .ok_or_else(|| format!("监听地址要写成 host:port，收到 {trimmed:?}"))?;
    let port: u16 = port
        .parse()
        .map_err(|_| format!("监听地址的端口不是 0–65535 的数字：{port:?}"))?;
    let ip = match host.trim() {
        "127.0.0.1" => std::net::Ipv4Addr::LOCALHOST,
        "0.0.0.0" => std::net::Ipv4Addr::UNSPECIFIED,
        // `localhost` is the one name this app accepts, and it means IPv4 here
        // for the reason in the doc above.
        "localhost" => std::net::Ipv4Addr::LOCALHOST,
        other => {
            return Err(format!(
                "监听地址只支持 127.0.0.1 / 0.0.0.0 / localhost，收到 {other:?}"
            ));
        }
    };
    Ok(SocketAddr::new(std::net::IpAddr::V4(ip), port))
}

/// One real probe of `cfg`'s single route, on a runtime of its own.
///
/// Built exactly like the CLI's startup `probe_tunnel` (`r9842-cli`): a fresh
/// `RoutePool` (no listener, no request path), one `take` that performs DNS,
/// TCP, TLS with ALPN and `HELLO`, then a `PING` for the round trip. The
/// session is released not-reusable, so a probe never seeds a pool a request
/// could later use.
///
/// Returns the measurements, or the kernel's own error text — the Go
/// `ProbeRoute`'s `explainDialErr` rule: the message is the diagnosis, and the
/// panel prints it verbatim rather than mapping it to a friendlier sentence
/// that would hide which layer failed.
fn run_probe(cfg: r9842_client::Config, dial_budget: Duration) -> Result<ProbeReport, String> {
    // 探测是「试着连一下」，与「这条线路参与选路」是两件事。
    //
    // `normalize` 要求至少一条 enabled，因为它校验的是**选路配置是否可用**。
    // 但测试一条停用的线路是最常见的动作（「它停用着，先测一下通不通」），
    // 而这条线路恰是本次探测唯一的一条——不置 enabled 就会得到
    // `at least one route must be enabled`，把「测试连接」变成一个对停用线路
    // 永远失败的功能。所以把被探测的那条临时置为 enabled：只影响本次探测的
    // cfg，既不碰内核持有的配置，也不让「不参与选路」变成「不可探测」。
    let mut cfg = cfg;
    if let Some(route) = cfg.routes.first_mut() {
        route.enabled = true;
    }
    // `spawn` normalizes (and would reject an invalid configuration);
    // the probe does the same so the `HELLO` it sends is the one a real start
    // would send, and a bad `delta = On` policy fails here with the kernel's
    // own words rather than silently probing with the layer off.
    let cfg = cfg
        .normalize()
        .map_err(|error| format!("探测配置无效：{error}"))?;
    let route = cfg
        .routes
        .first()
        .cloned()
        .ok_or_else(|| "没有可测试的线路".to_owned())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("无法建立探测用的运行时：{error}"))?;
    let result = runtime.block_on(async move {
        if matches!(route.target, r9842_client::RouteTarget::Service { .. }) {
            let probe = r9842_client::service::probe(&route, &cfg, dial_budget)
                .await
                .map_err(|error| format!("HTTPS 握手到 {} 失败：{error}", route.server))?;
            return Ok(ProbeReport {
                protocol: probe.protocol,
                handshake_ms: probe.handshake_ms,
                rtt_ms: probe.rtt_ms,
                transport: probe.transport,
                dcz2: false,
            });
        }
        let pool = r9842_client::tunnel::RoutePool::with_limits(1, dial_budget);
        let start = Instant::now();
        let mut leased = pool
            .take(&route, &cfg, dial_budget)
            .await
            .map_err(|error| format!("隧道握手到 {} 失败：{error}", route.server))?;
        let handshake_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        // The ALPN is required by the transport (`r9842-transport::ALPN`), so a
        // session that exists negotiated it: the protocol label and the dcz2
        // bit are readings of this handshake, not promises copied from
        // configuration. The bits are compared numerically so this module does
        // not need the wire crate's types.
        let transport = leased.transport.to_owned();
        let dcz2 = leased.session.features().bits() & DELTA_BIT != 0;
        let pong_start = Instant::now();
        let ping = leased.session.ping(1).await;
        let rtt_ms = u64::try_from(pong_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        // A probe's session is never reused: it proved reachability, and its
        // `PING` state says nothing about a request's. Detach it either way.
        leased.release(false);
        ping.map_err(|error| {
            format!("握手成功（{handshake_ms} ms）但 PING 失败：{error}")
        })?;
        Ok::<ProbeReport, String>(ProbeReport {
            protocol: PROTOCOL_LABEL.to_owned(),
            handshake_ms,
            rtt_ms,
            transport,
            dcz2,
        })
    });
    runtime.shutdown_timeout(Duration::from_millis(0));
    result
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

    /// The maintainer's three measured requests through the Rust chain
    /// (2026-12-06): the numbers the panel's headline has to reproduce.
    ///
    /// `raw`, `wire`, `encoding`, `reused` — as the kernel's own `Record`
    /// carried them.
    const MEASURED: [(u64, u64, &str, u64); 3] = [
        (103_883, 38_244, "zstd", 0),
        (103_883, 1_801, "dcz2", 81_920),
        (112_793, 5_448, "dcz2", 86_016),
    ];

    fn measured(route: &str, index: usize) -> Record {
        let (up_raw, up_wire, encoding, reused) = MEASURED[index];
        Record {
            route: route.to_owned(),
            request_encoding: encoding,
            up_raw,
            up_wire,
            delta_reused_bytes: reused,
            ..Record::default()
        }
    }

    /// The accumulator keeps both byte ends, and the sum is the saving.
    ///
    /// The panel's headline is `sum(up_raw) - sum(up_wire)`; the accumulator
    /// is where those two sums come from, and a single field missing would
    /// make the figure a coincidence rather than a reading.
    #[test]
    fn the_accumulator_keeps_both_byte_ends_and_their_sum() {
        let stats = Accumulator::new(&["x".to_owned()]);
        for index in 0..MEASURED.len() {
            stats.emit(&Event::Completed {
                record: measured("x", index),
            });
        }
        let state = stats.state();
        assert_eq!(state.completed, 3);
        assert_eq!(state.up_raw, 103_883 + 103_883 + 112_793);
        assert_eq!(state.up_wire, 38_244 + 1_801 + 5_448);
        // 320,559 in, 45,493 out: the saving is the difference, and it is
        // positive — the case the headline prints as 省下.
        assert_eq!(state.up_raw - state.up_wire, 275_066);
    }

    /// A failed attempt is in the stream and in neither total.
    #[test]
    fn a_failed_request_is_stream_evidence_and_not_bytes() {
        let stats = Accumulator::new(&["x".to_owned()]);
        stats.emit(&Event::Completed {
            record: measured("x", 1),
        });
        // `Failed.up_raw` is the size the client meant to send. Counting it
        // would credit a saving to traffic that never left.
        stats.emit(&Event::Failed {
            record: Record {
                route: "x".to_owned(),
                up_raw: 103_883,
                err: "tls handshake eof".to_owned(),
                ..Record::default()
            },
        });
        let state = stats.state();
        assert_eq!(state.failed, 1);
        assert_eq!(state.up_raw, 103_883, "only the completed request counts");
        assert_eq!(state.up_wire, 1_801);
        // Both are in the ring, newest first, so the screen can show the
        // failed attempt with its reason beside the ones that worked.
        assert_eq!(state.recent.len(), 2);
        assert!(!state.recent[0].ok, "the failure is newest");
        assert_eq!(state.recent[0].err, "tls handshake eof");
        assert!(state.recent[1].ok);
        assert_eq!(state.recent[1].request_encoding, "dcz2");
        assert_eq!(state.recent[1].delta_reused_bytes, 81_920);
    }

    /// The ring keeps the newest 50 and drops the rest, oldest first.
    #[test]
    fn the_ring_keeps_the_last_fifty_requests() {
        let stats = Accumulator::new(&["x".to_owned()]);
        for id in 0..60u64 {
            stats.emit(&Event::Completed {
                record: Record {
                    request_id: id,
                    route: "x".to_owned(),
                    up_raw: 10,
                    up_wire: 10,
                    time_ms: 1_700_000_000_000 + id,
                    ..Record::default()
                },
            });
        }
        let state = stats.state();
        // The totals are unbounded — they are the app's run, not the ring.
        assert_eq!(state.completed, 60);
        assert_eq!(state.recent.len(), RECENT_CAPACITY);
        // Newest first: 59 at the head, 10 at the tail. The oldest ten
        // (0..=9) fell off.
        assert_eq!(state.recent[0].request_id, 59);
        assert_eq!(state.recent[RECENT_CAPACITY - 1].request_id, 10);
    }

    /// The hour window sums the ring by its own timestamps, not by order.
    #[test]
    fn the_hour_window_sums_only_the_last_hour() {
        let stats = Accumulator::new(&["x".to_owned()]);
        let now = 1_700_000_000_000u64;
        // One request 90 minutes old, one 30 minutes old, one just now. Only
        // the latter two are inside the hour.
        for (age_ms, up_raw, up_wire) in [
            (90 * 60 * 1000u64, 100_000u64, 2_000u64),
            (30 * 60 * 1000, 50_000, 1_000),
            (0, 10_000, 500),
        ] {
            stats.emit(&Event::Completed {
                record: Record {
                    route: "x".to_owned(),
                    time_ms: now - age_ms,
                    up_raw,
                    up_wire,
                    ..Record::default()
                },
            });
        }
        let state = stats.state();
        let window = Accumulator::window_totals(&state.recent, now, 60 * 60 * 1000);
        assert_eq!(window.requests, 2, "the 90-minute-old request is outside");
        assert_eq!(window.up_raw, 60_000);
        assert_eq!(window.up_wire, 1_500);
        // The all-time total still has all three: the window is a reading of
        // the same evidence, not a replacement for it.
        assert_eq!(state.up_raw, 160_000);
    }

    /// An `identity` request reports the plaintext figure on both ends, and
    /// the accumulator keeps them **unclamped** in both directions.
    ///
    /// Under payload accounting (#21) the client's `up_wire` is the `REQUEST`
    /// body payload, so an identity request has `up_wire == up_raw`. The
    /// larger-wire case is no longer produced by this client; what must not
    /// change is that the accumulator is a pure sum — a record with a larger
    /// wire figure would still be carried through rather than clamped, because
    /// the reading comes from the kernel and the panel's job is to report it.
    #[test]
    fn identity_totals_are_the_plaintext_and_are_not_clamped() {
        let stats = Accumulator::new(&["x".to_owned()]);
        stats.emit(&Event::Completed {
            record: Record {
                route: "x".to_owned(),
                request_encoding: "identity",
                up_raw: 72,
                up_wire: 72,
                ..Record::default()
            },
        });
        let state = stats.state();
        assert_eq!(state.up_raw, 72);
        assert_eq!(
            state.up_wire, 72,
            "an identity body's payload is its plaintext"
        );
        assert_eq!(state.up_raw as i64 - state.up_wire as i64, 0);
        // The sum is unclamped: a wire figure above the raw one would survive
        // as a negative difference, not be flattened to zero.
        let negative = Accumulator::new(&["x".to_owned()]);
        negative.emit(&Event::Completed {
            record: Record {
                route: "x".to_owned(),
                request_encoding: "identity",
                up_raw: 72,
                up_wire: 338,
                ..Record::default()
            },
        });
        let state = negative.state();
        assert_eq!(state.up_wire, 338);
        assert_eq!(state.up_raw as i64 - state.up_wire as i64, -266);
    }

    /// The delta layer is on for every start, and the history directory is
    /// the one this module names.
    ///
    /// A regression guard on the whole point of the panel: `FeaturePolicy`
    /// defaults to all-off, and a start that forgot it would run a passthrough
    /// client whose every row reads `identity` — a screen about saving bytes
    /// that structurally cannot save any.
    #[test]
    fn every_start_runs_with_the_delta_layer_on() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        assert!(listener.running(), "{:?}", listener.error());
        let dir = listener.history_dir();
        assert!(
            dir.ends_with(".r9842-rs/gui-history"),
            "the delta history must be this app's own directory: {dir:?}"
        );
        assert_eq!(HISTORY_BYTES, 64 * 1024 * 1024);
        listener.stop();
    }

    /// The live listener must ask for retention/resume.
    ///
    /// The GUI used to run with `resume: Off` while delta and replay were on.
    /// The server still retained (replay asked for it), but the client never
    /// set `RESUME_ENABLED`, so a mid-stream cut could not be continued: the
    /// resume loop returned at its first guard and the reply was truncated.
    /// This pins the policy that fixes that, without depending on a network.
    #[test]
    fn every_live_start_asks_for_resume() {
        let features = live_features();
        assert_eq!(features.resume, Toggle::On);
        assert_eq!(features.delta, Toggle::On);
        assert_eq!(features.replay, Toggle::On);
        assert_eq!(features.downlink_zstd, Toggle::Off);
    }

    #[test]
    fn an_event_lands_only_under_its_own_route() {
        // The regression this exists for: with no routes the kernel invents
        // one "default" route and all three rows show the same aggregate.
        let stats = Accumulator::new(&[
            "默认线路".to_owned(),
            "直达443".to_owned(),
            "代理".to_owned(),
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
        assert_eq!(stats.state().routes["代理"].completed, 0);
        assert_eq!(stats.state().routes["代理"].failed, 0);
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
                spec("代理", "127.0.0.1:3", "proxy"),
            ]),
            None,
        );
        assert!(listener.running());
        assert_eq!(
            listener.route_ids(),
            vec!["默认线路", "直达443", "代理"],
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
        assert_eq!(listener.route_carried("代理".to_owned()), 0);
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
        let mut proxy_route = spec("代理", "127.0.0.1:3", "proxy");
        proxy_route.proxy = None;
        let listener = Listener::new(Some(vec![proxy_route]), None);
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.route_ids(), vec!["代理"]);
        listener.stop();
    }

    /// The shipped deployment's shape: `server` is an IP address, the SNI is
    /// the certificate's name, and verification is off (the test server's
    /// certificate is self-signed; the shipped server's is not).
    ///
    /// This is the regression the acceptance run exposed: with only
    /// `server`/`proxy`/`enabled` passed, the kernel defaulted the SNI to the
    /// host part of `server` (`198.51.100.10`), which the server's certificate
    /// does not cover, so every attempt failed with `tls handshake eof`
    /// downstream as a 502. The spec's `server_name`/`insecure` must reach
    /// `RouteConfig`, or the panel can configure a route it cannot dial.
    #[test]
    fn a_spec_s_server_name_and_insecure_reach_the_kernel_route() {
        let mut shipped = spec("IP 直连", "198.51.100.10:28443", "direct");
        shipped.server_name = Some("tunnel.example.com".to_owned());
        shipped.insecure = Some(true);
        let route = shipped.to_route().expect("a valid spec");
        assert_eq!(route.server, "198.51.100.10:28443");
        assert_eq!(
            route.server_name.as_deref(),
            Some("tunnel.example.com"),
            "the SNI must be the certificate's name, not the IP"
        );
        assert!(route.insecure, "the spec's verification switch must reach the kernel");
        // And the kernel's own view agrees: `sni()` prefers `server_name`.
        assert_eq!(route.sni().unwrap(), "tunnel.example.com");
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
        // No long explanation for an ordinary dial error.
        assert_eq!(listener.last_failure_hint(), "");
        listener.stop();
    }

    /// A proxy-path failure's long explanation reaches 诊断 without the
    /// 56-point row ever printing it.
    ///
    /// `Record::err` is the short observation, `Record::err_hint` is the
    /// multi-cause paragraph; the panel's two getters must hand each to the
    /// place that can show it.
    #[test]
    fn a_proxy_failures_long_hint_is_reported_apart_from_its_short_line() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        listener.stats.emit(&Event::Failed {
            record: Record {
                route: "x".to_owned(),
                err: "proxy CONNECT to 198.51.100.10:28443 succeeded, but no TLS handshake \
                      followed (TLS handshake timed out after 5s)"
                    .to_owned(),
                err_hint: "CONNECT 200 only says the proxy accepted the request; it does not \
                           prove the flow reached the target. Check in this order: (1) dial the \
                           same target with a direct route; ..."
                    .to_owned(),
                ..Record::default()
            },
        });
        let short = listener.last_failure();
        assert!(short.starts_with("x: proxy CONNECT to 198.51.100.10:28443"), "{short}");
        assert!(
            !short.contains("Check in this order"),
            "the row's line must not carry the long paragraph: {short}"
        );
        let hint = listener.last_failure_hint();
        assert!(hint.contains("Check in this order: (1) dial the same target"), "{hint}");
        listener.stop();
    }

    /// A taken fixed port is a failed start with a visible reason; the
    /// listener must not silently bind an ephemeral port.
    ///
    /// A second instance on another port would display one address while a
    /// client pointed at the fixed port reached the other process. The
    /// kernel's bind error is surfaced instead, and the panel stays truthful:
    /// port 0 (not bound), the requested port readable, and a reason naming
    /// the conflict.
    #[test]
    fn a_taken_port_fails_with_its_reason_instead_of_an_ephemeral_fallback() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let taken = held.local_addr().expect("a bound addr").port();
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), Some(taken));
        assert!(!listener.running(), "the requested port is held by someone else");
        assert_eq!(listener.port(), 0, "no ephemeral port may be bound");
        assert_eq!(listener.address(), "", "no address is claimed while stopped");
        assert_eq!(listener.listen_port(), taken, "the requested port is still reported");
        assert_eq!(listener.listen_address(), format!("127.0.0.1:{taken}"));
        assert_eq!(listener.failures(), 1);
        assert!(listener.error().contains("已被占用"), "{:?}", listener.error());
        listener.stop();
    }

    /// When the requested port is free, it is the one bound on the first
    /// attempt, with no fallback to report.
    #[test]
    fn a_free_requested_port_is_bound() {
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let port = probe.local_addr().expect("a bound addr").port();
        drop(probe);
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), Some(port));
        assert!(listener.running(), "{:?}", listener.error());
        assert_eq!(listener.port(), port);
        assert_eq!(listener.address(), format!("127.0.0.1:{port}"));
        listener.stop();
    }

    // -----------------------------------------------------------------
    // The configuration is writable: apply really changes what the kernel
    // is configured with, which is the defect the maintainer reported.
    // -----------------------------------------------------------------

    /// The maintainer's complaint in one test: 「设置页面没对啊，我改不了设置」.
    ///
    /// An edit that reaches `apply` must be the configuration the kernel
    /// **runs**, and the readback must be the edited values — not the app's
    /// defaults, not the draft the inputs held. This asserts all three
    /// routes' fields, because the panel's rows edit `server`, `serverName`,
    /// `proxy` and `enabled` independently.
    #[test]
    fn an_apply_changes_the_configuration_the_kernel_runs_with() {
        let listener = Listener::new(Some(vec![spec("IP 直连", "127.0.0.1:1", "direct")]), None);
        assert!(listener.running(), "{:?}", listener.error());

        let edited = vec![
            RouteSpec {
                server_name: Some("tunnel.example.com".to_owned()),
                server: "198.51.100.10:28443".to_owned(),
                ..spec("IP 直连", "198.51.100.10:28443", "direct")
            },
            RouteSpec {
                proxy: Some("http://127.0.0.1:3128".to_owned()),
                enabled: Some(false),
                ..spec("代理", "198.51.100.10:28443", "proxy")
            },
        ];
        let outcome = listener
            .apply(edited, None, None)
            .expect("an editable configuration");
        assert!(outcome.applied, "the apply must take effect: {outcome:?}");
        assert!(outcome.restarted, "a running listener is restarted");
        assert!(listener.running(), "{:?}", listener.error());

        let active = listener.active_routes();
        assert_eq!(active.len(), 2, "the new list, not the old one");
        assert_eq!(active[0].id, "IP 直连");
        assert_eq!(active[0].server, "198.51.100.10:28443", "the edited server is what the kernel holds");
        assert_eq!(active[0].server_name.as_deref(), Some("tunnel.example.com"));
        assert!(active[0].enabled);
        assert_eq!(active[1].id, "代理");
        assert_eq!(active[1].proxy.as_deref(), Some("http://127.0.0.1:3128"));
        assert!(!active[1].enabled, "the switch reaches the kernel too");
        // And the ids are what the panel reads back for its rows and counters.
        assert_eq!(listener.route_ids(), vec!["IP 直连", "代理"]);
        // The port survived the restart: a fixed address that moved on every
        // apply would be a new address for every client pointing at it.
        assert!(listener.port() > 0);
        listener.stop();
    }

    /// A renamed route is the new id the kernel knows, and its zero counters
    /// are the truth (it never carried anything), not a missing row.
    #[test]
    fn a_renamed_route_gets_a_zero_row_in_the_accumulator() {
        let listener = Listener::new(Some(vec![spec("旧名", "127.0.0.1:1", "direct")]), None);
        listener.stats.emit(&Event::Completed {
            record: record("旧名", 100, 200),
        });
        assert_eq!(listener.route_carried("旧名".to_owned()), 0);
        assert_eq!(listener.route_completed("旧名".to_owned()), 1);

        listener
            .apply(vec![spec("新名", "127.0.0.1:2", "direct")], None, None)
            .expect("a valid rename");
        assert_eq!(listener.route_ids(), vec!["新名"]);
        assert_eq!(
            listener.route_completed("新名".to_owned()),
            0,
            "the renamed route never carried anything"
        );
        // The run's totals are the app's, not one configuration's: they stay.
        assert_eq!(listener.requests_completed(), 1);
        listener.stop();
    }

    /// The listen address is editable, and a stopped listener takes the new
    /// one on the next start.
    ///
    /// The address is the one field the Go panel also has, and the reason it
    /// needs a restart: a running kernel holds its socket. The apply while
    /// stopped therefore records the edit and says `restarted: false`, which
    /// is the honest answer — nothing was running to restart.
    #[test]
    fn an_apply_while_stopped_records_the_new_listen_address() {
        let free = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let port = free.local_addr().expect("a bound addr").port();
        drop(free);
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), Some(port));
        listener.stop();

        let outcome = listener
            .apply(
                vec![spec("x", "127.0.0.1:1", "direct")],
                Some(format!("127.0.0.1:{port}")),
                None,
            )
            .expect("a valid listen address");
        assert!(outcome.applied);
        assert!(!outcome.restarted, "nothing ran to restart");
        assert_eq!(listener.listen_address(), format!("127.0.0.1:{port}"));
        assert_eq!(listener.listen_port(), port);
        // The next start binds the edited address. A stop drops its handle on
        // another thread, so retry briefly, as the panel's press would.
        let mut started = false;
        for _ in 0..50 {
            if listener.start() {
                started = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(started, "{:?}", listener.error());
        assert_eq!(listener.port(), port);
        listener.stop();
    }

    /// A malformed listen address is refused with a sentence that names it,
    /// and the running kernel is untouched.
    #[test]
    fn a_bad_listen_address_is_refused_and_the_kernel_keeps_running() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        assert!(listener.running());
        let error = listener
            .apply(
                vec![spec("x", "127.0.0.1:1", "direct")],
                Some("127.0.0.1:not-a-port".to_owned()),
                None,
            )
            .expect_err("a port that is not a number");
        assert!(error.contains("端口"), "the message names the port: {error}");
        assert!(listener.running(), "a refused edit must not stop the kernel");
        assert_eq!(listener.listen_address(), "127.0.0.1:0");
        listener.stop();
    }

    /// An invalid route refuses before anything changes: the panel keeps the
    /// user's edit, and the kernel keeps running with the old configuration.
    ///
    /// This is the one ordering that matters for safety: 「立即应用」 must
    /// never take the tunnel down for a configuration that will be rejected.
    #[test]
    fn an_invalid_route_is_refused_before_the_kernel_is_touched() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        let before = listener.active_routes();

        let no_server = vec![spec("x", "", "direct")];
        assert!(listener.apply(no_server, None, None).is_err());

        let duplicates = vec![spec("x", "127.0.0.1:1", "direct"), spec("x", "127.0.0.1:2", "direct")];
        let error = listener.apply(duplicates, None, None).expect_err("a duplicate id");
        assert!(error.contains("已有一条线路"), "{error}");

        let all_disabled = vec![RouteSpec {
            enabled: Some(false),
            ..spec("x", "127.0.0.1:1", "direct")
        }];
        let error = listener.apply(all_disabled, None, None).expect_err("no enabled route");
        assert!(error.contains("至少要启用一条"), "{error}");

        let empty: Vec<RouteSpec> = Vec::new();
        assert!(listener.apply(empty, None, None).is_err());

        // Nothing changed: same routes, same socket, still running.
        assert!(listener.running());
        assert_eq!(
            listener.active_routes().iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
            before.iter().map(|r| r.id.clone()).collect::<Vec<_>>()
        );
        assert_eq!(listener.route_ids(), vec!["x"]);
        listener.stop();
    }

    /// The history budget is configuration too: an applied value is what the
    /// kernel's next start enforces, and the panel's readback says so.
    #[test]
    fn an_apply_changes_the_history_budget() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        assert_eq!(listener.history_bytes(), HISTORY_BYTES);
        listener
            .apply(
                vec![spec("x", "127.0.0.1:1", "direct")],
                None,
                Some(32 * 1024 * 1024),
            )
            .expect("a budget");
        assert_eq!(listener.history_bytes(), 32 * 1024 * 1024);
        listener
            .apply(vec![spec("x", "127.0.0.1:1", "direct")], None, None)
            .expect("an apply that keeps the budget");
        assert_eq!(
            listener.history_bytes(),
            32 * 1024 * 1024,
            "an absent budget keeps the applied one, not the compile-time default"
        );
        listener.stop();
    }

    // -----------------------------------------------------------------
    // 测试连接: one real dial, through the kernel's own transport
    // -----------------------------------------------------------------

    /// A wire-v3 test server kept alive for one test.
    ///
    /// `handle` and `runtime` are held, not read: they are what keeps the
    /// accept loop alive for the test's duration, and dropping either would
    /// stop the server the probe is about to dial.
    struct LiveServer {
        addr: SocketAddr,
        #[allow(dead_code)]
        handle: r9842_testserver::TestServerHandle,
        /// **Multi-threaded on purpose**: the probe blocks the test's thread
        /// inside a runtime of its own, and a current-thread runtime would
        /// never poll the accept loop while that happens (the first version
        /// of this test timed out at the TLS handshake for exactly that
        /// reason). Worker threads run the server independently of the
        /// caller.
        #[allow(dead_code)]
        runtime: tokio::runtime::Runtime,
    }

    /// Starts the repository's own wire-v3 test server on a free loopback
    /// port, with its accept loop running on the runtime's workers.
    ///
    /// The certificate covers `localhost` **and** `tunnel.example.com`, which
    /// lets a test present the SNI the product's route uses; the client skips
    /// verification (`insecure`), because the test certificate is self-signed.
    fn start_test_server() -> LiveServer {
        use r9842_testserver::{ServerOptions, TestServer};
        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "tunnel.example.com".to_owned(),
        ])
        .expect("a self-signed certificate");
        let cert_pem = cert.cert.pem();
        let key_pem = cert.key_pair.serialize_pem();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a server runtime");
        // `spawn` starts the workers; without it, a multi-thread runtime has
        // no thread polling its tasks until `block_on` is called, and the
        // `start` future below would be the last thing it ever runs.
        runtime.spawn(async { std::future::pending::<()>().await });
        let handle = runtime
            .block_on(async {
                TestServer::start(
                    ("127.0.0.1", 0),
                    cert_pem.as_bytes(),
                    key_pem.as_bytes(),
                    "http://127.0.0.1:1",
                    ServerOptions::default(),
                )
                .await
            })
            .expect("the test server starts");
        LiveServer {
            addr: handle.local_addr(),
            handle,
            runtime,
        }
    }

    /// A probe against a **disabled** route still dials it.
    ///
    /// The maintainer's report: 「连接测试不应该要求一定启用」 — a route switched off
    /// still has to be testable, because "is this edit right?" is a question
    /// about a draft, not about whether the route takes part in selection.
    /// Before this, `run_probe` handed `normalize` a one-route config with
    /// `enabled: false`, and `normalize` rejects a list with no enabled route
    /// (`at least one route must be enabled`) — so 测试连接 on a disabled route
    /// always failed with a configuration error that named neither the route
    /// nor the dial. This is the regression test for that path: the same live
    /// test server as the enabled case, with `enabled: false`.
    #[test]
    fn probing_a_disabled_route_still_dials_it() {
        let server = start_test_server();
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        let mut tunnel = spec("停用的隧道", &format!("{}", server.addr), "direct");
        tunnel.server_name = Some("tunnel.example.com".to_owned());
        tunnel.insecure = Some(true);
        tunnel.enabled = Some(false);
        let report = listener
            .probe_blocking(tunnel)
            .expect("a disabled route is still dialable");
        assert_eq!(report.protocol, "reply9842/3");
        assert!(report.rtt_ms < 10_000, "a round trip to loopback is fast");
        // The kernel's own configuration is untouched: the probe asked a
        // question about a draft, and a draft never changes what the kernel
        // selects between.
        assert!(listener.running());
        assert!(
            listener.active_routes().iter().all(|route| route.id == "x"),
            "the probe must not add its route to the kernel's configuration"
        );
        drop(server);
        listener.stop();
    }

    /// A probe against the real test server reports real measurements, and
    /// the protocol the peer negotiated.
    ///
    /// This is the button's whole premise: the numbers are one dial's elapsed
    /// times, so a test asserts them against a live peer rather than against
    /// a stub this module wrote.
    #[test]
    fn a_probe_reports_a_real_handshake_and_round_trip() {
        let server = start_test_server();
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        let mut tunnel = spec("IP 直连", &format!("{}", server.addr), "direct");
        tunnel.server_name = Some("tunnel.example.com".to_owned());
        tunnel.insecure = Some(true);
        let report = listener
            .probe_blocking(tunnel)
            .expect("the test server answers");
        assert_eq!(report.protocol, "reply9842/3");
        assert_eq!(report.transport, "tcp");
        // The test server advertises DELTA|DOWNLINK_ZSTD|RESUME and this
        // client asks for DELTA: the intersection is a real negotiation.
        assert!(report.dcz2, "the test server and this client agree on dcz2");
        assert!(report.rtt_ms < 10_000, "a round trip to loopback is fast");
        // The probe is a fresh dial: the running listener's socket is
        // untouched, and it is still listening.
        assert!(listener.running());
        assert!(listener.port() > 0);
        drop(server);
        listener.stop();
    }

    /// The **promise** path resolves with the same report the blocking path
    /// returns — the wiring the panel uses.
    ///
    /// A test awaits the very one-shot channel `probe`'s promise awaits, so
    /// the thread hop and the `run_probe` are the app's own; only the JS
    /// bridge is absent.
    #[test]
    fn a_probe_s_promise_resolves_with_the_report() {
        let server = start_test_server();
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        let mut tunnel = spec("IP 直连", &format!("{}", server.addr), "direct");
        tunnel.insecure = Some(true);
        let receiver = listener.probe_channel(tunnel).expect("a valid spec");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let resolved = runtime.block_on(receiver);
        runtime.shutdown_timeout(Duration::from_millis(0));
        let report = resolved
            .expect("the sender lives until the probe ends")
            .expect("the test server answers");
        assert_eq!(report.protocol, "reply9842/3");
        assert!(report.handshake_ms < 10_000);
        drop(server);
        listener.stop();
    }

    /// A probe to a dead address rejects with the kernel's own words, which
    /// is what the Go panel prints instead of "failed".
    #[test]
    fn a_probe_to_a_dead_address_rejects_with_the_kernel_error() {
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
        let addr = probe.local_addr().expect("a bound addr");
        // Closing the probe socket makes the address dead: nothing listens
        // there when the dial arrives.
        drop(probe);
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        let mut dead = spec("dead", &format!("{addr}"), "direct");
        dead.insecure = Some(true);
        let error = listener
            .probe_blocking(dead)
            .expect_err("nothing listens there");
        assert!(
            error.contains("握手") || error.contains("connection") || error.contains("unreachable"),
            "the message is the kernel's diagnosis: {error}"
        );
        listener.stop();
    }

    /// The probe refuses an invalid spec before it dials anything, and every
    /// refusal says what to type rather than only what is wrong.
    ///
    /// The maintainer's bar: 「中级程序员要能自己基于直觉或错误信息实现配置」. A
    /// message that says 「不能为空」 leaves the reader where they were; the
    /// assertions below pin the **fix** in the sentence (an example value, a
    /// format), not just the field's name.
    #[test]
    fn a_probe_refuses_an_invalid_spec_before_dialing() {
        let listener = Listener::new(Some(vec![spec("x", "127.0.0.1:1", "direct")]), None);
        let error = listener
            .probe(spec("x", "", "direct"))
            .err()
            .expect("an empty server is not dialable");
        assert!(error.contains("服务器地址"), "{error}");
        // … and the shape to type, with a value: an error a mid-level reader
        // can act on without knowing the config file's grammar.
        assert!(error.contains("host:port"), "{error}");
        assert!(error.contains("198.51.100.10:28443"), "{error}");

        let error = listener
            .probe(spec("", "127.0.0.1:1", "direct"))
            .err()
            .expect("an empty id is not dialable");
        assert!(error.contains("名称"), "{error}");
        assert!(error.contains("如「IP 直连」"), "{error}");

        // A server with no port, or one with a scheme on it: both say what to
        // write instead of passing the kernel's `server must be host:port`.
        let no_port = listener
            .probe(spec("a", "localhost", "direct"))
            .err();
        assert!(no_port.is_none(), "a host-only authority is still parseable");

        let scheme = listener
            .probe(spec("b", "http://198.51.100.10:28443", "direct"))
            .err()
            .expect("a URL is not an authority");
        assert!(scheme.contains("去掉 http://"), "{scheme}");

        let zero = listener
            .probe(spec("c", "127.0.0.1:0", "direct"))
            .err()
            .expect("port 0 is refused");
        assert!(zero.contains("端口是 0"), "{zero}");

        // A proxy route: the empty case names the URL's shape, and a value
        // without a scheme is refused with the schemes that work.
        let mut proxy = spec("代理", "198.51.100.10:28443", "proxy");
        proxy.proxy = Some(String::new());
        let error = listener.probe(proxy).err().expect("a proxy without one");
        assert!(error.contains("代理地址"), "{error}");
        assert!(error.contains("http://127.0.0.1:3128"), "{error}");

        let mut bare = spec("代理", "198.51.100.10:28443", "proxy");
        bare.proxy = Some("127.0.0.1:3128".to_owned());
        let error = listener.probe(bare).err().expect("a proxy without a scheme");
        assert!(error.contains("少了协议头"), "{error}");
        assert!(error.contains("http://"), "{error}");

        // Supported forms pass validation: https, socks5/socks5h and credentials.
        for accepted in [
            "https://proxy.example:8443",
            "socks5://127.0.0.1:1080",
            "socks5h://user:pass@127.0.0.1:1080",
            "http://user:p%40ss@127.0.0.1:3128",
        ] {
            assert!(explain_proxy(accepted).is_none(), "{accepted} should be accepted");
        }
        for rejected in [
            "ftp://proxy.example:21",
            "http://:pass@127.0.0.1:3128",
            "http://a@b@127.0.0.1:3128",
            "socks5://127.0.0.1:1080/path",
        ] {
            assert!(explain_proxy(rejected).is_some(), "{rejected} should be rejected");
        }
        listener.stop();
    }
}

#[cfg(test)]
impl Listener {
    /// The synchronous probe the promise performs: the same work, without the
    /// thread hop, so a test can assert the report's fields (`Later<T>` hands
    /// its value to JS, not to Rust).
    fn probe_blocking(&self, spec: RouteSpec) -> Result<ProbeReport, String> {
        let route = spec.checked_route()?;
        let listen = *self
            .listen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut cfg = r9842_client::Config::new(listen, route.server.clone());
        cfg.routes = vec![route];
        // A probe sends one request and measures the round trip. Replay is
        // irrelevant to it by construction: there is no second request with the
        // same key, and a stored response would measure a cache hit instead of
        // the path the probe exists to time.
        cfg.features = FeaturePolicy {
            delta: Toggle::On,
            downlink_zstd: Toggle::Off,
            resume: Toggle::Off,
            replay: Toggle::Off,
        };
        cfg.history_dir = self.history_dir();
        cfg.history_bytes = self.history_bytes();
        run_probe(cfg, PROBE_DIAL_TIMEOUT)
    }
}
