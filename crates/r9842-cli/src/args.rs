//! Command-line parsing for the `r9842` binary.
//!
//! Hand-written to keep the binary free of argument-parser dependencies. Flags
//! use the single-dash Go style (`-server`) and accept both `-flag=value` and
//! `-flag value`; a `--flag` spelling is accepted as an alias.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use r9842_client::{Config, FeaturePolicy, RouteConfig, RouteTarget, Toggle, TransportKind};

/// Environment variable used to derive the default history directory.
const HOME_VAR: &str = "HOME";

/// Directory (relative to `$HOME`) for the default delta history.
const DEFAULT_HISTORY_SUBDIR: &str = ".r9842-rs/history";

/// Default listener address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18899";

/// Default tunnel server authority: the public Rust canary.
///
/// Kept in one place so the parser defaults and [`help`] cannot drift.
pub const DEFAULT_SERVER: &str = "118.26.39.57:28444";

/// TLS SNI presented to [`DEFAULT_SERVER`].
///
/// The canary is dialled by IP, so the host part of the authority cannot be
/// used as SNI. Its Let's Encrypt certificate is issued for this name.
pub const DEFAULT_SERVER_NAME: &str = "magpie.aiweb.xin";

/// Default history budget in MiB.
pub const DEFAULT_HISTORY_MB: u64 = 64;

/// Route id used for the single route the CLI configures.
pub const DEFAULT_ROUTE_ID: &str = "default";

/// Bytes in one MiB.
const MIB: u64 = 1024 * 1024;

/// Usage text printed by `-h` and `--help`.
///
/// Built from the `DEFAULT_*` constants so the documented defaults always
/// match the parser's.
#[must_use]
pub fn help() -> String {
    format!(
        "\
r9842 - reply9842 streaming tunnel client

Usage:
  r9842 [flags]

  With no flags, r9842 connects to the public canary server {DEFAULT_SERVER}
  (TLS SNI {DEFAULT_SERVER_NAME}) and listens on {DEFAULT_LISTEN}.

Flags:
  -listen ADDR         local HTTP listener (default {DEFAULT_LISTEN})
  -server HOST:PORT    tunnel server authority (default {DEFAULT_SERVER})
  -server-name NAME    TLS SNI override (default: {DEFAULT_SERVER_NAME} when
                       -server is the default authority, else the host part)
  -insecure[=BOOL]     disable TLS certificate verification (default false)
  -transport KIND      auto | tcp | quic (default tcp)
  -local-addr IP       bind outbound source address for direct routes
                       (e.g. 192.168.1.106; leave empty to let the kernel pick).
                       For proxy TUN global mode, which hijacks the route to the
                       tunnel server and cuts the TLS handshake mid-way.
  -history-dir DIR     delta base history directory (default ~/.r9842-rs/history)
  -history-mb N        history budget in MiB (default 64)
  -delta MODE          off | on (default off)
  -resume MODE         off | on (default on)
  -downlink MODE       off | on (default off)
  -replay MODE         off | on (default on): let the server answer a repeated
                       request from its idempotency region
  -no-replay           alias for -replay off
                       (the old `auto` value was removed: downlink defaults
                       off, replay defaults on; write on/off explicitly)
  -route NAME:KIND:SERVER[|PROXY]
                       add a route (repeatable, after -server): KIND is
                       direct|proxy|relay|service; service speaks plain HTTPS
                       (ALPN http/1.1) to an edge/origin as a capacity-weighted line;
                       PROXY accepts http://, https://, socks5:// or socks5h://
                       (optional user:pass@ credentials)
  -log PATH            write JSONL events here (default stdout)
  -version             print version and exit
  -h, --help           print this help and exit

Signals:
  SIGINT (Ctrl-C) and SIGTERM stop the local listener, drain in-flight
  requests for at most 2 s, and exit within 3 s.

Events:
  One JSON object per line. Fields include request_id, method, path, status,
  up_raw, up_wire, down_raw, down_wire, ms_total, ms_upstream, route and err.
  Request and response headers are never logged."
    )
}

