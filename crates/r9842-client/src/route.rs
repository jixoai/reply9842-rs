//! Capacity-aware route selection, dynamic load balancing and failure
//! down-weighting.
//!
//! Every healthy tunnel route carries traffic at the same time. Service
//! (`RouteTarget::Service`) routes are fallback-only: they are selected when
//! no healthy tunnel route is available. The policy keeps the original
//! quality model — completion time, never raw latency — and uses it as a
//! **capacity weight** for smooth weighted round-robin scheduling:
//!
//! ```text
//! est(bytes) = overhead_ms + bytes / bandwidth
//! effective_failures(t) = failures * 0.5^(elapsed(t) / FAIL_HALF_LIFE)
//! penalty(t)            = min(32, 1 + 0.5 * effective_failures(t))
//! weight                = 1 / max(est(bytes) * penalty(t), MIN_ESTIMATE_MS)
//! ```
//!
//! `overhead_ms` and `bandwidth` (bytes per millisecond) come from a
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
//! For large requests `weight` is proportional to fitted bandwidth; for small
//! requests it is dominated by fixed overhead, so a low-latency route gets
//! more tiny requests. Smooth weighted round-robin (the nginx algorithm) adds
//! each eligible route's weight to its running credit, picks the largest
//! credit and subtracts the total weight from the winner. The long-run share
//! follows capacity, while requests interleave smoothly (3:1 -> A, A, B, A)
//! and equal routes alternate. The scheduler is deterministic and carries no
//! randomness, so decisions are explainable and reproducible.
//!
//! Two degenerate shapes cannot yield a slope: samples of nearly identical
//! size (no variance in `bytes`) and samples where the larger request was
//! faster (`k <= 0`). Both fall back to mean throughput with zero overhead,
//! and say so ([`RouteFit::MeanOnly`]) rather than inventing a negative
//! bandwidth or an infinite estimate.
//!
//! Failure handling is multiplicative down-weighting with time decay plus a
//! short cooldown: a route that failed recently is skipped while another
//! healthy route exists (so a dead line is not retried on every request); once
//! the cooldown expires it re-enters the weighted pool with its penalty
//! decaying over [`FAIL_HALF_LIFE`]. When every route is cooling down the
//! policy still selects from the full pool rather than refusing to serve. A
//! success clears the failure count. `failures` stays raw for snapshots; only
//! the penalty reads the decayed figure.
//!
//! Exploration: a route with no successful outcome gets a bounded probe slot
//! every [`EXPLORE_INTERVAL`], so a new or recovered route is measured once
//! and then joins the weighted pool instead of being starved.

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
/// How long a route with a fresh failure is skipped in favour of a healthy
/// route (the failed-route cooldown).
///
/// A failed primary route would otherwise be re-picked on the next request
/// whenever its fitted estimate is still lower than the fallback's — a dead
/// route with a fast prior can then consume one full dial timeout per request.
/// During the cooldown the failed route is not selected while any other
/// healthy route exists; once it expires the route competes again (and a
/// success clears the failure count immediately).
pub const FAIL_COOLDOWN: Duration = Duration::from_secs(30);
/// Floor for the completion-time estimate used as a capacity weight, in ms.
///
/// A fitted intercept can be clamped to zero and zero-byte requests then have
/// `est == 0`; flooring keeps `weight = 1 / est` finite and prevents one
/// degenerate route from absorbing every request.
pub const MIN_ESTIMATE_MS: f64 = 1.0;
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
            fit: None,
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
        // A success is the reset point of the decay too: the next failure
        // starts a fresh count from its own instant, never from a stale one.
        self.last_failure_at = None;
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
        self.observe_failure_at(Instant::now());
    }

    /// `observe_failure` with the caller's clock, so tests can place failures
    /// on a timeline the decay can then be measured against. Production
    /// supplies `Instant::now()` through [`Self::observe_failure`]; tests
    /// supply a fixed `t0` so the decay can be described exactly.
    fn observe_failure_at(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.failed_total = self.failed_total.saturating_add(1);
        self.last_used = Some(now);
        // Each failure restarts the decay window: a route that keeps failing
        // keeps its full down-weighting, while one that goes quiet recovers
        // (the Go model's `lastFailAt`).
        self.last_failure_at = Some(now);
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

/// Smooth weighted round-robin state shared by all picks.
///
/// `credits[i]` is the running credit of candidate `i`. Each pick adds each
/// eligible route's capacity weight to its credit, chooses the largest credit
/// and subtracts the eligible total weight from the winner. This is the nginx
/// smooth-WRR algorithm: the long-run share equals `weight / total_weight`,
/// while consecutive picks interleave instead of bursting.
#[derive(Debug, Default)]
struct Scheduler {
    credits: Vec<f64>,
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
    scheduler: Mutex<Scheduler>,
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
        let credits = vec![0.0; candidates.len()];
        Ok(Self {
            candidates,
            scheduler: Mutex::new(Scheduler { credits }),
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
    /// Selection rules, in order:
    /// 1. tunnel routes (`direct`/`proxy`) compete in the same weighted pool:
    ///    an unproven tunnel route that has not been probed for
    ///    [`EXPLORE_INTERVAL`] gets one probe (ties broken by lowest estimate,
    ///    then lowest index);
    /// 2. every other eligible tunnel route carries a capacity weight
    ///    `1 / max(est(bytes) * penalty, MIN_ESTIMATE_MS)` and smooth weighted
    ///    round-robin chooses one, so faster and healthier lines serve
    ///    proportionally more traffic while requests interleave;
    /// 3. `service` routes are a fallback only: they speak plain HTTPS without
    ///    delta/zstd, so they are considered only when no healthy tunnel route
    ///    is available (excluded, cooling down, or no tunnel route enabled);
    /// 4. a route in its failure cooldown is skipped while any healthy route
    ///    exists; if every candidate is cooling down, a final pass ignores
    ///    the cooldown rather than refusing to serve;
    /// 5. `excluded` routes are skipped so one request never re-tries the same
    ///    route twice; if every route is excluded the call returns an error.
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
    /// without the reply9842 tunnel layer. Each route's fit is in the byte
    /// domain that route actually moved, so using one compressed estimate for
    /// both makes the service line look ~5–50× faster than it is and starves
    /// a fast direct tunnel. `tunnel_bytes` prices tunnel routes;
    /// `plaintext_bytes` prices service routes.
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
        // Tunnel routes compete in the capacity-weighted pool first. Service
        // routes speak plain HTTPS without delta/zstd, so they are a fallback:
        // only considered when no healthy tunnel route is available. The final
        // pass ignores cooldown across all remaining routes so a fully-failed
        // configuration still serves instead of refusing the request.
        for &(service_tier, honor_cooldown) in
            &[(Some(false), true), (Some(true), true), (None, false)]
        {
            let mut probe: Option<(usize, f64)> = None;
            // (index, weight, penalized estimate)
            let mut eligible: Vec<(usize, f64, f64)> = Vec::new();

            for (index, candidate) in self.candidates.iter().enumerate() {
                if excluded.contains(&index) {
                    continue;
                }
                let is_service = matches!(candidate.config.target, RouteTarget::Service { .. });
                if let Some(want_service) = service_tier
                    && is_service != want_service
                {
                    continue;
                }
                let health = match candidate.health.lock() {
                    Ok(health) => health,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if honor_cooldown && health.cooling_down(now) {
                    continue;
                }
                // A service route sends the plaintext body over HTTPS; tunnel
                // routes move the compressed/delta body. Price each route in
                // its own measured byte domain.
                let bytes = match candidate.config.target {
                    RouteTarget::Service { .. } => plaintext_bytes,
                    _ => tunnel_bytes,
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
                let estimate = health.estimate(bytes) * health.penalty(now);
                let weight = 1.0 / estimate.max(MIN_ESTIMATE_MS);
                if weight.is_finite() && weight > 0.0 {
                    eligible.push((index, weight, estimate));
                }
            }

            if let Some((index, _)) = probe {
                let candidate = &self.candidates[index];
                if let Ok(mut health) = candidate.health.lock() {
                    health.last_probe = Some(now);
                    health.last_used = Some(now);
                }
                if let Ok(mut scheduler) = self.scheduler.lock() {
                    scheduler.credits.fill(0.0);
                }
                return Ok(Choice {
                    index,
                    route_id: candidate.config.id.clone(),
                    estimate: self.estimate_of(index, tunnel_bytes, plaintext_bytes),
                    reason: if service_tier == Some(true) {
                        "service-fallback".to_owned()
                    } else {
                        "explore-unproven".to_owned()
                    },
                });
            }

            if !eligible.is_empty() {
                let winner = if honor_cooldown {
                    let total_weight: f64 = eligible.iter().map(|(_, weight, _)| *weight).sum();
                    let mut scheduler = match self.scheduler.lock() {
                        Ok(scheduler) => scheduler,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if scheduler.credits.len() != self.candidates.len() {
                        scheduler.credits.resize(self.candidates.len(), 0.0);
                    }
                    // Routes outside the eligible set must not accumulate
                    // credit while skipped: a returning route would otherwise
                    // burst its saved share all at once.
                    for (index, credit) in scheduler.credits.iter_mut().enumerate() {
                        if !eligible.iter().any(|(candidate, _, _)| *candidate == index) {
                            *credit = 0.0;
                        }
                    }
                    let mut winner: Option<(usize, f64)> = None;
                    for (index, weight, _) in &eligible {
                        scheduler.credits[*index] += *weight;
                        let credit = scheduler.credits[*index];
                        if winner.map(|(_, best)| credit > best).unwrap_or(true) {
                            winner = Some((*index, credit));
                        }
                    }
                    let (index, _) = winner.expect("eligible is non-empty");
                    scheduler.credits[index] -= total_weight;
                    index
                } else {
                    // Emergency pass (every eligible route is cooling down):
                    // pick the least-bad by penalized estimate and leave the
                    // smooth scheduler untouched, so healthy traffic returning
                    // later starts from a clean slate instead of distorted
                    // emergency credits.
                    eligible
                        .iter()
                        .min_by(|(a, _, ea), (b, _, eb)| ea.total_cmp(eb).then_with(|| a.cmp(b)))
                        .map(|(index, _, _)| *index)
                        .expect("eligible is non-empty")
                };
                let candidate = &self.candidates[winner];
                if let Ok(mut health) = candidate.health.lock() {
                    health.last_used = Some(now);
                }
                let estimate = eligible
                    .iter()
                    .find(|(index, _, _)| *index == winner)
                    .map(|(_, _, estimate)| *estimate)
                    .unwrap_or_else(|| self.estimate_of(winner, tunnel_bytes, plaintext_bytes));
                // Name the strongest down-weighting among the loser peers, not
                // the winner's own count: "route A failed 4 times, so B took
                // the request" is the decision that happened. The number is
                // the raw consecutive count a snapshot also reports.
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
                let reason = if service_tier == Some(true) {
                    format!("service-fallback (peer-failures={worst_failures})")
                } else if !honor_cooldown {
                    format!("failed-cooldown-fallback (peer-failures={worst_failures})")
                } else if worst_failures > 0 {
                    format!("weighted-capacity-after-downweight (peer-failures={worst_failures})")
                } else {
                    "weighted-capacity".to_owned()
                };
                return Ok(Choice {
                    index: winner,
                    route_id: candidate.config.id.clone(),
                    estimate,
                    reason,
                });
            }
        }

        Err(crate::ClientError::Config {
            message: "every route was excluded for this request".to_owned(),
        })
    }

    fn estimate_of(&self, index: usize, tunnel_bytes: u64, plaintext_bytes: u64) -> f64 {
        self.candidates
            .get(index)
            .and_then(|candidate| {
                let bytes = match candidate.config.target {
                    RouteTarget::Service { .. } => plaintext_bytes,
                    _ => tunnel_bytes,
                };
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
                health.observe_failure_at(t0);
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
            health.observe_failure_at(t0 + Duration::from_secs(second));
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
            health.observe_failure_at(t0);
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
                .observe_failure_at(t0);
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
                health.observe_failure_at(t0);
            }
            health.observe_success(1024, Duration::from_millis(10));
            assert_eq!(health.failures, 0);
            assert_eq!(health.effective_failures(t0), 0.0);
            // A failure five minutes later starts a brand-new window; the old
            // instant (five minutes ago) is not reused.
            health.observe_failure_at(t0 + Duration::from_secs(5 * 60));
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

    #[test]
    fn service_route_is_a_fallback_not_a_peer() {
        let policy = RoutePolicy::new(&[
            route("ip-direct", 1.0),
            crate::config::RouteConfig::service("service-direct", "tunnel.example.com:443"),
        ])
        .unwrap();
        let first = policy.pick(1000, &[]).unwrap();
        assert_eq!(first.route_id, "ip-direct");
        assert_eq!(first.reason, "explore-unproven");
        policy.observe_success(0, 1000, Duration::from_millis(10));
        // A healthy tunnel route owns every request: the service line is not
        // explored or scheduled while the direct line is available.
        for _ in 0..4 {
            let choice = policy.pick(1000, &[]).unwrap();
            assert_eq!(choice.route_id, "ip-direct", "{choice:?}");
            assert_eq!(choice.reason, "weighted-capacity");
        }
        // Only when the tunnel line is excluded/failed does the service line
        // step in, and its choice names the fallback.
        let fallback = policy.pick(1000, &[0]).unwrap();
        assert_eq!(fallback.route_id, "service-direct");
        assert!(
            fallback.reason.starts_with("service-fallback"),
            "{fallback:?}"
        );
    }

    #[test]
    fn capacity_ratio_drives_smooth_weighted_distribution() {
        // Three samples each at matching sizes: fast fits 3x the bandwidth of
        // slow (4 KB/ms vs 4/3 KB/ms with the same 5 ms overhead) -> 3:1.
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
        let picks: Vec<_> = (0..16)
            .map(|_| policy.pick(256 * 1024, &[]).unwrap().route_id)
            .collect();
        let fast = picks.iter().filter(|id| *id == "fast").count();
        let slow = picks.len() - fast;
        // 3:1 capacity -> about 12 fast and 4 slow out of 16, never all one way.
        assert!(
            (10..=14).contains(&fast),
            "distribution not ~3:1: {picks:?}"
        );
        assert!((2..=6).contains(&slow), "distribution not ~3:1: {picks:?}");
        // Smooth: the faster line never monopolises a long run.
        let max_run = picks
            .iter()
            .fold((0_usize, 0_usize, ""), |(best, run, last), id| {
                let next = if id == last { run + 1 } else { 1 };
                (best.max(next), next, id.as_str())
            })
            .0;
        assert!(max_run <= 4, "bursty distribution: {picks:?}");
    }

    #[test]
    fn equal_routes_round_robin_instead_of_sticking_to_the_first() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        policy.observe_success(1, 0, Duration::from_millis(1));
        let picks: Vec<_> = (0..6)
            .map(|_| policy.pick(1000, &[]).unwrap().route_id)
            .collect();
        assert_eq!(picks, vec!["a", "b", "a", "b", "a", "b"]);
    }

    #[test]
    fn failing_route_loses_share_across_successive_requests() {
        let policy = RoutePolicy::new(&[route("a", 1.0), route("b", 1.0)]).unwrap();
        policy.observe_success(0, 0, Duration::from_millis(1));
        policy.observe_success(1, 0, Duration::from_millis(1));
        // Route A fails: it is skipped while cooling down, so every pick goes
        // to the healthy route B.
        policy.observe_failure(0);
        for _ in 0..5 {
            let choice = policy.pick(10_000, &[]).unwrap();
            assert_eq!(choice.route_id, "b", "{choice:?}");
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

        let first = policy.pick_with_sizes(2_000, 10_000, &[]).unwrap();
        assert_eq!(first.route_id, "ip-direct", "{first:?}");
        policy.observe_success(0, 1_000, Duration::from_millis(10));
        for _ in 0..2 {
            let next = policy.pick_with_sizes(2_000, 10_000, &[]).unwrap();
            assert_eq!(next.route_id, "ip-direct", "{next:?}");
            policy.observe_success(0, 1_000, Duration::from_millis(10));
        }

        // Three samples each: direct 100 B/ms on the tunnel, service
        // 200 B/ms on the plaintext. At the same *tunnel* size the service
        // route would look twice as fast; at its real plaintext size it is
        // slower than direct's tunnel estimate.
        for _ in 0..3 {
            policy.observe_success(1, 10_000, Duration::from_millis(50));
        }
        let choice = policy.pick_with_sizes(2_000, 10_000, &[]).unwrap();
        assert_eq!(choice.route_id, "ip-direct", "{choice:?}");
        // The fallback call still selects the service route when the tunnel
        // line is excluded; both byte domains remain independently priced.
        let fallback = policy.pick_with_sizes(2_000, 10_000, &[0]).unwrap();
        assert_eq!(fallback.route_id, "service-direct", "{fallback:?}");
        assert!(
            (fallback.estimate - 48.828_125).abs() < 1e-6,
            "{fallback:?}"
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
