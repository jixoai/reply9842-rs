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

### Cross-compiling for a Linux host

`cargo build --release` produces a binary for **this** machine. Building on
macOS and copying it to a Linux server yields systemd's
`main process exited, code=exited, status=203/EXEC` — `203` is exec format
error, and it means the file is a Mach-O, not an ELF. Confirm before shipping:

```bash
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.17 -p r9842-server -p r9842-cli
file target/x86_64-unknown-linux-gnu/release/r9842-server
# must say: ELF 64-bit LSB ..., x86-64
```

The `.2.17` suffix pins the glibc floor (`cargo-zigbuild` needs `zig` on
`PATH`). Check `ldd --version` on the host first: a binary built against a
newer glibc will not start on an older one, and the error
(`GLIBC_2.xx not found`) only appears when systemd tries to run it.

### Replacing a running binary

`cp new /opt/x/r9842-server` fails with **`Text file busy`**: a running
executable cannot be overwritten in place. Copy beside it and rename —
`rename(2)` swaps the directory entry, which the running process does not
object to:

```bash
cp new /opt/x/r9842-server.new && chmod 755 /opt/x/r9842-server.new
mv -f /opt/x/r9842-server.new /opt/x/r9842-server
systemctl restart reply9842-rs-server
```

Keep the previous binary as `r9842-server.prev`; that is the rollback — the
`ExecStart` path does not change, so restoring is `mv` + `restart`. State
survives either direction (§6).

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
| `-no-replay` | off (**replay is on**) | turn idempotent replay off. Replay is a **separate** offer bit, not part of the AI-SSE group, so disabling it costs no compression layer |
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
a file you can audit and delete. Long-run evidence is still thin: the disk path
has one 3.025 h run that completed normally and the memory path one 35.8 min
run, and the second of those ended in an `oom-kill` — see the next section and
"Before production", item 1.

### The second reason, and it is not the bug: page cache shares the cgroup

The recommendation above is about durability. There is a **separate, unrelated**
reason the flag is mandatory under a 64 MB limit, and it is stronger: on the
memory path the kernel kills the process. This is **not** the 403.3 MiB defect
carrying on after its fix. The `control` cell's RSS was flat at 23.96 MB, which
is what the *fixed* memory path looks like — the pre-fix build climbed past
400 MB in 120 s, so it could not have held 23.96 MB for 35 minutes. The
mechanism here is a property of the container rather than of the retention code:
everything a process touches is charged to the same cgroup, so the page cache
of `dicts/` competes with the process's own anonymous pages for one 64 MB
allowance.

**The controlled experiment.** Same host, same load, same cgroup; only the
flag differed. 1 MiB bodies, `--conc 10`, 64 KiB SSE per request, `--memory 64m`
(67,108,864 B hard limit in both cells). Source: the `main` and `control` cells
of the 3 h run reported in `jixoai/reply9842-rs#7`, from each cell's own
`sample.csv`, `dmesg` and `run.log`.

| | `main` cell | `control` cell |
|---|---|---|
| `-idem-dir` | **on** (disk) | **off** (RAM) |
| cgroup | `--memory 64m` (67,108,864 B) | same |
| load | 1 MiB body, `--conc 10`, SSE 64 KiB/req | same |
| how long it ran | **10,890 s ≈ 3.025 h, ran the full 3 h and completed normally** (`cell main complete; containers removed`) | **killed by the kernel at 35.8 min** |
| requests | **19,100, all 200** | 3,857 at 200, then **923,856 at 502** |
| OOM | `failcnt=0`, `under_oom=0` | **`Killed process 13920 (r9842-server)`** |

`main`'s RSS in 30 min segments (least squares, MB/min; full 10,890 s run,
`main`'s `sample.csv`, n=10,880):

