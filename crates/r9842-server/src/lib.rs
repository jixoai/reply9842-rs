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
mod downlink;
mod error;
mod framing;
pub mod idem;
mod options;
pub mod proxyproto;
pub mod replay;
mod session;
mod spill;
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

use r9842_transport::quic::{QuicConnection, QuicListener};
use r9842_transport::tls::TlsAcceptor;
use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

pub use dictionary::{Dictionary, MIN_DICT_BODY};
pub use error::{Error, Result};
pub use idem::{IdemStore, Meta};
pub use options::{
    DEFAULT_MAX_CONNS, DEFAULT_RESUME_BUDGET_BYTES, DEFAULT_SERVER_NAME, IDLE_BASE_BYTES,
    MEMORY_BUDGET_BYTES, MEMORY_RETENTION_BYTES, PER_CONNECTION_BYTES, ServerOptions,
    parse_feature_list,
};
pub use replay::{LiveState, ReplayReject, judge};
pub use stats::{FailureCause, RequestRecord, Snapshot, Stats};
pub use upstream::{UpstreamBase, UpstreamSet};

use buffer::Store;

/// Deadline for the accept loop to stop after a shutdown signal.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often `server-stats.json` is rewritten.
const STATS_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// Cadence of the retention store's expiry sweep: a quarter of the TTL.
///
/// Bounds how long an expired entry can outlive its deadline, and the clamp
/// keeps it sane at both ends: a 1 s TTL would otherwise sweep four times a
/// second, and a 600 s TTL would leave a completed memory-only body resident
/// for two and a half minutes past its expiry.
fn expiry_sweep_interval(ttl: Duration) -> Duration {
    (ttl / 4).clamp(Duration::from_secs(1), Duration::from_secs(60))
}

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
pub(crate) struct ServerState {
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
        // The `Host` override travels in the option set (see
        // `ServerOptions::uphost`); it selects the header value only and never
        // takes part in parsing the `-upstream` list.
        let upstream = Arc::new(UpstreamSet::parse_with_host(
            &config.upstream_base,
            config.options.uphost.as_deref(),
        )?);
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| Error::Bind { source })?;
        let local_addr = listener
            .local_addr()
            .map_err(|source| Error::Bind { source })?;

        // QUIC shares the TCP port *number* without sharing the socket: TCP is
        // SOCK_STREAM, QUIC is UDP. One `-listen` therefore covers both, the
        // way the Go server's `-listen 0.0.0.0:28443` does. Binding after the
        // TCP listener means a `:0` request resolves to one port that both
        // transports use.
        let quic = if config.options.quic {
            let listener = QuicListener::bind(local_addr, &config.cert_pem, &config.key_pem)
                .map_err(quic_bind_error)?;
            Some(Arc::new(listener))
        } else {
            None
        };

        let pumps = Arc::new(PumpRegistry::default());
        // Retention is bounded by disk when a region exists and by RAM when it
        // does not: a deployment without `-idem-dir` cannot spool, so the
        // configuration is clamped to the resident ceiling rather than
        // pretending a disk-sized budget is available.
        let retention_cap = config.options.retention_cap_bytes(config.idem.is_some());
        let state = Arc::new(ServerState {
            options: Arc::new(config.options),
            store: Arc::new(Store::with_budget(retention_cap)),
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
        // Expiry sweep for retained entries. `insert` drops expired entries
        // already, so a busy server reclaims on its own; an idle one does not,
        // and a completed memory-only body would stay resident until the process
        // ended. A tick costs one lock acquisition and an O(n) scan of the live
        // entries with no I/O under it (the unlinks in `sweep_expired` run after
        // the release).
        //
        // The loop is a named function so its own behaviour is testable without
        // a listener (`sweep_expired_entries` below): a test can run it against
        // a store and assert `len() == 0`, which is the only way to prove
        // *reclamation* rather than lazy lookup-time expiry.
        {
            let store = Arc::clone(&state.store);
            let interval = expiry_sweep_interval(state.options.resume_ttl);
            tokio::spawn(sweep_expired_entries(store, interval, shutdown.subscribe()));
        }
        let task = tokio::spawn(accept_loop(listener, acceptor, quic, state, receiver));

        Ok(ServerHandle {
            addr: local_addr,
            shutdown: Some(shutdown),
            task: Some(task),
            pumps,
        })
    }
}

/// Runs the retention store's expiry sweep until `shutdown` reports `true`.
///
/// `insert` drops expired entries, so a busy server reclaims without this; the
/// whole point of the loop is the **idle** case, where no insert ever runs and
/// an expired body would otherwise stay resident for the life of the process.
/// A tick takes the index lock, walks the live entries and returns; the unlinks
/// for the victims happen after the lock is released
/// (`docs/concurrency-invariants.md` I1).
///
/// Exits when the channel reports `true` or the sender is dropped, so it cannot
/// outlive the server that spawned it.
async fn sweep_expired_entries(
    store: Arc<Store>,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                store.sweep_expired(std::time::Instant::now());
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
        }
    }
}

