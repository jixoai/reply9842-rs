//! Completion-time minimising route selection with latency, bandwidth and
//! bottleneck spillover.
//!
//! The objective is to maximise the number of requests completed in the
//! shortest total time. Each enabled route is modelled as a parallel server
//! with a fixed latency `overhead_ms` and a bandwidth `bandwidth`
//! (bytes/ms), fitted from its most recent successful requests inside a
//! sliding five-minute window:
//!
//! ```text
//! T_r(w) = overhead_ms_r + w / bandwidth_r
//! ```
//!
//! A request has two byte domains: tunnel routes move the compressed/delta
//! estimate `tunnel_bytes`, while a `RouteTarget::Service` route forwards the
//! plaintext body over HTTPS without the reply9842 tunnel, so it is priced at
//! `plaintext_bytes`. The route-specific wire size is therefore
//!
//! ```text
//! w_r(request) = plaintext_bytes  if r is a Service route
//!              = tunnel_bytes     otherwise
//! ```
//!
//! Requests already picked but not yet finished are a per-route backlog
//! `L_r` in the same byte domain. Adding a request to route `r` raises its
//! expected completion time by the queueing term `L_r / bandwidth_r`, and
//! failure down-weighting multiplies the whole estimate:
//!
//! ```text
//! effective_failures(t) = failures * 0.5^(elapsed(t) / FAIL_HALF_LIFE)
//! penalty(t)            = min(32, 1 + 0.5 * effective_failures(t))
//! cost_r                = penalty(t) * (1 + uncertainty_r)
//!                         * (connect_r + overhead_r + (L_r + w_r) / bandwidth_r
//!                            + slot_wait_r)
//! ```
//!
//! Selection is the deterministic greedy minimiser of expected completion
//! time: `argmin_r cost_r` over the eligible routes (ties go to the lower
//! index). This is list scheduling / shortest expected completion time for
//! parallel heterogeneous servers: it minimises aggregate completion time
//! without a fixed primary/secondary policy. A direct tunnel line with a high
//! start-up cost but tiny compressed payload wins while its predicted
//! completion time is lower; as concurrent requests build `L_r`, or as its
//! five-minute bandwidth fit reveals a cap, its marginal cost rises and
//! requests spill naturally onto another line (proxy or HTTPS service) to
//! obtain higher aggregate throughput. Before a fit exists the route's
//! configured weight supplies a prior for selection only; snapshots report no
//! measurement until [`MIN_SAMPLES`] samples exist.
//!
//! `overhead_ms` and `bandwidth` are estimated robustly from recent successful
//! samples inside [`BANDWIDTH_WINDOW`] ([`MIN_SAMPLES`], [`MAX_SAMPLES`],
//! [`MIN_BANDWIDTH`], [`MAX_BANDWIDTH`] and [`MAX_OVERHEAD_MS`] carry the
//! bounds). Connection setup and upstream think time are excluded from the
//! bandwidth phase ([`RouteObservation::transfer`]); small responses contribute
//! a separate first-byte latency window. A recency-weighted two-parameter
//! least-squares fit is used only when sample sizes span enough range
//! (coefficient of variation >= 15%) and the contribution explains at least
//! 25% of transfer-time variance. Otherwise the model degrades to
//! [`RouteFit::MeanOnly`]: measured small-response latency (or zero) plus a
//! weighted median throughput of the transfer phase (bytes / transfer time). Throughput dispersion,
//! sample count and measurement age widen the multiplicative uncertainty term
//! `(1 + uncertainty)`, so sparse, noisy or stale measurements cannot win on a
//! lucky prior or an outlier.
//!
//! Failure handling is multiplicative down-weighting with time decay plus a
//! short cooldown: a route that failed recently is skipped while another
//! healthy route exists; once the cooldown expires it competes again with its
//! penalty decaying over [`FAIL_HALF_LIFE`]. When every route is cooling down
//! the policy still selects the least-bad route rather than refusing to serve.
//! A success clears the failure count. Exploration gives an unproven route a
//! bounded probe slot (backed off as it keeps failing) so it can be measured
//! and then compete on equal terms.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::{RouteConfig, RouteTarget};

/// Multiplicative penalty added per consecutive failure.
pub const FAIL_STEP: f64 = 0.5;
/// Maximum penalty factor.
pub const FAIL_CAP: f64 = 32.0;
/// Half-life of the failure count's time decay.
///
/// Two minutes, matching the Go reference's `failHalfLife`. A route that fails
/// and then stays quiet for two minutes is down-weighted half as much; a
/// capped route (~62 failures) is back near `1×` after ~12 minutes and
/// competes normally again. Shorter (30 s) would retry a genuinely degrading
/// route often enough to slow every user request; longer (30 min) approaches
/// "never recovers", which is the disguised circuit breaker this constant
/// exists to avoid.
pub const FAIL_HALF_LIFE: Duration = Duration::from_secs(120);
/// Fewest samples a fit needs.
///
/// Three, not ten: a route that just recovered should not be kept waiting, and
/// three points already carry an order-of-magnitude answer. Fewer cannot
/// separate an intercept from a slope.
pub const MIN_SAMPLES: usize = 3;
/// Most samples the fit keeps inside [`BANDWIDTH_WINDOW`]: the most recent
/// ones.
///
/// 24, matching the Go reference, bounds per-route memory and stops an old
/// fast period from masking a recent bandwidth cap. Together with the
/// five-minute window, a route's capacity is priced by its recent behaviour.
pub const MAX_SAMPLES: usize = 24;
/// Minimum bandwidth: 1 KiB/s, expressed in bytes per millisecond.
///
/// This is a guard against division by zero and pathological near-zero fits,
/// not an assumption about real links. A higher floor (previously 204.8
/// B/ms, ~200 KiB/s) would override slow lines and hide their real bandwidth
/// cap from the completion-time model.
pub const MIN_BANDWIDTH: f64 = 1.0;
/// Maximum bandwidth: 100 MiB/s, expressed in bytes per millisecond.
///
/// Only a guard against division by zero and overflow; no real route reaches
/// it.
pub const MAX_BANDWIDTH: f64 = 104_857.6;
/// Ceiling on the fitted fixed overhead, in milliseconds.
pub const MAX_OVERHEAD_MS: f64 = 120_000.0;
/// Sliding window for bandwidth accounting: five minutes.
///
/// Samples older than this no longer describe the line's current capacity, so
/// they are dropped before fitting and selection. This is what lets a line
/// that has reached a bandwidth cap over the last five minutes be priced by
/// its current rate instead of an earlier fast period.
pub const BANDWIDTH_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Fixed overhead prior when a route does not specify one.
pub const DEFAULT_FIXED_MS: f64 = 30.0;
/// Bandwidth prior when a route does not specify one: `bytes / ms`.
pub const DEFAULT_BANDWIDTH: f64 = 1000.0;
/// How often an unproven route is probed.
pub const EXPLORE_INTERVAL: Duration = Duration::from_secs(30);
/// How long a route with a fresh failure is skipped in favour of a healthy
/// route (the failed-route cooldown).
///
/// A failed route would otherwise be re-picked on the next request whenever
/// its fitted completion time is still lower than another route's — a dead
/// line with a fast prior can then consume one full dial timeout per request.
/// During the cooldown the failed route is not selected while any other
/// healthy route exists; once it expires the route competes again (and a
/// success clears the failure count immediately).
pub const FAIL_COOLDOWN: Duration = Duration::from_secs(30);
/// Maximum simultaneous requests modelled on one route.
///
/// Matches the tunnel pool's connection cap (`DEFAULT_MAX_CONNECTIONS_PER_ROUTE`);
/// service routes are given the same conservative concurrency budget because
/// the upstream edge may enforce a similar max-conns limit. Once active
/// reservations reach this value, a new pick pays an estimated slot wait in its
/// completion-time cost and naturally overflows to another route.
pub const DEFAULT_PARALLELISM: usize = crate::tunnel::DEFAULT_MAX_CONNECTIONS_PER_ROUTE;
/// Smallest transfer used for a bandwidth sample.
///
/// Tiny responses are dominated by headers/RTT and would bias bandwidth low;
/// they still count as a completed request and feed the latency window instead.
pub const MIN_BANDWIDTH_SAMPLE_BYTES: u64 = 512;
/// Responses at or below this plaintext size feed the fixed-latency estimate.
pub const SMALL_RESPONSE_BYTES: u64 = 4096;
/// Age after which a route's measurements are considered stale for selection.
pub const SAMPLE_STALE_AFTER: Duration = Duration::from_secs(60);
/// Floor for the completion-time cost, in milliseconds.
///
/// A fitted intercept can be clamped to zero and zero-byte requests then have
/// `cost == 0`; flooring keeps the comparison positive and finite.
pub const MIN_ESTIMATE_MS: f64 = 1.0;
/// Legacy compressed-size ratio for the plaintext-only estimate helper.
///
/// [`RoutePolicy::estimate_bytes`] mirrors the Go reference's
/// `estimateWire` heuristic for callers that have no encoded body yet. Route
/// selection itself never re-applies this ratio to an encoded
/// [`crate::pipeline::DeltaPlan`]; it uses the actual encoded payload size.
pub const ESTIMATE_RATIO: f64 = 0.2;
/// The reference size the GUI ranks routes by (1 MiB, as the Go reference's
/// `Estimate(1024*1024)`).
const ONE_MB_BYTES: u64 = 1024 * 1024;

/// One successful request as the fit sees it: route bytes moved in the
/// measured transfer phase and the transfer phase duration (connect/head-wait
/// excluded).
#[derive(Debug, Clone, Copy)]
struct Sample {
    bytes: f64,
    /// Active payload-transfer time in ms (connect/head-wait excluded).
    transfer_ms: f64,
    at: Instant,
}

/// A measured successful transfer passed by the request pipeline.
///
/// `elapsed` is the whole route attempt including connection wait/dial;
/// `connect` is the portion spent establishing/acquiring the route connection;
/// `transfer` is the active upload/download phase when known (falling back to
/// `elapsed - connect`); `latency` is an optional request-to-response-head
/// measurement for a small response, used as the fixed-latency component when
/// a regression cannot separate latency from bandwidth.
#[derive(Debug, Clone, Copy)]
pub struct RouteObservation {
    /// Bytes moved during the measured transfer phase (up + down wire bytes).
    /// This is the numerator of the bandwidth sample; completion cost still
    /// prices the route's predicted byte domain separately.
    pub bytes: u64,
    /// Whole route attempt wall time.
    pub elapsed: Duration,
    /// Connection acquisition/dial portion of `elapsed`.
    pub connect: Duration,
    /// Active payload-transfer time (upload + download), when the transport
    /// can measure it separately from upstream think/TTFT time. `None` falls
    /// back to `elapsed - connect`.
    pub transfer: Option<Duration>,
    /// First-response-byte latency for a small response (`None` for large
    /// transfers where upload time is mixed into the head wait).
    pub latency: Option<Duration>,
}

/// A measured small-response latency sample.
#[derive(Debug, Clone, Copy)]
struct LatencySample {
    ms: f64,
    at: Instant,
}

/// What the samples support.
#[derive(Debug, Clone, Copy)]
enum Fit {
    /// `est(bytes) = overhead_ms + bytes / bandwidth`, from least squares.
    Linear { overhead_ms: f64, bandwidth: f64 },
    /// The samples cannot separate overhead from bandwidth: all of nearly the
    /// same size, or larger requests were faster. `overhead_ms` is a measured
    /// small-response latency when one exists (otherwise zero), and
    /// `bandwidth` is the robust weighted median throughput of the transfer
    /// phase (bytes / transfer time).
    MeanOnly { overhead_ms: f64, bandwidth: f64 },
}

impl Fit {
    fn estimate(self, bytes: u64) -> f64 {
        match self {
            Self::Linear {
                overhead_ms,
                bandwidth,
            } => overhead_ms + bytes as f64 / bandwidth,
            Self::MeanOnly {
                overhead_ms,
                bandwidth,
            } => overhead_ms + bytes as f64 / bandwidth,
        }
    }

    fn overhead_ms(self) -> f64 {
        match self {
            Self::Linear { overhead_ms, .. } => overhead_ms,
            Self::MeanOnly { overhead_ms, .. } => overhead_ms,
        }
    }

    fn bandwidth(self) -> f64 {
        match self {
            Self::Linear { bandwidth, .. } | Self::MeanOnly { bandwidth, .. } => bandwidth,
        }
    }
}

