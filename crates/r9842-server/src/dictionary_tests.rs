//! Dictionary behaviour the delta path depends on.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use r9842_codec::BaseId;

use crate::dictionary::{Dictionary, MIN_DICT_BODY};

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(tag)
        .tempdir()
        .expect("temp dir")
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| seed.wrapping_add(index as u8))
        .collect()
}

#[test]
fn insert_then_get_returns_the_exact_bytes() {
    let dir = temp_dir("dict-roundtrip");
    let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(7, 16 * 1024);
    let id = store.insert(&payload);

    assert_eq!(id, BaseId::hash(&payload));
    let loaded = store.get(&id).expect("hit");
    assert_eq!(loaded, payload);
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), payload.len() as u64);
}

#[test]
fn a_second_insert_of_the_same_body_is_a_no_op() {
    let dir = temp_dir("dict-idempotent");
    let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(3, 8 * 1024);

    let first = store.insert(&payload);
    let second = store.insert(&payload);

    assert_eq!(first, second);
    assert_eq!(store.len(), 1, "duplicate insert must not index twice");
    assert_eq!(
        store.bytes(),
        payload.len() as u64,
        "duplicate insert must not double-count the budget"
    );
}

#[test]
fn bodies_below_the_minimum_are_not_retained_but_still_return_an_id() {
    let dir = temp_dir("dict-small");
    let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let tiny = body(1, MIN_DICT_BODY - 1);
    let id = store.insert(&tiny);

    assert_eq!(id, BaseId::hash(&tiny), "the id is always returned");
    assert!(store.get(&id).is_none(), "but nothing is stored");
    assert_eq!(store.len(), 0);
}

#[test]
fn a_body_larger_than_the_whole_budget_is_rejected() {
    let dir = temp_dir("dict-oversize");
    let store = Dictionary::open(dir.path().to_path_buf(), 64 * 1024).expect("open");
    let huge = body(9, 128 * 1024);
    let id = store.insert(&huge);

    assert!(!id.is_zero());
    assert!(store.get(&id).is_none());
    assert!(store.is_empty());
}

#[test]
fn fifo_eviction_drops_the_oldest_body_first() {
    let budget = 64 * 1024;
    let dir = temp_dir("dict-evict");
    let store = Dictionary::open(dir.path().to_path_buf(), budget).expect("open");

    // Three 32 KiB bodies in a 64 KiB budget: the first must go.
    let a = body(1, 32 * 1024);
    let b = body(2, 32 * 1024);
    let c = body(3, 32 * 1024);
    let ia = store.insert(&a);
    let ib = store.insert(&b);
    let ic = store.insert(&c);

    assert!(store.get(&ia).is_none(), "oldest must be evicted");
    assert!(store.get(&ib).is_some());
    assert!(store.get(&ic).is_some());
    assert!(store.bytes() <= budget, "budget must hold");
}

#[test]
fn forget_removes_the_entry_and_the_file() {
    let dir = temp_dir("dict-forget");
    let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(5, 8 * 1024);
    let id = store.insert(&payload);

    store.forget(&id);

    assert!(store.get(&id).is_none());
    assert!(store.is_empty());
    assert_eq!(
        store.bytes(),
        0,
        "forgetting must release the budget it accounted"
    );
}

#[test]
fn get_of_an_unknown_or_zero_id_is_a_miss() {
    let dir = temp_dir("dict-miss");
    let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(11, 8 * 1024);
    let id = store.insert(&payload);

    let absent = BaseId::hash(b"never stored");
    assert!(store.get(&absent).is_none());
    assert!(store.get(&BaseId::ZERO).is_none());
    assert!(store.get(&id).is_some(), "the real one still resolves");
}

#[test]
fn reopened_store_re_indexes_the_bodies_on_disk() {
    let dir = temp_dir("dict-reopen");
    let payload = body(13, 16 * 1024);
    let id = {
        let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
        store.insert(&payload)
    };

    let reopened = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("reopen");
    assert_eq!(reopened.len(), 1, "the body on disk must be re-indexed");
    assert_eq!(reopened.get(&id).expect("hit after reopen"), payload);
}

#[test]
fn reopen_over_budget_keeps_only_what_fits() {
    let dir = temp_dir("dict-reopen-budget");
    {
        let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
        store.insert(&body(1, 32 * 1024));
        store.insert(&body(2, 32 * 1024));
        store.insert(&body(3, 32 * 1024));
    }

    // Reopening with a third of the previous budget must drop bodies, not
    // fail.
    let reopened = Dictionary::open(dir.path().to_path_buf(), 48 * 1024).expect("reopen");
    assert!(reopened.bytes() <= 48 * 1024);
    assert_eq!(reopened.len(), 1, "only the newest body fits");
}

