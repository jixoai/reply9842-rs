//! Request lifecycle state machine.
//!
//! ```text
//!                    ┌───────────────────────────► 502 (nothing written downstream)
//!                    │
//! Pick base ─► Encode ─► Request ─► Head ─► Streaming ─► Completed ─► remember
//!                          │          │
//!                          │          ├─ tunnel error ─► RESUME (same route, from = bytes written downstream)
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
//! - a resume reconnect always returns to the **same route**; a full re-issue
//!   after `DELTA_MISS` may pick another route because the re-encoded size
//!   differs;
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
//! The delta layer needs a picked base; when no base matches (new body, empty
//! history, history unavailable) the request simply goes out as identity. A
//! `DELTA_MISS` re-issues identity and forgets the base the server rejected.
//! `Auto` is a Phase 1 no-op for the two data layers (the traffic classifier
//! has not landed): it behaves like `Off`.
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
use r9842_codec::{BaseId, encode_dcz2, pick_body_level};
use r9842_history::{DiskHistory, PickedBase};
use r9842_wire::{RequestEncoding, RequestFlags, ResumeFlags};
use tokio::sync::mpsc;

use crate::config::{Config, FeatureSwitch};
use crate::error::{
    ClientError, SessionError, SessionErrorExt, StreamError, retryable_before_head,
};
use crate::events::{Event, EventSink, Record, unix_millis};
use crate::idem::{IdemMaterial, derive};
use crate::normalize::NormalizedRequest;
use crate::route::RoutePolicy;
use crate::session::{DEFAULT_HEAD_TIMEOUT, RequestSpec, ResumeOutcome, ResumeSpec};
use crate::tunnel::{Leased, RoutePool, is_transient_dial_error};

/// Maximum resume attempts per request (`docs/wire-v3.md` §9).
pub const MAX_RESUME_ATTEMPTS: u8 = 3;
/// Backoff base between resume attempts.
pub const RESUME_BACKOFF: Duration = Duration::from_millis(300);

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
    /// Estimated tunnel bytes used for route selection with no history reuse.
    pub estimated_bytes: u64,
}

impl RequestPlan {
    /// Derives the plan from a normalized request.
    ///
    /// `reused_bytes` is the base-history contribution for the route estimate;
    /// planning happens before the base is picked, so the plan carries the
    /// no-reuse figure and the delta layer recomputes the estimate once a base
    /// is known.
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
            let choice = match self.policy.pick(delta.estimate(&plan), &excluded) {
                Ok(choice) => choice,
                Err(error) => {
                    record.err = error.to_string();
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
                    record.err = format!("route `{}` is not configured", choice.route_id);
                    return self.fail(record, head, &body).await;
                }
            };
            let Some(pool) = self.pools.get(choice.index) else {
                record.err = "route pool index out of range".to_owned();
                return self.fail(record, head, &body).await;
            };

