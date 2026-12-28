//! Argument parsing and startup for the `r9842-server` binary.
//!
//! Mirrors the workspace's `-flag value` / `-flag=value` style so a deployment
//! script does not need a second convention. Parsing is pure so it is testable
//! without touching the filesystem or the network.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use crate::dictionary::Dictionary;
use crate::options::ServerOptions;
use crate::{RelayServer, ServerConfig};
use r9842_wire::Feature;

/// Default dictionary budget: **disk**, matching the Go server's `-cache-mb`.
///
/// This is a **on-disk** budget. `Dictionary` keeps only an index
/// (`BaseId → (size, path)`, roughly 100 B per entry) in memory and reads each
/// base off disk per request, so 256 MB here costs no measurable RSS. It is
/// deliberately not counted against [`crate::MEMORY_BUDGET_BYTES`]: the design
/// rule is that immutable content persists and streams, and a dictionary base
/// is exactly that.
pub const DEFAULT_DICT_MB: u64 = 256;
/// Default idempotency-region budget: **disk**, matching the Go server's
/// `-idem-mb`.
///
/// Also on-disk: `IdemStore` holds one index entry per retained response
/// (key, status, headers, byte length, paths — roughly 150 B) and reads bodies
/// with `fs::read` when a `RESUME` asks for one. The body budget never becomes
/// resident, so it does not compete with the 64 MB process target.
pub const DEFAULT_IDEM_MB: u64 = 512;
/// Default resume budget, in MB, for a deployment **without** a disk region.
///
/// A response retained for `RESUME` is immutable once written, so with
/// `-idem-dir` it is spooled there and read back with `pread`; only the index
/// is resident. This flag then bounds **disk** and defaults to
/// [`crate::DEFAULT_RESUME_BUDGET_BYTES`] (64 MiB).
///
/// Without `-idem-dir` there is nothing to spool to, so retention falls back to
/// holding the body in memory and the server clamps this value to
/// [`crate::MEMORY_RETENTION_BYTES`] (8 MiB) — the ceiling that fits the 64 MB
/// process target. That is the same number this flag used to mean everywhere.
const DEFAULT_RESUME_MB: u64 = 64;

/// Default listen address (all interfaces on the tunnel port).
const DEFAULT_LISTEN: &str = "0.0.0.0:28443";

/// The validated startup configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Address to bind.
    pub listen: String,
    /// PEM certificate chain path.
    pub cert: String,
    /// PEM private key path.
    pub key: String,
    /// `http://host[:port]` upstream base.
    pub upstream: String,
    /// `Host` header override, decoupled from the dial address.
    ///
    /// `None` keeps the previous behaviour: the first base's authority is sent.
    /// A deployment that forwards to loopback ports (blue-green
    /// `127.0.0.1:8080,127.0.0.1:8081`) sets this to the upstream's virtual
    /// host, which is what the Go server's `-uphost` does.
    pub uphost: Option<String>,
    /// Directory holding the dictionary bodies.
    pub dict_dir: PathBuf,
    /// Dictionary budget in bytes.
    pub dict_bytes: u64,
    /// Maximum simultaneous connections.
    pub max_conns: usize,
    /// Per-request JSONL log path; `None` disables the log.
    pub log_path: Option<PathBuf>,
    /// Periodic stats snapshot path; `None` disables it.
    pub stats_path: Option<PathBuf>,
    /// Disk idempotency region; `None` keeps retention memory-only.
    pub idem_dir: Option<PathBuf>,
    /// Idempotency region budget in bytes.
    pub idem_bytes: u64,
    /// Retained-response budget in bytes: **disk** with a region, **RAM**
    /// without one (the server clamps it).
    pub resume_bytes: u64,
    /// Consume a PROXY protocol v1 line before TLS.
    pub proxy_protocol: bool,
    /// Also listen for QUIC (UDP) on the same port number as `-listen`.
    pub quic: bool,
    /// Disable the idempotent-replay plugin.
    ///
    /// Replay is on by default (the maintainer's requirement) and this is the one
    /// way to turn it off without giving up any compression layer. The server
    /// then stops offering `IDEMPOTENT_REPLAY`, so a client negotiating the
    /// full AI-SSE set simply does not get it — no traffic changes shape and
    /// no client needs a compensating flag.
    pub no_replay: bool,
    /// Health-check listener; `None` disables it.
    ///
    /// Off by default so a deployment never gains an extra open port by
    /// accident. The endpoint answers `GET /healthz` with `200` and a minimal
    /// JSON body; anything else is `404`, matching the Go server's surface.
    pub health_addr: Option<String>,
}

