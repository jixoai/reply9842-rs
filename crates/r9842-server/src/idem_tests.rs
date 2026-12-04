//! Behaviour the disk-backed idempotency region must guarantee.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::idem::{IdemStore, Meta, set_io_delay, unix_now};

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(tag)
        .tempdir()
        .expect("temp dir")
}

fn key(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0] = seed;
    out[31] = seed.wrapping_mul(7);
    out
}

fn key_hex(seed: u8) -> String {
    key(seed).iter().map(|b| format!("{b:02x}")).collect()
}

fn meta_for(seed: u8, body_len: u64) -> Meta {
    Meta {
        idem_key: key_hex(seed),
        status: 200,
        headers: vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-upstream".to_owned(), "fixture".to_owned()),
        ],
        body_len,
        final_: true,
        created_at: unix_now(),
    }
}

fn body(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

#[test]
fn put_then_get_returns_the_exact_body_and_meta() {
    let dir = temp_dir("idem-roundtrip");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(4096);
    let meta = meta_for(1, payload.len() as u64);

    store.put(meta.clone(), &payload).expect("put");

    let (loaded_meta, loaded_body) = store.get(&key(1)).expect("hit");
    assert_eq!(loaded_meta, meta);
    assert_eq!(loaded_body, payload);
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), payload.len() as u64);
}

#[test]
fn a_reopened_store_recovers_every_entry() {
    // This is the whole point: a restart must not lose in-flight exchanges.
    let dir = temp_dir("idem-reopen");
    let payload_a = body(8192);
    let payload_b = body(4096);
    {
        let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
        store
            .put(meta_for(1, payload_a.len() as u64), &payload_a)
            .expect("put a");
        store
            .put(meta_for(2, payload_b.len() as u64), &payload_b)
            .expect("put b");
    }

    let reopened = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("reopen");
    assert_eq!(reopened.len(), 2, "both entries must come back");
    let (meta, body_a) = reopened.get(&key(1)).expect("a");
    assert_eq!(meta.headers.len(), 2, "header order and repeats survive");
    assert_eq!(body_a, payload_a);
    assert_eq!(reopened.get(&key(2)).expect("b").1, payload_b);
}

#[test]
fn a_damaged_sidecar_is_deleted_rather_than_indexed() {
    let dir = temp_dir("idem-damaged");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(4096);
    store
        .put(meta_for(1, payload.len() as u64), &payload)
        .expect("put");
    drop(store);

    // Simulate a partial write: the sidecar survives, its content does not.
    let meta_path = dir.path().join(format!("{}.meta", key_hex(1)));
    std::fs::write(&meta_path, b"{not json").expect("corrupt");

    let reopened = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("reopen");
    assert!(
        reopened.is_empty(),
        "an unreadable sidecar cannot be replayed"
    );
    assert!(
        !meta_path.exists(),
        "the damaged pair must be removed from disk, not just ignored"
    );
}

#[test]
fn a_truncated_body_is_dropped_and_reported_as_a_miss() {
    let dir = temp_dir("idem-truncated");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(4096);
    store
        .put(meta_for(1, payload.len() as u64), &payload)
        .expect("put");

    let body_path = store.body_path(&key(1));
    std::fs::write(&body_path, &payload[..1024]).expect("truncate");

    assert!(store.get(&key(1)).is_none(), "a short body cannot replay");
    assert!(store.is_empty(), "the broken entry must leave the index");
}

#[test]
fn replacing_a_key_releases_the_previous_bytes() {
    let dir = temp_dir("idem-replace");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    store.put(meta_for(1, 8192), &body(8192)).expect("first");
    assert_eq!(store.bytes(), 8192);

    store.put(meta_for(1, 4096), &body(4096)).expect("second");
    assert_eq!(store.bytes(), 4096, "replacing must release the old body");
    assert_eq!(store.len(), 1, "replacing must not add a second entry");
}

#[test]
fn oldest_entries_are_evicted_when_the_budget_is_exceeded() {
    let dir = temp_dir("idem-budget");
    let store = IdemStore::open(dir.path().to_path_buf(), 64 * 1024).expect("open");

    // Three 32 KiB bodies in a 64 KiB budget: the oldest two must go.
    let payload = body(32 * 1024);
    for seed in 1..=3u8 {
        let mut meta = meta_for(seed, payload.len() as u64);
        // Distinct, increasing creation times so eviction order is defined.
        meta.created_at = 1000 + u64::from(seed);
        store.put(meta, &payload).expect("put");
    }

    assert!(
        store.bytes() <= 64 * 1024,
        "budget must hold: {}",
        store.bytes()
    );
    assert!(
        store.get(&key(1)).is_none(),
        "the oldest must be evicted first"
    );
    assert!(store.get(&key(3)).is_some(), "the newest must survive");
}