            let mut lease = match pool.take(&route, &self.config, DEFAULT_HEAD_TIMEOUT).await {
                Ok(lease) => lease,
                Err(error) => {
                    record.err = error.summary();
                    // A *local* shortage (`EADDRNOTAVAIL`/`EADDRINUSE`, or a
                    // `pool wait` timeout from slot saturation) says nothing
                    // about the route: `RoutePool::take` already retried the
                    // same route with backoff, and failing this request
                    // without down-weighting keeps a healthy line from paying
                    // for local congestion.
                    //
                    // Anything else — a dial timeout included — is evidence
                    // about the route. `take` spent its `DIAL_TIMEOUT` budget
                    // already (up to `MAX_DIAL_ATTEMPTS`), so a timeout that
                    // still reaches here is a route that cannot complete a
                    // dial in that window. Skipping `observe_failure` there
                    // left a black-holed route at its untouched prior
                    // estimate: it stayed the cheapest pick and consumed one
                    // user request per `EXPLORE_INTERVAL` at a full dial
                    // timeout each time.
                    if is_transient_dial_error(&error) {
                        return self.fail(record, head, &body).await;
                    }
                    self.policy.observe_failure(choice.index);
                    excluded.push(choice.index);
                    if excluded.len() >= enabled_routes {
                        return self.fail(record, head, &body).await;
                    }
                    continue;
                }
            };
            record.transport = lease.transport;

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
                    self.policy.observe_success(
                        choice.index,
                        record.up_wire.saturating_add(record.down_wire),
                        started.elapsed(),
                    );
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
                    if !miss {
                        self.policy.observe_failure(choice.index);
                    }
                    record.err = error.summary();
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
                        // cannot choose it again.
                        self.forget_delta(&delta).await;
                        delta = DeltaPlan::Identity;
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
                    record.err = "downstream gone".to_owned();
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
        // the session would reject the request before it is written.
        let effective = delta.for_session(lease.session.features());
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
        record.request_encoding = effective.name();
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
        flags
    }

    fn resume_enabled(&self) -> bool {
        !matches!(self.config.features.resume, FeatureSwitch::Off)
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

    /// Continues an interrupted response on the **same route**, within the
    /// bounded attempt budget.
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
        let route = match self
            .config
            .routes
            .iter()
            .find(|route| route.id == record.route)
        {
            Some(route) => route.clone(),
            None => return Exchange::Failed(first_error, from),
        };
        let Some(pool) = self.pools.get(route_index) else {
            return Exchange::Failed(first_error, from);
        };
        let mut last_error = first_error;
        let mut offset = from;
        let mut cursor = event_id;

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
            *resume_attempts = resume_attempts.saturating_add(1);
            self.sink.emit(Event::Resumed {
                request_id,
                route: record.route.clone(),
                attempt: *resume_attempts,
                from: offset,
                event_id: cursor.clone(),
            });
            tokio::time::sleep(RESUME_BACKOFF * u32::from(*resume_attempts)).await;
            let mut lease = match pool.take(&route, &self.config, DEFAULT_HEAD_TIMEOUT).await {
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
                        ..
                    }) => {
                        // The server must retain at least everything the
                        // downstream already received; a shorter prefix means
                        // the retention is unusable for this offset.
                        if written < offset {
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
                    if !error.is_resumable() {
                        return Exchange::Failed(error, offset);
                    }
                    last_error = error;
                    continue;
                }
                ResumeStep::Miss => {
                    let _ = lease.session.cancel(resume_id, false).await;
                    lease.release(false);
                    self.sink.emit(Event::DeltaMiss {
                        request_id,
                        attempt: *resume_attempts,
                        will_reissue: false,
                    });
                    return Exchange::Failed(SessionError::ResumeMiss { request_id }, offset);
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
                    ) {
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
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    *offset = total;
                    self.sink.emit(Event::Bytes {
                        request_id: record.request_id,
                        down_raw: total,
                        down_wire: record.down_wire,
                    });
                }
                Ok(None) => {
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    return ResumeStep::Completed;
                }
                Err(error) => {
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    return ResumeStep::Failed {
                        event_id: reader.last_event_id().to_owned(),
                        error,
                    };
                }
            }
        }
    }

    /// Picks a delta base and encodes the body; identity when nothing matches.
    async fn prepare_delta(self: &Arc<Self>, plan: &RequestPlan, record: &mut Record) -> DeltaPlan {
        let Some(history) = self.history.as_ref().cloned() else {
            return DeltaPlan::Identity;
        };
        let probe = plan.request.body.clone();
        let picked = tokio::task::spawn_blocking(move || history.pick(&probe)).await;

        let Some(PickedBase {
            id,
            body: base,
            reused_bytes,
        }) = picked.ok().flatten()
        else {
            return DeltaPlan::Identity;
        };

        let plaintext = plan.request.body.clone();
        let level_len = plaintext.len();
        let encoded = tokio::task::spawn_blocking(move || {
            encode_dcz2(&plaintext, &base, pick_body_level(level_len))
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
            // the request goes out as identity.
            _ => DeltaPlan::Identity,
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
    /// Plan to use on a session with the negotiated `features`.
    ///
    /// A server that did not negotiate `DELTA` cannot decode a dcz2 body, so
    /// the request falls back to identity rather than failing.
    fn for_session(&self, features: r9842_session::Feature) -> DeltaPlan {
        match self {
            Self::Delta { .. } if !features.contains(r9842_session::Feature::DELTA) => {
                Self::Identity
            }
            other => other.clone(),
        }
    }

    fn encoding(&self) -> RequestEncoding {
        match self {
            Self::Identity => RequestEncoding::Identity,
            Self::Delta { .. } => RequestEncoding::Dcz2,
        }
    }

    fn base_id(&self) -> Option<BaseId> {
        match self {
            Self::Identity => None,
            Self::Delta { base_id, .. } => Some(*base_id),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Identity => "identity",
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
            Self::Delta { body, .. } => body.clone(),
        }
    }

    /// Route-estimation figure for this plan.
    fn estimate(&self, plan: &RequestPlan) -> u64 {
        match self {
            Self::Identity => RoutePolicy::estimate_bytes(plan.request.body.len(), 0),
            Self::Delta { reused_bytes, .. } => {
                RoutePolicy::estimate_bytes(plan.request.body.len(), *reused_bytes)
            }
        }
    }
}

fn encoding_name(encoding: r9842_wire::ResponseEncoding) -> &'static str {
    match encoding {
        r9842_wire::ResponseEncoding::Zstd => "zstd",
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

    #[test]
    fn encoding_names() {
        assert_eq!(
            encoding_name(r9842_wire::ResponseEncoding::Identity),
            "identity"
        );
        assert_eq!(encoding_name(r9842_wire::ResponseEncoding::Zstd), "zstd");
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
        // No history reuse: the established Phase 1 estimate.
        assert_eq!(DeltaPlan::Identity.estimate(&plan), 1639);
        let encoded = DeltaPlan::Delta {
            body: Bytes::from_static(b"x"),
            base_id: BaseId::hash(b"base"),
            reused_bytes: 4096,
        };
        assert_eq!(encoded.name(), "dcz2");
        assert_eq!(encoded.encoding(), RequestEncoding::Dcz2);
        assert_eq!(encoded.base_id(), Some(BaseId::hash(b"base")));
        // Half the body is reused, so the estimate halves.
        assert_eq!(encoded.estimate(&plan), 820);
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
            transport: crate::config::TransportKind::Tcp,
            features: FeaturePolicy::plain(),
            history_dir: std::path::PathBuf::new(),
            history_bytes: 0,
            routes: vec![route.clone()],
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
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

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
            transport: crate::config::TransportKind::Tcp,
            features: FeaturePolicy::plain(),
            history_dir: std::path::PathBuf::new(),
            history_bytes: 0,
            routes: routes.clone(),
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
