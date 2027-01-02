//! Event stream emitted per request.
//!
//! [`Event`] carries enough detail to reconstruct the Go `stats.Record`
//! (`t/method/path/status/enc/up_raw/up_wire/down_raw/down_wire/ms_total/
//! ms_encode/ms_wire/ms_decode/ms_upstream/route/err`). The sink is called from
//! the request path, so implementations must be cheap and non-blocking; the
//! bundled [`ChannelSink`] enqueues into a bounded channel and drops on
//! overflow.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use tokio::sync::mpsc;

/// A single observation about one downstream request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The request was accepted and normalized; a route has been chosen.
    Started {
        /// Local request id, unique per process.
        request_id: u64,
        /// HTTP method.
        method: String,
        /// Origin-form path including query.
        path: String,
        /// Route selected for the first attempt.
        route: String,
    },
    /// A response head was received from the tunnel.
    Headed {
        /// Local request id.
        request_id: u64,
        /// Upstream HTTP status.
        status: u16,
        /// Response body encoding as reported on the wire
        /// (`identity`/`zstd`/`replay`).
        encoding: &'static str,
        /// Milliseconds from `Started` to the head.
        ms_wire: u64,
    },
    /// Plaintext bytes were written downstream.
    Bytes {
        /// Local request id.
        request_id: u64,
        /// Bytes delivered downstream so far.
        down_raw: u64,
        /// Tunnel payload bytes consumed so far (frames included).
        down_wire: u64,
    },
    /// The response terminator arrived and the downstream body is complete.
    Completed {
        /// Per-request totals.
        record: Record,
    },
    /// The request failed; `record.err` explains why.
    Failed {
        /// Per-request totals.
        record: Record,
    },
    /// A resume attempt started after a mid-stream tunnel failure.
    Resumed {
        /// Local request id.
        request_id: u64,
        /// Route that is being re-dialed: the recorded route first, then a
        /// failover candidate when that route cannot be re-dialed.
        route: String,
        /// Resume attempt number (1-based).
        attempt: u8,
        /// Plaintext offset requested in `RESUME.from`.
        from: u64,
        /// Last SSE event id sent with the resume, if any.
        event_id: String,
    },
    /// The server could not continue the response (`DELTA_MISS`).
    DeltaMiss {
        /// Local request id.
        request_id: u64,
        /// Resume attempt that missed.
        attempt: u8,
        /// Whether the client re-issues the full request afterwards.
        will_reissue: bool,
    },
    /// A different route was selected for a new attempt.
    RouteChanged {
        /// Local request id.
        request_id: u64,
        /// Route of the failed attempt.
        from: String,
        /// Route of the new attempt.
        to: String,
        /// Human-readable reason, e.g. `"down-weighted"`.
        reason: String,
    },
}

impl Event {
    /// The local request id this event belongs to.
    #[must_use]
    pub fn request_id(&self) -> u64 {
        match self {
            Self::Started { request_id, .. }
            | Self::Headed { request_id, .. }
            | Self::Bytes { request_id, .. }
            | Self::Resumed { request_id, .. }
            | Self::DeltaMiss { request_id, .. }
            | Self::RouteChanged { request_id, .. } => *request_id,
            Self::Completed { record } | Self::Failed { record } => record.request_id,
        }
    }
}