/// Maps a QUIC bind failure onto the server's startup error type.
fn quic_bind_error(error: r9842_transport::TransportError) -> Error {
    match error {
        r9842_transport::TransportError::Io(source) => Error::Bind { source },
        other => Error::Bind {
            source: std::io::Error::other(other.to_string()),
        },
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
///
/// The cap is one [`Semaphore`] shared by both transports, so a QUIC connection
/// cannot bypass `max_conns` by arriving over UDP. See [`accept_quic_one`] for
/// what exactly holds a permit.
async fn accept_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    quic: Option<Arc<QuicListener>>,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let semaphore = Arc::new(Semaphore::new(state.options.max_conns));
    let mut connections = JoinSet::new();

    // QUIC accept work runs in its own task, not as a `select!` branch. The
    // accept call completes the handshake inline with a 5 s deadline, so a
    // branch here would let one slow QUIC peer delay TCP accepts by up to the
    // handshake timeout — the coupling the TCP path already avoids by never
    // handshaking inline. Both transports then share the semaphore by `Arc`.
    let quic_task = match quic.as_ref() {
        Some(listener) => {
            let listener = Arc::clone(listener);
            let state = Arc::clone(&state);
            let semaphore = Arc::clone(&semaphore);
            let mut shutdown = shutdown.clone();
            Some(tokio::spawn(async move {
                accept_quic_loop(listener, state, semaphore, &mut shutdown).await;
            }))
        }
        None => None,
    };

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
                        // Bound the header sniff too: a peer that connects and
                        // sends nothing must not hold its max_conns permit
                        // forever before TLS even starts.
                        match tokio::time::timeout(
                            state.options.idle_timeout,
                            proxyproto::strip(&tcp),
                        )
                        .await
                        {
                            Ok(Ok(_)) => {}
                            _ => return,
                        }
                    }
                    let stream = match acceptor.accept_stream(tcp).await {
                        Ok(stream) => stream,
                        Err(_) => return,
                    };
                    let _ = session::Connection::serve(Box::new(stream), state, "tcp").await;
                });
            }
            joined = connections.join_next(), if !connections.is_empty() => {
                let _ = joined;
            }
        }
    }

    // The QUIC loop closes its endpoint and joins its sessions before it
    // returns, so awaiting it here is what makes QUIC part of the same
    // teardown: nothing is left spawning into a dying server.
    if let Some(task) = quic_task {
        let _ = task.await;
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

/// Accepts QUIC connections until shutdown, one session per connection.
///
/// # Permit granularity
///
/// The permit is held for the whole connection, and this server serves exactly
/// **one session per connection** (see [`accept_quic_one`]). Per-connection and
/// per-session therefore coincide, so one permit can neither under-count a
/// connection nor hide extra sessions behind a single permit. If this ever
/// serves many streams per connection, the permit must move inside the
/// per-stream task instead.
async fn accept_quic_loop(
    listener: Arc<QuicListener>,
    state: Arc<ServerState>,
    semaphore: Arc<Semaphore>,
    shutdown: &mut watch::Receiver<bool>,
) {
    // Sessions are owned here, not detached: shutdown must be able to abort
    // them and wait, exactly like the TCP `connections` set. The outer loop
    // awaits this whole task before tearing down, so nothing spawns into a
    // dying server.
    let mut sessions: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept_connection() => {
                let connection = match accepted {
                    Ok(connection) => connection,
                    // One bad datagram must not take the listener down; the
                    // TCP path `continue`s on error for the same reason.
                    Err(_) => continue,
                };
                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    // Over the cap: close the QUIC connection rather than drop
                    // the handle, so the peer is told instead of left to idle.
                    connection.close(b"too many connections");
                    continue;
                };
                let state = Arc::clone(&state);
                // The session runs in its own task so this loop can keep
                // accepting. The permit moves into that task, which is what
                // keeps the connection counted until its session ends.
                sessions.spawn(async move {
                    let _permit = permit;
                    accept_quic_one(connection, state).await;
                });
            }
            joined = sessions.join_next(), if !sessions.is_empty() => {
                let _ = joined;
            }
        }
    }

    // Closing the endpoint tells every live connection to stop, which ends
    // their sessions; abort is the backstop for a session stuck in a write.
    listener.close();
    sessions.abort_all();
    while sessions.join_next().await.is_some() {}
}

