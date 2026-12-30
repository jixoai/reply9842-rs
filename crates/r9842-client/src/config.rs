//! Client configuration: listener, tunnel target, feature policy and routes.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};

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

/// Per-layer runtime switch (`off | on`).
///
/// Phase 1's three-position `FeatureSwitch` is gone: `auto` promised a traffic
/// classifier that never shipped, and the two features it governed have
/// opposite defaults, so an `auto` that meant "off" for downlink and "on" for
/// replay was a trap. A layer is now either off or on, explicitly.
///
/// Old configuration files are the one exception: [`FeaturePolicy`]'s field
/// deserializers still accept `"auto"` for one release and map it to the old
/// effective value. The CLI does **not** accept it (see `r9842-cli`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Toggle {
    /// Never enable the layer.
    #[default]
    Off,
    /// Always enable the layer.
    On,
}

impl Toggle {
    /// Whether the layer is enabled.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::On)
    }

    /// Lower-case name used in diagnostics and configuration files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }
}

impl fmt::Display for Toggle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Feature policy for the optional AI-SSE layers.
///
/// Every layer has exactly two positions:
///
/// - `Off` bypasses the layer completely: no history lookup, no dictionary,
///   no compression request, nothing added to the tunnel stream;
/// - `On` enables the layer unconditionally.
///
/// Defaults are per layer rather than global: `replay` is `On` (on by default,
/// switchable off), while `delta`, `downlink_zstd` and the library-level
/// `resume` default to `Off`. The CLI passes `resume = On` explicitly so its
/// pre-collapse behaviour is preserved.
///
/// # Configuration-file migration
///
/// `FeaturePolicy` is the shape a host's configuration file deserializes into.
/// Files written before the `FeatureSwitch` collapse may contain `"auto"`; the
/// field deserializers below map it to the value that spelling actually
/// produced (`downlink_zstd`/`delta`: `Off`, `replay`/`resume`: `On`). Unknown
/// values such as `"yes"` are still errors. This shim exists for configuration
/// files only — the CLI rejects `auto` outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturePolicy {
    /// Delta request encoding (dcz2).
    #[serde(default = "toggle_off", deserialize_with = "deserialize_auto_as_off")]
    pub delta: Toggle,
    /// Response compression (downlink zstd).
    #[serde(default = "toggle_off", deserialize_with = "deserialize_auto_as_off")]
    pub downlink_zstd: Toggle,
    /// Response retention plus `RESUME` orchestration.
    ///
    /// A configuration file that says `"auto"` keeps the old effective value
    /// (`On`); an absent field takes the library default (`Off`).
    #[serde(default = "toggle_off", deserialize_with = "deserialize_auto_as_on")]
    pub resume: Toggle,
    /// Idempotent replay: may the server answer a repeated request from the
    /// idempotency region instead of contacting the upstream?
    ///
    /// A plugin, not a layer: it changes no byte of the traffic, it only lets
    /// the server skip a call. `Off` is therefore fully equivalent to the
    /// previous behaviour — the client simply does not set the request flag,
    /// and the server has nothing to serve.
    ///
    /// Default `On`: "on by default, switchable" is the maintainer's requirement.
    #[serde(default = "toggle_on", deserialize_with = "deserialize_auto_as_on")]
    pub replay: Toggle,
}

/// Serde default for a field whose absent value is `Off`.
fn toggle_off() -> Toggle {
    Toggle::Off
}

/// Serde default for a field whose absent value is `On`.
fn toggle_on() -> Toggle {
    Toggle::On
}

/// One-shot configuration-file migration: the old `delta`/`downlink` spelling
/// `"auto"` behaved like `Off`.
fn deserialize_auto_as_off<'de, D>(deserializer: D) -> Result<Toggle, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_toggle_migrating_auto(deserializer, Toggle::Off)
}

/// One-shot configuration-file migration: the old `resume`/`replay` spelling
/// `"auto"` behaved like `On`.
fn deserialize_auto_as_on<'de, D>(deserializer: D) -> Result<Toggle, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_toggle_migrating_auto(deserializer, Toggle::On)
}

