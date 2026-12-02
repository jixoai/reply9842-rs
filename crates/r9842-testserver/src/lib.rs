//! A minimal wire-v3 test server.
//!
//! The production server is Phase 5's `r9842-server`; this crate exists to give
//! the Rust client a v3 peer to talk to (and to smoke-test the transport layer)
//! in the meantime. It is deliberately small:
//!
//! - TLS with ALPN `reply9842/3`, using [`r9842_transport::tls::TlsAcceptor`].
//! - `HELLO` / `HELLO_ACK` with a configurable feature set.
//! - `REQUEST` forwarded to one plain-HTTP upstream, streamed back chunk by
//!   chunk as `RESPONSE_HEAD` + `RESPONSE_CHUNK`* + `RESPONSE_END`.
//! - `RESUME` replayed from an in-memory response buffer, `DELTA_MISS` when the
//!   entry is unknown, `CANCEL`, and `PING`/`PONG`.
//! - Connection-level `ERROR` for unknown, malformed or wrong-direction
//!   frames.
//!
//! # Not implemented
//!
//! - Downlink zstd (`RESPONSE_HEAD.encoding` is always identity) and any
//!   dictionary storage, so every `encoding=dcz2` request answers
//!   `DELTA_MISS`.
//! - Idempotent replay and request-body verification beyond the structural
//!   checks (`result_id` is verified, `idem_key` is not derived).
//! - Authentication (`auth_mode` is always 0).
//! - Response spooling: retained bytes live in memory, bounded only by the
//!   upstream response size and the resume TTL.
//!
//! # Lifecycle
//!
//! [`TestServer::start`] binds the listener, spawns the accept loop and returns
//! a [`TestServerHandle`]. Call [`TestServerHandle::shutdown`] to stop the
//! server, abort in-flight connections (including detached upstream pumps) and
//! release the port. Dropping the handle does the same without waiting.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod buffer;
mod error;
mod framing;
mod options;
mod session;
mod upstream;
mod wirecodes;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use r9842_transport::tls::TlsAcceptor;
use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

pub use error::{Error, Result};
pub use options::{DEFAULT_MAX_CONNS, DEFAULT_SERVER_NAME, ServerOptions, parse_feature_list};
pub use upstream::UpstreamBase;

use buffer::Store;

/// Deadline for the accept loop to stop after a shutdown signal.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Upstream pumps that outlived their connection, so shutdown can stop them.
///
/// A retained response keeps pumping after the client disconnects so a later
/// `RESUME` can continue it. Those tasks are owned by nobody else, so the
/// server tracks their handles explicitly.
#[derive(Debug, Default)]
pub(crate) struct PumpRegistry {
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl PumpRegistry {
    /// Remembers a detached pump, dropping handles that already finished.
    pub(crate) fn track(&self, handle: JoinHandle<()>) {
        let mut handles = match self.handles.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // A pump that already ended needs no tracking; keeping its handle
        // would grow the registry for the whole server lifetime.
        handles.retain(|handle| !handle.is_finished());
        handles.push(handle);
    }

    /// Aborts every tracked pump without waiting.
    pub(crate) fn abort_all(&self) {
        let drained = {
            let mut handles = match self.handles.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut *handles)
        };
        for handle in drained {
            handle.abort();
        }
    }

    /// Aborts every tracked pump and waits until each task has ended.
    pub(crate) async fn abort_all_and_join(&self) {
        let drained = {
            let mut handles = match self.handles.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut *handles)
        };
        for handle in &drained {
            handle.abort();
        }
        for handle in drained {
            let _ = handle.await;
        }
    }
}

/// Shared state of one running server.
struct ServerState {
    options: Arc<ServerOptions>,
    store: Arc<Store>,
    upstream: Arc<UpstreamBase>,
    pumps: Arc<PumpRegistry>,
}

/// Entry point: a minimal v3 server.
pub struct TestServer;

