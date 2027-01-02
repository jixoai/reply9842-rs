//! Request lifecycle state machine.
//!
//! ```text
//!                    ┌───────────────────────────► 502 (nothing written downstream)
//!                    │
//! Pick base ─► Encode ─► Request ─► Head ─► Streaming ─► Completed ─► remember
//!                          │          │
//!                          │          ├─ tunnel error ─► RESUME (recorded route first, then
//!                          │          │                    other tunnel routes; from = bytes
//!                          │          │                    written downstream)
//!                          │          │        RESUME_INFO ─► Streaming
//!                          │          │        DELTA_MISS ─► full REQUEST, same idem key (once)
//!                          │          └─ downstream gone ─► CANCEL(keep_upstream = resume enabled)
//!                          └─ ERROR / pre-head failure ─► next route (each route at most once) ─► 502
//! ```
//!
//! Invariants from `docs/architecture.md` and `docs/wire-v3.md`:
//!
//! - the resume offset is **plaintext bytes already written downstream**, never
//!   bytes read from the tunnel;
//! - a response without `RESPONSE_END` is never reported complete;
//! - a resume runs only when `FeaturePolicy::resume` is enabled and the response
//!   was not finished; at most [`MAX_RESUME_ATTEMPTS`] attempts with
//!   `300 ms × attempt` backoff;
//! - a resume reconnect tries the route the response was on first, then the
//!   other tunnel routes (same-server alternates first), because a cut link is
//!   exactly the case where the recorded route is no longer usable; a full
//!   re-issue after `DELTA_MISS` may pick another route because the re-encoded
//!   size differs;
//! - a local transient dial failure on a route never fails the request while
//!   another route has not been tried;
//! - a downstream disconnect sends `CANCEL(keep_upstream = resume enabled)`.
//!
//! A full re-issue is only possible while no body byte has been written
//! downstream: replaying from zero after partial delivery would duplicate
//! output the local HTTP client already consumed.
//!
//! # Feature layers
//!
//! | layer | `Off` | `On` |
//! |---|---|---|
//! | `delta` | identity body, no history call | `DiskHistory::pick` then `encode_dcz2`, `base_id` on the wire |
//! | `downlink-zstd` | no `ACCEPT_DOWN_ZSTD` flag | flag set; the session decodes the zstd stream |
//! | `resume` | no retention/resume | retention requested and resume orchestration |
//!
//! The delta layer needs a picked base. When no base matches (new body, empty
//! history, history unavailable) the body is **not** re-sent as plaintext: it
//! goes out as one plain zstd frame when compressing it actually shrinks it
//! (bodies at or above [`ZSTD_MIN_BODY_BYTES`]), and as identity when it does
//! not (a short body, or an incompressible one the encoder could not shrink).
//! Plain zstd needs no feature negotiation — it is the base
//! `RequestEncoding::Zstd` wire value, which the server decodes regardless of
//! `DELTA`. A `DELTA_MISS` re-issues without that base and forgets it, so the
//! same three-way choice applies to it.
//!
//! # Blocking I/O
//!
//! `r9842-history` is a synchronous `std::fs` API (`docs/phase1-contracts.md`).
//! Every call (`open`, `pick`, `remember`, `forget`) therefore runs inside
//! [`tokio::task::spawn_blocking`], never on the async request path, and no lock
//! is held across an await point (I1/I2/I7).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http_body_util::BodyExt;
use r9842_codec::{BaseId, compress, encode_dcz2, pick_body_level, pick_delta_level};
use r9842_history::{DiskHistory, PickedBase};
use r9842_wire::{ErrorCode, ErrorFrame, RequestEncoding, RequestFlags, ResumeFlags};
use tokio::sync::mpsc;

use crate::config::{Config, RouteConfig, RouteTarget, Toggle};
use crate::error::{
    ClientError, SessionError, SessionErrorExt, StreamError, retryable_before_head,
};
use crate::events::{Event, EventSink, Record, unix_millis};
use crate::idem::{IdemMaterial, derive};
use crate::normalize::NormalizedRequest;
use crate::route::{RouteObservation, RoutePolicy, SMALL_RESPONSE_BYTES};
use crate::service;
use crate::session::{DEFAULT_HEAD_TIMEOUT, RequestSpec, ResumeOutcome, ResumeSpec};
use crate::tunnel::{Leased, RoutePool, is_transient_dial_error};

/// Maximum resume attempts per request (`docs/wire-v3.md` §9).
pub const MAX_RESUME_ATTEMPTS: u8 = 3;
/// Backoff base between resume attempts.
pub const RESUME_BACKOFF: Duration = Duration::from_millis(300);

/// Smallest plaintext body worth a zstd round trip when no delta base exists.
///
/// Measured, not assumed. `r9842_codec::compress(body, pick_body_level(len))`
/// (level 19 below 2 MiB) was run against 40 independent bodies per size for
/// two content classes — realistic `/v1/messages` JSON (highly redundant) and
/// high-entropy alphanumeric id text (UUID/base64-shaped, the least
/// compressible realistic request body) — and the worst case per size was:
///
/// | body | JSON worst gain | id-text worst gain |
/// |---|---|---|
/// | 112 B | +4 B | −6 B (grows) |
/// | 160 B | +40 B | −13 B (grows) |
/// | 192 B | +72 B | 0 B (break-even) |
/// | 224 B | +93 B | +9 B |
/// | 256 B | +125 B | +7 B |
///
/// The worst-case crossover is 224 B; 256 B is the next 32-byte step above it,
/// so any body at or above this bound was observed to shrink for every content
/// class sampled. Below it the fixed ~13–14 B zstd frame header is a large
/// fraction of the body and a high-entropy body can be *larger* after
/// compression, which is the reason `Identity` remains the right plan there.
///
/// The Go reference's `MinDelta` (16 KiB) is **not** this threshold: it is the
/// size below which Go stops building a delta and uses plain zstd instead
/// (`runner.go:1087`), so it bounds *delta profitability*, not zstd
/// profitability. Reusing it here would send everything between 256 B and
/// 16 KiB as plaintext even though zstd shrinks such bodies 2–30×.
///
/// This bound is only an avoid-the-wasted-round-trip guard. The decision that
/// actually protects the uplink is the post-encode size check in
/// [`DeltaPlan::without_base`]: an incompressible body (random bytes) costs a
/// flat ~14 B at any size, so no threshold could rescue it, and the encoder's
/// own output decides.
pub const ZSTD_MIN_BODY_BYTES: usize = 256;

/// One chunk handed to the downstream body.
pub type BodySender = mpsc::Sender<Result<Bytes, StreamError>>;

/// Response head information once the tunnel produced it.
///
/// `encoding` mirrors `RESPONSE_HEAD.encoding`. The session has already decoded
/// a compressed body by the time chunks arrive, so the downstream always
/// receives plaintext; the value is kept for diagnostics and the event record.
#[derive(Debug, Clone)]
pub struct HeadInfo {
    /// Upstream status.
    pub status: u16,
    /// Filtered response headers as received on the wire.
    pub headers: r9842_wire::Headers,
    /// Body encoding declared by the head.
    pub encoding: &'static str,
}

/// Shared kernel state: config, route policy, pools, history and event sink.
pub struct Engine {
    pub(crate) config: Arc<Config>,
    pub(crate) policy: Arc<RoutePolicy>,
    pub(crate) pools: Vec<RoutePool>,
    pub(crate) sink: Arc<dyn EventSink>,
    /// Base history, `None` when the delta layer is off or the directory could
    /// not be opened. Every access goes through `spawn_blocking`.
    pub(crate) history: Option<Arc<DiskHistory>>,
    /// Process-wide request-id source.
    ///
    /// `docs/wire-v3.md` only requires an id unique among in-flight requests
    /// on one connection, but the event/record contract promises a
    /// process-wide unique id, so both shares come from one counter.
    pub(crate) request_ids: Arc<AtomicU64>,
}

impl Engine {
    /// Allocates the next request id for a tunnel exchange.
    ///
    /// Ids start at 1; zero is reserved for "connection-level" on the wire.
    pub(crate) fn next_request_id(&self) -> u64 {
        loop {
            let id = self.request_ids.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }
}

/// Everything the request path derives from a normalized request.
pub struct RequestPlan {
    /// Normalized method/headers/body.
    pub request: NormalizedRequest,
    /// Idempotency key.
    pub idem_key: [u8; 32],
    /// BLAKE3 of the plaintext body.
    pub result_id: BaseId,
    /// Legacy plaintext-based tunnel estimate (`0.2 × (body − reused)`).
    ///
    /// Route selection does not read this field: after encoding, the
    /// `DeltaPlan::estimate` supplies the actual wire size (`body.len()` for
    /// `Zstd`/`Delta`, plaintext length for `Identity`). Kept for API
    /// stability and diagnostics.
    pub estimated_bytes: u64,
}

impl RequestPlan {
    /// Derives the plan from a normalized request.
    ///
    /// `reused_bytes` feeds the legacy [`RequestPlan::estimated_bytes`] field
    /// only; route selection uses the encoded plan's actual wire size.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::ZeroIdemKey`] if the derived key is all zero.
    pub fn build(request: NormalizedRequest) -> Result<Self, ClientError> {
        Self::build_reusing(request, 0)
    }

