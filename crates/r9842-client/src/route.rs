//! Route selection and failure down-weighting.
//!
//! The policy mirrors the Go reference's intent: choose by **estimated
//! completion time**, never by raw latency, and never permanently exclude a
//! route. The estimate is
//!
//! ```text
//! est(bytes) = overhead_ms + bytes / bandwidth
//! ```
//!
//! where `overhead_ms` and `bandwidth` (bytes per millisecond) come from a
//! two-parameter least-squares fit over the route's most recent successful
//! samples (`estimation.go` in the Go reference; [`MIN_SAMPLES`],
//! [`MAX_SAMPLES`], [`MIN_BANDWIDTH`], [`MAX_BANDWIDTH`] and
//! [`MAX_OVERHEAD_MS`] carry its constants). Three samples are the minimum:
//! fewer cannot separate an intercept from a slope, so before then the
//! configured weight supplies a **prior** for selection only. The prior is
//! never reported as a measurement — [`RoutePolicy::snapshots`] answers
//! `None` for every fitted field until a fit exists, which is what lets the
//! GUI print an em dash instead of a number it did not measure.
//!
//! Two degenerate shapes cannot yield a slope: samples of nearly identical
//! size (no variance in `bytes`) and samples where the larger request was
//! faster (`k <= 0`). Both fall back to mean throughput with zero overhead,
//! and say so ([`RouteFit::MeanOnly`]) rather than inventing a negative
//! bandwidth or an infinite estimate.
//!
//! Failure handling is **multiplicative down-weighting**, not exclusion:
//!
//! ```text
//! penalty = 1 + 0.5 * consecutive_failures      (capped at 32)
//! weight  = 1 / (est(bytes) * penalty)
//! ```
//!
//! A success clears the consecutive-failure count. When every route is
//! capped, the comparison degrades to pure `est`, so the least-bad route still
//! wins. That is the Go owner's explicit requirement (three routes can fail at
//! once; hard circuit-breaking would strand the client).
//!
//! Exploration: a route with no successful sample gets a bounded probe slot
//! every `EXPLORE_INTERVAL`, so a new or recovered route cannot be starved.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::RouteConfig;

/// Multiplicative penalty added per consecutive failure.
pub const FAIL_STEP: f64 = 0.5;
/// Maximum penalty factor.
pub const FAIL_CAP: f64 = 32.0;
/// Fewest samples a fit needs.
///
/// Three, not ten: a route that just recovered should not be kept waiting, and
/// three points already carry an order-of-magnitude answer. Fewer cannot
/// separate an intercept from a slope.
pub const MIN_SAMPLES: usize = 3;
/// Most samples the fit keeps: the most recent ones.
///
/// 24, matching the Go reference: at the measured cadence (about one request
/// every six seconds) that covers two to three minutes, the scale on which a
/// route's quality actually degrades. A longer history dilutes "it was bad a
/// minute ago" into "it is fine on average".
pub const MAX_SAMPLES: usize = 24;
/// Minimum bandwidth: 200 KiB/s, expressed in bytes per millisecond.
///
/// Without a floor, one pathologically slow sample fits a bandwidth near zero
/// and `est(bytes)` explodes, so a single outlier would decide the order.
pub const MIN_BANDWIDTH: f64 = 204.8;
/// Maximum bandwidth: 100 MiB/s, expressed in bytes per millisecond.
///
/// Only a guard against division by zero and overflow; no real route reaches
/// it.
pub const MAX_BANDWIDTH: f64 = 104_857.6;
/// Ceiling on the fitted fixed overhead, in milliseconds.
pub const MAX_OVERHEAD_MS: f64 = 120_000.0;
/// Fixed overhead prior when a route does not specify one.
pub const DEFAULT_FIXED_MS: f64 = 30.0;
/// Bandwidth prior when a route does not specify one: `bytes / ms`.
pub const DEFAULT_BANDWIDTH: f64 = 1000.0;
/// How often an unproven route is probed.
pub const EXPLORE_INTERVAL: Duration = Duration::from_secs(30);
/// Phase 1 compressed-size estimate ratio for a request that was not
/// compressed (zstd on real agent requests lands near this).
pub const ESTIMATE_RATIO: f64 = 0.2;
/// The reference size the GUI ranks routes by (1 MiB, as the Go reference's
/// `Estimate(1024*1024)`).
const ONE_MB_BYTES: u64 = 1024 * 1024;

