//! Per-request logging and process-level statistics.
//!
//! # Why this exists
//!
//! The Go server writes two files that every operational decision depends on:
//!
//! * `server.jsonl` — one line per request (`t`, `status`, `enc`, `up_raw`,
//!   `up_wire`, `down_raw`, `down_wire`, `ms_total`, …). Every status
//!   distribution and delta hit-rate number in the migration notes came from
//!   this file.
//! * `server-stats.json` — a periodically rewritten snapshot (request counts,
//!   bytes, uptime) that a dashboard or `curl` can poll.
//!
//! Without an equivalent the Rust server is unobservable: there would be no way
//! to tell a `DELTA_MISS` storm from a healthy run, or to compare against the
//! Go deployment during a side-by-side rollout.
//!
//! # Field compatibility
//!
//! The JSON keys deliberately mirror the Go log (`t` not `ts`, `enc` not
//! `encoding`, `ms_total`, `up_raw`/`up_wire`, `down_raw`/`down_wire`) so the
//! existing analysis scripts and my own inspection one-liners keep working
//! against either implementation during the rollout.
//!
//! # Locking
//!
//! One `Mutex` guards the counters and the file sink. Nothing inside the
//! critical section does blocking IO beyond a `write_all` on an already-open
//! file; the line is formatted (allocated) **before** taking the lock so a long
//! body never lengthens the critical section. This follows the invariant that
//! cost the Go server three production incidents: no unbounded work (IO, O(n)
//! scans) under a lock that the request path also takes.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// One finished request.
///
/// Built by the session after the response ends (or fails), then handed to
/// [`Stats::record`]. All sizes are bytes; all times milliseconds unless the
/// field says otherwise.
#[derive(Debug, Clone, Default)]
pub struct RequestRecord {
    /// HTTP method, e.g. `POST`.
    pub method: String,
    /// Request path including the query string.
    pub path: String,
    /// Upstream status code; `0` when the request never got a head.
    pub status: u16,
    /// Wire encoding of the uplink: `identity`, `zstd`, `dcz2`.
    pub enc: &'static str,
    /// True when the server resolved the client's delta base.
    pub base_hit: bool,
    /// Plaintext request bytes.
    pub up_raw: u64,
    /// Request bytes actually received on the wire.
    pub up_wire: u64,
    /// Plaintext response bytes.
    pub down_raw: u64,
    /// Response body bytes actually sent on the wire.
    ///
    /// The sum of the `RESPONSE_CHUNK` **payload** lengths — the zstd stream
    /// when the head declared `Zstd`, the plaintext otherwise. Frame headers are
    /// excluded, so for an uncompressed response this equals `down_raw`.
    ///
    /// Set from the writer's own counter, not from `total`: the two differ by
    /// exactly the compression, and setting both from the plaintext total (as
    /// before `DOWNLINK_ZSTD` existed) hides the effect of the feature entirely.
    pub down_wire: u64,
    /// Total wall time from request start to response end.
    pub ms_total: u64,
    /// Time spent waiting for the upstream head.
    pub ms_upstream: u64,
    /// Transport label: `tcp` or `quic`.
    pub transport: &'static str,
    /// Failure text; empty on success.
    pub err: String,
    /// Whether this response was served from the idempotency region.
    ///
    /// The Go server has no such field: a replayed request is logged with the
    /// encoding of the request that produced it, so in `server-*.jsonl` a
    /// replay is indistinguishable from a fresh upstream call (its only trace
    /// is an implausibly small `ms_upstream`). Recording it explicitly is what
    /// makes the replay plugin's work countable at all.
    pub replay: bool,
    /// Why a stored entry was refused, when one was found and rejected.
    ///
    /// `None` for a normal request and for a replay hit. The request still
    /// goes to the upstream, so this is a diagnostic about the *cache*, not
    /// about the request's outcome.
    pub replay_reject: Option<&'static str>,
    /// Whether this record annotates the request path instead of reporting a
    /// request **outcome**.
    ///
    /// Set only by the resume path: a `RESUME` re-sends a stored prefix of a
    /// response this server already counted, so [`Stats::record`] must not
    /// charge it to `requests`/`ok`/`failed`, the `dcz2` counters or the byte
    /// totals a second time. It is still written to the JSONL log — that line
    /// is the only server-side evidence a resume happened.
    ///
    /// Deliberately a plain switch, unlike [`Self::replay_reject`]: that field
    /// carries a *reason* and its presence is itself the classification, while
    /// here there is nothing to say beyond "do not count this". It is named
    /// after what it denies rather than after the resume path so a future
    /// non-request record type sets the same bit instead of inventing another
    /// switch — each record type opting out separately, and one forgetting, is
    /// exactly how issues #13 and #14 both came to exist.
    pub not_a_request: bool,
    /// Plaintext response bytes that did not have to be produced upstream.
    ///
    /// Equal to `down_raw` on a replay hit, `0` otherwise. Its own column so a
    /// panel can total "bytes saved by replay" without inferring it from two
    /// other fields.
    pub replay_saved_bytes: u64,
}

impl RequestRecord {
    /// Whether this record belongs in the request-outcome counters.
    ///
    /// One predicate, one place to extend: a record type opts *out* by making
    /// this false, and a new record type that forgets to opt out is counted
    /// rather than silently dropped. Callers must never re-derive the rule
    /// with their own `||`.
    #[must_use]
    pub fn is_request_outcome(&self) -> bool {
        self.replay_reject.is_none() && !self.not_a_request
    }

    /// The failure bucket this record's status belongs to, or `None` on 2xx.
    ///
    /// Derived from [`Self::status`] rather than stored as a field: the status
    /// is already the single fact that decides ok-vs-failed, so it is also the
    /// single fact a bucket can be computed from. A stored cause could disagree
    /// with the status it claims to explain, and every construction site would
    /// have to fill it in.
    ///
    /// This answers *which* failure a non-2xx status is, not *whether* the
    /// record is an outcome: a `replay-reject` or `resume-replay` note carries
    /// `status: 0` and would be classified `Transport` here. [`Stats::record`]
    /// only calls this inside the [`Self::is_request_outcome`] guard, which is
    /// what keeps those notes out of the buckets (issues #13, #14).
    #[must_use]
    pub fn failure_cause(&self) -> Option<FailureCause> {
        match self.status {
            // No response at all — the upstream never sent a head.
            0 => Some(FailureCause::Transport),
            200..=299 => None,
            400..=499 => Some(FailureCause::Upstream4xx),
            500..=599 => Some(FailureCause::Upstream5xx),
            // 1xx, 3xx, or a code outside the HTTP ranges (an intermediary
            // that answers 6xx, a garbage head): failed, but attributable to
            // neither the upstream's rejection nor the transport.
            _ => Some(FailureCause::Other),
        }
    }
}