    /// Like [`RequestPlan::build`] with an explicit history reuse estimate.
    ///
    /// # Errors
    ///
    /// Same as [`RequestPlan::build`].
    pub fn build_reusing(
        request: NormalizedRequest,
        reused_bytes: usize,
    ) -> Result<Self, ClientError> {
        let selected = crate::idem::selected_headers(&request.headers);
        let caller = crate::idem::caller_id(&request.headers);
        let material = IdemMaterial {
            caller_id: &caller,
            method: &request.method,
            path: &request.path,
            selected_headers: &selected,
            body: &request.body,
        };
        let idem_key = derive(&material)?;
        let result_id = BaseId::hash(&request.body);
        let estimated_bytes = RoutePolicy::estimate_bytes(request.body.len(), reused_bytes);
        Ok(Self {
            request,
            idem_key,
            result_id,
            estimated_bytes,
        })
    }
}

/// Terminal result of one request.
pub struct Outcome {
    /// Per-request accounting.
    pub record: Record,
    /// Whether a complete response was delivered.
    pub completed: bool,
}

/// Result of one exchange.
enum Exchange {
    /// The response ended at `RESPONSE_END` on this lease.
    Completed {
        /// Whether the *current* lease finished it cleanly and may be pooled.
        ///
        /// `false` when the response was continued through a resume on another
        /// session: the original lease is still dirty and must be dropped.
        clean: bool,
    },
    /// The exchange failed; `written` is `down_raw` at failure time.
    Failed(SessionError, u64),
    DownstreamGone,
}

/// Outcome of one resume attempt, before the lease is returned or cancelled.
enum ResumeStep {
    /// The resumed response ended normally.
    Completed,
    /// The downstream disappeared; cancel with `keep_upstream`.
    Gone,
    /// The resumed stream broke; a retry is allowed when resumable. The SSE
    /// cursor observed up to the break travels with the error.
    Failed {
        /// The tunnel error.
        error: SessionError,
        /// Last SSE event id seen in the resumed stream.
        event_id: String,
    },
    /// The server has no retention (`DELTA_MISS`); re-issue fully.
    Miss,
    /// Waiting for the resumed head failed.
    HeadFailed(SessionError),
    /// `RESUME` itself failed; another attempt is allowed unless the error is
    /// terminal (auth or an unsupported feature).
    ResumeFailed(SessionError),
    /// `RESUME_INFO` reported that the upstream had already failed. The
    /// retained prefix is all that exists, so no route and no further resume
    /// can complete this response.
    UpstreamFailed(String),
}

impl Engine {
    /// Opens the base history when `cfg.features.delta` is `On` and a budget is
    /// configured.
    ///
    /// A history that cannot be opened (uncreatable directory, foreign path,
    /// `budget = 0`) degrades to "no baseline": requests still complete, they
    /// just never delta. Opening runs on a blocking thread so it never stalls
    /// an async worker.
    ///
    /// # Errors
    ///
    /// Returns a [`ClientError`] only when the blocking task itself cannot run;
    /// a filesystem error merely disables the layer.
    pub async fn open_history(cfg: &Config) -> Result<Option<DiskHistory>, ClientError> {
        if !cfg.features.delta_active() || cfg.history_bytes == 0 {
            return Ok(None);
        }
        let dir = cfg.history_dir.clone();
        let budget = cfg.history_bytes;
        match tokio::task::spawn_blocking(move || DiskHistory::open(dir, budget)).await {
            Ok(Ok(history)) => Ok(Some(history)),
            Ok(Err(_)) => Ok(None),
            Err(source) => Err(ClientError::Thread {
                message: format!("history open task failed: {source}"),
            }),
        }
    }

    /// Runs the attempt loop for one downstream request.
    ///
    /// The head is reported through `head` before any chunk is sent on `body`,
    /// so the HTTP layer can build the response. A failure after the head
    /// closes `body` with a [`StreamError`], which makes hyper abort the
    /// downstream connection instead of ending the body normally.
    pub async fn run(
        self: &Arc<Self>,
        plan: RequestPlan,
        request_id: u64,
        head: tokio::sync::oneshot::Sender<HeadInfo>,
        body: BodySender,
    ) -> Outcome {
        let started = Instant::now();
        let mut record = Record {
            request_id,
            time_ms: unix_millis(SystemTime::now()),
            method: plan.request.method.clone(),
            path: plan.request.path.clone(),
            request_encoding: "identity",
            ..Record::default()
        };
        let down_raw = Arc::new(AtomicU64::new(0));
        let mut head = Some(head);
        let mut excluded: Vec<usize> = Vec::new();
        let mut resume_attempts: u8 = 0;
        let mut reissued_after_miss = false;
        let mut started_emitted = false;
        let enabled_routes = self.policy.len();

        // The delta layer picks a base once per request. A `DELTA_MISS`
        // re-issue drops the rejected base and goes out as identity.
        let mut delta = if self.config.features.delta_active() {
            self.prepare_delta(&plan, &mut record).await
        } else {
            DeltaPlan::Identity
        };

        loop {
            let choice = match self.policy.pick_with_sizes(
                delta.estimate(&plan),
                plan.request.body.len() as u64,
                &excluded,
            ) {
                Ok(choice) => choice,
                Err(error) => {
                    record.err = error.to_string();
                    record.err_hint = String::new();
                    return self.fail(record, head, &body).await;
                }
            };
            if !record.route.is_empty() && record.route != choice.route_id {
                self.sink.emit(Event::RouteChanged {
                    request_id,
                    from: record.route.clone(),
                    to: choice.route_id.clone(),
                    reason: choice.reason.clone(),
                });
            }
            record.route = choice.route_id.clone();
            if !started_emitted {
                started_emitted = true;
                self.sink.emit(Event::Started {
                    request_id,
                    method: record.method.clone(),
                    path: record.path.clone(),
                    route: record.route.clone(),
                });
            }

            let route = match self
                .config
                .routes
                .iter()
                .find(|route| route.id == choice.route_id && route.enabled)
            {
                Some(route) => route.clone(),
                None => {
                    self.policy
                        .release_reserved(choice.index, choice.reservation_id);
                    record.err = format!("route `{}` is not configured", choice.route_id);
                    record.err_hint = String::new();
                    return self.fail(record, head, &body).await;
                }
            };
            if matches!(route.target, RouteTarget::Service { .. }) {
                record.transport = "https";
                // A service exchange opens a fresh HTTPS connection, so its
                // connect belongs to this attempt; tunnel samples start after
                // the lease is taken (Go resets `wireStart` after getConn).
                // Neither includes delta preparation or earlier failed routes.
                let attempt_started = Instant::now();
                let exchange = self
                    .service_exchange(
                        &plan,
                        request_id,
                        &route,
                        &mut head,
                        &body,
                        &down_raw,
                        &mut record,
                    )
                    .await;
                match exchange {
                    Exchange::Completed { clean: _ } => {
                        record.err = String::new();
                        record.err_hint = String::new();
                        self.policy.observe_success_reserved(
                            choice.index,
                            choice.reservation_id,
                            route_observation(&record, attempt_started.elapsed(), true),
                        );
                        record.ms_total =
                            started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                        self.sink.emit(Event::Completed {
                            record: record.clone(),
                        });
                        self.remember(&plan);
                        return Outcome {
                            record,
                            completed: true,
                        };
                    }
                    Exchange::Failed(error, written) => {
                        self.policy
                            .observe_failure_reserved(choice.index, choice.reservation_id);
                        record.err = error.summary();
                        record.err_hint = error.hint().unwrap_or_default();
                        let head_uncommitted = head.is_some();
                        if written == 0
                            && head_uncommitted
                            && self.fail_before_head_is_retryable(&error)
                        {
                            excluded.push(choice.index);
                            if excluded.len() < enabled_routes {
                                continue;
                            }
                        }
                        if head_uncommitted {
                            return self.fail(record, head, &body).await;
                        }
                        return self.abort(record, &body).await;
                    }
                    Exchange::DownstreamGone => {
                        self.policy
                            .release_reserved(choice.index, choice.reservation_id);
                        record.err = "downstream gone".to_owned();
                        record.err_hint = String::new();
                        record.ms_total =
                            started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                        self.sink.emit(Event::Failed {
                            record: record.clone(),
                        });
                        return Outcome {
                            record,
                            completed: false,
                        };
                    }
                }
            }

            let Some(pool) = self.pools.get(choice.index) else {
                self.policy
                    .release_reserved(choice.index, choice.reservation_id);
                record.err = "route pool index out of range".to_owned();
                record.err_hint = String::new();
                return self.fail(record, head, &body).await;
            };

            let connect_started = Instant::now();
            let mut lease = match pool.take(&route, &self.config, DEFAULT_HEAD_TIMEOUT).await {
                Ok(lease) => lease,
                Err(error) => {
                    record.err = error.summary();
                    record.err_hint = error.hint().unwrap_or_default();
                    // A *local* shortage (`EADDRNOTAVAIL`/`EADDRINUSE`, or a
                    // `pool wait` timeout from slot saturation) says nothing
                    // about the route: `RoutePool::take` already retried the
                    // same route with backoff, and failing this request
                    // without down-weighting keeps a healthy line from paying
                    // for local congestion.
                    //
                    // It must not fail the request while another route is
                    // untried either: Go's `getConn` walks every route and
                    // only returns after all of them failed. A local bind
                    // shortage on one line therefore continues to the next
                    // line, with this one merely excluded for this request.
                    if is_transient_dial_error(&error) {
                        self.policy
                            .release_reserved(choice.index, choice.reservation_id);
                        excluded.push(choice.index);
                        if excluded.len() < enabled_routes {
                            continue;
                        }
                        return self.fail(record, head, &body).await;
                    }
                    self.policy
                        .observe_failure_reserved(choice.index, choice.reservation_id);
                    excluded.push(choice.index);
                    if excluded.len() >= enabled_routes {
                        return self.fail(record, head, &body).await;
                    }
                    continue;
                }
            };
            record.transport = lease.transport;
            record.ms_connect = connect_started
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);

            // Route quality samples measure only this route attempt: not
            // delta preparation, not waiting for a pooled connection, and
            // not time spent failing on an earlier route (Go's `wireStart`
            // resets after the connection is leased and after failover).
            let attempt_started = Instant::now();
            let exchange = self
                .exchange(
                    &plan,
                    request_id,
                    &mut lease,
                    &mut head,
                    &body,
                    &down_raw,
                    &mut record,
                    &mut resume_attempts,
                    choice.index,
                    &delta,
                )
                .await;

            match exchange {
                Exchange::Completed { clean } => {
                    // A successful attempt clears the failure text of earlier
                    // route attempts: the request as a whole completed.
                    record.err = String::new();
                    record.err_hint = String::new();
                    let elapsed = connect_started.elapsed().max(attempt_started.elapsed());
                    // A resume may have completed on another route. The
                    // original pick's reservation belongs to the route that
                    // failed; charging the success to it would credit bytes
                    // the cut line never carried and hide a dead path. The
                    // final route is named by `record.route` (updated by
                    // `resume_loop`), and `index_of` maps it back to the
                    // policy slot.
                    let final_index = self.policy.index_of(&record.route).unwrap_or(choice.index);
                    if final_index == choice.index {
                        self.policy.observe_success_reserved(
                            choice.index,
                            choice.reservation_id,
                            route_observation(&record, elapsed, false),
                        );
                    } else {
                        // The recorded route paid for the initial failure; the
                        // alternate that actually delivered the rest gets the
                        // success sample (without a reservation: it was never
                        // picked by the policy).
                        self.policy
                            .observe_failure_reserved(choice.index, choice.reservation_id);
                        self.policy.observe_observation(
                            final_index,
                            route_observation(&record, elapsed, false),
                        );
                    }
                    // Only a lease that itself finished this exchange at
                    // RESPONSE_END may go back to the pool. Never release a
                    // lease whose response completed on a *different* lease
                    // (the original failed one): that session is still dirty.
                    let healthy = clean && !lease.session.is_broken();
                    lease.release(healthy);
                    record.ms_total = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                    self.sink.emit(Event::Completed {
                        record: record.clone(),
                    });
                    self.remember(&plan);
                    return Outcome {
                        record,
                        completed: true,
                    };
                }
                Exchange::Failed(error, written) => {
                    // A miss is a protocol event, not a route failure: the
                    // base is absent on the peer, the line itself is healthy
                    // (the session layer returns to `Idle` for exactly these
                    // two errors). Recording it as a failure would down-weight
                    // the route 1.5×, pollute the success rate and, on every
                    // cross-server switch, charge a healthy line for something
                    // it did not do. A miss produces no success sample either,
                    // because the request was not transferred in full.
                    let miss = matches!(
                        error,
                        SessionError::DeltaMiss { .. } | SessionError::ResumeMiss { .. }
                    );
                    let final_index = self.policy.index_of(&record.route).unwrap_or(choice.index);
                    if miss {
                        self.policy
                            .release_reserved(choice.index, choice.reservation_id);
                    } else {
                        self.policy
                            .observe_failure_reserved(choice.index, choice.reservation_id);
                        if final_index != choice.index {
                            // A resume that reached another route and failed
                            // there is evidence about that alternate too.
                            self.policy.observe_failure(final_index);
                        }
                    }
                    record.err = error.summary();
                    record.err_hint = error.hint().unwrap_or_default();
                    lease.release(false);

                    // A retry or a full re-issue is only honest while the
                    // downstream has not seen a response head: after that the
                    // status and headers are already committed and a new
                    // response would be appended to the old one.
                    let head_uncommitted = head.is_some();
                    let reissuable =
                        miss && written == 0 && head_uncommitted && !reissued_after_miss;
                    if reissuable {
                        reissued_after_miss = true;
                        self.sink.emit(Event::DeltaMiss {
                            request_id,
                            attempt: resume_attempts,
                            will_reissue: true,
                        });
                        // The same route may serve the re-issue; it is not
                        // excluded because the miss is a state event, not a
                        // route failure (no failure was recorded above). A
                        // rejected delta base is dropped so the next pick
                        // cannot choose it again, and the re-issue goes out
                        // without a base: plain zstd when that still shrinks
                        // the body, identity otherwise. It is deliberately not
                        // dcz2 again — the peer just said it has no baselines,
                        // so a second delta attempt would be wasted.
                        self.forget_delta(&delta).await;
                        delta = self.prepare_without_base(&plan).await;
                        resume_attempts = 0;
                        continue;
                    }
                    if !miss
                        && written == 0
                        && head_uncommitted
                        && self.fail_before_head_is_retryable(&error)
                    {
                        excluded.push(choice.index);
                        if excluded.len() < enabled_routes {
                            continue;
                        }
                    }
                    if head_uncommitted {
                        return self.fail(record, head, &body).await;
                    }
                    return self.abort(record, &body).await;
                }
                Exchange::DownstreamGone => {
                    let _ = lease
                        .session
                        .cancel(request_id, self.resume_enabled())
                        .await;
                    lease.release(false);
                    self.policy
                        .release_reserved(choice.index, choice.reservation_id);
                    record.err = "downstream gone".to_owned();
                    record.err_hint = String::new();
                    record.ms_total = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                    self.sink.emit(Event::Failed {
                        record: record.clone(),
                    });
                    // The body channel is already closed by the downstream;
                    // dropping the sender ends the request cleanly.
                    return Outcome {
                        record,
                        completed: false,
                    };
                }
            }
        }
    }

