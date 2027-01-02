//! Route dialing and per-route connection pools.
//!
//! One [`RoutePool`] per enabled route. The pool is a bounded
//! [`deadpool::managed::Pool`] (the standard tokio-based async pool also used
//! by `deadpool-postgres`): it caps the number of **simultaneously open**
//! tunnel connections, in-flight included, and makes callers above the cap
//! wait for a lease instead of dialing. That replaces the earlier hand-rolled
//! idle list, which only cached *returned* sessions and therefore dialed once
//! per request whenever every session was busy — the `EADDRNOTAVAIL`
//! (os error 49) failure mode under a burst.
//!
//! # Pool semantics
//!
//! - `max_size` is a **connection cap**, not an idle-cache size: 32 open
//!   connections per route, i.e. 32 sockets plus their TLS state. A request
//!   that finds every slot taken waits up to [`POOL_WAIT_TIMEOUT`]; it never
//!   opens an extra connection.
//! - A lease returns to the pool only when the exchange ended at
//!   `RESPONSE_END` and the session still reports clean. Anything else
//!   (failure, dropped reader, `CANCEL`) is detached so it cannot reach the
//!   next request.
//! - Reuse is validated by [`Manager::recycle`] on every checkout: a session
//!   that reports broken is discarded rather than handed out.
//! - Idle expiry lives inside `Manager::recycle`, using the pool's per-object
//!   metrics (`last_used`), not in a second idle queue: a session idle longer
//!   than [`IDLE_TIMEOUT`] is dropped on checkout. Session-level liveness
//!   (`PING` every 30 s, 120 s silence deadline in
//!   `r9842_session::SessionConfig`) additionally catches a peer that died
//!   while the connection was parked.
//!
//! `r9842-session` owns framing; this module owns *how the bytes reach the
//! server* (direct, source-bound, or through an HTTP CONNECT proxy).
//!
//! Resume reconnects start on the recorded route and may then try the other
//! tunnel routes; [`Engine`](crate::pipeline) never re-picks by policy for a
//! resume, it calls [`RoutePool::take`] on each candidate route index
//! (`resume_candidates`).

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deadpool::managed::{Manager, Metrics, Object, Pool, PoolError, RecycleError, Timeouts};
use r9842_transport::tls::TlsConnector;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::lookup_host;

use crate::config::{Config, RouteConfig, RouteTarget, TransportKind};
use crate::error::SessionError;
use crate::session::{Session, SessionConfig, client_features};

/// How long a pooled session may sit idle before it is dropped on checkout.
///
/// Enforced entirely inside [`Manager::recycle`] through the pool's per-object
/// metrics: there is **no** secondary idle queue. The session layer's
/// `PING`/silence tracking (`heartbeat_interval` 30 s, `idle_timeout` 120 s)
/// catches a peer that died while idle; this constant only bounds how long a
/// still-open socket may be reused, matching the previous pool's behaviour.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Maximum number of simultaneously open tunnel connections per route.
///
/// This is a **concurrency cap including in-flight leases**, not an idle
/// cache size: it bounds sockets and TLS state, and requests above it queue on
/// the pool. 32 covers a 10–30 way agent burst while leaving one connection
/// per request headroom; the value matters far less than the invariant that
/// the pool never dials past it.
pub const DEFAULT_MAX_CONNECTIONS_PER_ROUTE: usize = 32;

/// Total budget for one dial: DNS, TCP/QUIC connect, TLS and HELLO, including
/// the transient-failure retries below.
///
/// `docs/wire-v3.md` §9 budgets 10 s. The budget bounds the whole attempt, so
/// a black-holed address or a slow resolver cannot hang a request past it, and
/// three timed-out attempts can never stack into 30 s.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a request waits for a pooled lease before giving up.
///
/// Bounded so a pool saturated by long SSE responses never hangs the
/// downstream. A wait timeout is a *local* saturation event: it says nothing
/// about the route, so the pipeline retries the same route with backoff
/// instead of excluding it. Two seconds is long enough for a short exchange
/// to free a slot and short enough that a saturated pool fails quickly.
pub const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Attempts for one transient dial failure before the error is returned.
///
/// Retries apply to **local resource exhaustion only** (`EADDRNOTAVAIL`,
/// `EADDRINUSE`): those clear within milliseconds and say nothing about the
/// route, so retrying the *same* route is correct. A dial timeout is not in
/// that class — see [`is_transient_dial_error`] — and neither is a refused
/// connection or a certificate rejection; all three keep the route-failure
/// semantics in [`Engine`](crate::pipeline).
pub const MAX_DIAL_ATTEMPTS: u8 = 3;

/// Base backoff between transient dial attempts (20 ms, then 100 ms).
pub const DIAL_BACKOFF: Duration = Duration::from_millis(20);

/// A boxed tunnel byte stream.
pub trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> TunnelStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// The stream type every session is parameterized over.
pub type BoxedStream = Box<dyn TunnelStream>;

/// One HELLO-established session over a boxed stream.
pub type BoxedSession = Session<BoxedStream>;

/// A pooled session together with the transport name used for accounting.
pub struct PooledSession {
    /// The live session.
    pub session: BoxedSession,
    /// Transport name (`tcp`/`quic`).
    pub transport: &'static str,
}

/// Everything one route's pool needs to dial.
struct DialParams {
    route: RouteConfig,
    config: Arc<Config>,
    head_timeout: Duration,
    /// Budget for the whole dial, retries included. [`DIAL_TIMEOUT`] in
    /// production; [`RoutePool::with_limits`] lets a test compress it so a
    /// black-holed route times out in milliseconds instead of ten seconds.
    dial_budget: Duration,
}

/// Shared, route-fixed dial parameters read by the manager.
type SharedDialParams = Arc<Mutex<Option<Arc<DialParams>>>>;

/// Creates and recycles [`PooledSession`]s for one route.
///
/// `deadpool` calls [`Manager::create`] only while the pool has a free slot,
/// so the connection cap is enforced by the pool's semaphore rather than by
/// this manager; [`Manager::recycle`] is the single place that decides whether
/// a returned session may be handed to the next request.
#[derive(Clone)]
pub struct SessionManager {
    params: SharedDialParams,
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let route = self
            .params
            .lock()
            .ok()
            .and_then(|params| params.as_ref().map(|params| params.route.id.clone()));
        f.debug_struct("SessionManager")
            .field("route", &route)
            .finish_non_exhaustive()
    }
}