| window | n | min | max | mean | slope |
|---|---|---|---|---|---|
| 0–30m | 1,799 | 4.074 | 15.453 | 14.189 | +0.04465 |
| 30–60m | 1,797 | 12.480 | 16.961 | 14.736 | +0.02792 |
| 60–90m | 1,798 | 15.949 | 18.297 | 17.872 | +0.04912 |
| 90–120m | 1,798 | 18.180 | 18.996 | 18.866 | +0.00582 |
| **120–150m** | 1,799 | 18.887 | 18.891 | **18.887** | **−0.00002** |
| 150–180m | 1,799 | 18.570 | 18.887 | 18.720 | −0.01545 |
| 180–182.5m | 90 | 18.570 | 18.863 | 18.844 | +0.07276 |

The 120–150m segment moves **0.004 MB in 30 minutes** with a slope of
−0.00002 MB/min: not a slow climb, but no change at all. Trailing windows,
measured back from the end of the 10,890 s run rather than on the 30 min
boundaries above: last 30 min median 18.793 (slope −0.01252), last 60 min
median 18.887 (−0.00578), last 120 min median 18.887 (+0.00776 — that window
still contains the tail of the idem-index fill described below, so it is not
the flat one to quote).

`control`'s `dmesg`:

```
tokio-rt-worker invoked oom-killer: gfp_mask=0x6000c0(GFP_KERNEL), nodemask=(null), order=0, oom_score_adj=0
[  pid  ]  uid  tgid total_vm  rss pgtables_bytes swapents oom_score_adj name
Killed process 13920 (r9842-server) total-vm:412828kB, anon-rss:22128kB, file-rss:2940kB, shmem-rss:0kB
```

pid 13920 is `control`'s server — its `run.log` records
`server container pid=13920`. Started 22:58:21 UTC, died 23:34:10 UTC:
**t = 2,149 s = 35.8 min**. The 923,856 is a client retry storm after the
server vanished, not 923,856 distinct failures.