    /// Forwards a normalized request over plain HTTPS to a service-direct
    /// route (ALPN `http/1.1`). Unlike tunnel routes there is no HELLO, no
    /// delta/resume and no pooled session: each exchange opens one HTTPS
    /// connection, streams the response, and closes it.
    #[allow(clippy::too_many_arguments)]
    async fn service_exchange(
        self: &Arc<Self>,
        plan: &RequestPlan,
        request_id: u64,
        route: &RouteConfig,
        head_slot: &mut Option<tokio::sync::oneshot::Sender<HeadInfo>>,
        body: &BodySender,
        down_raw: &Arc<AtomicU64>,
        record: &mut Record,
    ) -> Exchange {
        let request = match service::build_request(
            route,
            &plan.request.method,
            &plan.request.path,
            &plan.request.headers,
            &plan.request.body,
        ) {
            Ok(request) => request,
            Err(error) => return Exchange::Failed(error, 0),
        };
        record.up_raw = plan.request.body.len() as u64;
        record.up_wire = plan.request.body.len() as u64;
        // The service route forwards the plaintext body unchanged: any delta
        // plan prepared before route selection was not sent, and its reused
        // byte count must not describe this record.
        record.delta_reused_bytes = 0;
        record.request_encoding = "identity";
        let started = Instant::now();
        let mut exchange =
            match service::send(route, &self.config, request, DEFAULT_HEAD_TIMEOUT).await {
                Ok(exchange) => exchange,
                Err(error) => return Exchange::Failed(error, down_raw.load(Ordering::SeqCst)),
            };
        let status = exchange.response().status().as_u16();
        let headers = service::response_headers(exchange.response().headers());
        record.status = status;
        record.response_encoding = "identity";
        let connect_ms = duration_ms(exchange.connect_time());
        let send_ms = duration_ms(exchange.send_time());
        record.ms_connect = connect_ms;
        record.ms_send = 0;
        record.ms_upstream = connect_ms.saturating_add(send_ms);
        record.ms_head_wait = send_ms;
        record.ms_wire = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        let body_started = Instant::now();
        self.sink.emit(Event::Headed {
            request_id,
            status,
            encoding: "identity",
            ms_wire: record.ms_wire,
        });
        if let Some(sender) = head_slot.take() {
            let _ = sender.send(HeadInfo {
                status,
                headers,
                encoding: "identity",
            });
        }

        let mut incoming = exchange.take_response().into_body();
        loop {
            let frame = tokio::select! {
                _closed = body.closed() => {
                    record.down_raw = down_raw.load(Ordering::SeqCst);
                    return Exchange::DownstreamGone;
                }
                frame = incoming.frame() => frame,
            };
            match frame {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if data.is_empty() {
                            continue;
                        }
                        let chunk_len = data.len() as u64;
                        if body.send(Ok(data)).await.is_err() {
                            record.down_raw = down_raw.load(Ordering::SeqCst);
                            return Exchange::DownstreamGone;
                        }
                        let total = down_raw.fetch_add(chunk_len, Ordering::SeqCst) + chunk_len;
                        record.down_raw = total;
                        record.down_wire = record.down_wire.saturating_add(chunk_len);
                        self.sink.emit(Event::Bytes {
                            request_id,
                            down_raw: total,
                            down_wire: record.down_wire,
                        });
                    }
                }
                Some(Err(_)) => {
                    return Exchange::Failed(
                        SessionError::Io(std::io::Error::other("service response stream failed")),
                        down_raw.load(Ordering::SeqCst),
                    );
                }
                None => {
                    record.ms_download = body_started
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    return Exchange::Completed { clean: true };
                }
            }
        }
    }

    /// Whether a failure observed before the response head may be retried on
    /// another route.
    ///
    /// Delegates to [`retryable_before_head`] so the retry and resume
    /// decisions cannot drift apart.
    fn fail_before_head_is_retryable(&self, error: &SessionError) -> bool {
        retryable_before_head(error)
    }

    #[allow(clippy::too_many_arguments)]
    async fn exchange(
        self: &Arc<Self>,
        plan: &RequestPlan,
        request_id: u64,
        lease: &mut Leased,
        head_slot: &mut Option<tokio::sync::oneshot::Sender<HeadInfo>>,
        body: &BodySender,
        down_raw: &Arc<AtomicU64>,
        record: &mut Record,
        resume_attempts: &mut u8,
        route_index: usize,
        delta: &DeltaPlan,
    ) -> Exchange {
        // A server that did not negotiate DELTA must not receive a dcz2 body:
        // the session would reject the request before it is written. The
        // degradation is a re-encode, never a silent loss of compression: a
        // delta hit on such a peer becomes plain zstd (or identity when zstd
        // cannot shrink the body).
        //
        // `RequestEncoding::Zstd` needs no negotiation. It is the base wire
        // value from v3, `docs/wire-v3.md` §7 lists it as a plain request-body
        // encoding (not a `DELTA`-derived one), `r9842-server` `decode_body`
        // decodes it unconditionally, and `r9842-session`
        // `check_request_features` gates only `encoding=dcz2` on `DELTA`. A
        // `HELLO_ACK` advertising `RESUME` alone therefore still accepts a zstd
        // request body.
        let features = lease.session.features();
        let effective = if delta.needs_delta() && !features.contains(r9842_session::Feature::DELTA)
        {
            self.to_plain_zstd(plan).await
        } else {
            delta.clone()
        };
        let encode_start = Instant::now();
        let spec = RequestSpec {
            request_id,
            idem_key: plan.idem_key,
            result_id: plan.result_id,
            base_id: effective.base_id(),
            encoding: effective.encoding(),
            method: plan.request.method.clone(),
            path: plan.request.path.clone(),
            headers: plan.request.headers.clone(),
            body: effective.body(plan),
            flags: self.request_flags(lease.session.features()),
        };
        let up_raw = plan.request.body.len() as u64;
        let mut reader = match lease.session.request(spec).await {
            Ok(reader) => reader,
            Err(error) => {
                record.request_encoding = effective.name();
                record.up_raw = up_raw;
                return Exchange::Failed(error, down_raw.load(Ordering::SeqCst));
            }
        };
        record.ms_send = duration_ms(reader.request_write_time());
        record.ms_head_wait = duration_ms(reader.head_wait_time());
        record.request_encoding = effective.name();
        // A service route attempt resets this field before forwarding because
        // it sends plaintext; if it fails and a tunnel route then succeeds,
        // re-state the deltas actually used by this final attempt.
        record.delta_reused_bytes = match &effective {
            DeltaPlan::Delta { reused_bytes, .. } => *reused_bytes as u64,
            DeltaPlan::Identity | DeltaPlan::Zstd { .. } => 0,
        };
        record.ms_encode = encode_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        record.up_raw = up_raw;

        let head = match reader.head().await {
            Ok(head) => head.clone(),
            Err(error) => {
                record.up_wire = reader.up_wire();
                record.down_wire = reader.down_wire();
                return Exchange::Failed(error, down_raw.load(Ordering::SeqCst));
            }
        };
        record.status = head.status;
        record.response_encoding = encoding_name(head.encoding);
        record.ms_wire = encode_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        record.ms_upstream = record.ms_wire;
        record.up_wire = reader.up_wire();
        record.down_wire = reader.down_wire();
        self.sink.emit(Event::Headed {
            request_id,
            status: head.status,
            encoding: record.response_encoding,
            ms_wire: record.ms_wire,
        });
        if let Some(sender) = head_slot.take() {
            let _ = sender.send(HeadInfo {
                status: head.status,
                headers: head.headers.clone(),
                encoding: encoding_name(head.encoding),
            });
        }

        let decode_start = Instant::now();
        let body_started = Instant::now();
        loop {
            // A downstream that disappears while the tunnel is silent must
            // still send CANCEL; waiting only on the tunnel would strand the
            // retention until an arbitrary flush arrives.
            let next = tokio::select! {
                _closed = body.closed() => {
                    record.down_raw = down_raw.load(Ordering::SeqCst);
                    return Exchange::DownstreamGone;
                }
                next = reader.next_chunk() => next,
            };
            match next {
                Ok(Some(chunk)) => {
                    let chunk_len = chunk.len() as u64;
                    if body.send(Ok(chunk)).await.is_err() {
                        record.down_raw = down_raw.load(Ordering::SeqCst);
                        return Exchange::DownstreamGone;
                    }
                    let total = down_raw.fetch_add(chunk_len, Ordering::SeqCst) + chunk_len;
                    record.down_raw = total;
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    record.ms_decode = decode_start
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    self.sink.emit(Event::Bytes {
                        request_id,
                        down_raw: total,
                        down_wire: record.down_wire,
                    });
                }
                Ok(None) => {
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    record.ms_decode = decode_start
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    record.ms_download = body_started
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    return Exchange::Completed { clean: true };
                }
                Err(error) => {
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    record.ms_decode = decode_start
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    let event_id = reader.last_event_id().to_owned();
                    drop(reader);
                    let from = down_raw.load(Ordering::SeqCst);
                    return self
                        .resume_loop(
                            plan,
                            request_id,
                            lease,
                            body,
                            down_raw,
                            record,
                            resume_attempts,
                            route_index,
                            from,
                            event_id,
                            error,
                        )
                        .await;
                }
            }
        }
    }

    /// Per-request flags, gated by what the session actually negotiated.
    ///
    /// A flag whose feature was not negotiated is a protocol violation the
    /// server answers with `1003`; the client therefore never asks for
    /// retention or compression it cannot obtain, even when the local policy
    /// says `On`.
    fn request_flags(&self, features: r9842_session::Feature) -> RequestFlags {
        let mut flags = RequestFlags::NONE;
        if self.resume_enabled() && features.contains(r9842_session::Feature::RESUME) {
            flags.insert(RequestFlags::RESUME_ENABLED);
        }
        if self.config.features.downlink_active()
            && features.contains(r9842_session::Feature::DOWNLINK_ZSTD)
        {
            flags.insert(RequestFlags::ACCEPT_DOWN_ZSTD);
        }
        // The replay plugin's per-request opt-in. Conditional on the negotiated
        // set, not on the local policy alone: an older server that does not
        // offer `IDEMPOTENT_REPLAY` answers a flagged request with
        // `1003 UNSUPPORTED_FEATURE` and the request is **rejected outright**
        // (not degraded), so the flag must never be optimistic.
        if self.config.features.replay_active()
            && features.contains(r9842_session::Feature::IDEMPOTENT_REPLAY)
        {
            flags.insert(RequestFlags::IDEMPOTENT_REPLAY);
        }
        flags
    }

    fn resume_enabled(&self) -> bool {
        matches!(self.config.features.resume, Toggle::On)
    }

    fn resume_flags(&self, features: r9842_session::Feature) -> ResumeFlags {
        if self.config.features.downlink_active()
            && features.contains(r9842_session::Feature::DOWNLINK_ZSTD)
        {
            ResumeFlags::ACCEPT_DOWN_ZSTD
        } else {
            ResumeFlags::NONE
        }
    }

    /// Routes a resume may re-dial, recorded route first.
    ///
    /// The recorded route is the one whose server holds the retention, so it
    /// stays first and a single-route configuration is unchanged. The
    /// alternates exist for the cut-link case: if that path is gone, another
    /// tunnel path to the same server (direct ↔ proxy) can still reach the
    /// retained response. Same-server alternates are ordered ahead of other
    /// servers because retention is process-local; a different server will
    /// usually answer `DELTA_MISS` and the next attempt then moves on.
    ///
    /// Service routes are excluded: their target is a plain HTTPS upstream,
    /// which speaks neither `RESUME` nor the tunnel protocol.
    fn resume_candidates(&self, route_index: usize, route_id: &str) -> Vec<(usize, RouteConfig)> {
        let Some(current) = self
            .config
            .routes
            .iter()
            .find(|route| route.id == route_id && route.enabled)
            .cloned()
        else {
            return Vec::new();
        };
        let mut candidates = vec![(route_index, current.clone())];
        let mut alternates: Vec<(usize, RouteConfig)> = self
            .policy
            .routes()
            .iter()
            .enumerate()
            .filter(|(index, route)| {
                *index != route_index
                    && route.id != current.id
                    && !matches!(route.target, RouteTarget::Service { .. })
            })
            .map(|(index, route)| (index, (*route).clone()))
            .collect();
        // Stable: same endpoint keeps configuration order within each group.
        alternates.sort_by_key(|(_, route)| {
            u8::from(
                !route
                    .server
                    .trim()
                    .eq_ignore_ascii_case(current.server.trim()),
            )
        });
        candidates.extend(alternates);
        candidates
    }

    /// Continues an interrupted response on the recorded route, then on the
    /// remaining tunnel routes, within the bounded attempt budget.
    #[allow(clippy::too_many_arguments)]
    async fn resume_loop(
        self: &Arc<Self>,
        plan: &RequestPlan,
        request_id: u64,
        failed_lease: &mut Leased,
        body: &BodySender,
        down_raw: &Arc<AtomicU64>,
        record: &mut Record,
        resume_attempts: &mut u8,
        route_index: usize,
        from: u64,
        event_id: String,
        first_error: SessionError,
    ) -> Exchange {
        // Resume is only possible when the client asked for it, the session
        // negotiated it, and the failure itself is resumable. A server without
        // the RESUME feature must not even be asked.
        if !self.resume_enabled()
            || !failed_lease
                .session
                .features()
                .contains(r9842_session::Feature::RESUME)
            || !first_error.is_resumable()
        {
            return Exchange::Failed(first_error, from);
        }
        // The recorded route is only the *first* candidate. A mid-stream cut
        // is the one failure where the line itself is most likely gone (a
        // mainland↔HK path being blocked, a proxy dying), so returning to that
        // exact route forever would turn a working alternate path into a 502.
        // Same-server alternates are tried before unrelated tunnel endpoints,
        // because retention lives on the server process that produced the
        // response; a different endpoint will usually answer RESUMEmiss, and
        // the next attempt then moves on.
        let candidates = self.resume_candidates(route_index, &record.route);
        if candidates.is_empty() {
            return Exchange::Failed(first_error, from);
        }
        let mut last_error = first_error;
        let mut offset = from;
        let mut cursor = event_id;
        let mut missed: Vec<usize> = Vec::new();

        while *resume_attempts < MAX_RESUME_ATTEMPTS {
            // A downstream that disappeared during the backoff must not cause
            // a reconnect: there is nobody left to deliver the resumed bytes
            // to. Cancel on the failed session (best effort; it may already be
            // gone) and stop.
            if body.is_closed() {
                let _ = failed_lease
                    .session
                    .cancel(request_id, self.resume_enabled())
                    .await;
                return Exchange::DownstreamGone;
            }
            // Attempt 1 retries the recorded route; each later attempt moves
            // to the next candidate (wrapping when the budget outlives the
            // list). A single-route configuration therefore keeps the old
            // behaviour exactly: the same route, up to three times.
            let candidate_slot = usize::from(*resume_attempts) % candidates.len();
            let (candidate_index, candidate_route) = candidates[candidate_slot].clone();
            *resume_attempts = resume_attempts.saturating_add(1);
            if record.route != candidate_route.id {
                self.sink.emit(Event::RouteChanged {
                    request_id,
                    from: record.route.clone(),
                    to: candidate_route.id.clone(),
                    reason: "resume-failover".to_owned(),
                });
                record.route = candidate_route.id.clone();
            }
            self.sink.emit(Event::Resumed {
                request_id,
                route: candidate_route.id.clone(),
                attempt: *resume_attempts,
                from: offset,
                event_id: cursor.clone(),
            });
            tokio::time::sleep(RESUME_BACKOFF * u32::from(*resume_attempts)).await;
            let Some(pool) = self.pools.get(candidate_index) else {
                last_error = SessionError::Unusable("route pool index out of range");
                continue;
            };
            let mut lease = match pool
                .take(&candidate_route, &self.config, DEFAULT_HEAD_TIMEOUT)
                .await
            {
                Ok(lease) => lease,
                Err(dial_error) => {
                    last_error = dial_error;
                    continue;
                }
            };
            record.transport = lease.transport;
            // The reader borrows the session for the whole exchange, so every
            // action that needs the session again (`cancel`, returning the
            // lease) is deferred until the reader's scope has ended. The block
            // below returns a decision; the match after it acts on the lease.
            // `RESUME.request_id` names a *new* stream (§4.8); reusing the
            // original id would collide with the abandoned one.
            let resume_id = self.next_request_id();
            let spec = ResumeSpec {
                request_id: resume_id,
                idem_key: plan.idem_key,
                from: offset,
                event_id: cursor.clone(),
                flags: self.resume_flags(lease.session.features()),
            };
            let step = {
                let resumed = lease.session.resume(spec).await;
                match resumed {
                    Ok(ResumeOutcome::Info {
                        status,
                        encoding,
                        written,
                        reader,
                        upstream_error,
                        ..
                    }) => {
                        // The server had already lost the upstream before this
                        // resume: the retained prefix is the whole response.
                        // Retrying routes cannot create bytes that were never
                        // produced, so this is terminal (the Go client treats
                        // it the same way; the frame's `upstream_error` exists
                        // for exactly this).
                        if !upstream_error.is_empty() {
                            drop(reader);
                            ResumeStep::UpstreamFailed(upstream_error)
                        // The server must retain at least everything the
                        // downstream already received; a shorter prefix means
                        // the retention is unusable for this offset.
                        } else if written < offset {
                            drop(reader);
                            ResumeStep::Miss
                        } else {
                            let mut reader = reader;
                            // A resumed stream carries no head only when the
                            // server had not yet produced one; `RESUME_INFO`
                            // status/encoding fill in otherwise.
                            if reader.is_headed() {
                                if let Some(status) = status {
                                    record.status = status;
                                }
                                if let Some(encoding) = encoding {
                                    record.response_encoding = encoding_name(encoding);
                                }
                            }
                            match reader.head().await {
                                Ok(head) => {
                                    record.status = head.status;
                                    record.response_encoding = encoding_name(head.encoding);
                                    self.stream_resumed(
                                        *reader,
                                        body,
                                        down_raw,
                                        record,
                                        &mut offset,
                                    )
                                    .await
                                }
                                Err(head_error) => {
                                    drop(reader);
                                    ResumeStep::HeadFailed(head_error)
                                }
                            }
                        }
                    }
                    Ok(ResumeOutcome::Miss { .. }) => ResumeStep::Miss,
                    Err(error) => ResumeStep::ResumeFailed(error),
                }
            };

            match step {
                ResumeStep::Completed => {
                    // The resumed response finished on this lease, so it is
                    // reusable; the lease that started the request stays
                    // dirty and is never released by the caller.
                    lease.release(true);
                    return Exchange::Completed { clean: false };
                }
                ResumeStep::Gone => {
                    // `RESUME` opened a *new* stream (§4.8) and the server's
                    // in-flight entry is now named by `resume_id`; cancelling
                    // the original id would be ignored and the server would
                    // keep pumping into the retention.
                    let _ = lease.session.cancel(resume_id, true).await;
                    lease.release(false);
                    record.down_raw = down_raw.load(Ordering::SeqCst);
                    return Exchange::DownstreamGone;
                }
                ResumeStep::Failed { error, event_id } => {
                    let _ = lease.session.cancel(resume_id, true).await;
                    lease.release(false);
                    cursor = event_id;
                    if !error.is_resumable()
                        && !(candidates.len() > 1 && *resume_attempts < MAX_RESUME_ATTEMPTS)
                    {
                        return Exchange::Failed(error, offset);
                    }
                    last_error = error;
                    continue;
                }
                ResumeStep::Miss => {
                    let _ = lease.session.cancel(resume_id, false).await;
                    lease.release(false);
                    // The peer has no retention for this key. On a multi-route
                    // configuration another endpoint may have it (a
                    // cross-server handover, or the same process reached by an
                    // alternate path); try each remaining candidate once before
                    // declaring the response unrecoverable. A miss never
                    // down-weights a route: the session layer returned to idle
                    // exactly because the line is healthy.
                    if !missed.contains(&candidate_index) {
                        missed.push(candidate_index);
                    }
                    if missed.len() < candidates.len() && *resume_attempts < MAX_RESUME_ATTEMPTS {
                        last_error = SessionError::ResumeMiss { request_id };
                        continue;
                    }
                    self.sink.emit(Event::DeltaMiss {
                        request_id,
                        attempt: *resume_attempts,
                        will_reissue: false,
                    });
                    return Exchange::Failed(SessionError::ResumeMiss { request_id }, offset);
                }
                ResumeStep::UpstreamFailed(message) => {
                    let _ = lease.session.cancel(resume_id, false).await;
                    lease.release(false);
                    // Non-retryable by construction: the upstream is gone, not
                    // the route. Reporting it as a remote error keeps the
                    // record honest and stops the three-attempt dance.
                    return Exchange::Failed(
                        SessionError::Remote(ErrorFrame {
                            request_id: resume_id,
                            code: ErrorCode::UpstreamReset,
                            retryable: false,
                            message,
                        }),
                        offset,
                    );
                }
                ResumeStep::HeadFailed(error) => {
                    let _ = lease.session.cancel(resume_id, false).await;
                    lease.release(false);
                    last_error = error;
                    continue;
                }
                ResumeStep::ResumeFailed(error) => {
                    lease.release(false);
                    last_error = error;
                    if matches!(
                        last_error,
                        SessionError::AuthFailed | SessionError::UnsupportedFeature(_)
                    ) && !(candidates.len() > 1 && *resume_attempts < MAX_RESUME_ATTEMPTS)
                    {
                        return Exchange::Failed(last_error, offset);
                    }
                }
            }
        }
        Exchange::Failed(last_error, offset)
    }

    /// Streams a resumed response until it ends, breaks or the downstream
    /// disappears. Updates `record` and `offset` as chunks are delivered.
    async fn stream_resumed<S>(
        self: &Arc<Self>,
        mut reader: crate::session::ResponseReader<'_, S>,
        body: &BodySender,
        down_raw: &Arc<AtomicU64>,
        record: &mut Record,
        offset: &mut u64,
    ) -> ResumeStep
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
    {
        // `down_raw` already aggregates every leg, so `down_wire` must too:
        // the reader's counter restarts with the resumed stream, and adding
        // it to the bytes earlier legs consumed keeps the two columns on the
        // same logical request.
        let wire_before = record.down_wire;
        loop {
            let next = tokio::select! {
                _closed = body.closed() => {
                    return ResumeStep::Gone;
                }
                next = reader.next_chunk() => next,
            };
            match next {
                Ok(Some(chunk)) => {
                    let chunk_len = chunk.len() as u64;
                    if body.send(Ok(chunk)).await.is_err() {
                        return ResumeStep::Gone;
                    }
                    let total = down_raw.fetch_add(chunk_len, Ordering::SeqCst) + chunk_len;
                    record.down_raw = total;
                    record.down_wire = wire_before.saturating_add(reader.down_wire());
                    record.up_wire = reader.up_wire();
                    *offset = total;
                    self.sink.emit(Event::Bytes {
                        request_id: record.request_id,
                        down_raw: total,
                        down_wire: record.down_wire,
                    });
                }
                Ok(None) => {
                    record.down_wire = wire_before.saturating_add(reader.down_wire());
                    record.up_wire = reader.up_wire();
                    return ResumeStep::Completed;
                }
                Err(error) => {
                    record.down_wire = wire_before.saturating_add(reader.down_wire());
                    record.up_wire = reader.up_wire();
                    return ResumeStep::Failed {
                        event_id: reader.last_event_id().to_owned(),
                        error,
                    };
                }
            }
        }
    }

    /// A delta plan re-expressed for a peer that cannot take a dcz2 body.
    ///
    /// The dcz2 payload cannot be reused: it was compressed against a
    /// dictionary the peer will not apply, so its single zstd frame is not
    /// decodable without that base. The plaintext is therefore re-encoded
    /// without a dictionary, which is exactly the no-base path. A delta hit on
    /// a peer that did not negotiate `DELTA` therefore degrades to plain zstd,
    /// and only stays identity when zstd cannot shrink the body.
    async fn to_plain_zstd(self: &Arc<Self>, plan: &RequestPlan) -> DeltaPlan {
        self.prepare_without_base(plan).await
    }

    /// Encodes the body as one plain zstd frame for the no-base fallback.
    ///
    /// This is the mirror of the Go reference's miss path (`runner.go:1122-1130`):
    /// when no delta baseline exists the body is still compressed, just without
    /// a dictionary. `pick_body_level` mirrors the Go `PickLevel` policy for
    /// plain zstd; the dcz2 delta path uses `pick_delta_level` (`PickDeltaLevel`)
    /// instead, because dictionary hits are level-independent while level 19's
    /// encoder memory and CPU cost are not. The result is only used when it is
    /// actually smaller than the plaintext.
    ///
    /// The body is hashed and compressed on the blocking pool: both are CPU
    /// work, never async-worker work (I1).
    async fn prepare_without_base(self: &Arc<Self>, plan: &RequestPlan) -> DeltaPlan {
        let plaintext_len = plan.request.body.len();
        // Below the measured break-even the frame header dominates; skip the
        // round trip entirely rather than produce a frame we would discard.
        if plaintext_len < ZSTD_MIN_BODY_BYTES {
            return DeltaPlan::Identity;
        }
        let plaintext = plan.request.body.clone();
        let level = pick_body_level(plaintext_len);
        let encoded = tokio::task::spawn_blocking(move || compress(&plaintext, level)).await;
        match encoded {
            Ok(Ok(encoded)) => DeltaPlan::without_base(plaintext_len, Some(Bytes::from(encoded))),
            // A compression failure is not fatal: the request goes out as
            // identity, exactly as it did before this fallback existed.
            _ => DeltaPlan::Identity,
        }
    }

    /// Picks a delta base and encodes the body, falling back to plain zstd.
    ///
    /// Three outcomes, in order: `Delta` when a base is picked and dcz2 encodes,
    /// `Zstd` when no base can serve the body but plain zstd still shrinks it,
    /// and `Identity` otherwise. A `DELTA_MISS` re-issue uses
    /// [`Engine::prepare_without_base`] directly, because the base it just
    /// forgot must not be picked again.
    async fn prepare_delta(self: &Arc<Self>, plan: &RequestPlan, record: &mut Record) -> DeltaPlan {
        let Some(history) = self.history.as_ref().cloned() else {
            return self.prepare_without_base(plan).await;
        };
        let probe = plan.request.body.clone();
        let picked = tokio::task::spawn_blocking(move || history.pick(&probe)).await;

        let Some(PickedBase {
            id,
            body: base,
            reused_bytes,
        }) = picked.ok().flatten()
        else {
            return self.prepare_without_base(plan).await;
        };

        let plaintext = plan.request.body.clone();
        let level_len = plaintext.len();
        let encoded = tokio::task::spawn_blocking(move || {
            encode_dcz2(&plaintext, &base, pick_delta_level(level_len))
        })
        .await;
        match encoded {
            Ok(Ok(encoded)) => {
                record.delta_reused_bytes = reused_bytes as u64;
                DeltaPlan::Delta {
                    body: Bytes::from(encoded),
                    base_id: id,
                    reused_bytes,
                }
            }
            // An encoder failure (an empty base, for example) is not fatal:
            // the body falls back to plain zstd.
            _ => self.prepare_without_base(plan).await,
        }
    }

    /// Drops a rejected base so the next pick cannot select it again.
    async fn forget_delta(self: &Arc<Self>, delta: &DeltaPlan) {
        let DeltaPlan::Delta { base_id, .. } = delta else {
            return;
        };
        let Some(history) = self.history.as_ref().cloned() else {
            return;
        };
        let base_id = *base_id;
        let _ = tokio::task::spawn_blocking(move || history.forget(&base_id)).await;
    }

    /// Stores the completed plaintext body as a future delta base.
    ///
    /// Detached on purpose: the response is already complete, so a cache
    /// write must not extend the request (or keep the downstream body open).
    /// Dropping the `JoinHandle` does not cancel the blocking task; the write
    /// runs on the blocking pool, never on an async worker (I1). `remember`
    /// is idempotent, so a body that already was this request's base is not
    /// written twice.
    fn remember(self: &Arc<Self>, plan: &RequestPlan) {
        let Some(history) = self.history.as_ref().cloned() else {
            return;
        };
        // `DiskHistory::remember` is already idempotent: it hashes the body and
        // returns early when that id is in its index. Deduping here on top of
        // that was a mistake — the earlier version inserted the id into a
        // `HashSet` *before* the write was attempted and never removed it, so a
        // missed write was never retried by later requests for the same body.
        // Content-addressed storage plus the store's own idempotency is enough;
        // the extra queue traffic is what the store was built to absorb.
        let body = plan.request.body.clone();
        drop(tokio::task::spawn_blocking(move || history.remember(&body)));
    }

    async fn fail(
        &self,
        mut record: Record,
        head: Option<tokio::sync::oneshot::Sender<HeadInfo>>,
        body: &BodySender,
    ) -> Outcome {
        if record.err.is_empty() {
            record.err = "no route could complete the request".to_owned();
            record.err_hint = String::new();
        }
        record.status = 502;
        match head {
            // Nothing reached the downstream yet, so a real 502 with an empty
            // body is still possible. The body channel closes normally when
            // the engine returns, which keeps the status intact.
            Some(sender) => {
                let _ = sender.send(HeadInfo {
                    status: 502,
                    headers: r9842_wire::Headers::new(),
                    encoding: "identity",
                });
            }
            // The head was already delivered; the only honest signal left is an
            // aborted body.
            None => {
                let _ = body.send(Err(StreamError::new(record.err.clone()))).await;
            }
        }
        self.sink.emit(Event::Failed {
            record: record.clone(),
        });
        Outcome {
            record,
            completed: false,
        }
    }

    async fn abort(&self, mut record: Record, body: &BodySender) -> Outcome {
        if record.err.is_empty() {
            record.err = "tunnel exchange failed".to_owned();
            record.err_hint = String::new();
        }
        let _ = body.send(Err(StreamError::new(record.err.clone()))).await;
        self.sink.emit(Event::Failed {
            record: record.clone(),
        });
        Outcome {
            record,
            completed: false,
        }
    }
}

