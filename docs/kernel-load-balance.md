# Kernel: latency/bandwidth completion-time route selection

This note documents the route-selection algorithm in `r9842-client::route`
(updated 2026-12-31; supersedes the fixed tunnel-first/service-fallback policy).

## Goal

Maximise the number of requests completed in the shortest total time. Every
enabled route — direct/proxy tunnel lines and `RouteTarget::Service` (plain
HTTPS) — is a server in the same scheduling model. No route type has a fixed
primary/backup tier.

## Model

For route `r`, from recent successful samples inside a sliding five-minute
window (`BANDWIDTH_WINDOW`):

```text
T_r(w) = overhead_ms_r + w / bandwidth_r        # least-squares fit
```

`w` is measured in the byte domain the route actually carries:

```text
w_r = tunnel_bytes     for direct/proxy tunnel routes   # compressed/delta wire
w_r = plaintext_bytes  for RouteTarget::Service         # plain HTTPS body
```

This captures the latency/compression trade-off: a tunnel line may start
later but move only ~20 KB of compressed data, finishing sooner than a
low-latency HTTPS line that must move ~2 MB of plaintext.

In-flight requests already assigned to a route accumulate as backlog `L_r`.
The predicted completion time of the next request on route `r` is:

```text
effective_failures(t) = failures * 0.5^(elapsed / FAIL_HALF_LIFE)
penalty(t)            = min(32, 1 + 0.5 * effective_failures(t))
cost_r                = penalty(t) * max(overhead_r + (L_r + w_r) / bandwidth_r, MIN_ESTIMATE_MS)
```

Selection is deterministic greedy minimisation:

```text
choose argmin_r cost_r
```

Ties go to configuration order. On selection, `w_r` is reserved into `L_r`; a
success, failure, or cancellation releases the reservation. As a line's
in-flight backlog grows or its recent five-minute sample fit reveals a
bandwidth cap, its marginal completion time rises and later requests overflow
to another route automatically (for example proxy or service) to obtain higher
aggregate bandwidth.

## Failure, exploration and limits

1. Unproven routes are probed at most once per `EXPLORE_INTERVAL`, and only
   when no proven route is available or the probe's predicted cost beats the
   best proven route.
2. A route with a fresh failure (`FAIL_COOLDOWN` = 30 s) is skipped while any
   healthy route exists. If every route is cooling down, a second pass picks
   the least-bad route with reason `failed-cooldown-fallback`.
3. A success clears the failure count and restarts the decay window; the
   raw failure count remains visible in snapshots.
4. Samples older than five minutes are dropped before fitting and selection,
   so an old fast period cannot mask a current bandwidth cap.
5. `excluded` routes are skipped per request so a pre-head failure never
   re-tries the same route twice. If every route is excluded, selection errors.

## Observable reasons

`Choice.reason` names the decision:

- `min-completion-time` — lowest predicted completion time;
- `completion-time-spillover` — another route had the lowest standalone cost,
  but this route won after its backlog/saturation was priced in;
- `completion-time-after-downweight (peer-failures=N)` — a peer was
  down-weighted by failures;
- `explore-unproven` — bounded exploration probe;
- `failed-cooldown-fallback (peer-failures=N)` — all routes were cooling down.

## Tests

- `crates/r9842-client/src/route.rs`: latency+compression priority, service
  route competition, backlog spillover, five-minute sample expiry, failure
  cooldown/recovery, exploration, and snapshot fits.
- `crates/r9842-client/tests/service.rs`: HTTPS forwarding, failover to
  service after direct failure, and completion-time spillover to service while
  direct is saturated.