/// One successful request as the fit sees it: tunnel bytes actually moved
/// (up + down wire) and the whole request's wall time.
#[derive(Debug, Clone, Copy)]
struct Sample {
    bytes: f64,
    ms: f64,
}

/// What the samples support.
#[derive(Debug, Clone, Copy)]
enum Fit {
    /// `est(bytes) = overhead_ms + bytes / bandwidth`, from least squares.
    Linear { overhead_ms: f64, bandwidth: f64 },
    /// The samples cannot separate overhead from bandwidth: all of nearly the
    /// same size, or larger requests were faster. One number is all the data
    /// supports — mean throughput, no overhead.
    MeanOnly { bandwidth: f64 },
}

impl Fit {
    fn estimate(self, bytes: u64) -> f64 {
        match self {
            Self::Linear {
                overhead_ms,
                bandwidth,
            } => overhead_ms + bytes as f64 / bandwidth,
            Self::MeanOnly { bandwidth } => bytes as f64 / bandwidth,
        }
    }

    fn overhead_ms(self) -> f64 {
        match self {
            Self::Linear { overhead_ms, .. } => overhead_ms,
            Self::MeanOnly { .. } => 0.0,
        }
    }

    fn bandwidth(self) -> f64 {
        match self {
            Self::Linear { bandwidth, .. } | Self::MeanOnly { bandwidth } => bandwidth,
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
    /// The fit over `samples`, recomputed only when a sample arrives (never
    /// on the pick path, and never by a reader).
    fit: Option<Fit>,
    /// Consecutive failures since the last success.
    failures: u32,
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
            prior_bandwidth: (DEFAULT_BANDWIDTH * cfg.weight)
                .clamp(MIN_BANDWIDTH, MAX_BANDWIDTH),
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            fit: None,
            failures: 0,
            successes: 0,
            failed_total: 0,
            proven: false,
            last_used: None,
            last_probe: None,
        }
    }

    fn penalty(&self) -> f64 {
        (1.0 + FAIL_STEP * f64::from(self.failures)).min(FAIL_CAP)
    }

    /// Estimated completion time for `bytes` tunnel bytes.
    ///
    /// A fit once three samples exist; the configured prior before then, so
    /// selection can rank a brand-new route. The prior is a selection input,
    /// not a measurement — readers get `None` instead (see
    /// [`RoutePolicy::snapshots`]).
    fn estimate(&self, bytes: u64) -> f64 {
        match self.fit {
            Some(fit) => fit.estimate(bytes),
            None => self.prior_overhead_ms + bytes as f64 / self.prior_bandwidth,
        }
    }

    fn observe_success(&mut self, bytes: u64, elapsed: Duration) {
        self.failures = 0;
        self.proven = true;
        self.successes = self.successes.saturating_add(1);
        self.last_used = Some(Instant::now());
        if bytes == 0 {
            // A completed response with no tunnel bytes proves the route and
            // counts as a success, but says nothing about its speed: it is
            // not a sample (the Go reference's `Observe` ignores it too).
            return;
        }
        let ms = elapsed.as_secs_f64() * 1000.0;
        if !ms.is_finite() || ms <= 0.0 {
            return;
        }
        let wire = bytes as f64;
        // An implied bandwidth an order of magnitude above the model's
        // ceiling means the timing, not the route, is wrong (a reused
        // connection reporting a truncated elapsed time). Dropping the sample
        // is better than letting it fit a fantasy bandwidth.
        if !wire.is_finite() || wire / ms > MAX_BANDWIDTH * 10.0 {
            return;
        }
        self.samples.push_back(Sample { bytes: wire, ms });
        while self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.refit();
    }