/// The body actually sent on the tunnel for one request.
#[derive(Debug, Clone)]
enum DeltaPlan {
    /// Send the plaintext body unchanged.
    Identity,
    /// Send the plaintext body as a plain zstd frame, no dictionary.
    ///
    /// This is the no-base fallback: a dcz2 delta needs a base and a server
    /// that negotiated `DELTA`, but plain zstd needs neither. It is the
    /// existing `RequestEncoding::Zstd` wire value, not a new protocol.
    Zstd {
        /// Encoded zstd frame (CRC on, no dictionary).
        body: Bytes,
    },
    /// Send the plaintext body as a dcz2 delta against `base_id`.
    Delta {
        /// Encoded dcz2 payload (header + one zstd frame).
        body: Bytes,
        /// Base body id carried on the wire.
        base_id: BaseId,
        /// Bytes of the base covered by block hits.
        reused_bytes: usize,
    },
}

impl DeltaPlan {
    /// The no-base plan: plain zstd when it actually shrinks the body, else
    /// identity.
    ///
    /// `encoded` is what [`compress`] produced for the body, or `None` when
    /// the body is below [`ZSTD_MIN_BODY_BYTES`] (no encode was attempted).
    ///
    /// Two separate reasons to stay identity, both deliberate:
    ///
    /// - the body is shorter than the measured break-even, where the ~13–14 B
    ///   frame header dominates and a high-entropy body can grow;
    /// - the encoder returned bytes no smaller than the plaintext, which is
    ///   the only situation a size threshold cannot predict.
    ///
    /// Anything else means the tunnel would carry fewer bytes, so zstd wins.
    fn without_base(plaintext_len: usize, encoded: Option<Bytes>) -> DeltaPlan {
        match encoded {
            Some(body) if body.len() < plaintext_len => Self::Zstd { body },
            _ => Self::Identity,
        }
    }

