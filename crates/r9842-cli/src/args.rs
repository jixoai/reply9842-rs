//! Command-line parsing for the `r9842` binary.
//!
//! Hand-written to keep the binary free of argument-parser dependencies. Flags
//! use the single-dash Go style (`-server`) and accept both `-flag=value` and
//! `-flag value`; a `--flag` spelling is accepted as an alias.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use r9842_client::{Config, FeaturePolicy, FeatureSwitch, RouteConfig, RouteTarget, TransportKind};

/// Environment variable used to derive the default history directory.
const HOME_VAR: &str = "HOME";

/// Directory (relative to `$HOME`) for the default delta history.
const DEFAULT_HISTORY_SUBDIR: &str = ".r9842-rs/history";

/// Default listener address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18899";

/// Default history budget in MiB.
pub const DEFAULT_HISTORY_MB: u64 = 64;

/// Route id used for the single route the CLI configures.
pub const DEFAULT_ROUTE_ID: &str = "default";

/// Bytes in one MiB.
const MIB: u64 = 1024 * 1024;

/// Usage text printed by `-h` and `--help`.
pub const HELP: &str = "\
r9842 - reply9842 streaming tunnel client

Usage:
  r9842 -server HOST:PORT [flags]

Flags:
  -listen ADDR         local HTTP listener (default 127.0.0.1:18899)
  -server HOST:PORT    tunnel server authority (required)
  -server-name NAME    TLS SNI override (default: host part of -server)
  -insecure[=BOOL]     disable TLS certificate verification (default false)
  -transport KIND      auto | tcp | quic (default tcp)
  -local-addr IP       bind outbound source address for direct routes
                       (e.g. 192.168.1.106; leave empty to let the kernel pick).
                       For proxy TUN global mode, which hijacks the route to the
                       tunnel server and cuts the TLS handshake mid-way.
  -history-dir DIR     delta base history directory (default ~/.r9842-rs/history)
  -history-mb N        history budget in MiB (default 64)
  -delta MODE          off | auto | on (default auto)
  -resume MODE         off | auto | on (default auto)
  -downlink MODE       off | auto | on (default auto)
  -replay MODE         off | auto | on (default auto = on): let the server
                       answer a repeated request from its idempotency region
  -log PATH            write JSONL events here (default stdout)
  -version             print version and exit
  -h, --help           print this help and exit

Signals:
  SIGINT (Ctrl-C) and SIGTERM stop the local listener, drain in-flight
  requests for at most 2 s, and exit within 3 s.

Events:
  One JSON object per line. Fields include request_id, method, path, status,
  up_raw, up_wire, down_raw, down_wire, ms_total, ms_upstream, route and err.
  Request and response headers are never logged.";

/// Everything a run needs, already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// Local HTTP/1.1 listener address.
    pub listen: SocketAddr,
    /// Tunnel server authority (`host:port`); required.
    pub server: String,
    /// TLS SNI override; an empty value falls back to the server host.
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
    /// Delta switch (`off | auto | on`).
    pub delta: FeatureSwitch,
    /// Resume switch (`off | auto | on`).
    pub resume: FeatureSwitch,
    /// Downlink zstd switch (`off | auto | on`).
    pub downlink: FeatureSwitch,
    /// Idempotent-replay switch (`off | auto | on`, default `auto` = on).
    ///
    /// Separate from `resume` on purpose: replay is a **plugin** with its own
    /// risk profile (it may serve a response the caller would have preferred to
    /// regenerate), so it must be switchable without losing retention or
    /// compression. `auto` counts as on — see
    /// [`r9842_client::FeaturePolicy::replay_active`].
    pub replay: FeatureSwitch,
    /// JSONL event log path; `None` writes to stdout.
    pub log: Option<PathBuf>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 18899)),
            server: String::new(),
            server_name: None,
            insecure: false,
            transport: TransportKind::Tcp,
            local_addr: String::new(),
            history_dir: default_history_dir(),
            history_mb: DEFAULT_HISTORY_MB,
            delta: FeatureSwitch::Auto,
            resume: FeatureSwitch::Auto,
            downlink: FeatureSwitch::Auto,
            replay: FeatureSwitch::Auto,
            log: None,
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
        config.server_name = server_name;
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
        config
    }
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// Run the client with these arguments.
    Run(Args),
    /// Print [`HELP`] and exit successfully.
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
/// Returns an [`ArgError`] for a missing `-server`, an unknown flag, a stray
/// positional argument, or an unparsable value.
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
    if args.server.is_empty() {
        return Err(ArgError::new("missing required flag -server host:port"));
    }
    Ok(Parsed::Run(args))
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

/// Parses a feature switch (`off | auto | on`).
fn parse_switch(name: &str, value: &str) -> Result<FeatureSwitch, ArgError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(FeatureSwitch::Off),
        "auto" => Ok(FeatureSwitch::Auto),
        "on" => Ok(FeatureSwitch::On),
        _ => Err(ArgError::new(format!(
            "invalid value `{value}` for -{name}: expected off, auto or on"
        ))),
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
        assert_eq!(args.transport, TransportKind::Tcp);
        assert_eq!(args.delta, FeatureSwitch::Auto);
        assert_eq!(args.resume, FeatureSwitch::Auto);
        assert_eq!(args.downlink, FeatureSwitch::Auto);
        assert_eq!(args.history_mb, DEFAULT_HISTORY_MB);
        assert!(!args.insecure);
        assert!(args.server_name.is_none());
        assert!(args.log.is_none());
        assert_eq!(args.history_dir.file_name(), Some(OsStr::new("history")));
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

    #[test]
    fn missing_server_is_an_error() {
        let error = parse_vec(&["-listen", "127.0.0.1:0"]).expect_err("missing -server");
        assert!(error.message().contains("missing required flag -server"));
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
        assert_eq!(config.features.delta, FeatureSwitch::On);
        assert_eq!(config.features.resume, FeatureSwitch::Off);
        assert_eq!(config.features.downlink_zstd, FeatureSwitch::On);
        // The plugin's switch is independent of the other three: turning it
        // off here must not disturb any compression layer.
        assert_eq!(config.features.replay, FeatureSwitch::Off);
        assert_eq!(config.features.delta, FeatureSwitch::On);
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
            RouteTarget::Proxy { .. } => panic!("the CLI builds a direct route"),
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
