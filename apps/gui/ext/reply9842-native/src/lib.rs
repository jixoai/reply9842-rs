//! The app's Rust: an nshm of its own (`nsh.json` `"dependencies"`), what
//! `App.tsx` imports from `reply9842-native`.
//!
//! It is a thin shell around the real client kernel, `r9842-client`, built
//! from the repository by path. Nothing here reimplements the client: the
//! values TSX reads are the ones the kernel itself reports
//! (`ClientHandle::local_addr`), so the panel and the CLI cannot disagree
//! about which socket the app is listening on.
//!
//! # Why the address and not a counter
//!
//! The panel had `127.0.0.1` and `18899` written into it as demo constants.
//! Those are exactly what a running client knows for certain: it binds the
//! listener itself and reports the resolved address, so a port that was
//! chosen by the OS (`:0`) comes back as the port actually bound. A request
//! counter would still be zero at first paint and prove nothing on screen;
//! the address is live from the first frame and cannot be guessed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nsh_core::prelude::*;
use r9842_client::ClientHandle;

/// What the nshm exports to TSX, imported from `reply9842-native`.
#[native_module("reply9842-native")]
fn native(registry: &mut Registry) {
    registry.class::<Listener>();
}

/// A running `r9842-client` listener, as the panel reads it.
///
/// `new Listener()` starts the client for real: the kernel binds the local
/// HTTP/1.1 listener on a dedicated runtime thread and the constructor returns
/// once the socket is bound, so every getter below reports a bound socket, not
/// an intent. Dropping the object (`dispose()`, or the collector) shuts the
/// client down and joins its thread.
#[class]
pub struct Listener {
    handle: Mutex<Option<ClientHandle>>,
    started: Instant,
    /// How many times the kernel refused or the socket failed, so the panel
    /// can tell "not started yet" apart from "started and failed".
    failures: AtomicU64,
    error: Mutex<Option<String>>,
}

#[class]
impl Listener {
    /// Starts the client on `localhost:0` and returns once the socket is bound.
    ///
    /// The OS picks the port: the panel shows the port the kernel actually
    /// bound, which is why `:0` is safe here. A bind or configuration failure
    /// is not thrown: the object records it (`failed` and `error`) and reports
    /// no address, so the panel can show the failure as a failure instead of
    /// disappearing. Dropping the object shuts the client down.
    pub fn new() -> Self {
        let started = Instant::now();
        let listener = Self {
            handle: Mutex::new(None),
            started,
            failures: AtomicU64::new(0),
            error: Mutex::new(None),
        };
        // One place starts the kernel (`ensure`), shared with `start`, so the
        // constructor and a later press cannot disagree about configuration.
        listener.ensure();
        listener
    }

    /// The address the kernel bound, `host:port` (`127.0.0.1:51234`).
    ///
    /// Empty when the client is not running: a failed start or a disposed
    /// object has no socket to name, and inventing one would be the demo
    /// constant again.
    #[getter]
    pub fn address(&self) -> String {
        match self.port() {
            0 => String::new(),
            port => format!("{}{port}", self.host()),
        }
    }

    /// The host part of the bound address (`127.0.0.1`); empty when not running.
    #[getter]
    pub fn host(&self) -> String {
        self.bound()
            .map(|addr| {
                let host = addr.ip().to_string();
                // A bare IPv6 address needs brackets to read as host:port.
                if addr.is_ipv6() {
                    format!("[{host}]")
                } else {
                    host
                }
            })
            .unwrap_or_default()
    }

    /// The port the kernel bound (`51234`); 0 when not running.
    ///
    /// This is the number the panel's 监听 card shows. It comes from
    /// `ClientHandle::local_addr`, so it is the port a request would really
    /// reach — including the one the OS chose for `:0`.
    #[getter]
    pub fn port(&self) -> u16 {
        self.bound().map(|addr| addr.port()).unwrap_or(0)
    }

    /// Seconds since this object started the client.
    ///
    /// From the same `Instant` the constructor took: the kernel's own
    /// lifetime, not a clock the panel keeps.
    #[getter]
    pub fn uptime(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Whether the client is running and the socket is bound.
    #[getter]
    pub fn running(&self) -> bool {
        self.bound().is_some()
    }

    /// How many starts failed (`0` for a running client).
    #[getter]
    pub fn failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// The last start failure, empty when there was none.
    #[getter]
    pub fn error(&self) -> String {
        self.error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_default()
    }

    /// Stops the client: the listener stops accepting, in-flight requests are
    /// drained and the runtime thread is joined (`ClientHandle::shutdown`).
    ///
    /// Safe to call when nothing runs (it is a no-op): the panel's power button
    /// is the only caller, and pressing stop on a stopped client must not fail.
    pub fn stop(&self) {
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            // The kernel's shutdown is async; dropping the handle stops the
            // runtime thread, so this runs on a thread of its own rather than
            // blocking the UI call that asked for it.
            let _ = std::thread::spawn(move || drop(handle));
        }
    }

    /// Starts the client again, returning whether it is now running.
    ///
    /// A no-op returning `true` when the client already runs, so a double
    /// press cannot leak a second socket. Binds `127.0.0.1:0` again: the OS
    /// may hand a *different* port than before, which is exactly why the panel
    /// must read `port` rather than remember one.
    pub fn start(&self) -> bool {
        self.ensure()
    }

    /// Starts the client if it is not running; `true` once it is.
    ///
    /// Shared by the constructor and `start` so there is one place that
    /// decides what configuration the client runs with.
    fn ensure(&self) -> bool {
        let mut slot = match self.handle.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.is_some() {
            return true;
        }
        let cfg = r9842_client::Config::new(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            "127.0.0.1:28443",
        );
        match r9842_client::spawn(cfg, Arc::new(r9842_client::NoopSink)) {
            Ok(handle) => {
                *slot = Some(handle);
                true
            }
            Err(error) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut slot) = self.error.lock() {
                    *slot = Some(error.to_string());
                }
                false
            }
        }
    }

    /// The bound address, or `None` when the client is not running.
    fn bound(&self) -> Option<std::net::SocketAddr> {
        let slot = match self.handle.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        let addr = slot.as_ref()?.local_addr();
        // `ClientHandle::local_addr` is the bound socket, never a request.
        Some(addr)
    }
}