/// Reopening must restore the same index the first open built.
///
/// The allocation-level gate ("opening must not read the bodies") lives in
/// `tests/open_memory.rs`, because it needs a counting allocator and this
/// module runs in the same binary as the rest of the unit tests. This test
/// covers the complementary property: an index recovered from metadata alone is
/// still enough to resolve a body.
#[test]
fn a_reopened_index_still_resolves_its_bodies() {
    let dir = temp_dir("dict-open-no-body-read");
    const BODY: usize = 8 * 1024 * 1024;
    let id = {
        let store = Dictionary::open(dir.path().to_path_buf(), 16 << 20).expect("open");
        let id = store.insert(&body(41, BODY));
        assert_eq!(store.len(), 1);
        id
    };

    let reopened = Dictionary::open(dir.path().to_path_buf(), 16 << 20).expect("reopen");
    assert_eq!(reopened.len(), 1, "the body must still be indexed");
    assert_eq!(
        reopened.bytes(),
        BODY as u64,
        "the index must account the body's recorded length"
    );
    assert!(
        reopened.get(&id).is_some(),
        "an indexed body must still resolve through `get`"
    );
}

#[test]
fn a_truncated_body_is_treated_as_a_miss_and_dropped() {
    let dir = temp_dir("dict-truncated");
    let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(17, 16 * 1024);
    let id = store.insert(&payload);

    // Simulate an interrupted write: the file shrinks behind the index.
    let path = dir.path().join(format!("{}.bin", hex(id.as_bytes())));
    std::fs::write(&path, &payload[..1024]).expect("truncate");

    assert!(
        store.get(&id).is_none(),
        "a short base cannot decode a delta"
    );
    assert!(store.get(&id).is_none());
    assert!(
        store.is_empty(),
        "the broken entry must be dropped, not retried"
    );
}

/// The invariant that cost the Go server three production incidents: no
/// filesystem work under the index lock.
///
/// `get` and `forget` are on the `DELTA_MISS` request path, so a read or unlink
/// inside the critical section would serialise every request behind one slow
/// syscall.
///
/// This injects a known 8 ms delay at the real IO sites and then measures only
/// the lock (`lock_wait()`, which takes and releases it and reads nothing).
/// With the invariant holding, the lock stays in the microsecond range because
/// the delay runs outside it; if any IO moved inside the lock, every
/// `lock_wait()` would have to wait out the delay.
///
/// The earlier version timed `store.get()` end to end. That includes the
/// `fs::read` which deliberately runs **outside** the lock (see
/// `Dictionary::get`'s own doc comment), so a single slow read on a busy
/// volume presented as a "lock held across IO" red. It was observed flaking on
/// this machine — `worst get() took 57.14ms` over 7680 reads, 1 run in 6, with
/// no code change behind it. `idem_tests` had the identical defect and was
/// fixed first; this is the same fix for the same reason.
#[test]
fn the_index_lock_is_not_held_across_file_io() {
    use std::time::Duration;

    // The idem lock tests inject a delay into their own store and run their
    // own busy threads; the shared mutex keeps this test's 8 ms window, and
    // the CPU it needs to measure it, to itself. See
    // `idem_tests::LOCK_DISCIPLINE` for both mechanisms.
    let _exclusive = crate::idem_tests::lock_discipline_guard();
    let _reset = DelayReset;

    let dir = temp_dir("dict-lock");
    let store = Arc::new(Dictionary::open(dir.path().to_path_buf(), 8 << 20).expect("open"));

    // Populate enough bodies that a lock-held scan would be measurable.
    let mut ids = Vec::new();
    for seed in 0..64u8 {
        ids.push(store.insert(&body(seed, 8 * 1024)));
    }

    // Every real IO in the store now costs 8 ms.
    const INJECTED_MS: u64 = 8;
    crate::dictionary::set_io_delay(INJECTED_MS);

    let reads = Arc::new(AtomicUsize::new(0));

    // Contend: readers call `get` (which reads a file) and sample the lock
    // right after, so the IO path keeps running and stays contended.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&store);
        let ids = ids.clone();
        let stop = Arc::clone(&stop);
        let reads = Arc::clone(&reads);
        handles.push(std::thread::spawn(move || {
            let mut samples = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                for id in &ids {
                    let _ = store.get(id);
                    reads.fetch_add(1, Ordering::Relaxed);
                    samples.push(store.lock_wait().as_nanos() as u64);
                }
            }
            samples
        }));
    }

    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    let mut samples = Vec::new();
    for handle in handles {
        samples.extend(handle.join().expect("reader thread"));
    }

    let total = reads.load(Ordering::Relaxed);
    assert!(total > 0, "the readers must have run");

    // Each `get` does one 8 ms read outside the lock, so a correct build
    // samples the microsecond lock while IO runs beside it. The bound is on
    // the *90th percentile*, not the maximum, for the reason spelled out in
    // the idem sibling: a maximum is also red for a reader the OS merely
    // descheduled, which is noise rather than a lock held across IO. A read
    // moved inside the lock is systematic and moves every percentile, p90
    // included, to the injected delay.
    let p90 = crate::idem_tests::p90_ns(&mut samples);
    let max = *samples.last().expect("samples");
    assert!(
        p90 < INJECTED_MS * 1_000_000 / 4,
        "the index lock was held across file IO: p90 lock wait {:?} \
         approached the injected {INJECTED_MS} ms IO delay, over {total} \
         gets (max sample {:?})",
        Duration::from_nanos(p90),
        Duration::from_nanos(max),
    );
}

/// Clears the injected IO delay when the test ends, red or green. See the
/// idem sibling: a panicking test must not leave 8 ms baked into the process.
struct DelayReset;

impl Drop for DelayReset {
    fn drop(&mut self) {
        crate::dictionary::set_io_delay(0);
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
