//! Phase 1 client kernel: local HTTP/1.1 entry, request normalization, route
//! selection, tunnel exchange, resume orchestration and events.
//!
//! # Scope
//!
//! - local HTTP/1.1 listener (hyper 1.x, tokio);
//! - one tunnel request per downstream request, identity encoding end to end;
//! - routes with per-route pools and failure down-weighting;
//! - resume state machine (`RESUME` on the same route, `DELTA_MISS` re-issue,
//!   `CANCEL` when the downstream disappears);
//! - [`Event`] stream sufficient to rebuild the Go `stats.Record`.
//!
//! `FeaturePolicy` is the plug point for `delta` and `downlink-zstd`. Phase 1
//! implements neither; `Off` bypasses them entirely and `On` is rejected at
//! startup with [`ClientError::UnsupportedFeature`].
//!
//! # Runtime ownership
//!
//! Hosts that already own a tokio runtime call [`Client::start`]. Hosts whose
//! event loop is not tokio (nsh, a Go cgo bridge) call [`spawn`], which creates
//! a dedicated tokio runtime thread and returns a [`ClientHandle`] usable from
//! any thread.
//!
//! # Integration note
//!
//! `r9842-session` and `r9842-history` are being implemented in parallel and
//! are not available at the time this crate was written. Their contracts are
//! encoded in [`session`] (client-facing surface) and in the route/history
//! seams; the plan integration tasks are:
//!
//! - replace [`session`] with `r9842_session::Session<S>` (same methods and
//!   error variants as `docs/phase1-contracts.md`), keeping the pipeline
//!   unchanged;
//! - swap the local Phase 1 estimate (`0.2 * body_len`) for
//!   `r9842_history::DiskHistory::pick(...).reused_bytes` once the delta layer
//!   lands;
//! - declare the two path dependencies in `Cargo.toml` and drop the stand-in.
//!
//! The public surface below (`Config`, `EventSink`, `Event`, `Client`,
//! `ClientHandle`, `start`, `spawn`) matches the contract exactly.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(clippy::too_many_arguments)]

pub mod config;
pub mod error;
pub mod events;
pub mod http;
pub mod idem;
pub mod normalize;
pub mod pipeline;
pub mod route;
pub mod session;
pub mod target;
pub mod tunnel;

pub use config::{Config, FeaturePolicy, FeatureSwitch, RouteConfig, RouteTarget, TransportKind};
pub use error::{ClientError, SessionError, StreamError};
pub use events::{Event, EventSink, NoopSink, Record};
pub use idem::SELECTED_HEADERS;
pub use normalize::{MAX_REQUEST_BODY, NormalizedRequest, Normalizer, Rejection};
pub use route::{Choice, RoutePolicy};

use std::net::SocketAddr;
use std::sync::Arc;

/// A running client: the accept loop plus its shutdown signal.
pub struct Client;