/// Parses `args` (including `argv[0]`) into [`Options`].
///
/// # Errors
///
/// Returns a help text (when the caller passed `-h`) or a human-readable
/// message for an unknown flag, a missing value or an unparsable number.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut flags: HashMap<String, String> = HashMap::new();
    let mut index = 1;
    while index < args.len() {
        let token = &args[index];
        index += 1;
        if token == "-h" || token == "--help" {
            return Err(usage());
        }
        let Some(name) = token.strip_prefix('-') else {
            return Err(format!("unexpected positional argument: {token}"));
        };
        let (name, inline) = match name.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (name, None),
        };
        // Boolean flags take no value. Without this, `-proxy-protocol -cert x`
        // would consume `-cert` as the value of `-proxy-protocol` and then
        // report that `-cert` is missing. `-quic` has the same shape, so
        // `-quic -cert x` must not swallow `-cert` either. `-no-replay` is the
        // plugin's kill switch and is boolean for the same reason.
        let boolean = matches!(name, "proxy-protocol" | "quic" | "no-replay");
        let value = match inline {
            Some(value) => value,
            None if boolean => "true".to_owned(),
            None => {
                let Some(value) = args.get(index) else {
                    return Err(format!("-{name} needs a value"));
                };
                index += 1;
                value.clone()
            }
        };
        flags.insert(name.to_owned(), value);
    }

    let required = |flags: &mut HashMap<String, String>, name: &str| -> Result<String, String> {
        flags
            .remove(name)
            .ok_or_else(|| format!("-{name} is required\n{}", usage()))
    };

    let listen = flags
        .remove("listen")
        .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
    let cert = required(&mut flags, "cert")?;
    let key = required(&mut flags, "key")?;
    let upstream = required(&mut flags, "upstream")?;
    let uphost = flags
        .remove("uphost")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let health_addr = flags
        .remove("health-addr")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let dict_dir = flags
        .remove("dict-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/r9842-server/dicts"));
    let dict_mb = match flags.remove("dict-mb") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| format!("-dict-mb must be a number: {error}"))?,
        None => DEFAULT_DICT_MB,
    };
    let idem_dir = flags.remove("idem-dir").map(PathBuf::from);
    let idem_mb = match flags.remove("idem-mb") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| format!("-idem-mb must be a number: {error}"))?,
        None => DEFAULT_IDEM_MB,
    };
    let resume_mb = match flags.remove("resume-mb") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| format!("-resume-mb must be a number: {error}"))?,
        None => DEFAULT_RESUME_MB,
    };
    let proxy_protocol = flags
        .remove("proxy-protocol")
        .is_some_and(|value| matches!(value.as_str(), "true" | "1" | "yes" | ""));
    let quic = flags
        .remove("quic")
        .is_some_and(|value| matches!(value.as_str(), "true" | "1" | "yes" | ""));
    // The replay plugin's kill switch. Expressed as `-no-replay` (default
    // absent = replay on) rather than `-replay=true`: a boolean that defaults
    // to on reads better as its negation, and an operator scanning a process
    // list sees the *exception*, not the norm.
    let no_replay = flags
        .remove("no-replay")
        .is_some_and(|value| matches!(value.as_str(), "true" | "1" | "yes" | ""));
    let log_path = flags.remove("log").map(PathBuf::from);
    let stats_path = flags.remove("stats").map(PathBuf::from);
    let max_conns = match flags.remove("max-conns") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|error| format!("-max-conns must be a number: {error}"))?,
        None => crate::DEFAULT_MAX_CONNS,
    };
    if let Some((name, _)) = flags.iter().next() {
        return Err(format!("unknown flag -{name}\n{}", usage()));
    }
    if dict_mb == 0 {
        return Err("-dict-mb must be greater than zero".to_owned());
    }
    if idem_mb == 0 {
        return Err("-idem-mb must be greater than zero".to_owned());
    }
    if resume_mb == 0 {
        return Err("-resume-mb must be greater than zero".to_owned());
    }
    if max_conns == 0 {
        return Err("-max-conns must be greater than zero".to_owned());
    }

    Ok(Options {
        listen,
        cert,
        key,
        upstream,
        uphost,
        dict_dir,
        dict_bytes: dict_mb.saturating_mul(1024 * 1024),
        max_conns,
        log_path,
        stats_path,
        idem_dir,
        idem_bytes: idem_mb.saturating_mul(1024 * 1024),
        resume_bytes: resume_mb.saturating_mul(1024 * 1024),
        proxy_protocol,
        quic,
        no_replay,
        health_addr,
    })
}