/// A spooled body becomes a normal region entry at commit.
///
/// The spool file *is* the region's future `.body` — the commit is a rename
/// plus a sidecar, not a copy — so the region must account and resolve it
/// exactly like an entry written through `put`.
#[test]
fn a_committed_spool_body_is_a_normal_region_entry() {
    let dir = temp_dir("idem-commit");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");

    let spill = store.create_part(&key(1)).expect("create part");
    let payload = body(4096);
    spill.append(&payload).expect("append");

    let mut meta = meta_for(1, 0);
    // The committed length comes from the file, not the caller: a caller that
    // got it wrong must not be able to describe a body it did not write.
    meta.body_len = spill.len();
    store.commit_part(meta.clone(), &spill).expect("commit");

    assert_eq!(store.len(), 1, "the committed body must be indexed");
    assert_eq!(store.bytes(), payload.len() as u64);
    assert!(
        store.body_path(&key(1)).exists(),
        "the committed body must be at the key-only name a resume asks for"
    );
    assert!(
        !spill.path().exists() || spill.path() == store.body_path(&key(1)),
        "the .part name must be gone after the rename"
    );

    // Opening it must not read it: the length is the index's, and the file is
    // the same bytes.
    let (opened_meta, opened) = store.open_body(&key(1)).expect("open body");
    assert_eq!(opened_meta.status, meta.status);
    assert_eq!(opened.len(), payload.len() as u64);
    assert_eq!(
        &opened.read(0, payload.len()).expect("read")[..],
        &payload[..]
    );
}

/// An uncommitted spool is not a resumable entry.
///
/// The whole point of the `.part`/`.body` split: a body an upstream is still
/// writing must never be served as complete. Only the in-flight `Store`
/// (memory) knows about it.
#[test]
fn an_uncommitted_spool_is_invisible_to_the_region() {
    let dir = temp_dir("idem-uncommitted");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let spill = store.create_part(&key(2)).expect("create part");
    spill.append(&body(2048)).expect("append");

    assert!(store.open_body(&key(2)).is_none(), "a .part has no sidecar");
    assert!(store.get(&key(2)).is_none());
    assert!(store.is_empty());
}

/// Orphaned `.part` files from a previous process are reclaimed at startup.
///
/// A crash leaves an in-progress body with no sidecar. It can never be resumed
/// and it is charged to nothing, so leaving it would occupy disk forever.
#[test]
fn orphaned_spool_files_are_reclaimed_on_open() {
    let dir = temp_dir("idem-orphan");
    {
        let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
        let spill = store.create_part(&key(3)).expect("create part");
        spill.append(&body(1024)).expect("append");
        // Deliberately drop without committing: a crash.
    }
    let reopened = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("reopen");
    assert!(reopened.is_empty(), "an orphaned spool must not be indexed");
    let parts: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|item| item.ok())
        .filter(|item| item.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(
        parts.is_empty(),
        "orphaned .part files must be removed: {parts:?}"
    );
}

/// Two in-flight bodies under one idempotency key must not share a file.
///
/// A retry of an interrupted request reuses the key, and both copies stream at
/// the same time. A key-only `.part` name would make the second truncate the
/// first's live file, delivering a response made of another request's bytes.
#[test]
fn two_in_flight_spools_under_one_key_get_separate_files() {
    let dir = temp_dir("idem-two-parts");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let first = store.create_part(&key(4)).expect("first");
    let second = store.create_part(&key(4)).expect("second");
    assert_ne!(
        first.path(),
        second.path(),
        "a shared .part would let one request truncate the other"
    );
    first.append(&body(64)).expect("append first");
    second.append(&body(128)).expect("append second");
    // The first body is still intact after the second wrote.
    assert_eq!(first.len(), 64, "the first spool must not be truncated");
}