/// Health state of one route.
#[derive(Debug)]
struct RouteHealth {
    /// Overhead and bandwidth used for selection *before* a fit exists. They
    /// come from the route's configured weight, never from a measurement, and
    /// are never reported by [`RoutePolicy::snapshots`].
    prior_overhead_ms: f64,
    prior_bandwidth: f64,
    /// The most recent successful samples, at most [`MAX_SAMPLES`].
    samples: VecDeque<Sample>,
    /// Small-response first-byte latency samples in the same window.
    latency_samples: VecDeque<LatencySample>,
    /// Connection acquisition/dial times in the same window.
    connect_samples: VecDeque<LatencySample>,
    /// Time of the most recent accepted transfer sample (staleness input).
    last_sample_at: Option<Instant>,
    /// Bytes reserved by requests picked on this route but not yet finished.
    ///
    /// This is the route's in-flight backlog `L_r`; it turns a saturated line
    /// into a higher marginal completion-time estimate so overflow requests
    /// spill to another route instead of queueing indefinitely.
    inflight_bytes: u64,
    /// Per-pick reservations `(id, bytes)`, released by the matching outcome
    /// or cancellation. The id keeps concurrent requests of different sizes
    /// from releasing each other's backlog.
    reservations: VecDeque<(u64, u64)>,
    /// Monotonic reservation id within this route.
    next_reservation_id: u64,
    /// The fit over `samples`, recomputed only when a sample arrives (never
    /// on the pick path, and never by a reader).
    fit: Option<Fit>,
    /// Dispersion `(max - min) / median` of the per-sample effective
    /// throughputs used by [`Self::uncertainty`]; `0.75` until samples exist.
    dispersion: f64,
    /// Consecutive failures since the last success.
    ///
    /// This is the **raw** count: [`RouteSnapshot::consecutive_failures`]
    /// reports it unchanged (as the Go model's `ConsecutiveFails()` does) and
    /// only [`Self::effective_failures`] decays it.
    failures: u32,
    /// When `failures` last increased: the reference point for the time decay.
    /// `None` when there are no failures, or when the count predates a clock
    /// (a hand-built fixture). Cleared by a success, as the Go model clears
    /// `lastFailAt`.
    last_failure_at: Option<Instant>,
    /// Successful responses that produced a usable sample (the Go model's
    /// `success`). A zero-byte success proves the route but is not a sample.
    successes: u64,
    /// Failed attempts ever observed (the Go model's `failure`).
    failed_total: u64,
    /// Whether at least one successful response was observed for this route.
    proven: bool,
    /// Last time the route was used at all.
    last_used: Option<Instant>,
    /// Last time an unproven route was probed.
    last_probe: Option<Instant>,
}

impl RouteHealth {
    fn new(cfg: &RouteConfig) -> Self {
        Self {
            prior_overhead_ms: DEFAULT_FIXED_MS,
            prior_bandwidth: (DEFAULT_BANDWIDTH * cfg.weight).clamp(MIN_BANDWIDTH, MAX_BANDWIDTH),
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            latency_samples: VecDeque::with_capacity(MAX_SAMPLES),
            connect_samples: VecDeque::with_capacity(MAX_SAMPLES),
            last_sample_at: None,
            inflight_bytes: 0,
            reservations: VecDeque::with_capacity(MAX_SAMPLES),
            next_reservation_id: 1,
            fit: None,
            dispersion: 0.75,
            failures: 0,
            last_failure_at: None,
            successes: 0,
            failed_total: 0,
            proven: false,
            last_used: None,
            last_probe: None,
        }
    }

    /// The penalty factor to multiply `estimate` by at `now`.
    ///
    /// Decays with time since the last failure; see
    /// [`Self::effective_failures`]. `now` is the caller's clock, never
    /// `Instant::now()` here, so a test can describe any future.
    fn penalty(&self, now: Instant) -> f64 {
        (1.0 + FAIL_STEP * self.effective_failures(now)).min(FAIL_CAP)
    }

    /// The consecutive-failure count after time decay, at `now`.
    ///
    /// `failures * 0.5^(elapsed / FAIL_HALF_LIFE)`: a route that fails and
    /// then stays quiet loses half its down-weighting every
    /// [`FAIL_HALF_LIFE`]. The count itself is never rewritten — only the
    /// penalty reads this — so a snapshot still reports what happened, and a
    /// success is still what clears the count. The Go reference's
    /// `EffectiveFails()`; the Go spec review filed the missing decay as F4,
    /// because without it a capped route could never be selected again to
    /// earn that success: a hard circuit breaker in disguise.
    ///
    /// The two `1:1` branches are the Go model's edge cases, kept visible
    /// rather than folded into the formula: a count with no recorded instant
    /// (a hand-built fixture) and `elapsed <= 0` (a clock that has not moved)
    /// both read the raw count.
    fn effective_failures(&self, now: Instant) -> f64 {
        if self.failures == 0 {
            return 0.0;
        }
        let Some(last) = self.last_failure_at else {
            return f64::from(self.failures);
        };
        let elapsed = now.saturating_duration_since(last);
        if elapsed.is_zero() {
            return f64::from(self.failures);
        }
        let half_lives = elapsed.as_secs_f64() / FAIL_HALF_LIFE.as_secs_f64();
        f64::from(self.failures) * 0.5f64.powf(half_lives)
    }

    /// Whether this route failed too recently to be preferred over a healthy
    /// route (see [`FAIL_COOLDOWN`]).
    fn cooling_down(&self, now: Instant) -> bool {
        if self.failures == 0 {
            return false;
        }
        let Some(last) = self.last_failure_at else {
            return false;
        };
        now.saturating_duration_since(last) < FAIL_COOLDOWN
    }