fn usage() -> String {
    let mut out = String::from("usage: r9842-server [options]\n");
    out.push_str("  -listen ADDR     bind address (default 0.0.0.0:28443)\n");
    out.push_str("  -cert PATH       PEM certificate chain (required)\n");
    out.push_str("  -key PATH        PEM private key (required)\n");
    out.push_str("  -upstream URL    http://host[:port] base to forward to (required)\n");
    out.push_str("  -uphost HOST     Host header override, decoupled from the dial address\n");
    out.push_str("                   (default: the first base's authority)\n");
    out.push_str("  -health-addr ADDR  health-check listener; GET /healthz (default off)\n");
    out.push_str(
        "  -dict-dir DIR    dictionary bodies root (default /var/lib/r9842-server/dicts)\n",
    );
    out.push_str("  -dict-mb N       dictionary budget in MB, on disk (default 256)\n");
    out.push_str("  -max-conns N     concurrent connection cap (default 32)\n");
    out.push_str("  -log PATH        per-request JSONL log (default off)\n");
    out.push_str("  -stats PATH      periodic stats snapshot (default off)\n");
    out.push_str("  -idem-dir DIR    disk idempotency region (default off: memory only)\n");
    out.push_str("  -idem-mb N       idempotency region budget in MB, on disk (default 512)\n");
    out.push_str("  -resume-mb N     retained-response budget in MB; on disk with\n");
    out.push_str("                   -idem-dir, else clamped to RAM (default 64)\n");
    out.push_str("  -proxy-protocol  consume a PROXY protocol v1 line before TLS (default off)\n");
    out.push_str(
        "  -no-replay       disable idempotent replay of repeated requests (default off,\n",
    );
    out.push_str("                   i.e. replay is ON)\n");
    out.push_str(
        "  -quic            also listen for QUIC on the same port, over UDP (default off)\n",
    );
    out
}

