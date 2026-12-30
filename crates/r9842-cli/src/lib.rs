//! `r9842`: a minimal command-line wrapper around [`r9842_client`].
//!
//! Scope is deliberately small: parse flags, validate the configuration, run a
//! startup handshake against the tunnel server, start the client on its own
//! runtime, stream [`r9842_client::Event`]s as JSONL, and stop cleanly on
//! `SIGINT`/`SIGTERM`.
//!
//! The kernel owns all request handling. This crate only translates flags into
//! a [`r9842_client::Config`] and keeps the process lifecycle honest:
//!
//! - the startup handshake turns an unreachable or rejecting server into a
//!   non-zero exit instead of a per-request 502 nobody is watching;
//! - a signal drains in-flight requests through
//!   [`r9842_client::ClientHandle::shutdown`] (the kernel bounds the drain at
//!   2 s), which keeps `SIGTERM` below the 3 s budget load harnesses expect.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod args;

mod eventlog;

use std::sync::Arc;

use r9842_client::Toggle;
use r9842_client::config::Config;
use r9842_client::events::EventSink;
use r9842_client::tunnel::RoutePool;

use args::Args;
use eventlog::EventLogger;

/// Prefix of the stderr line that reports the bound listener address.
///
/// The line is `r9842: listening on 127.0.0.1:18899`; a `-listen` port of `0`
/// is resolved here, so scripts can always learn the real port from stderr.
pub const READY_PREFIX: &str = "r9842: listening on ";

/// Response-head deadline used by the startup handshake.
const PROBE_HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs the client described by `args` until a shutdown signal arrives.
///
/// Configuration validation and the startup handshake run *before* the event
/// log is opened, so a bad invocation never truncates a previous run's log.
///
/// # Errors
///
/// Returns a human-readable message (printed to stderr by the binary) when the
/// configuration is invalid, the startup handshake fails, the event log cannot
/// be opened, or the listener cannot be bound.
pub fn run(args: Args) -> Result<(), String> {
    let config = validated(&args)?;
    warn_insecure_routes(&config);
    probe_tunnel(&config)?;
    let (sink, writer) = EventLogger::open(args.log.as_deref())?;
    let result = serve(config, sink);
    let dropped = writer.finish();
    if dropped > 0 {
        eprintln!("r9842: dropped {dropped} events (log consumer too slow)");
    }
    result
}

/// Announces every route that skips certificate verification.
///
/// `-insecure` disables TLS peer verification for the *whole* tunnel, which
/// makes the connection indistinguishable from a man-in-the-middle proxy. The
/// flag is legitimate for a self-signed certificate during a rollout, but it
/// must never be silent: without a line like this an operator has no way to
/// audit which deployments are running unverified (openspec
/// `guard-insecure-mode`). Names the affected routes so a multi-route config
/// cannot hide one behind the others.
fn warn_insecure_routes(config: &Config) {
    let insecure = insecure_route_ids(config);
    if insecure.is_empty() {
        return;
    }
    eprintln!(
        "r9842: WARNING: TLS certificate verification is DISABLED for route(s) {}. \
         The tunnel is not authenticated and can be impersonated; use -insecure \
         only with a self-signed certificate you control.",
        insecure.join(", ")
    );
}

/// Route ids that skip certificate verification, in configuration order.
///
/// Split out of [`warn_insecure_routes`] so the decision is testable without
/// capturing stderr.
fn insecure_route_ids(config: &Config) -> Vec<&str> {
    config
        .routes
        .iter()
        .filter(|route| route.insecure)
        .map(|route| route.id.as_str())
        .collect()
}

/// Checks the CLI-level invariants and normalizes the client configuration.
fn validated(args: &Args) -> Result<Config, String> {
    if matches!(args.delta, Toggle::On) && args.history_mb == 0 {
        return Err("-delta on needs a non-zero -history-mb budget".to_owned());
    }
    args.config()
        .normalize()
        .map_err(|error| format!("invalid configuration: {error}"))
}