/// Everything a run needs, already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// Local HTTP/1.1 listener address.
    pub listen: SocketAddr,
    /// Tunnel server authority (`host:port`); defaults to [`DEFAULT_SERVER`].
    pub server: String,
    /// TLS SNI override; an empty value falls back to the server host.
    ///
    /// When `-server-name` is absent the parser fills [`DEFAULT_SERVER_NAME`]
    /// for [`DEFAULT_SERVER`] and leaves this `None` for any other authority,
    /// which lets the client derive the SNI from the host part.
    pub server_name: Option<String>,
    /// Disable TLS certificate verification.
    pub insecure: bool,
    /// Transport for the single route.
    pub transport: TransportKind,
    /// Outbound source address for direct routes (`192.168.1.106`).
    ///
    /// The client-level default, matching Go's `-local-addr`. The CLI builds
    /// exactly one route, and it leaves the route's own
    /// [`RouteTarget::Direct::local_addr`] unset, so this value is what
    /// [`r9842_client::Config::normalize`] copies into that route. A route
    /// constructed by a host can override it; the CLI has no per-route flag.
    ///
    /// The empty string (the default) means "unset": the kernel picks the
    /// source address, which is the behaviour before this flag existed. It is
    /// kept as a `String` rather than `Option<String>` so `-local-addr ""` and
    /// an absent flag are indistinguishable at this layer — both are unset —
    /// and the parse/validation lives in one place (`normalize`).
    pub local_addr: String,
    /// Directory for the content-addressed delta history.
    pub history_dir: PathBuf,
    /// History budget in MiB.
    pub history_mb: u64,
    /// Delta switch (`off | on`, default `off`).
    pub delta: Toggle,
    /// Resume switch (`off | on`, default `on`).
    pub resume: Toggle,
    /// Downlink zstd switch (`off | on`, default `off`).
    pub downlink: Toggle,
    /// Idempotent-replay switch (`off | on`, default `on`).
    ///
    /// Separate from `resume` on purpose: replay is a **plugin** with its own
    /// risk profile (it may serve a response the caller would have preferred to
    /// regenerate), so it must be switchable without losing retention or
    /// compression. `-no-replay` remains an alias for `-replay off`.
    pub replay: Toggle,
    /// JSONL event log path; `None` writes to stdout.
    pub log: Option<PathBuf>,
    /// Additional route specs (`-route`), repeated in priority order:
    /// `name:kind:server[:proxy]`. `kind` is `direct`/`proxy`/`relay`/`service`.
    /// The `-server` flag still supplies the primary direct route when present;
    /// a repeated `-route` is appended after it.
    pub routes: Vec<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 18899)),
            server: DEFAULT_SERVER.to_owned(),
            server_name: Some(DEFAULT_SERVER_NAME.to_owned()),
            insecure: false,
            transport: TransportKind::Tcp,
            local_addr: String::new(),
            history_dir: default_history_dir(),
            history_mb: DEFAULT_HISTORY_MB,
            delta: Toggle::Off,
            resume: Toggle::On,
            downlink: Toggle::Off,
            replay: Toggle::On,
            log: None,
            routes: Vec::new(),
        }
    }
}

impl Args {
    /// Builds the client configuration described by these arguments.
    ///
    /// The validation that needs the client kernel (server authority syntax,
    /// `delta = on` without a history directory) runs in
    /// [`Config::normalize`], which [`crate::run`] calls before starting.
    #[must_use]
    pub fn config(&self) -> Config {
        let server_name = self.server_name.clone().filter(|name| !name.is_empty());
        let route = RouteConfig {
            id: DEFAULT_ROUTE_ID.to_owned(),
            enabled: true,
            server: self.server.clone(),
            server_name: server_name.clone(),
            transport: self.transport,
            target: RouteTarget::Direct { local_addr: None },
            insecure: self.insecure,
            weight: 1.0,
        };
        let mut config = Config::new(self.listen, self.server.clone());
        config.server_name = server_name.clone();
        config.transport = self.transport;
        // The CLI has one route and no per-route flag, so the client-level
        // default is the whole story: `normalize` copies it into the route.
        // `empty_or_none` keeps an absent flag indistinguishable from today.
        config.local_addr = empty_or_none(&self.local_addr);
        config.features = FeaturePolicy {
            delta: self.delta,
            downlink_zstd: self.downlink,
            resume: self.resume,
            replay: self.replay,
        };
        config.history_dir = self.history_dir.clone();
        config.history_bytes = self.history_mb.saturating_mul(MIB);
        config.routes = vec![route];
        for spec in &self.routes {
            // Parsed and validated in `parse`; the stored value is the
            // canonical `name:kind:server[|proxy]` spelling.
            if let Ok(parsed) = RouteSpec::parse(spec) {
                let mut extra = parsed.to_route();
                // Additional routes inherit the global dial parameters unless
                // their own server authority already differs in a way that
                // would make the global SNI/cert policy wrong. `-server-name`
                // is an explicit SNI override for the tunnel certificate and
                // applies to any route that did not set its own; `-insecure`
                // is the global certificate policy for this invocation.
                if extra.server_name.is_none() {
                    extra.server_name = server_name.clone();
                }
                extra.insecure = self.insecure;
                extra.transport = self.transport;
                config.routes.push(extra);
            }
        }
        config
    }
}

/// One `-route` flag value: `name:kind:server[:proxy]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSpec {
    /// Route id (`name`).
    pub id: String,
    /// `direct`, `proxy`, `relay`, or `service`.
    pub kind: String,
    /// Tunnel/edge authority `host:port`.
    pub server: String,
    /// Optional proxy URL for `proxy` routes.
    pub proxy: Option<String>,
}