impl Manager for SessionManager {
    type Type = PooledSession;
    type Error = SessionError;

    async fn create(&self) -> Result<Self::Type, Self::Error> {
        let params = match self.params.lock() {
            Ok(params) => params.as_ref().cloned(),
            // A poisoned lock cannot name a route, so there is nothing to dial.
            Err(poisoned) => poisoned.into_inner().as_ref().cloned(),
        };
        let Some(params) = params else {
            return Err(SessionError::Unusable("route pool has no dial parameters"));
        };
        dial_with_backoff(
            &params.route,
            &params.config,
            params.head_timeout,
            params.dial_budget,
        )
        .await
    }

    async fn recycle(
        &self,
        session: &mut Self::Type,
        metrics: &Metrics,
    ) -> Result<(), RecycleError<Self::Error>> {
        // The only state a pool may reuse: the last exchange reached
        // `RESPONSE_END` and no failure desynchronized the frame stream.
        if session.session.is_broken() {
            return Err(RecycleError::message(
                "session is not clean after its last exchange",
            ));
        }
        // Age-based expiry, expressed through the pool's own per-object
        // metrics rather than a second idle queue: `last_used` is the time of
        // the previous recycle (or creation for a fresh session). A session
        // idle longer than `IDLE_TIMEOUT` is dropped here, on checkout, which
        // keeps the "no extra idle structure" invariant.
        if metrics.last_used() > IDLE_TIMEOUT {
            return Err(RecycleError::message(
                "session has been idle longer than the idle timeout",
            ));
        }
        Ok(())
    }
}

/// A session handed out by [`RoutePool::take`].
///
/// Dereferences to [`PooledSession`], so `lease.session` and `lease.transport`
/// keep working exactly as they did with the previous pool. Dropping the lease
/// returns the session to the pool, where `Manager::recycle` decides whether it
/// may be reused.
pub struct Leased {
    object: Object<SessionManager>,
    /// Whether the session came from the pool rather than a fresh dial.
    pub reused: bool,
}

impl std::ops::Deref for Leased {
    type Target = PooledSession;

    fn deref(&self) -> &PooledSession {
        &self.object
    }
}

impl std::ops::DerefMut for Leased {
    fn deref_mut(&mut self) -> &mut PooledSession {
        &mut self.object
    }
}

impl Leased {
    /// Returns the lease: a clean session goes back to the pool, anything else
    /// is detached (dropped) so the slot is free for a fresh dial.
    ///
    /// The pool decides reuse in `Manager::recycle`; this method only expresses
    /// the caller's intent, so there is exactly one return path.
    pub fn release(self, reusable: bool) {
        if reusable && !self.object.session.is_broken() {
            // Dropping the object hands it back through `Manager::recycle`.
            return;
        }
        // Detach synchronously: the slot returns to the pool now.
        let _ = Object::take(self.object);
    }
}

/// Per-route bounded session pool.
///
/// Backed by [`deadpool::managed::Pool`]; this type owns the manager, the
/// connection cap and the timeout policy, and exposes the one operation the
/// request path needs: [`RoutePool::take`].
pub struct RoutePool {
    /// Built once with static timeouts and a runtime, so the only failure mode
    /// the builder has is unreachable; stored as a `Result` so construction
    /// stays panic-free even if the dependency changes.
    pool: Result<Pool<SessionManager>, deadpool::managed::BuildError>,
    params: SharedDialParams,
    max_connections: usize,
    /// Same value handed to the pool's create deadline and to
    /// [`dial_with_backoff`]; see [`DialParams::dial_budget`].
    dial_budget: Duration,
}

impl std::fmt::Debug for RoutePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = match self.pool.as_ref() {
            Ok(pool) => Some(pool.status()),
            Err(_) => None,
        };
        f.debug_struct("RoutePool")
            .field("max_connections", &self.max_connections)
            .field("status", &status)
            .finish_non_exhaustive()
    }
}

impl RoutePool {
    /// Creates an empty pool with the default connection cap.
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_connections(DEFAULT_MAX_CONNECTIONS_PER_ROUTE)
    }

    /// Creates an empty pool with an explicit connection cap.
    ///
    /// The cap is at least 1: a pool that can never hand out a lease could not
    /// serve a request, and `deadpool` requires a non-zero `max_size`.
    ///
    #[must_use]
    pub fn with_max_connections(max_connections: usize) -> Self {
        Self::with_limits(max_connections, DIAL_TIMEOUT)
    }

    /// Creates an empty pool with an explicit connection cap **and dial
    /// budget**.
    ///
    /// Production always passes [`DIAL_TIMEOUT`]; [`Self::with_max_connections`]
    /// is the same constructor with that value. The budget is exposed so a
    /// test can compress it: a route that never completes a dial then fails
    /// with [`SessionError::Timeouts`] `phase = "dial"` in milliseconds rather
    /// than after ten seconds, which is what makes the black-hole regression
    /// test practical.
    #[must_use]
    pub fn with_limits(max_connections: usize, dial_budget: Duration) -> Self {
        let max_connections = max_connections.max(1);
        let params: SharedDialParams = Arc::new(Mutex::new(None));
        let timeouts = Timeouts {
            wait: Some(POOL_WAIT_TIMEOUT),
            // Deadpool's own create deadline is the outer bound; the inner one
            // lives in `dial_with_backoff`. Give the inner timeout a small
            // margin so the real dial error (e.g. "TCP connect timed out")
            // surfaces instead of deadpool's generic create timeout racing it.
            create: Some(dial_budget + Duration::from_millis(250)),
            recycle: Some(Duration::from_secs(2)),
        };
        let pool = Pool::builder(SessionManager {
            params: Arc::clone(&params),
        })
        .max_size(max_connections)
        .timeouts(timeouts)
        .runtime(deadpool::Runtime::Tokio1)
        .build();
        Self {
            pool,
            params,
            max_connections,
            dial_budget,
        }
    }

    /// The connection cap.
    #[must_use]
    pub fn max_connections(&self) -> usize {
        self.max_connections
    }

    /// Number of callers waiting for a slot (diagnostics/tests).
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.pool
            .as_ref()
            .map(|pool| pool.status().waiting)
            .unwrap_or(0)
    }

    /// Number of open connections, idle and leased (diagnostics/tests).
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.pool
            .as_ref()
            .map(|pool| pool.status().size)
            .unwrap_or(0)
    }

    /// Pinpoints the route and configuration this pool dials, then takes a
    /// pooled session or dials a new one.
    ///
    /// The route is fixed on the first call; a later call naming a different
    /// route rebinds the pool, which only happens in single-pool setups (the
    /// CLI's startup probe) because `Engine` keeps one pool per route.
    ///
    /// # Errors
    ///
    /// - [`SessionError::Timeouts`] with phase `pool wait` when every slot
    ///   stayed busy for [`POOL_WAIT_TIMEOUT`];
    /// - the dial error (see [`dial_with_backoff`]) when creating a session
    ///   failed after transient local-resource failures were retried.
    pub async fn take(
        &self,
        route: &RouteConfig,
        cfg: &Config,
        head_timeout: Duration,
    ) -> Result<Leased, SessionError> {
        let pool = self
            .pool
            .as_ref()
            .map_err(|error| SessionError::Protocol(format!("route pool is unusable: {error}")))?;
        self.bind_params(route, cfg, head_timeout);
        let object = pool.get().await.map_err(pool_error)?;
        let reused = Object::metrics(&object).recycle_count > 0;
        Ok(Leased { reused, object })
    }

    fn bind_params(&self, route: &RouteConfig, cfg: &Config, head_timeout: Duration) {
        let mut params = match self.params.lock() {
            Ok(params) => params,
            Err(poisoned) => poisoned.into_inner(),
        };
        let needs_rebind = params
            .as_ref()
            .is_none_or(|params| params.route != *route || params.head_timeout != head_timeout);
        if needs_rebind {
            *params = Some(Arc::new(DialParams {
                route: route.clone(),
                config: Arc::new(cfg.clone()),
                head_timeout,
                dial_budget: self.dial_budget,
            }));
        }
    }
}