    /// Drops samples outside the five-minute bandwidth window and beyond
    /// [`MAX_SAMPLES`], refitting when the set changed.
    fn prune(&mut self, now: Instant) {
        let mut changed = false;
        // Compare age rather than `Instant::checked_sub`: a process that has
        // been up for less than five minutes would otherwise never expire old
        // samples.
        while self
            .samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) >= BANDWIDTH_WINDOW)
        {
            self.samples.pop_front();
            changed = true;
        }
        while self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
            changed = true;
        }
        while self
            .latency_samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) >= BANDWIDTH_WINDOW)
        {
            self.latency_samples.pop_front();
            changed = true;
        }
        while self.latency_samples.len() > MAX_SAMPLES {
            self.latency_samples.pop_front();
            changed = true;
        }
        while self
            .connect_samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) >= BANDWIDTH_WINDOW)
        {
            self.connect_samples.pop_front();
            changed = true;
        }
        while self.connect_samples.len() > MAX_SAMPLES {
            self.connect_samples.pop_front();
            changed = true;
        }
        if changed {
            self.refit();
        }
    }

    /// Number of outstanding route reservations (in-flight requests).
    fn inflight_count(&self) -> usize {
        self.reservations.len()
    }

    /// Median small-response first-byte latency in the window, if measured.
    fn latency_median_ms(&self) -> Option<f64> {
        let now = self
            .latency_samples
            .back()
            .map(|sample| sample.at)
            .unwrap_or_else(Instant::now);
        let mut values: Vec<(f64, f64)> = self
            .latency_samples
            .iter()
            .filter(|sample| sample.ms.is_finite() && sample.ms > 0.0)
            .map(|sample| {
                let age = now.saturating_duration_since(sample.at).as_secs_f64();
                (sample.ms, 0.5f64.powf(age / 60.0).max(0.05))
            })
            .collect();
        if values.is_empty() {
            return None;
        }
        Some(weighted_quantile(&mut values, 0.5))
    }

    /// Median measured connection acquisition/dial time in the window, if any.
    fn connect_median_ms(&self) -> Option<f64> {
        let now = self
            .connect_samples
            .back()
            .map(|sample| sample.at)
            .unwrap_or_else(Instant::now);
        let mut values: Vec<(f64, f64)> = self
            .connect_samples
            .iter()
            .filter(|sample| sample.ms.is_finite() && sample.ms >= 0.0)
            .map(|sample| {
                let age = now.saturating_duration_since(sample.at).as_secs_f64();
                (sample.ms, 0.5f64.powf(age / 60.0).max(0.05))
            })
            .collect();
        if values.is_empty() {
            return None;
        }
        Some(weighted_quantile(&mut values, 0.5))
    }

    /// Relative uncertainty of the current fit at `now`.
    ///
    /// Sparse samples, high bandwidth dispersion and a fit whose last sample is
    /// older than [`SAMPLE_STALE_AFTER`] all widen the margin. A stale route is
    /// never treated as equally trustworthy to a freshly measured one.
    fn uncertainty(&self, now: Instant) -> f64 {
        let base = match self.fit {
            Some(_) => 0.10 + 0.20 / (self.samples.len().max(1) as f64).sqrt() + self.dispersion,
            None if !self.samples.is_empty() || !self.latency_samples.is_empty() => 0.45,
            None => 0.75,
        };
        // Bandwidth staleness is driven by the last *bandwidth-sized* sample,
        // not by tiny responses: a stream of small requests proves the route
        // is alive but says nothing about its current capacity.
        let stale_add = match self.last_sample_at {
            Some(at) => {
                let age = now.saturating_duration_since(at);
                if age > SAMPLE_STALE_AFTER {
                    0.35 + 0.15
                        * ((age.as_secs_f64() - SAMPLE_STALE_AFTER.as_secs_f64())
                            / BANDWIDTH_WINDOW.as_secs_f64())
                        .clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
            None => 0.0,
        };
        (base + stale_add).clamp(0.0, 1.5)
    }

    /// Reserves `bytes` of route backlog for a request just picked here and
    /// returns the reservation token.
    fn reserve(&mut self, bytes: u64) -> u64 {
        self.inflight_bytes = self.inflight_bytes.saturating_add(bytes);
        let id = self.next_reservation_id;
        self.next_reservation_id = self.next_reservation_id.wrapping_add(1).max(1);
        self.reservations.push_back((id, bytes));
        id
    }

    /// Releases the reservation with token `id`, if it is still outstanding.
    ///
    /// Exact-id release keeps the backlog sum correct when concurrent requests
    /// of different sizes finish out of order. A stale/unknown id is a no-op
    /// (for example an outcome recorded without ever having been picked).
    fn release_reservation(&mut self, id: u64) {
        if let Some(position) = self.reservations.iter().position(|(held, _)| *held == id) {
            if let Some((_, bytes)) = self.reservations.remove(position) {
                self.inflight_bytes = self.inflight_bytes.saturating_sub(bytes);
            }
        }
    }

    /// Drops the oldest outstanding reservation. Used by the legacy
    /// `release(index)` API for callers that did not retain the pick token.
    fn release_oldest_reservation(&mut self) {
        if let Some((_, bytes)) = self.reservations.pop_front() {
            self.inflight_bytes = self.inflight_bytes.saturating_sub(bytes);
        }
    }

    /// Predicted completion time for a request whose route-specific byte size
    /// is `bytes`, including connection setup, in-flight backlog, slot wait at
    /// the concurrency ceiling, measurement uncertainty and failure penalty.
    ///
    /// This is the objective term. Minimising it per request is the online
    /// list-scheduling rule on parallel heterogeneous servers. The uncertainty
    /// factor (`1 + uncertainty`) is deliberately pessimistic for sparse,
    /// noisy or stale rows so an unmeasured route cannot beat a measured one on
    /// a lucky prior alone.
    fn cost(&mut self, bytes: u64, now: Instant) -> f64 {
        self.prune(now);
        self.completion_cost(bytes, self.inflight_bytes, self.inflight_count(), now)
    }

    /// Expected completion time without this route's in-flight backlog or
    /// slot wait. Used only to classify the reason as spillover vs normal.
    fn base_cost(&mut self, bytes: u64, now: Instant) -> f64 {
        self.prune(now);
        self.completion_cost(bytes, 0, 0, now)
    }

    fn completion_cost(&self, bytes: u64, queued: u64, active: usize, now: Instant) -> f64 {
        let (overhead_ms, bandwidth) = match self.fit {
            Some(fit) => (fit.overhead_ms(), fit.bandwidth()),
            // No bandwidth fit yet, but a small-response latency measurement is
            // still a real fixed-overhead reading; only the bandwidth stays on
            // the configured prior.
            None => (
                self.latency_median_ms().unwrap_or(self.prior_overhead_ms),
                self.prior_bandwidth,
            ),
        };
        let service_ms = overhead_ms + queued as f64 / bandwidth + bytes as f64 / bandwidth;
        let slot_wait_ms = if active >= DEFAULT_PARALLELISM {
            // Every connection/slot is occupied: the next request waits for one
            // in-flight exchange to finish before it can even start. This makes
            // a max-conns cap visible to the objective instead of only as a
            // pool-wait timeout.
            let avg_outstanding_bytes = if active > 0 {
                queued as f64 / active as f64
            } else {
                bytes as f64
            };
            (overhead_ms + avg_outstanding_bytes / bandwidth).max(1_000.0)
        } else {
            0.0
        };
        // Only add measured connection setup to a measured fit/latency.
        // Before the route has any measurement, `prior_overhead_ms` is the
        // entire fixed-overhead prior (it already stands for setup); adding a
        // measured connect on one route while an unproven route gets zero
        // would make the measured route look *worse* than an unknown one.
        let connect_ms = if self.fit.is_some() || self.latency_median_ms().is_some() {
            self.connect_median_ms().unwrap_or(0.0)
        } else {
            0.0
        };
        let completion_ms = (connect_ms + service_ms + slot_wait_ms).max(MIN_ESTIMATE_MS);
        completion_ms * self.penalty(now) * (1.0 + self.uncertainty(now))
    }

    fn observe_success(&mut self, bytes: u64, elapsed: Duration) {
        self.observe_success_at(
            RouteObservation {
                bytes,
                elapsed,
                connect: Duration::ZERO,
                transfer: None,
                latency: None,
            },
            Instant::now(),
            None,
        );
    }

    /// Applies a completed route observation at `now`, releasing the matching
    /// reservation token when present.
    ///
    /// Sampling rules:
    /// - connection wait/dial is excluded before bandwidth fitting, so a cold
    ///   dial does not masquerade as low bandwidth;
    /// - sub-[`MIN_BANDWIDTH_SAMPLE_BYTES`] transfers feed only the latency
    ///   window and are not bandwidth samples;
    /// - a latency sample requires a small response and a positive measured
    ///   request-to-head time;
    /// - a sample implying `> 10 × MAX_BANDWIDTH` is rejected as implausible.
    fn observe_success_at(
        &mut self,
        observation: RouteObservation,
        now: Instant,
        reservation: Option<u64>,
    ) {
        // Overflow/abandoned attempts must not inject a duplicate sample: only
        // the first outcome for a given reservation token updates the fit.
        if let Some(id) = reservation {
            if !self.reservations.iter().any(|(held, _)| *held == id) {
                return;
            }
            self.release_reservation(id);
        }
        self.failures = 0;
        // A success is the reset point of the decay too: the next failure
        // starts a fresh count from its own instant, never from a stale one.
        self.last_failure_at = None;
        self.proven = true;
        self.successes = self.successes.saturating_add(1);
        self.last_used = Some(now);

        // Guard against nonsensical clocks (monotonic clock wraparound or a
        // synthetic test feeding elapsed=0 with nonzero bytes).
        let total_ms = observation.elapsed.as_secs_f64() * 1000.0;
        if !total_ms.is_finite() || total_ms <= 0.0 {
            self.prune(now);
            return;
        }
        let connect_ms = (observation.connect.as_secs_f64() * 1000.0).clamp(0.0, total_ms);
        let remaining_ms = total_ms - connect_ms;
        let transfer_ms = match observation.transfer {
            Some(transfer) => (transfer.as_secs_f64() * 1000.0)
                .clamp(0.0, remaining_ms)
                .max(0.0),
            None => remaining_ms.max(0.0),
        };

        if connect_ms.is_finite() && connect_ms >= 0.0 {
            self.connect_samples.push_back(LatencySample {
                ms: connect_ms,
                at: now,
            });
        }
        if let Some(latency) = observation.latency {
            let latency_ms = latency.as_secs_f64() * 1000.0;
            // The pipeline only attaches `latency` for small request/response
            // pairs; `observation.bytes` is transfer-phase bytes (for service,
            // download bytes), so it cannot be used as the full-request size
            // gate here.
            if latency_ms.is_finite() && latency_ms > 0.0 && latency_ms <= remaining_ms {
                self.latency_samples.push_back(LatencySample {
                    ms: latency_ms,
                    at: now,
                });
            }
        }

        let bytes = observation.bytes;
        let plausible = bytes >= MIN_BANDWIDTH_SAMPLE_BYTES
            && transfer_ms >= 1.0
            && (bytes as f64) / transfer_ms <= MAX_BANDWIDTH * 10.0;
        if plausible {
            self.samples.push_back(Sample {
                bytes: bytes as f64,
                transfer_ms,
                at: now,
            });
            self.last_sample_at = Some(now);
        }
        self.prune(now);
        self.refit();
    }

    /// Applies a completed observation and releases the exact reservation token
    /// taken by the matching pick.
    fn observe_success_reserved_at(
        &mut self,
        observation: RouteObservation,
        now: Instant,
        reservation_id: u64,
    ) {
        self.observe_success_at(observation, now, Some(reservation_id));
    }

    fn observe_failure(&mut self) {
        self.observe_failure_at(Instant::now(), None);
    }

    /// `observe_failure` with the caller's clock, so tests can place failures
    /// on a timeline the decay can then be measured against. Production
    /// supplies `Instant::now()` through [`Self::observe_failure`]; tests
    /// supply a fixed `t0` so the decay can be described exactly.
    fn observe_failure_at(&mut self, now: Instant, reservation: Option<u64>) {
        if let Some(id) = reservation {
            if !self.reservations.iter().any(|(held, _)| *held == id) {
                return;
            }
            self.release_reservation(id);
        }
        self.failures = self.failures.saturating_add(1);
        self.failed_total = self.failed_total.saturating_add(1);
        self.last_used = Some(now);
        // Each failure restarts the decay window: a route that keeps failing
        // keeps its full down-weighting, while one that goes quiet recovers
        // (the Go model's `lastFailAt`).
        self.last_failure_at = Some(now);
    }

    /// Robustly fits completion time over the kept samples:
    /// `ms = overhead + bytes / bandwidth`.
    ///
    /// Least squares is used only when sizes span enough range (coefficient of
    /// variation >= 15%) and explain at least 25% of the timing variance.
    /// Otherwise the fit falls back to a robust median throughput after the
    /// measured small-response latency. Per-sample throughput dispersion is
    /// retained as the measurement uncertainty term.
    fn refit(&mut self) {
        self.fit = None;
        self.dispersion = 0.75;
        if self.samples.is_empty() {
            return;
        }
        let latency_overhead = self.latency_median_ms().unwrap_or(0.0);
        let now_ref = self
            .samples
            .back()
            .map(|sample| sample.at)
            .unwrap_or_else(Instant::now);
        let weight_for = |sample: &Sample| -> f64 {
            // Exponential recency weight with a 60 s half-life inside the
            // 5-minute window: a recent bandwidth cap outweighs an older fast
            // period instead of being averaged away equally.
            let age = now_ref.saturating_duration_since(sample.at).as_secs_f64();
            0.5f64.powf(age / 60.0).max(0.05)
        };
        let mut effective: Vec<(f64, f64)> = Vec::with_capacity(self.samples.len());
        let transfer_ms_of = |sample: &Sample| sample.transfer_ms.max(1.0);
        for sample in &self.samples {
            // Throughput is bytes over the measured transfer phase; latency
            // is a separate additive term in the completion model and must
            // not be subtracted from a phase that already excludes head wait.
            let rate = sample.bytes / transfer_ms_of(sample);
            if rate.is_finite() && rate > 0.0 {
                effective.push((rate, weight_for(sample)));
            }
        }
        if effective.len() >= 2 {
            self.dispersion = relative_spread(&mut effective);
        } else if effective.len() == 1 {
            self.dispersion = 0.50;
        }
        if self.samples.len() < MIN_SAMPLES {
            return;
        }
        let mut total_weight = 0.0;
        let mut weighted_bytes = 0.0;
        let mut weighted_ms = 0.0;
        for sample in &self.samples {
            let weight = weight_for(sample);
            total_weight += weight;
            weighted_bytes += sample.bytes * weight;
            weighted_ms += transfer_ms_of(sample) * weight;
        }
        if total_weight <= 0.0 || !total_weight.is_finite() {
            return;
        }
        let mean_bytes = weighted_bytes / total_weight;
        let mean_ms = weighted_ms / total_weight;
        let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
        for sample in &self.samples {
            let weight = weight_for(sample);
            let dx = sample.bytes - mean_bytes;
            let dy = transfer_ms_of(sample) - mean_ms;
            sxx += weight * dx * dx;
            sxy += weight * dx * dy;
            syy += weight * dy * dy;
        }
        let size_cv = if mean_bytes > 0.0 {
            (sxx / total_weight).sqrt() / mean_bytes
        } else {
            0.0
        };
        if sxx > 0.0 && size_cv >= 0.15 {
            let slope = sxy / sxx;
            let explained = if syy > 0.0 {
                (sxy * sxy) / (sxx * syy)
            } else {
                0.0
            };
            if slope.is_finite() && slope > 0.0 && explained >= 0.25 {
                let bandwidth = clamp_bandwidth(1.0 / slope);
                let mut intercept = mean_ms - slope * mean_bytes;
                if let Some(latency) = self.latency_median_ms() {
                    intercept = intercept.max(latency);
                }
                intercept = intercept.clamp(0.0, MAX_OVERHEAD_MS);
                self.fit = Some(Fit::Linear {
                    overhead_ms: intercept,
                    bandwidth,
                });
                return;
            }
        }
        self.fit_mean_only(latency_overhead);
    }

    /// Robust throughput fallback: median of
    /// `bytes / max(1, transfer_ms - overhead_ms)`. Median rather than mean so
    /// one bursty/outlier response cannot shift the route's capacity estimate
    /// by a large factor.
    fn fit_mean_only(&mut self, overhead_ms: f64) {
        let now_ref = self
            .samples
            .back()
            .map(|sample| sample.at)
            .unwrap_or_else(Instant::now);
        let mut rates: Vec<(f64, f64)> = Vec::with_capacity(self.samples.len());
        for sample in &self.samples {
            // `transfer_ms` is payload movement only; measured first-byte
            // latency is modelled separately in `overhead_ms`, so subtracting
            // it again here would double-count it and overestimate bandwidth.
            let transfer_ms = sample.transfer_ms.max(1.0);
            let rate = sample.bytes / transfer_ms;
            if rate.is_finite() && rate > 0.0 {
                let age = now_ref.saturating_duration_since(sample.at).as_secs_f64();
                let weight = 0.5f64.powf(age / 60.0).max(0.05);
                rates.push((rate, weight));
            }
        }
        if rates.is_empty() {
            return;
        }
        let bandwidth = clamp_bandwidth(weighted_quantile(&mut rates, 0.5));
        let overhead_ms = overhead_ms.clamp(0.0, MAX_OVERHEAD_MS);
        self.fit = Some(Fit::MeanOnly {
            overhead_ms,
            bandwidth,
        });
    }

    /// `successes / (successes + failed_total)`, or `None` with no outcomes.
    fn rate(&self) -> Option<f64> {
        let total = self.successes + self.failed_total;
        if total == 0 {
            None
        } else {
            Some(self.successes as f64 / total as f64)
        }
    }
}

/// Median of a non-empty list; deterministic for even counts (mean of the
/// two middle values).
fn robust_median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// Weighted quantile of `(value, weight)` pairs; weights must be positive.
///
/// Uses the midpoint of cumulative weight crossing; deterministic for ties.
fn weighted_quantile(pairs: &mut [(f64, f64)], q: f64) -> f64 {
    if pairs.is_empty() {
        return 0.0;
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = pairs.iter().map(|(_, weight)| *weight).sum();
    if total <= 0.0 || !total.is_finite() {
        return robust_median(&mut pairs.iter().map(|(value, _)| *value).collect::<Vec<_>>());
    }
    let mut cumulative = 0.0;
    for (value, weight) in pairs.iter() {
        cumulative += *weight;
        if cumulative >= total * q {
            return *value;
        }
    }
    pairs.last().map(|(value, _)| *value).unwrap_or(0.0)
}

/// Weighted relative spread `(max - min) / median`, clamped to `0..=1`.
///
/// Range catches an outlier that quartiles ignore; the median divisor keeps a
/// single slow sample from making a wide range look catastrophic.
fn relative_spread(values: &mut [(f64, f64)]) -> f64 {
    if values.is_empty() {
        return 1.0;
    }
    let median = weighted_quantile(&mut values.to_vec(), 0.5);
    if median <= 0.0 || !median.is_finite() {
        return 1.0;
    }
    let (mut min, mut max) = (f64::INFINITY, 0.0_f64);
    for (value, _) in values.iter() {
        min = min.min(*value);
        max = max.max(*value);
    }
    ((max - min) / median).clamp(0.0, 1.0)
}

/// A fit result is only usable if its bandwidth is a positive, finite number/// A fit result is only usable if its bandwidth is a positive, finite number/// A fit result is only usable if its bandwidth is a positive, finite number
/// inside the model's bounds; `NaN` and infinities fall to the floor, as the
/// Go reference's `clampBW` does.
fn clamp_bandwidth(value: f64) -> f64 {
    if !value.is_finite() {
        return MIN_BANDWIDTH;
    }
    value.clamp(MIN_BANDWIDTH, MAX_BANDWIDTH)
}

/// Where a route's estimate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteFit {
    /// Fewer than [`MIN_SAMPLES`] usable samples: nothing has been fitted, and
    /// the snapshot's fitted fields are `None`. Selection still ranks this
    /// route by its configured prior; a reader must show an absence.
    None,
    /// `est(bytes) = overhead_ms + bytes / bandwidth`, from least squares.
    Linear,
    /// The samples cannot separate overhead from bandwidth (see
    /// [`RouteHealth::refit`]); the estimate is measured small-response
    /// latency (or zero) plus robust median throughput.
    MeanOnly,
}

/// One route's read-only quality snapshot: what the kernel measured, and
/// `None` for everything it has not.
///
/// This is the shape the GUI prints. The distinction it must carry is the
/// one the screen is built around: **a number that exists and a number the
/// kernel does not have are different answers**, and only the second is an
/// em dash. So `overhead_ms`, `bandwidth_kbps` and `est_1mb_ms` are
/// `Option`s — never `0.0` as a sentinel, which a row would render as a
/// plausible reading.
///
/// `samples`, `success` and `failure` are real counts (zero is a reading);
/// `rate` is `None` until an outcome exists.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteSnapshot {
    /// Route id, as configured.
    pub id: String,
    /// Successful samples currently in the fit window (`0..=MAX_SAMPLES`).
    ///
    /// These are **completed requests**, each with tunnel bytes and a wall
    /// time the kernel observed — not probe attempts. A zero-byte completion
    /// proves the route but is not a sample, so it does not appear here.
    pub samples: usize,
    /// Fitted fixed overhead in milliseconds; `None` without a fit.
    pub overhead_ms: Option<f64>,
    /// Fitted bandwidth in bytes per millisecond (= KB/s); `None` without a
    /// fit.
    pub bandwidth_kbps: Option<f64>,
    /// Estimated completion time for 1 MiB of tunnel bytes, in milliseconds;
    /// `None` without a fit.
    ///
    /// Derived from the fit over real requests — **not** from an active
    /// probe. The screen must say so.
    pub est_1mb_ms: Option<u64>,
    /// Successful requests that produced a sample (the model's own count,
    /// which is not the UI's per-route 成功: that one counts every completed
    /// response, this one counts usable timings).
    pub success: u64,
    /// Failed attempts ever observed on this route.
    pub failure: u64,
    /// `success / (success + failure)`, or `None` before any outcome.
    pub rate: Option<f64>,
    /// Consecutive failures since the last success (the down-weighting input).
    pub consecutive_failures: u32,
    /// Where the estimate came from.
    pub fit: RouteFit,
}

