//! Production wire-v3 relay server.
//!
//! # Why this crate exists
//!
//! [`r9842-testserver`] is a scripted test double: it answers `DELTA_MISS` to
//! every dcz2 request *by design* (`session.rs:341`, "No dictionary store"), so
//! a client's delta layer can never engage against it. That made every Rust
//! benchmark show a 0% delta hit rate — not because the client was broken, but
//! because no endpoint existed that could resolve a delta base.
//!
//! This crate is that endpoint. The session machinery (framing, `RESUME`
//! retention, upstream pumping, connect/head/idle timeouts) is shared with
//! [`r9842-testserver`] by construction: it was moved here, and the delta path
//! is the one behaviour that differs.
//!
//! # Delta round trip
//!
//! ```text
//! client                                     server
//!   │  REQUEST { base_id: Some(b), body: dcz2 }
//!   │─────────────────────────────────────────────►
//!   │                            Dictionary::get(b) ──► plaintext base
//!   │                            decode_dcz2(body, base)
//!   │                              └─ verifies SHA-256(base) from the header
//!   │                            Dictionary::insert(plaintext)  ← next base
//!   │  RESPONSE_HEAD ◄───────────────────────────────
//! ```
//!
//! Two identities appear here and they are **not** interchangeable:
//!
//! * [`BaseId`] — BLAKE3-256 of the base body. Carried in the `REQUEST` frame's
//!   `base_id` field, and the key of [`Dictionary`].
//! * `DictSha` — SHA-256 of the base body. Carried in the dcz2 header and
//!   checked by [`r9842_codec::decode_dcz2`] to prove the resolved base is the
//!   exact dictionary the client compressed against.
//!
//! Keying the dictionary by `DictSha` would not work: the server cannot compute
//! it before it knows which base to load.
//!
//! [`r9842-testserver`]: https://docs.rs/r9842-testserver
//! [`BaseId`]: r9842_codec::BaseId

mod buffer;
pub mod cli;
pub mod dictionary;
mod error;
mod framing;
pub mod idem;
mod options;
pub mod proxyproto;
mod session;
pub mod stats;
mod upstream;
mod wirecodes;

#[cfg(test)]
mod dictionary_tests;
#[cfg(test)]
mod idem_tests;
#[cfg(test)]
mod proxyproto_tests;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use r9842_transport::tls::TlsAcceptor;
use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

pub use dictionary::Dictionary;
pub use idem::{IdemStore, Meta};
pub use error::{Error, Result};
pub use options::{DEFAULT_MAX_CONNS, DEFAULT_SERVER_NAME, ServerOptions, parse_feature_list};
pub use stats::{RequestRecord, Snapshot, Stats};
pub use upstream::{UpstreamBase, UpstreamSet};

use buffer::Store;

/// Deadline for the accept loop to stop after a shutdown signal.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often `server-stats.json` is rewritten.
const STATS_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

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
    upstream: Arc<UpstreamSet>,
    pumps: Arc<PumpRegistry>,
    /// Delta bases. `None` disables the delta layer entirely (every dcz2
    /// request is answered with `DELTA_MISS`).
    dictionary: Option<Arc<Dictionary>>,
    /// Per-request log and counters. Always present; a null sink in tests.
    stats: Arc<Stats>,
    /// Disk idempotency region. `None` keeps retention memory-only.
    idem: Option<Arc<crate::idem::IdemStore>>,
}

/// How to start a server: TLS material, upstream and the delta dictionary.
pub struct ServerConfig {
    /// PEM certificate chain.
    pub cert_pem: Vec<u8>,
    /// PEM private key.
    pub key_pem: Vec<u8>,
    /// `http://host[:port]` bases, comma-separated for failover. Dialling
    /// tries each in order; the `Host` header always comes from the first.
    pub upstream_base: String,
    /// Behaviour switches (timeouts, caps, advertised features).
    pub options: ServerOptions,
    /// Content-addressed delta dictionary, or `None` to disable delta.
    pub dictionary: Option<Arc<Dictionary>>,
    /// Request log and counters. Use [`Stats::null`] to discard both.
    pub stats: Arc<Stats>,
    /// Disk idempotency region. `None` keeps retention memory-only (the
    /// behaviour before P0-1); `Some` makes a restart preserve in-flight
    /// exchanges.
    pub idem: Option<Arc<crate::idem::IdemStore>>,
}

/// A running relay server.
pub struct RelayServer;

impl RelayServer {
    /// Binds `addr` and starts serving.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Config`] for an unusable option set,
    /// [`Error::InvalidUpstream`] for a malformed base URL, [`Error::Tls`] for
    /// unusable certificate material and [`Error::Bind`] when the socket cannot
    /// be bound.
    pub async fn start<A>(addr: A, config: ServerConfig) -> Result<ServerHandle>
    where
        A: ToSocketAddrs,
    {
        config.options.validate()?;
        let acceptor =
            TlsAcceptor::from_pem(&config.cert_pem, &config.key_pem).map_err(Error::Tls)?;
        let upstream = Arc::new(UpstreamSet::parse(&config.upstream_base)?);
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| Error::Bind { source })?;
        let local_addr = listener
            .local_addr()
            .map_err(|source| Error::Bind { source })?;

        let pumps = Arc::new(PumpRegistry::default());
        let resume_budget_bytes = config.options.resume_budget_bytes;
        let state = Arc::new(ServerState {
            options: Arc::new(config.options),
            store: Arc::new(Store::with_budget(resume_budget_bytes)),
            upstream,
            pumps: Arc::clone(&pumps),
            dictionary: config.dictionary,
            stats: Arc::clone(&config.stats),
            idem: config.idem,
        });
        let (shutdown, receiver) = watch::channel(false);
        // Periodic stats snapshot, the same shape the Go server rewrites for
        // its dashboard. Written every 10 s rather than per request: a rewrite
        // is an open+rename, which must not ride on the request path.
        {
            let stats = Arc::clone(&state.stats);
            let mut ticker = shutdown.subscribe();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(STATS_FLUSH_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let _ = stats.flush_stats();
                        }
                        changed = ticker.changed() => {
                            if changed.is_err() || *ticker.borrow() {
                                return;
                            }
                        }
                    }
                }
            });
        }
        let task = tokio::spawn(accept_loop(listener, acceptor, state, receiver));

        Ok(ServerHandle {
            addr: local_addr,
            shutdown: Some(shutdown),
            task: Some(task),
            pumps,
        })
    }
}

/// Handle of a running server.
///
/// [`ServerHandle::shutdown`] stops the accept loop, aborts every connection
/// task and then every detached upstream pump, and waits for all of them, so
/// the port is free and no task outlives the handle.
pub struct ServerHandle {
    addr: SocketAddr,
    shutdown: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
    pumps: Arc<PumpRegistry>,
}

impl ServerHandle {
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

impl Drop for ServerHandle {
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
                    // A load balancer in front injects a PROXY line before the
                    // TLS ClientHello. Peek first: a direct client's bytes stay
                    // untouched, so this is a no-op unless the header is
                    // actually present.
                    if state.options.proxy_protocol {
                        if let Err(_error) = proxyproto::strip(&tcp).await {
                            return;
                        }
                    }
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
                        state.dictionary.clone(),
                        Arc::clone(&state.stats),
                        state.idem.clone(),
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