    fn observe_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.failed_total = self.failed_total.saturating_add(1);
        self.last_used = Some(Instant::now());
    }

    /// Leasts squares over the kept samples: `ms = a + k * KB`.
    ///
    /// Two degenerate shapes cannot produce a slope, and both are answered
    /// with mean throughput rather than a failed fit — the data supports one
    /// number, and saying so is the honest answer:
    ///
    /// * nearly identical sample sizes (the denominator of the slope is
    ///   zero): there is no size variation to attribute time to;
    /// * `k <= 0`: larger requests "faster" is physically impossible and
    ///   means the window mixes conditions (the route changed quality,
    ///   resumed early, a cache hit). A negative slope would make a large
    ///   request look instant.
    fn refit(&mut self) {
        self.fit = None;
        let n = self.samples.len();
        if n < MIN_SAMPLES {
            return;
        }
        let count = n as f64;
        let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
        for sample in &self.samples {
            // KB, not bytes: keeps the slope's magnitude readable.
            let x = sample.bytes / 1024.0;
            sx += x;
            sy += sample.ms;
            sxx += x * x;
            sxy += x * sample.ms;
        }
        let den = count * sxx - sx * sx;
        if den.abs() < 1e-9 {
            self.fit_mean_only(sx, sy);
            return;
        }
        let k = (count * sxy - sx * sy) / den;
        if !k.is_finite() || k <= 0.0 {
            self.fit_mean_only(sx, sy);
            return;
        }
        let overhead_ms = ((sy - k * sx) / count).clamp(0.0, MAX_OVERHEAD_MS);
        let bandwidth = clamp_bandwidth(1024.0 / k);
        self.fit = Some(Fit::Linear {
            overhead_ms,
            bandwidth,
        });
    }

    /// One number: mean throughput over every sample, `sum(bytes)/sum(ms)`.
    ///
    /// The Go reference writes this as `(n * 1024) / mean_ms`, which equals
    /// `sum(bytes)/sum(ms)` only when every sample happens to be exactly 1 KB:
    /// for 64 KB samples it understates the bandwidth 64-fold. The identity is
    /// used here so the fallback reports what was measured, whatever the
    /// sample sizes are.
    fn fit_mean_only(&mut self, sum_kb: f64, sum_ms: f64) {
        if !sum_ms.is_finite() || sum_ms <= 0.0 {
            return;
        }
        let bandwidth = clamp_bandwidth(sum_kb * 1024.0 / sum_ms);
        self.fit = Some(Fit::MeanOnly { bandwidth });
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

/// A fit result is only usable if its bandwidth is a positive, finite number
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
    /// [`RouteHealth::refit`]); the estimate is mean throughput with no
    /// overhead.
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
            (_, Some(overhead), Some(bandwidth)) => {
                let base = if self.fit == RouteFit::MeanOnly {
                    0.0
                } else {
                    overhead
                };
                Some(base + bytes as f64 / bandwidth)
            }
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

/// Where the policy landed and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// Index into the configured route list.
    pub index: usize,
    /// Route id.
    pub route_id: String,
    /// Estimated completion time in milliseconds, penalty included.
    pub estimate: f64,
    /// Human-readable reason, suitable for an event or a log line.
    pub reason: String,
}

/// Ordered routes with per-route health and failure down-weighting.
///
/// The picker is `Send + Sync` and cheap to share behind an `Arc`; a request
/// picks once, records an outcome after the attempt, and never holds a lock
/// across await points.
pub struct RoutePolicy {
    candidates: Vec<Candidate>,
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
        Ok(Self { candidates })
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
    /// Selection rules, in order:
    /// 1. an unproven route that has not been probed for
    ///    [`EXPLORE_INTERVAL`] gets one probe (ties broken by lowest index);
    /// 2. otherwise the smallest `est(bytes) * penalty` wins;
    /// 3. `excluded` routes are skipped so one request never re-tries the
    ///    same route twice; if every route is excluded the call still returns
    ///    the least-bad non-excluded alternative or an error.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Config`] when every route is excluded.
    pub fn pick(&self, bytes: u64, excluded: &[usize]) -> Result<Choice, crate::ClientError> {
        self.pick_at(bytes, excluded, Instant::now())
    }