/// Shared body of the two migration shims.
///
/// TODO(#18): delete this shim and the `deserialize_with` attributes once no
/// configuration file written before the collapse can still be loaded.
fn deserialize_toggle_migrating_auto<'de, D>(
    deserializer: D,
    auto: Toggle,
) -> Result<Toggle, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(Toggle::Off),
        "on" => Ok(Toggle::On),
        // Legacy configuration files only: `auto` is gone from the type and
        // rejected by the CLI, but a file must keep loading with the value it
        // always actually produced.
        "auto" => Ok(auto),
        _ => Err(serde::de::Error::custom(format!(
            "invalid switch {raw:?}: expected \"off\" or \"on\" \
             (\"auto\" was removed; downlink defaults to off, replay to on)"
        ))),
    }
}

impl Default for FeaturePolicy {
    fn default() -> Self {
        Self {
            delta: Toggle::Off,
            downlink_zstd: Toggle::Off,
            resume: Toggle::Off,
            replay: Toggle::On,
        }
    }
}

impl FeaturePolicy {
    /// Every layer off; the plain streaming tunnel.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            delta: Toggle::Off,
            downlink_zstd: Toggle::Off,
            resume: Toggle::Off,
            replay: Toggle::Off,
        }
    }

    /// `resume` on, everything else off.
    #[must_use]
    pub const fn resume_only() -> Self {
        Self {
            delta: Toggle::Off,
            downlink_zstd: Toggle::Off,
            resume: Toggle::On,
            replay: Toggle::Off,
        }
    }

    /// The delta layer for the AI-SSE optimization group, everything else off.
    #[must_use]
    pub const fn delta_only() -> Self {
        Self {
            delta: Toggle::On,
            downlink_zstd: Toggle::Off,
            resume: Toggle::Off,
            replay: Toggle::Off,
        }
    }

    /// The downlink compression layer, everything else off.
    #[must_use]
    pub const fn downlink_only() -> Self {
        Self {
            delta: Toggle::Off,
            downlink_zstd: Toggle::On,
            resume: Toggle::Off,
            replay: Toggle::Off,
        }
    }

    /// Whether the delta layer is active for this request.
    #[must_use]
    pub const fn delta_active(&self) -> bool {
        matches!(self.delta, Toggle::On)
    }

    /// Whether the downlink zstd layer is active for this request.
    #[must_use]
    pub const fn downlink_active(&self) -> bool {
        matches!(self.downlink_zstd, Toggle::On)
    }

    /// Whether idempotent replay is active for this request.
    ///
    /// `Off` is the only position that suppresses the request flag entirely,
    /// which is what makes "off" byte-identical to the behaviour before the
    /// plugin existed. `On` is the default.
    #[must_use]
    pub const fn replay_active(&self) -> bool {
        matches!(self.replay, Toggle::On)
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
        ///
        /// A route's own value wins over [`Config::local_addr`]; it is set by
        /// [`RouteConfig::direct_bound`] or a host constructing routes
        /// programmatically.
        local_addr: Option<std::net::IpAddr>,
    },
    /// Dial through an HTTP `CONNECT` proxy.
    Proxy {
        /// Proxy URL as accepted by
        /// [`r9842_transport::proxy::ProxySpec::parse`].
        proxy: String,
    },
    /// 服务直连: speak plain HTTPS (ALPN `http/1.1`) to the upstream service
    /// (for example a CDN edge-fronted API) without the reply9842 tunnel.
    ///
    /// It competes with tunnel routes in the same completion-time model, priced
    /// in its plaintext byte domain: only when its predicted completion time
    /// is lower (or tunnel lines are saturated/unavailable) is it selected.
    /// The request is forwarded as normalized HTTP over TLS to `server`.
    Service {
        /// Optional source IP to bind before connecting.
        local_addr: Option<std::net::IpAddr>,
    },
}