    /// Whether this plan can only be written to a peer that negotiated `DELTA`.
    ///
    /// Only `Delta` is gated. `Zstd` and `Identity` are both decodable by any
    /// v3 peer, so they need no re-plan.
    fn needs_delta(&self) -> bool {
        matches!(self, Self::Delta { .. })
    }

    fn encoding(&self) -> RequestEncoding {
        match self {
            Self::Identity => RequestEncoding::Identity,
            Self::Zstd { .. } => RequestEncoding::Zstd,
            Self::Delta { .. } => RequestEncoding::Dcz2,
        }
    }

    fn base_id(&self) -> Option<BaseId> {
        match self {
            Self::Identity | Self::Zstd { .. } => None,
            Self::Delta { base_id, .. } => Some(*base_id),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Zstd { .. } => "zstd",
            Self::Delta { .. } => "dcz2",
        }
    }

    /// Body bytes for a `REQUEST`; the identity plan copies the plan body.
    ///
    /// The `clone()` is a real allocation and a full `memcpy` of the request
    /// body on every identity request — at the 32 MiB bound that is 32 MiB
    /// copied per request, and the copy is what makes the frame buffer
    /// independent of the normalized body's lifetime. **The CPU cost of that
    /// copy for a large body is measured in issue `#7`, cells C/D** (the
    /// memory-retention benchmark matrix) — read that figure before deciding
    /// whether this is worth optimising away; do not re-measure it here.
    fn body(&self, plan: &RequestPlan) -> Bytes {
        match self {
            Self::Identity => Bytes::copy_from_slice(&plan.request.body),
            Self::Zstd { body } => body.clone(),
            Self::Delta { body, .. } => body.clone(),
        }
    }