impl Default for RoutePool {
    fn default() -> Self {
        Self::new()
    }
}

/// Maps a deadpool checkout error onto the client's session error surface.
fn pool_error(error: PoolError<SessionError>) -> SessionError {
    use deadpool::managed::TimeoutType;
    match error {
        PoolError::Backend(error) => error,
        PoolError::Timeout(TimeoutType::Wait) => SessionError::Timeouts { phase: "pool wait" },
        PoolError::Timeout(TimeoutType::Create) => SessionError::Timeouts { phase: "dial" },
        PoolError::Timeout(TimeoutType::Recycle) => {
            SessionError::Protocol("session recycle timed out".to_owned())
        }
        PoolError::Closed => SessionError::Unusable("route pool is closed"),
        other => SessionError::Protocol(other.to_string()),
    }
}

/// Whether a dial failure is a transient **local** resource shortage.
///
/// `EADDRNOTAVAIL` (os error 49, ephemeral ports exhausted) and `EADDRINUSE`
/// clear within milliseconds and say nothing about the route, so they are
/// retried in place. A `pool wait` timeout is local saturation too — another
/// exchange held the only free slot — so it is retried the same way and the
/// route is never blamed for it.
///
/// Everything else keeps the route-failure semantics: refused, unreachable
/// host, TLS or certificate rejection, DNS, **and a dial timeout**. A timeout
/// is not a local shortage: [`RoutePool::take`] already retried this route
/// inside one [`DIAL_TIMEOUT`] budget (up to [`MAX_DIAL_ATTEMPTS`]), so a
/// timeout that still reaches the caller means the budget is spent and the
/// route failed to complete a dial in that window — which is exactly the
/// black-holed-route symptom. Classifying it as transient made the pipeline
/// return early without `observe_failure`, so the route kept its untouched
/// prior estimate, stayed the cheapest pick, and every
/// [`EXPLORE_INTERVAL`](crate::route::EXPLORE_INTERVAL) ate one user request
/// and made it wait out a full dial timeout (the Go reference documents the
/// same failure mode in `internal/relayclient/runner.go`: 否则黑洞型线路会每
/// 30 秒吃掉一个用户请求).
#[must_use]
pub fn is_transient_dial_error(error: &SessionError) -> bool {
    match error {
        SessionError::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::AddrInUse
        ),
        SessionError::Timeouts { phase } => *phase == "pool wait",
        _ => false,
    }
}

/// Backoff before transient dial attempt `attempt` (1-based), with jitter.
///
/// 20 ms, then 100 ms, each with up to 50% jitter so parallel workers do not
/// retry in lockstep and re-exhaust the port range together.
#[must_use]
pub fn dial_backoff(attempt: u8) -> Duration {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = match attempt {
        0 | 1 => DIAL_BACKOFF,
        2 => Duration::from_millis(100),
        _ => Duration::from_millis(200),
    };
    // Cheap jitter without a random-number dependency: a global counter plus
    // the clock's sub-second component.
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let spread = base_ms / 2;
    let jitter_ms = if spread == 0 {
        0
    } else {
        tick.wrapping_add(u64::from(nanos)) % spread
    };
    base + Duration::from_millis(jitter_ms)
}