/// Binds the listener, then waits for a signal and drains.
fn serve(config: Config, sink: Arc<EventLogger>) -> Result<(), String> {
    let handle =
        r9842_client::spawn(config, sink as Arc<dyn EventSink>).map_err(|error| match error {
            r9842_client::ClientError::Bind { .. } => {
                format!("failed to bind local listener: {error}")
            }
            other => format!("failed to start client: {other}"),
        })?;
    eprintln!("{READY_PREFIX}{}", handle.local_addr());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build the signal runtime: {error}"))?;
    let outcome = runtime.block_on(async {
        let signal = wait_for_signal().await?;
        eprintln!("r9842: {signal}, shutting down");
        handle.shutdown().await;
        Ok::<(), String>(())
    });
    runtime.shutdown_timeout(std::time::Duration::from_millis(0));
    outcome
}

/// Performs one HELLO against the first enabled route so a bad server,
/// certificate or token fails the process instead of every request.
fn probe_tunnel(config: &Config) -> Result<(), String> {
    let enabled: Vec<_> = config.routes.iter().filter(|route| route.enabled).collect();
    if enabled.is_empty() {
        return Err("invalid configuration: no enabled route".to_owned());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build the probe runtime: {error}"))?;
    let pool = RoutePool::new();
    let mut last_error: Option<String> = None;
    let mut probed_service = false;
    for route in &enabled {
        if matches!(route.target, r9842_client::RouteTarget::Service { .. }) {
            // Service-direct lines speak plain HTTPS; they have no reply9842
            // HELLO to probe. Start-up only needs them present so HTTPS
            // forwarding can be selected when the completion-time model prefers
            // it or tunnel lines are unavailable.
            probed_service = true;
            continue;
        }
        match runtime.block_on(pool.take(route, config, PROBE_HEAD_TIMEOUT)) {
            Ok(leased) => {
                eprintln!(
                    "r9842: tunnel handshake ok ({}) route={}",
                    leased.transport, route.id
                );
                drop(leased);
                runtime.shutdown_timeout(std::time::Duration::from_millis(0));
                return Ok(());
            }
            Err(error) => {
                last_error = Some(format!(
                    "tunnel handshake to {} failed: {error}",
                    route.server
                ));
            }
        }
    }
    runtime.shutdown_timeout(std::time::Duration::from_millis(0));
    if probed_service && last_error.is_none() {
        eprintln!("r9842: service-direct route configured (HTTPS, no tunnel handshake)");
        return Ok(());
    }
    if probed_service {
        // A service-direct route is configured: start even when no tunnel line
        // is reachable — the kernel will price the service line on its own
        // plaintext domain and route requests there until a tunnel line recovers.
        eprintln!(
            "r9842: WARNING: {}; continuing with service-direct route",
            last_error.unwrap_or_default()
        );
        return Ok(());
    }
    Err(last_error.unwrap_or_else(|| "tunnel handshake failed".to_owned()))
}

/// Blocks until `SIGINT` or `SIGTERM`; returns the signal name.
async fn wait_for_signal() -> Result<&'static str, String> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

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
    use r9842_client::config::{FeaturePolicy, RouteConfig, TransportKind};

    fn config_with_routes(insecure_flags: &[(&str, bool)]) -> Config {
        Config {
            listen: "127.0.0.1:0".parse().expect("addr"),
            server: "127.0.0.1:1".to_owned(),
            server_name: Some("localhost".to_owned()),
            auth_token: None,
            local_api_key: None,
            transport: TransportKind::Tcp,
            features: FeaturePolicy::default(),
            history_dir: std::path::PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: insecure_flags
                .iter()
                .map(|(id, insecure)| RouteConfig {
                    insecure: *insecure,
                    ..RouteConfig::direct(*id, "127.0.0.1:1")
                })
                .collect(),
            inject_headers: Vec::new(),
            secrets: std::sync::Arc::new(|| None),
        }
    }

    #[test]
    fn a_verified_route_produces_no_warning() {
        let config = config_with_routes(&[("route-a", false)]);
        assert!(insecure_route_ids(&config).is_empty());
    }

    #[test]
    fn an_insecure_route_is_named() {
        let config = config_with_routes(&[("route-a", true), ("route-b", false)]);
        assert_eq!(insecure_route_ids(&config), vec!["route-a"]);
    }

    #[test]
    fn every_insecure_route_is_named_so_none_hides_behind_another() {
        // The regression this guards: a single warning that only says
        // "something is insecure" cannot tell an operator which route in a
        // multi-route config was misconfigured.
        let config = config_with_routes(&[("alpha", true), ("beta", false), ("gamma", true)]);
        assert_eq!(insecure_route_ids(&config), vec!["alpha", "gamma"]);
    }
}