impl TestServer {
    /// Binds `addr`, loads TLS material and starts serving.
    ///
    /// `cert_pem` and `key_pem` are PEM-encoded; `upstream_base` is an
    /// `http://host[:port]` base that every request is forwarded to.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Config`] for an unusable option set,
    /// [`Error::InvalidUpstream`] for a malformed base URL, [`Error::Tls`] for
    /// unusable certificate material and [`Error::Bind`] when the socket cannot
    /// be bound.
    pub async fn start<A>(
        addr: A,
        cert_pem: &[u8],
        key_pem: &[u8],
        upstream_base: &str,
        options: ServerOptions,
    ) -> Result<TestServerHandle>
    where
        A: ToSocketAddrs,
    {
        options.validate()?;
        let acceptor = TlsAcceptor::from_pem(cert_pem, key_pem).map_err(Error::Tls)?;
        let upstream = Arc::new(UpstreamBase::parse(upstream_base)?);
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| Error::Bind { source })?;
        let local_addr = listener
            .local_addr()
            .map_err(|source| Error::Bind { source })?;

        let pumps = Arc::new(PumpRegistry::default());
        let state = Arc::new(ServerState {
            options: Arc::new(options),
            store: Arc::new(Store::default()),
            upstream,
            pumps: Arc::clone(&pumps),
        });
        let (shutdown, receiver) = watch::channel(false);
        let task = tokio::spawn(accept_loop(listener, acceptor, state, receiver));

        Ok(TestServerHandle {
            addr: local_addr,
            shutdown: Some(shutdown),
            task: Some(task),
            pumps,
        })
    }
}

/// Handle of a running test server.
///
/// [`TestServerHandle::shutdown`] stops the accept loop, aborts every
/// connection task and then every detached upstream pump, and waits for all of
/// them, so the port is free and no task outlives the handle.
pub struct TestServerHandle {
    addr: SocketAddr,
    shutdown: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
    pumps: Arc<PumpRegistry>,
}

impl TestServerHandle {
    /// Address the listener is actually bound to, with port 0 resolved.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Wakes the accept loop and waits for a complete stop.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Task`] when the accept loop panicked or did not stop
    /// within the shutdown deadline. Pumps are aborted either way.
    pub async fn shutdown(mut self) -> Result<()> {
        self.signal();
        let Some(task) = self.task.take() else {
            self.pumps.abort_all_and_join().await;
            return Ok(());
        };
        let join = tokio::time::timeout(SHUTDOWN_TIMEOUT, task).await;
        let result = match join {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Error::Task(error.to_string())),
            Err(_) => Err(Error::Task(
                "the accept loop did not stop within the shutdown deadline".to_owned(),
            )),
        };
        self.pumps.abort_all_and_join().await;
        result
    }

    fn signal(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            // A send error only means the accept loop is already gone.
            let _ = shutdown.send(true);
        }
    }
}

impl Drop for TestServerHandle {
    fn drop(&mut self) {
        self.signal();
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.pumps.abort_all();
    }
}

/// Accepts connections until shutdown, enforcing the concurrency cap.
async fn accept_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let semaphore = Arc::new(Semaphore::new(state.options.max_conns));
    let mut connections = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((tcp, _peer)) = accepted else {
                    continue;
                };
                // Over the cap: refuse by closing the socket before any TLS
                // bytes are exchanged.
                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    drop(tcp);
                    continue;
                };
                let acceptor = acceptor.clone();
                let state = Arc::clone(&state);
                connections.spawn(async move {
                    let _permit = permit;
                    let stream = match acceptor.accept_stream(tcp).await {
                        Ok(stream) => stream,
                        Err(_) => return,
                    };
                    let _ = session::Connection::serve(
                        stream,
                        Arc::clone(&state.options),
                        Arc::clone(&state.store),
                        Arc::clone(&state.upstream),
                        Arc::clone(&state.pumps),
                    )
                    .await;
                });
            }
            joined = connections.join_next(), if !connections.is_empty() => {
                let _ = joined;
            }
        }
    }

    connections.abort_all();
    while connections.join_next().await.is_some() {}
}