/// Why a request landed in [`Snapshot::failed`], in buckets an operator can act
/// on.
///
/// Four causes partition every failed request, so the buckets sum to
/// [`Snapshot::failed`] by construction: [`Stats::record`] increments the total
/// and the bucket in the same match arm.
///
/// The split the health card needs is **upstream errors vs local replay
/// decisions**. Local replay decisions do not appear here at all: a
/// `replay-reject` (issues #13) or `resume-replay` (issue #14) record is not a
/// request outcome, so it never reaches any bucket — the decisions are visible
/// under `replay.reject_reasons` instead. The four causes are therefore all
/// upstream-facing and any bucket moving is a signal about the upstream or the
/// transport, never about a plugin doing its job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
    /// The upstream answered 4xx.
    Upstream4xx,
    /// The upstream answered 5xx.
    Upstream5xx,
    /// No response at all: `status == 0` on a real request.
    Transport,
    /// Non-2xx that fits neither block above: 1xx, 3xx, or an out-of-range
    /// status.
    Other,
}

/// Append-only JSONL log plus running counters.
///
/// `None` for the paths disables the corresponding output, which is what the
/// tests use to keep them quiet.
#[derive(Debug)]
pub struct Stats {
    started: Instant,
    started_unix: u64,
    /// `None` when no log path was configured.
    log: Option<Mutex<File>>,
    counters: Counters,
    stats_path: Option<PathBuf>,
}

/// Process-wide monotonically growing totals.
///
/// Atomics rather than the log's mutex: a poller reading `snapshot()` must not
/// wait behind a request that is writing its log line.
#[derive(Debug, Default)]
struct Counters {
    requests: AtomicU64,
    ok: AtomicU64,
    failed: AtomicU64,
    delta_hits: AtomicU64,
    delta_misses: AtomicU64,
    up_raw: AtomicU64,
    up_wire: AtomicU64,
    down_raw: AtomicU64,
    down_wire: AtomicU64,
    // ---- replay plugin ----
    //
    // Three numbers answer the three questions an operator asks about a cache:
    // how often did it serve (hits), how often did it refuse something it found
    // (rejects), and how much did it save (bytes). "Miss" needs no counter of
    // its own: a request not served from the cache is the remainder
    // (`requests - hits`), and a reject is separately visible so a low hit
    // rate can be attributed. The reject decisions are deliberately absent
    // from `requests` (see [`Stats::record`]): they are not request outcomes.
    replay_hits: AtomicU64,
    replay_rejects: AtomicU64,
    replay_saved_bytes: AtomicU64,
    /// `RESUME`s served from a retained prefix.
    ///
    /// Not a request (see [`Stats::record`]): the response it re-sends was
    /// counted by the request that produced it. Go had no dedicated counter
    /// either, but its `encodings` histogram carried a `resume` key; this is
    /// the equivalent figure for a snapshot that publishes no histograms.
    resume_replays: AtomicU64,
    /// Rejections split by reason, so "why is the hit rate low" has an answer.
    replay_reject_incomplete: AtomicU64,
    replay_reject_non_2xx: AtomicU64,
    replay_reject_empty_body: AtomicU64,
    replay_reject_canceled: AtomicU64,
    replay_reject_upstream_error: AtomicU64,
    // ---- failure causes ----
    //
    // One atomic per bucket, summed to `failed` rather than derived from it:
    // the read side (`snapshot()`) must not guess, and a bucket that is only
    // computed at read time would be invisible to anything reading the
    // counters directly. Four extra atomics per request (one `fetch_add`), on
    // the same relaxed path the other counters already take — no lock, no map.
    //
    // Buckets rather than Go's per-status histogram: the health card asks
    // "upstream or local decision", which four classes answer; per-code counts
    // would need either a `Mutex<HashMap>` on the request path (a regression,
    // see the module-level locking note) or a fixed array whose size is a bet
    // on which codes ever occur. `server.jsonl` still carries every exact
    // status for anyone who needs the histogram, and DEPLOY.md §5 says so.
    failed_4xx: AtomicU64,
    failed_5xx: AtomicU64,
    failed_transport: AtomicU64,
    failed_other: AtomicU64,
}

impl Counters {
    /// The per-reason counter for a [`crate::ReplayReject::as_str`] name.
    fn reject_counter(&self, reason: &str) -> Option<&AtomicU64> {
        Some(match reason {
            "incomplete" => &self.replay_reject_incomplete,
            "non-2xx" => &self.replay_reject_non_2xx,
            "empty-body" => &self.replay_reject_empty_body,
            "canceled" => &self.replay_reject_canceled,
            "upstream-error" => &self.replay_reject_upstream_error,
            _ => return None,
        })
    }

    /// The counter that owns a failure bucket.
    ///
    /// Exhaustive by enum, not by string: a new [`FailureCause`] variant fails
    /// to compile here instead of silently missing from the breakdown.
    fn failure_counter(&self, cause: FailureCause) -> &AtomicU64 {
        match cause {
            FailureCause::Upstream4xx => &self.failed_4xx,
            FailureCause::Upstream5xx => &self.failed_5xx,
            FailureCause::Transport => &self.failed_transport,
            FailureCause::Other => &self.failed_other,
        }
    }
}