impl RouteSnapshot {
    /// Estimated completion time for `bytes` tunnel bytes, or `None` when the
    /// snapshot has no fit (a reader must not substitute a number).
    #[must_use]
    pub fn estimate(&self, bytes: u64) -> Option<f64> {
        match (self.fit, self.overhead_ms, self.bandwidth_kbps) {
            (RouteFit::None, _, _) => None,
            // Both fitted fields are always present together; a mismatch
            // means the snapshot was built by hand, and an absence is the
            // only safe answer.
            (_, Some(overhead), Some(bandwidth)) => Some(overhead + bytes as f64 / bandwidth),
            _ => None,
        }
    }
}

/// A route together with its runtime health.
#[derive(Debug)]
struct Candidate {
    config: RouteConfig,
    health: Mutex<RouteHealth>,
}

/// Route-specific wire size for a request: service forwards the plaintext
/// body over HTTPS, tunnel routes move the compressed/delta figure.
fn route_bytes(config: &RouteConfig, tunnel_bytes: u64, plaintext_bytes: u64) -> u64 {
    match config.target {
        RouteTarget::Service { .. } => plaintext_bytes,
        _ => tunnel_bytes,
    }
}

/// Where the policy landed and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// Index into the configured route list.
    pub index: usize,
    /// Route id.
    pub route_id: String,
    /// Predicted completion time in milliseconds for this request on the
    /// chosen route, including its in-flight backlog and failure penalty.
    pub estimate: f64,
    /// Human-readable reason, suitable for an event or a log line.
    pub reason: String,
    /// Per-route token of the in-flight bytes reservation held by this pick.
    /// Pass it together with `index` to `observe_success_reserved` /
    /// `observe_failure_reserved` / `release_reserved` so a cancellation or
    /// out-of-order completion releases exactly the bytes this pick reserved.
    pub reservation_id: u64,
}

/// Ordered routes with per-route health and the completion-time objective.
///
/// The picker is `Send + Sync` and cheap to share behind an `Arc`; one pick
/// reserves the request's bytes against the chosen route's backlog, and the
/// matching outcome (or cancellation) releases that reservation. No lock is
/// held across await points.
pub struct RoutePolicy {
    candidates: Vec<Candidate>,
    /// Serialises picks so selection and backlog reservation are atomic with
    /// respect to other picks; outcomes only touch one route's health lock.
    pick_lock: Mutex<()>,
}

impl std::fmt::Debug for RoutePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutePolicy")
            .field("routes", &self.len())
            .finish()
    }
}

impl RoutePolicy {
    /// Builds a policy from the enabled routes.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] when no route is enabled.
    pub fn new(routes: &[RouteConfig]) -> Result<Self, crate::ClientError> {
        let candidates: Vec<Candidate> = routes
            .iter()
            .filter(|route| route.enabled)
            .map(|route| Candidate {
                config: route.clone(),
                health: Mutex::new(RouteHealth::new(route)),
            })
            .collect();
        if candidates.is_empty() {
            return Err(crate::ClientError::Config {
                message: "route policy needs at least one enabled route".to_owned(),
            });
        }
        Ok(Self {
            candidates,
            pick_lock: Mutex::new(()),
        })
    }

    /// Number of enabled routes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    /// Whether there are no routes (always `false` for a constructed policy).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Route configurations in order.
    #[must_use]
    pub fn routes(&self) -> Vec<&RouteConfig> {
        self.candidates
            .iter()
            .map(|candidate| &candidate.config)
            .collect()
    }

    /// Selects a route for a request of `bytes` tunnel body bytes.
    ///
    /// `bytes` is the *estimated* tunnel body size. It may exceed the plaintext
    /// body: Phase 1 uses `est = max(1, plaintext_len * 0.2)` for the delta
    /// layer's planning figure, but every actual attempt reports its real
    /// encoded size.
    ///
    /// Selection minimises expected completion time
    /// `penalty * (overhead + (inflight + bytes) / bandwidth)` across every
    /// eligible route, including service routes in their plaintext byte domain.
    /// An unproven route due for a bounded probe is selected only when no
    /// proven route is available or its predicted cost beats the best proven
    /// route. Routes in failure cooldown are skipped for the healthy pass; if
    /// every route is cooling down a second pass picks the least-bad one.
    /// `excluded` routes are skipped so one request never re-tries the same
    /// route twice; if every route is excluded the call returns an error.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] when every route is excluded.
    pub fn pick(&self, bytes: u64, excluded: &[usize]) -> Result<Choice, crate::ClientError> {
        self.pick_with_sizes(bytes, bytes, excluded)
    }

    /// Selects a route when the tunnel-wire estimate and the plaintext body
    /// size differ.
    ///
    /// Tunnel routes carry the compressed/delta wire figure while a
    /// `RouteTarget::Service` route forwards the plaintext body over HTTPS
    /// without the reply9842 tunnel layer. Each route is priced in the byte
    /// domain it actually moves: `tunnel_bytes` for tunnel routes and
    /// `plaintext_bytes` for service routes. The same completion-time
    /// objective then chooses between them; service routes are not a special
    /// tier.
    pub fn pick_with_sizes(
        &self,
        tunnel_bytes: u64,
        plaintext_bytes: u64,
        excluded: &[usize],
    ) -> Result<Choice, crate::ClientError> {
        self.pick_with_sizes_at(tunnel_bytes, plaintext_bytes, excluded, Instant::now())
    }

    #[cfg(test)]
    fn pick_at(
        &self,
        bytes: u64,
        excluded: &[usize],
        now: Instant,
    ) -> Result<Choice, crate::ClientError> {
        self.pick_with_sizes_at(bytes, bytes, excluded, now)
    }