impl RouteSpec {
    /// Parses one `-route` value:
    /// `name:kind:server` or `name:proxy:server|proxy-url`.
    /// `kind` is one of `direct|proxy|relay|service`; the server authority is
    /// validated by [`validate_server`].
    pub fn parse(spec: &str) -> Result<Self, ArgError> {
        let (id, rest) = spec.split_once(':').ok_or_else(|| {
            ArgError::new(format!(
                "invalid -route `{spec}`: expected name:kind:server[|proxy]"
            ))
        })?;
        let (kind_raw, rest) = rest.split_once(':').ok_or_else(|| {
            ArgError::new(format!(
                "invalid -route `{spec}`: expected name:kind:server[|proxy]"
            ))
        })?;
        let id = id.trim();
        let kind = kind_raw.trim().to_ascii_lowercase();
        let (server, proxy) = match rest.split_once('|') {
            Some((server, proxy)) => (server.trim().to_owned(), Some(proxy.trim().to_owned())),
            None => (rest.trim().to_owned(), None),
        };
        if id.is_empty() || server.is_empty() {
            return Err(ArgError::new(format!(
                "invalid -route `{spec}`: name and server are required"
            )));
        }
        match kind.as_str() {
            "direct" | "proxy" | "relay" | "service" => {}
            _ => {
                return Err(ArgError::new(format!(
                    "invalid -route kind `{kind}`: expected direct, proxy, relay or service"
                )));
            }
        }
        if kind == "proxy" && proxy.as_deref().unwrap_or("").is_empty() {
            return Err(ArgError::new(format!(
                "invalid -route `{spec}`: proxy routes need |http://user:pass@proxy-host:port (or https://, socks5://, socks5h://)"
            )));
        }
        validate_server(&server)?;
        Ok(Self {
            id: id.to_owned(),
            kind,
            server,
            proxy,
        })
    }

    /// Builds the kernel route represented by this spec.
    #[must_use]
    pub fn to_route(&self) -> RouteConfig {
        match self.kind.as_str() {
            "proxy" => RouteConfig::proxy(
                self.id.clone(),
                self.server.clone(),
                self.proxy.clone().unwrap_or_default(),
            ),
            "service" => RouteConfig::service(self.id.clone(), self.server.clone()),
            _ => RouteConfig::direct(self.id.clone(), self.server.clone()),
        }
    }
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// Run the client with these arguments.
    Run(Args),
    /// Print [`help`] and exit successfully.
    Help,
    /// Print the version and exit successfully.
    Version,
}

/// A command-line usage error, rendered to stderr by the binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgError {
    message: String,
}

impl ArgError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The human-readable message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ArgError {}

/// Parses the flags (everything after the program name).
///
/// `-h`/`--help` and `-version`/`--version` win over every other token and
/// return [`Parsed::Help`]/[`Parsed::Version`] immediately.
///
/// # Errors
///
/// Returns an [`ArgError`] for an empty or invalid `-server`, an unknown flag,
/// a stray positional argument, or an unparsable value. An explicit empty
/// `-server` is an error, not a request for [`DEFAULT_SERVER`].
pub fn parse<I>(argv: I) -> Result<Parsed, ArgError>
where
    I: IntoIterator<Item = String>,
{
    let tokens: Vec<String> = argv.into_iter().collect();
    for token in &tokens {
        match token.as_str() {
            "-h" | "--help" | "-help" => return Ok(Parsed::Help),
            "-version" | "--version" => return Ok(Parsed::Version),
            _ => {}
        }
    }

    let mut args = Args::default();
    // Kept apart from `args.replay` so `-replay on` can be distinguished from
    // the default when checking it against the `-no-replay` alias.
    let mut replay_explicit: Option<Toggle> = None;
    let mut no_replay = false;
    // The SNI default depends on the final `-server`, so it is resolved after
    // the loop; this flag keeps an explicit (even empty) `-server-name` from
    // being overwritten.
    let mut server_name_explicit = false;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].clone();
        index += 1;
        let Some(rest) = token.strip_prefix('-') else {
            return Err(ArgError::new(format!(
                "unexpected argument `{token}` (flags start with '-')"
            )));
        };
        let body = rest.strip_prefix('-').unwrap_or(rest);
        if body.is_empty() {
            return Err(ArgError::new(format!("unexpected argument `{token}`")));
        }
        let (name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (body, None),
        };
        match name {
            "listen" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.listen = parse_listen(&value)?;
            }
            "server" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                validate_server(&value)?;
                args.server = value;
            }
            "server-name" => {
                args.server_name = Some(take_value(name, inline, &tokens, &mut index)?);
                server_name_explicit = true;
            }
            "insecure" => args.insecure = bool_value(name, inline)?,
            "transport" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.transport = parse_transport(&value)?;
            }
            // The operator-facing name matches Go's `-local-addr`; the value is
            // validated in `Config::normalize`, so a bad address fails before
            // the client starts (and the message names the value).
            "local-addr" => {
                args.local_addr = take_value(name, inline, &tokens, &mut index)?;
            }
            "history-dir" => {
                args.history_dir = PathBuf::from(take_value(name, inline, &tokens, &mut index)?);
            }
            "history-mb" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.history_mb = parse_history_mb(&value)?;
            }
            "delta" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.delta = parse_switch(name, &value)?;
            }
            "resume" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.resume = parse_switch(name, &value)?;
            }
            "downlink" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.downlink = parse_switch(name, &value)?;
            }
            "replay" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.replay = parse_switch(name, &value)?;
                replay_explicit = Some(args.replay);
            }
            // `-no-replay` predates the two-state collapse (DEPLOY.md and the
            // server's own CLI still speak it); it is exactly `-replay off`.
            // A bare flag means off; `=false` is the inverse, mirroring the
            // other booleans. It never consumes the next token.
            "no-replay" => {
                let off = bool_value(name, inline)?;
                args.replay = if off { Toggle::Off } else { Toggle::On };
                no_replay = off;
            }
            "route" => {
                let value = take_value(name, inline, &tokens, &mut index)?;
                args.routes.push(
                    RouteSpec::parse(&value)?.id
                        + ":"
                        + &RouteSpec::parse(&value)?.kind
                        + ":"
                        + &RouteSpec::parse(&value)?.server
                        + &RouteSpec::parse(&value)?
                            .proxy
                            .as_ref()
                            .map(|p| format!("|{p}"))
                            .unwrap_or_default(),
                );
            }
            "log" => {
                args.log = Some(PathBuf::from(take_value(
                    name, inline, &tokens, &mut index,
                )?));
            }
            _ => {
                return Err(ArgError::new(format!("unknown flag `{token}`")));
            }
        }
    }
    if no_replay && replay_explicit == Some(Toggle::On) {
        return Err(ArgError::new(
            "-replay on conflicts with -no-replay: -no-replay is an alias for -replay off",
        ));
    }
    if !server_name_explicit {
        args.server_name = default_server_name(&args.server);
    }
    Ok(Parsed::Run(args))
}