impl RouteTarget {
    /// Short kind name used in diagnostics.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Direct { .. } => "direct",
            Self::Proxy { .. } => "proxy",
            Self::Service { .. } => "service",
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

    /// Creates an enabled service-direct route (HTTPS upstream, no tunnel).
    #[must_use]
    pub fn service(id: impl Into<String>, server: impl Into<String>) -> Self {
        Self {
            target: RouteTarget::Service { local_addr: None },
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

    /// Authority used as the `Host` header for a service-direct route.
    ///
    /// `serverName` when configured, otherwise the host part of `server`.
    /// Default ports are omitted (`https` 443 / `http` 80) so the vhost
    /// matches what a browser or edge expects.
    #[must_use]
    pub fn service_authority(&self) -> String {
        let (host, port) = split_host_port(&self.server).unwrap_or((self.server.clone(), None));
        let authority_host = self
            .server_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or(host);
        match port {
            Some(port) if port != 443 && port != 80 => format!("{authority_host}:{port}"),
            _ => authority_host,
        }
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

/// Parses a configured source address.
///
/// Accepts a bare IP (`192.0.2.10`) or `IP:PORT` with any port
/// (`192.0.2.10:0`, `[::1]:0`), which is the Go reference's spelling
/// (`Dialer.localAddr` in `internal/transport/tunnel.go` joins a bare IP with
/// `:0` before resolving). Ports are meaningless for binding an outbound
/// source address — the kernel picks an ephemeral one — but accepting `:0`
/// keeps a value copied from a `net.Dialer.LocalAddr` example working, and a
/// non-zero port is accepted rather than silently ignored, because it is a
/// legitimate request to fix that port.
///
/// Empty or whitespace-only is `Ok(None)`: unset.
///
/// # Errors
///
/// Returns [`ClientError::Config`] naming the offending value and what to type.
/// It is deliberately a config-time error, not a dial-time one: a bad source
/// address that only fails at dial time makes the client "saves fine but always
/// misbehaves", and the operator then reads a `tcp tls: EOF`-shaped failure
/// with no hint that the binding is the cause.
fn parse_local_addr(value: Option<&str>) -> Result<Option<std::net::IpAddr>, crate::ClientError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let invalid = || crate::ClientError::Config {
        message: format!(
            "local_addr {raw:?} is not an IP address: expected a bare IP such as \
             `192.0.2.10` or `IP:PORT` such as `192.0.2.10:0`"
        ),
    };
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Ok(Some(ip));
    }
    // `IP:PORT` spellings: `1.2.3.4:0` or `[::1]:0`.
    if let Ok(socket) = trimmed.parse::<SocketAddr>() {
        return Ok(Some(socket.ip()));
    }
    // Bracketed IPv6 without a port, `[::1]`.
    if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        if let Ok(ip) = inner.parse::<std::net::IpAddr>() {
            return Ok(Some(ip));
        }
    }
    Err(invalid())
}

/// Validates and normalizes [`Config::local_api_key`].
///
/// Whitespace-only values mean "unset" (`None`). A non-empty key is preserved
/// byte-for-byte, except that control characters (including CR/LF and DEL) are
/// rejected: a key containing them could never be sent in an HTTP header cleanly
/// and would make the listener impossible to satisfy. Error messages are fixed
/// and never include the key value.
fn normalize_local_api_key(value: Option<&str>) -> Result<Option<String>, crate::ClientError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    if raw.chars().any(char::is_control) {
        return Err(crate::ClientError::Config {
            message: "local_api_key must not contain control characters".to_owned(),
        });
    }
    Ok(Some(raw.to_owned()))
}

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