/// Serves the first (and only) session of one accepted QUIC connection.
///
/// # Why one session per connection
///
/// A QUIC connection may host many concurrent bidi streams, each its own wire
/// v3 session, and the transport exposes `accept_connection` for exactly that.
/// This server deliberately takes only the first session: serving every stream
/// would mean tracking a connection's lifetime against the `JoinSet` and the
/// permit, and a peer that opens streams forever would pin a permit even after
/// its last session ended. One session per connection is the simpler bound and
/// cannot leak — when it returns, the connection is closed and both the stream
/// and the UDP socket are released.
///
/// The tradeoff is one extra QUIC handshake per session versus stream reuse;
/// wire v3 clients already dial per session (`QuicDialer::dial` opens a
/// connection and one stream), so this matches how they behave today.
async fn accept_quic_one(connection: QuicConnection, state: Arc<ServerState>) {
    let stream = match connection.accept_session().await {
        Ok(stream) => stream,
        // No stream within the session deadline (or the peer left): closing
        // releases the connection's resources.
        Err(_) => {
            connection.close(b"no session");
            return;
        }
    };
    let _ = session::Connection::serve(Box::new(stream), state, "quic").await;
    // The session is over; drop the connection so its remaining streams and
    // UDP resources are released rather than lingering until the idle timeout.
    connection.close(b"session complete");
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    use crate::buffer::Retained;
    use bytes::Bytes;

    /// The idle reclamation the sweep exists for.
    ///
    /// `get_live` also drops an expired entry — but only if somebody asks, and
    /// on an idle server nobody does. The loop must therefore remove the entry
    /// itself: with **no lookup at all**, `len()` must reach 0 and the charged
    /// bytes must be released. (A test that asserts a later `RESUME` misses
    /// would pass even with the loop removed, because the lookup reclaims
    /// lazily — which is exactly why this one looks at the store.)
    #[tokio::test]
    async fn the_sweep_loop_reclaims_expired_entries_with_no_lookup() {
        let store = Arc::new(Store::default());
        let buffer = Arc::new(crate::buffer::BufferState::new());
        let resident = buffer.push(Bytes::from(vec![1u8; 1024]));
        store.insert(
            [1; 32],
            Arc::new(Retained::new(buffer, Duration::from_millis(10))),
        );
        assert_eq!(store.len(), 1);
        // The charge is the **resident** bytes — for a detached chunk that is
        // its own allocation, i.e. its payload, with no read window behind it.
        // `used_bytes` bounds RAM, so it must be what the chunks actually hold;
        // `BufferState::push` returns the exact figure it charged.
        assert_eq!(store.used_bytes(), resident);
        assert_eq!(
            resident,
            1024 + crate::buffer::BufferState::HANDLE_BYTES,
            "the charge must be the chunk's resident bytes"
        );

        let (shutdown, receiver) = watch::channel(false);
        let interval = Duration::from_millis(5);
        let task = tokio::spawn(sweep_expired_entries(
            Arc::clone(&store),
            interval,
            receiver,
        ));
        // Real time, kept tiny: a 10 ms TTL and a 5 ms interval mean the
        // first sweep after 40 ms must have run several times. The assertion
        // itself is `len() == 0`, an integer fact; the sleep only decides when
        // to look. `tokio`'s `test-util` feature is not enabled in this
        // workspace, so paused time is not available.
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert_eq!(
            store.len(),
            0,
            "the sweep must remove the expired entry without any lookup"
        );
        assert_eq!(store.used_bytes(), 0, "its bytes must be released");

        shutdown
            .send(true)
            .expect("the loop must still be listening");
        task.await.expect("the sweep task must not panic");
    }

    /// The sweep loop must exit on shutdown rather than outliving the server.
    #[tokio::test]
    async fn the_sweep_loop_returns_when_shutdown_is_signalled() {
        let store = Arc::new(Store::default());
        let (shutdown, receiver) = watch::channel(false);
        let task = tokio::spawn(sweep_expired_entries(
            store,
            Duration::from_secs(600),
            receiver,
        ));
        tokio::task::yield_now().await;
        shutdown.send(true).expect("send");
        // No timeout: a loop that ignored the signal would hang the suite.
        task.await.expect("the sweep task must exit on shutdown");
    }

    /// The sweep cadence is a quarter of the TTL, clamped at both ends.
    #[test]
    fn the_sweep_interval_tracks_the_ttl_within_bounds() {
        assert_eq!(
            expiry_sweep_interval(Duration::from_secs(600)),
            Duration::from_secs(60),
            "a 600 s TTL must sweep every 60 s"
        );
        assert_eq!(
            expiry_sweep_interval(Duration::from_secs(1)),
            Duration::from_secs(1),
            "a 1 s TTL must not sweep more often than once a second"
        );
        assert_eq!(
            expiry_sweep_interval(Duration::from_secs(4)),
            Duration::from_secs(1),
            "ttl/4 = 1 s for a 4 s TTL"
        );
    }
}
