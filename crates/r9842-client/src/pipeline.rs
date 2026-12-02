//! Request lifecycle state machine.
//!
//! ```text
//!                    ┌───────────────────────────► 502 (nothing written downstream)
//!                    │
//! Handshake ─► Request ─► Head ─► Streaming ─► Completed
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

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use r9842_codec::BaseId;
use r9842_wire::{RequestEncoding, RequestFlags};
use tokio::sync::mpsc;

use crate::config::{Config, FeatureSwitch};
use crate::error::{ClientError, SessionError, StreamError};
use crate::events::{Event, EventSink, Record, unix_millis};
use crate::idem::{IdemMaterial, derive};
use crate::normalize::NormalizedRequest;
use crate::route::RoutePolicy;
use crate::session::{DEFAULT_HEAD_TIMEOUT, RequestSpec, ResumeOutcome, ResumeSpec};
use crate::tunnel::{Leased, RoutePool};

/// Maximum resume attempts per request (`docs/wire-v3.md` §9).
pub const MAX_RESUME_ATTEMPTS: u8 = 3;
/// Backoff base between resume attempts.
pub const RESUME_BACKOFF: Duration = Duration::from_millis(300);

/// One chunk handed to the downstream body.
pub type BodySender = mpsc::Sender<Result<Bytes, StreamError>>;

/// Response head information once the tunnel produced it.
#[derive(Debug, Clone)]
pub struct HeadInfo {
    /// Upstream status.
    pub status: u16,
    /// Filtered response headers as received on the wire.
    pub headers: r9842_wire::Headers,
    /// Body encoding declared by the head.
    pub encoding: &'static str,
}

/// Shared kernel state: config, route policy, per-route pools, event sink.
pub struct Engine {
    pub(crate) config: Arc<Config>,
    pub(crate) policy: Arc<RoutePolicy>,
    pub(crate) pools: Vec<RoutePool>,
    pub(crate) sink: Arc<dyn EventSink>,
}

/// Everything the request path derives from a normalized request.
pub struct RequestPlan {
    /// Normalized method/headers/body.
    pub request: NormalizedRequest,
    /// Idempotency key.
    pub idem_key: [u8; 32],
    /// BLAKE3 of the plaintext body.
    pub result_id: BaseId,
    /// Estimated tunnel bytes used for route selection.
    pub estimated_bytes: u64,
}

impl RequestPlan {
    /// Derives the plan from a normalized request.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::ZeroIdemKey`] if the derived key is all zero.
    pub fn build(request: NormalizedRequest) -> Result<Self, ClientError> {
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
        let estimated_bytes = RoutePolicy::estimate_bytes(request.body.len(), 0);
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
    Completed,
    /// The exchange failed; `written` is `down_raw` at failure time.
    Failed(SessionError, u64),
    DownstreamGone,
}

impl Engine {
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

