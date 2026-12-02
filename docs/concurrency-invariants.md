# Concurrency invariants (normative)

These exist because of a production incident on 2026-12-02: the Go server's
spool took a global mutex, and every completed request triggered an O(n) scan
plus a filesystem `unlink` inside that mutex. Under load, one slow unlink froze
**119 of 214 goroutines for up to 51 minutes**; requests reached the server and
then hung. A restart did not help, because shutdown waited on the same mutex.

Every implementation (Go hotfix, Rust crates, future servers) MUST hold these
invariants. They are testable, and the tests are part of the gate.

## I1 — No filesystem I/O while holding a shared/global lock

`open`, `read`, `write`, `rename`, `unlink`, `stat`, `readdir` and `sync` MUST
NOT run while holding a lock that other request paths contend on.

Pattern: take the lock, mutate in-memory state, collect the work items
(paths to unlink, files to write, sidecars to persist), release, then do I/O.
Results that must be visible to other threads are re-applied under the lock in
a second, short critical section.

## I2 — No O(n) work on the request path under a lock

Byte accounting, LRU bookkeeping and victim selection are O(1). Whole-table
scans (`for _, e := range entries`) MUST NOT appear in `acquire`, `append`,
`finish`, `promote` or `evict` while holding the global lock.

- budgets use incremental counters updated at the mutation site;
- eviction walks the LRU list from the tail until the budget is satisfied, and
  only touches as many entries as it must remove;
- `stats()` may scan, but it is a diagnostics endpoint, not the hot path.

## I3 — Eviction is asynchronous and idempotent

Request paths only mark work (`wake` channel / notify). A single maintenance
task performs deletion, batch-limited (e.g. ≤64 victims per pass), retries on
transient failure, and converges the budget within a bounded time.

Deletion MUST be safe if the entry is concurrently re-acquired: removal first
detaches the entry from the index (under lock), then unlinks the file outside.
A re-acquired entry gets a new file path, so a late unlink can never delete a
live entry.

## I4 — No unbounded waits tied to another thread's I/O

`wait_for_more` style calls take a timeout. A reader waiting for upstream data
MUST also observe a deadline. Entries with zero bytes and no completion are
stale after `stale_active_timeout` (default 120 s) and are reclaimed on the next
`acquire`, so a lost producer can never pin a key forever.

## I5 — Shutdown must not wait on the hot-path lock

`close()` sets a flag, wakes waiters, and does at most a short, bounded
critical section (e.g. ≤500 ms). It MUST NOT take the same global mutex that a
stuck request path may be holding, and MUST NOT close thousands of file
descriptors one by one. The OS reclaims descriptors at exit; the server only
needs to persist metadata that must survive (sidecars).

Target: SIGTERM → process exit ≤ 2 s with 16 k cached responses.

## I6 — Startup must not block the listener on housekeeping

Directory pruning, index warming and orphan cleanup run **after** the port is
open, on a background task, bounded per pass. Opening the listener may do only
O(1) work (mkdir + format check + one cheap sanity check).

Target: process start → listener accepting ≤ 1 s with 16 k cached responses;
warm index ≤ 3 s in the background.

## I7 — Lock ordering is fixed and documented

If two locks are ever nested, the order is documented and enforced by a single
helper. Preferred: never nest. The Rust design uses:

- `Arc<RwLock<Index>>` for the in-memory map (短临界区, O(1));
- `DashMap`/sharded maps instead of a single mutex where contention is real;
- per-entry state in `tokio::sync::Mutex` only when an entry needs interior
  mutability, never while doing I/O;
- channels/notifications instead of polling.

## Test requirements

Each implementation must ship a regression test that fails on the old design:

1. **load under cache pressure** — 8 000 completed entries, 64 concurrent
   acquire+finish loops, assert all complete in ≤5 s and max lock wait
   ≤500 ms;
2. **slow unlink** — inject a filesystem wrapper whose `remove` sleeps 50 ms;
   assert request latency p99 stays ≤200 ms and the maintenance task (not the
   request path) absorbs the delay;
3. **zombie producer** — an entry that never completes is reclaimed after
   `stale_active_timeout` and the key can be reused;
4. **fast restart** — 16 000 cached responses: start→accept ≤1 s,
   SIGTERM→exit ≤2 s;
5. **convergence** — with 2× the budget in cached bytes, the maintenance task
   brings usage under budget within 30 s without any request-path stall.