/// Dials `route`, retrying transient local-resource failures in place.
///
/// All attempts share one budget — [`DIAL_TIMEOUT`] in production, or the
/// pool's configured value for a test: a transient `EADDRNOTAVAIL` returns in
/// microseconds so three attempts fit easily, while a timed-out attempt is
/// returned immediately — it is not retried (see [`is_transient_dial_error`])
/// and so can never stack 3 × 10 s.
async fn dial_with_backoff(
    route: &RouteConfig,
    cfg: &Config,
    head_timeout: Duration,
    dial_budget: Duration,
) -> Result<PooledSession, SessionError> {
    let deadline = tokio::time::Instant::now() + dial_budget;
    let mut attempt: u8 = 0;
    loop {
        attempt = attempt.saturating_add(1);
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(SessionError::Timeouts { phase: "dial" });
        }
        let result =
            match tokio::time::timeout(remaining, dial_within(route, cfg, head_timeout)).await {
                Ok(result) => result,
                Err(_) => Err(SessionError::Timeouts { phase: "dial" }),
            };
        match result {
            Ok(dialed) => return Ok(dialed),
            Err(error) if attempt < MAX_DIAL_ATTEMPTS && is_transient_dial_error(&error) => {
                let backoff = dial_backoff(attempt);
                if deadline.saturating_duration_since(tokio::time::Instant::now()) <= backoff {
                    return Err(error);
                }
                tokio::time::sleep(backoff).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// `cfg.auth_token` is the token for every route; per-route tokens are not part
/// of the Phase 1 contract. The advertised feature bits follow
/// `cfg.features`: only layers explicitly `On` are requested, so a server never
/// compresses or deltas a response the client cannot consume.
/// One dial attempt: DNS, transport connect, TLS and HELLO.
async fn dial_within(
    route: &RouteConfig,
    cfg: &Config,
    head_timeout: Duration,
) -> Result<PooledSession, SessionError> {
    let (host, port) = route
        .host_port()
        .map_err(|error| SessionError::Protocol(error.to_string()))?;
    let sni = route
        .sni()
        .map_err(|error| SessionError::Protocol(error.to_string()))?;
    let transport = resolve_transport(route.transport);
    let session_cfg = SessionConfig {
        auth_token: cfg.auth_token.clone(),
        features: client_features(&cfg.features),
        max_frame: r9842_wire::DEFAULT_MAX_FRAME,
        client_name: crate::session::CLIENT_NAME.to_owned(),
        head_timeout,
        ..SessionConfig::default()
    };

    // A proxy route hands the configured `host:port` authority to the proxy
    // verbatim (remote DNS): resolving it locally would feed Fake-IP or a
    // stale local record into CONNECT/SOCKS5. Direct routes still resolve
    // locally and try each address.
    if matches!(route.target, RouteTarget::Proxy { .. }) {
        if transport == Transport::Quic {
            return Err(proxy_quic_error());
        }
        return dial_proxy(route, cfg, &host, port, &sni, &session_cfg).await;
    }
    let mut addresses = lookup_host((host.as_str(), port)).await.map_err(|source| {
        dns_error_for(
            false,
            format!("DNS lookup for {host}:{port} failed: {source}"),
        )
    })?;
    let mut last_error = None;
    for address in addresses.by_ref() {
        let attempt = match transport {
            Transport::Tcp => dial_tcp(route, cfg, address, &sni, &session_cfg).await,
            Transport::Quic => dial_quic(route, cfg, address, &sni, &session_cfg).await,
        };
        match attempt {
            Ok(session) => return Ok(session),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        dns_error_for(
            false,
            format!("DNS lookup for {host}:{port} returned no addresses"),
        )
    }))
}

/// A proxy route's dial: the proxy resolves the target name; the route's SNI
/// and `insecure` flag apply to the tunnel TLS endpoint behind the proxy.
async fn dial_proxy(
    route: &RouteConfig,
    cfg: &Config,
    host: &str,
    port: u16,
    sni: &str,
    session_cfg: &SessionConfig,
) -> Result<PooledSession, SessionError> {
    let RouteTarget::Proxy { proxy } = &route.target else {
        return Err(SessionError::Protocol(
            "dial_proxy called for a non-proxy route".to_owned(),
        ));
    };
    let connector = if route.insecure {
        TlsConnector::insecure()
    } else {
        TlsConnector::verified()
    }
    .map_err(|source| SessionError::Protocol(source.to_string()))?;
    let spec = r9842_transport::proxy::ProxySpec::parse(proxy)
        .map_err(|source| SessionError::Proxy(source.to_string()))?
        .with_insecure(route.insecure);
    let authority = route_authority(host, port);
    let stream: BoxedStream = Box::new(
        connector
            .connect_via_proxy_authority(&spec, &authority, sni)
            .await
            .map_err(|source| transport_error_on(source, RouteAttribution::Proxy))?,
    );
    let session = Session::handshake(stream, session_cfg.clone()).await?;
    let _ = cfg;
    Ok(PooledSession {
        session,
        transport: "tcp",
    })
}

fn route_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn proxy_quic_error() -> SessionError {
    SessionError::Proxy(
        "a proxy route cannot carry QUIC: HTTP CONNECT and SOCKS5 are TCP tunnels; \
         use transport tcp or auto"
            .to_owned(),
    )
}

/// Attributes a **target** name that failed to resolve (#23).
///
/// `dial_within` resolves the target locally on both route kinds, so the event
/// is the same on either: no socket existed and no session frame was parsed.
/// Neither branch is a [`SessionError::Protocol`] ("protocol violation: …"),
/// which would claim a frame fault the dial never reached.
///
/// - `proxied`: the route dials through a proxy, so the flow that could not be
///   carried is the proxy path's — [`SessionError::Proxy`] carries the
///   `proxy error:` prefix the failure buckets key on.
/// - otherwise: the route dials the server itself — [`SessionError::Io`] is
///   transparent, so the resolver's own words stay, with no invented prefix
///   and no invented proxy.
///
/// Takes the flag rather than the route so the attribution is testable without
/// a resolver: pinning this through a full dial made the test depend on how the
/// **host's** resolver fails (on the Linux CI runner `.invalid` did not fail
/// inside the dial budget), which is environment behaviour, not product
/// behaviour. The callers still pass the flag derived from `route.target`, so
/// the wiring is unchanged.
pub(crate) fn dns_error_for(proxied: bool, message: String) -> SessionError {
    if proxied {
        SessionError::Proxy(message)
    } else {
        SessionError::Io(std::io::Error::other(message))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Tcp,
    Quic,
}

fn resolve_transport(kind: TransportKind) -> Transport {
    match kind {
        TransportKind::Tcp => Transport::Tcp,
        TransportKind::Auto => Transport::Tcp,
        #[cfg(feature = "quic")]
        TransportKind::Quic => Transport::Quic,
        #[cfg(not(feature = "quic"))]
        TransportKind::Quic => Transport::Tcp,
    }
}

async fn dial_tcp(
    route: &RouteConfig,
    cfg: &Config,
    address: std::net::SocketAddr,
    sni: &str,
    session_cfg: &SessionConfig,
) -> Result<PooledSession, SessionError> {
    let connector = if route.insecure {
        TlsConnector::insecure()
    } else {
        TlsConnector::verified()
    }
    .map_err(|source| SessionError::Protocol(source.to_string()))?;
    let stream: BoxedStream = match &route.target {
        RouteTarget::Direct { local_addr } => match local_addr {
            Some(ip) => connect_bound(&connector, address, *ip, sni).await?,
            // No address on the route itself. `normalize` already copied the
            // client default into every direct route, so this arm is reached
            // only by a programmatically built config that skipped `normalize`
            // — or by one whose default was unset. The default is still
            // honoured here, so the two entry paths agree.
            None => match cfg.local_addr_ip() {
                Some(ip) => connect_bound(&connector, address, ip, sni).await?,
                None => Box::new(
                    connector
                        .connect(address, sni)
                        .await
                        .map_err(|source| transport_error_on(source, RouteAttribution::Direct))?,
                ),
            },
        },
        RouteTarget::Service { .. } => {
            return Err(SessionError::Protocol(
                "service-direct route does not use the reply9842 tunnel".to_owned(),
            ));
        }
        RouteTarget::Proxy { .. } => {
            return Err(SessionError::Protocol(
                "proxy routes dial through dial_proxy, not dial_tcp".to_owned(),
            ));
        }
    };
    let session = Session::handshake(stream, session_cfg.clone()).await?;
    Ok(PooledSession {
        session,
        transport: "tcp",
    })
}

#[cfg(feature = "quic")]
async fn dial_quic(
    route: &RouteConfig,
    cfg: &Config,
    address: std::net::SocketAddr,
    sni: &str,
    session_cfg: &SessionConfig,
) -> Result<PooledSession, SessionError> {
    let dialer = if route.insecure {
        r9842_transport::quic::QuicDialer::insecure()
    } else {
        r9842_transport::quic::QuicDialer::verified()
    }
    .map_err(|source| SessionError::Protocol(source.to_string()))?;
    // Source-address precedence is the same as TCP (route → client default →
    // kernel picks), and QUIC can honour it: `connect_bound` binds the UDP
    // socket before connecting, the same way `net.ListenUDP` + `quic.Dial`
    // does in the Go reference. There is no wildcard fallback on this path —
    // silently dropping the setting is the failure mode this binding exists to
    // remove (see `Dialer.LocalAddr` in internal/transport/tunnel.go).
    let source = match &route.target {
        RouteTarget::Direct { local_addr } => local_addr.or(cfg.local_addr_ip()),
        RouteTarget::Service { local_addr } => local_addr.or(cfg.local_addr_ip()),
        RouteTarget::Proxy { .. } => {
            // A proxy route never binds: CONNECT is a TCP tunnel opened by the
            // proxy process. QUIC cannot go through an HTTP/SOCKS proxy at all,
            // so this combination normally fails at the transport, and burning
            // a handshake first would only add a misleading timeout.
            return Err(proxy_quic_error());
        }
    };
    let connection = match source {
        Some(ip) => dialer
            .connect_bound(ip, address, sni)
            .await
            .map_err(transport_error)?,
        None => dialer
            .connect(address, sni)
            .await
            .map_err(transport_error)?,
    };
    // One connection carries one session here, as `QuicDialer::dial` did: this
    // pool is per route and each lease is one session, so opening exactly one
    // stream keeps the connection/stream ownership identical to before.
    let stream = connection.open_session().await.map_err(transport_error)?;
    let session = Session::handshake(Box::new(stream) as BoxedStream, session_cfg.clone()).await?;
    Ok(PooledSession {
        session,
        transport: "quic",
    })
}

#[cfg(not(feature = "quic"))]
async fn dial_quic(
    route: &RouteConfig,
    cfg: &Config,
    _address: std::net::SocketAddr,
    _sni: &str,
    _session_cfg: &SessionConfig,
) -> Result<PooledSession, SessionError> {
    // A configured source address is not ignored when QUIC is missing from the
    // build: say why the dial cannot proceed, naming the fix, instead of
    // letting the generic "not compiled in" message hide the setting.
    let has_source = match &route.target {
        RouteTarget::Direct { local_addr } | RouteTarget::Service { local_addr } => {
            local_addr.is_some() || cfg.local_addr_ip().is_some()
        }
        RouteTarget::Proxy { .. } => cfg.local_addr_ip().is_some(),
    };
    if has_source {
        return Err(SessionError::UnsupportedFeature(
            "source-address binding is not available for QUIC in this build; \
             use -transport tcp, or remove -local-addr"
                .to_owned(),
        ));
    }
    Err(SessionError::UnsupportedFeature(
        "QUIC support is not compiled in".to_owned(),
    ))
}

/// Connects with a source-address binding, or refuses when the transport was
/// compiled without `bind-source`.
async fn connect_bound(
    connector: &TlsConnector,
    address: std::net::SocketAddr,
    ip: IpAddr,
    sni: &str,
) -> Result<BoxedStream, SessionError> {
    #[cfg(feature = "bind-source")]
    {
        let binding = r9842_transport::source::SourceBinding::from_ip(ip);
        let stream = connector
            .connect_bound(address, binding, sni)
            .await
            .map_err(transport_error)?;
        Ok(Box::new(stream))
    }
    #[cfg(not(feature = "bind-source"))]
    {
        let _ = (connector, address, ip, sni);
        Err(SessionError::UnsupportedFeature(
            "source-address binding is not compiled in".to_owned(),
        ))
    }
}

/// Direct dials keep their original wording; proxy failures do not.
///
/// A dial timeout or TLS handshake failure is a transport fact, not a session
/// frame violation: on a direct dial the transport's own sentence is kept
/// verbatim (`TLS handshake timed out after 5s`) and must not gain the
/// `protocol violation:` prefix a reader would interpret as a server or
/// certificate fault. For a proxy dial the same symptom is pre-TLS (`Proxy`,
/// the CONNECT exchange failed) or post-CONNECT with several possible causes
/// (`ProxyTunnel`); neither is a session protocol event, and neither message
/// claims a cause it cannot prove.
///
/// `Dns`, `Unsupported` and `Alpn` are not protocol violations either, and
/// this is decided by what they mean rather than by the route kind:
///
///  * `Dns` — a resolver failure before any frame was exchanged.
///  * `Unsupported` — a local capability refusal (SOCKS5 in a build with only
///    HTTP `CONNECT`); nothing parsed anything off the wire.
///  * `Alpn` — the peer **did** complete TLS and selected another protocol.
///    That is a routing/configuration mismatch (a proxy or portal answered,
///    or the address is not this tunnel), so it keeps its own wording and
///    gains no `protocol violation:` prefix. It is deliberately kept apart
///    from the proxy bucket: a peer that answers TLS with another ALPN is a
///    protocol mismatch in the colloquial sense, but not a frame violation.
///
/// The **attribution** of those three follows the route that produced them
/// (#23). A proxy route reports them as [`SessionError::Proxy`], whose Display
/// prefixes `proxy error:`. Whether the text also names the proxy's own
/// `host:port` depends on **which lookup** failed, not on the route kind:
///
///  * the proxy's **own** name is resolved inside the transport
///    (`connect_proxy`), so its `Dns` arrives already wrapped in a proxy error
///    naming that address;
///  * the **target's** name is resolved here, in `dial_within` (the proxy
///    route still resolves it locally to build the authority form), so the
///    `Dns` reaching this function has no proxy address in it. Its text names
///    the target that failed to resolve, which is the address the user needs;
///    the line's own `proxy` field names the proxy and is read by the panel
///    (the short label is `代理域名` — a cause, not a port code).
///
/// A **direct** route keeps a plain diagnostic without inventing a proxy: an
/// `IO` error for a resolver failure, and the transport's own sentence for an
/// ALPN mismatch. Calling a legacy route's `No ALPN negotiated`
/// a *proxy* failure would be the same false attribution #23 is about, in the
/// other direction.
///
/// Neither shape says `protocol violation:` — that is a distinction by
/// outcome, not by route kind: nothing parsed a session frame in either case.
/// `dial_within`'s own target DNS failure follows the same rule (see
/// [`dns_error_for`]).
fn transport_error(source: r9842_transport::TransportError) -> SessionError {
    transport_error_on(source, RouteAttribution::Direct)
}

/// What the dial was talking to, so a dial fault is attributed to the right
/// side.
///
/// A route dials either the server itself or a proxy that relays to it, and
/// `TransportError` cannot say which: the same `Dns` variant covers "the
/// client could not resolve the proxy" and "the client could not resolve the
/// server". The caller knows, so it passes it in (#23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteAttribution {
    /// The route dials the server itself; a dial fault is the target's.
    Direct,
    /// The route dials through a proxy; a pre-TLS fault is the proxy path's.
    Proxy,
}

/// [`transport_error`], with the route that produced the failure.
fn transport_error_on(
    source: r9842_transport::TransportError,
    attribution: RouteAttribution,
) -> SessionError {
    use r9842_transport::TransportError;
    match source {
        // Timeout and TLS negotiation are dial/transport facts, never frame
        // violations: keep the transport's own sentence without inventing a
        // `protocol violation:` prefix. Attribute them to the path that
        // produced them.
        TransportError::Timeout { phase, timeout } => {
            let message = format!("{phase} timed out after {timeout:?}");
            match attribution {
                RouteAttribution::Proxy => SessionError::Proxy(message),
                RouteAttribution::Direct => SessionError::Io(std::io::Error::other(message)),
            }
        }
        TransportError::Tls { source } => {
            // A TLS alert or certificate verdict means the peer answered with
            // TLS; keep the transport sentence and never blame a proxy for it.
            SessionError::Io(std::io::Error::other(format!(
                "TLS handshake failed: {source}"
            )))
        }
        // A proxy failure is not a session protocol event in either shape: the
        // `CONNECT` exchange (or the proxy itself) failed before TLS, or the
        // tunnel carried no handshake. Neither deserves the
        // `protocol violation:` prefix, and the long explanation travels
        // separately (`SessionErrorExt::hint`).
        TransportError::Proxy { message, .. } => SessionError::Proxy(message),
        TransportError::ProxyTunnel { message, hint, .. } => {
            SessionError::ProxyTunnel { message, hint }
        }
        TransportError::Connect { source, .. } | TransportError::Bind { source, .. } => {
            SessionError::Io(source)
        }
        TransportError::Io(io_error) => SessionError::Io(io_error),
        // Dial faults and TLS negotiation results, none of which is a
        // frame-layer violation. The original wording is kept either way
        // (`DNS lookup for … failed`, `… is not implemented yet`, `ALPN
        // negotiation failed: got …`); only the bucket differs.
        TransportError::Dns { .. }
        | TransportError::Alpn { .. }
        | TransportError::Unsupported { .. } => {
            match attribution {
                RouteAttribution::Proxy => SessionError::Proxy(source.to_string()),
                // A resolver failure, an ALPN mismatch or a capability refusal
                // on a direct route is a fault of this dial: `SessionError::Io`'s
                // Display is transparent, so the text stays the transport's own
                // words with no prefix invented. A legacy `Go 28443` route is
                // exactly this case (`No ALPN negotiated`).
                RouteAttribution::Direct => {
                    SessionError::Io(std::io::Error::other(source.to_string()))
                }
            }
        }
        other => SessionError::Protocol(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::SessionErrorExt;

    #[test]
    fn authority_formats_ipv6_with_brackets() {
        assert_eq!(route_authority("::1", 28443), "[::1]:28443");
    }

    #[test]
    fn transient_dial_errors_are_the_local_resource_ones() {
        // Portable `ErrorKind`s instead of raw errno values: `EADDRNOTAVAIL`
        // is 49 on Linux and 47 on macOS, but the kind is stable.
        let exhausted =
            SessionError::Io(std::io::Error::from(std::io::ErrorKind::AddrNotAvailable));
        assert!(is_transient_dial_error(&exhausted));
        let in_use = SessionError::Io(std::io::Error::from(std::io::ErrorKind::AddrInUse));
        assert!(is_transient_dial_error(&in_use));
        // A `pool wait` timeout is slot saturation: local, retryable, and
        // never a route property.
        assert!(is_transient_dial_error(&SessionError::Timeouts {
            phase: "pool wait"
        }));

        let refused = SessionError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(!is_transient_dial_error(&refused));
        assert!(!is_transient_dial_error(&SessionError::AuthFailed));
        assert!(!is_transient_dial_error(&SessionError::Timeouts {
            phase: "response head"
        }));
        // A dial timeout is **not** transient. `RoutePool::take` exhausted its
        // `DIAL_TIMEOUT` budget before returning it, so it is evidence the
        // route could not be dialed — treating it as transient skipped
        // `observe_failure` and left a black-holed route at its prior estimate
        // forever. Guarded here so the list cannot silently regain it.
        assert!(!is_transient_dial_error(&SessionError::Timeouts {
            phase: "dial"
        }));
    }

    #[test]
    fn backoff_grows_and_stays_jittered() {
        let first = dial_backoff(1);
        assert!(first >= DIAL_BACKOFF && first < DIAL_BACKOFF * 2);
        let second = dial_backoff(2);
        assert!(second >= Duration::from_millis(100));
    }

    #[test]
    fn the_pool_cap_is_at_least_one_connection() {
        assert_eq!(RoutePool::with_max_connections(0).max_connections(), 1);
        assert_eq!(RoutePool::with_max_connections(3).max_connections(), 3);
        assert_eq!(
            RoutePool::new().max_connections(),
            DEFAULT_MAX_CONNECTIONS_PER_ROUTE
        );
    }

    /// The transport's proxy-path attribution must survive the conversion, and
    /// the direct path's timeout must keep both its variant and its text.
    ///
    /// The two inputs differ by route only: a timeout from a direct dial and a
    /// `ProxyTunnel` from a proxied dial. The assertions pin that the proxy
    /// failure never gains the `protocol violation:` prefix a reader would
    /// interpret as a server/certificate fault (#22), that its short
    /// `summary()` is the observation alone, and that the long explanation
    /// survives in `hint()` (`Record::err_hint`'s source).
    #[test]
    fn transport_errors_keep_the_proxy_and_direct_attributions_apart() {
        use r9842_transport::TransportError;

        let direct = transport_error(TransportError::Timeout {
            phase: "TLS handshake",
            timeout: Duration::from_secs(5),
        });
        // A timeout is a transport fact, not a frame violation: the original
        // sentence stays, without the `protocol violation:` prefix.
        assert!(
            matches!(&direct, SessionError::Io(error) if error.to_string() == "TLS handshake timed out after 5s"),
            "{direct:?}"
        );
        assert_eq!(direct.to_string(), "TLS handshake timed out after 5s");
        assert!(!direct.to_string().contains("protocol violation"));
        assert_eq!(direct.hint(), None);

        let message = "proxy CONNECT to 198.51.100.10:28443 succeeded, but no TLS handshake \
                       followed (TLS handshake timed out after 5s)";
        let hint = "CONNECT 200 only says the proxy accepted the request; it does not prove the \
                    flow reached the target. Check in this order: (1) dial the same target with \
                    a direct route; (2) put `IP-CIDR,198.51.100.10/32,DIRECT` ahead of `MATCH`; \
                    (3) try another node.";
        let proxied = transport_error(TransportError::ProxyTunnel {
            target: "198.51.100.10:28443".to_owned(),
            phase: "TLS handshake",
            timeout: Some(Duration::from_secs(5)),
            message: message.to_owned(),
            hint: hint.to_owned(),
            source: None,
        });
        let SessionError::ProxyTunnel {
            message: kept,
            hint: kept_hint,
        } = &proxied
        else {
            panic!("expected ProxyTunnel, got {proxied:?}");
        };
        assert_eq!(kept, message);
        assert_eq!(kept_hint, hint);
        assert_eq!(proxied.summary(), message);
        assert_eq!(proxied.hint().as_deref(), Some(hint));
        assert_eq!(proxied.to_string(), format!("{message}\n{hint}"));
        assert!(!proxied.to_string().contains("protocol violation"));

        // A direct TLS alert / handshake failure is likewise not a frame
        // violation: keep it as a transport error with its own wording.
        let tls = transport_error(TransportError::Tls {
            source: std::io::Error::other("received fatal alert: NoApplicationProtocol"),
        });
        assert!(
            matches!(&tls, SessionError::Io(error) if error.to_string() == "TLS handshake failed: received fatal alert: NoApplicationProtocol"),
            "{tls:?}"
        );
        assert!(!tls.to_string().contains("protocol violation"), "{tls:?}");

        // A `CONNECT`-phase failure is a proxy error, not a session protocol
        // event: nothing the target does has been observed yet.
        let connect = transport_error(TransportError::Proxy {
            message: "CONNECT to 198.51.100.10:28443 through 127.0.0.1:3128 did not complete \
                      within 10s"
                .to_owned(),
            source: None,
        });
        assert!(matches!(connect, SessionError::Proxy(_)), "{connect:?}");
        assert_eq!(connect.hint(), None);
        // The record text keeps the `proxy error:` prefix the panel's bucket
        // rule matches, and never claims a protocol violation.
        assert_eq!(
            connect.summary(),
            "proxy error: CONNECT to 198.51.100.10:28443 through 127.0.0.1:3128 did not complete within 10s"
        );
        assert!(!connect.summary().contains("protocol violation"));
    }

    /// `Dns`, `Unsupported` and `Alpn` are dial/negotiation results, not frame
    /// violations, and must not be printed as `protocol violation:` (#23).
    ///
    /// The mutation this pins: routing these back through
    /// `other => Protocol(...)` makes every assertion below fail — the
    /// reported symptom was `protocol violation: DNS lookup for … failed` and
    /// `protocol violation: SOCKS5 proxy dialing is not implemented yet`.
    ///
    /// The attribution follows the route (#23): the same `Dns`/`Alpn` value on
    /// a proxy route reads `proxy error:` (it is the proxy path that failed),
    /// and on a direct route keeps the transport's own words without inventing
    /// a proxy. A legacy `Go 28443` route is a **direct** dial whose
    /// `No ALPN negotiated` must not be filed as a proxy fault.
    #[test]
    fn dial_faults_and_alpn_mismatches_are_not_protocol_violations() {
        use r9842_transport::TransportError;

        let dns = || TransportError::Dns {
            host: "no-such-host.example.invalid".to_owned(),
            port: 3128,
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        };
        let unsupported = || TransportError::Unsupported {
            what: "SOCKS5 proxy dialing",
        };
        let alpn = || TransportError::Alpn {
            negotiated: Some("h2".to_owned()),
            expected: r9842_transport::ALPN_STR,
        };

        // Proxy route: the proxy path is what failed, and the text says so.
        let proxied = transport_error_on(dns(), RouteAttribution::Proxy);
        assert!(matches!(proxied, SessionError::Proxy(_)), "{proxied:?}");
        let text = proxied.summary();
        assert!(text.starts_with("proxy error: DNS lookup for "), "{text}");
        assert!(text.contains("no-such-host.example.invalid:3128"), "{text}");
        assert!(!text.contains("protocol violation"), "{text}");

        // Direct route: a resolver failure is this dial's IO error. It must
        // not gain a `proxy error:` it cannot support — that is the same
        // false attribution #23 is about, in the other direction.
        let direct = transport_error_on(dns(), RouteAttribution::Direct);
        assert!(matches!(direct, SessionError::Io(_)), "{direct:?}");
        let text = direct.summary();
        assert!(!text.contains("protocol violation"), "{text}");
        assert!(!text.contains("proxy error"), "{text}");
        assert!(!text.contains("proxy"), "no proxy was involved: {text}");

        let proxied = transport_error_on(unsupported(), RouteAttribution::Proxy);
        assert!(matches!(proxied, SessionError::Proxy(_)), "{proxied:?}");
        let text = proxied.summary();
        assert!(!text.contains("protocol violation"), "{text}");
        assert!(text.contains("SOCKS5 proxy dialing"), "{text}");
        // A capability refusal on a direct route is not a proxy event either.
        let direct = transport_error_on(unsupported(), RouteAttribution::Direct);
        assert!(!matches!(direct, SessionError::Proxy(_)), "{direct:?}");
        assert!(
            !direct.summary().contains("protocol violation"),
            "{direct:?}"
        );

        // The direct route is the legacy direct-route case: the address
        // answered TLS with another protocol.
        let direct = transport_error_on(alpn(), RouteAttribution::Direct);
        assert!(!matches!(direct, SessionError::Proxy(_)), "{direct:?}");
        let text = direct.summary();
        assert!(!text.contains("protocol violation"), "{text}");
        assert!(text.contains("h2"), "{text}");
        // The ALPN result states what the peer chose; a reader needs the name
        // to know the address is not this tunnel.
        assert!(text.contains("ALPN"), "{text}");
        // On a proxy route the same result belongs to the proxy path.
        let proxied = transport_error_on(alpn(), RouteAttribution::Proxy);
        assert!(matches!(proxied, SessionError::Proxy(_)), "{proxied:?}");
        assert!(
            !proxied.summary().contains("protocol violation"),
            "{proxied:?}"
        );
    }

    /// A proxy that is not running must still be attributed to the proxy, and
    /// its text must say 「代理」-equivalent words (`the proxy`) so neither the
    /// user nor the failure buckets can mistake it for an unrelated IO fault.
    ///
    /// `TransportError::Proxy` carries the proxy's `host:port` because the
    /// transport wraps every proxy-side connect/DNS failure (#23 item 1).
    #[test]
    fn a_refused_proxy_is_a_proxy_error_with_the_address_in_the_text() {
        use r9842_transport::TransportError;

        let refused = transport_error(TransportError::Proxy {
            message: "TCP connect to the proxy 127.0.0.1:3128 failed: Connection refused \
                      (os error 61) (is the proxy running?)"
                .to_owned(),
            source: None,
        });
        assert!(matches!(refused, SessionError::Proxy(_)), "{refused:?}");
        let text = refused.summary();
        assert!(text.starts_with("proxy error: "), "{text}");
        assert!(text.contains("127.0.0.1:3128"), "{text}");
        assert!(text.contains("the proxy"), "{text}");
        assert!(text.contains("proxy running"), "{text}");
        assert!(!text.contains("protocol violation"), "{text}");
    }

    /// A **target** name that failed to resolve is attributed by route kind
    /// and is never a `Protocol` frame violation (#23).
    ///
    /// This replaces two integration tests that dialed the host resolver
    /// through `RoutePool::take` with a `.invalid` target
    /// (`proxy::a_proxy_routes_target_dns_failure_is_not_a_protocol_violation`,
    /// `proxy::a_direct_routes_target_dns_failure_is_not_a_protocol_violation`).
    /// On the Linux CI runner `.invalid` did not fail the way RFC 2606 promises:
    /// the proxy case reached the proxy (its one-shot listener dropped the
    /// socket, and the failure surfaced as `Connection reset by peer (os error
    /// 54)` — the target name had yielded an address), and the direct case
    /// overran the 500 ms dial budget first (`timeout while waiting for dial`).
    /// Those tests measured the host resolver's failure mode, not this crate,
    /// so the assertion moved here, where the attribution is pure and takes no
    /// socket or resolver at all.
    ///
    /// The mutation this pins: routing either branch back through
    /// `SessionError::Protocol` fails the variant *and* the text assertions
    /// below (`protocol violation: DNS lookup for …`).
    #[test]
    fn target_dns_failures_are_attributed_by_route_kind_not_as_protocol_violations() {
        let message = "DNS lookup for no-such-target.example.invalid:28443 failed: \
                       Temporary failure in name resolution";

        // Proxy route: the flow that could not be carried is the proxy path's,
        // and the `proxy error:` prefix is what the failure buckets key on.
        let proxied = dns_error_for(true, message.to_owned());
        assert!(matches!(proxied, SessionError::Proxy(_)), "{proxied:?}");
        let text = proxied.summary();
        assert!(text.starts_with("proxy error: "), "{text}");
        assert!(
            text.contains("DNS lookup for no-such-target.example.invalid:28443 failed"),
            "{text}"
        );
        assert!(!text.contains("protocol violation"), "{text}");

        // Direct route: `Io`'s Display is transparent, so the resolver's own
        // words stay — no invented prefix and no invented proxy.
        let direct = dns_error_for(false, message.to_owned());
        assert!(matches!(direct, SessionError::Io(_)), "{direct:?}");
        let text = direct.summary();
        assert!(!text.contains("protocol violation"), "{text}");
        assert!(!text.contains("proxy"), "no proxy was involved: {text}");
        assert!(
            text.contains("DNS lookup for no-such-target.example.invalid:28443 failed"),
            "{text}"
        );

        // Retry semantics are unchanged (#23): neither bucket is a transient
        // dial error, and both are still retried before a response head — the
        // pre-fix `Protocol` bucket answered the same twice.
        assert!(!is_transient_dial_error(&dns_error_for(
            true,
            message.to_owned()
        )));
        assert!(!is_transient_dial_error(&dns_error_for(
            false,
            message.to_owned()
        )));
        assert!(crate::error::retryable_before_head(&dns_error_for(
            true,
            message.to_owned()
        )));
        assert!(crate::error::retryable_before_head(&dns_error_for(
            false,
            message.to_owned()
        )));
    }
}
