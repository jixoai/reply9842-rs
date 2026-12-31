# Kernel: latency/bandwidth completion-time route selection

This note documents the route-selection algorithm in `r9842-client::route`
(updated 2026-12-31; supersedes the fixed tunnel-first/service-fallback policy).

## Goal

Maximise the number of requests completed in the shortest total time. Every
enabled route — direct/proxy tunnel lines and `RouteTarget::Service` (plain
HTTPS) — is a server in the same scheduling model. No route type has a fixed
primary/backup tier.

## Measurement model

Each successful request is observed in phases, not as one ambiguous wall time:

```text
Record.ms_connect    DNS/TCP/TLS/HTTP handshake or pool acquisition/dial
Record.ms_send       encoded request write (tunnel uplink)
Record.ms_head_wait  post-write wait for the response head; for HTTPS service
                     this includes request upload + time to response head
Record.ms_download   response-body streaming to completion
```

Bandwidth samples use the payload-transfer phase, so a cold connection or a
slow TLS handshake cannot masquerade as a narrow pipe:

```text
tunnel route:  bytes = up_wire + down_wire,
               transfer_ms = ms_send + ms_download
service route: bytes = up_wire + down_wire,
               transfer_ms = ms_head_wait + ms_download
```

For HTTPS service hyper exposes request upload and origin wait together as
`ms_head_wait` (`send_time`); including that phase in the transfer sample
keeps a 2 MB plaintext upload from measuring as a high-bandwidth tiny-response
line. Connection setup is always excluded.

Small request/response pairs (`<= 4 KiB` plaintext) additionally feed a
first-byte latency window. A bandwidth sample requires `>= 512` wire bytes,
positive transfer time and implies no more than `10 × MAX_BANDWIDTH`; invalid
or duplicate outcomes are rejected before they can mutate the fit. Samples and
latency observations live in a sliding five-minute window (`BANDWIDTH_WINDOW`)
with at most `MAX_SAMPLES` = 24 kept.

## Statistical model

For route `r`, from recent successful samples inside the window, fit:

```text
T_r(w) = overhead_ms_r + w / bandwidth_r
```

Samples are recency-weighted with a 60-second half-life inside the five-minute
window. Weighted least squares is used only when sample sizes have coefficient
of variation `>= 15%` and the linear fit explains at least `25%` of transfer
time variance. Otherwise the model degrades to `MeanOnly`: measured
small-response latency (or zero) plus weighted median throughput. The median is
intentionally robust: one slow outlier must not shift the route's capacity by
an order of magnitude.

Measured throughput dispersion `(max-min)/median`, sample sparsity and sample
age (stale after 60 seconds) are folded into a relative uncertainty term:

```text
uncertainty = base_sparsity + dispersion + stale_penalty   (clamped 0..1.5)
```

## Cost and overflow

`w` is measured in the byte domain the route actually carries:

```text
w_r = tunnel_bytes     for direct/proxy/relay tunnel routes   # compressed/delta wire
w_r = plaintext_bytes  for RouteTarget::Service                # plain HTTPS body
```

`tunnel_bytes` is the **actual body payload** of the plan selected for this
request, not a ratio estimate: `DeltaPlan::estimate` returns the encoded
`body.len()` for a zstd frame or a dcz2 delta payload, and the plaintext length
for `Identity` (which sends the body unchanged). The old plaintext heuristic
`0.2 × (plaintext − reused)` is not applied to an already encoded body: for a
1.8 MB body compressed by dcz2 to ~1 KB it overpriced the tunnel by ~300× and
made the plaintext HTTPS service line win the completion-time comparison.

Delta encoding uses the Go `PickDeltaLevel` policy: `pick_delta_level` selects
zstd level 9 for bodies up to 8 MiB and level 6 above it, never the body-level
`PickLevel` (level 19 up to 2 MiB). Dictionary hits are level-independent, so
level 19 only added encoder CPU and memory (measured against the Go reference:
1.86 MB at L19 took 1.51 s / ~84 MB versus 0.01 s / ~24 MB at L9 under the
same delta workload), which is what caused the CPU spike under concurrent
requests. Plain zstd frames without a base still use `pick_body_level`.

In-flight requests already assigned to a route accumulate as backlog `L_r`.
The predicted completion time of the next request on route `r` is:

```text
effective_failures(t) = failures * 0.5^(elapsed / FAIL_HALF_LIFE)
penalty(t)             = min(32, 1 + 0.5 * effective_failures(t))
slot_wait_r            = estimated wait when active reservations >= 32 (else 0)
cost_r = penalty(t) * (1 + uncertainty_r) *
         max(connect_median_r + overhead_r + (L_r + w_r) / bandwidth_r + slot_wait_r,
             MIN_ESTIMATE_MS)
```

Selection is deterministic greedy minimisation:

```text
choose argmin_r cost_r
```

Ties go to configuration order. On selection, `w_r` is reserved into `L_r`; the
matching success, failure, cancellation or retry releases the exact reservation
token. As a line's in-flight backlog grows, its recent fit reveals a bandwidth
cap, or its concurrency budget (32, aligned with the tunnel pool's max-conns)
is full, its marginal completion time rises and later requests overflow to
another route automatically (for example proxy or service) to obtain higher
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
  route competition, inflated-delta-estimate math reproduction (the old
  `0.2 × (plaintext − reused)` figure flips the fitted completion winner from
  tunnel to service), backlog and concurrency-cap spillover, connect/head-wait
  exclusion from bandwidth, small-response latency, outlier resistance, stale
  measurement down-weighting, five-minute sample expiry, failure
  cooldown/recovery, exploration, and snapshot fits.
- `crates/r9842-client/src/pipeline.rs`: `DeltaPlan::estimate` uses the actual
  encoded payload size for `Delta`/`Zstd` and plaintext for `Identity`;
  `prepare_delta` encodes dcz2 with `pick_delta_level` (L9), not
  `pick_body_level` (L19).
- `crates/r9842-client/tests/service.rs`: HTTPS forwarding, failover to
  service after direct failure, and completion-time spillover to service while
  direct is saturated.