**The mechanism, at 1 Hz right before the kill** (`control`'s `sample.csv`):

```
t=2091  rss=23.96MB  cg=63.9MB  cache=42.5MB  dirty=20.1MB
t=2100  rss=23.96MB  cg=63.9MB  cache=42.5MB  dirty=29.9MB
t=2151  rss=23.96MB  cg=64.0MB  cache=42.6MB  dirty=39.8MB
```

**`rss` is 23.96 MB at t=2091, at t=2100 and at t=2151 — not one byte of growth.**
`cg` sits pinned at 63.9–64.0 MB of the 64 MB limit the whole time, and the kernel
killed it with `anon-rss` at 22.1 MB. So the kill was not driven by the process's
own anonymous memory: something charged to the same cgroup, outside RSS, held the
remaining ~40 MB. `dicts/` holds 257 MB of bodies whose page cache is charged to
this cgroup, and on the memory path the retention reservation also sits in RAM
(`resume 64 MB of RAM (clamped, no -idem-dir)`) instead of being written to disk.
The `dirty` column is the tell: it climbs 20.1 → 29.9 → 39.8 MB across the last
60 s while both `rss` and `cache` hold still, so the charge being added on top of
the process was writeback that could not be dropped, and `cg` had no headroom left
to absorb it. **Page cache and dirty pages are counted against the same 64 MB as
the process**, and when that total is at the ceiling the kernel's answer is a
`oom-kill`, not a page-cache eviction.

`main` at steady state, for contrast (`main`'s `sample.csv`):

```
first sample 4.074 MB   peak 18.996 MB (t=5509.7)
MB/min by 30 min segment: 0-30m +0.04465 | 60-90m +0.04912 | 90-120m +0.00582
                          120-150m -0.00002 | 150-180m -0.01545
last 30min -0.01252 | last 60min -0.00578 | last 120min +0.00776
RSS flat across 120-150m: min 18.887 max 18.891 (spread 0.004 MB)
```

The peak above is a 1 Hz point sample, so a spike between two ticks would not
appear in it. `VmHWM` closes that gap: it is the kernel's cumulative
high-water mark, so any reading is a floor on the true peak, and the highest
reading ever taken is the peak up to that moment. Across the whole 10,890 s
run, `main`'s `VmHWM` never read above 19.00 MB.

```
$ grep "main hwm" vmhwm.log | grep -oE "hwm_kb=[0-9]+" | sort | uniq -c | sort -rn
    358 hwm_kb=19452      ← 19,452 KB = 19.00 MB, the value seen most often
     94 hwm_kb=18736
     87 hwm_kb=16588
     29 hwm_kb=16920
```

`19,452 KB` and `18.9961 MB` are the same value (19,452 / 1024 = 18.9961).
**From start to finish the process never exceeded 19.00 MB**: the 1 Hz sampling
has a blind spot, the high-water mark does not, and the two agree.

**What the rise is, mechanically: the idem index filling — not a warm-up.** The
`-idem-mb 512` budget reaches a steady state of **8,192** entries
(`idem/*.meta` counted at the end of the run), each costing ≈504 B of resident
index:

```
8,192 × 504 B ≈ 3.94 MB
```

From **15.17 MB at t≈1600** to **18.996 MB at t=5509.7** is **+3.83 MB**, the
same magnitude — that is the index filling up. Once the budget filled, eviction
began and the entry count was pinned, so the fill stopped: 90–120m is already
down to +0.00582 MB/min and 120–150m reads 18.887 at −0.00002. Bounded by the
budget — not a start-up transient, not a leak.

`main` ran the same load under the same 64 MB ceiling and logged `failcnt=0`,
`under_oom=0` for the whole run: the kernel never had to kill it there. Both
cells filled the cgroup; only one had a process that could not give the pages
back. In `main` the retained bytes went to the idem region on disk, so what the
cgroup was holding was reclaimable file cache — which is exactly what the flag
buys, and it is not a statement about the retention code being buggy.

**What this means for deployment.** Setting `-idem-dir` does not make the
64 MB limit generous — it takes the retention reservation out of the process's
own anonymous memory and puts the retained bytes in a file the kernel can
reclaim, which is why one cell logged `failcnt=0` and the other was killed.
**A 64 MB cgroup is not enough for the memory retention path**, even on the fixed
build with a flat 23.96 MB RSS. Pass `-idem-dir`; or size the container above
the limit you actually intend the process to honour, and accept that "64 MB"
then means page cache included rather than RSS.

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
  "failed_4xx": 1,
  "failed_5xx": 1,
  "failed_transport": 0,
  "failed_other": 0,
  "delta_hits": 940,
  "delta_misses": 12,
  "up_raw": 981000000,
  "up_wire": 120400000,
  "down_raw": 78000000,
  "down_wire": 78000000,
  "resume_replays": 18,
  "replay": {
    "hits": 312,
    "rejects": 7,
    "saved_bytes": 4194304,
    "reject_reasons": {
      "incomplete": 0,
      "non_2xx": 6,
      "empty_body": 1,
      "canceled": 0,
      "upstream_error": 0
    }
  }
}
```

That is the whole schema (`stats.rs::format_snapshot`). **There are no
latency percentiles and no `statuses`/`encodings` histograms in this
snapshot** — the Go server publishes those, the Rust one does not yet. If you
need p50/p90, aggregate `server.jsonl` yourself. The one `encodings` key worth
keeping as a scalar — `resume` in Go — is `resume_replays` here; the rest of
that histogram is still absent.

`failed` is the total and `failed_4xx`/`failed_5xx`/`failed_transport`/
`failed_other` **partition** it: the four always sum to `failed`, never overlap.
The split answers the question a health card asks — *is the upstream failing,
or is this something else?*

| bucket | meaning | what to do |
|---|---|---|
| `failed_4xx` | the upstream answered 4xx (a rejected request, not a broken one) | the client is wrong or unauthorized; not a server-health problem |
| `failed_5xx` | the upstream answered 5xx | the upstream is failing — this is the health figure |
| `failed_transport` | no response at all (`status: 0` on a real request): connect/read failure | the tunnel or upstream reachability is failing |
| `failed_other` | 1xx, 3xx, or a status outside the HTTP ranges (a garbage head) | rare; a proxy/intermediary answering something unexpected |

These are **buckets, not a per-code histogram**: the exact status is still in
`server.jsonl` (`"status":504`, …) if a panel ever needs it, and counting every
code on the request path would mean either a `Mutex<HashMap>` (contention —
`record()` runs per request from async tasks) or a fixed array whose size bets
on which codes occur. The four causes are what the health card reads, so they
get four relaxed atomics and nothing else.

The buckets are fed **only** by records where `is_request_outcome()` is true,
same as `failed` itself (see the `enc` table below): a `replay-reject` or
`resume-replay` record carries `status: 0` — the exact shape of a transport
failure — and must not inflate `failed_transport`. Local replay decisions are
therefore never in this breakdown; they are counted under
`replay.reject_reasons` instead. Upstream errors are the health signal; a
reject is the plugin working as designed.

`replay.reject_reasons` is why the plugin **declined** a stored entry, and the
distinction matters when a hit rate looks low:

| reason | meaning | what to do |
|---|---|---|
| `incomplete` | the sidecar says the upstream never finished this body — a process killed during `commit_part` | a crash artefact, not an upgrade one: every committed entry carries `"final":true` (§6) |
| `non_2xx` | the stored head was outside `200..300` (3xx included) | the upstream is answering errors; the entry is deleted, not retried |
| `empty_body` | a 2xx that carried no bytes | the upstream was broken but said nothing |
| `canceled` | the client walked away mid-exchange | the stored prefix is not a complete answer |
| `upstream_error` | the upstream ended in error, so the prefix is truncated | — |

A **reject is not a miss**. A miss (no entry at all) is not counted anywhere:
the request simply goes to the upstream. A reject means an entry existed and
`replay::judge` refused it.

`enc` in the per-request log is the request encoding: `identity`, `zstd`,
`dcz2`, or `delta-miss`. A `delta-miss` means the client compressed against a
base this server does not have — normal on a fresh server, and the client
re-sends in full. `delta_hits`/`delta_misses` in the snapshot are those same
two outcomes counted.

`enc` also carries the **non-upstream** records, which are what make a hit
rate explainable. Two of the three are not request outcomes at all; the third
is:

| `enc` | status | counted in `requests`? | what it means |
|---|---|---|---|
| `replay` | the stored 2xx | **yes** — a hit is a request | answered from the region; the upstream was not contacted (`ms_upstream: 0`) |
| `replay-reject` | `0` | no — a decision | an entry was found and refused; the real request follows on the next line |
| `resume-replay` | `0` | no — a resume | `RESUME` re-sent a stored prefix of a response already counted |

Both non-outcome records carry `status: 0`, and that is exactly why
`stats.rs::record` gates the outcome block on
`RequestRecord::is_request_outcome` instead of on a status code: `status: 0`
means "no upstream head" for a real request — which is `failed` and
`failed_transport` — and "this line is a note, not an outcome" for these two.
A new record type opts out by extending that predicate, so nothing has to
remember to OR itself in (which is how issues #13 and #14 both arose).

A `replay-reject` line is a **decision record**: the client never sees it. The
response it does see is the `identity`/`zstd`/`dcz2` line immediately after. So
**one rejected request leaves two log lines but is one request** — and that
request is the second line. The decision record does not move `requests`, `ok`
or `failed` at all (`stats.rs::record` routes it to the `replay.*` counters
only), so a reject never shows up as a failure, and the snapshot's `requests` is
always exactly `ok + failed`. It follows that a reject does not move any
`failed_*` bucket either: the breakdown is a partition of `failed`, so a record
absent from the total is absent from every cause. `replay_hits` is part of
`requests` (a hit is a request that got a complete response), while
`replay_rejects` is not — reject records are decisions, not outcomes, so the
two no longer add up to the total
(`stats.rs::replay_counters_separate_hits_from_rejects` pins both facts).

A `resume-replay` line is the same shape and must not be confused with a
failure: a client that drops mid-body and reconnects produces one `RESUME`,
which leaves this line and moves nothing but `resume_replays`. Its bytes were
already counted by the request that produced the response, so no byte total
moves either — and no `failed_*` bucket moves, even though the line carries
`status: 0`. Before that was fixed, every resume charged `failed` (issue #14).

That figure exists because Go exposed a `resume` key in its `encodings`
histogram and this snapshot publishes no histograms: without it, the JSONL line
would be the only server-side trace of a resume. It is flat (beside
`delta_hits`), outside the `replay` block — retention is not the replay plugin.

If you tally `server.jsonl` by hand, skip the lines that carry
`"replay_reject"` **and** the ones whose `"enc"` is `"resume-replay"`
(`grep -v '"replay_reject"' | grep -v '"resume-replay"'`) — not `"status":0`,
which would also drop real transport failures — or you will count one rejected
request and every resumed response twice.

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

### Replay entries survive an upgrade of this binary

`replay::judge` requires `Meta::final_`, but that field is not new: the disk
region has written `"final":true` since `63c3481` (the region's first commit,
2026-12-04). So a region written by any earlier Rust binary is fully
serviceable after an upgrade — **the cache is warm, not reset**.

Verified on the 2026-12-09 deploy: 113 entries dated 12-05 were hydrated at
startup and every one carried `"final":true` (`grep -L final *.meta` → 0
files). `reject_reasons.incomplete` stayed at 0.

The distinction the field buys is therefore **not** "old format vs new format"
— it is "committed vs crashed mid-write". A process killed during
`commit_part` leaves a sidecar that `judge` refuses, which is exactly what
must happen and what Go cannot detect (its `hydrateOne` marks every entry
`complete` unconditionally). Do not read `incomplete` rejects as an upgrade
artefact; they are a crash artefact.

## 7. Not covered by this deployment

**Compatibility with the Go server does not exist.** The Rust server speaks
ALPN `reply9842/3`; the Go server speaks `/1` and `/2`. There is no overlap,
so a Go client cannot reach this server and vice versa. This is intentional
(owner: "不考虑兼容"). Migration is a client+server pair swap, not a
rolling upgrade of one side.

The client side of that swap is `r9842` (the CLI) or the nsh GUI app in
`apps/gui/`; both embed the same kernel.

### Client feature switches

The client's switches are two-state. The old `auto` value was removed in #18
(it meant `off` for downlink and `on` for replay, which was the ambiguity) and
is a hard error on the CLI:

| flag | default | meaning |
|---|---|---|
| `-downlink off/on` | `off` | ask the server to zstd-compress responses; the measured TTFB cost is +388 ms |
| `-replay off/on` | `on` | let the server answer a repeated request from its idempotency region |
| `-no-replay` | — | alias for `-replay off`; combining it with an explicit `-replay on` is a conflict |

`-delta` and `-resume` are likewise `off | on` (defaults `off` and `on`). Old
configuration files may still say `"auto"`, which loads as the value it always
actually produced: `delta` → `off`, `downlink_zstd` → `off`, `replay` → `on`,
`resume` → `on`. The CLI rejects `auto` everywhere.

## Before production

The list above is the honest one; here it is in one place.

1. **The memory-only retention path's leak is fixed; the memory path is still
   not deployable under a 64 MB cgroup.**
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
   been measured for 120 s only (and separately, a 35.8 min run that ended in
   an `oom-kill`, see the note below), and the production path for 300 s and
   3.025 h. A 3 h run at this load shape has now landed — `main` ran the full
   10,890 s and completed normally (`cell main complete; containers removed`),
   with `failcnt=0` — but 300 s of flat slope in production does not
   substitute for that one containerised run. Until the memory path has its
   own long run, deploy with `-idem-dir` rather than running the memory path and
   calling it 64 MB.
   **The long memory-path run is negative for a different reason:** §2's
   `control` cell held a flat 23.96 MB RSS and was still `oom-killed` at
   35.8 min under `--memory 64m`, because page cache and dirty writeback share
   the cgroup with the process. That is not this defect returning; it is the
   memory path's 64 MB cgroup budget being insufficient regardless of the fix.
   The disk path's 3.025 h run (§2's `main` cell) is `failcnt=0` and
   completed normally, but it is one run at one body size.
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