    /// Route-estimation figure for this plan: the exact body bytes this plan
    /// writes on the tunnel.
    ///
    /// `Zstd` and `Delta` are already encoded before route selection, so their
    /// transmitted size is known (`body.len()`) and must not be replaced by the
    /// plaintext-based `ESTIMATE_RATIO` heuristic. For `Delta` that heuristic
    /// priced `0.2 × (plaintext − reused)`, which for a 1.8 MB body whose dcz2
    /// payload is ~1 KB overpriced the tunnel by orders of magnitude and made
    /// the plaintext HTTPS service line look cheaper. `Identity` sends the
    /// plaintext unchanged, so its tunnel size is the plaintext length.
    fn estimate(&self, plan: &RequestPlan) -> u64 {
        match self {
            Self::Identity => plan.request.body.len() as u64,
            Self::Zstd { body } => (body.len() as u64).max(1),
            Self::Delta { body, .. } => (body.len() as u64).max(1),
        }
    }
}

/// Builds the route-quality observation from the final attempt record.
///
/// The bandwidth sample uses the measured payload-transfer phase:
/// - tunnel routes: request-write time plus response-body download time, with
///   bytes up+down (both halves are measured separately from the head wait);
/// - HTTPS service: hyper exposes only request-to-response-head as one phase
///   (`ms_head_wait`, which includes request upload and origin think time);
///   for a service route the transfer phase is that phase plus download time,
///   because a service request carries its full plaintext body and omitting
///   upload would make a 2 MB upload look like a fast narrow-response line.
///   For a small request/response pair the same phase is retained as fixed
///   latency; for a large pair it is transfer time and connect remains
///   excluded.
///
/// The latency component is only reported for small request/response pairs:
/// for a large body the request-to-head time includes body upload and cannot
/// be treated as fixed route latency.
fn route_observation(record: &Record, elapsed: Duration, service: bool) -> RouteObservation {
    let small = record.up_raw <= SMALL_RESPONSE_BYTES && record.down_raw <= SMALL_RESPONSE_BYTES;
    let first_byte_ms = record.ms_head_wait;
    let latency = if small && first_byte_ms > 0 {
        Some(Duration::from_millis(first_byte_ms))
    } else {
        None
    };
    let bytes = record.up_wire.saturating_add(record.down_wire);
    let transfer_ms = if service {
        record.ms_head_wait.saturating_add(record.ms_download)
    } else {
        record.ms_send.saturating_add(record.ms_download)
    };
    let transfer = (transfer_ms > 0).then(|| Duration::from_millis(transfer_ms));
    RouteObservation {
        bytes,
        elapsed,
        connect: Duration::from_millis(record.ms_connect),
        transfer,
        latency,
    }
}

/// Converts a Duration to saturating milliseconds for record fields.
fn duration_ms(for_time: Duration) -> u64 {
    u64::try_from(for_time.as_millis()).unwrap_or(u64::MAX)
}