/// A point-in-time view of [`Counters`], for `server-stats.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Seconds since the server started.
    pub uptime_secs: u64,
    /// Total finished requests.
    ///
    /// A record is counted here only when
    /// [`RequestRecord::is_request_outcome`] says it reports one. Two records
    /// that do not: a `replay-reject` decision (the plugin's judgement about a
    /// stored entry, written before the request goes upstream — the request it
    /// refused has its own record) and a `resume-replay` (a `RESUME` re-sending
    /// bytes this server already counted). Replay hits, by contrast, *are*
    /// requests — a client asked and got a complete response.
    pub requests: u64,
    /// Requests whose upstream status was 2xx.
    pub ok: u64,
    /// Requests whose status was anything else, including transport failures
    /// (`status: 0`).
    ///
    /// Both non-outcome record types also carry `status: 0` but are notes, not
    /// outcomes, so they never land here: counting them would present normal
    /// operation (a plugin rejecting an entry, a client resuming) as upstream
    /// instability.
    ///
    /// Equal to `failed_4xx + failed_5xx + failed_transport + failed_other` by
    /// construction: both are moved in the same match arm of [`Stats::record`].
    pub failed: u64,
    /// Failures where the upstream answered 4xx.
    pub failed_4xx: u64,
    /// Failures where the upstream answered 5xx.
    pub failed_5xx: u64,
    /// Failures where the upstream never sent a head (`status: 0` on a real
    /// request).
    ///
    /// The one bucket a `replay-reject` or `resume-replay` record would hit if
    /// it were not filtered: both carry `status: 0`. They are filtered by
    /// [`RequestRecord::is_request_outcome`], so a plugin decision can never
    /// masquerade as upstream instability here (issues #13, #14).
    pub failed_transport: u64,
    /// Failures that are neither 4xx/5xx nor a transport failure: 1xx, 3xx, or
    /// a status outside the HTTP ranges.
    pub failed_other: u64,
    /// Requests whose delta base resolved.
    pub delta_hits: u64,
    /// Requests that had to be answered with `DELTA_MISS`.
    pub delta_misses: u64,
    /// Plaintext uplink bytes.
    pub up_raw: u64,
    /// Uplink bytes on the wire.
    pub up_wire: u64,
    /// Plaintext downlink bytes.
    pub down_raw: u64,
    /// Downlink bytes on the wire.
    pub down_wire: u64,
    /// Responses served from the idempotency region instead of the upstream.
    ///
    /// The replay plugin's headline. A hit means the upstream was **not**
    /// contacted: the stored response was judged correct and written out
    /// as-is.
    pub replay_hits: u64,
    /// Stored entries that were found but judged unreplayable.
    ///
    /// Not a failure of the request (it went to the upstream normally), but
    /// the counter to watch: a high figure means the cache is holding garbage
    /// — typically upstream errors being stored and then refused.
    pub replay_rejects: u64,
    /// Plaintext response bytes produced by an upstream call that a replay
    /// would have avoided.
    pub replay_saved_bytes: u64,
    /// `replay_rejects` split by [`crate::ReplayReject::as_str`], so a low hit
    /// rate can be attributed rather than guessed at.
    pub replay_reject_incomplete: u64,
    /// Rejections whose status was outside `200..300` (includes `0`).
    pub replay_reject_non_2xx: u64,
    /// Rejections because the stored body was empty.
    pub replay_reject_empty_body: u64,
    /// Rejections because the client cancelled the exchange.
    pub replay_reject_canceled: u64,
    /// Rejections because the upstream ended in error.
    pub replay_reject_upstream_error: u64,
    /// `RESUME`s answered from a retained response's stored prefix.
    ///
    /// Not a request and therefore not part of `requests`: the bytes it
    /// re-sent were counted once by the request that produced the response.
    /// It is the Rust equivalent of Go's `encodings["resume"]`, which this
    /// snapshot has no histogram to carry.
    ///
    /// Its own counter rather than only a log line: a resume leaves a
    /// `server.jsonl` line, and that is the evidence one happened, but without
    /// a scalar an operator polling `server-stats.json` sees a client
    /// recovering from a disconnect as nothing at all.
    pub resume_replays: u64,
}

impl Stats {
    /// Opens `log_path` for appending and records the start time.
    ///
    /// # Errors
    ///
    /// Returns the IO error when the log file cannot be created or opened.
    pub fn open(log_path: Option<&Path>, stats_path: Option<PathBuf>) -> std::io::Result<Self> {
        let log = match log_path {
            Some(path) => Some(Mutex::new(
                OpenOptions::new().create(true).append(true).open(path)?,
            )),
            None => None,
        };
        Ok(Self {
            started: Instant::now(),
            started_unix: unix_secs(),
            log,
            counters: Counters::default(),
            stats_path,
        })
    }

    /// A stats sink that writes nothing (tests).
    #[must_use]
    pub fn null() -> Self {
        Self {
            started: Instant::now(),
            started_unix: unix_secs(),
            log: None,
            counters: Counters::default(),
            stats_path: None,
        }
    }

