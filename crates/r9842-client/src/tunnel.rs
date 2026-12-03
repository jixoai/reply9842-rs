//! Route dialing and per-route connection pools.
//!
//! One [`RoutePool`] per enabled route; Phase 1 keeps at most one idle session
//! per route and drops it after [`IDLE_TIMEOUT`]. This is deliberately simpler
//! than the Go pool: a request that needs a session either takes the idle one
//! or dials fresh, and a session is only returned when the exchange finished
//! cleanly. `r9842-session` owns framing; this module owns *how the bytes reach
//! the server* (direct, source-bound, or through an HTTP CONNECT proxy).
//!
//! Resume reconnects must return to the same route; [`Engine`](crate::pipeline)
//! never re-picks for a resume, it calls [`RoutePool::take`] on the recorded
//! route index.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use r9842_transport::tls::TlsConnector;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::lookup_host;
use tokio::sync::Mutex;

use crate::config::{RouteConfig, RouteTarget, TransportKind};
use crate::error::SessionError;
use crate::session::{Session, SessionConfig, client_features};

/// Time an idle pooled session may be reused.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// How many idle sessions one route keeps for reuse.
///
/// The pool only ever hands out idle sessions; when every slot is busy a request
/// dials a fresh connection. This number matters under concurrency: with a
/// single slot, an n-way burst dials `n-1` new connections every round trip.
/// Measured with 10 concurrent clients: 16.6k requests / 10 s produced 378
/// `EADDRNOTAVAIL` 502s (local ephemeral port exhaustion) when the pool had one
/// slot. The Go client keeps 4 (`defaultMaxIdle`).
///
/// The cap must exceed the caller's steady-state concurrency, not just equal
/// it: with 10 concurrent requests and 8 slots, two sessions are dropped on
/// every hand-back and re-dialed immediately, which is worse than no pool at
/// all (measured: 5.2k dials in 10 s). 32 leaves headroom for a 10-30 way
/// agent burst while idle sessions still expire after [`IDLE_TIMEOUT`].
pub const DEFAULT_MAX_IDLE_PER_ROUTE: usize = 32;

/// Total budget for one dial: DNS, TCP/QUIC connect, TLS and HELLO.
///
/// `docs/wire-v3.md` §9 budgets 10 s. The budget bounds the whole attempt, so
/// a black-holed address or a slow resolver cannot hang a request past it.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// A boxed tunnel byte stream.
pub trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> TunnelStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// The stream type every session is parameterized over.
pub type BoxedStream = Box<dyn TunnelStream>;

/// One HELLO-established session over a boxed stream.
pub type BoxedSession = Session<BoxedStream>;

/// A dialed session plus the transport name used for accounting.
struct Dialed {
    session: BoxedSession,
    transport: &'static str,
}

/// Idle session with the time it was returned to the pool.
struct Idle {
    session: BoxedSession,
    transport: &'static str,
    since: Instant,
}

/// A session handed out by [`RoutePool::take`].
pub struct Leased {
    /// The live session.
    pub session: BoxedSession,
    /// Transport name (`tcp`/`quic`).
    pub transport: &'static str,
    /// Whether the session came from the pool rather than a fresh dial.
    pub reused: bool,
}

impl Leased {
    /// Returns the session to the pool when the exchange ended cleanly.
    pub async fn release(self, pool: &RoutePool, reusable: bool) {
        if reusable && !self.session.is_broken() {
            pool.put(self.session, self.transport).await;
        }
    }
}

/// Per-route session pool.
///
/// Keeps up to [`DEFAULT_MAX_IDLE_PER_ROUTE`] idle sessions. All slots are
/// protected by one mutex, but the critical section only moves an `Idle` in or
/// out — no I/O, no allocation — so it satisfies the "no I/O under a lock"
/// invariant (`docs/concurrency-invariants.md` I1).
pub struct RoutePool {
    idle: Mutex<Vec<Idle>>,
    max_idle: usize,
}

impl Default for RoutePool {
    fn default() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            max_idle: DEFAULT_MAX_IDLE_PER_ROUTE,
        }
    }
}

impl std::fmt::Debug for RoutePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutePool")
            .field("max_idle", &self.max_idle)
            .finish_non_exhaustive()
    }
}

impl RoutePool {
    /// Creates an empty pool with the default slot count.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty pool with an explicit slot count (0 disables reuse).
    #[must_use]
    pub fn with_max_idle(max_idle: usize) -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            max_idle,
        }
    }

    /// Takes an idle session or dials a new one.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] when every resolved address fails to connect
    /// or the HELLO exchange is rejected.
    pub async fn take(
        &self,
        route: &RouteConfig,
        cfg: &crate::config::Config,
        head_timeout: Duration,
    ) -> Result<Leased, SessionError> {
        if let Some(leased) = self.take_idle().await {
            return Ok(leased);
        }
        let dialed = dial(route, cfg, head_timeout).await?;
        Ok(Leased {
            session: dialed.session,
            transport: dialed.transport,
            reused: false,
        })
    }

    async fn take_idle(&self) -> Option<Leased> {
        let mut slots = self.idle.lock().await;
        // LIFO: the most recently returned session is the most likely to be
        // healthy and still warm.
        while let Some(entry) = slots.pop() {
            if entry.since.elapsed() > IDLE_TIMEOUT || entry.session.is_broken() {
                continue; // drop stale/broken and look at the next slot
            }
            return Some(Leased {
                session: entry.session,
                transport: entry.transport,
                reused: true,
            });
        }
        None
    }

    async fn put(&self, session: BoxedSession, transport: &'static str) {
        if self.max_idle == 0 {
            return; // reuse disabled: let the session drop
        }
        let mut slots = self.idle.lock().await;
        if slots.len() >= self.max_idle {
            return; // pool full: let the extra session drop
        }
        slots.push(Idle {
            session,
            transport,
            since: Instant::now(),
        });
    }

    /// Number of idle sessions currently parked (diagnostics/tests).
    pub async fn idle_count(&self) -> usize {
        self.idle.lock().await.len()
    }

    /// Drops any idle session (shutdown path).
    pub async fn clear(&self) {
        let mut slots = self.idle.lock().await;
        slots.clear();
    }
}

