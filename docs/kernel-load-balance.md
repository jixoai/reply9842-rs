# Kernel: capacity-aware dynamic dual-line load balancing

This note documents the route-selection algorithm in `r9842-client::route`
(change `feat-kernel-dynamic-load-balance`, 2026-12-24).

## Goal

Two available tunnel lines (for example IP direct + local proxy) must both
carry traffic. The line that can move more data gets proportionally more
requests, anomalies shift traffic away automatically, and the distribution is
smooth enough to feel deterministic rather than random. `RouteTarget::Service`
(HTTPS direct) is a fallback line only: it is selected when no healthy tunnel
route is available.

## Algorithm

Every eligible route gets a capacity weight computed from its recent health:

```text
est(bytes) = overhead_ms + bytes / bandwidth          # least-squares fit
effective_failures(t) = failures * 0.5^(elapsed / FAIL_HALF_LIFE)
penalty(t) = min(32, 1 + 0.5 * effective_failures(t))
weight = 1 / max(est(bytes) * penalty(t), MIN_ESTIMATE_MS)
```

Selection is nginx-style **smooth weighted round-robin**:

1. A route with no success yet is probed once per `EXPLORE_INTERVAL` (its
   probe request is `explore-unproven`) so it can be fitted; while a probe is
   pending it does not skip its turn forever.
2. For the remaining pool, add each eligible route's weight to its running
   credit, pick the largest credit, subtract the total weight of the eligible
   set from the winner, and reset credits for routes that were skipped.
3. A route with a fresh failure (`FAIL_COOLDOWN` = 30 s) is skipped while any
   healthy route exists. If every route is cooling down the emergency pass
   picks the least penalized estimate with reason
   `failed-cooldown-fallback`, without touching the smooth scheduler credits.
4. `excluded` routes are skipped for the current request so a pre-head failure
   retries on a different route at most once per route.

Why this matches intuition:

- Weight is proportional to fitted bandwidth for large requests, and to low
  overhead for small ones — faster/wider lines take a larger share.
- Smooth WRR keeps the long-run ratio equal to `weight / total_weight` while
  interleaving responses (3:1 yields A, A, B, A rather than three A's in a
  row); equal lines simply alternate.
- A failing line is skipped during cooldown, then re-enters with a time-decayed
  penalty so a recovered line ramps back gradually; a success clears failures.
- No randomness: the same state and clock produce the same choice, and every
  `Choice.reason` explains why (`weighted-capacity`,
  `weighted-capacity-after-downweight (peer-failures=N)`,
  `explore-unproven`, `failed-cooldown-fallback`).

## Tests

- `crates/r9842-client/src/route.rs`: capacity 3:1 distribution and burst cap,
  equal-route alternation, failing-route share loss, service is fallback-only,
  cooldown and clock-driven recovery.
- `crates/r9842-client/tests/service.rs`: healthy direct keeps traffic, dead
  direct fails over to service with `route_changed`, subsequent requests stay
  off the dead primary.