    /// Records one finished request, one replay-reject decision, or one
    /// resume-replay.
    ///
    /// A record for which [`RequestRecord::is_request_outcome`] is false
    /// (`replay_reject` set, or `not_a_request` set) only moves the counters
    /// that describe *its own* kind of event: the `replay.*` counters for a
    /// reject, `resume_replays` for a resume. It never moves
    /// `requests`/`ok`/`failed`, never one of the `failed_*` buckets, and never
    /// the byte totals. Every record is still written to the JSONL log.
    ///
    /// The JSON line is formatted before the lock is taken, so the critical
    /// section is one `write_all` on an open file.
    pub fn record(&self, record: &RequestRecord) {
        // A record is either a request **outcome** or a note about the request
        // path. Two kinds of note exist today and both are emitted with
        // `status: 0`:
        //
        // * a `replay-reject` decision — the plugin found a stored entry,
        //   judged it unreplayable, stepped aside, and the request went to the
        //   upstream (its own record is on the very next log line);
        // * a `resume-replay` — a `RESUME` re-sent a stored prefix of a
        //   response this server already counted.
        //
        // Charging either one to `requests` would count the same request
        // twice; charging it to `failed` would present normal operation as
        // upstream instability. So the whole outcome block is gated on the one
        // predicate, and a future note type opts out by extending that
        // predicate — not by adding another `||` here. The byte totals are
        // skipped with it: they are zero for these records today, and the skip
        // states the intent instead of relying on that staying true.
        if record.is_request_outcome() {
            // Counters first: they are what `snapshot()` serves, and they must
            // be visible even when no log file is configured.
            self.counters.requests.fetch_add(1, Ordering::Relaxed);
            match record.failure_cause() {
                None => {
                    self.counters.ok.fetch_add(1, Ordering::Relaxed);
                }
                Some(cause) => {
                    // Total and bucket in the same arm, so
                    // `failed == sum(buckets)` cannot drift: there is no
                    // branch that increments one without the other. The
                    // bucket is derived from `status` (see
                    // `failure_cause`) and this whole block runs only for a
                    // real outcome, which is what keeps a `status: 0`
                    // replay decision out of `failed_transport`.
                    self.counters.failed.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .failure_counter(cause)
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            if record.enc == "dcz2" {
                if record.base_hit {
                    self.counters.delta_hits.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.delta_misses.fetch_add(1, Ordering::Relaxed);
                }
            }
            self.counters
                .up_raw
                .fetch_add(record.up_raw, Ordering::Relaxed);
            self.counters
                .up_wire
                .fetch_add(record.up_wire, Ordering::Relaxed);
            self.counters
                .down_raw
                .fetch_add(record.down_raw, Ordering::Relaxed);
            self.counters
                .down_wire
                .fetch_add(record.down_wire, Ordering::Relaxed);
        }

        // A resume is a replay of bytes already counted, so it is not a
        // request. It gets its own scalar because Go exposed the number in
        // `encodings["resume"]` and this snapshot has no encoding histogram:
        // without it the only server-side trace would be the JSONL line.
        //
        // Keyed on `enc`, like `delta_hits` below — this counter asks *which
        // kind of note* this is, while `is_request_outcome` asks whether it is
        // a note at all. Do not fold the two: a second non-request record type
        // would then inflate `resume_replays`.
        if record.enc == "resume-replay" {
            self.counters.resume_replays.fetch_add(1, Ordering::Relaxed);
        }

        // Replay plugin. A hit and a rejection are mutually exclusive: a hit
        // never consults the criteria (it was judged before the response was
        // written), a rejection always ends in an upstream call.
        if record.replay {
            self.counters.replay_hits.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(reason) = record.replay_reject {
            self.counters.replay_rejects.fetch_add(1, Ordering::Relaxed);
            // Unknown reason strings land in the total only: a new variant
            // added without updating this map would otherwise vanish from the
            // breakdown instead of showing up as an outlier.
            if let Some(counter) = self.counters.reject_counter(reason) {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.counters
            .replay_saved_bytes
            .fetch_add(record.replay_saved_bytes, Ordering::Relaxed);

        self.write_log(record);
    }

    /// Appends the JSONL line, when a log is configured.
    ///
    /// Split out of [`Self::record`] so the counter section stays readable and
    /// so the `unknown reject reason` arm above can share one code path.
    fn write_log(&self, record: &RequestRecord) {
        let Some(log) = self.log.as_ref() else {
            return;
        };
        let line = format_line(record);
        if let Ok(mut file) = log.lock() {
            // A failed append must not fail the request: the response has
            // already been sent. Losing one log line is acceptable; panicking
            // or aborting here is not.
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// Current counters.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            uptime_secs: self.started.elapsed().as_secs(),
            requests: self.counters.requests.load(Ordering::Relaxed),
            ok: self.counters.ok.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            failed_4xx: self.counters.failed_4xx.load(Ordering::Relaxed),
            failed_5xx: self.counters.failed_5xx.load(Ordering::Relaxed),
            failed_transport: self.counters.failed_transport.load(Ordering::Relaxed),
            failed_other: self.counters.failed_other.load(Ordering::Relaxed),
            delta_hits: self.counters.delta_hits.load(Ordering::Relaxed),
            delta_misses: self.counters.delta_misses.load(Ordering::Relaxed),
            up_raw: self.counters.up_raw.load(Ordering::Relaxed),
            up_wire: self.counters.up_wire.load(Ordering::Relaxed),
            down_raw: self.counters.down_raw.load(Ordering::Relaxed),
            down_wire: self.counters.down_wire.load(Ordering::Relaxed),
            replay_hits: self.counters.replay_hits.load(Ordering::Relaxed),
            replay_rejects: self.counters.replay_rejects.load(Ordering::Relaxed),
            replay_saved_bytes: self.counters.replay_saved_bytes.load(Ordering::Relaxed),
            replay_reject_incomplete: self
                .counters
                .replay_reject_incomplete
                .load(Ordering::Relaxed),
            replay_reject_non_2xx: self.counters.replay_reject_non_2xx.load(Ordering::Relaxed),
            replay_reject_empty_body: self
                .counters
                .replay_reject_empty_body
                .load(Ordering::Relaxed),
            replay_reject_canceled: self.counters.replay_reject_canceled.load(Ordering::Relaxed),
            replay_reject_upstream_error: self
                .counters
                .replay_reject_upstream_error
                .load(Ordering::Relaxed),
            resume_replays: self.counters.resume_replays.load(Ordering::Relaxed),
        }
    }

    /// Rewrites the stats file with a fresh snapshot.
    ///
    /// Called periodically, not per request: rewriting a small file on every
    /// request would be one extra `open`+`rename` per request, which is exactly
    /// the kind of IO the request path must not do.
    ///
    /// # Errors
    ///
    /// Returns the IO error when the file cannot be written.
    pub fn flush_stats(&self) -> std::io::Result<()> {
        let Some(path) = self.stats_path.as_ref() else {
            return Ok(());
        };
        let snapshot = self.snapshot();
        let body = format_snapshot(&snapshot, self.started_unix);
        // Write through a temp file so a reader never sees a half-written
        // snapshot.
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, body)?;
        std::fs::rename(&temp, path)?;
        Ok(())
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// ISO-8601 UTC timestamp with millisecond precision, matching the Go log.
fn timestamp_ms() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();

    // Convert to a civil UTC date without pulling in a date library: the Go
    // log's `t` field is only ever read by humans and `jq`, and `@epoch`
    // arithmetic in `jq` works on this format too.
    let days = secs / 86_400;
    let time_secs = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time_secs / 3600,
        (time_secs % 3600) / 60,
        time_secs % 60
    )
}

/// Howard Hinnant's `civil_from_days`, valid for the whole proleptic calendar.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Escapes a string for JSON.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One JSONL line. Keys match the Go server's log exactly.
fn format_line(record: &RequestRecord) -> String {
    let mut line = String::with_capacity(320);
    line.push('{');
    line.push_str("\"t\":");
    line.push_str(&json_string(&timestamp_ms()));
    line.push_str(",\"method\":");
    line.push_str(&json_string(&record.method));
    line.push_str(",\"path\":");
    line.push_str(&json_string(&record.path));
    line.push_str(&format!(",\"status\":{}", record.status));
    line.push_str(",\"enc\":");
    line.push_str(&json_string(record.enc));
    line.push_str(&format!(",\"base_hit\":{}", record.base_hit));
    line.push_str(&format!(",\"up_raw\":{}", record.up_raw));
    line.push_str(&format!(",\"up_wire\":{}", record.up_wire));
    line.push_str(&format!(",\"down_raw\":{}", record.down_raw));
    line.push_str(&format!(",\"down_wire\":{}", record.down_wire));
    line.push_str(&format!(",\"ms_total\":{}", record.ms_total));
    line.push_str(&format!(",\"ms_upstream\":{}", record.ms_upstream));
    line.push_str(",\"transport\":");
    line.push_str(&json_string(record.transport));
    // Replay fields are emitted only when they mean something, so an
    // unmodified deployment's log lines stay byte-identical to the previous
    // format (`jq` filters and existing dashboards keep working).
    if record.replay {
        line.push_str(",\"replay\":true");
    }
    if let Some(reason) = record.replay_reject {
        line.push_str(",\"replay_reject\":");
        line.push_str(&json_string(reason));
    }
    if record.replay_saved_bytes > 0 {
        line.push_str(&format!(
            ",\"replay_saved_bytes\":{}",
            record.replay_saved_bytes
        ));
    }
    if !record.err.is_empty() {
        line.push_str(",\"err\":");
        line.push_str(&json_string(&record.err));
    }
    line.push_str("}\n");
    line
}

/// The `server-stats.json` body, mirroring the Go server's shape.
///
/// Field order is fixed and append-only in spirit: a new field goes next to
/// the figure it explains (the failure buckets sit right after `failed`), never
/// reordered, so two probes of the same running server diff cleanly and an
/// existing `jq` path keeps resolving.
fn format_snapshot(snapshot: &Snapshot, started_unix: u64) -> String {
    let mut body = String::with_capacity(560);
    body.push_str("{\n");
    body.push_str(&format!("  \"started_unix\": {started_unix},\n"));
    body.push_str(&format!("  \"uptime_secs\": {},\n", snapshot.uptime_secs));
    body.push_str(&format!("  \"requests\": {},\n", snapshot.requests));
    body.push_str(&format!("  \"ok\": {},\n", snapshot.ok));
    body.push_str(&format!("  \"failed\": {},\n", snapshot.failed));
    // The failure breakdown, adjacent to the total it partitions. Four causes
    // that always sum to `failed` (see `FailureCause`), so the health card can
    // separate "the upstream is failing" from "the transport is failing"
    // without a second query. A reject decision never lands in any of them —
    // it is not a request outcome (issues #13, #14).
    body.push_str(&format!("  \"failed_4xx\": {},\n", snapshot.failed_4xx));
    body.push_str(&format!("  \"failed_5xx\": {},\n", snapshot.failed_5xx));
    body.push_str(&format!(
        "  \"failed_transport\": {},\n",
        snapshot.failed_transport
    ));
    body.push_str(&format!("  \"failed_other\": {},\n", snapshot.failed_other));
    body.push_str(&format!("  \"delta_hits\": {},\n", snapshot.delta_hits));
    body.push_str(&format!("  \"delta_misses\": {},\n", snapshot.delta_misses));
    body.push_str(&format!("  \"up_raw\": {},\n", snapshot.up_raw));
    body.push_str(&format!("  \"up_wire\": {},\n", snapshot.up_wire));
    body.push_str(&format!("  \"down_raw\": {},\n", snapshot.down_raw));
    body.push_str(&format!("  \"down_wire\": {},\n", snapshot.down_wire));
    // Not inside the `replay` block: a resume is retention, not the replay
    // plugin. Flat like `delta_hits`, which is the other transport-side
    // mechanism's counter.
    body.push_str(&format!(
        "  \"resume_replays\": {},\n",
        snapshot.resume_replays
    ));
    // The replay plugin's block. Nested rather than flat so a reader can take
    // the whole plugin's state in one `jq` step, and so a future second plugin
    // does not have to invent a naming convention.
    body.push_str("  \"replay\": {\n");
    body.push_str(&format!("    \"hits\": {},\n", snapshot.replay_hits));
    body.push_str(&format!("    \"rejects\": {},\n", snapshot.replay_rejects));
    body.push_str(&format!(
        "    \"saved_bytes\": {},\n",
        snapshot.replay_saved_bytes
    ));
    body.push_str("    \"reject_reasons\": {\n");
    body.push_str(&format!(
        "      \"incomplete\": {},\n",
        snapshot.replay_reject_incomplete
    ));
    body.push_str(&format!(
        "      \"non_2xx\": {},\n",
        snapshot.replay_reject_non_2xx
    ));
    body.push_str(&format!(
        "      \"empty_body\": {},\n",
        snapshot.replay_reject_empty_body
    ));
    body.push_str(&format!(
        "      \"canceled\": {},\n",
        snapshot.replay_reject_canceled
    ));
    body.push_str(&format!(
        "      \"upstream_error\": {}\n",
        snapshot.replay_reject_upstream_error
    ));
    body.push_str("    }\n");
    body.push_str("  }\n");
    body.push_str("}\n");
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(status: u16, enc: &'static str, base_hit: bool) -> RequestRecord {
        RequestRecord {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            status,
            enc,
            base_hit,
            up_raw: 100,
            up_wire: 40,
            down_raw: 200,
            down_wire: 200,
            ms_total: 5,
            ms_upstream: 4,
            transport: "tcp",
            err: String::new(),
            replay: false,
            replay_reject: None,
            not_a_request: false,
            replay_saved_bytes: 0,
        }
    }

    #[test]
    fn replay_counters_separate_hits_from_rejects() {
        let stats = Stats::null();
        let mut hit = record(200, "identity", false);
        hit.replay = true;
        hit.replay_saved_bytes = 4096;
        stats.record(&hit);

        // A reject is emitted as `status: 0` / `enc: "replay-reject"`, which is
        // exactly the shape that used to land in `failed`.
        let mut rejected = record(0, "replay-reject", false);
        rejected.replay_reject = Some("non-2xx");
        stats.record(&rejected);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.replay_hits, 1);
        assert_eq!(snapshot.replay_rejects, 1);
        assert_eq!(snapshot.replay_saved_bytes, 4096);
        assert_eq!(snapshot.replay_reject_non_2xx, 1);
        // A hit is a request — the client asked and got a complete response —
        // so `requests` includes it. A rejection is not: it is the plugin's
        // decision about a stored entry, and the request it refused logs its
        // own record afterwards. The old assertion here said
        // `hits + rejects == requests`; that held only while decisions were
        // counted as requests, which is what charged them to `failed` and
        // overstated `requests` (issue #13). The real invariant is pinned
        // directly by the total: `0` would mean the hit was dropped, `2` that
        // the reject was counted.
        assert_eq!(
            snapshot.requests, 1,
            "one hit plus one reject decision must yield one request: a hit \
             is a request, a reject decision is not"
        );
    }

    #[test]
    fn a_reject_decision_moves_nothing_but_the_replay_counters() {
        // The whole point of the fix: `status: 0` on a decision record must
        // not read as a transport failure. A genuine transport failure still
        // must — `counters_split_ok_and_failed_on_status` pins that side.
        let stats = Stats::null();
        let mut rejected = record(0, "replay-reject", false);
        rejected.replay_reject = Some("incomplete");
        // Deliberately non-zero bytes: the skip must not depend on these
        // being zero today.
        rejected.up_raw = 100;
        rejected.up_wire = 40;
        rejected.down_raw = 200;
        rejected.down_wire = 200;
        stats.record(&rejected);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 0, "a decision is not a request");
        assert_eq!(snapshot.ok, 0);
        assert_eq!(snapshot.failed, 0, "a decision is not a failure");
        // Not a failure means not in any bucket either: the decision carries
        // `status: 0`, the shape of a transport failure.
        assert_eq!(snapshot.failed_4xx, 0);
        assert_eq!(snapshot.failed_5xx, 0);
        assert_eq!(snapshot.failed_transport, 0);
        assert_eq!(snapshot.failed_other, 0);
        assert_eq!(snapshot.replay_hits, 0);
        assert_eq!(snapshot.replay_rejects, 1);
        assert_eq!(snapshot.replay_reject_incomplete, 1);
        assert_eq!(snapshot.up_raw, 0, "a decision carries no traffic");
        assert_eq!(snapshot.up_wire, 0);
        assert_eq!(snapshot.down_raw, 0);
        assert_eq!(snapshot.down_wire, 0);
    }

    #[test]
    fn a_transport_failure_with_no_status_still_counts_as_failed() {
        // The other direction of the same discrimination: `status: 0` on a
        // real request means the upstream never answered, which is exactly
        // what `failed` is for.
        let stats = Stats::null();
        let mut failed = record(0, "identity", false);
        failed.err = "upstream reset".to_owned();
        stats.record(&failed);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 1);
        assert_eq!(snapshot.ok, 0);
        assert_eq!(snapshot.failed, 1);
        assert_eq!(
            snapshot.failed_transport, 1,
            "a real request with no head is a transport failure, and the \
             breakdown must say so rather than only moving the total"
        );
        assert_eq!(snapshot.up_raw, 100, "a real request still moves the bytes");
    }

    #[test]
    fn a_4xx_failure_lands_in_failed_4xx() {
        let stats = Stats::null();
        stats.record(&record(404, "identity", false));
        stats.record(&record(401, "identity", false));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.failed, 2);
        assert_eq!(snapshot.failed_4xx, 2, "the upstream answered 4xx");
        assert_eq!(snapshot.failed_5xx, 0);
        assert_eq!(snapshot.failed_transport, 0);
        assert_eq!(snapshot.failed_other, 0);
    }

