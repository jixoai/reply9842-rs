//! Client configuration: listener, tunnel target, feature policy and routes.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

/// Transport kind used when dialing a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportKind {
    /// Use the transport already configured on the route; fall back to TCP.
    #[default]
    Auto,
    /// TCP + TLS with ALPN `reply9842/3`.
    Tcp,
    /// QUIC with ALPN `reply9842/3`.
    Quic,
}

impl TransportKind {
    /// Lower-case name used in diagnostics and event records.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Tcp => "tcp",
            Self::Quic => "quic",
        }
    }
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-layer runtime switch (`off | auto | on`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FeatureSwitch {
    /// Never enable the layer.
    #[default]
    Off,
    /// Enable per request when the traffic looks like AI/SSE.
    Auto,
    /// Always enable the layer.
    On,
}

impl FeatureSwitch {
    /// Whether the layer is enabled at all (either fixed or by classifier).
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Lower-case name used in diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::On => "on",
        }
    }
}

impl fmt::Display for FeatureSwitch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Feature policy for the optional AI-SSE layers.
///
/// Every layer has three positions:
///
/// - `Off` bypasses the layer completely: no history lookup, no dictionary,
///   no compression request, nothing added to the tunnel stream;
/// - `On` enables the layer unconditionally;
/// - `Auto` is the Phase 1 pass-through for `delta`/`downlink-zstd`: the
///   traffic classifier has not landed yet, so `Auto` currently behaves like
///   `Off` for those two layers and like `On` for `resume`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeaturePolicy {
    /// Delta request encoding (dcz2).
    pub delta: FeatureSwitch,
    /// Response compression (downlink zstd).
    pub downlink_zstd: FeatureSwitch,
    /// Response retention plus `RESUME` orchestration.
    pub resume: FeatureSwitch,
    /// Idempotent replay: may the server answer a repeated request from the
    /// idempotency region instead of contacting the upstream?
    ///
    /// A plugin, not a layer: it changes no byte of the traffic, it only lets
    /// the server skip a call. Off is therefore fully equivalent to the
    /// previous behaviour — the client simply does not set the request flag,
    /// and the server has nothing to serve.
    ///
    /// `Auto` behaves like `On` here, and unlike `delta`/`downlink` it cannot
    /// depend on the traffic classifier: whether a request is a *repeat* is
    /// only knowable with a key the classifier already computed, and a
    /// replay-only-on-some-requests policy would make hit rates depend on a
    /// heuristic. The Owner's requirement is "on by default, switchable", which
    /// this is.
    pub replay: FeatureSwitch,
}

impl FeaturePolicy {
    /// Every layer off; the plain streaming tunnel.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            delta: FeatureSwitch::Off,
            downlink_zstd: FeatureSwitch::Off,
            resume: FeatureSwitch::Off,
            replay: FeatureSwitch::Off,
        }
    }

    /// `resume` on, everything else off.
    #[must_use]
    pub const fn resume_only() -> Self {
        Self {
            delta: FeatureSwitch::Off,
            downlink_zstd: FeatureSwitch::Off,
            resume: FeatureSwitch::On,
            replay: FeatureSwitch::Off,
        }
    }

    /// The delta layer for the AI-SSE optimization group, everything else off.
    #[must_use]
    pub const fn delta_only() -> Self {
        Self {
            delta: FeatureSwitch::On,
            downlink_zstd: FeatureSwitch::Off,
            resume: FeatureSwitch::Off,
            replay: FeatureSwitch::Off,
        }
    }

    /// The downlink compression layer, everything else off.
    #[must_use]
    pub const fn downlink_only() -> Self {
        Self {
            delta: FeatureSwitch::Off,
            downlink_zstd: FeatureSwitch::On,
            resume: FeatureSwitch::Off,
            replay: FeatureSwitch::Off,
        }
    }

    /// Whether the delta layer is active for this request.
    #[must_use]
    pub const fn delta_active(&self) -> bool {
        matches!(self.delta, FeatureSwitch::On)
    }

    /// Whether the downlink zstd layer is active for this request.
    #[must_use]
    pub const fn downlink_active(&self) -> bool {
        matches!(self.downlink_zstd, FeatureSwitch::On)
    }

    /// Whether idempotent replay is active for this request.
    ///
    /// `Auto` counts as active: the layer has no traffic classifier, and asking
    /// for it costs nothing when the server cannot serve a repeat (the request
    /// simply goes to the upstream). `Off` is the only position that suppresses
    /// the request flag entirely, which is what makes "off" byte-identical to
    /// the behaviour before the plugin existed.
    #[must_use]
    pub const fn replay_active(&self) -> bool {
        !matches!(self.replay, FeatureSwitch::Off)
    }

    /// Validates the policy against what the binary can honour.
    ///
    /// Both layers are compiled in, so every combination is accepted; the
    /// check remains so a future build without a layer can reject `On` instead
    /// of silently ignoring it. `history_dir` must be non-empty for `delta=On`
    /// because the delta layer needs a baseline store to pick from.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] when `delta=On` is requested without a
    /// usable history directory.
    pub fn validate(&self, history_dir: &std::path::Path) -> Result<(), crate::ClientError> {
        if self.delta_active() && history_dir.as_os_str().is_empty() {
            return Err(crate::ClientError::Config {
                message: "delta = On requires a non-empty history_dir".to_owned(),
            });
        }
        Ok(())
    }
}