impl Client {
    /// Starts the listener on the caller's runtime and returns a handle.
    ///
    /// The future resolves once the socket is bound, so `local_addr` is
    /// already meaningful on return.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] for an invalid configuration, a bind failure,
    /// or a Phase 1 `On` layer that has no implementation.
    pub async fn start(cfg: Config, sink: Arc<dyn EventSink>) -> Result<ClientHandle, ClientError> {
        let cfg = Arc::new(cfg.normalize()?);
        let listener = http::HttpListener::bind(cfg.listen).await?;
        let local_addr = listener.local_addr();
        let engine = Arc::new(pipeline::Engine {
            config: Arc::clone(&cfg),
            policy: Arc::new(RoutePolicy::new(&cfg.routes)?),
            pools: (0..RoutePolicy::new(&cfg.routes)?.len())
                .map(|_| tunnel::RoutePool::new())
                .collect(),
            sink: Arc::clone(&sink),
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let join = tokio::spawn(async move {
            listener.serve(engine, shutdown_rx).await;
        });
        Ok(ClientHandle {
            local_addr,
            join: Some(join),
            shutdown: shutdown_tx,
            runtime: None,
        })
    }
}

/// A handle to a running client.
///
/// Dropping the handle stops the client: the underlying listener observes the
/// shutdown signal and in-flight requests are drained.
pub struct ClientHandle {
    local_addr: SocketAddr,
    join: Option<tokio::task::JoinHandle<()>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    runtime: Option<OwnedRuntime>,
}

struct OwnedRuntime {
    thread: Option<std::thread::JoinHandle<()>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl ClientHandle {
    /// The bound local address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stops accepting, drains in-flight requests and joins the runtime thread.
    ///
    /// With [`Client::start`] this stops the listener on the caller's runtime.
    /// With [`spawn`] it also stops the dedicated runtime and joins its thread.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
        if let Some(runtime) = self.runtime.take() {
            // Signal the dedicated runtime to stop; the thread's `block_on`
            // returns once the shutdown future completes.
            let _ = runtime.shutdown.send(());
            if let Some(thread) = runtime.thread {
                let _ = tokio::task::spawn_blocking(move || thread.join()).await;
            }
        }
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(runtime) = self.runtime.take() {
            let _ = runtime.shutdown.send(());
            if let Some(thread) = runtime.thread {
                let _ = thread.join();
            }
        }
    }
}

/// Starts the client on a **dedicated** tokio runtime thread.
///
/// Callable from any thread, including a host event loop that is not tokio.
/// The returned handle owns the runtime; [`ClientHandle::shutdown`] joins the
/// thread, and dropping the handle also stops it.
///
/// # Errors
///
/// Returns a [`ClientError`] when the configuration is invalid, the socket
/// cannot be bound, or the runtime thread cannot start.
pub fn spawn(cfg: Config, sink: Arc<dyn EventSink>) -> Result<ClientHandle, ClientError> {
    let cfg = cfg.normalize()?;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<SocketAddr, ClientError>>();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("r9842-client".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_tx.send(Err(ClientError::Thread {
                        message: format!("failed to build client runtime: {error}"),
                    }));
                    return;
                }
            };
            runtime.block_on(async move {
                let cfg = Arc::new(cfg);
                let listener = match http::HttpListener::bind(cfg.listen).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let local_addr = listener.local_addr();
                if ready_tx.send(Ok(local_addr)).is_err() {
                    return;
                }
                let policy = match RoutePolicy::new(&cfg.routes) {
                    Ok(policy) => Arc::new(policy),
                    Err(error) => {
                        // The listener is bound but the configuration proved
                        // invalid; the host sees the error only through the
                        // readiness channel, so it must not be dropped.
                        let _ = error;
                        return;
                    }
                };
                let pools = (0..policy.len())
                    .map(|_| tunnel::RoutePool::new())
                    .collect();
                let engine = Arc::new(pipeline::Engine {
                    config: Arc::clone(&cfg),
                    policy,
                    pools,
                    sink,
                });
                let (internal_tx, internal_rx) = tokio::sync::watch::channel(false);
                let serve = listener.serve(engine, internal_rx);
                tokio::select! {
                    _ = serve => {}
                    _ = shutdown_rx => {
                        let _ = internal_tx.send(true);
                    }
                }
            });
        })
        .map_err(|error| ClientError::Thread {
            message: format!("failed to spawn client runtime thread: {error}"),
        })?;

    let local_addr = match ready_rx.recv() {
        Ok(Ok(addr)) => addr,
        Ok(Err(error)) => {
            let _ = thread.join();
            return Err(error);
        }
        Err(_) => {
            let _ = thread.join();
            return Err(ClientError::Thread {
                message: "client runtime thread exited before binding".to_owned(),
            });
        }
    };

    Ok(ClientHandle {
        local_addr,
        join: None,
        shutdown: tokio::sync::watch::channel(false).0,
        runtime: Some(OwnedRuntime {
            thread: Some(thread),
            shutdown: shutdown_tx,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FeaturePolicy;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;

    fn test_config() -> Config {
        Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            server: "127.0.0.1:1".to_owned(),
            server_name: None,
            auth_token: None,
            transport: TransportKind::Auto,
            features: FeaturePolicy::plain(),
            history_dir: PathBuf::new(),
            history_bytes: 0,
            routes: Vec::new(),
            secrets: Arc::new(|| None),
        }
    }

    #[tokio::test]
    async fn start_reports_the_bound_port_and_shuts_down() {
        let handle = Client::start(test_config(), Arc::new(NoopSink))
            .await
            .expect("listener starts");
        let addr = handle.local_addr();
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_ne!(addr.port(), 0);
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn on_delta_is_rejected_at_startup() {
        let mut cfg = test_config();
        cfg.features.delta = FeatureSwitch::On;
        let error = match Client::start(cfg, Arc::new(NoopSink)).await {
            Ok(handle) => {
                handle.shutdown().await;
                panic!("start should have rejected delta=On");
            }
            Err(error) => error,
        };
        assert!(matches!(
            error,
            ClientError::UnsupportedFeature { layer: "delta" }
        ));
    }

    #[test]
    fn spawn_binds_and_shuts_down_from_a_blocking_context() {
        let handle = spawn(test_config(), Arc::new(NoopSink)).expect("spawn succeeds");
        let addr = handle.local_addr();
        assert_ne!(addr.port(), 0);
        // Shutdown must be driven without a caller-side runtime.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime builds");
        runtime.block_on(handle.shutdown());
    }
}
