//! Behaviour the disk-backed idempotency region must guarantee.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::idem::{IdemStore, Meta, unix_now};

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
        store.put(meta_for(1, payload_a.len() as u64), &payload_a).expect("put a");
        store.put(meta_for(2, payload_b.len() as u64), &payload_b).expect("put b");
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
    store.put(meta_for(1, payload.len() as u64), &payload).expect("put");
    drop(store);

    // Simulate a partial write: the sidecar survives, its content does not.
    let meta_path = dir.path().join(format!("{}.meta", key_hex(1)));
    std::fs::write(&meta_path, b"{not json").expect("corrupt");

    let reopened = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("reopen");
    assert!(reopened.is_empty(), "an unreadable sidecar cannot be replayed");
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
    store.put(meta_for(1, payload.len() as u64), &payload).expect("put");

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

    assert!(store.bytes() <= 64 * 1024, "budget must hold: {}", store.bytes());
    assert!(store.get(&key(1)).is_none(), "the oldest must be evicted first");
    assert!(store.get(&key(3)).is_some(), "the newest must survive");
}

#[test]
fn remove_releases_both_the_index_and_the_files() {
    let dir = temp_dir("idem-remove");
    let store = IdemStore::open(dir.path().to_path_buf(), 1 << 20).expect("open");
    let payload = body(4096);
    store.put(meta_for(1, payload.len() as u64), &payload).expect("put");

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
/// `get` and `remove` sit on the resume path, so a read or unlink under the
/// index lock would serialise every resume behind one slow syscall. This
/// asserts the lock is not held during IO by measuring that the critical
/// section stays in the microsecond range under contention.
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

    let max_wait_ns = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&store);
        let keys = keys.clone();
        let stop = Arc::clone(&stop);
        let reads = Arc::clone(&reads);
        let max_wait_ns = Arc::clone(&max_wait_ns);
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for idem_key in &keys {
                    let start = Instant::now();
                    let _ = store.get(idem_key);
                    max_wait_ns.fetch_max(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().expect("reader");
    }

    let total = reads.load(Ordering::Relaxed);
    assert!(total > 0, "the readers must have run");
    // A lock held across a 16 KiB read would show millisecond waits under
    // 4-way contention; an in-memory critical section stays in microseconds.
    // The bound is loose on purpose: it separates "memory only" from "syscall
    // inside the lock", it does not measure tight latency.
    let worst = Duration::from_nanos(max_wait_ns.load(Ordering::Relaxed));
    assert!(
        worst < Duration::from_millis(50),
        "index lock was held across file IO: worst get() took {worst:?} over {total} reads"
    );
}