/// Per-request accounting, the Rust counterpart of the Go `stats.Record`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    /// Local request id.
    pub request_id: u64,
    /// Unix timestamp in milliseconds at request start.
    pub time_ms: u64,
    /// HTTP method.
    pub method: String,
    /// Origin-form path including query.
    pub path: String,
    /// Upstream status; 0 when no head was produced.
    pub status: u16,
    /// Request body encoding actually used (`identity` in Phase 1).
    pub request_encoding: &'static str,
    /// Response body encoding (`identity`/`zstd`/`replay`), empty when no head.
    ///
    /// `replay` means the server answered from its idempotency region; the
    /// bytes are still plaintext, so it decodes like `identity`.
    pub response_encoding: &'static str,
    /// Plaintext request body bytes.
    pub up_raw: u64,
    /// Bytes of the request body covered by the delta base (0 for identity).
    pub delta_reused_bytes: u64,
    /// Encoded request body bytes written to the tunnel.
    ///
    /// The `REQUEST` `body` payload only: frame headers, fixed fields, the
    /// method, the path and the header block are excluded. That makes it the
    /// same quantity the server records as `up_wire` — the uplink twin of the
    /// `down_wire` rule in #17 (#21).
    pub up_wire: u64,
    /// Plaintext response bytes delivered downstream.
    pub down_raw: u64,
    /// Tunnel payload bytes consumed for the response.
    pub down_wire: u64,
    /// Total wall time in milliseconds.
    pub ms_total: u64,
    /// Time spent encoding the request body.
    pub ms_encode: u64,
    /// Time to open the route connection (DNS/TCP/TLS/HTTP for HTTPS service;
    /// pool wait + dial for tunnel routes when no pooled session was reused).
    pub ms_connect: u64,
    /// Time spent writing the encoded request to the route (uplink phase).
    pub ms_send: u64,
    /// Time from the request write finishing to the response head.
    pub ms_head_wait: u64,
    /// Time from the response head to the response end (downlink phase).
    pub ms_download: u64,
    /// Time from request start to response head.
    pub ms_wire: u64,
    /// Time spent decoding response chunks (0 with identity encoding).
    pub ms_decode: u64,
    /// Upstream time-to-first-byte in milliseconds.
    pub ms_upstream: u64,
    /// Route id of the final attempt.
    pub route: String,
    /// Transport actually used (`tcp`/`quic`).
    pub transport: &'static str,
    /// Failure description; empty on success.
    ///
    /// Short by design: a request row and the tray footer each have one line
    /// to spend. A failure that carries a long explanation puts it in
    /// [`Record::err_hint`], so the narrow column shows the observation and a
    /// diagnostics pane can show the rest.
    pub err: String,
    /// The long explanation behind [`Record::err`], empty when there is none.
    ///
    /// Today only a proxy-path failure sets it (the possible causes and the
    /// order to verify them). The error's `Display` prints both paragraphs;
    /// the record splits them so a 56-point column is not truncated to a few
    /// characters while the full text stays available on hover and in 诊断.
    pub err_hint: String,
}

/// Receives [`Event`]s without blocking the request path.
pub trait EventSink: Send + Sync {
    /// Called from request tasks; must not block.
    fn emit(&self, event: Event);
}

/// An [`EventSink`] that drops every event.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopSink;

impl EventSink for NoopSink {
    fn emit(&self, _event: Event) {}
}

/// A bounded-channel [`EventSink`] with an explicit drop policy.
///
/// When the channel is full the event is dropped and the count is incremented,
/// so the request path never waits on a slow consumer.
pub struct ChannelSink {
    sender: mpsc::Sender<Event>,
    dropped: Arc<Mutex<u64>>,
}

impl ChannelSink {
    /// Creates a sink and its receiver with the given capacity.
    #[must_use]
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<Event>) {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        (
            Self {
                sender,
                dropped: Arc::new(Mutex::new(0)),
            },
            receiver,
        )
    }

    /// Number of events dropped because the channel was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.lock().map(|count| *count).unwrap_or(0)
    }
}

impl EventSink for ChannelSink {
    fn emit(&self, event: Event) {
        if self.sender.try_send(event).is_err() {
            if let Ok(mut count) = self.dropped.lock() {
                *count = count.saturating_add(1);
            }
        }
    }
}

/// A sink that forwards to a closure.
pub struct FnSink<F> {
    f: F,
}

impl<F> FnSink<F>
where
    F: Fn(Event) + Send + Sync,
{
    /// Wraps `f` into a sink.
    pub fn new(f: F) -> Self {
        Self { f }
    }
}

impl<F> EventSink for FnSink<F>
where
    F: Fn(Event) + Send + Sync,
{
    fn emit(&self, event: Event) {
        (self.f)(event);
    }
}

/// Milliseconds since the Unix epoch, clamped to `u64`.
pub(crate) fn unix_millis(now: SystemTime) -> u64 {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_sink_drops_instead_of_blocking() {
        let (sink, mut receiver) = ChannelSink::new(1);
        sink.emit(Event::Started {
            request_id: 1,
            method: "POST".into(),
            path: "/a".into(),
            route: "r".into(),
        });
        sink.emit(Event::Started {
            request_id: 2,
            method: "POST".into(),
            path: "/b".into(),
            route: "r".into(),
        });
        assert_eq!(receiver.try_recv().map(|e| e.request_id()), Ok(1));
        assert!(receiver.try_recv().is_err());
        assert_eq!(sink.dropped(), 1);
    }

    #[test]
    fn event_request_id_matches_record() {
        let record = Record {
            request_id: 7,
            ..Record::default()
        };
        assert_eq!(Event::Completed { record }.request_id(), 7);
    }

    #[test]
    fn unix_millis_is_nonzero_for_now() {
        assert!(unix_millis(SystemTime::now()) > 0);
    }
}