/// SNI used when `-server-name` is absent.
///
/// The default authority is an IP, so its certificate name cannot be derived
/// from the host part; it is pinned to [`DEFAULT_SERVER_NAME`]. Every other
/// authority returns `None`, meaning "derive it from the host part" (the
/// client does that in `RouteConfig::sni`).
///
/// An empty `server` also returns `None`; the parser rejects it before this
/// point, so an explicit empty value can never be mistaken for the default.
fn default_server_name(server: &str) -> Option<String> {
    (server == DEFAULT_SERVER).then(|| DEFAULT_SERVER_NAME.to_owned())
}

/// Consumes the inline value or the next token.
fn take_value(
    name: &str,
    inline: Option<String>,
    tokens: &[String],
    index: &mut usize,
) -> Result<String, ArgError> {
    if let Some(value) = inline {
        return Ok(value);
    }
    match tokens.get(*index) {
        Some(value) => {
            *index += 1;
            Ok(value.clone())
        }
        None => Err(ArgError::new(format!("flag -{name} requires a value"))),
    }
}

/// Parses an optional boolean: bare `-insecure` means `true`.
fn bool_value(name: &str, inline: Option<String>) -> Result<bool, ArgError> {
    match inline.as_deref() {
        None | Some("true") | Some("1") => Ok(true),
        Some("false") | Some("0") => Ok(false),
        Some(other) => Err(ArgError::new(format!(
            "invalid value `{other}` for -{name}: expected true or false"
        ))),
    }
}

/// Parses `-listen`; only numeric socket addresses are accepted.
fn parse_listen(value: &str) -> Result<SocketAddr, ArgError> {
    value.parse::<SocketAddr>().map_err(|error| {
        ArgError::new(format!(
            "invalid value `{value}` for -listen: expected IP:PORT ({error})"
        ))
    })
}

/// Requires an explicit `host:port` with a non-zero port.
fn validate_server(value: &str) -> Result<(), ArgError> {
    let (host, port) = if let Some(rest) = value.strip_prefix('[') {
        match rest.split_once("]:") {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        }
    } else {
        match value.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (value, None),
        }
    };
    let port_ok = port
        .and_then(|port| port.parse::<u16>().ok())
        .is_some_and(|port| port != 0);
    if host.is_empty() || !port_ok {
        return Err(ArgError::new(format!(
            "invalid value `{value}` for -server: expected host:port with port 1-65535"
        )));
    }
    Ok(())
}

/// Parses `-transport`.
fn parse_transport(value: &str) -> Result<TransportKind, ArgError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(TransportKind::Auto),
        "tcp" => Ok(TransportKind::Tcp),
        "quic" => Ok(TransportKind::Quic),
        _ => Err(ArgError::new(format!(
            "invalid value `{value}` for -transport: expected auto, tcp or quic"
        ))),
    }
}