    #[test]
    fn a_5xx_failure_lands_in_failed_5xx() {
        let stats = Stats::null();
        stats.record(&record(500, "identity", false));
        stats.record(&record(504, "identity", false));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.failed, 2);
        assert_eq!(snapshot.failed_5xx, 2, "the upstream answered 5xx");
        assert_eq!(snapshot.failed_4xx, 0);
        assert_eq!(snapshot.failed_transport, 0);
        assert_eq!(snapshot.failed_other, 0);
    }

    #[test]
    fn a_odd_status_lands_in_failed_other() {
        // 1xx, 3xx and out-of-range codes are failures but attributable to
        // neither upstream block nor the transport — 302 is a redirect nobody
        // followed, 600 is a head no HTTP client would produce. Without the
        // bucket the invariant would break on them. 204 rides along as the
        // proof that the ok range is the whole 200..300 block, not just 200.
        let stats = Stats::null();
        for status in [100, 204, 302, 600] {
            stats.record(&record(status, "identity", false));
        }
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.failed, 3, "204 is ok, the other three fail");
        assert_eq!(snapshot.ok, 1);
        assert_eq!(snapshot.failed_other, 3);
        assert_eq!(snapshot.failed_4xx, 0);
        assert_eq!(snapshot.failed_5xx, 0);
        assert_eq!(snapshot.failed_transport, 0);
    }

    #[test]
    fn the_failure_buckets_partition_failed_exactly() {
        // The invariant the health card depends on, exercised across every
        // boundary of the classification (not just one status per bucket).
        let stats = Stats::null();
        for status in [200, 204, 301, 400, 401, 404, 429, 500, 502, 504, 0, 600] {
            stats.record(&record(status, "identity", false));
        }
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 12);
        assert_eq!(snapshot.ok, 2, "200 and 204 are the only 2xx");
        assert_eq!(snapshot.failed, 10);
        assert_eq!(
            snapshot.failed_4xx
                + snapshot.failed_5xx
                + snapshot.failed_transport
                + snapshot.failed_other,
            snapshot.failed,
            "the four buckets must be a partition of `failed`, not an overlay: \
             {snapshot:?}"
        );
        // And the individual counts, so a bucket quietly swallowing another's
        // records shows up here rather than only in the sum.
        assert_eq!(snapshot.failed_4xx, 4, "400, 401, 404, 429");
        assert_eq!(snapshot.failed_5xx, 3, "500, 502, 504");
        assert_eq!(snapshot.failed_transport, 1, "the status-0 record");
        assert_eq!(snapshot.failed_other, 2, "301 and 600");
    }

    #[test]
    fn a_failure_bucket_is_not_moved_by_a_reject_or_a_resume() {
        // Issues #13 and #14 in one place: both non-outcome record types carry
        // `status: 0`, which `RequestRecord::failure_cause` would happily
        // classify as `Transport`. Only `is_request_outcome` keeps them out, so
        // this asserts the buckets stay at zero while the right counters move.
        let stats = Stats::null();
        let mut rejected = record(0, "replay-reject", false);
        rejected.replay_reject = Some("non-2xx");
        stats.record(&rejected);

        let mut resumed = resume_record();
        // Non-zero bytes on purpose, as in the #14 test: nothing here may
        // depend on the resume path's zeroes.
        resumed.up_raw = 300;
        stats.record(&resumed);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.failed, 0, "neither record is a request outcome");
        assert_eq!(snapshot.failed_4xx, 0);
        assert_eq!(snapshot.failed_5xx, 0);
        assert_eq!(
            snapshot.failed_transport, 0,
            "a status-0 decision record is not a transport failure — that is \
             exactly what issues #13 and #14 fixed"
        );
        assert_eq!(snapshot.failed_other, 0);
        // The events are still visible, just not as failures.
        assert_eq!(snapshot.replay_rejects, 1);
        assert_eq!(snapshot.resume_replays, 1);
    }

    #[test]
    fn the_failure_cause_is_derived_from_status_alone() {
        // `failure_cause` is a pure function of `status`; it does not look at
        // `replay_reject`/`not_a_request`. The guard lives in `record()`. This
        // pins the separation so a future refactor cannot move the guard into
        // the classification and lose the "is this an outcome?" question.
        assert_eq!(
            record(0, "identity", false).failure_cause(),
            Some(FailureCause::Transport)
        );
        assert_eq!(
            record(400, "identity", false).failure_cause(),
            Some(FailureCause::Upstream4xx)
        );
        assert_eq!(
            record(500, "identity", false).failure_cause(),
            Some(FailureCause::Upstream5xx)
        );
        assert_eq!(
            record(302, "identity", false).failure_cause(),
            Some(FailureCause::Other)
        );
        assert_eq!(
            record(600, "identity", false).failure_cause(),
            Some(FailureCause::Other)
        );
        assert_eq!(record(200, "identity", false).failure_cause(), None);
        assert_eq!(record(299, "identity", false).failure_cause(), None);
        // A reject record still *classifies* as transport — the predicate, not
        // the classification, is what excludes it.
        let mut rejected = record(0, "replay-reject", false);
        rejected.replay_reject = Some("incomplete");
        assert_eq!(rejected.failure_cause(), Some(FailureCause::Transport));
        assert!(!rejected.is_request_outcome());
    }

    /// The resume record exactly as `session.rs` builds it.
    fn resume_record() -> RequestRecord {
        RequestRecord {
            method: "RESUME".to_owned(),
            path: String::new(),
            status: 0,
            enc: "resume-replay",
            base_hit: false,
            up_raw: 0,
            up_wire: 0,
            down_raw: 0,
            down_wire: 0,
            ms_total: 0,
            ms_upstream: 0,
            transport: "tcp",
            err: String::new(),
            replay: false,
            replay_reject: None,
            not_a_request: true,
            replay_saved_bytes: 0,
        }
    }

    #[test]
    fn a_resume_replay_moves_only_the_resume_counter() {
        // Issue #14: the resume record is emitted with `status: 0`, so it used
        // to land in the `else` branch and charge `failed`. It re-sends bytes
        // this server already counted, so it is not a request outcome at all.
        let stats = Stats::null();
        let mut resumed = resume_record();
        // Non-zero bytes on purpose: the skip must not depend on the resume
        // path happening to pass zeroes today.
        resumed.up_raw = 300;
        resumed.up_wire = 150;
        resumed.down_raw = 4096;
        resumed.down_wire = 4096;
        stats.record(&resumed);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 0, "a resume is not a request");
        assert_eq!(snapshot.ok, 0);
        assert_eq!(snapshot.failed, 0, "a resume is not a failure");
        // Nor any cause of failure: it carries `status: 0`, which is the
        // transport bucket's shape.
        assert_eq!(snapshot.failed_4xx, 0);
        assert_eq!(snapshot.failed_5xx, 0);
        assert_eq!(snapshot.failed_transport, 0);
        assert_eq!(snapshot.failed_other, 0);
        assert_eq!(snapshot.resume_replays, 1);
        assert_eq!(snapshot.up_raw, 0, "the bytes were counted already");
        assert_eq!(snapshot.up_wire, 0);
        assert_eq!(snapshot.down_raw, 0);
        assert_eq!(snapshot.down_wire, 0);
        // Not a reject either: `replay` is about the idempotency plugin, and a
        // resume is RETENTION. If this ever becomes 1, the two mechanisms have
        // been conflated.
        assert_eq!(snapshot.replay_hits, 0);
        assert_eq!(snapshot.replay_rejects, 0);
        assert_eq!(snapshot.replay_saved_bytes, 0);
        // `enc: "resume-replay"` must not move the delta counters either.
        assert_eq!(snapshot.delta_hits, 0);
        assert_eq!(snapshot.delta_misses, 0);
    }

    #[test]
    fn a_resume_replay_still_writes_its_log_line() {
        // The counters must not move, but the JSONL line must: it is the only
        // server-side evidence that a resume happened. `record()` formats
        // before taking the lock and writes outside the outcome block, so this
        // pins that the skip did not become a drop.
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("server.jsonl");
        let stats = Stats::open(Some(&path), None).expect("open");
        stats.record(&resume_record());
        let body = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 1, "the resume must leave one line: {body}");
        assert!(
            lines[0].contains("\"enc\":\"resume-replay\""),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("\"method\":\"RESUME\""), "{}", lines[0]);
        assert_eq!(stats.snapshot().requests, 0);
        assert_eq!(stats.snapshot().resume_replays, 1);
    }

    #[test]
    fn a_genuine_request_still_counts_exactly_as_before() {
        // The reverse direction: the new flag defaults to false at every real
        // construction site, so a 2xx request must behave identically to the
        // build before the field existed. A resume alongside it must not
        // perturb any of it.
        let stats = Stats::null();
        stats.record(&record(200, "dcz2", true));
        stats.record(&resume_record());
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 1);
        assert_eq!(snapshot.ok, 1);
        assert_eq!(snapshot.failed, 0);
        assert_eq!(snapshot.delta_hits, 1);
        assert_eq!(snapshot.delta_misses, 0);
        assert_eq!(snapshot.up_raw, 100);
        assert_eq!(snapshot.up_wire, 40);
        assert_eq!(snapshot.down_raw, 200);
        assert_eq!(snapshot.down_wire, 200);
        assert_eq!(snapshot.resume_replays, 1);
    }

    #[test]
    fn the_outcome_predicate_names_both_non_request_records() {
        // The audit in one assertion: a plain request is an outcome; a reject
        // decision and a resume are not. A third record type added later has
        // to extend the predicate, and this test is where that shows up.
        assert!(record(200, "identity", false).is_request_outcome());
        assert!(
            !{
                let mut rejected = record(0, "replay-reject", false);
                rejected.replay_reject = Some("non-2xx");
                rejected
            }
            .is_request_outcome()
        );
        assert!(!resume_record().is_request_outcome());
        // Both flags set is still `false`: the predicate is the union, so no
        // record can opt back in by carrying the other kind of note.
        assert!(
            !RequestRecord {
                replay_reject: Some("incomplete"),
                ..resume_record()
            }
            .is_request_outcome()
        );
    }

    #[test]
    fn an_unknown_reject_reason_still_counts_in_the_total() {
        // Guards the failure mode where a new `ReplayReject` variant is added
        // without extending `Counters::reject_counter`: the breakdown would
        // silently lose it. The total must still move.
        let stats = Stats::null();
        let mut rejected = record(200, "identity", false);
        rejected.replay_reject = Some("some-future-reason");
        stats.record(&rejected);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.replay_rejects, 1);
        let breakdown = snapshot.replay_reject_incomplete
            + snapshot.replay_reject_non_2xx
            + snapshot.replay_reject_empty_body
            + snapshot.replay_reject_canceled
            + snapshot.replay_reject_upstream_error;
        assert_eq!(breakdown, 0, "an unknown reason must not be attributed");
    }

    #[test]
    fn every_known_reject_reason_has_its_own_counter() {
        // Parity check against `ReplayReject::as_str`: if a variant is renamed
        // and `reject_counter` is not, this fails instead of the counter
        // quietly staying at zero.
        use crate::ReplayReject;
        let stats = Stats::null();
        for reason in [
            ReplayReject::Incomplete,
            ReplayReject::NonSuccess(500),
            ReplayReject::EmptyBody,
            ReplayReject::Canceled,
            ReplayReject::UpstreamError,
        ] {
            let mut rejected = record(200, "identity", false);
            rejected.replay_reject = Some(reason.as_str());
            stats.record(&rejected);
        }
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.replay_rejects, 5);
        assert_eq!(
            snapshot.replay_reject_incomplete
                + snapshot.replay_reject_non_2xx
                + snapshot.replay_reject_empty_body
                + snapshot.replay_reject_canceled
                + snapshot.replay_reject_upstream_error,
            5,
            "every reason must be attributed to a counter"
        );
    }

    #[test]
    fn counters_split_ok_and_failed_on_status() {
        let stats = Stats::null();
        stats.record(&record(200, "identity", false));
        stats.record(&record(404, "identity", false));
        stats.record(&record(0, "identity", false));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.requests, 3);
        assert_eq!(snapshot.ok, 1, "only 2xx counts as ok");
        assert_eq!(snapshot.failed, 2, "4xx and a transport failure are failed");
        // The same three records seen through the breakdown: the 404 is an
        // upstream refusal, the 0 is no head at all. Same numbers, now
        // attributable.
        assert_eq!(snapshot.failed_4xx, 1);
        assert_eq!(snapshot.failed_transport, 1);
        assert_eq!(snapshot.failed_5xx, 0);
        assert_eq!(snapshot.failed_other, 0);
    }

    #[test]
    fn delta_hits_and_misses_only_count_dcz2() {
        let stats = Stats::null();
        stats.record(&record(200, "dcz2", true));
        stats.record(&record(200, "dcz2", false));
        // An identity request is neither a hit nor a miss, even though
        // `base_hit` is false.
        stats.record(&record(200, "identity", false));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.delta_hits, 1);
        assert_eq!(snapshot.delta_misses, 1);
    }

    #[test]
    fn byte_totals_accumulate() {
        let stats = Stats::null();
        stats.record(&record(200, "dcz2", true));
        stats.record(&record(200, "dcz2", true));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.up_raw, 200);
        assert_eq!(snapshot.up_wire, 80);
        assert_eq!(snapshot.down_raw, 400);
        assert_eq!(snapshot.down_wire, 400);
    }

    #[test]
    fn the_log_line_uses_the_go_field_names() {
        // The keys are the contract: every analysis script in the migration
        // notes reads `t`/`enc`/`ms_total`, not `ts`/`encoding`/`duration`.
        let line = format_line(&record(200, "dcz2", true));
        for key in [
            "\"t\":",
            "\"method\":",
            "\"path\":",
            "\"status\":",
            "\"enc\":",
            "\"base_hit\":",
            "\"up_raw\":",
            "\"up_wire\":",
            "\"down_raw\":",
            "\"down_wire\":",
            "\"ms_total\":",
            "\"ms_upstream\":",
            "\"transport\":",
        ] {
            assert!(line.contains(key), "missing {key} in {line}");
        }
        assert!(!line.contains("\"err\""), "no err field on success");
        assert!(line.ends_with("}\n"), "each record is one terminated line");
    }

    #[test]
    fn an_error_record_carries_err() {
        let mut rec = record(0, "identity", false);
        rec.err = "upstream reset".to_owned();
        let line = format_line(&rec);
        assert!(line.contains("\"err\":\"upstream reset\""), "{line}");
    }

    #[test]
    fn a_log_file_gets_one_line_per_record() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("server.jsonl");
        let stats = Stats::open(Some(&path), None).expect("open");
        stats.record(&record(200, "dcz2", true));
        stats.record(&record(500, "identity", false));
        let body = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "one line per record: {body}");
        assert!(lines[1].contains("\"status\":500"), "{}", lines[1]);
    }

    #[test]
    fn stats_file_is_written_atomically() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("server-stats.json");
        let stats = Stats::open(None, Some(path.clone())).expect("open");
        stats.record(&record(200, "dcz2", true));
        stats.flush_stats().expect("flush");
        let body = std::fs::read_to_string(&path).expect("read");
        assert!(body.contains("\"requests\": 1"), "{body}");
        // The resume counter is published flat, beside `delta_hits`, not
        // inside the plugin's `replay` block: it is retention, not replay.
        assert!(body.contains("\"resume_replays\": 0"), "{body}");
        // The temp file must not survive the rename.
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn the_snapshot_publishes_the_failure_breakdown_in_fixed_order() {
        // The file's contract is a stable key order so two probes diff cleanly
        // and a `jq` path keeps resolving. The buckets must sit right after the
        // total they partition, before `delta_hits` — moving them would be a
        // schema change for every consumer, so it is asserted, not assumed.
        let snapshot = Snapshot {
            requests: 10,
            ok: 4,
            failed: 6,
            failed_4xx: 2,
            failed_5xx: 1,
            failed_transport: 2,
            failed_other: 1,
            ..Snapshot::default()
        };
        let body = format_snapshot(&snapshot, 1_764_000_000);
        let order: Vec<&str> = [
            "\"requests\": 10",
            "\"ok\": 4",
            "\"failed\": 6",
            "\"failed_4xx\": 2",
            "\"failed_5xx\": 1",
            "\"failed_transport\": 2",
            "\"failed_other\": 1",
            "\"delta_hits\": 0",
        ]
        .into_iter()
        .collect();
        let mut cursor = 0;
        for key in &order {
            let at = body[cursor..]
                .find(key)
                .unwrap_or_else(|| panic!("{key} missing or out of order in {body}"));
            cursor += at + key.len();
        }
        // The published numbers themselves must be a partition: the health
        // card reads them straight off this file.
        assert_eq!(2 + 1 + 2 + 1, snapshot.failed, "the body must stay exact");
    }

    #[test]
    fn a_failure_breakdown_reaches_the_stats_file() {
        // End to end through the real writer: a failed request of each kind is
        // present in `server-stats.json`, not only in the in-memory snapshot.
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("server-stats.json");
        let stats = Stats::open(None, Some(path.clone())).expect("open");
        stats.record(&record(404, "identity", false));
        stats.record(&record(502, "identity", false));
        stats.record(&record(0, "identity", false));
        stats.record(&record(302, "identity", false));
        stats.flush_stats().expect("flush");
        let body = std::fs::read_to_string(&path).expect("read");
        for expected in [
            "\"failed\": 4",
            "\"failed_4xx\": 1",
            "\"failed_5xx\": 1",
            "\"failed_transport\": 1",
            "\"failed_other\": 1",
        ] {
            assert!(body.contains(expected), "missing {expected} in {body}");
        }
    }

    #[test]
    fn timestamps_are_iso_utc_with_milliseconds() {
        let stamp = timestamp_ms();
        // 2026-12-04T08:00:00.000Z
        assert_eq!(stamp.len(), 24, "{stamp}");
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert!(stamp.contains('T'), "{stamp}");
    }

    #[test]
    fn civil_dates_are_correct_at_known_points() {
        // 1970-01-01 is day 0, 2000-03-01 is a leap-year boundary day.
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // Day numbers verified with `date -j`/Python, not by hand:
        //   1970-01-01 → 0, 2000-01-01 → 10957, 2026-01-01 → 20454.
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
    }

    #[test]
    fn json_strings_escape_control_characters() {
        assert_eq!(json_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(json_string("a\nb"), "\"a\\nb\"");
        assert_eq!(json_string("a\u{1}b"), "\"a\\u0001b\"");
    }
}
