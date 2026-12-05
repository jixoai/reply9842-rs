# Deploying the Rust server

`r9842-server` is the tunnel server: it terminates the v3 wire protocol
(ALPN `reply9842/3`), forwards requests to one upstream, and keeps the
content-addressed dictionary and the idempotency region on disk.

This file is the operator's page. The protocol itself is `docs/wire-v3.md`;
the concurrency rules the code holds to are `docs/concurrency-invariants.md`.

> **Status.** No production cutover has happened. `jixoai/reply9842` (Go,
> wire v1/v2) still serves real traffic. This page documents what the Rust
> binary *does today*, including the parts that are not ready to carry
> production traffic — those are marked **NOT READY** and listed together in
> "Before production".

## 1. Build

```bash
cargo build --release -p r9842-server
# binary: target/release/r9842-server
```

There is no packaging, no service unit and no updater in this repository yet.
The binary is a single file plus its certificate and two directories.

## 2. Required flags

```bash
r9842-server \
  -listen 0.0.0.0:28443 \
  -cert /etc/reply9842/cert.pem \
  -key  /etc/reply9842/key.pem \
  -upstream http://127.0.0.1:8080 \
  -dict-dir /var/lib/reply9842/dicts \
  -idem-dir /var/lib/reply9842/idem
```

`-cert`, `-key` and `-upstream` are mandatory; the server exits 2 with a
message when one is missing. Everything else has a default.

| flag | default | what it costs |
|---|---|---|
| `-listen ADDR` | `0.0.0.0:28443` | the TLS listener; with `-quic`, the same port over UDP |
| `-cert PATH` / `-key PATH` | required | PEM chain + key |
| `-upstream URL` | required | `http://host[:port]` base; the client's path and query are appended |
| `-dict-dir DIR` | `/var/lib/reply9842/dicts` | **disk only**: bodies are read per request (`fs::read`), only the index is resident |
| `-dict-mb N` | 256 | **disk budget**, not RSS — eviction is by bytes on disk |
| `-idem-dir DIR` | off | **turns on disk retention**. Without it, retention is memory-only and clamped (see §4) |
| `-idem-mb N` | 512 | **disk budget** for the idempotency region; the body never becomes resident |
| `-resume-mb N` | 64 | **disk** with `-idem-dir`; **RAM, clamped to 8 MiB** without one |
| `-max-conns N` | 32 | concurrent connections (TCP and QUIC share one semaphore) |
| `-proxy-protocol` | off | consume one PROXY v1 line before TLS (behind a TCP proxy) |
| `-quic` | off | also listen on UDP on the same port |
| `-log PATH` | off | per-request JSONL |
| `-stats PATH` | off | periodic stats snapshot, rewritten in place |

### The two flags people get wrong

**`-dict-mb` and `-idem-mb` are disk budgets.** They do not add to RSS.
`Dictionary::get` reads each base off disk per request; `IdemStore` holds one
index entry (≈150 B) per retained response. The owner's rule is that
immutable content persists and then streams, so neither competes with the
64 MB process target.

**`-idem-dir` is not optional in practice.** It is the flag that decides
whether this process meets the 64 MB target, and it is the only path on which
a retained response survives a restart. The table below is **pre-fix, round 2**
data (`docs/benchmarks/rust-w4-2026-12-05.md`, cells B/B2 and C): it measured
code that no longer exists. Workload — 1 MiB bodies, `--conc 10`, 120 s,
`-max-conns 64`, only this flag differing:

| retention path (pre-fix, round 2) | server peak RSS | last-40 % slope |
|---|---|---|
| **no `-idem-dir`** (memory fallback) | **403.3 MiB** | **+181.2 MB/min** |
| **`-idem-dir` set** (spooled to disk) | **33.0 MiB** | +1.3 MB/min |

A 12× peak difference, and the memory path was still climbing at that rate
(+181.2 MB/min) when the 120 s window closed. That defect is **found and
fixed**, by two commits:

- `8b9baa6` — the memory retention path now keeps real accounting. Before it,
  `used_bytes ≡ 0`, so `evict_to_budget`'s loop (`while inner.used_bytes >
  budget_bytes`) never iterated once and the 8 MiB ceiling evicted nothing.
- `27f7b89` — a retained chunk was a *view* of hyper's 8 KiB read window,
  pinned for the entry's whole TTL by a 139-byte SSE frame; it now gets its
  own allocation, whose capacity is exactly its length.

Re-measured on the same configuration with only the binary changed, 120 s:
peak **30.3 MB**, plateau median (t≥85) **21.5 MB**, tail slope
**+0.87 MB/min** (the t≥100 window reads −0.12 MB/min). The clean pair in
"Round 4" of `docs/benchmarks/rust-w4-2026-12-05.md` that isolates the second
commit is 260.6 MB → 30.3 MB. In production (`idem on`, 300 s) the measured
peak is 16.3 / 22.6 MB with tail slope 0.00 — `jixoai/reply9842-rs#7`.

**Set `-idem-dir` anyway** — this recommendation does not depend on the bug.
The flag is what makes the disk region real: `RESUME` can attach to a retained
response across a restart, whereas the memory path loses it, and the region is
a file you can audit and delete. Long-run evidence is still thin on both paths
(see "Before production", item 1).

Without it the server cannot spool a retained response, so retention falls
back to holding the body in RAM and the startup banner says so:

```
resume        64 MB of RAM (clamped, no -idem-dir)
```

With it:

```
resume        64 MB of disk (spooled in the idem region)
```

Read that banner. "RAM (clamped)" means the 64 MB you passed is not what you
got — the server clamps it to `MEMORY_RETENTION_BYTES` (8 MiB).

## 3. Startup banner

The server prints its effective configuration before it accepts anything:

```
r9842-server listening on 0.0.0.0:28443
  upstream     http://127.0.0.1:8080
  dictionary   0 bodies, 0 bytes at /var/lib/reply9842/dicts
  max-conns    32
  resume       64 MB of disk (spooled in the idem region)
  quic         off
```

A wrong `-dict-dir` fails here, at startup, rather than at the first
`DELTA_MISS`.

## 4. Memory

The process target is **64 MB**. `ServerOptions::single_request_model_bytes()`
(`crates/r9842-server/src/options.rs`) is the model for **one request in
flight**, and it sums:

```
IDLE_BASE_BYTES (8 MiB)
+ PER_CONNECTION_BYTES (128 KiB) × max_conns
+ MEMORY_RETENTION_BYTES (8 MiB)      ← retention's ceiling in RAM-only mode
+ max_request_bytes (32 MiB)          ← charged exactly ONCE; see below
```

Defaults (`max_conns = 32`) give 52 MiB;
`the_single_request_model_fits_the_budget_target` fails the build if a knob
change pushes that past 64 MiB.

**That model is not a process bound, and the gap is a known one.** It charges
`max_request_bytes` once, but up to `max_conns` requests can be in flight at
the same time, each up to `max_request_bytes` of plaintext. The real
arithmetic upper bound is `ServerOptions::worst_case_composition()`:

```
ServerOptions::worst_case_composition() =
    8 (idle) + 4 (32 × 128 KiB conns) + 8 (retention) + 32 × 32 MiB (bodies)
  = 1044 MiB = 1,094,713,344 bytes
```

not 52 MiB — 16.3× the target. (1024 MiB of that is the connection payloads
alone.) `the_worst_case_is_far_above_the_target` asserts that figure, on
purpose: it passes today and is meant to fail the day someone adds admission
control, at which point this section — not the test — is what gets rewritten.