/// Parses a feature switch (`off | on`).
///
/// `auto` was removed in #18 and is rejected explicitly. Silently mapping it
/// would preserve the exact ambiguity the collapse exists to remove: it meant
/// "off" for downlink and "on" for replay. Configuration files are the only
/// place the old spelling is still accepted (see
/// [`r9842_client::FeaturePolicy`]'s deserializer).
fn parse_switch(name: &str, value: &str) -> Result<Toggle, ArgError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(Toggle::Off),
        "on" => Ok(Toggle::On),
        "auto" => Err(ArgError::new(auto_removed(name))),
        _ => Err(ArgError::new(format!(
            "invalid value `{value}` for -{name}: expected off or on"
        ))),
    }
}

/// The hard error for `-delta`/`-resume`/`-downlink`/`-replay auto`.
fn auto_removed(name: &str) -> String {
    match name {
        // The two headline features get one message with both defaults: the
        // whole point of the collapse is that `auto` no longer has one meaning.
        "downlink" | "replay" => format!(
            "invalid value `auto` for -{name}: auto 已移除：下行默认 off，重放默认 on，\
             请显式写 on/off"
        ),
        "resume" => format!(
            "invalid value `auto` for -{name}: auto 已移除，resume 默认 on，请显式写 on/off"
        ),
        _ => format!(
            "invalid value `auto` for -{name}: auto 已移除，delta 默认 off，请显式写 on/off"
        ),
    }
}

/// Parses `-history-mb`, rejecting budgets that cannot fit the byte field.
fn parse_history_mb(value: &str) -> Result<u64, ArgError> {
    let mib: u64 = value.parse().map_err(|_| {
        ArgError::new(format!(
            "invalid value `{value}` for -history-mb: expected a non-negative integer (MiB)"
        ))
    })?;
    mib.checked_mul(MIB).ok_or_else(|| {
        ArgError::new(format!(
            "invalid value `{value}` for -history-mb: budget is too large"
        ))
    })?;
    Ok(mib)
}