/// Parses the arguments and serves until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns a message for bad arguments, unreadable TLS material, a dictionary
/// that cannot be opened, or a listener that cannot bind.
pub fn run(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;
    let listen: SocketAddr = options
        .listen
        .parse()
        .map_err(|_| format!("invalid -listen address {:?}", options.listen))?;
    let cert_pem = std::fs::read(&options.cert)
        .map_err(|error| format!("cannot read -cert {}: {error}", options.cert))?;
    let key_pem = std::fs::read(&options.key)
        .map_err(|error| format!("cannot read -key {}: {error}", options.key))?;

    let dictionary =
        Dictionary::open(options.dict_dir.clone(), options.dict_bytes).map_err(|error| {
            format!(
                "cannot open dictionary at {}: {error}",
                options.dict_dir.display()
            )
        })?;
    let dictionary_len = dictionary.len();
    let dictionary_bytes = dictionary.bytes();

    let stats_path = options.stats_path.clone();
    let log_path = options.log_path.clone();
    let stats = Arc::new(
        crate::Stats::open(log_path.as_deref(), stats_path)
            .map_err(|error| format!("cannot open the request log: {error}"))?,
    );

    let idem = match options.idem_dir.as_ref() {
        Some(dir) => {
            let store =
                crate::IdemStore::open(dir.clone(), options.idem_bytes).map_err(|error| {
                    format!(
                        "cannot open the idempotency region at {}: {error}",
                        dir.display()
                    )
                })?;
            // Report what the startup rebuild recovered: on a blue-green
            // handover this number is the difference between "the new process
            // can resume the old one's work" and "everything was lost".
            println!(
                "  idem region  {} entries, {} bytes at {}",
                store.len(),
                store.bytes(),
                dir.display()
            );
            Some(Arc::new(store))
        }
        None => {
            println!("  idem region  memory only (no -idem-dir)");
            None
        }
    };

    // Captured before `idem` moves into the config: the startup report needs to
    // say whether retention is disk-backed or a RAM fallback.
    let has_region = idem.is_some();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))?;

    runtime.block_on(async move {
        let server_options = ServerOptions {
            max_conns: options.max_conns,
            proxy_protocol: options.proxy_protocol,
            quic: options.quic,
            uphost: options.uphost.clone(),
            resume_budget_bytes: options.resume_bytes,
            // `-no-replay` is the plugin's only switch. Clearing the bit is
            // what the negotiation reads, so nothing downstream needs to
            // know the plugin exists when it is off.
            features: if options.no_replay {
                ServerOptions::default()
                    .features
                    .difference(Feature::IDEMPOTENT_REPLAY)
            } else {
                ServerOptions::default().features
            },
            ..ServerOptions::default()
        };
        // Bound **before** the tunnel listener so a broken -health-addr fails
        // startup instead of leaving a deployment with an unprobeable process.
        let health = match options.health_addr.as_deref() {
            Some(addr) => {
                let addr: SocketAddr = addr
                    .parse()
                    .map_err(|_| format!("invalid -health-addr address {addr:?}"))?;
                let listener = tokio::net::TcpListener::bind(addr)
                    .await
                    .map_err(|error| format!("cannot bind -health-addr {addr}: {error}"))?;
                let local = listener
                    .local_addr()
                    .map_err(|error| format!("cannot read -health-addr: {error}"))?;
                Some((local, tokio::spawn(serve_health(listener))))
            }
            None => None,
        };
        let handle = RelayServer::start(
            listen,
            ServerConfig {
                cert_pem,
                key_pem,
                upstream_base: options.upstream.clone(),
                options: server_options,
                dictionary: Some(Arc::new(dictionary)),
                stats,
                idem,
            },
        )
        .await
        .map_err(|error| error.to_string())?;

        println!("r9842-server listening on {}", handle.local_addr());
        println!("  upstream     {}", options.upstream);
        println!(
            "  uphost       {}",
            // The banner states the decision in the same words an operator
            // reads in the Go server's log: what `Host` reaches the upstream.
            match options.uphost.as_deref() {
                Some(host) => format!("{host} (Host header override)"),
                None => "first base authority (no -uphost)".to_owned(),
            }
        );
        println!(
            "  dictionary   {} bodies, {} bytes at {}",
            dictionary_len,
            dictionary_bytes,
            options.dict_dir.display()
        );
        println!("  max-conns    {}", options.max_conns);
        println!(
            "  resume       {} MB of {}",
            options.resume_bytes / (1024 * 1024),
            // The two modes are worth printing: an operator needs to know
            // whether retained bodies are on disk or in RAM.
            if has_region {
                "disk (spooled in the idem region)"
            } else {
                "RAM (clamped, no -idem-dir)"
            },
        );
        println!(
            "  quic         {}",
            if options.quic {
                "on (same port, UDP)"
            } else {
                "off"
            }
        );
        if let Some((addr, _)) = health.as_ref() {
            println!("  health       http://{addr}/healthz");
        }

        let signal = wait_for_signal().await?;
        println!("shutting down ({signal})");
        // The health loop holds a plain HTTP listener with no in-flight state;
        // aborting it is the whole teardown, and it must happen before
        // `shutdown` so the probe port is released with the tunnel port.
        if let Some((_, task)) = health {
            task.abort();
            let _ = task.await;
        }
        handle.shutdown().await.map_err(|error| error.to_string())
    })
}