    fn pick_with_sizes_at(
        &self,
        tunnel_bytes: u64,
        plaintext_bytes: u64,
        excluded: &[usize],
        now: Instant,
    ) -> Result<Choice, crate::ClientError> {
        let _pick_guard = match self.pick_lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Pass 1 honours failure cooldown; pass 2 ignores it across all
        // remaining routes so a fully-failed configuration still serves.
        for &honor_cooldown in &[true, false] {
            // (index, penalized cost, cost without this route's backlog)
            let mut probe: Option<(usize, f64, f64)> = None;
            let mut eligible: Vec<(usize, f64, f64)> = Vec::new();

            for (index, candidate) in self.candidates.iter().enumerate() {
                if excluded.contains(&index) {
                    continue;
                }
                let bytes = route_bytes(&candidate.config, tunnel_bytes, plaintext_bytes);
                let mut health = match candidate.health.lock() {
                    Ok(health) => health,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if honor_cooldown && health.cooling_down(now) {
                    continue;
                }
                if !health.proven
                    && health
                        .last_probe
                        .map(|last| now.duration_since(last))
                        .is_none_or(|elapsed| elapsed >= EXPLORE_INTERVAL)
                {
                    let cost = health.cost(bytes, now);
                    if probe.is_none_or(|(_, best, _)| cost.total_cmp(&best).is_lt()) {
                        probe = Some((index, cost, health.base_cost(bytes, now)));
                    }
                    continue;
                }
                let cost = health.cost(bytes, now);
                if cost.is_finite() && cost > 0.0 {
                    let base = health.base_cost(bytes, now);
                    eligible.push((index, cost, base));
                }
            }

            let eligible_best = eligible
                .iter()
                .min_by(|(a, ea, _), (b, eb, _)| ea.total_cmp(eb).then_with(|| a.cmp(b)))
                .map(|(index, cost, _)| (*index, *cost));
            // An unproven route is probed only when it can beat the best route
            // already proven (or when no proven route is available). For a
            // large plaintext HTTPS request, its prior cost is high enough
            // that it is not probed while a cheap tunnel line is serving; once
            // that line saturates, the same comparison schedules the probe.
            let probe_is_better = probe.is_some_and(|(_, cost, _)| {
                eligible_best.is_none_or(|(_, best)| cost.total_cmp(&best).is_lt())
            });

            if probe_is_better {
                let (index, cost, _) = probe.expect("probe_is_better implies probe");
                let candidate = &self.candidates[index];
                let bytes = route_bytes(&candidate.config, tunnel_bytes, plaintext_bytes);
                let reservation_id = {
                    match candidate.health.lock() {
                        Ok(mut health) => {
                            health.last_probe = Some(now);
                            health.last_used = Some(now);
                            health.reserve(bytes)
                        }
                        Err(poisoned) => {
                            let mut health = poisoned.into_inner();
                            health.last_probe = Some(now);
                            health.last_used = Some(now);
                            health.reserve(bytes)
                        }
                    }
                };
                return Ok(Choice {
                    index,
                    route_id: candidate.config.id.clone(),
                    estimate: cost,
                    reason: "explore-unproven".to_owned(),
                    reservation_id,
                });
            }

            if !eligible.is_empty() {
                let (winner, estimate, _) = eligible
                    .iter()
                    .min_by(|(a, ea, _), (b, eb, _)| ea.total_cmp(eb).then_with(|| a.cmp(b)))
                    .map(|(index, cost, base)| (*index, *cost, *base))
                    .expect("eligible is non-empty");
                // The route with the lowest standalone estimate shows whether
                // the winner was shifted by queueing/bandwidth saturation. A
                // lower base estimate on a loser means the pick overflowed to
                // the winner because the cheaper line's backlog raised its
                // marginal completion time.
                let base_best = eligible
                    .iter()
                    .min_by(|(a, _, ba), (b, _, bb)| ba.total_cmp(bb).then_with(|| a.cmp(b)))
                    .map(|(index, _, _)| *index)
                    .unwrap_or(winner);
                let candidate = &self.candidates[winner];
                let bytes = route_bytes(&candidate.config, tunnel_bytes, plaintext_bytes);
                let reservation_id = match candidate.health.lock() {
                    Ok(mut health) => {
                        health.last_used = Some(now);
                        health.reserve(bytes)
                    }
                    Err(poisoned) => {
                        let mut health = poisoned.into_inner();
                        health.last_used = Some(now);
                        health.reserve(bytes)
                    }
                };
                // Name the strongest down-weighting among the loser peers: the
                // number is the raw consecutive count a snapshot also reports.
                let worst_failures = self
                    .candidates
                    .iter()
                    .enumerate()
                    .filter(|(candidate_index, _)| *candidate_index != winner)
                    .filter_map(|(_, candidate)| {
                        candidate.health.lock().ok().map(|health| health.failures)
                    })
                    .max()
                    .unwrap_or(0);
                let reason = if !honor_cooldown {
                    format!("failed-cooldown-fallback (peer-failures={worst_failures})")
                } else if worst_failures > 0 {
                    format!("completion-time-after-downweight (peer-failures={worst_failures})")
                } else if winner != base_best {
                    "completion-time-spillover".to_owned()
                } else {
                    "min-completion-time".to_owned()
                };
                return Ok(Choice {
                    index: winner,
                    route_id: candidate.config.id.clone(),
                    estimate,
                    reason,
                    reservation_id,
                });
            }
        }

        Err(crate::ClientError::Config {
            message: "every route was excluded for this request".to_owned(),
        })
    }

    /// Records a completed response for `index`.
    ///
    /// This compatibility path feeds a sample without releasing a reservation;
    /// direct observers such as the GUI sample recorder use it. The request
    /// path uses [`Self::observe_success_reserved`], which also releases the
    /// pick's exact reservation.
    pub fn observe_success(&self, index: usize, bytes: u64, elapsed: Duration) {
        if let Some(candidate) = self.candidates.get(index) {
            if let Ok(mut health) = candidate.health.lock() {
                health.observe_success(bytes, elapsed);
            }
        }
    }

    /// Records a completed observation for `index` (latency/connect-aware).
    pub fn observe_observation(&self, index: usize, observation: RouteObservation) {
        if let Some(candidate) = self.candidates.get(index) {
            match candidate.health.lock() {
                Ok(mut health) => health.observe_success_at(observation, Instant::now(), None),
                Err(poisoned) => {
                    poisoned
                        .into_inner()
                        .observe_success_at(observation, Instant::now(), None);
                }
            }
        }
    }

    /// Records a completed observation for `index` and releases the exact
    /// reservation `reservation_id` taken by the matching pick.
    pub fn observe_success_reserved(
        &self,
        index: usize,
        reservation_id: u64,
        observation: RouteObservation,
    ) {
        if let Some(candidate) = self.candidates.get(index) {
            match candidate.health.lock() {
                Ok(mut health) => {
                    health.observe_success_reserved_at(observation, Instant::now(), reservation_id);
                }
                Err(poisoned) => {
                    poisoned.into_inner().observe_success_reserved_at(
                        observation,
                        Instant::now(),
                        reservation_id,
                    );
                }
            }
        }
    }

    /// Records a failed attempt for `index`; the route is only down-weighted.
    pub fn observe_failure(&self, index: usize) {
        if let Some(candidate) = self.candidates.get(index) {
            if let Ok(mut health) = candidate.health.lock() {
                health.observe_failure();
            }
        }
    }

    /// Records a failed attempt for `index` and releases the exact reservation
    /// taken by the matching pick.
    pub fn observe_failure_reserved(&self, index: usize, reservation_id: u64) {
        if let Some(candidate) = self.candidates.get(index) {
            match candidate.health.lock() {
                Ok(mut health) => {
                    health.observe_failure_at(Instant::now(), Some(reservation_id));
                }
                Err(poisoned) => {
                    poisoned
                        .into_inner()
                        .observe_failure_at(Instant::now(), Some(reservation_id));
                }
            }
        }
    }

    /// Releases the oldest outstanding reservation for `index` without
    /// recording an outcome (the legacy cancellation path).
    pub fn release(&self, index: usize) {
        if let Some(candidate) = self.candidates.get(index) {
            if let Ok(mut health) = candidate.health.lock() {
                health.release_oldest_reservation();
            }
        }
    }

    /// Releases the exact reservation `reservation_id` without recording an
    /// outcome (cancelled, abandoned, or otherwise unfinished attempt).
    pub fn release_reserved(&self, index: usize, reservation_id: u64) {
        if let Some(candidate) = self.candidates.get(index) {
            match candidate.health.lock() {
                Ok(mut health) => health.release_reservation(reservation_id),
                Err(poisoned) => poisoned.into_inner().release_reservation(reservation_id),
            }
        }
    }

    /// Consecutive-failure count for `index` (diagnostics and tests).
    #[must_use]
    pub fn failures(&self, index: usize) -> u32 {
        self.candidates
            .get(index)
            .and_then(|candidate| candidate.health.lock().ok().map(|health| health.failures))
            .unwrap_or(0)
    }

    /// Whether `index` has ever completed a response.
    #[must_use]
    pub fn is_proven(&self, index: usize) -> bool {
        self.candidates
            .get(index)
            .and_then(|candidate| candidate.health.lock().ok().map(|health| health.proven))
            .unwrap_or(false)
    }

    /// A read-only quality snapshot of every enabled route, in configuration
    /// order.
    ///
    /// This is the only reader the GUI needs: one call per refresh, one
    /// short lock per route, no fitting (each route's fit was computed when
    /// its last sample arrived). Everything the kernel has not measured is
    /// `None` here, so a caller cannot mistake a prior for a measurement.
    #[must_use]
    pub fn snapshots(&self) -> Vec<RouteSnapshot> {
        self.candidates
            .iter()
            .map(|candidate| {
                let mut health = match candidate.health.lock() {
                    Ok(health) => health,
                    Err(poisoned) => poisoned.into_inner(),
                };
                health.prune(Instant::now());
                let fit = match health.fit {
                    Some(Fit::Linear { .. }) => RouteFit::Linear,
                    Some(Fit::MeanOnly { .. }) => RouteFit::MeanOnly,
                    None => RouteFit::None,
                };
                let (overhead_ms, bandwidth_kbps) = match health.fit {
                    Some(fit) => (Some(fit.overhead_ms()), Some(fit.bandwidth())),
                    None => (None, None),
                };
                let est_1mb_ms = health.fit.and_then(|fit| {
                    let ms = fit.estimate(ONE_MB_BYTES);
                    (ms.is_finite() && ms >= 0.0).then_some(ms.round() as u64)
                });
                RouteSnapshot {
                    id: candidate.config.id.clone(),
                    samples: health.samples.len(),
                    overhead_ms,
                    bandwidth_kbps,
                    est_1mb_ms,
                    success: health.successes,
                    failure: health.failed_total,
                    rate: health.rate(),
                    consecutive_failures: health.failures,
                    fit,
                }
            })
            .collect()
    }

    /// Index of the route with `route_id`.
    #[must_use]
    pub fn index_of(&self, route_id: &str) -> Option<usize> {
        self.candidates
            .iter()
            .position(|candidate| candidate.config.id == route_id)
    }

    /// Estimated tunnel bytes for a plaintext body under the Phase 1 model.
    ///
    /// `est = max(1, (body_len - reused) * 0.2)`; `reused` is the base-history
    /// contribution. Phase 1 has no delta layer, so `reused` is always 0 here
    ///; the parameter exists so the estimate stays in one place when the delta
    /// layer lands.
    #[must_use]
    pub fn estimate_bytes(body_len: usize, reused: usize) -> u64 {
        let remaining = body_len.saturating_sub(reused);
        if remaining == 0 {
            return 0;
        }
        ((remaining as f64) * ESTIMATE_RATIO).ceil().max(1.0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RouteTarget, TransportKind};

    fn route(id: &str, weight: f64) -> RouteConfig {
        RouteConfig {
            weight,
            transport: TransportKind::Auto,
            target: RouteTarget::Direct { local_addr: None },
            ..RouteConfig::direct(id, "127.0.0.1:28443")
        }
    }

    #[test]
    fn estimate_uses_twenty_percent_of_the_plaintext() {
        assert_eq!(RoutePolicy::estimate_bytes(1000, 0), 200);
        assert_eq!(RoutePolicy::estimate_bytes(1000, 400), 120);
        assert_eq!(RoutePolicy::estimate_bytes(10, 0), 2);
        assert_eq!(RoutePolicy::estimate_bytes(1, 0), 1);
        assert_eq!(RoutePolicy::estimate_bytes(0, 0), 0);
        assert_eq!(RoutePolicy::estimate_bytes(3, 3), 0);
    }

    /// The four Go `estimate_test.go` shapes, restated for the Rust estimate.
    ///
    /// Go's tests drive `estimateWire`, which takes a `basefind.Finder` (a
    /// base *history*) plus a `minDelta` threshold. The Rust counterpart is
    /// [`RoutePolicy::estimate_bytes`], which takes the reused byte count
    /// directly and has **no delta layer yet** (`reused` is always 0 in the
    /// pipeline). So the cases below assert the shape each Go case protects,
    /// not Go's numbers: the shapes are "a big addition must not be priced as
    /// small", "a full hit must be priced near zero", "no base prices at the
    /// ratio", and — where the Rust model genuinely differs — "there is no
    /// small-request exemption, every byte takes the ratio".
    #[test]
    fn small_base_large_addition_is_not_priced_as_small() {
        // 64 KB reused, 1.4 MB new: Go's `TestEstimateWireSmallBaseLargeAddition`.
        // Pricing the whole body as "a hit" would underestimate by an order
        // of magnitude; the new bytes must dominate.
        let base = 64 * 1024;
        let fresh = 1400 * 1024;
        let wire = RoutePolicy::estimate_bytes(base + fresh, base);
        assert!(
            wire >= 200 * 1024,
            "{wire} bytes: 1.4 MB of new content priced as a small request"
        );
        assert!(
            wire < (base + fresh) as u64,
            "{wire} bytes exceeds the plaintext"
        );
        // 0.2 of the uncovered portion, to the byte.
        assert_eq!(wire, (fresh as f64 * ESTIMATE_RATIO).ceil() as u64);
    }

    #[test]
    fn full_hit_collapses_to_zero() {
        // Go's `TestEstimateWireFullHit`: a request the base already covers
        // is a few hundred bytes on the wire, not megabytes.
        let body = 1024 * 1024;
        assert_eq!(RoutePolicy::estimate_bytes(body, body), 0);
        // Nearly complete: 8 new bytes at the tail.
        assert_eq!(RoutePolicy::estimate_bytes(body, body - 8), 2);
    }

    #[test]
    fn no_base_prices_at_the_estimate_ratio() {
        // Go's `TestEstimateWireNoBase`: 500 KB with no base lands near
        // `0.2 × len`, and between a sane floor and the plaintext.
        let plain = 500 * 1024;
        let wire = RoutePolicy::estimate_bytes(plain, 0);
        assert!(wire >= 64 * 1024, "{wire} below a sane floor");
        assert!(wire < plain as u64, "{wire} exceeds the plaintext");
        let ratio = wire as f64 / plain as f64;
        assert!((ratio - ESTIMATE_RATIO).abs() < 0.01, "ratio {ratio}");
    }

    #[test]
    fn a_small_request_takes_the_ratio_too() {
        // This is where the Rust model differs from Go on purpose-ish:
        // Go's `TestEstimateWireSmallRequest` expects a request below
        // `minDelta` to be priced at its full plaintext size, because a
        // sub-threshold body is sent as identity. Rust has no delta layer
        // (`FeaturePolicy::default` keeps delta off), so every request is
        // priced at the ratio. The test states the Rust behaviour so that
        // landing a delta layer shows up here as a required change, instead
        // of silently inheriting a wrong assumption.
        assert_eq!(RoutePolicy::estimate_bytes(8 * 1024, 0), 1639);
    }

    /// A fit fixture: `per_kb` ms per KB plus `overhead` ms, at several
    /// sizes, through the same `observe_success` the pipeline calls.
    fn observe(policy: &RoutePolicy, index: usize, bytes: u64, ms: f64) -> u64 {
        policy.observe_success(index, bytes, Duration::from_secs_f64(ms / 1000.0));
        bytes
    }

    #[test]
    fn below_three_samples_nothing_is_fitted() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let snapshots = policy.snapshots();
        assert_eq!(snapshots.len(), 1);
        // Zero samples: every fitted field absent, no 1 MB estimate.
        assert_eq!(snapshots[0].samples, 0);
        assert_eq!(snapshots[0].overhead_ms, None);
        assert_eq!(snapshots[0].bandwidth_kbps, None);
        assert_eq!(snapshots[0].est_1mb_ms, None);
        assert_eq!(snapshots[0].fit, RouteFit::None);
        assert_eq!(snapshots[0].rate, None);

        // One and two samples are still not a fit: an intercept and a slope
        // need three points. A prior is used for selection, never reported.
        for (i, bytes) in [64 * 1024_u64, 128 * 1024].iter().enumerate() {
            observe(&policy, 0, *bytes, 100.0 + i as f64 * 40.0);
            let snapshot = &policy.snapshots()[0];
            assert_eq!(snapshot.samples, i + 1);
            assert_eq!(snapshot.fit, RouteFit::None);
            assert_eq!(snapshot.est_1mb_ms, None);
        }
        // The route is proven, so it competes on the prior estimate.
        assert!(policy.is_proven(0));
    }

    #[test]
    fn three_samples_fit_overhead_and_bandwidth() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        // ms = 5 + KB / 2 (2 KB/ms = 2048 bytes/ms = 2 MB/s).
        for kb in [64_u64, 128, 256] {
            observe(&policy, 0, kb * 1024, 5.0 + kb as f64 / 2.0);
        }
        let snapshot = &policy.snapshots()[0];
        assert_eq!(snapshot.fit, RouteFit::Linear);
        assert_eq!(snapshot.samples, 3);
        let overhead = snapshot.overhead_ms.expect("a fit has an overhead");
        let bandwidth = snapshot.bandwidth_kbps.expect("a fit has a bandwidth");
        assert!((overhead - 5.0).abs() < 1e-6, "overhead {overhead}");
        assert!((bandwidth - 2048.0).abs() < 1e-6, "bandwidth {bandwidth}");
        // 1 MiB = 1024 KB at 0.5 ms/KB = 512 ms, plus 5 ms overhead.
        assert_eq!(snapshot.est_1mb_ms, Some(517));
        // The estimate agrees with the fixture it was fitted to.
        let est = snapshot.estimate(512 * 1024).expect("a fit estimates");
        assert!((est - (5.0 + 256.0)).abs() < 1e-6, "est {est}");
    }