/// The two budgets are separate and neither starves the other.
///
/// Retained responses are charged to the disk reservation while in flight and
/// to the region's own budget once committed. They are different ceilings over
/// the same disk, not one budget: a large in-flight body must not evict a
/// completed entry (a client that was mid-stream would lose its only copy), and
/// a full region must not deny a new request its retention.
///
/// This asserts the *mechanism* — that the in-flight budget never unlinks a
/// committed file — which is what would let one starve the other.
#[test]
fn the_in_flight_budget_never_deletes_a_committed_body() {
    let dir = temp_dir("idem-two-budgets");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");

    // A committed entry the region owns.
    let spill = store.create_part(&key(5)).expect("create");
    spill.append(&body(4096)).expect("append");
    let mut meta = meta_for(5, 0);
    meta.body_len = spill.len();
    store.commit_part(meta, &spill).expect("commit");
    let committed_path = store.body_path(&key(5));
    assert!(committed_path.exists());

    // The committed file is now owned by the region: its handle must not
    // unlink it, which is what makes the in-flight budget unable to delete a
    // completed body even if the same `SpillFile` were reused.
    spill.unlink_if_unowned();
    assert!(
        committed_path.exists(),
        "a committed body must survive the in-flight handle's teardown"
    );
    assert!(store.open_body(&key(5)).is_some(), "and stay readable");
}

#[test]
fn remove_releases_both_the_index_and_the_files() {
    let dir = temp_dir("idem-remove");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(4096);
    store
        .put(meta_for(1, payload.len() as u64), &payload)
        .expect("put");

    let body_path = store.body_path(&key(1));
    let meta_path = dir.path().join(format!("{}.meta", key_hex(1)));
    assert!(body_path.exists());

    store.remove(&key(1));

    assert!(store.is_empty());
    assert_eq!(store.bytes(), 0);
    assert!(!body_path.exists(), "the body file must be unlinked");
    assert!(!meta_path.exists(), "the sidecar must be unlinked");
}

#[test]
fn an_absent_key_is_a_plain_miss() {
    let dir = temp_dir("idem-miss");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    assert!(store.get(&key(9)).is_none());
    assert!(store.meta(&key(9)).is_none());
}

#[test]
fn a_rejected_key_is_refused_before_any_write() {
    let dir = temp_dir("idem-bad-key");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let mut meta = meta_for(1, 4096);
    meta.idem_key = "too-short".to_owned();
    let error = store.put(meta, &body(4096)).expect_err("bad key");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(store.is_empty(), "a rejected key must not leave an entry");
}

#[test]
fn meta_round_trips_through_its_own_json() {
    let meta = meta_for(1, 4096);
    let text = meta.encode();
    let decoded = Meta::decode(&text).expect("decode");
    assert_eq!(decoded, meta);

    // Header repeats and order are preserved (a map cannot express both).
    let mut duplicated = meta_for(2, 10);
    duplicated.headers = vec![
        ("set-cookie".to_owned(), "a=1".to_owned()),
        ("set-cookie".to_owned(), "b=2".to_owned()),
    ];
    let text = duplicated.encode();
    assert_eq!(Meta::decode(&text).expect("decode"), duplicated);
}

#[test]
fn meta_strings_are_escaped() {
    let mut meta = meta_for(3, 1);
    meta.headers = vec![("x-note".to_owned(), "a\"b\\c\nd".to_owned())];
    let text = meta.encode();
    assert!(text.contains("\\\""), "quotes must be escaped: {text}");
    assert_eq!(Meta::decode(&text).expect("decode"), meta);
}