        loop {
            let choice = match self.policy.pick(plan.estimated_bytes, &excluded) {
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
                    self.policy.observe_failure(choice.index);
                    record.err = error.summary();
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
                )
                .await;

            match exchange {
                Exchange::Completed => {
                    // A successful attempt clears the failure text of earlier
                    // route attempts: the request as a whole completed.
                    record.err = String::new();
                    self.policy.observe_success(
                        choice.index,
                        record.up_wire.saturating_add(record.down_wire),
                        started.elapsed(),
                    );
                    let reusable = !lease.session.is_broken();
                    lease.release(pool, reusable).await;
                    record.ms_total = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                    self.sink.emit(Event::Completed {
                        record: record.clone(),
                    });
                    return Outcome {
                        record,
                        completed: true,
                    };
                }
                Exchange::Failed(error, written) => {
                    self.policy.observe_failure(choice.index);
                    record.err = error.summary();
                    lease.release(pool, false).await;

                    let miss = matches!(
                        error,
                        SessionError::DeltaMiss { .. } | SessionError::ResumeMiss { .. }
                    );
                    let reissuable = miss && written == 0 && !reissued_after_miss;
                    if reissuable {
                        reissued_after_miss = true;
                        self.sink.emit(Event::DeltaMiss {
                            request_id,
                            attempt: resume_attempts,
                            will_reissue: true,
                        });
                        // The same route may serve the re-issue; it is not
                        // excluded because the miss is a state event, not a
                        // route failure.
                        resume_attempts = 0;
                        continue;
                    }
                    if !miss && written == 0 && self.fail_before_head_is_retryable(&error) {
                        excluded.push(choice.index);
                        if excluded.len() < enabled_routes {
                            continue;
                        }
                    }
                    if written == 0 {
                        return self.fail(record, head, &body).await;
                    }
                    return self.abort(record, &body).await;
                }
                Exchange::DownstreamGone => {
                    let _ = lease
                        .session
                        .cancel(request_id, self.resume_enabled())
                        .await;
                    lease.release(pool, false).await;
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

    fn fail_before_head_is_retryable(&self, error: &SessionError) -> bool {
        !matches!(
            error,
            SessionError::AuthFailed
                | SessionError::UnsupportedFeature { .. }
                | SessionError::SessionBusy
        )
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
    ) -> Exchange {
        let encode_start = Instant::now();
        let spec = RequestSpec {
            request_id,
            idem_key: plan.idem_key,
            result_id: plan.result_id,
            base_id: None,
            encoding: RequestEncoding::Identity,
            method: plan.request.method.clone(),
            path: plan.request.path.clone(),
            headers: plan.request.headers.clone(),
            body: Bytes::copy_from_slice(&plan.request.body),
            flags: self.request_flags(),
        };
        let mut reader = match lease.session.request(spec).await {
            Ok(reader) => reader,
            Err(error) => return Exchange::Failed(error, down_raw.load(Ordering::SeqCst)),
        };
        record.ms_encode = encode_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        record.up_raw = plan.request.body.len() as u64;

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
                    self.sink.emit(Event::Bytes {
                        request_id,
                        down_raw: total,
                        down_wire: record.down_wire,
                    });
                }
                Ok(None) => {
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
                    return Exchange::Completed;
                }
                Err(error) => {
                    record.down_wire = reader.down_wire();
                    record.up_wire = reader.up_wire();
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

    fn request_flags(&self) -> RequestFlags {
        let mut flags = RequestFlags::NONE;
        if self.resume_enabled() {
            flags.insert(RequestFlags::RESUME_ENABLED);
        }
        flags
    }

    fn resume_enabled(&self) -> bool {
        !matches!(self.config.features.resume, FeatureSwitch::Off)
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
        if !self.resume_enabled() || !first_error.is_resumable() {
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
            let spec = ResumeSpec {
                request_id,
                idem_key: plan.idem_key,
                from: offset,
                event_id: cursor.clone(),
                flags: r9842_wire::ResumeFlags::NONE,
            };
            match lease.session.resume(spec).await {
                Ok(ResumeOutcome::Info { mut reader, .. }) => {
                    if !reader.is_headed() {
                        match reader.head().await {
                            Ok(head) => {
                                record.status = head.status;
                                record.response_encoding = encoding_name(head.encoding);
                            }
                            Err(head_error) => {
                                let _ = lease.session.cancel(request_id, false).await;
                                lease.release(pool, false).await;
                                last_error = head_error;
                                continue;
                            }
                        }
                    }
                    loop {
                        let next = tokio::select! {
                            _closed = body.closed() => {
                                let _ = lease.session.cancel(request_id, true).await;
                                lease.release(pool, false).await;
                                record.down_raw = down_raw.load(Ordering::SeqCst);
                                return Exchange::DownstreamGone;
                            }
                            next = reader.next_chunk() => next,
                        };
                        match next {
                            Ok(Some(chunk)) => {
                                let chunk_len = chunk.len() as u64;
                                if body.send(Ok(chunk)).await.is_err() {
                                    let _ = lease.session.cancel(request_id, true).await;
                                    lease.release(pool, false).await;
                                    record.down_raw = down_raw.load(Ordering::SeqCst);
                                    return Exchange::DownstreamGone;
                                }
                                let total =
                                    down_raw.fetch_add(chunk_len, Ordering::SeqCst) + chunk_len;
                                record.down_raw = total;
                                offset = total;
                                let _ = &cursor;
                                self.sink.emit(Event::Bytes {
                                    request_id,
                                    down_raw: total,
                                    down_wire: record.down_wire,
                                });
                            }
                            Ok(None) => {
                                drop(reader);
                                lease.release(pool, true).await;
                                return Exchange::Completed;
                            }
                            Err(next_error) => {
                                cursor = reader.last_event_id().to_owned();
                                let _ = &cursor;
                                drop(reader);
                                lease.release(pool, false).await;
                                last_error = next_error;
                                if !last_error.is_resumable() {
                                    return Exchange::Failed(last_error, offset);
                                }
                                break;
                            }
                        }
                    }
                }
                Ok(ResumeOutcome::Miss { .. }) => {
                    let _ = lease.session.cancel(request_id, false).await;
                    lease.release(pool, false).await;
                    self.sink.emit(Event::DeltaMiss {
                        request_id,
                        attempt: *resume_attempts,
                        will_reissue: false,
                    });
                    return Exchange::Failed(SessionError::ResumeMiss { request_id }, offset);
                }
                Err(resume_error) => {
                    lease.release(pool, false).await;
                    last_error = resume_error;
                    if matches!(
                        last_error,
                        SessionError::AuthFailed | SessionError::UnsupportedFeature { .. }
                    ) {
                        return Exchange::Failed(last_error, offset);
                    }
                }
            }
        }
        Exchange::Failed(last_error, offset)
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
    }

    #[test]
    fn encoding_names() {
        assert_eq!(
            encoding_name(r9842_wire::ResponseEncoding::Identity),
            "identity"
        );
        assert_eq!(encoding_name(r9842_wire::ResponseEncoding::Zstd), "zstd");
    }
}