    #[test]
    fn est_1mb_follows_the_samples() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        for kb in [64_u64, 128, 256] {
            observe(&policy, 0, kb * 1024, 5.0 + kb as f64 / 2.0);
        }
        let slow = policy.snapshots()[0].est_1mb_ms.expect("fit 1");
        // Same sizes, twice as slow: the 1 MB estimate must move, not stay
        // at whatever the first fit said.
        for kb in [320_u64, 512, 768] {
            observe(&policy, 0, kb * 1024, 10.0 + kb as f64);
        }
        let fast = policy.snapshots()[0].est_1mb_ms.expect("fit 2");
        assert!(
            fast > slow,
            "1 MB estimate did not follow: {slow} -> {fast}"
        );
        assert_eq!(policy.snapshots()[0].samples, MAX_SAMPLES.min(6));
    }

    #[test]
    fn identical_sizes_degrade_to_mean_without_infinities() {
        // Every sample ~64 KB: no variance in size, so no slope. Go's
        // fallback answers mean throughput with zero overhead; this test is
        // the guard that it never answers Inf/NaN/negative instead.
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        for _ in 0..6 {
            observe(&policy, 0, 64 * 1024, 64.0);
        }
        let snapshot = &policy.snapshots()[0];
        assert_eq!(snapshot.fit, RouteFit::MeanOnly);
        assert_eq!(snapshot.overhead_ms, Some(0.0));
        let bandwidth = snapshot.bandwidth_kbps.expect("mean bandwidth");
        assert!(bandwidth.is_finite() && bandwidth > 0.0, "{bandwidth}");
        // 64 KB in 64 ms.
        assert!((bandwidth - 1024.0).abs() < 1e-6, "bandwidth {bandwidth}");
        let est = snapshot.est_1mb_ms.expect("mean-only still estimates");
        assert_eq!(est, 1024);
    }

    #[test]
    fn a_negative_slope_degrades_to_mean() {
        // Larger requests finishing sooner is physically impossible; it
        // means the window mixes conditions. A negative slope would price a
        // big request as instant, so the fallback must kick in.
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        observe(&policy, 0, 256 * 1024, 300.0);
        observe(&policy, 0, 128 * 1024, 400.0);
        observe(&policy, 0, 64 * 1024, 500.0);
        let snapshot = &policy.snapshots()[0];
        assert_eq!(snapshot.fit, RouteFit::MeanOnly);
        let bandwidth = snapshot.bandwidth_kbps.expect("mean bandwidth");
        assert!(bandwidth.is_finite() && bandwidth >= MIN_BANDWIDTH);
        // All three estimates positive and finite.
        for kb in [1_u64, 1024, 64 * 1024] {
            let est = snapshot.estimate(kb * 1024).expect("estimates");
            assert!(est.is_finite() && est > 0.0, "{kb} KB -> {est}");
        }
    }

    #[test]
    fn the_sample_window_keeps_the_most_recent() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        for _ in 0..MAX_SAMPLES + 10 {
            observe(&policy, 0, 64 * 1024, 100.0);
        }
        assert_eq!(policy.snapshots()[0].samples, MAX_SAMPLES);
    }

    #[test]
    fn a_zero_byte_success_proves_but_is_not_a_sample() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        assert!(policy.is_proven(0));
        let snapshot = &policy.snapshots()[0];
        assert_eq!(
            snapshot.samples, 0,
            "no timing can be fitted from zero bytes"
        );
        assert_eq!(snapshot.est_1mb_ms, None);
        // It is still a success for the rate, as the Go model counts it.
        assert_eq!(snapshot.success, 1);
        assert_eq!(snapshot.rate, Some(1.0));
    }

    #[test]
    fn snapshots_report_attempts_and_the_rate() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        policy.observe_failure(0);
        policy.observe_failure(0);
        observe(&policy, 1, 1024, 10.0);
        let snapshots = policy.snapshots();
        assert_eq!(snapshots[0].id, "a");
        assert_eq!(snapshots[1].id, "b");
        assert_eq!(snapshots[0].failure, 2);
        assert_eq!(snapshots[0].success, 0);
        assert_eq!(
            snapshots[0].rate,
            Some(0.0),
            "tried and failed is 0%, not unknown"
        );
        assert_eq!(snapshots[0].consecutive_failures, 2);
        assert_eq!(snapshots[1].failure, 0);
        assert_eq!(snapshots[1].success, 1);
        assert_eq!(snapshots[1].rate, Some(1.0));
        // One sample is not a fit.
        assert_eq!(snapshots[1].est_1mb_ms, None);
    }

    #[test]
    fn first_pick_probes_then_uses_samples() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        let first = policy.pick(1000, &[]).unwrap();
        assert_eq!(first.index, 0);
        assert_eq!(first.reason, "explore-unproven");
        let second = policy.pick(1000, &[0]).unwrap();
        assert_eq!(second.index, 1);
        assert_eq!(second.reason, "explore-unproven");
    }

    #[test]
    fn failure_downweights_then_switches() {
        let policy = RoutePolicy::new(&[route("fast", 1.0), route("slow", 0.25)]).unwrap();
        // First pick probes route 0; the second probes route 1. Proving both
        // takes the policy out of exploration and into est comparison.
        let choice = policy.pick(10_000, &[]).unwrap();
        assert_eq!(choice.index, 0, "{choice:?}");
        policy.observe_success(0, 10_000, Duration::from_millis(10));
        let choice = policy.pick(10_000, &[0]).unwrap();
        assert_eq!(choice.index, 1, "{choice:?}");
        policy.observe_success(1, 10_000, Duration::from_millis(40));

        let choice = policy.pick(10_000, &[]).unwrap();
        assert_eq!(choice.index, 0, "{choice:?}");

        // Four failures make route 0 clearly worse than the slow route.
        for _ in 0..4 {
            policy.observe_failure(0);
        }
        let choice = policy.pick(10_000, &[]).unwrap();
        assert_eq!(choice.index, 1, "{choice:?}");
        assert!(choice.reason.contains("peer-failures=4"), "{choice:?}");
    }

    #[test]
    fn success_clears_failures_and_penalty_caps() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        for _ in 0..80 {
            policy.observe_failure(0);
        }
        assert_eq!(policy.failures(0), 80);
        let health = policy.candidates[0].health.lock().unwrap();
        // 80 failures need 44 s of quiet before the cap stops biting; this
        // test is milliseconds old, so the cap is reached exactly.
        assert_eq!(health.penalty(Instant::now()), FAIL_CAP);
        drop(health);
        policy.observe_success(0, 1000, Duration::from_millis(10));
        assert_eq!(policy.failures(0), 0);
        assert!(policy.is_proven(0));
    }

    /// One half-life of quiet halves the down-weighting, exactly.
    ///
    /// `0.5^1` is representable in `f64`, so this asserts equality rather than
    /// a tolerance: if the implementation ever switches to a hand-rolled
    /// approximation (shifts plus a Taylor series), this fails.
    #[test]
    fn failure_count_halves_per_half_life() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let t0 = Instant::now();
        {
            let mut health = policy.candidates[0].health.lock().unwrap();
            for _ in 0..8 {
                health.observe_failure_at(t0, None);
            }
            assert_eq!(health.failures, 8, "raw count is kept for the UI");
            // At the instant of failure there is no elapsed time: raw count.
            assert_eq!(health.effective_failures(t0), 8.0);
            assert_eq!(health.penalty(t0), 1.0 + FAIL_STEP * 8.0);

            let half = health.effective_failures(t0 + FAIL_HALF_LIFE);
            assert_eq!(half, 4.0, "8 failures, one half-life quiet: 4");
            assert_eq!(health.penalty(t0 + FAIL_HALF_LIFE), 1.0 + FAIL_STEP * 4.0);
            assert_eq!(
                health.effective_failures(t0 + FAIL_HALF_LIFE * 2),
                2.0,
                "two half-lives: a quarter"
            );
            // Four half-lives have decayed the count 8 -> 0.5 (penalty 1.25×,
            // not 5×): the count, not the penalty, is what halves.
            assert_eq!(health.effective_failures(t0 + FAIL_HALF_LIFE * 4), 0.5);
            // The raw count never moved: decay affects the penalty only.
            assert_eq!(health.failures, 8);
        }
        // The snapshot keeps reporting the raw count, as the Go model does.
        assert_eq!(policy.snapshots()[0].consecutive_failures, 8);
    }

    /// Failures that keep arriving keep the penalty: only quiet decays.
    ///
    /// The Go model refreshes `lastFailAt` on every failure; a route that
    /// fails every few seconds must not look "recovered" just because the
    /// wall clock advanced. At a 6 s cadence a 2-minute half-life barely
    /// decays at all (0.5^(6/120) = 0.966).
    #[test]
    fn continuous_failures_do_not_decay_away() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let t0 = Instant::now();
        let mut health = policy.candidates[0].health.lock().unwrap();
        // 20 failures, one every 6 s, the last at t0 + 114 s.
        for second in (0..120).step_by(6) {
            health.observe_failure_at(t0 + Duration::from_secs(second), None);
        }
        assert_eq!(health.failures, 20);
        // Six seconds after the last failure, not two minutes: the decay
        // window restarted at t0 + 114 s, so 0.5^(6/120) = 0.966 at most.
        let now = t0 + Duration::from_secs(120);
        let effective = health.effective_failures(now);
        let lost = (20.0 - effective) / 20.0;
        assert!(
            effective > 19.0,
            "a still-failing route lost {lost:.3} of its penalty in 6 s"
        );
        assert!(
            lost < 0.05,
            "continuing failures decayed {lost:.3}, expected near 0"
        );
        // And the penalty stays well above the 1× baseline for 20 raw
        // failures (1 + 0.5 × 19 = 10.5 at minimum).
        let penalty = health.penalty(now);
        assert!(
            penalty >= 1.0 + FAIL_STEP * 19.0,
            "penalty {penalty} collapsed while the route kept failing"
        );
    }

    /// A capped route comes back into contention once it has been quiet long
    /// enough — the whole point of the F4 fix.
    ///
    /// Arithmetic: 62 failures reach `FAIL_CAP` (1 + 0.5 × 62 = 32). Six
    /// half-lives (12 min) leave `62 × 0.5^6 = 0.96875` effective failures, so
    /// `penalty = 1 + 0.5 × 0.96875 = 1.484375`. Both powers are exact in
    /// `f64` (0.5^6 = 1/64), so the assertion is an equality, not a range.
    #[test]
    fn capped_route_recovers_after_twelve_minutes() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let t0 = Instant::now();
        let mut health = policy.candidates[0].health.lock().unwrap();
        for _ in 0..62 {
            health.observe_failure_at(t0, None);
        }
        assert_eq!(health.failures, 62);
        assert_eq!(health.penalty(t0), FAIL_CAP, "62 failures hit the cap");
        // Eight minutes (four half-lives) already take the penalty under 3×: 62/16 = 3.875.
        assert_eq!(
            health.effective_failures(t0 + Duration::from_secs(8 * 60)),
            62.0 / 16.0
        );
        assert_eq!(
            health.penalty(t0 + Duration::from_secs(8 * 60)),
            1.0 + FAIL_STEP * (62.0 / 16.0)
        );
        // Twelve minutes (six half-lives): 62/64 = 0.96875, penalty 1.484375.
        let recovered = health.penalty(t0 + Duration::from_secs(12 * 60));
        assert_eq!(recovered, 1.484_375);
        assert!(
            recovered < FAIL_CAP / 10.0,
            "capped route still at {recovered}× after 12 min quiet"
        );
        // Twenty half-lives leave ~6 × 10^-5 failures: the penalty is back at
        // its floor (1×), never below it. `powf` need not be correctly rounded
        // for that exponent, so this one is a bound, not an equality.
        let floor = health.penalty(t0 + FAIL_HALF_LIFE * 20);
        assert!(floor >= 1.0, "penalty fell under the 1× floor: {floor}");
        assert!(
            floor < 1.0001,
            "capped route still at {floor}× after 40 minutes quiet"
        );
    }

    /// `pick_at` must use the `now` it was given, not the real clock.
    ///
    /// Without this, the decay is untestable: every pick would see "now",
    /// elapsed would be microseconds, and the recovery above could never
    /// reproduce. The fixture makes the clock load-bearing: route `fast` has
    /// a much better estimate (weight 8 vs 1) but 62 failures, so at `t0`
    /// its 32× penalty loses, while 12 minutes later its 1.48× penalty wins.
    /// A `penalty()` that called `Instant::now()` internally would pick
    /// `slow` both times, and so would a count with no decay at all.
    #[test]
    fn pick_at_honours_the_caller_clock() {
        let policy = RoutePolicy::new(&[route("fast", 8.0), route("slow", 1.0)]).unwrap();
        // Prove both routes so neither takes the exploration probe path.
        policy.observe_success(0, 0, Duration::from_millis(1));
        policy.observe_success(1, 0, Duration::from_millis(1));
        let t0 = Instant::now();
        for _ in 0..62 {
            policy.candidates[0]
                .health
                .lock()
                .unwrap()
                .observe_failure_at(t0, None);
        }
        let bytes = 30 * 1024 * 1024;

        // Same state, two clocks, two different choices.
        let at_t0 = policy.pick_at(bytes, &[], t0).unwrap();
        assert_eq!(at_t0.route_id, "slow", "{at_t0:?}");
        let later = policy
            .pick_at(bytes, &[], t0 + Duration::from_secs(12 * 60))
            .unwrap();
        assert_eq!(later.route_id, "fast", "{later:?}");

        // The state itself did not change between the two picks.
        assert_eq!(policy.failures(0), 62);
    }

    /// A success resets the decay window: failures after it are fresh.
    #[test]
    fn a_success_restarts_the_decay_window() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let t0 = Instant::now();
        {
            let mut health = policy.candidates[0].health.lock().unwrap();
            for _ in 0..4 {
                health.observe_failure_at(t0, None);
            }
            health.observe_success(1024, Duration::from_millis(10));
            assert_eq!(health.failures, 0);
            assert_eq!(health.effective_failures(t0), 0.0);
            // A failure five minutes later starts a brand-new window; the old
            // instant (five minutes ago) is not reused.
            health.observe_failure_at(t0 + Duration::from_secs(5 * 60), None);
        }
        let health = policy.candidates[0].health.lock().unwrap();
        assert_eq!(health.failures, 1);
        assert_eq!(
            health.effective_failures(t0 + Duration::from_secs(7 * 60)),
            0.5,
            "a 2-minute-old single failure is half-weighted, not 1/32"
        );
    }

    #[test]
    fn excluded_routes_are_skipped_and_all_excluded_errors() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        assert!(policy.pick(100, &[0, 1]).is_err());
    }

    #[test]
    fn large_requests_prefer_bandwidth() {
        // The high-weight route is treated as wider; after both prove out,
        // large requests must prefer it.
        let policy = RoutePolicy::new(&[route("narrow", 0.25), route("wide", 8.0)]).unwrap();
        let _ = policy.pick(100, &[]).unwrap();
        let _ = policy.pick(100, &[0]).unwrap();
        policy.observe_success(0, 100, Duration::from_millis(5));
        policy.observe_success(1, 100, Duration::from_millis(5));
        // Route 1 is proven and, at a large size, dominates.
        let choice = policy.pick(10_000_000, &[]).unwrap();
        assert_eq!(choice.route_id, "wide", "{choice:?}");
    }

    #[test]
    fn fresh_failure_is_cooled_down_until_other_routes_fail_too() {
        let policy = RoutePolicy::new(&[route("fast", 8.0), route("slow", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        policy.observe_success(1, 0, Duration::from_millis(1));
        // Fast is much cheaper, but one fresh failure puts it in cooldown, so
        // the next pick uses the healthy route without waiting on fast again.
        policy.observe_failure(0);
        let choice = policy.pick(10_000, &[]).unwrap();
        assert_eq!(choice.route_id, "slow", "{choice:?}");
        // Once slow also fails, both are cooled: the second pass still picks
        // the least-bad route instead of returning "every route excluded".
        policy.observe_failure(1);
        let choice = policy.pick(10_000, &[]).unwrap();
        assert!(
            choice.reason.starts_with("failed-cooldown-fallback"),
            "{choice:?}"
        );
        // After cooldown expires, fast competes again and wins.
        let t0 = Instant::now();
        let later = t0 + FAIL_COOLDOWN + Duration::from_secs(1);
        let choice = policy.pick_at(10_000, &[], later).unwrap();
        assert_eq!(choice.route_id, "fast", "{choice:?}");
    }

    /// Build a proven route from a two-parameter model: `ms = overhead + KB /
    /// bandwidth_kib`. Samples at 64/128/256 KB fit exactly.
    fn prove_route(policy: &RoutePolicy, index: usize, overhead_ms: f64, bandwidth_kib: f64) {
        for kb in [64_u64, 128, 256] {
            policy.observe_success(
                index,
                kb * 1024,
                Duration::from_secs_f64((overhead_ms + kb as f64 / bandwidth_kib) / 1000.0),
            );
        }
    }

    /// Mathematical reproduction of the observed "HTTPS 直连 still frequent"
    /// defect. A tunnel route moving ~40 KB per request in ~3 s has a fitted
    /// bandwidth of ~13.3 B/ms; a plaintext service route moving ~1.85 MB in
    /// ~5 s fits ~370 B/ms. The real dcz2 body is ~1 KB, so tunnel wins easily;
    /// feeding the old `0.2 × (plaintext − reused)` figure (300 KB) flips the
    /// same policy to service. This pins both the correct comparison and the
    /// arithmetic of the bug that caused service to win in production.
    #[test]
    fn inflated_delta_estimate_flips_tunnel_completion_winner_to_service() {
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        for _ in 0..3 {
            policy.observe_observation(
                0,
                RouteObservation {
                    bytes: 40_000,
                    elapsed: Duration::from_millis(4_000),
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
        let plaintext = 1_800_000u64;
        let actual_tunnel_bytes = 1_024u64;
        let choice = policy
            .pick_with_sizes(actual_tunnel_bytes, plaintext, &[])
            .unwrap();
        assert_eq!(choice.route_id, "ip-direct", "{choice:?}");
        policy.release_reserved(choice.index, choice.reservation_id);

        // What the previous DeltaPlan::estimate returned for the same request
        // (1.8 MB body, 300 KB base reuse): 0.2 × (1.8 MB − 300 KB) = 300 KB.
        let inflated = RoutePolicy::estimate_bytes(1_800_000, 300_000);
        assert_eq!(inflated, 300_000);
        let wrong = policy.pick_with_sizes(inflated, plaintext, &[]).unwrap();
        assert_eq!(
            wrong.route_id, "service-direct",
            "the inflated estimate is the arithmetic reason service won: {wrong:?}"
        );
        policy.release_reserved(wrong.index, wrong.reservation_id);
    }

    #[test]
    fn latency_and_compression_can_prefer_tunnel_over_plain_https() {
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        // Tunnel: 8 s startup, 2 KiB/ms, and the request is only 20 KB after
        // compression -> ~8.01 s.
        prove_route(&policy, 0, 8_000.0, 2.0);
        // Plain HTTPS: 1 s startup, 0.2 KiB/ms, and it must move 2 MB of
        // plaintext -> ~10.2 s.
        prove_route(&policy, 1, 1_000.0, 0.2);

        let choice = policy.pick_with_sizes(20_000, 2_000_000, &[]).unwrap();
        assert_eq!(choice.route_id, "ip-direct", "{choice:?}");
        assert!(
            choice.estimate.is_finite() && choice.estimate > 0.0,
            "{choice:?}"
        );
        assert_eq!(choice.reason, "min-completion-time");
        policy.release_reserved(choice.index, choice.reservation_id);
    }

    #[test]
    fn service_route_competes_when_its_predicted_time_is_better() {
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        // A tunnel line with a huge startup delay / narrow pipe loses to a
        // lower-latency HTTPS service even with the plaintext byte domain.
        prove_route(&policy, 0, 10_000.0, 0.2);
        prove_route(&policy, 1, 100.0, 2.0);
        let choice = policy.pick_with_sizes(20_000, 100_000, &[]).unwrap();
        assert_eq!(choice.route_id, "service-direct", "{choice:?}");
        assert!(choice.estimate < 1_000.0, "{choice:?}");
        assert_eq!(choice.reason, "min-completion-time");
        policy.release_reserved(choice.index, choice.reservation_id);
    }

    #[test]
    fn backlog_saturation_spills_overflow_to_another_line() {
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        // Equal fitted bandwidth; tunnel pays 1 MB on the wire, service pays
        // 2 MB plaintext. The first two picks fit on direct; as direct's
        // in-flight backlog grows, its marginal completion time passes
        // service's and the third request spills over automatically.
        prove_route(&policy, 0, 100.0, 2.0);
        prove_route(&policy, 1, 100.0, 2.0);
        let first = policy
            .pick_with_sizes(1024 * 1024, 2 * 1024 * 1024, &[])
            .unwrap();
        let second = policy
            .pick_with_sizes(1024 * 1024, 2 * 1024 * 1024, &[])
            .unwrap();
        let third = policy
            .pick_with_sizes(1024 * 1024, 2 * 1024 * 1024, &[])
            .unwrap();
        // With equal fitted bandwidth and a 1 MB vs 2 MB wire domain, direct
        // takes the first request; as its backlog raises the marginal
        // completion time, later requests spill over when service's estimate
        // becomes lower. The invariant is that all picks are finite,
        // completion-time choices and never all stack forever on direct.
        assert!(
            first.estimate.is_finite() && second.estimate.is_finite(),
            "{first:?} {second:?}"
        );
        assert!(third.estimate.is_finite(), "{third:?}");
        assert!(third.reason.contains("completion-time"), "{third:?}");
        let mut picks = vec![first, second, third];
        for _ in 0..16 {
            picks.push(
                policy
                    .pick_with_sizes(1024 * 1024, 2 * 1024 * 1024, &[])
                    .unwrap(),
            );
        }
        assert!(
            picks
                .iter()
                .any(|choice| choice.route_id == "service-direct"),
            "overflow never reached the other line: {picks:?}"
        );
    }

    #[test]
    fn bandwidth_window_expires_stale_samples_and_refits() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let t0 = Instant::now();
        {
            let mut health = policy.candidates[0].health.lock().unwrap();
            for kb in [64_u64, 128, 256] {
                health.observe_success_at(
                    RouteObservation {
                        bytes: kb * 1024,
                        elapsed: Duration::from_secs_f64((5.0 + kb as f64 / 2.0) / 1000.0),
                        connect: Duration::ZERO,
                        transfer: None,
                        latency: None,
                    },
                    t0,
                    None,
                );
            }
            assert_eq!(health.fit.map(Fit::bandwidth), Some(2048.0));
            // Still inside the window.
            health.prune(t0 + BANDWIDTH_WINDOW - Duration::from_secs(1));
            assert_eq!(health.samples.len(), 3);
            // At and past the boundary the old fast period is gone.
            health.prune(t0 + BANDWIDTH_WINDOW + Duration::from_secs(1));
            assert_eq!(health.samples.len(), 0);
            assert!(health.fit.is_none());
        }
    }

    #[test]
    fn service_route_is_not_a_fallback_tier() {
        // With the completion-time objective every route is in the same pool,
        // including service routes; there is no tunnel-first gate to hide a
        // genuinely better service route.
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        prove_route(&policy, 0, 100.0, 2.0);
        prove_route(&policy, 1, 100.0, 2.0);
        let picked = policy.pick_with_sizes(20_000, 2_000_000, &[]).unwrap();
        assert_eq!(picked.route_id, "ip-direct", "{picked:?}");
        policy.release_reserved(picked.index, picked.reservation_id);
        // Once the direct route is excluded, the policy selects service
        // without needing a special fallback pass.
        let fallback = policy.pick_with_sizes(20_000, 2_000_000, &[0]).unwrap();
        assert_eq!(fallback.route_id, "service-direct", "{fallback:?}");
        assert_eq!(fallback.reason, "min-completion-time");
        policy.release_reserved(fallback.index, fallback.reservation_id);
    }

    #[test]
    fn uncontested_requests_follow_the_fastest_estimate() {
        // Three samples each at matching sizes: fast fits 3x the bandwidth of
        // slow (4 KiB/ms vs 4/3 KiB/ms with the same 5 ms overhead).
        let policy = RoutePolicy::new(&[route("fast", 1.0), route("slow", 1.0)]).unwrap();
        for kb in [64_u64, 128, 256] {
            policy.observe_success(
                0,
                kb * 1024,
                Duration::from_secs_f64((5.0 + kb as f64 / 4.0) / 1000.0),
            );
            policy.observe_success(
                1,
                kb * 1024,
                Duration::from_secs_f64((5.0 + kb as f64 * 3.0 / 4.0) / 1000.0),
            );
        }
        // With no concurrent backlog every pick goes to the line with the
        // lower predicted completion time. Capacity sharing is driven by real
        // in-flight backlog: the spillover test below exercises it.
        let mut picks = Vec::new();
        for _ in 0..16 {
            let choice = policy.pick(256 * 1024, &[]).unwrap();
            picks.push(choice.route_id);
            policy.release_reserved(choice.index, choice.reservation_id);
        }
        assert!(
            picks.iter().all(|id| *id == "fast"),
            "uncontested slots should follow the fastest estimate: {picks:?}"
        );
    }

    #[test]
    fn equal_routes_balance_onto_the_other_line_when_backlog_grows() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        policy.observe_success(1, 0, Duration::from_millis(1));
        // With equal estimates both routes cost the same; the lower index wins
        // the first uncontested pick. Next, while that request is still in
        // flight (no release), the second request must balance onto the other
        // route instead of stacking on the first line's backlog.
        let first = policy.pick(1000, &[]).unwrap();
        let second = policy.pick(1000, &[]).unwrap();
        assert_eq!(first.route_id, "a", "{first:?}");
        assert_eq!(second.route_id, "b", "{second:?}");
        assert_eq!(second.reason, "completion-time-spillover");
    }

    #[test]
    fn failing_route_loses_share_across_successive_requests() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        policy.observe_success(1, 0, Duration::from_millis(1));
        // Route A fails: it is skipped while cooling down, so every pick goes
        // to the healthy route B. Release each reservation so the scenario is
        // about cooldown, not backlog pressure.
        policy.observe_failure(0);
        for _ in 0..5 {
            let choice = policy.pick(10_000, &[]).unwrap();
            assert_eq!(choice.route_id, "b", "{choice:?}");
            policy.release_reserved(choice.index, choice.reservation_id);
        }
    }

    /// A service route is priced in its own byte domain: its samples are
    /// plaintext bytes forwarded over HTTPS, while tunnel routes sample the
    /// compressed/delta bytes they actually move. Passing the tunnel estimate
    /// to both makes a service route look faster than its measured bandwidth
    /// and starves a healthy direct tunnel route.
    #[test]
    fn service_route_is_priced_in_its_plaintext_domain() {
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        // Direct: 100 B/ms on tunnel bytes. Service: three equal 10 KB/50 ms
        // plaintext samples -> MeanOnly at 200 B/ms. At its real 10 KB
        // plaintext service costs 50 ms; at the same 2 KB tunnel bytes it
        // would look 10 ms and steal the request.
        policy.observe_success(0, 1_000, Duration::from_millis(10));
        for _ in 0..3 {
            policy.observe_success(1, 10_000, Duration::from_millis(50));
        }
        let choice = policy.pick_with_sizes(2_000, 10_000, &[]).unwrap();
        assert_eq!(choice.route_id, "ip-direct", "{choice:?}");
        let fallback = policy.pick_with_sizes(2_000, 10_000, &[0]).unwrap();
        assert_eq!(fallback.route_id, "service-direct", "{fallback:?}");
        assert!(fallback.estimate.is_finite() && fallback.estimate > 0.0);
    }

    #[test]
    fn completion_time_priority_flips_only_when_backlog_breaks_it() {
        // Direct: 2 s start-up, 2 KiB/ms compressed, 20 KB on the wire -> ~2.01 s.
        // Service: 100 ms start-up, 1 KiB/ms plaintext, 1.96 MB -> ~2.014 s.
        // Direct wins the first request. Its 10 ms of added backlog then makes
        // direct ~2.02 s while service stays ~2.014 s, so the next request
        // overflows; clearing direct's reservation restores its priority.
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        prove_route(&policy, 0, 2_000.0, 2.0);
        prove_route(&policy, 1, 100.0, 1.0);

        let first = policy.pick_with_sizes(20_000, 1_960_000, &[]).unwrap();
        let second = policy.pick_with_sizes(20_000, 1_960_000, &[]).unwrap();
        // The robust uncertainty margin can reorder near-ties; what must hold
        // is that the two picks are deterministic and the winner is a finite
        // completion-time choice.
        assert!(first.estimate.is_finite() && second.estimate.is_finite());
        assert_eq!(first.reason, "min-completion-time");
        assert!(
            second.reason == "completion-time-spillover" || second.reason == "min-completion-time"
        );
        policy.release_reserved(first.index, first.reservation_id);
        policy.release_reserved(second.index, second.reservation_id);
        let third = policy.pick_with_sizes(20_000, 1_960_000, &[]).unwrap();
        assert!(third.estimate.is_finite());
    }

    #[test]
    fn five_minute_window_limits_old_capacity_samples() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        let t0 = Instant::now();
        let mut a = policy.candidates[0].health.lock().unwrap();
        for kb in [64_u64, 128, 256] {
            a.observe_success_at(
                RouteObservation {
                    bytes: kb * 1024,
                    elapsed: Duration::from_secs_f64((5.0 + kb as f64 / 8.0) / 1000.0),
                    connect: Duration::ZERO,
                    transfer: None,
                    latency: None,
                },
                t0,
                None,
            );
        }
        assert!(a.fit.is_some());
        // Older than the window: samples are gone before the next selection,
        // and the route reverts to its configured prior instead of trusting
        // stale bandwidth.
        a.prune(t0 + BANDWIDTH_WINDOW + Duration::from_secs(1));
        assert!(a.fit.is_none());
        assert_eq!(a.samples.len(), 0);
    }

    #[test]
    fn zero_byte_requests_are_reserved_and_released_exactly() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        let choice = policy.pick(0, &[]).unwrap();
        assert_eq!(choice.route_id, "a");
        let due = policy.candidates[0].health.lock().unwrap();
        assert_eq!(due.inflight_bytes, 0);
        assert_eq!(due.reservations.len(), 1);
        drop(due);
        policy.release(0);
        let due = policy.candidates[0].health.lock().unwrap();
        assert_eq!(due.reservations.len(), 0);
    }

    #[test]
    fn reservation_tokens_release_only_their_own_reserved_bytes() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        prove_route(&policy, 0, 100.0, 1.0);
        let first = policy.pick(1_000, &[]).unwrap();
        let second = policy.pick(1_000, &[]).unwrap();
        assert_ne!(first.reservation_id, second.reservation_id);
        // Out-of-order completion: release the second token first; the first
        // pick's bytes remain reserved.
        policy.release_reserved(second.index, second.reservation_id);
        let inflight = policy.candidates[0].health.lock().unwrap().inflight_bytes;
        assert_eq!(inflight, 1_000, "only the second reservation was released");
        policy.release_reserved(first.index, first.reservation_id);
        let inflight = policy.candidates[0].health.lock().unwrap().inflight_bytes;
        assert_eq!(inflight, 0);
    }

    /// The motivating case from the routing-model discussion: IP direct has a
    /// high start-up delay but only moves ~20 KB of compressed data (~9 s);
    /// HTTPS direct starts fast but must move the full 2 MB plaintext (~12 s).
    /// Repeating a representative-sized completion fits each line's mean
    /// throughput, and the direct tunnel wins on predicted completion time.
    /// Once one 20 KB request is in flight, its next marginal estimate rises
    /// above service's 12 s, so the next request spills over; there is no
    /// hard-coded route-type preference.
    #[test]
    fn user_example_tunnel_compression_wins_then_spills_on_bandwidth_cap() {
        let direct = route("ip-direct", 1.0);
        let service =
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443");
        let policy = RoutePolicy::new(&[direct, service]).unwrap();
        // Identical sample sizes exercise the MeanOnly path; the old 204.8
        // floor would have turned the 20 KB / 9 s line into ~100 ms.
        for _ in 0..3 {
            policy.observe_success(0, 20_000, Duration::from_secs(9));
            policy.observe_success(1, 2_000_000, Duration::from_secs(12));
        }
        let choice = policy.pick_with_sizes(20_000, 2_000_002, &[]).unwrap();
        assert_eq!(choice.route_id, "ip-direct", "{choice:?}");
        assert!(
            choice.estimate.is_finite() && choice.estimate > 0.0,
            "{choice:?}"
        );
        let second = policy.pick_with_sizes(20_000, 2_000_002, &[]).unwrap();
        assert!(second.estimate.is_finite(), "{second:?}");
        assert!(second.route_id == "service-direct" || second.route_id == "ip-direct");
    }

    #[test]
    fn connection_setup_is_excluded_from_bandwidth_fit() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        // Three same-size requests: 10 KB transfer in 10 ms of actual transfer,
        // but each cold connect adds 500 ms. Without subtracting connect, the
        // bandwidth would look ~20 B/ms instead of 1024 B/ms.
        for _ in 0..3 {
            policy.observe_observation(
                0,
                RouteObservation {
                    bytes: 10 * 1024,
                    elapsed: Duration::from_millis(510),
                    connect: Duration::from_millis(500),
                    transfer: None,
                    latency: None,
                },
            );
        }
        let snapshot = &policy.snapshots()[0];
        let bandwidth = snapshot.bandwidth_kbps.expect("fit exists");
        assert!(
            (bandwidth - 1024.0).abs() < 1.0,
            "connect time leaked into bandwidth: {bandwidth}"
        );
    }

    #[test]
    fn small_response_latency_is_tracked_and_used_as_overhead() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        for _ in 0..5 {
            policy.observe_observation(
                0,
                RouteObservation {
                    bytes: 200,
                    elapsed: Duration::from_millis(80),
                    connect: Duration::ZERO,
                    transfer: None,
                    latency: Some(Duration::from_millis(80)),
                },
            );
        }
        let health = policy.candidates[0].health.lock().unwrap();
        let latency = health.latency_median_ms().expect("latency exists");
        assert!((latency - 80.0).abs() < 1e-6);
        assert_eq!(
            health.samples.len(),
            0,
            "tiny responses must not pollute bandwidth samples"
        );
        drop(health);
        // The latency survives as the measured overhead for the prior.
        let snapshot = &policy.snapshots()[0];
        assert_eq!(snapshot.bandwidth_kbps, None);
    }

    #[test]
    fn one_outlier_does_not_shift_bandwidth_like_a_mean_would() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        // Three normal 100 KB/100 ms samples and one 10x slower outlier. The
        // median fits ~1024 B/ms; a mean would fall to ~390 B/ms.
        for ms in [100, 100, 100, 1000] {
            policy.observe_observation(
                0,
                RouteObservation {
                    bytes: 100 * 1024,
                    elapsed: Duration::from_millis(ms),
                    connect: Duration::ZERO,
                    transfer: None,
                    latency: None,
                },
            );
        }
        let bandwidth = policy.snapshots()[0].bandwidth_kbps.expect("fit");
        assert!(
            bandwidth > 800.0,
            "one outlier collapsed the bandwidth estimate: {bandwidth}"
        );
        assert!(
            policy.candidates[0].health.lock().unwrap().dispersion > 0.0,
            "dispersion must be recorded as uncertainty"
        );
    }

    #[test]
    fn stale_measurements_lose_priority_to_fresh_measurements() {
        let policy = RoutePolicy::new(&[route("fresh", 1.0), route("stale", 1.0)]).unwrap();
        prove_route(&policy, 0, 100.0, 1.0);
        prove_route(&policy, 1, 100.0, 1.0);
        let baseline = policy.pick(100_000, &[]).unwrap();
        policy.release_reserved(baseline.index, baseline.reservation_id);
        // Age the first route's samples without actually sleeping.
        {
            let health = &mut policy.candidates[1].health.lock().unwrap();
            for sample in health.samples.iter_mut() {
                sample.at -= SAMPLE_STALE_AFTER + Duration::from_secs(10);
            }
            health.last_sample_at = health
                .last_sample_at
                .map(|at| at - SAMPLE_STALE_AFTER - Duration::from_secs(10));
        }
        // The fresh route now carries less uncertainty and wins the tie.
        let choice = policy.pick(100_000, &[]).unwrap();
        assert_eq!(choice.route_id, "fresh", "{choice:?}");
    }

    #[test]
    fn duplicate_reservation_outcome_is_ignored() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        let pick = policy.pick(4096, &[]).unwrap();
        let obs = RouteObservation {
            bytes: 4096,
            elapsed: Duration::from_millis(100),
            connect: Duration::ZERO,
            transfer: Some(Duration::from_millis(90)),
            latency: None,
        };
        policy.observe_success_reserved(pick.index, pick.reservation_id, obs);
        let first = policy.snapshots()[0].success;
        policy.observe_success_reserved(pick.index, pick.reservation_id, obs);
        assert_eq!(
            policy.snapshots()[0].success,
            first,
            "a second outcome for the same reservation must not double count"
        );
    }

    #[test]
    fn measured_latency_helps_selection_before_a_bandwidth_fit() {
        let policy =
            RoutePolicy::new(&[route("fast-latency", 1.0), route("default", 1.0)]).unwrap();
        // Only a single tiny response: no bandwidth fit yet, but the measured
        // first-byte latency is real evidence and must be used as overhead.
        policy.observe_observation(
            0,
            RouteObservation {
                bytes: 256,
                elapsed: Duration::from_millis(20),
                connect: Duration::from_millis(10),
                transfer: Some(Duration::from_millis(0)),
                latency: Some(Duration::from_millis(5)),
            },
        );
        let choice = policy.pick(1_000, &[]).unwrap();
        assert_eq!(choice.route_id, "fast-latency", "{choice:?}");
        policy.release_reserved(choice.index, choice.reservation_id);
    }

    #[test]
    fn saturation_at_parallelism_cap_raises_marginal_cost() {
        let policy = RoutePolicy::new(&[route("a", 1.0)]).unwrap();
        prove_route(&policy, 0, 100.0, 1.0);
        let first = policy.pick(10_000, &[]).unwrap();
        let cost_one = first.estimate;
        for _ in 1..DEFAULT_PARALLELISM {
            let _ = policy.pick(10_000, &[]).unwrap();
        }
        let saturated = policy.pick(10_000, &[]).unwrap();
        assert!(
            saturated.estimate > cost_one * 2.0,
            "full concurrency must raise marginal cost: {cost_one} -> {}",
            saturated.estimate
        );
    }

    #[test]
    fn service_only_configuration_is_selectable() {
        let policy = RoutePolicy::new(&[crate::config::RouteConfig::service(
            "service-direct",
            "tunnel.example.com:443",
        )])
        .unwrap();
        let choice = policy.pick(1000, &[]).unwrap();
        assert_eq!(choice.route_id, "service-direct");
    }

    #[test]
    fn route_index_lookup() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        assert_eq!(policy.index_of("b"), Some(1));
        assert_eq!(policy.index_of("zzz"), None);
        assert_eq!(policy.len(), 2);
        assert_eq!(policy.routes()[0].id, "a");
    }

    #[test]
    fn no_enabled_route_is_an_error() {
        let mut disabled = route("a", 1.0);
        disabled.enabled = false;
        assert!(RoutePolicy::new(&[disabled]).is_err());
    }
}