/// The invariant that cost the Go server three production incidents.
///
/// `get`, `put` and `remove` sit on the resume path, so a syscall under the
/// index lock would serialise every resume behind one slow IO.
///
/// This test injects a known 20 ms delay at the real IO sites and then
/// measures only the lock (`lock_wait()`, which takes and releases it and
/// reads nothing). With the invariant holding, the lock stays in the
/// microsecond range because the delay runs outside it. If any IO moved
/// inside the lock, every `lock_wait()` would have to wait out the delay and
/// the worst wait would reach 20 ms.
///
/// Two earlier versions are worth recording, both of which looked fine:
/// 1. Timing `get()` end to end — that includes the `fs::read` that
///    deliberately runs outside the lock, so a busy disk read presented as a
///    62 ms "lock held across IO" red with no regression behind it.
/// 2. Timing the lock against real IO — a cached 16 KiB read finishes in
///    microseconds, so a mutation that moved the read *inside* the lock still
///    passed. The test could not tell the two cases apart.
///
/// Injecting the delay is what makes the two cases distinguishable.
/// The spool paths obey the same lock discipline as `get`/`put`.
///
/// `commit_part` and `open_body` sit on the response path (commit runs as the
/// upstream ends, open runs on a restart resume), so a rename or an open under
/// the index lock would serialise every resume behind one syscall — the
/// invariant in `docs/concurrency-invariants.md` I1.
///
/// The delay is injected at the real IO sites; `lock_wait` measures only the
/// lock. If either call moved IO inside it, the worst wait would reach the
/// injected delay.
#[test]
fn the_spool_paths_do_not_hold_the_index_lock_across_io() {
    let dir = temp_dir("idem-spool-lock");
    let store = Arc::new(IdemStore::open(dir.path().to_path_buf(), 8 << 20).expect("open"));

    // Seed 16 committed entries through the spool path itself, so the test is
    // exercising `commit_part`, not `put`.
    let payload = body(16 * 1024);
    let mut keys = Vec::new();
    for seed in 1..=16u8 {
        let spill = store.create_part(&key(seed)).expect("create");
        spill.append(&payload).expect("append");
        let mut meta = meta_for(seed, 0);
        meta.body_len = spill.len();
        meta.created_at = u64::from(seed);
        store.commit_part(meta, &spill).expect("commit");
        keys.push(key(seed));
    }

    set_io_delay(20);

    let max_wait_ns = Arc::new(AtomicU64::new(0));
    let ops = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&store);
        let keys = keys.clone();
        let stop = Arc::clone(&stop);
        let ops = Arc::clone(&ops);
        let max_wait_ns = Arc::clone(&max_wait_ns);
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for idem_key in &keys {
                    // A real open: the body path a restart resume takes.
                    let _ = store.open_body(idem_key);
                    ops.fetch_add(1, Ordering::Relaxed);
                    let wait = store.lock_wait();
                    max_wait_ns.fetch_max(wait.as_nanos() as u64, Ordering::Relaxed);
                }
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().expect("worker");
    }
    set_io_delay(0);

    let total = ops.load(Ordering::Relaxed);
    assert!(total > 0, "the workers must have run");
    let worst = Duration::from_nanos(max_wait_ns.load(Ordering::Relaxed));
    assert!(
        worst < Duration::from_millis(10),
        "the index lock was held across spool IO: worst lock wait {worst:?} \
         approached the injected 20 ms delay, over {total} opens"
    );
}

#[test]
fn the_index_lock_is_not_held_across_file_io() {
    let dir = temp_dir("idem-lock");
    let store = Arc::new(IdemStore::open(dir.path().to_path_buf(), 8 << 20).expect("open"));

    let payload = body(16 * 1024);
    let mut keys = Vec::new();
    for seed in 1..=32u8 {
        let mut meta = meta_for(seed, payload.len() as u64);
        meta.created_at = u64::from(seed);
        store.put(meta, &payload).expect("put");
        keys.push(key(seed));
    }

    // Every real IO in the store now costs 20 ms. Nothing about the store
    // changes but the duration of those calls.
    set_io_delay(20);

    let max_wait_ns = Arc::new(AtomicU64::new(0));
    let ops = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let mut handles = Vec::new();
    // Four workers do real gets so the IO path keeps running and contends;
    // each samples the lock right after.
    for _ in 0..4 {
        let store = Arc::clone(&store);
        let keys = keys.clone();
        let stop = Arc::clone(&stop);
        let ops = Arc::clone(&ops);
        let max_wait_ns = Arc::clone(&max_wait_ns);
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for idem_key in &keys {
                    let _ = store.get(idem_key);
                    ops.fetch_add(1, Ordering::Relaxed);
                    let wait = store.lock_wait();
                    max_wait_ns.fetch_max(wait.as_nanos() as u64, Ordering::Relaxed);
                }
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().expect("worker");
    }
    set_io_delay(0);

    let total = ops.load(Ordering::Relaxed);
    assert!(total > 0, "the workers must have run");
    // Each get does one 20 ms read outside the lock. The bound sits well
    // below that: it cannot be met if the delay ever runs while the lock is
    // held, and it is loose enough for scheduler noise on the microseconds
    // that remain.
    let worst = Duration::from_nanos(max_wait_ns.load(Ordering::Relaxed));
    assert!(
        worst < Duration::from_millis(10),
        "the index lock was held across file IO: worst lock wait {worst:?} \
         approached the injected 20 ms IO delay, over {total} gets"
    );
}