/// Dials `route` and completes `HELLO`.
///
/// `cfg.auth_token` is the token for every route; per-route tokens are not part
/// of the Phase 1 contract. The advertised feature bits follow
/// `cfg.features`: only layers explicitly `On` are requested, so a server never
/// compresses or deltas a response the client cannot consume.
async fn dial(
    route: &RouteConfig,
    cfg: &crate::config::Config,
    head_timeout: Duration,
) -> Result<Dialed, SessionError> {
    match tokio::time::timeout(DIAL_TIMEOUT, dial_within(route, cfg, head_timeout)).await {
        Ok(result) => result,
        Err(_) => Err(SessionError::Timeouts { phase: "dial" }),
    }
}

/// One dial attempt inside the [`DIAL_TIMEOUT`] budget.
async fn dial_within(
    route: &RouteConfig,
    cfg: &crate::config::Config,
    head_timeout: Duration,
) -> Result<Dialed, SessionError> {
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

    let mut addresses = lookup_host((host.as_str(), port)).await.map_err(|source| {
        SessionError::Protocol(format!("DNS lookup for {host}:{port} failed: {source}"))
    })?;
    let mut last_error = None;
    for address in addresses.by_ref() {
        let attempt = match transport {
            Transport::Tcp => dial_tcp(route, address, &sni, &session_cfg).await,
            Transport::Quic => dial_quic(route, address, &sni, &session_cfg).await,
        };
        match attempt {
            Ok(dialed) => return Ok(dialed),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        SessionError::Protocol(format!(
            "DNS lookup for {host}:{port} returned no addresses"
        ))
    }))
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
    address: std::net::SocketAddr,
    sni: &str,
    session_cfg: &SessionConfig,
) -> Result<Dialed, SessionError> {
    let connector = if route.insecure {
        TlsConnector::insecure()
    } else {
        TlsConnector::verified()
    }
    .map_err(|source| SessionError::Protocol(source.to_string()))?;
    let stream: BoxedStream = match &route.target {
        RouteTarget::Direct { local_addr } => match local_addr {
            Some(ip) => connect_bound(&connector, address, *ip, sni).await?,
            None => Box::new(
                connector
                    .connect(address, sni)
                    .await
                    .map_err(transport_error)?,
            ),
        },
        RouteTarget::Proxy { proxy } => {
            let spec = r9842_transport::proxy::ProxySpec::parse(proxy)
                .map_err(|source| SessionError::Protocol(source.to_string()))?;
            Box::new(
                connector
                    .connect_via_proxy_authority(&spec, &authority(address), sni)
                    .await
                    .map_err(transport_error)?,
            )
        }
    };
    let session = Session::handshake(stream, session_cfg.clone()).await?;
    Ok(Dialed {
        session,
        transport: "tcp",
    })
}

#[cfg(feature = "quic")]
async fn dial_quic(
    route: &RouteConfig,
    address: std::net::SocketAddr,
    sni: &str,
    session_cfg: &SessionConfig,
) -> Result<Dialed, SessionError> {
    let dialer = if route.insecure {
        r9842_transport::quic::QuicDialer::insecure()
    } else {
        r9842_transport::quic::QuicDialer::verified()
    }
    .map_err(|source| SessionError::Protocol(source.to_string()))?;
    let stream = dialer.dial(address, sni).await.map_err(transport_error)?;
    let session = Session::handshake(Box::new(stream) as BoxedStream, session_cfg.clone()).await?;
    Ok(Dialed {
        session,
        transport: "quic",
    })
}

#[cfg(not(feature = "quic"))]
async fn dial_quic(
    _route: &RouteConfig,
    _address: std::net::SocketAddr,
    _sni: &str,
    _session_cfg: &SessionConfig,
) -> Result<Dialed, SessionError> {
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

fn authority(address: std::net::SocketAddr) -> String {
    match address {
        std::net::SocketAddr::V4(addr) => format!("{}:{}", addr.ip(), addr.port()),
        std::net::SocketAddr::V6(addr) => format!("[{}]:{}", addr.ip(), addr.port()),
    }
}

fn transport_error(source: r9842_transport::TransportError) -> SessionError {
    use r9842_transport::TransportError;
    match source {
        TransportError::Timeout { phase, timeout } => {
            SessionError::Protocol(format!("{phase} timed out after {timeout:?}"))
        }
        TransportError::Io(io_error) => SessionError::Io(io_error),
        other => SessionError::Protocol(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_formats_ipv6_with_brackets() {
        let addr: std::net::SocketAddr = "[::1]:28443".parse().unwrap();
        assert_eq!(authority(addr), "[::1]:28443");
    }
}