/// How a route reaches the tunnel server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    /// Dial the server directly, optionally binding a local source address.
    Direct {
        /// Optional source IP to bind before connecting.
        local_addr: Option<std::net::IpAddr>,
    },
    /// Dial through an HTTP `CONNECT` proxy.
    Proxy {
        /// Proxy URL as accepted by
        /// [`r9842_transport::proxy::ProxySpec::parse`].
        proxy: String,
    },
}

impl RouteTarget {
    /// Short kind name used in diagnostics.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Direct { .. } => "direct",
            Self::Proxy { .. } => "proxy",
        }
    }
}

/// One outbound route to the tunnel server.
///
/// Routes are validated once at startup and then treated as immutable; only
/// the runtime health score changes while the client runs.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteConfig {
    /// Stable, user-visible identifier; unique within a [`Config`].
    pub id: String,
    /// When `false` the route is configured but never selected.
    pub enabled: bool,
    /// Tunnel `host:port` this route dials.
    pub server: String,
    /// TLS SNI name; defaults to the host part of `server`.
    pub server_name: Option<String>,
    /// Transport override for this route.
    pub transport: TransportKind,
    /// How the route reaches `server`.
    pub target: RouteTarget,
    /// Disable certificate verification (self-signed deployments only).
    pub insecure: bool,
    /// Initial score weight; higher is preferred when estimates tie.
    pub weight: f64,
}

impl RouteConfig {
    /// Creates an enabled direct route with default weight and transport.
    #[must_use]
    pub fn direct(id: impl Into<String>, server: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            enabled: true,
            server: server.into(),
            server_name: None,
            transport: TransportKind::Auto,
            target: RouteTarget::Direct { local_addr: None },
            insecure: false,
            weight: 1.0,
        }
    }

    /// Creates an enabled direct route that binds `local_addr`.
    #[must_use]
    pub fn direct_bound(
        id: impl Into<String>,
        server: impl Into<String>,
        local_addr: std::net::IpAddr,
    ) -> Self {
        Self {
            target: RouteTarget::Direct {
                local_addr: Some(local_addr),
            },
            ..Self::direct(id, server)
        }
    }

    /// Creates an enabled route that dials through an HTTP CONNECT proxy.
    #[must_use]
    pub fn proxy(
        id: impl Into<String>,
        server: impl Into<String>,
        proxy: impl Into<String>,
    ) -> Self {
        Self {
            target: RouteTarget::Proxy {
                proxy: proxy.into(),
            },
            ..Self::direct(id, server)
        }
    }

    /// Splits `server` into host and port; port defaults to 28443.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] when the authority cannot be parsed or
    /// the port is zero.
    pub fn host_port(&self) -> Result<(String, u16), crate::ClientError> {
        let (host, port) =
            split_host_port(&self.server).ok_or_else(|| crate::ClientError::Config {
                message: format!(
                    "route `{}`: server must be host:port, got {:?}",
                    self.id, self.server
                ),
            })?;
        if host.is_empty() {
            return Err(crate::ClientError::Config {
                message: format!("route `{}`: server host is empty", self.id),
            });
        }
        let port = match port {
            Some(0) => {
                return Err(crate::ClientError::Config {
                    message: format!("route `{}`: server port must not be zero", self.id),
                });
            }
            Some(port) => port,
            None => DEFAULT_TUNNEL_PORT,
        };
        Ok((host, port))
    }

    /// TLS SNI name: the explicit `server_name`, else the host part.
    ///
    /// # Errors
    ///
    /// Same as [`RouteConfig::host_port`].
    pub fn sni(&self) -> Result<String, crate::ClientError> {
        match &self.server_name {
            Some(name) if !name.is_empty() => Ok(name.clone()),
            _ => Ok(self.host_port()?.0),
        }
    }
}

