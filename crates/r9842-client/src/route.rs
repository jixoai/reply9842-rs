//! Route selection and failure down-weighting.
//!
//! The policy mirrors the Go reference's intent: choose by **estimated
//! completion time**, never by raw latency, and never permanently exclude a
//! route. The estimate is
//!
//! ```text
//! est(bytes) = fixed_ms + bytes / bandwidth
//! ```
//!
//! where `fixed_ms` and `bandwidth` (bytes per millisecond) are fitted from
//! observed samples with a two-parameter least-squares fit. Phase 1 keeps the
//! same shape but starts from a configurable prior instead of warm samples:
//! each route has an initial `fixed_ms` and `bandwidth`, and samples refine
//! them. This is documented as a Phase 1 simplification: the Go model needs
//! three samples before it fits, and the client must be useful before then.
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

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::RouteConfig;

/// Multiplicative penalty added per consecutive failure.
pub const FAIL_STEP: f64 = 0.5;
/// Maximum penalty factor.
pub const FAIL_CAP: f64 = 32.0;
/// Minimum bandwidth prior: 200 KiB/s, expressed in bytes per millisecond.
pub const MIN_BANDWIDTH: f64 = 204.8;
/// Maximum bandwidth prior: 100 MiB/s, in bytes per millisecond.
pub const MAX_BANDWIDTH: f64 = 107_374.182_4;
/// Fixed overhead prior when a route does not specify one.
pub const DEFAULT_FIXED_MS: f64 = 30.0;
/// Bandwidth prior when a route does not specify one: `bytes / ms`.
pub const DEFAULT_BANDWIDTH: f64 = 1000.0;
/// How often an unproven route is probed.
pub const EXPLORE_INTERVAL: Duration = Duration::from_secs(30);
/// Phase 1 compressed-size estimate ratio for a request that was not
/// compressed (zstd on real agent requests lands near this).
pub const ESTIMATE_RATIO: f64 = 0.2;

/// Health state of one route.
#[derive(Debug)]
struct RouteHealth {
    fixed_ms: f64,
    bandwidth: f64,
    /// Consecutive failures since the last success.
    failures: u32,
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
            fixed_ms: DEFAULT_FIXED_MS,
            bandwidth: (DEFAULT_BANDWIDTH * cfg.weight).clamp(MIN_BANDWIDTH, MAX_BANDWIDTH),
            failures: 0,
            proven: false,
            last_used: None,
            last_probe: None,
        }
    }

    fn penalty(&self) -> f64 {
        (1.0 + FAIL_STEP * f64::from(self.failures)).min(FAIL_CAP)
    }

    fn estimate(&self, bytes: u64) -> f64 {
        self.fixed_ms + bytes as f64 / self.bandwidth
    }

    fn observe_success(&mut self, bytes: u64, elapsed: Duration) {
        self.failures = 0;
        self.proven = true;
        self.last_used = Some(Instant::now());
        if bytes == 0 {
            return;
        }
        let ms = elapsed.as_secs_f64() * 1000.0;
        if !ms.is_finite() || ms <= 0.0 {
            return;
        }
        let observed_bandwidth = bytes as f64 / ms;
        if !observed_bandwidth.is_finite() || observed_bandwidth <= 0.0 {
            return;
        }
        // Exponential smoothing: keep the prior meaningful instead of jumping
        // on one sample. Weight 1/8 for new samples is a Phase 1 choice.
        let sample = observed_bandwidth.clamp(MIN_BANDWIDTH, MAX_BANDWIDTH);
        self.bandwidth =
            (0.875 * self.bandwidth + 0.125 * sample).clamp(MIN_BANDWIDTH, MAX_BANDWIDTH);
        let observed_fixed = ms - bytes as f64 / self.bandwidth;
        if observed_fixed.is_finite() && observed_fixed >= 0.0 {
            self.fixed_ms = 0.875 * self.fixed_ms + 0.125 * observed_fixed.min(120_000.0);
        }
    }

    fn observe_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.last_used = Some(Instant::now());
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