    fn pick_at(
        &self,
        bytes: u64,
        excluded: &[usize],
        now: Instant,
    ) -> Result<Choice, crate::ClientError> {
        let mut probe: Option<(usize, f64)> = None;
        let mut best: Option<(usize, f64)> = None;

        for (index, candidate) in self.candidates.iter().enumerate() {
            if excluded.contains(&index) {
                continue;
            }
            let health = match candidate.health.lock() {
                Ok(health) => health,
                Err(poisoned) => poisoned.into_inner(),
            };
            if !health.proven
                && health
                    .last_probe
                    .map(|last| now.duration_since(last))
                    .is_none_or(|elapsed| elapsed >= EXPLORE_INTERVAL)
            {
                if probe
                    .map(|(_, estimate)| estimate)
                    .is_none_or(|estimate| health.estimate(bytes) < estimate)
                {
                    probe = Some((index, health.estimate(bytes)));
                }
                continue;
            }
            let estimate = health.estimate(bytes) * health.penalty();
            if best
                .map(|(_, value)| value)
                .is_none_or(|value| estimate < value)
            {
                best = Some((index, estimate));
            }
        }

        if let Some((index, _)) = probe {
            let candidate = &self.candidates[index];
            if let Ok(mut health) = candidate.health.lock() {
                health.last_probe = Some(now);
                health.last_used = Some(now);
            }
            return Ok(Choice {
                index,
                route_id: candidate.config.id.clone(),
                estimate: self.estimate_of(index, bytes),
                reason: "explore-unproven".to_owned(),
            });
        }

        let Some((index, estimate)) = best else {
            return Err(crate::ClientError::Config {
                message: "every route was excluded for this request".to_owned(),
            });
        };
        let candidate = &self.candidates[index];
        if let Ok(mut health) = candidate.health.lock() {
            health.last_used = Some(now);
        }
        // The reason names the strongest down-weighting among the candidates
        // that lost, not the winner's own (zero) failure count: "failure 4 of
        // route A made route B win" is the decision that actually happened.
        let worst_failures = self
            .candidates
            .iter()
            .enumerate()
            .filter(|(candidate_index, _)| *candidate_index != index)
            .filter_map(|(_, candidate)| candidate.health.lock().ok().map(|health| health.failures))
            .max()
            .unwrap_or(0);
        let reason = if worst_failures > 0 {
            format!("lowest-est-after-downweight (peer-failures={worst_failures})")
        } else {
            "lowest-est".to_owned()
        };
        Ok(Choice {
            index,
            route_id: candidate.config.id.clone(),
            estimate,
            reason,
        })
    }

    fn estimate_of(&self, index: usize, bytes: u64) -> f64 {
        self.candidates
            .get(index)
            .and_then(|candidate| {
                candidate
                    .health
                    .lock()
                    .ok()
                    .map(|health| health.estimate(bytes))
            })
            .unwrap_or(f64::MAX)
    }

    /// Records a completed response for `index`.
    pub fn observe_success(&self, index: usize, bytes: u64, elapsed: Duration) {
        if let Some(candidate) = self.candidates.get(index) {
            if let Ok(mut health) = candidate.health.lock() {
                health.observe_success(bytes, elapsed);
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
                let health = match candidate.health.lock() {
                    Ok(health) => health,
                    Err(poisoned) => poisoned.into_inner(),
                };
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
        policy.observe_success(
            index,
            bytes,
            Duration::from_secs_f64(ms / 1000.0),
        );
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
        assert!(fast > slow, "1 MB estimate did not follow: {slow} -> {fast}");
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
        assert_eq!(snapshot.samples, 0, "no timing can be fitted from zero bytes");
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
        assert_eq!(snapshots[0].rate, Some(0.0), "tried and failed is 0%, not unknown");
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
        assert!((health.penalty() - FAIL_CAP).abs() < f64::EPSILON);
        drop(health);
        policy.observe_success(0, 1000, Duration::from_millis(10));
        assert_eq!(policy.failures(0), 0);
        assert!(policy.is_proven(0));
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