What the current build measures on 1 MiB bodies sits well under that ceiling:
**30.3 MB** peak and **21.5 MB** plateau median (t≥85) on the memory-retention
path (`--idem-dir off`, 120 s; Round 4, "Measured: the same cell, 260.6 MB →
30.3 MB", in `docs/benchmarks/rust-w4-2026-12-05.md`), and **16.3 and 22.6 MB**
across the two runs of the production configuration (`idem on`, `-idem-dir`,
300 s) — the `jixoai/reply9842-rs#7` comment that reports the full-load cells
with tail slope 0.00. §2 carries both readings in full; they appear here only
as readings, never as bounds, and the distinction is load-bearing: the
benchmark warns against carrying 30.3 MB into a claim about the deployed
`-idem-dir on` server.

Round 1's 55.1–71.4 MB band is not a third data point for the current build.
The same record calls that band an artifact, under "Runtime, memory and disk:
memory retention is unbounded when bodies are unique" — "an artifact of the
7-distinct-body generator": `DiskHistory::remember` and the Go `Finder` dedupe
by content hash, so seven bodies filled the budget once and the trailer only
looked stable. Round 1 predates both fixes, and the generator's dedupe hid the
growth those fixes addressed.

None of those readings makes the single-request model a process bound, because
**all of them used 1 MiB bodies**. The same `#7` comment measured 8 MiB request
bodies: **95.0 MB peak / 53.5 MB plateau mean** on the disk path (cell C), and
**6.1 MB peak / 5.9 MB plateau mean** at `conc 1` (cell G, memory path). The
issue attributes that plateau to request plaintext (`并发 × 8 MiB`), not to
retention. So a deployment that accepts large bodies must either keep
`-max-conns` small or wait for an in-flight byte budget to land.

**NOT READY:** an admission-control budget on total in-flight plaintext.
Until it exists, size `-max-conns` against the largest body you expect, not
against the connection count you want.

## 5. Observation

Two outputs, both off by default, both mirroring the Go server's field names
so existing tooling reads them unchanged.

`-log PATH` — one JSON object per request:

```
t, method, path, status, enc, up_raw, up_wire, down_raw, down_wire,
ms_total, ms_encode, ms_decode, ms_wire, ms_upstream, route/transport
```

`-stats PATH` — a point-in-time snapshot, rewritten through a temp file +
`rename` so a reader never sees a half-written one:

```json
{
  "started_unix": 1764... ,
  "uptime_secs": 3600,
  "requests": 1200,
  "ok": 1198,
  "failed": 2,
  "delta_hits": 940,
  "delta_misses": 12,
  "up_raw": 981000000,
  "up_wire": 120400000,
  "down_raw": 78000000,
  "down_wire": 78000000
}
```

That is the whole schema (`stats.rs::format_snapshot`). **There are no
latency percentiles and no `statuses`/`encodings` histograms in this
snapshot** — the Go server publishes those, the Rust one does not yet. If you
need p50/p90, aggregate `server.jsonl` yourself.

`enc` in the per-request log is the request encoding: `identity`, `zstd`,
`dcz2`, or `delta-miss`. A `delta-miss` means the client compressed against a
base this server does not have — normal on a fresh server, and the client
re-sends in full. `delta_hits`/`delta_misses` in the snapshot are those same
two outcomes counted.

## 6. Shutdown

**`r9842-server` handles both `SIGINT` and `SIGTERM`.** `crates/r9842-server/src/cli.rs`
waits on both, prints which one arrived, then runs `handle.shutdown()` — the
graceful path that stops the accept loop and aborts connection tasks.

Both are handled because the stop signal is not the same everywhere. Ctrl-C
in a terminal is `SIGINT`; systemd's default `KillSignal` is **SIGTERM**.
Catching only `SIGINT` left `systemctl stop` an ungraceful kill: the process
died before `handle.shutdown()` ran, so nothing drained. No `KillSignal`
override is needed now — the default works.

This is the same treatment the **client** binary
(`crates/r9842-cli/src/lib.rs:159`) has always had:

```rust
let mut terminate = signal(SignalKind::terminate())?;
tokio::select! {
    result = tokio::signal::ctrl_c() => Ok("SIGINT"),
    _ = terminate.recv() => Ok("SIGTERM"),
}
```

The server used to be the odd one out; it is now consistent. Deleting the
`SIGTERM` arm makes `cli::tests::sigterm_completes_the_waiter_as_sigterm`
fail, so the behaviour is pinned by a test rather than by inspection.

### systemd unit

No `KillSignal` override: the default `SIGTERM` is handled.

```ini
[Unit]
Description=reply9842 tunnel server (Rust)
After=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/r9842-server \
  -listen 0.0.0.0:28443 \
  -cert /etc/reply9842/cert.pem \
  -key  /etc/reply9842/key.pem \
  -upstream http://127.0.0.1:8080 \
  -dict-dir /var/lib/reply9842/dicts \
  -idem-dir /var/lib/reply9842/idem \
  -log /var/log/reply9842/server.jsonl \
  -stats /var/log/reply9842/server-stats.json
TimeoutStopSec=30
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

### What survives a restart, and what does not

| state | survives? |
|---|---|
| dictionary bodies (`-dict-dir`) | **yes** — content-addressed files |
| idempotency region (`-idem-dir`) | **yes** — `RESUME` can attach to a retained response across a restart |
| in-memory retention (no `-idem-dir`) | no |
| in-flight requests | no — a restart kills them |
| dictionary **index** | rebuilt at startup from `metadata.len()`, no body reads |

That last row is why a 256 MB dictionary does not cost 256 MB at boot:
`rebuild_index` stats each file rather than reading it.

## 7. Not covered by this deployment

**Compatibility with the Go server does not exist.** The Rust server speaks
ALPN `reply9842/3`; the Go server speaks `/1` and `/2`. There is no overlap,
so a Go client cannot reach this server and vice versa. This is intentional
(owner: "不考虑兼容"). Migration is a client+server pair swap, not a
rolling upgrade of one side.

The client side of that swap is `r9842` (the CLI) or the nsh GUI app in
`apps/gui/`; both embed the same kernel.

## Before production

The list above is the honest one; here it is in one place.

1. **The memory-only retention path is fixed, but not yet verified long-run.**
   §2: without `-idem-dir` the pre-fix peak was **403.3 MiB and still rising**
   at the end of a 120 s run, against 33.0 MiB with the flag. That growth is
   **diagnosed and fixed** — `8b9baa6` made the retention path account for
   `used_bytes` at all (before it, `used_bytes ≡ 0` left `evict_to_budget`'s
   loop unreachable and the 8 MiB ceiling evicted nothing), and `27f7b89`
   stopped retaining chunks that were views of hyper's 8 KiB read window.
   Re-measured on the same configuration with only the binary changed:
   **30.3 MB peak, 21.5 MB plateau median (t≥85), +0.87 MB/min tail slope**;
   in production (`idem on`, 300 s) **16.3 / 22.6 MB peak with slope 0.00**.
   What is *not* established is steady state: the post-fix memory path has
   been measured for 120 s only, and the production path for 300 s only — a
   3 h run is still outstanding on both, and 300 s of flat slope does not
   prove 3 h of it. Until those land, deploy with `-idem-dir` rather than
   running the memory path and calling it 64 MB.
2. **In-flight plaintext has no global budget.** §4:
   `ServerOptions::worst_case_composition()` is **1044 MiB** at the defaults
   (`1,094,713,344` bytes, 16.3× the target), not the 52 MiB the
   single-request model reports. Size `-max-conns` accordingly, or wait for
   admission control.
3. **No packaging, no installer, no updater.** The binary, the two PEM files
   and two directories are hand-managed.
4. **No go/no-go evidence from a real deployment.** The benchmark in
   `docs/benchmarks/rust-w4-2026-12-05.md` is a synthetic W4 load in a
   container with a fake upstream. It establishes that the tunnel adds
   ~0.6–0.9 s over the upstream's own 5.46 s pacing floor on SSE; it does not
   establish behaviour on real model traffic.
5. **A production cutover needs a decision that is not mine** — the switch
   window, the rollback plan, and how long Go and Rust run side by side
   (the owner's "先并行跑，另外开一个端口") are the owner's calls, tracked
   in `jixoai/reply9842-rs#4`.
