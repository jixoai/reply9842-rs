//! Phase 1 client kernel: local HTTP/1.1 entry, request normalization, route
//! selection, tunnel exchange, resume orchestration and events.
//!
//! # Scope
//!
//! - local HTTP/1.1 listener (hyper 1.x, tokio);
//! - one tunnel request per downstream request, identity encoding end to end;
//! - routes with per-route pools and failure down-weighting;
//! - resume state machine (`RESUME` on the recorded route first, then other
//!   tunnel routes, `DELTA_MISS` re-issue, `CANCEL` when the downstream
//!   disappears);
//! - [`Event`] stream sufficient to rebuild the Go `stats.Record`.
//!
//! `FeaturePolicy` gates the optional AI-SSE layers. `delta` sends request
//! bodies as dcz2 against a base picked from [`r9842_history::DiskHistory`];
//! `downlink-zstd` asks the server to compress and lets
//! [`r9842_session::Session`] decode it; `resume` drives retention and resend.
//! Each layer is either `Off` (bypass it completely) or `On` (always enable
//! it); the old `Auto` position was removed in #18.
//!
//! # Runtime ownership
//!
//! Hosts that already own a tokio runtime call [`Client::start`]. Hosts whose
//! event loop is not tokio (nsh, a Go cgo bridge) call [`spawn`], which creates
//! a dedicated tokio runtime thread and returns a [`ClientHandle`] usable from
//! any thread.
//!
//! # Integration
//!
//! Tunnel framing, HELLO, one-request-at-a-time exchange and downlink decoding
//! live in [`r9842_session`]; base history lives in [`r9842_history`]. The
//! [`session`] module is only a thin adapter (type translation plus wire
//! accounting), and every history call runs in `spawn_blocking` so the async
//! request path never performs blocking filesystem I/O.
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
pub mod service;
pub mod session;
pub mod target;
pub mod tunnel;

pub use config::{Config, FeaturePolicy, RouteConfig, RouteTarget, Toggle, TransportKind};
pub use error::{ClientError, SessionError, StreamError, retryable_before_head};
pub use events::{Event, EventSink, NoopSink, Record};
pub use idem::SELECTED_HEADERS;
pub use normalize::{MAX_REQUEST_BODY, NormalizedRequest, Normalizer, Rejection};
pub use route::{Choice, RouteFit, RoutePolicy, RouteSnapshot};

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
        let history = pipeline::Engine::open_history(&cfg).await?.map(Arc::new);
        let policy = Arc::new(RoutePolicy::new(&cfg.routes)?);
        let engine = Arc::new(pipeline::Engine {
            config: Arc::clone(&cfg),
            policy: Arc::clone(&policy),
            pools: (0..policy.len())
                .map(|_| tunnel::RoutePool::new())
                .collect(),
            sink: Arc::clone(&sink),
            history,
            request_ids: Arc::new(std::sync::atomic::AtomicU64::new(1)),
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
            policy,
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
    /// The same `RoutePolicy` the request path observes, kept so a host can
    /// read what the kernel measured ([`RoutePolicy::snapshots`]).
    policy: Arc<RoutePolicy>,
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

    /// What the kernel has measured about each route.
    ///
    /// The same `RoutePolicy` the request path observes, so these are the
    /// samples that actually drive selection. Fitted fields are `None` until
    /// a fit exists; see [`route::RouteSnapshot`].
    #[must_use]
    pub fn route_snapshots(&self) -> Vec<route::RouteSnapshot> {
        self.policy.snapshots()
    }

    /// The policy the request path observes.
    ///
    /// Exposed so a host can record into it (`observe_success`) and read it
    /// back ([`route::RoutePolicy::snapshots`]) — the headless test driver
    /// feeds synthetic samples through the same object the kernel fits, so a
    /// test exercises the real model instead of a second implementation.
    /// Nothing here clones or locks on the request path: `start`/`spawn` put
    /// the `Arc` in this handle once, and readers take the policy's own
    /// per-route locks for the length of one snapshot.
    #[must_use]
    pub fn policy(&self) -> &Arc<RoutePolicy> {
        &self.policy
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
    let (ready_tx, ready_rx) =
        std::sync::mpsc::channel::<Result<(SocketAddr, Arc<RoutePolicy>), ClientError>>();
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
                // Resolve everything that can fail *before* reporting
                // readiness: a host must never receive a bound-but-dead handle.
                let policy = match RoutePolicy::new(&cfg.routes) {
                    Ok(policy) => Arc::new(policy),
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let pools = (0..policy.len())
                    .map(|_| tunnel::RoutePool::new())
                    .collect();
                let history = match pipeline::Engine::open_history(&cfg).await {
                    Ok(history) => history.map(Arc::new),
                    Err(error) => {
                        let _ = error;
                        None
                    }
                };
                let engine = Arc::new(pipeline::Engine {
                    config: Arc::clone(&cfg),
                    policy: Arc::clone(&policy),
                    pools,
                    sink,
                    history,
                    request_ids: Arc::new(std::sync::atomic::AtomicU64::new(1)),
                });
                // The listener owns its own shutdown channel; `spawn` keeps
                // driving `serve` until it returns, so the bounded drain in
                // `HttpListener::serve` actually runs before the runtime is
                // dropped. Cancelling `serve` here would abort in-flight
                // responses instead of draining them.
                // The listener is bound and the configuration is valid.
                if ready_tx.send(Ok((local_addr, policy))).is_err() {
                    return;
                }
                let (internal_tx, internal_rx) = tokio::sync::watch::channel(false);
                let mut serve = std::pin::pin!(listener.serve(engine, internal_rx));
                tokio::select! {
                    _ = &mut serve => {}
                    _ = shutdown_rx => {
                        // Signal the listener and keep awaiting it so its
                        // bounded drain runs before the runtime is dropped.
                        let _ = internal_tx.send(true);
                        let _ = (&mut serve).await;
                    }
                }
            });
        })
        .map_err(|error| ClientError::Thread {
            message: format!("failed to spawn client runtime thread: {error}"),
        })?;

    let (local_addr, policy) = match ready_rx.recv() {
        Ok(Ok((addr, policy))) => (addr, policy),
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
        policy,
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
            local_api_key: None,
            transport: TransportKind::Auto,
            features: FeaturePolicy::plain(),
            history_dir: PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: Vec::new(),
            inject_headers: Vec::new(),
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
    async fn delta_on_is_accepted_at_startup() {
        let mut cfg = test_config();
        cfg.features.delta = Toggle::On;
        cfg.history_bytes = 1 << 20;
        // A directory that can be created: delta=On is a supported
        // configuration once a usable history exists.
        let dir = std::env::temp_dir().join(format!("r9842-client-test-{}", std::process::id()));
        cfg.history_dir = dir.clone();
        let handle = Client::start(cfg, Arc::new(NoopSink))
            .await
            .expect("delta=On with a history directory starts");
        handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delta_on_without_history_dir_is_rejected() {
        let mut cfg = test_config();
        cfg.features.delta = Toggle::On;
        let error = match Client::start(cfg, Arc::new(NoopSink)).await {
            Ok(handle) => {
                handle.shutdown().await;
                panic!("start should have rejected delta=On without history_dir");
            }
            Err(error) => error,
        };
        assert!(
            matches!(error, ClientError::Config { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn downlink_zstd_on_is_accepted_at_startup() {
        let mut cfg = test_config();
        cfg.features.downlink_zstd = Toggle::On;
        let handle = Client::start(cfg, Arc::new(NoopSink))
            .await
            .expect("downlink-zstd=On starts");
        handle.shutdown().await;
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