/// RFC 9110 token byte allowed in an injected header name.
fn is_header_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
    ) || byte.is_ascii_alphanumeric()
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
    /// Optional API key required from local HTTP clients.
    ///
    /// When `Some`, every incoming request must present this exact key in
    /// `Authorization: Bearer <key>` or `x-api-key: <key>`; missing or
    /// mismatched credentials receive HTTP 401. Accepted requests have their
    /// incoming `authorization` and `x-api-key` headers stripped before
    /// [`Config::inject_headers`] are applied, so the local key never reaches
    /// upstream. `None` (and whitespace-only input after [`Config::normalize`])
    /// preserves the unauthenticated listener behavior. Never logged.
    pub local_api_key: Option<String>,
    /// Transport selection for the default route.
    pub transport: TransportKind,
    /// Runtime feature switches.
    pub features: FeaturePolicy,
    /// Directory for the content-addressed base history.
    pub history_dir: PathBuf,
    /// Byte budget for the base history.
    pub history_bytes: u64,
    /// Client-level default source address for **direct** routes.
    ///
    /// Accepted spellings are a bare IP (`192.0.2.10`) or `IP:PORT`
    /// (`192.0.2.10:0`, `[::1]:0`). `normalize` parses it once, then copies
    /// the IP into every direct route that has no source address of its own,
    /// and rewrites the field to the canonical `IpAddr::to_string()` form — so
    /// the value read back after `normalize` is the address that will be
    /// bound, not the operator's spelling of it.
    ///
    /// A route's own [`RouteTarget::Direct::local_addr`] wins over this
    /// default; a proxy route never inherits it. That is the Go reference's
    /// precedence (`normalizeRoutes` in `internal/relayclient/runner.go`):
    /// `-local-addr` is a global escape from proxy hijacking, so it applies to
    /// every direct route that did not name an address itself, and it never
    /// applies to a proxy route — there the proxy process opens the connection,
    /// and binding the client's NIC would fight the proxy's own routing.
    ///
    /// Empty or whitespace-only means "unset": the kernel picks the source
    /// address, which is the behaviour every deployment had before this field
    /// existed. `None` (not `Some("")`) is the canonical unset value after
    /// `normalize`.
    pub local_addr: Option<String>,
    /// Ordered routes; empty means one direct route to `server`.
    pub routes: Vec<RouteConfig>,
    /// Extra request headers injected after normalization (for example the
    /// upstream API key). A name listed here replaces any client
    /// value of the same name (case-insensitively); `Host` and hop-by-hop
    /// headers are refused at normalization. Values may be secrets and are
    /// never logged.
    pub inject_headers: Vec<(String, String)>,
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
            .field(
                "local_api_key",
                &self.local_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("transport", &self.transport)
            .field("features", &self.features)
            .field("history_dir", &self.history_dir)
            .field("history_bytes", &self.history_bytes)
            .field("local_addr", &self.local_addr)
            .field("routes", &self.routes)
            .field(
                "inject_headers",
                &self
                    .inject_headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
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
            local_api_key: None,
            transport: TransportKind::Auto,
            features: FeaturePolicy::default(),
            history_dir: PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: Vec::new(),
            inject_headers: Vec::new(),
            secrets: Arc::new(|| None),
        }
    }

    /// Validates the listener and every route and fills the default route.
    ///
    /// Source-address precedence, applied to **direct** routes only:
    ///
    /// 1. a route's own [`RouteTarget::Direct::local_addr`] — never overwritten;
    /// 2. else [`Config::local_addr`], parsed once here;
    /// 3. else nothing: the kernel selects the source address.
    ///
    /// Proxy routes are never given a source address. The Go reference reaches
    /// the same rule from the opposite direction: `normalizeRoutes` skips
    /// `KindProxy` when inheriting the global `LocalAddr`, because the proxy
    /// process opens the connection and binding the client's NIC would fight
    /// the proxy's own routing.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] for duplicate route ids, no enabled
    /// route, unparsable server authorities, non-positive route weights, an
    /// unparsable [`Config::local_addr`], or a `delta = On` policy without a
    /// history directory.
    pub fn normalize(mut self) -> Result<Self, crate::ClientError> {
        self.local_api_key = normalize_local_api_key(self.local_api_key.as_deref())?;
        self.features.validate(&self.history_dir)?;
        for (name, value) in &self.inject_headers {
            if name.trim().is_empty() || !name.bytes().all(is_header_token_byte) {
                return Err(crate::ClientError::Config {
                    message: format!(
                        "inject_headers name {name:?} is not a valid HTTP header name"
                    ),
                });
            }
            let lower = name.to_ascii_lowercase();
            if lower == "host"
                || matches!(
                    lower.as_str(),
                    "connection"
                        | "keep-alive"
                        | "proxy-authenticate"
                        | "proxy-authorization"
                        | "te"
                        | "trailer"
                        | "transfer-encoding"
                        | "upgrade"
                        | "content-length"
                )
            {
                return Err(crate::ClientError::Config {
                    message: format!("inject_headers may not set {name:?}"),
                });
            }
            if value
                .bytes()
                .any(|byte| byte < 0x20 && byte != b'\t' || byte == 0x7f)
                || value.starts_with([' ', '\t'])
            {
                return Err(crate::ClientError::Config {
                    message: format!(
                        "inject_headers value for {name:?} is not a valid header value"
                    ),
                });
            }
        }
        let local_addr = parse_local_addr(self.local_addr.as_deref())?;
        // `Some("")` and `Some("   ")` both mean unset; normalizing them to
        // `None` is what makes an absent flag byte-identical to today's
        // behaviour instead of "configured but empty somewhere downstream".
        self.local_addr = local_addr.map(|ip| ip.to_string());
        let mut cfg = self;
        if cfg.routes.is_empty() {
            cfg.routes.push(RouteConfig {
                server_name: cfg.server_name.clone(),
                transport: cfg.transport,
                target: RouteTarget::Direct { local_addr },
                ..RouteConfig::direct("default", cfg.server.clone())
            });
        }
        let mut ids = std::collections::HashSet::new();
        for route in &mut cfg.routes {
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
            match &route.target {
                RouteTarget::Direct { local_addr: none }
                | RouteTarget::Service { local_addr: none }
                    if none.is_none() =>
                {
                    if let Some(ip) = local_addr {
                        route.target = match &route.target {
                            RouteTarget::Direct { .. } => RouteTarget::Direct {
                                local_addr: Some(ip),
                            },
                            RouteTarget::Service { .. } => RouteTarget::Service {
                                local_addr: Some(ip),
                            },
                            RouteTarget::Proxy { .. } => unreachable!(),
                        };
                    }
                }
                _ => {}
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

    /// The source IP a direct route must bind, if any.
    ///
    /// This is [`Config::local_addr`] parsed; `normalize` has already rejected
    /// an unparsable value, so `None` here means "unset" and never "invalid".
    /// Used by the dial path when it was handed a config that skipped
    /// `normalize`, so the route-first precedence holds on both entry paths.
    /// It deliberately says nothing about the route's own value: a proxy route
    /// must never bind, and that decision belongs to the caller that knows the
    /// `RouteTarget` (see `dial_tcp`/`dial_quic` in `tunnel.rs`).
    #[must_use]
    pub fn local_addr_ip(&self) -> Option<std::net::IpAddr> {
        parse_local_addr(self.local_addr.as_deref()).ok().flatten()
    }

    /// The `Host` header value forwarded upstream: the configured tunnel
    /// authority, never a client-supplied one.
    #[must_use]
    pub fn upstream_host(&self) -> &str {
        &self.server
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn base_config() -> Config {
        Config::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            "tunnel.example.com:28443",
        )
    }

    fn direct_route_local_addr(config: &Config, index: usize) -> Option<std::net::IpAddr> {
        match &config.routes[index].target {
            RouteTarget::Direct { local_addr } | RouteTarget::Service { local_addr } => *local_addr,
            RouteTarget::Proxy { .. } => panic!("route {index} is a proxy route"),
        }
    }

    /// The route's own value wins over the client default.
    ///
    /// Guarded because the Go reference has a dedicated test for it
    /// (`TestPerRouteLocalAddrWins`) after an earlier bug let the global
    /// `-local-addr` overwrite a per-route address.
    #[test]
    fn per_route_local_addr_wins_over_the_client_default() {
        let mut config = base_config();
        config.local_addr = Some("10.0.0.1".to_owned());
        config.routes = vec![RouteConfig::direct_bound(
            "pin",
            "tunnel.example.com:28443",
            std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
        )];
        let normalized = config.normalize().expect("normalizes");
        assert_eq!(
            direct_route_local_addr(&normalized, 0),
            Some(std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)))
        );
    }

    /// A direct route with no address of its own inherits the client default.
    #[test]
    fn a_direct_route_inherits_the_client_default() {
        let mut config = base_config();
        config.local_addr = Some(" 192.0.2.10 ".to_owned());
        config.routes = vec![RouteConfig::direct("plain", "tunnel.example.com:28443")];
        let normalized = config.normalize().expect("normalizes");
        assert_eq!(
            direct_route_local_addr(&normalized, 0),
            Some(std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)))
        );
        // The field itself is canonicalized, so a reader sees the address
        // that will actually be bound.
        assert_eq!(normalized.local_addr.as_deref(), Some("192.0.2.10"));
    }

    /// The synthesized default route also inherits the client default.
    #[test]
    fn the_synthesized_default_route_inherits_the_client_default() {
        let mut config = base_config();
        config.local_addr = Some("192.0.2.10:0".to_owned());
        let normalized = config.normalize().expect("normalizes");
        assert_eq!(
            direct_route_local_addr(&normalized, 0),
            Some(std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)))
        );
    }

    /// A proxy route never inherits a source address.
    ///
    /// Same rule as the Go `normalizeRoutes` (which skips `KindProxy`): the
    /// proxy process opens the connection, so binding the client's NIC would
    /// fight its routing.
    #[test]
    fn a_proxy_route_never_inherits_the_client_default() {
        let mut config = base_config();
        config.local_addr = Some("192.0.2.10".to_owned());
        config.routes = vec![RouteConfig::proxy(
            "via-proxy",
            "tunnel.example.com:28443",
            "http://127.0.0.1:3128",
        )];
        let normalized = config.normalize().expect("normalizes");
        assert!(matches!(
            normalized.routes[0].target,
            RouteTarget::Proxy { .. }
        ));
        // The rule that matters is at the dial path, which reads a direct
        // route's own field and ignores the default for a proxy target. This
        // asserts the config never gave the proxy route a binding in the first
        // place — a `local_addr` on a `RouteTarget::Proxy` is not even
        // representable, so the only way the default could leak is a future
        // refactor adding such a field.
        assert_eq!(
            normalized.local_addr_ip(),
            Some("192.0.2.10".parse().unwrap())
        );
    }

    /// An unparsable value is a config error naming the value and the fix.
    #[test]
    fn an_unparsable_local_addr_is_a_config_error_naming_the_value() {
        let mut config = base_config();
        config.local_addr = Some("no-such-interface-ip".to_owned());
        let error = config.normalize().expect_err("must reject");
        let message = error.to_string();
        assert!(
            matches!(error, crate::ClientError::Config { .. }),
            "expected Config, got {error:?}"
        );
        assert!(
            message.contains("no-such-interface-ip"),
            "the message must quote the bad value: {message}"
        );
        assert!(
            message.contains("192.0.2.10"),
            "the message must show a valid spelling: {message}"
        );
    }

    /// `local_api_key` is optional: absent and whitespace-only normalize to
    /// `None`, a real key is preserved, and control characters are a config
    /// error that never quotes the key.
    #[test]
    fn service_route_authority_uses_server_name_and_omits_default_ports() {
        let mut route = RouteConfig::service("edge", "tunnel.example.com:443");
        assert_eq!(route.target.kind_str(), "service");
        assert_eq!(route.service_authority(), "tunnel.example.com");
        route.server_name = Some("tunnel.example.com".to_owned());
        assert_eq!(route.service_authority(), "tunnel.example.com");
        route.server = "198.51.100.20:443".to_owned();
        assert_eq!(route.service_authority(), "tunnel.example.com");
        route.server_name = None;
        assert_eq!(route.service_authority(), "198.51.100.20");
        route.server = "127.0.0.1:18443".to_owned();
        assert_eq!(route.service_authority(), "127.0.0.1:18443");
    }

    #[test]
    fn local_api_key_normalization_and_validation() {
        for value in [None, Some(String::new()), Some("  \t ".to_owned())] {
            let mut config = base_config();
            config.local_api_key = value.clone();
            let normalized = config.normalize().expect("normalizes");
            assert_eq!(normalized.local_api_key, None, "input {value:?}");
        }

        for value in ["sk-local", " key with spaces ", "秘密-key"] {
            let mut config = base_config();
            config.local_api_key = Some(value.to_owned());
            let normalized = config.normalize().expect("normalizes");
            assert_eq!(normalized.local_api_key.as_deref(), Some(value));
        }

        for bad in [
            "sk-secret\n",
            "sk-secret\r\n",
            "sk-secret\u{7f}",
            "sk-\t-secret",
        ] {
            let mut config = base_config();
            config.local_api_key = Some(bad.to_owned());
            let error = config
                .normalize()
                .expect_err("control chars must be rejected");
            assert!(
                matches!(error, crate::ClientError::Config { .. }),
                "expected Config, got {error:?}"
            );
            let message = error.to_string();
            assert!(message.contains("local_api_key"), "{message}");
            assert!(
                !message.contains("sk-secret") && !message.contains(bad.trim()),
                "error must not echo the key: {message}"
            );
        }
    }

    /// `Debug` prints the key names but never a `local_api_key` value.
    #[test]
    fn debug_redacts_local_api_key() {
        let mut config = base_config();
        config.local_api_key = Some("sk-local-secret-value".to_owned());
        let debug = format!("{config:?}");
        assert!(debug.contains("local_api_key"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("sk-local-secret-value"), "{debug}");
    }

    /// `None`, `Some("")` and whitespace all mean "unset", and an unset value
    /// changes nothing about the routes.
    #[test]
    fn an_absent_or_empty_local_addr_preserves_behaviour() {
        for value in [None, Some(String::new()), Some("   ".to_owned())] {
            let mut config = base_config();
            config.local_addr = value.clone();
            config.routes = vec![RouteConfig::direct("plain", "tunnel.example.com:28443")];
            let normalized = config.normalize().expect("normalizes");
            assert_eq!(normalized.local_addr, None, "input {value:?}");
            assert_eq!(
                direct_route_local_addr(&normalized, 0),
                None,
                "an unset default must not bind anything (input {value:?})"
            );
        }
        // And the synthesized route is likewise unbound.
        let normalized = base_config().normalize().expect("normalizes");
        assert_eq!(direct_route_local_addr(&normalized, 0), None);
    }

    /// `IP:PORT` and bracketed IPv6 are accepted, matching the Go dialer's
    /// spelling, and the port is dropped (the kernel picks the source port).
    #[test]
    fn ip_port_and_bracketed_ipv6_spellings_are_accepted() {
        for (text, expected) in [
            ("192.0.2.10:0", "192.0.2.10"),
            ("[::1]:0", "::1"),
            ("[::1]", "::1"),
            ("::1", "::1"),
        ] {
            let mut config = base_config();
            config.local_addr = Some(text.to_owned());
            let normalized = config.normalize().expect("normalizes");
            assert_eq!(
                normalized.local_addr.as_deref(),
                Some(expected),
                "input {text}"
            );
        }
    }

    // ---- Toggle / FeaturePolicy: defaults and configuration-file migration ----

    #[test]
    fn toggle_serializes_as_off_and_on() {
        assert_eq!(serde_json::to_string(&Toggle::Off).unwrap(), "\"off\"");
        assert_eq!(serde_json::to_string(&Toggle::On).unwrap(), "\"on\"");
        assert_eq!(
            serde_json::from_str::<Toggle>("\"on\"").unwrap(),
            Toggle::On
        );
        assert_eq!(
            serde_json::from_str::<Toggle>("\"off\"").unwrap(),
            Toggle::Off
        );
        // `auto` is gone from the type; only `FeaturePolicy`'s field shims
        // below still understand it.
        assert!(serde_json::from_str::<Toggle>("\"auto\"").is_err());
    }

    #[test]
    fn feature_policy_defaults_match_the_issue_18_ruling() {
        let policy = FeaturePolicy::default();
        assert_eq!(policy.delta, Toggle::Off);
        assert_eq!(policy.downlink_zstd, Toggle::Off);
        assert_eq!(policy.resume, Toggle::Off);
        assert_eq!(policy.replay, Toggle::On);
        assert!(!policy.downlink_active(), "downlink defaults to off");
        assert!(policy.replay_active(), "replay defaults to on");
    }

    #[test]
    fn feature_policy_serializes_only_off_and_on() {
        let json = serde_json::to_string(&FeaturePolicy::default()).expect("serializes");
        assert_eq!(
            json,
            r#"{"delta":"off","downlink_zstd":"off","resume":"off","replay":"on"}"#
        );
    }

    /// A configuration file written before issue #18 still says `"auto"`.
    /// Downlink's `auto` never compressed, so it migrates to `Off`; replay's
    /// `auto` was on, so it migrates to `On`.
    #[test]
    fn config_file_auto_migrates_each_layer_to_its_old_effective_value() {
        let file: FeaturePolicy = serde_json::from_str(
            r#"{"delta":"auto","downlink_zstd":"auto","resume":"auto","replay":"auto"}"#,
        )
        .expect("the old spelling must still load");
        assert_eq!(file.delta, Toggle::Off);
        assert_eq!(file.downlink_zstd, Toggle::Off);
        assert_eq!(file.resume, Toggle::On);
        assert_eq!(file.replay, Toggle::On);
        assert!(!file.downlink_active());
        assert!(file.replay_active());
    }

    /// The two directions are pinned independently: one field's migration must
    /// not be an accident of the other field's default.
    #[test]
    fn config_file_auto_migrates_downlink_and_replay_in_opposite_directions() {
        let downlink: FeaturePolicy =
            serde_json::from_str(r#"{"downlink_zstd":"auto","replay":"off"}"#)
                .expect("downlink auto loads");
        assert_eq!(downlink.downlink_zstd, Toggle::Off);
        assert_eq!(downlink.replay, Toggle::Off);

        let replay: FeaturePolicy =
            serde_json::from_str(r#"{"downlink_zstd":"off","replay":"auto"}"#)
                .expect("replay auto loads");
        assert_eq!(replay.downlink_zstd, Toggle::Off);
        assert_eq!(replay.replay, Toggle::On);
    }

    /// Missing fields take each layer's default: downlink off, replay on.
    #[test]
    fn config_file_absent_fields_take_their_layer_defaults() {
        let policy: FeaturePolicy = serde_json::from_str("{}").expect("an empty file loads");
        assert_eq!(policy.delta, Toggle::Off);
        assert_eq!(policy.downlink_zstd, Toggle::Off);
        assert_eq!(policy.resume, Toggle::Off);
        assert_eq!(policy.replay, Toggle::On);
    }

    /// `auto` is the only accepted legacy spelling; every other unknown value
    /// is still an error that names the valid choices.
    #[test]
    fn config_file_unknown_switch_value_is_an_error() {
        let error = serde_json::from_str::<FeaturePolicy>(r#"{"downlink_zstd":"yes"}"#)
            .expect_err("an unknown value must be rejected");
        let message = error.to_string();
        assert!(message.contains("\"yes\""), "{message}");
        assert!(message.contains("\"off\""), "{message}");
        assert!(message.contains("\"on\""), "{message}");
        assert!(message.contains("auto"), "{message}");
    }
}
