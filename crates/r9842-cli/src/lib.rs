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

use r9842_client::FeatureSwitch;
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
    probe_tunnel(&config)?;
    let (sink, writer) = EventLogger::open(args.log.as_deref())?;
    let result = serve(config, sink);
    let dropped = writer.finish();
    if dropped > 0 {
        eprintln!("r9842: dropped {dropped} events (log consumer too slow)");
    }
    result
}

/// Checks the CLI-level invariants and normalizes the client configuration.
fn validated(args: &Args) -> Result<Config, String> {
    if matches!(args.delta, FeatureSwitch::On) && args.history_mb == 0 {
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
    let route = config
        .routes
        .iter()
        .find(|route| route.enabled)
        .cloned()
        .ok_or_else(|| "invalid configuration: no enabled route".to_owned())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to build the probe runtime: {error}"))?;
    let pool = RoutePool::new();
    let leased = runtime
        .block_on(pool.take(&route, config, PROBE_HEAD_TIMEOUT))
        .map_err(|error| format!("tunnel handshake to {} failed: {error}", route.server))?;
    eprintln!("r9842: tunnel handshake ok ({})", leased.transport);
    drop(leased);
    runtime.shutdown_timeout(std::time::Duration::from_millis(0));
    Ok(())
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