/// Answers `GET /healthz` on the `-health-addr` listener until it is aborted.
///
/// The surface is one route on purpose: a probe port must not become a second
/// unauthenticated interface. Every other path is `404`, and the body is a
/// fixed-order JSON object so two probes diff cleanly. `uptime_secs` is what a
/// deploy script reads to prove this is the process it just started, not a
/// previous one still holding a socket.
async fn serve_health(listener: tokio::net::TcpListener) {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    let started = std::time::Instant::now();
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let Ok((tcp, _peer)) = listener.accept().await else {
            continue;
        };
        connections.spawn(async move {
            let service = service_fn(move |request: hyper::Request<Incoming>| async move {
                let response = if request.method() == hyper::Method::GET
                    && request.uri().path() == "/healthz"
                {
                    hyper::Response::builder()
                        .status(hyper::StatusCode::OK)
                        .header("content-type", "application/json")
                        .header("cache-control", "no-store")
                        .body(format!(
                            "{{\"status\":\"ok\",\"uptime_secs\":{}}}\n",
                            started.elapsed().as_secs()
                        ))
                } else {
                    hyper::Response::builder()
                        .status(hyper::StatusCode::NOT_FOUND)
                        .header("content-type", "text/plain; charset=utf-8")
                        .body("not found\n".to_owned())
                };
                let response = response.unwrap_or_else(|_| hyper::Response::new(String::new()));
                Ok::<_, std::convert::Infallible>(response)
            });
            // No keep-alive: a probe opens a connection, takes its answer and
            // closes. Nothing here holds state between requests.
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(tcp), service)
                .await;
        });
        // Join finished probes so the set does not grow without bound.
        while let Some(joined) = connections.try_join_next() {
            let _ = joined;
        }
    }
}