/// Maps an empty flag value to `None`.
///
/// An absent flag and `-local-addr ""` must reach the kernel identically: both
/// mean "unset", and `Config::normalize` treats `Some("")` as unset too. Doing
/// the conversion here keeps `Args::config` from spelling out an
/// implementation detail of the client, and keeps an empty value out of
/// `Config::local_addr`, where `None` is the documented unset form.
fn empty_or_none(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// `$HOME/.r9842-rs/history`, else `<tmp>/r9842-history`.
fn default_history_dir() -> PathBuf {
    match std::env::var_os(HOME_VAR) {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(DEFAULT_HISTORY_SUBDIR),
        _ => std::env::temp_dir().join("r9842-history"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn parse_vec(args: &[&str]) -> Result<Parsed, ArgError> {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    fn run_args(args: &[&str]) -> Args {
        match parse_vec(args) {
            Ok(Parsed::Run(args)) => args,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn defaults_are_applied() {
        let args = run_args(&["-server", "127.0.0.1:28443"]);
        assert_eq!(args.listen, SocketAddr::from(([127, 0, 0, 1], 18899)));
        assert_eq!(args.server, "127.0.0.1:28443");
        assert_eq!(args.transport, TransportKind::Tcp);
        assert_eq!(args.delta, Toggle::Off);
        assert_eq!(args.resume, Toggle::On);
        assert_eq!(args.downlink, Toggle::Off);
        assert_eq!(args.replay, Toggle::On);
        assert_eq!(args.history_mb, DEFAULT_HISTORY_MB);
        assert!(!args.insecure);
        assert!(args.server_name.is_none());
        assert!(args.log.is_none());
        assert_eq!(args.history_dir.file_name(), Some(OsStr::new("history")));
    }

    /// No flags is the public canary invocation: the authority is the default
    /// server and the SNI is its certificate name, not the IP.
    #[test]
    fn no_flags_select_the_canary_and_its_certificate_name() {
        let args = run_args(&[]);
        assert_eq!(args.server, DEFAULT_SERVER);
        assert_eq!(args.server_name.as_deref(), Some(DEFAULT_SERVER_NAME));
        assert_eq!(args.listen, SocketAddr::from(([127, 0, 0, 1], 18899)));
        let config = args.config();
        assert_eq!(config.server, DEFAULT_SERVER);
        assert_eq!(config.server_name.as_deref(), Some(DEFAULT_SERVER_NAME));
        assert_eq!(
            config.routes[0].server_name.as_deref(),
            Some(DEFAULT_SERVER_NAME)
        );
    }

    /// `Args::default()` is the same invocation as an empty command line.
    #[test]
    fn default_args_are_the_canary_invocation() {
        let args = Args::default();
        assert_eq!(args.server, DEFAULT_SERVER);
        assert_eq!(args.server_name.as_deref(), Some(DEFAULT_SERVER_NAME));
    }

    /// Passing the default authority explicitly still gets the pinned SNI.
    #[test]
    fn explicit_default_server_keeps_the_pinned_sni() {
        let args = run_args(&["-server", DEFAULT_SERVER]);
        assert_eq!(args.server_name.as_deref(), Some(DEFAULT_SERVER_NAME));
    }

    /// Any other authority keeps the old rule: no explicit name means the
    /// client derives the SNI from the host part.
    #[test]
    fn explicit_other_server_derives_the_sni_from_the_host() {
        let args = run_args(&["-server", "tunnel.example.com:28443"]);
        assert_eq!(args.server, "tunnel.example.com:28443");
        assert!(args.server_name.is_none());
        let config = args.config();
        assert!(config.server_name.is_none());
        assert!(config.routes[0].server_name.is_none());
    }

    #[test]
    fn explicit_server_name_wins_in_either_order() {
        for args in [
            [
                "-server-name",
                "edge.example.com",
                "-server",
                DEFAULT_SERVER,
            ],
            [
                "-server",
                DEFAULT_SERVER,
                "-server-name",
                "edge.example.com",
            ],
            [
                "-server-name",
                "edge.example.com",
                "-server",
                "other.example.com:1",
            ],
        ] {
            let args = run_args(&args);
            assert_eq!(args.server_name.as_deref(), Some("edge.example.com"));
        }
    }

    #[test]
    fn default_server_name_only_applies_to_the_default_authority() {
        assert_eq!(
            default_server_name(DEFAULT_SERVER).as_deref(),
            Some(DEFAULT_SERVER_NAME)
        );
        assert_eq!(default_server_name("tunnel.example.com:28443"), None);
        assert_eq!(default_server_name(""), None);
        // Exact match: an authority that merely looks similar is not the
        // canary and must fall back to host-derived SNI.
        assert_eq!(default_server_name("118.26.39.57:28444 "), None);
    }

    #[test]
    fn help_shares_the_defaults_with_the_parser() {
        let text = help();
        assert!(text.contains(&format!("(default {DEFAULT_SERVER})")));
        assert!(text.contains(DEFAULT_SERVER_NAME));
        assert!(text.contains("public canary server"));
        assert!(text.contains("With no flags"));
        assert!(text.contains("127.0.0.1:18899"));
    }

    #[test]
    fn equals_and_space_forms_are_equivalent() {
        let spaced = run_args(&[
            "-listen",
            "127.0.0.1:0",
            "-server",
            "example.com:28443",
            "-transport",
            "quic",
        ]);
        let inline = run_args(&[
            "-listen=127.0.0.1:0",
            "-server=example.com:28443",
            "-transport=quic",
        ]);
        assert_eq!(spaced.listen, inline.listen);
        assert_eq!(spaced.server, inline.server);
        assert_eq!(spaced.transport, inline.transport);
    }

    #[test]
    fn booleans_accept_bare_and_explicit_values() {
        assert!(run_args(&["-server", "a:1", "-insecure"]).insecure);
        assert!(run_args(&["-server", "a:1", "-insecure=true"]).insecure);
        assert!(!run_args(&["-server", "a:1", "-insecure=false"]).insecure);
        assert!(
            matches!(
                parse_vec(&["-server", "a:1", "-insecure=maybe"]),
                Err(error) if error.message().contains("-insecure")
            ),
            "bad boolean must be a usage error"
        );
    }

    /// `auto` is gone; every feature flag rejects it with the migration hint
    /// instead of guessing which default the user meant.
    #[test]
    fn auto_is_a_hard_error_with_the_two_state_hint() {
        for flag in ["-delta", "-resume", "-downlink", "-replay"] {
            let error = parse_vec(&["-server", "a:1", flag, "auto"]).expect_err("auto must fail");
            let message = error.message();
            assert!(
                message.contains("auto 已移除"),
                "{flag}: message must say auto was removed: {message}"
            );
            assert!(
                message.contains("on/off"),
                "{flag}: message must say what to write instead: {message}"
            );
        }

        let downlink = parse_vec(&["-server", "a:1", "-downlink", "auto"])
            .expect_err("downlink auto must fail");
        assert!(downlink.message().contains("下行默认 off"));
        assert!(downlink.message().contains("重放默认 on"));

        let replay =
            parse_vec(&["-server", "a:1", "-replay", "auto"]).expect_err("replay auto must fail");
        assert!(replay.message().contains("下行默认 off"));
        assert!(replay.message().contains("重放默认 on"));
    }

    #[test]
    fn no_replay_is_an_alias_for_replay_off() {
        for args in [
            run_args(&["-server", "a:1", "-no-replay"]),
            run_args(&["-server", "a:1", "-no-replay=true"]),
        ] {
            assert_eq!(args.replay, Toggle::Off);
            assert_eq!(args.config().features.replay, Toggle::Off);
        }
        // `=false` is the inverse, like every other boolean.
        assert_eq!(
            run_args(&["-server", "a:1", "-no-replay=false"]).replay,
            Toggle::On
        );
    }

    #[test]
    fn replay_on_conflicts_with_no_replay_in_either_order() {
        for args in [
            ["-server", "a:1", "-replay", "on", "-no-replay"],
            ["-server", "a:1", "-no-replay", "-replay", "on"],
        ] {
            let error = parse_vec(&args).expect_err("a contradictory pair must fail");
            assert!(
                error.message().contains("conflict"),
                "message should name the conflict: {}",
                error.message()
            );
            assert!(
                error.message().contains("-no-replay") && error.message().contains("-replay"),
                "{}",
                error.message()
            );
        }

        // The same value twice is not a conflict.
        let args = run_args(&["-server", "a:1", "-replay", "off", "-no-replay"]);
        assert_eq!(args.replay, Toggle::Off);
    }

    /// An explicit empty `-server` is a usage error, never a request to use
    /// [`DEFAULT_SERVER`]; both spellings must behave the same.
    #[test]
    fn empty_server_is_an_error_not_a_default() {
        for argv in [&["-server", ""][..], &["-server="][..]] {
            let error = parse_vec(argv).expect_err("an explicit empty -server must fail");
            assert!(
                error.message().contains("invalid value `` for -server"),
                "message: {}",
                error.message()
            );
            assert!(
                error.message().contains("expected host:port"),
                "message: {}",
                error.message()
            );
        }
    }

    #[test]
    fn invalid_values_are_rejected() {
        let cases: &[(&[&str], &str)] = &[
            (&["-server", "host-without-port"], "-server"),
            (&["-server", "a:0"], "-server"),
            (&["-server", "a:1", "-listen", "nope"], "-listen"),
            (&["-server", "a:1", "-transport", "udp"], "-transport"),
            (&["-server", "a:1", "-delta", "maybe"], "-delta"),
            (&["-server", "a:1", "-resume", "sometimes"], "-resume"),
            (&["-server", "a:1", "-downlink", "-1"], "-downlink"),
            (&["-server", "a:1", "-history-mb", "many"], "-history-mb"),
        ];
        for (args, needle) in cases {
            let error = parse_vec(args).expect_err("invalid value must fail");
            assert!(
                error.message().contains(needle),
                "message {:?} should mention {needle}",
                error.message()
            );
        }
    }

    #[test]
    fn usage_and_version_win() {
        assert_eq!(parse_vec(&["-h"]).expect("help parses"), Parsed::Help);
        assert_eq!(parse_vec(&["--help"]).expect("help parses"), Parsed::Help);
        assert_eq!(
            parse_vec(&["-version"]).expect("version parses"),
            Parsed::Version
        );
        assert_eq!(
            parse_vec(&["-transport", "udp", "--help"]).expect("help wins"),
            Parsed::Help
        );
    }

    #[test]
    fn stray_arguments_and_unknown_flags_are_errors() {
        assert!(matches!(
            parse_vec(&["-server", "a:1", "extra"]),
            Err(error) if error.message().contains("unexpected argument")
        ));
        assert!(matches!(
            parse_vec(&["-server", "a:1", "-bogus"]),
            Err(error) if error.message().contains("unknown flag")
        ));
    }

    #[test]
    fn config_maps_every_flag() {
        let args = run_args(&[
            "-server",
            "tunnel.example.com:28443",
            "-server-name",
            "example.com",
            "-transport",
            "quic",
            "-insecure",
            "-history-dir",
            "/tmp/cli-history",
            "-history-mb",
            "8",
            "-delta",
            "on",
            "-resume",
            "off",
            "-downlink",
            "on",
            "-replay",
            "off",
        ]);
        let config = args.config();
        assert_eq!(config.listen, args.listen);
        assert_eq!(config.server, "tunnel.example.com:28443");
        assert_eq!(config.server_name.as_deref(), Some("example.com"));
        assert_eq!(config.transport, TransportKind::Quic);
        assert_eq!(config.history_dir, PathBuf::from("/tmp/cli-history"));
        assert_eq!(config.history_bytes, 8 * MIB);
        assert_eq!(config.features.delta, Toggle::On);
        assert_eq!(config.features.resume, Toggle::Off);
        assert_eq!(config.features.downlink_zstd, Toggle::On);
        // The plugin's switch is independent of the other three: turning it
        // off here must not disturb any compression layer.
        assert_eq!(config.features.replay, Toggle::Off);
        assert_eq!(config.features.delta, Toggle::On);
        assert_eq!(config.routes.len(), 1);
        let route = config.routes.first().expect("one route");
        assert_eq!(route.id, DEFAULT_ROUTE_ID);
        assert_eq!(route.server, "tunnel.example.com:28443");
        assert_eq!(route.server_name.as_deref(), Some("example.com"));
        assert!(route.insecure);
        assert_eq!(route.transport, TransportKind::Quic);
    }

    #[test]
    fn empty_server_name_falls_back_to_the_host() {
        let args = run_args(&["-server", "a:1", "-server-name", ""]);
        let config = args.config();
        assert!(config.server_name.is_none());
        assert!(config.routes[0].server_name.is_none());
    }

    /// `-local-addr` reaches `Config::local_addr`, and `normalize` copies it
    /// into the single route the CLI builds.
    #[test]
    fn local_addr_reaches_the_single_route() {
        let args = run_args(&[
            "-server",
            "tunnel.example.com:28443",
            "-local-addr",
            "192.168.1.106",
        ]);
        let config = args
            .config()
            .normalize()
            .expect("a valid local addr normalizes");
        assert_eq!(config.local_addr.as_deref(), Some("192.168.1.106"));
        let route = config.routes.first().expect("one route");
        match &route.target {
            RouteTarget::Direct { local_addr } => {
                assert_eq!(
                    *local_addr,
                    Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                        192, 168, 1, 106
                    )))
                );
            }
            RouteTarget::Proxy { .. } | RouteTarget::Service { .. } => {
                panic!("the CLI builds a direct route")
            }
        }
    }

    /// No flag and `-local-addr ""` are the same unset value: no route gets a
    /// binding, and nothing changes versus the behaviour before the flag.
    #[test]
    fn absent_and_empty_local_addr_are_unset() {
        for (args, expected_raw) in [
            (run_args(&["-server", "a:1"]), ""),
            (run_args(&["-server", "a:1", "-local-addr", ""]), ""),
            (run_args(&["-server", "a:1", "-local-addr", "   "]), "   "),
        ] {
            // The raw flag text is preserved (`""` and `"   "` both arrive
            // untouched); `Args::config` is what turns it into `None`.
            assert_eq!(args.local_addr, expected_raw, "flag raw value");
            let config = args.config();
            assert!(
                config.local_addr.is_none(),
                "flag was {:?}",
                args.local_addr
            );
            let route = config.routes.first().expect("one route");
            assert!(matches!(
                route.target,
                RouteTarget::Direct { local_addr: None }
            ));
        }
    }

    /// `=` and space forms are equivalent for `-local-addr`, like every flag.
    #[test]
    fn local_addr_accepts_equals_form() {
        let spaced = run_args(&["-server", "a:1", "-local-addr", "10.0.0.5"]);
        let inline = run_args(&["-server", "a:1", "-local-addr=10.0.0.5"]);
        assert_eq!(spaced.local_addr, inline.local_addr);
        assert_eq!(spaced.local_addr, "10.0.0.5");
    }
}

#[cfg(test)]
mod route_flag_tests {
    use super::*;

    #[test]
    fn service_route_flag_builds_service_fallback() {
        let parsed = RouteSpec::parse("service-direct:service:magpie.aiweb.xin:443").unwrap();
        assert_eq!(parsed.id, "service-direct");
        assert_eq!(parsed.kind, "service");
        assert_eq!(parsed.server, "magpie.aiweb.xin:443");
        let route = parsed.to_route();
        assert!(matches!(route.target, RouteTarget::Service { .. }));
        assert_eq!(route.service_authority(), "magpie.aiweb.xin");
    }

    #[test]
    fn proxy_route_flag_uses_pipe_for_proxy_url() {
        let parsed =
            RouteSpec::parse("clash:proxy:154.81.12.236:28444|http://127.0.0.1:17890").unwrap();
        assert_eq!(parsed.proxy.as_deref(), Some("http://127.0.0.1:17890"));
        assert_eq!(parsed.server, "154.81.12.236:28444");
        assert!(matches!(
            parsed.to_route().target,
            RouteTarget::Proxy { .. }
        ));
        assert!(RouteSpec::parse("clash:proxy:154.81.12.236:28444").is_err());
    }

    #[test]
    fn unknown_route_kind_is_rejected() {
        let err = RouteSpec::parse("edge:edge:magpie.aiweb.xin:443").unwrap_err();
        assert!(
            err.message()
                .contains("expected direct, proxy, relay or service")
        );
    }

    #[test]
    fn extra_routes_inherit_server_name_and_insecure() {
        let Parsed::Run(args) = parse(
            [
                "-server",
                "154.81.12.236:28444",
                "-server-name",
                "fde2e.aiweb.xin",
                "-insecure",
                "-route",
                "clash:proxy:154.81.12.236:28444|http://127.0.0.1:17890",
            ]
            .iter()
            .map(|s| s.to_string()),
        )
        .unwrap() else {
            panic!("expected run");
        };
        let config = args.config();
        assert_eq!(config.routes.len(), 2);
        assert_eq!(
            config.routes[1].server_name.as_deref(),
            Some("fde2e.aiweb.xin")
        );
        assert!(config.routes[1].insecure);
        assert!(matches!(config.routes[1].target, RouteTarget::Proxy { .. }));
    }

    #[test]
    fn repeated_route_flags_append_after_primary() {
        let Parsed::Run(args) = parse(
            [
                "-server",
                "154.81.12.236:28444",
                "-server-name",
                "magpie.aiweb.xin",
                "-route",
                "service-direct:service:magpie.aiweb.xin:443",
            ]
            .iter()
            .map(|s| s.to_string()),
        )
        .unwrap() else {
            panic!("expected run");
        };
        let config = args.config();
        assert_eq!(config.routes.len(), 2);
        assert_eq!(config.routes[0].id, "default");
        assert_eq!(config.routes[1].id, "service-direct");
        assert!(matches!(
            config.routes[1].target,
            RouteTarget::Service { .. }
        ));
    }
}