/// Tunnel port used when a route omits one.
pub const DEFAULT_TUNNEL_PORT: u16 = 28443;

/// Splits `host:port` while keeping bracketed IPv6 literals intact.
fn split_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some("") => None,
            Some(port) => Some(port.parse().ok()?),
            None if tail.is_empty() => None,
            None => return None,
        };
        return Some((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => {
            if host.contains(':') {
                // Bare IPv6 without brackets: accept it as host-only.
                return Some((authority.to_owned(), None));
            }
            Some((host.to_owned(), Some(port.parse().ok()?)))
        }
        None => Some((authority.to_owned(), None)),
    }
}

/// Everything the kernel needs; owned by the host application.
#[derive(Clone)]
pub struct Config {
    /// Local HTTP/1.1 listener address.
    pub listen: SocketAddr,
    /// Tunnel target `host:port`. Used as the `Host` value sent upstream and
    /// as the default route when [`Config::routes`] is empty.
    pub server: String,
    /// TLS SNI for the default route; defaults to the host of `server`.
    pub server_name: Option<String>,
    /// Tunnel auth token carried in `HELLO`.
    pub auth_token: Option<Vec<u8>>,
    /// Transport selection for the default route.
    pub transport: TransportKind,
    /// Runtime feature switches.
    pub features: FeaturePolicy,
    /// Directory for the content-addressed base history.
    pub history_dir: PathBuf,
    /// Byte budget for the base history.
    pub history_bytes: u64,
    /// Ordered routes; empty means one direct route to `server`.
    pub routes: Vec<RouteConfig>,
    /// Lazily loaded secret provider (token, proxy credentials).
    ///
    /// Never logged. Phase 1 only uses it to keep host wiring stable; the
    /// tunnel token comes from [`Config::auth_token`].
    pub secrets: Arc<dyn Fn() -> Option<Vec<u8>> + Send + Sync>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("server", &self.server)
            .field("server_name", &self.server_name)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .field("transport", &self.transport)
            .field("features", &self.features)
            .field("history_dir", &self.history_dir)
            .field("history_bytes", &self.history_bytes)
            .field("routes", &self.routes)
            .finish_non_exhaustive()
    }
}

impl Config {
    /// Creates a loopback listener configuration for `server`.
    #[must_use]
    pub fn new(listen: SocketAddr, server: impl Into<String>) -> Self {
        Self {
            listen,
            server: server.into(),
            server_name: None,
            auth_token: None,
            transport: TransportKind::Auto,
            features: FeaturePolicy::default(),
            history_dir: PathBuf::new(),
            history_bytes: 0,
            routes: Vec::new(),
            secrets: Arc::new(|| None),
        }
    }

    /// Validates the listener and every route and fills the default route.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] for duplicate route ids, no enabled
    /// route, unparsable server authorities, non-positive route weights, or a
    /// `delta = On` policy without a history directory.
    pub fn normalize(self) -> Result<Self, crate::ClientError> {
        self.features.validate(&self.history_dir)?;
        let mut cfg = self;
        if cfg.routes.is_empty() {
            cfg.routes.push(RouteConfig {
                server_name: cfg.server_name.clone(),
                transport: cfg.transport,
                ..RouteConfig::direct("default", cfg.server.clone())
            });
        }
        let mut ids = std::collections::HashSet::new();
        for route in &cfg.routes {
            if route.id.is_empty() {
                return Err(crate::ClientError::Config {
                    message: "route id must not be empty".to_owned(),
                });
            }
            if !ids.insert(route.id.clone()) {
                return Err(crate::ClientError::Config {
                    message: format!("duplicate route id {:?}", route.id),
                });
            }
            if !route.weight.is_finite() || route.weight <= 0.0 {
                return Err(crate::ClientError::Config {
                    message: format!("route `{}`: weight must be positive and finite", route.id),
                });
            }
            route.host_port()?;
            route.sni()?;
        }
        if !cfg.routes.iter().any(|route| route.enabled) {
            return Err(crate::ClientError::Config {
                message: "at least one route must be enabled".to_owned(),
            });
        }
        Ok(cfg)
    }

    /// The `Host` header value forwarded upstream: the configured tunnel
    /// authority, never a client-supplied one.
    #[must_use]
    pub fn upstream_host(&self) -> &str {
        &self.server
    }
}