/// Blocks until `SIGINT` or `SIGTERM`, and returns the name of the one that
/// fired.
///
/// Both are handled because a deployment manager's stop signal is not the same
/// as a terminal's: Ctrl-C is `SIGINT`, but systemd's `KillSignal` defaults to
/// `SIGTERM`. Waiting on `ctrl_c` alone leaves `systemctl stop` a plain kill —
/// the process dies before [`RelayServer::shutdown`] can stop the accept loop
/// and abort its connection tasks. The client (`crates/r9842-cli/src/lib.rs`)
/// has handled both for the same reason; this is the server catching up.
async fn wait_for_signal() -> Result<&'static str, String> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        // Registered before the first `.await`, so a signal that arrives while
        // the process is already running is never missed.
        let mut terminate = signal(SignalKind::terminate())
            .map_err(|error| format!("failed to install the SIGTERM handler: {error}"))?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result.map_err(|error| format!("failed to install the SIGINT handler: {error}"))?;
                Ok("SIGINT")
            }
            _ = terminate.recv() => Ok("SIGTERM"),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .map_err(|error| format!("failed to install the SIGINT handler: {error}"))?;
        Ok("SIGINT")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        std::iter::once("r9842-server")
            .chain(list.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    fn required_args(list: &[&str]) -> Vec<String> {
        let mut all = vec![
            "-cert",
            "c.pem",
            "-key",
            "k.pem",
            "-upstream",
            "http://127.0.0.1:9",
        ];
        all.extend_from_slice(list);
        args(&all)
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let options = parse(&required_args(&[])).expect("defaults");
        assert_eq!(options.listen, DEFAULT_LISTEN);
        assert_eq!(options.dict_bytes, DEFAULT_DICT_MB * 1024 * 1024);
        assert_eq!(options.max_conns, crate::DEFAULT_MAX_CONNS);
        assert_eq!(options.resume_bytes, DEFAULT_RESUME_MB * 1024 * 1024);
        assert_eq!(
            options.resume_bytes,
            crate::DEFAULT_RESUME_BUDGET_BYTES,
            "the flag default must match the constant it documents"
        );
        // Both new flags are off unless asked for: a deployment must never
        // gain an extra listener or a different Host by default.
        assert_eq!(options.uphost, None);
        assert_eq!(options.health_addr, None);
        // Replay is a plugin that defaults to **on**, so its kill switch must
        // parse as absent — not as "present and true".
        assert!(!options.no_replay, "replay must be on by default");
    }

    /// `-no-replay` withholds the plugin's feature bit and nothing else.
    #[test]
    fn no_replay_withholds_only_the_replay_bit() {
        let options = parse(&required_args(&["-no-replay"])).expect("no-replay");
        assert!(options.no_replay);

        // The bit is cleared at option-build time; every compression layer
        // must survive, which is the point of a separate switch.
        let features = if options.no_replay {
            crate::ServerOptions::default()
                .features
                .difference(Feature::IDEMPOTENT_REPLAY)
        } else {
            crate::ServerOptions::default().features
        };
        assert!(!features.contains(Feature::IDEMPOTENT_REPLAY));
        assert!(features.contains(Feature::DELTA));
        assert!(features.contains(Feature::DOWNLINK_ZSTD));
        assert!(features.contains(Feature::RESUME));
    }

    /// `-uphost` sets the override, and an empty value means "unset".
    #[test]
    fn uphost_is_parsed_and_empty_means_no_override() {
        let options = parse(&required_args(&["-uphost", "tunnel.example.com"])).expect("uphost");
        assert_eq!(options.uphost.as_deref(), Some("tunnel.example.com"));

        // A deploy script that expands an unset variable must not produce
        // `Host: `.
        let options = parse(&required_args(&["-uphost", ""])).expect("empty uphost");
        assert_eq!(options.uphost, None);
    }

    /// `-health-addr` is disabled by default and enabled only with a value.
    #[test]
    fn health_addr_is_off_by_default() {
        let options = parse(&required_args(&["-health-addr", "127.0.0.1:8099"])).expect("health");
        assert_eq!(options.health_addr.as_deref(), Some("127.0.0.1:8099"));
        let options = parse(&required_args(&[])).expect("defaults");
        assert_eq!(options.health_addr, None, "no probe port by default");
    }

    /// The flags this binary can set must not push the process past the
    /// memory target.
    ///
    /// `-dict-mb`, `-idem-mb` and `-resume-mb` are disk budgets: the stores
    /// read bodies off disk and keep only an index, so they are deliberately
    /// absent from the sum. `-max-conns` is the one flag here that is memory,
    /// so it is the one the gate can catch — and `-resume-mb` collapses back
    /// to a RAM cap only when no region is configured, which is asserted
    /// separately.
    #[test]
    fn the_cli_defaults_stay_within_the_memory_target() {
        let options = parse(&required_args(&[])).expect("defaults");
        let derived = crate::ServerOptions {
            max_conns: options.max_conns,
            ..crate::ServerOptions::default()
        }
        .single_request_model_bytes();
        assert!(
            derived <= crate::MEMORY_BUDGET_BYTES,
            "the CLI defaults derive {derived} bytes, over the {}-byte target",
            crate::MEMORY_BUDGET_BYTES
        );
    }

    /// A deployment that raises `-max-conns` past the budget must be visible,
    /// not silently accepted as "just a concurrency knob".
    ///
    /// This does not reject the value — an operator may have a larger host —
    /// but it pins that the *default* is the value that fits, so a future edit
    /// raising the default fails here rather than in production.
    #[test]
    fn the_connection_cap_is_the_memory_relevant_flag() {
        let base = crate::ServerOptions::default();
        let doubled = crate::ServerOptions {
            max_conns: base.max_conns * 2,
            ..ServerOptions::default()
        };
        assert!(
            doubled.single_request_model_bytes() > base.single_request_model_bytes(),
            "raising max_conns must raise the derived footprint"
        );
    }

    #[test]
    fn both_flag_shapes_are_accepted() {
        let spaced = parse(&required_args(&["-dict-mb", "64"])).expect("spaced");
        let inline = parse(&required_args(&["-dict-mb=64"])).expect("inline");
        assert_eq!(spaced, inline);
        assert_eq!(spaced.dict_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn a_missing_required_flag_is_rejected() {
        let error = parse(&args(&["-cert", "c.pem"])).expect_err("missing");
        assert!(error.contains("-key is required"), "{error}");
    }

    #[test]
    fn a_bad_number_is_rejected() {
        let error = parse(&required_args(&["-dict-mb", "lots"])).expect_err("bad");
        assert!(error.contains("-dict-mb must be a number"), "{error}");
    }

    #[test]
    fn a_missing_value_is_rejected() {
        let error = parse(&required_args(&["-dict-dir"])).expect_err("missing value");
        assert!(error.contains("needs a value"), "{error}");
    }

    #[test]
    fn an_unknown_flag_is_rejected_with_usage() {
        let error = parse(&required_args(&["-nope", "x"])).expect_err("unknown");
        assert!(error.contains("unknown flag -nope"), "{error}");
        assert!(error.contains("usage:"), "{error}");
    }

    #[test]
    fn zero_values_are_rejected() {
        let error = parse(&required_args(&["-dict-mb", "0"])).expect_err("zero");
        assert!(
            error.contains("-dict-mb must be greater than zero"),
            "{error}"
        );
        let error = parse(&required_args(&["-max-conns", "0"])).expect_err("zero");
        assert!(
            error.contains("-max-conns must be greater than zero"),
            "{error}"
        );
        // `0` used to mean "unbounded", which for a RAM reservation meant
        // unbounded RSS. Rejecting it keeps that from being configurable.
        let error = parse(&required_args(&["-resume-mb", "0"])).expect_err("zero");
        assert!(
            error.contains("-resume-mb must be greater than zero"),
            "{error}"
        );
        let error = parse(&required_args(&["-idem-mb", "0"])).expect_err("zero");
        assert!(
            error.contains("-idem-mb must be greater than zero"),
            "{error}"
        );
    }

    /// `-resume-mb` is a disk budget with a region and a RAM cap without one.
    ///
    /// A deployment that configures 512 MB of retention on a region-less
    /// server must not get 512 MB of RSS: the cap is the memory ceiling there.
    #[test]
    fn resume_bytes_is_disk_with_a_region_and_ram_without() {
        let options = parse(&required_args(&["-resume-mb", "512"])).expect("parse");
        assert_eq!(options.resume_bytes, 512 * 1024 * 1024);
        let derived = crate::ServerOptions {
            max_conns: options.max_conns,
            resume_budget_bytes: options.resume_bytes,
            ..crate::ServerOptions::default()
        };
        assert_eq!(
            derived.retention_cap_bytes(true),
            512 * 1024 * 1024,
            "with a region the configured disk budget applies"
        );
        assert_eq!(
            derived.retention_cap_bytes(false),
            crate::MEMORY_RETENTION_BYTES,
            "without a region the cap must be the RAM ceiling"
        );
        assert!(
            derived.single_request_model_bytes() <= crate::MEMORY_BUDGET_BYTES,
            "a disk budget must not appear in the resident estimate"
        );
    }

    #[test]
    fn help_returns_usage() {
        let error = parse(&args(&["-h"])).expect_err("help");
        assert!(error.starts_with("usage:"), "{error}");
    }

    #[test]
    fn quic_is_off_by_default() {
        let options = parse(&required_args(&[])).expect("defaults");
        assert!(!options.quic, "-quic must default to off");
        assert!(!options.proxy_protocol);
    }

    #[test]
    fn quic_is_a_boolean_and_does_not_swallow_the_next_flag() {
        // Bare `-quic` followed by another flag: if `quic` were parsed as a
        // value-taking flag it would consume `-cert`.
        let options = parse(&required_args(&["-quic"])).expect("bare -quic");
        assert!(options.quic, "bare -quic must enable it");
        // An explicit value form is still accepted, and a false value keeps it
        // off rather than treating "false" as truthy.
        let options = parse(&args(&[
            "-cert",
            "c.pem",
            "-key",
            "k.pem",
            "-upstream",
            "http://127.0.0.1:9",
            "-quic=false",
        ]))
        .expect("-quic=false");
        assert!(!options.quic, "-quic=false must stay off");
    }

    /// Raises `SIGTERM` against this process.
    ///
    /// `std` has no signal API, so this shells out to `kill(1)`. The only
    /// process that receives it is the test binary itself, and the test below
    /// installs a SIGTERM listener before it does, so the default disposition
    /// (terminate) never applies.
    #[cfg(unix)]
    fn raise_sigterm() {
        let status = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(std::process::id().to_string())
            .status()
            .expect("run kill(1)");
        assert!(status.success(), "kill(1) failed with {status}");
    }

    /// A delivered `SIGTERM` must complete the waiter, and must report itself
    /// as `SIGTERM` rather than folding into the Ctrl-C path.
    ///
    /// # Why this test raises a real signal
    ///
    /// The gap being guarded is behavioural: `systemctl stop` sends `SIGTERM`,
    /// and a waiter that only subscribes to `SIGINT` lets the process die
    /// before `handle.shutdown()` runs. A test asserting that the source text
    /// mentions `SignalKind::terminate` would pass on code that installs the
    /// handler and then never selects on it. This drives the real `sigaction`
    /// path instead: subscribe, raise `SIGTERM` against the test process, and
    /// require the waiter to resolve.
    ///
    /// Removing the `SIGTERM` arm from `wait_for_signal` makes this fail — the
    /// waiter never resolves and the timeout below is what fires. The test's
    /// own listener is installed first, which is also what keeps the deliberate
    /// raise from taking the default disposition in that broken build: without
    /// any listener, `SIGTERM` would terminate the whole test binary, losing
    /// every other test in the process instead of reporting one failure.
    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_completes_the_waiter_as_sigterm() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        use tokio::signal::unix::{SignalKind, signal};

        // Keep the process alive across the raise regardless of what the
        // waiter does or does not subscribe to.
        let _own_listener = signal(SignalKind::terminate()).expect("install the test listener");

        let mut waiter = Box::pin(wait_for_signal());
        // Poll once without awaiting. The async body installs both handlers
        // and polls both `select!` arms synchronously before its first
        // `Pending`, so after this the raise below cannot slip in between the
        // signal and the subscription.
        poll_fn(|context| {
            assert!(
                waiter.as_mut().poll(context).is_pending(),
                "wait_for_signal resolved before any signal was raised"
            );
            Poll::Ready(())
        })
        .await;

        raise_sigterm();

        let signal = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("SIGTERM did not complete wait_for_signal")
            .expect("wait_for_signal");
        assert_eq!(signal, "SIGTERM");
    }
}
