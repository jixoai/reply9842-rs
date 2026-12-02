# Benchmark plan: Go vs Rust

Goal: a reproducible, same-machine comparison of the Go implementation
(`jixoai/reply9842`, production v0.7.1) and the Rust implementation
(`reply9842-rs`) covering memory, CPU and I/O, plus a performance baseline for
the future Rust server.

## Ground rules

1. **Same test topology** for both implementations:

```
load generator (tokio/Go benchmark client)
      │  local HTTP/1.1, N concurrent SSE requests
      ▼
relay-client (Go or Rust)  ── tunnel ──▶  relay-server (Go for the client
                                             comparison; Rust later)
                                                  │
                                                  ▼
                                       fake upstream (SSE emitter)
```

2. **The fake upstream is the reference workload**, not a real model. It emits
   deterministic SSE frames at a configured token rate. This measures tunnel
   overhead instead of provider latency (the 2026-12-02 incident showed that
   real-model latency swamps every local metric).

3. **CPU quota** for every process under test: taskset/pin to 2 cores (matching
   the 2-vCPU Hong Kong box) when the host has more. Record the host load
   average in the report; abort a run if 1-minute load exceeds 15% of core
   count.

4. **Fresh state per run**: new temp dirs for history/spool, process restarted
   between scenarios, page cache may stay warm (that is realistic) but must be
   identical for both implementations within the same scenario.

5. Every data point in the report carries: command line, commit/tag, host,
   duration, sample interval, and the raw log path.

## Workloads

| id | name | request body | response | target rate |
|---|---|---|---|---|
| W1 | small-plain | 16 KiB | 4 KiB once | 1 req/s × 60 s |
| W2 | sse-fast | 1 MiB (repeating 1 KiB pattern) | SSE 64 KiB @ 3000 tok/s | 1 req/s × 60 s |
| W3 | sse-slow | 1 MiB | SSE 32 KiB @ 300 tok/s | 1 req/s × 60 s |
| W4 | sse-conc10 | 1 MiB | SSE 64 KiB @ 3000 tok/s | 10 concurrent × 60 s |
| W5 | sse-conc50 | 1 MiB | SSE 32 KiB @ 300 tok/s | 50 concurrent × 60 s |
| W6 | delta-hit | 1 MiB, 99% identical to the previous body | SSE 64 KiB | 20 req/s × 60 s |
| W7 | resume | 1 MiB | SSE 128 KiB @ 300 tok/s, upstream cuts the connection at 50% | 10 concurrent × 3 disconnects |

W6 requires the client to have a warm history; run a 30 s warmup of the same
body before measuring.

W7 is only meaningful for the client path: it measures reconnect + RESUME
latency and lost bytes.

## Metrics

Per process (sampled every 1 s):

- RSS (VSS optional), peak RSS;
- CPU: user+system percent of one core (and normalized to the quota);
- thread count;
- I/O: bytes read/written (from `/proc/<pid>/io` on Linux containers; on macOS
  use `ps` for RSS/CPU and `lsof`/`nettop` for sockets — I/O counters are
  Linux-only, so I/O is measured in the Linux container);
- GC: Go `gctrace` (or MemStats via pprof) — stop-the-world pauses and GC
  cycles; Rust has no GC, so report allocator RSS and peak only.

Per request (client and server logs):

- TTFB (`ms_upstream`), total (`ms_total`), wire time (`ms_wire`);
- `up_raw`/`up_wire`/`down_raw`/`down_wire`;
- status and errors.

Aggregate per scenario: p50/p90/p99, throughput (req/s), aggregate downlink
KB/s, total bytes on the wire, error rate.

## Where it runs

- **Linux container** (Docker, same host, `--cpus 2`, memory limit 4 GiB) for
  both implementations, so `/proc` I/O counters and identical CPU quotas are
  available. macOS host runs are only used as a sanity cross-check.
- One run = one container, killed and recreated per scenario.

## Client comparison (now)

Only the client can be compared today: both clients point at the same Go
server (production build, run locally with the same flags) and the same fake
upstream.

Deliverable: `docs/benchmarks/client-go-vs-rust.md` with the table:

| scenario | impl | peak RSS | CPU% | threads | read+write bytes | TTFB p50/p99 | total p99 | req/s |

## Server baseline (now) and Rust target (later)

Run the Go server locally against the fake upstream for W1–W5, record peak RSS,
CPU, I/O and latency. This becomes the **budget** the Rust server must meet:

- peak RSS ≤ Go peak (absolute goal: ≤ 100 MB idle, ≤ 200 MB under load);
- CPU% ≤ Go CPU% for the same workload;
- I/O bytes ≤ Go bytes (spool + dictionary);
- p99 latency ≤ Go p99 + 10 ms.

## Reproducibility

Harness lives in `tools/bench/` of `reply9842-rs`:

```
tools/bench/
  fake-upstream      (SSE emitter, configurable rate/size)
  loadgen            (concurrent client with per-request stats)
  run.sh             (scenario matrix, container orchestration, sampling)
  summarize.py       (logs -> markdown tables)
```

`run.sh` accepts `--impl go|rust --scenario W1..W7`; it writes
`out/<impl>/<scenario>/{client.jsonl,server.jsonl,rss.csv,cpu.csv,io.csv}`.

## Anti-flakiness

- each scenario runs twice; report the second run unless the first is within
  5%; if the two differ by >5%, run a third and report the median;
- warmup ≥ 10 s excluded from aggregates;
- fixed request IDs and deterministic bodies so result hashes and delta
  behavior are identical across implementations;
- no background compilation on the host during a run (check `pgrep rustc`);
- container network is loopback only (no WAN variance).