/// The wire encoding as the string this client records and displays.
///
/// This name reaches the GUI: `Record::response_encoding` becomes
/// `RecordView.responseEncoding` (via `apps/gui/ext/reply9842-native`), which
/// is what the request row shows and what the health card counts replays
/// from. So it must be a distinct string for every encoding — folding
/// `Replay` into `"identity"` would erase the one fact the client can now see,
/// and the card would go back to reporting replay counts it does not have.
fn encoding_name(encoding: r9842_wire::ResponseEncoding) -> &'static str {
    match encoding {
        r9842_wire::ResponseEncoding::Zstd => "zstd",
        r9842_wire::ResponseEncoding::Replay => "replay",
        _ => "identity",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_constants_match_the_specification() {
        assert_eq!(MAX_RESUME_ATTEMPTS, 3);
        assert_eq!(RESUME_BACKOFF, Duration::from_millis(300));
        assert_eq!(RequestFlags::RESUME_ENABLED.bits(), 0x02);
        assert_eq!(RequestFlags::ACCEPT_DOWN_ZSTD.bits(), 0x01);
        assert_eq!(ResumeFlags::ACCEPT_DOWN_ZSTD.bits(), 0x01);
    }

    /// An engine with no history store, i.e. the `history_dir`-missing state a
    /// request sees when the delta layer has nothing to pick from.
    ///
    /// `prepare_without_base` never touches the pools, policy or sink, so the
    /// stubs only have to be constructible; the route is a real direct one so
    /// `RoutePolicy::new` accepts it.
    fn test_engine_without_history() -> Arc<Engine> {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        use crate::config::{Config, RouteConfig};

        let route = RouteConfig::direct("unit-route", "127.0.0.1:9");
        let cfg = Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            server: route.server.clone(),
            server_name: Some("localhost".to_owned()),
            auth_token: None,
            local_api_key: None,
            transport: crate::config::TransportKind::Tcp,
            features: crate::config::FeaturePolicy::delta_only(),
            history_dir: std::path::PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: vec![route.clone()],
            inject_headers: Vec::new(),
            secrets: Arc::new(|| None),
        };
        let policy = Arc::new(RoutePolicy::new(&[route]).expect("policy builds"));
        Arc::new(Engine {
            config: Arc::new(cfg),
            policy,
            pools: vec![crate::tunnel::RoutePool::with_limits(
                1,
                std::time::Duration::from_millis(150),
            )],
            sink: Arc::new(crate::NoopSink),
            history: None,
            request_ids: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        })
    }

    #[test]
    fn encoding_names() {
        assert_eq!(
            encoding_name(r9842_wire::ResponseEncoding::Identity),
            "identity"
        );
        assert_eq!(encoding_name(r9842_wire::ResponseEncoding::Zstd), "zstd");
        // Distinct, not folded into "identity": the GUI counts replays by
        // this string, and the whole point of the `Replay` byte is that a
        // client can finally tell a served replay from a fresh call.
        assert_eq!(
            encoding_name(r9842_wire::ResponseEncoding::Replay),
            "replay"
        );
    }

    #[test]
    fn delta_plan_reports_identity_and_delta() {
        let plan = RequestPlan::build_reusing(
            NormalizedRequest {
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: r9842_wire::Headers::new(),
                body: vec![b'a'; 8192],
                content_type: None,
            },
            4096,
        )
        .expect("plan builds");
        assert_eq!(DeltaPlan::Identity.name(), "identity");
        assert_eq!(DeltaPlan::Identity.encoding(), RequestEncoding::Identity);
        assert_eq!(DeltaPlan::Identity.base_id(), None);
        assert_eq!(plan.request.body.len(), 8192);
        // Identity sends the plaintext unchanged: its tunnel size is the body.
        assert_eq!(DeltaPlan::Identity.estimate(&plan), 8192);
        let encoded = DeltaPlan::Delta {
            body: Bytes::from_static(b"x"),
            base_id: BaseId::hash(b"base"),
            reused_bytes: 4096,
        };
        assert_eq!(encoded.name(), "dcz2");
        assert_eq!(encoded.encoding(), RequestEncoding::Dcz2);
        assert_eq!(encoded.base_id(), Some(BaseId::hash(b"base")));
        // The encoded payload is the wire size; `reused_bytes` no longer
        // re-prices it through the plaintext ratio.
        assert_eq!(encoded.estimate(&plan), 1);
    }

    /// Reproduces the route-selection defect behind excessive HTTPS-direct
    /// rows: a delta hit was priced by `0.2 × (plaintext − reused)` instead of
    /// the encoded `body.len()`. The 1.8 MB / 300 KB-reuse / 1 KB-dcz2 shape
    /// made the tunnel look ~300× larger than it really was.
    #[test]
    fn delta_plan_estimate_uses_actual_encoded_size_not_plaintext_ratio() {
        let plaintext_len = 1_800_000usize;
        let reused = 300_000usize;
        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body: vec![b'a'; plaintext_len],
            content_type: None,
        })
        .expect("plan builds");
        let encoded_len = 1_024usize;
        let delta = DeltaPlan::Delta {
            body: Bytes::from(vec![0u8; encoded_len]),
            base_id: BaseId::hash(b"base"),
            reused_bytes: reused,
        };
        assert_eq!(
            delta.estimate(&plan),
            encoded_len as u64,
            "the already-encoded dcz2 body is the wire figure"
        );
        // The old ratio estimate would have been 300 000 bytes.
        assert_eq!(RoutePolicy::estimate_bytes(plaintext_len, reused), 300_000);
        assert!(delta.estimate(&plan) < RoutePolicy::estimate_bytes(plaintext_len, reused));
        assert_eq!(
            DeltaPlan::Identity.estimate(&plan),
            plaintext_len as u64,
            "identity writes the plaintext, not 20% of it"
        );
    }

    /// Delta encoding uses the delta-specific level policy (`PickDeltaLevel`:
    /// L9 for bodies up to 8 MiB), not the plain-body policy (`PickLevel`:
    /// L19 for bodies up to 2 MiB). The Go reference measured 1.86 MB at L19
    /// as 1.51 s / ~84 MB encoder memory versus 0.01 s / ~24 MB at L9; using
    /// the body level for dcz2 is the CPU spike under concurrent requests.
    #[tokio::test]
    async fn delta_encoding_uses_pick_delta_level_not_plain_body_level() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        use r9842_codec::{encode_dcz2, pick_body_level, pick_delta_level};

        use crate::config::{Config, FeaturePolicy, RouteConfig};

        let dir = tempfile::tempdir().expect("temp dir");
        let budget = 64 * 1024 * 1024;
        let history =
            Arc::new(DiskHistory::open(dir.path().to_path_buf(), budget).expect("history"));

        // A pseudo-random but text-like base, plus a distinct fresh tail so
        // the compressed payload depends on the zstd level (dictionary hits
        // alone are level-independent).
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut base = Vec::with_capacity(300 * 1024);
        while base.len() < 300 * 1024 {
            let value = next();
            for byte in value.to_le_bytes() {
                base.push(b'a' + (byte % 26));
            }
        }
        base.truncate(300 * 1024);
        history.remember(&base);

        let mut body = base.clone();
        let mut fresh_state = 0x9e37_79b9_7f4a_7c15u64;
        while body.len() < base.len() + 80 * 1024 {
            fresh_state ^= fresh_state << 13;
            fresh_state ^= fresh_state >> 7;
            fresh_state ^= fresh_state << 17;
            for byte in fresh_state.to_le_bytes() {
                body.push(b'A' + (byte % 26));
            }
        }
        body.truncate(base.len() + 80 * 1024);

        let route = RouteConfig::direct("unit-route", "127.0.0.1:9");
        let cfg = Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            server: route.server.clone(),
            server_name: Some("localhost".to_owned()),
            auth_token: None,
            local_api_key: None,
            transport: crate::config::TransportKind::Tcp,
            features: FeaturePolicy::delta_only(),
            history_dir: dir.path().to_path_buf(),
            history_bytes: budget,
            local_addr: None,
            routes: vec![route.clone()],
            inject_headers: Vec::new(),
            secrets: Arc::new(|| None),
        };
        let policy = Arc::new(RoutePolicy::new(&[route]).expect("policy builds"));
        let engine = Arc::new(Engine {
            config: Arc::new(cfg),
            policy,
            pools: vec![crate::tunnel::RoutePool::with_limits(
                1,
                std::time::Duration::from_millis(150),
            )],
            sink: Arc::new(crate::NoopSink),
            history: Some(history),
            request_ids: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });
        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body: body.clone(),
            content_type: None,
        })
        .expect("plan builds");

        let mut record = Record::default();
        let delta = engine.prepare_delta(&plan, &mut record).await;
        let DeltaPlan::Delta {
            body: payload,
            reused_bytes,
            ..
        } = delta
        else {
            panic!("expected a delta hit, got {delta:?}");
        };
        assert!(reused_bytes > 0, "the base must cover the repeated prefix");
        assert_eq!(
            record.delta_reused_bytes, reused_bytes as u64,
            "the record reports the reuse the plan was built from"
        );

        let expected =
            encode_dcz2(&body, &base, pick_delta_level(body.len())).expect("encode at delta level");
        let at_body_level =
            encode_dcz2(&body, &base, pick_body_level(body.len())).expect("encode at body level");
        assert_eq!(pick_delta_level(body.len()), r9842_codec::Level::Better);
        assert_eq!(pick_body_level(body.len()), r9842_codec::Level::Best);
        assert!(
            expected != at_body_level,
            "fixture must produce distinguishable payloads at L9 vs L19"
        );
        assert!(
            payload.as_ref() == expected.as_slice(),
            "the engine must encode dcz2 at PickDeltaLevel (L9), not PickLevel (L19): \
             got {} bytes, expected {} bytes (L19 would be {} bytes)",
            payload.len(),
            expected.len(),
            at_body_level.len()
        );
    }

    /// End-to-end arithmetic reproduction of the "HTTPS 直连 still frequent"
    /// observation: feed the policy the same fit samples the real client made
    /// (tunnel moves compressed bytes, service moves plaintext) and rank with
    /// `DeltaPlan::estimate(&plan)` for a 1.8 MB body whose dcz2 payload is
    /// 1 KB. The old ratio estimate was 300 KB and lost to service; the actual
    /// encoded size wins for the tunnel.
    #[test]
    fn delta_plan_estimate_and_policy_pick_tunnel_over_https_direct() {
        use std::time::Duration;

        use crate::config::RouteConfig;
        use crate::route::{RouteObservation, RoutePolicy};

        let direct = RouteConfig::direct("IP 直连", "118.26.39.57:8444");
        let service = RouteConfig::service("HTTPS 直连", "magpie.aiweb.xin:443");
        let policy = RoutePolicy::new(&[direct, service]).expect("policy builds");
        // Three equal-size observations per route exercise the robust mean
        // throughput fallback: tunnel ~40 KB wire per 3 s, service ~1.85 MB
        // plaintext per 5 s (the shapes in the client log).
        for _ in 0..3 {
            policy.observe_observation(
                0,
                RouteObservation {
                    bytes: 40_000,
                    elapsed: Duration::from_millis(3_000),
                    connect: Duration::ZERO,
                    transfer: Some(Duration::from_millis(3_000)),
                    latency: None,
                },
            );
            policy.observe_observation(
                1,
                RouteObservation {
                    bytes: 1_850_000,
                    elapsed: Duration::from_millis(5_000),
                    connect: Duration::ZERO,
                    transfer: Some(Duration::from_millis(5_000)),
                    latency: None,
                },
            );
        }
        let plaintext_len = 1_800_000usize;
        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body: vec![b'a'; plaintext_len],
            content_type: None,
        })
        .expect("plan builds");
        let delta = DeltaPlan::Delta {
            body: Bytes::from(vec![0u8; 1_024]),
            base_id: BaseId::hash(b"base"),
            reused_bytes: 300_000,
        };
        let choice = policy
            .pick_with_sizes(delta.estimate(&plan), plaintext_len as u64, &[])
            .expect("picks");
        assert_eq!(choice.route_id, "IP 直连", "{choice:?}");
        policy.release_reserved(choice.index, choice.reservation_id);

        // The pre-fix figure for this exact request was 0.2 × (1.8 MB − 300 KB)
        // = 300 KB, which this same fitted policy sends to HTTPS direct.
        let legacy = RoutePolicy::estimate_bytes(plaintext_len, 300_000);
        assert_eq!(legacy, 300_000);
        let wrong = policy
            .pick_with_sizes(legacy, plaintext_len as u64, &[])
            .expect("picks");
        assert_eq!(
            wrong.route_id, "HTTPS 直连",
            "the ratio estimate is the arithmetic cause of service winning: {wrong:?}"
        );
        policy.release_reserved(wrong.index, wrong.reservation_id);
    }

    /// A base hit keeps the dcz2 payload, its `Dcz2` encoding and its base id.
    ///
    /// This is the regression guard for `#9` item 1: adding a plain-zstd fallback
    /// must not change what a *hit* sends. `needs_delta` is what `exchange` uses
    /// to decide whether a no-`DELTA` peer forces a re-encode, so a hit must
    /// answer `true` and a miss (`Zstd`) must answer `false`.
    #[test]
    fn delta_hit_still_sends_dcz2_with_its_base() {
        let hit = DeltaPlan::Delta {
            body: Bytes::from_static(b"dcz2-payload"),
            base_id: BaseId::hash(b"base"),
            reused_bytes: 4096,
        };
        assert_eq!(hit.encoding(), RequestEncoding::Dcz2);
        assert_eq!(hit.base_id(), Some(BaseId::hash(b"base")));
        assert_eq!(hit.name(), "dcz2");
        assert!(hit.needs_delta(), "a base hit can only go to a DELTA peer");

        let miss = DeltaPlan::Zstd {
            body: Bytes::from_static(b"frame"),
        };
        assert!(!miss.needs_delta(), "plain zstd needs no DELTA negotiation");
        assert!(!DeltaPlan::Identity.needs_delta());
    }

    /// The no-base plan picks zstd only when the frame is strictly smaller.
    ///
    /// Three outcomes are pinned here, and each is a distinct reason, not a
    /// threshold coincidence:
    ///
    /// - a frame smaller than the plaintext → `Zstd` (the tunnel moves less);
    /// - no frame at all (body under [`ZSTD_MIN_BODY_BYTES`], untested here but
    ///   modelled by `None`) → `Identity`;
    /// - a frame no smaller than the plaintext (incompressible body) →
    ///   `Identity`, because sending it would grow the upload.
    #[test]
    fn without_base_falls_back_to_identity_when_zstd_is_not_smaller() {
        let zstd = DeltaPlan::without_base(4096, Some(Bytes::from_static(&[0u8; 100][..])));
        assert_eq!(zstd.encoding(), RequestEncoding::Zstd);
        assert_eq!(zstd.name(), "zstd");
        assert_eq!(zstd.base_id(), None, "a zstd plan carries no base");

        // Same-sized frame: no gain, so the plaintext is the honest choice.
        let same = DeltaPlan::without_base(100, Some(Bytes::from_static(&[0u8; 100][..])));
        assert_eq!(same.encoding(), RequestEncoding::Identity);

        // Larger frame (random bytes plus the frame header): must not be used.
        let larger = DeltaPlan::without_base(4096, Some(Bytes::from_static(&[0u8; 4110][..])));
        assert_eq!(larger.encoding(), RequestEncoding::Identity);

        // No encode attempted at all.
        assert_eq!(
            DeltaPlan::without_base(16, None).encoding(),
            RequestEncoding::Identity
        );
    }

    /// A body below the measured threshold is never encoded.
    ///
    /// The threshold is a real bound with a real reason
    /// ([`ZSTD_MIN_BODY_BYTES`]: the ~13–14 B frame header dominates and a
    /// high-entropy body can grow), so the engine must not spend a round trip
    /// to discover that. This exercises the decision through
    /// [`Engine::prepare_without_base`], which short-circuits before any
    /// `spawn_blocking`.
    #[tokio::test]
    async fn a_body_below_the_threshold_stays_identity() {
        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body: vec![b'x'; ZSTD_MIN_BODY_BYTES - 1],
            content_type: None,
        })
        .expect("plan builds");
        assert_eq!(plan.request.body.len(), 255);
        // The threshold is not reachable in any other way: the engine has no
        // history here, so this is the same path a fresh client takes.
        let engine = test_engine_without_history();
        assert_eq!(
            engine.prepare_without_base(&plan).await.encoding(),
            RequestEncoding::Identity,
            "a 255-byte body must not be zstd-encoded"
        );

        // One byte over the bound is encoded, and must shrink: the fixture is
        // repetitive JSON, the realistic shape this threshold was measured on.
        let mut body = vec![b'{'; ZSTD_MIN_BODY_BYTES];
        body.extend_from_slice(br#""model":"claude-3","messages":[]}"#);
        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body,
            content_type: None,
        })
        .expect("plan builds");
        let at_threshold = engine.prepare_without_base(&plan).await;
        assert_eq!(at_threshold.encoding(), RequestEncoding::Zstd);
        assert!(
            at_threshold.body(&plan).len() < plan.request.body.len(),
            "the fallback frame must be smaller than its plaintext"
        );
    }

    /// A route that never completes a dial must be down-weighted after every
    /// failure, not skipped as "transient".
    ///
    /// The defect this pins: `is_transient_dial_error` classified a dial
    /// timeout as transient, so the `pool.take` error arm in [`Engine::run`]
    /// returned before `observe_failure`. A black-holed route therefore kept
    /// its untouched prior estimate, stayed the cheapest pick forever, and ate
    /// one user request per `EXPLORE_INTERVAL` at a full `DIAL_TIMEOUT` each.
    ///
    /// The fixture is a listener that accepts TCP but **never** answers HELLO
    /// (no TLS handshake, no `HELLO_ACK`), and a dial budget compressed to
    /// 150 ms so each attempt times out quickly instead of after ten seconds.
    /// Three consecutive picks must each record a failure; with the mutation
    /// (dial back in the transient list) `failure` stays at 1 because only the
    /// probe attempt was ever charged.
    #[tokio::test]
    async fn a_black_holed_route_is_downweighted_on_every_dial_timeout() {
        use std::net::SocketAddr;
        use std::sync::Arc;

        use crate::config::{Config, FeaturePolicy, RouteConfig};

        // Accepts the TCP connection and then does nothing: the client's TLS
        // handshake never completes, so every dial times out.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("black-hole listener binds");
        let addr: SocketAddr = listener.local_addr().expect("addr");
        let hold = tokio::spawn(async move {
            // Keep the socket open (never complete a handshake). The hold
            // ends when the test drops the join handle below.
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let route = RouteConfig {
            insecure: true,
            transport: crate::config::TransportKind::Tcp,
            ..RouteConfig::direct("black-hole", format!("127.0.0.1:{}", addr.port()))
        };
        let cfg = Config {
            listen: SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0),
            server: route.server.clone(),
            server_name: Some("localhost".to_owned()),
            auth_token: None,
            local_api_key: None,
            transport: crate::config::TransportKind::Tcp,
            features: FeaturePolicy::plain(),
            history_dir: std::path::PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: vec![route.clone()],
            inject_headers: Vec::new(),
            secrets: Arc::new(|| None),
        };
        let policy = Arc::new(crate::RoutePolicy::new(&[route]).expect("policy builds"));
        let engine = Arc::new(Engine {
            config: Arc::new(cfg.clone()),
            policy: Arc::clone(&policy),
            // A 150 ms budget: the real `DIAL_TIMEOUT` is 10 s, which would
            // make this test take 30 s. The classification under test is
            // independent of the budget's size.
            pools: vec![crate::tunnel::RoutePool::with_limits(
                1,
                std::time::Duration::from_millis(150),
            )],
            sink: Arc::new(crate::NoopSink),
            history: None,
            request_ids: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });

        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body: vec![b'a'; 64],
            content_type: None,
        })
        .expect("plan builds");

        // Three sequential picks. The route is unproven, so `pick` takes the
        // explore path only on the first one; the other two compare estimates.
        // Either way the request must end in a 502 and a recorded failure.
        let mut observed = Vec::new();
        for index in 0..3u64 {
            let (head_tx, head_rx) = tokio::sync::oneshot::channel();
            let (body_tx, _body_rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, crate::StreamError>>(1);
            let request_id = engine.next_request_id();
            let outcome = Arc::clone(&engine)
                .run(plan_ref(&plan), request_id, head_tx, body_tx)
                .await;
            assert!(!outcome.completed, "attempt {index}: no dial can succeed");
            assert_eq!(
                outcome.record.status, 502,
                "attempt {index}: {:?}",
                outcome.record
            );
            // The head carries the 502, so the downstream sees a real status
            // rather than a reset connection.
            let head = head_rx.await.expect("head delivered");
            assert_eq!(head.status, 502, "attempt {index}");
            observed.push(policy.snapshots()[0].failure);
        }

        // Every attempt recorded exactly one failure, so `failure` climbs
        // 1 → 2 → 3. Under the defect the first attempt was charged (the
        // pipeline records the failure for non-transient errors), but a dial
        // timeout returned early and never reached `observe_failure`, so the
        // count froze at 1.
        assert_eq!(
            observed,
            vec![1, 2, 3],
            "each dial timeout must charge the route exactly once; a frozen \
             count means the timeout was treated as transient again"
        );
        assert_eq!(policy.failures(0), 3, "consecutive failures accumulate");
        // And the route is no longer the cheapest pick on its prior: with one
        // route the pick still returns it, but the policy's own count proves
        // the down-weighting input moved.
        assert_eq!(
            policy.snapshots()[0].consecutive_failures,
            3,
            "the down-weighting input must see every failure"
        );

        hold.abort();
        let _ = hold.await;
    }

    /// A failed black-holed route must be **excluded** for this request, so the
    /// next route is dialed.
    ///
    /// `excluded` is internal to [`Engine::run`], so the assertion is indirect
    /// and observable: two black-holed listeners, each counting accepted
    /// sockets. Under the defect the first route's dial timeout was returned as
    /// `fail(...)` immediately, the second route was never dialed (accept count
    /// 0), and the request 502'd after one timeout. With the fix the first
    /// route is down-weighted and excluded, and the loop dials the second.
    #[tokio::test]
    async fn a_black_holed_route_is_excluded_so_the_next_route_is_dialed() {
        use std::net::SocketAddr;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        use crate::config::{Config, FeaturePolicy, RouteConfig};

        async fn black_hole() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("black-hole listener binds");
            let addr = listener.local_addr().expect("addr");
            let accepts = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&accepts);
            let hold = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    held.push(stream);
                }
            });
            (addr, accepts, hold)
        }

        let (first_addr, first_accepts, first_hold) = black_hole().await;
        let (second_addr, second_accepts, second_hold) = black_hole().await;

        let routes = vec![
            RouteConfig {
                insecure: true,
                transport: crate::config::TransportKind::Tcp,
                ..RouteConfig::direct("black-hole-1", format!("127.0.0.1:{}", first_addr.port()))
            },
            RouteConfig {
                insecure: true,
                transport: crate::config::TransportKind::Tcp,
                ..RouteConfig::direct("black-hole-2", format!("127.0.0.1:{}", second_addr.port()))
            },
        ];
        let cfg = Config {
            listen: SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0),
            server: routes[0].server.clone(),
            server_name: Some("localhost".to_owned()),
            auth_token: None,
            local_api_key: None,
            transport: crate::config::TransportKind::Tcp,
            features: FeaturePolicy::plain(),
            history_dir: std::path::PathBuf::new(),
            history_bytes: 0,
            local_addr: None,
            routes: routes.clone(),
            inject_headers: Vec::new(),
            secrets: Arc::new(|| None),
        };
        let policy = Arc::new(crate::RoutePolicy::new(&routes).expect("policy builds"));
        let engine = Arc::new(Engine {
            config: Arc::new(cfg),
            policy: Arc::clone(&policy),
            pools: vec![
                crate::tunnel::RoutePool::with_limits(1, std::time::Duration::from_millis(150)),
                crate::tunnel::RoutePool::with_limits(1, std::time::Duration::from_millis(150)),
            ],
            sink: Arc::new(crate::NoopSink),
            history: None,
            request_ids: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });

        let plan = RequestPlan::build(NormalizedRequest {
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            headers: r9842_wire::Headers::new(),
            body: vec![b'a'; 64],
            content_type: None,
        })
        .expect("plan builds");

        let (head_tx, head_rx) = tokio::sync::oneshot::channel();
        let (body_tx, _body_rx) =
            tokio::sync::mpsc::channel::<Result<Bytes, crate::StreamError>>(1);
        let request_id = engine.next_request_id();
        let outcome = Arc::clone(&engine)
            .run(plan, request_id, head_tx, body_tx)
            .await;
        assert_eq!(outcome.record.status, 502, "{:?}", outcome.record);
        let head = head_rx.await.expect("head delivered");
        assert_eq!(head.status, 502);

        // Both routes were dialed: the first failed and was excluded, which is
        // the only way the second is reached. Under the defect the second
        // accepts nothing.
        assert!(
            first_accepts.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the first (cheapest-prior) route must be tried first"
        );
        assert!(
            second_accepts.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the second route must be reached after the first is excluded; \
             it was never dialed, so the dial timeout took the transient path"
        );
        assert_eq!(
            policy.failures(0),
            1,
            "the first route's timeout must be recorded as a failure"
        );
        assert_eq!(
            policy.failures(1),
            1,
            "the second route's timeout must be recorded as a failure too"
        );

        first_hold.abort();
        let _ = first_hold.await;
        second_hold.abort();
        let _ = second_hold.await;
    }

    /// Borrowed `RequestPlan` for a repeated run: `run` consumes the plan, and
    /// the loop above needs the same request each time.
    fn plan_ref(plan: &RequestPlan) -> RequestPlan {
        RequestPlan {
            request: NormalizedRequest {
                method: plan.request.method.clone(),
                path: plan.request.path.clone(),
                headers: plan.request.headers.clone(),
                body: plan.request.body.clone(),
                content_type: plan.request.content_type.clone(),
            },
            idem_key: plan.idem_key,
            result_id: plan.result_id,
            estimated_bytes: plan.estimated_bytes,
        }
    }
}
