//! Behavioural tests for [`DiskHistory`].

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use r9842_codec::BaseId;
use r9842_history::DiskHistory;
use tempfile::TempDir;

const CHUNK: usize = 1024;
const BLOCK: usize = 4096;
const MARKER: &[u8] = b"r9842-history/1";

/// Builds a body from 1 KiB chunk fill bytes.
///
/// Every chunk is a constant run, so a 4 KiB window fingerprint is the tuple
/// of four adjacent fill bytes. Distinct tuples make matches exact and
/// independent of the hash function.
fn body(fills: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(fills.len() * CHUNK);
    for &fill in fills {
        out.extend(std::iter::repeat_n(fill, CHUNK));
    }
    out
}

fn hex_name(id: &BaseId) -> String {
    format!("{}.bin", hex::encode(id.as_bytes()))
}

fn body_path(dir: &Path, id: &BaseId) -> PathBuf {
    dir.join(hex_name(id))
}

fn bin_files(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().ends_with(".bin") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    paths
}

fn open(dir: &Path, budget: u64) -> DiskHistory {
    DiskHistory::open(dir.to_path_buf(), budget).unwrap()
}

fn set_mtime(path: &Path, when: SystemTime) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap_or_else(|error| panic!("open {} for set_times: {error}", path.display()));
    file.set_times(fs::FileTimes::new().set_modified(when))
        .unwrap_or_else(|error| panic!("set_mtime {}: {error}", path.display()));
}

fn base_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

#[test]
fn round_trip_remember_then_pick() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let base = body(&[1, 2, 3, 4, 5, 6, 7, 8]);

    let id = store.remember(&base);
    assert_eq!(id, BaseId::hash(&base));
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 8192);
    assert!(body_path(tmp.path(), &id).is_file());

    let picked = store.pick(&base).unwrap();
    assert_eq!(picked.id, id);
    assert_eq!(picked.body, base);
    // The baseline is fully covered; the scan stops once the baseline length
    // is reached, so the count equals the baseline size.
    assert_eq!(picked.reused_bytes, 8192);
}

#[test]
fn pick_returns_none_for_bodies_shorter_than_a_block() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let short = vec![0xAB; BLOCK - 1];
    assert!(store.pick(&short).is_none());
    assert!(store.pick(&[]).is_none());
}

#[test]
fn remember_ignores_bodies_shorter_than_a_block() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let short = vec![0xAB; BLOCK - 1];

    let id = store.remember(&short);
    assert_eq!(id, BaseId::hash(&short));
    assert_eq!(store.len(), 0);
    assert_eq!(store.bytes(), 0);
    assert!(!body_path(tmp.path(), &id).exists());
    assert!(bin_files(tmp.path()).is_empty());

    // Exactly one block is the smallest useful baseline.
    let exact = vec![0xCD; BLOCK];
    let id = store.remember(&exact);
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), BLOCK as u64);
    assert!(body_path(tmp.path(), &id).is_file());
}

#[test]
fn remember_is_idempotent_for_the_same_body() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let base = body(&[1, 2, 3, 4]);

    let first = store.remember(&base);
    let again = store.remember(&base);
    assert_eq!(first, again);
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 4096);
    assert_eq!(bin_files(tmp.path()).len(), 1);
}

#[test]
fn budget_evicts_oldest_bodies_fifo() {
    let tmp = TempDir::new().unwrap();
    let budget = 12 * 1024;
    let store = open(tmp.path(), budget);

    let old = body(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let new = body(&[9, 10, 11, 12, 13, 14, 15, 16]);
    let old_id = store.remember(&old);
    let new_id = store.remember(&new);

    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 8192);
    assert_eq!(store.pick(&new).unwrap().id, new_id);
    assert!(store.pick(&old).is_none());
    assert!(!body_path(tmp.path(), &old_id).exists());
    assert!(body_path(tmp.path(), &new_id).is_file());

    // The newest body wins again once a third one arrives.
    let newest = body(&[21, 22, 23, 24, 25, 26, 27, 28]);
    let newest_id = store.remember(&newest);
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 8192);
    assert!(!body_path(tmp.path(), &new_id).exists());
    assert!(body_path(tmp.path(), &newest_id).is_file());
}

#[test]
fn body_larger_than_the_whole_budget_is_not_retained() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), BLOCK as u64);
    let too_big = body(&[1, 2, 3, 4, 5, 6, 7, 8]);

    let id = store.remember(&too_big);
    assert_eq!(id, BaseId::hash(&too_big));
    assert_eq!(store.len(), 0);
    assert_eq!(store.bytes(), 0);
    // Not even written: admitting it would evict every existing body for a
    // candidate that could not be retained.
    assert!(!body_path(tmp.path(), &id).exists());
    assert!(bin_files(tmp.path()).is_empty());
}

#[test]
fn pick_prefers_the_newest_qualifying_candidate() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let shared = body(&[1, 2, 3, 4, 9, 10, 11, 12]);

    let older = store.remember(&shared);
    // Two more bodies whose first block matches this probe; the newest one
    // is the answer even though all three qualify.
    let other = body(&[1, 2, 3, 4, 201, 202, 203, 204]);
    let _ = store.remember(&other);
    let newest = body(&[1, 2, 3, 4, 211, 212, 213, 214]);
    let newest_id = store.remember(&newest);
    assert_ne!(newest_id, older);

    let picked = store.pick(&newest).unwrap();
    assert_eq!(picked.id, newest_id);
    assert_eq!(picked.body, newest);
    assert_eq!(picked.reused_bytes, 2 * BLOCK);

    // Once the newest is forgotten, the older one wins.
    assert!(store.forget(&newest_id));
    let picked = store.pick(&newest).unwrap();
    assert_ne!(picked.id, newest_id);
    assert_eq!(picked.body, other);
}

#[test]
fn history_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DiskHistory>();
}

#[test]
fn forget_drops_index_entry_and_file() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let base = body(&[1, 2, 3, 4]);
    let id = store.remember(&base);

    assert!(store.forget(&id));
    assert_eq!(store.len(), 0);
    assert_eq!(store.bytes(), 0);
    assert!(!body_path(tmp.path(), &id).exists());
    assert!(!store.forget(&id));
    assert!(!store.forget(&BaseId::ZERO));
    assert!(!store.forget(&BaseId::hash(b"never stored")));
}

#[test]
fn reopen_rebuilds_index_from_names_and_sizes() {
    let tmp = TempDir::new().unwrap();
    let base = body(&[1, 2, 3, 4, 5, 6, 7, 8]);

    let id = {
        let store = open(tmp.path(), 1 << 20);
        let id = store.remember(&base);
        assert_eq!(store.len(), 1);
        id
    };

    let store = open(tmp.path(), 1 << 20);
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 8192);
    let picked = store.pick(&base).unwrap();
    assert_eq!(picked.id, id);
    assert_eq!(picked.body, base);
}

#[test]
fn reopen_keeps_newest_prefix_that_fits_the_budget() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("format"), MARKER).unwrap();

    let oldest = body(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let middle = body(&[11, 12, 13, 14, 15, 16, 17, 18]);
    let newest = body(&[21, 22, 23, 24, 25, 26, 27, 28]);
    let oldest_id = BaseId::hash(&oldest);
    let middle_id = BaseId::hash(&middle);
    let newest_id = BaseId::hash(&newest);
    for (offset, chunk) in [&oldest, &middle, &newest].into_iter().enumerate() {
        fs::write(body_path(tmp.path(), &BaseId::hash(chunk)), chunk).unwrap();
        set_mtime(
            &body_path(tmp.path(), &BaseId::hash(chunk)),
            base_time() + Duration::from_secs(offset as u64),
        );
    }

    // Two 8 KiB bodies fit; the oldest third is dropped at startup.
    let store = open(tmp.path(), 2 * 8192);
    assert_eq!(store.len(), 2);
    assert_eq!(store.bytes(), 2 * 8192);
    assert!(!body_path(tmp.path(), &oldest_id).exists());
    assert!(body_path(tmp.path(), &middle_id).is_file());
    assert!(body_path(tmp.path(), &newest_id).is_file());
    assert_eq!(store.pick(&newest).unwrap().id, newest_id);
    assert_eq!(store.pick(&middle).unwrap().id, middle_id);
    assert!(store.pick(&oldest).is_none());
}

#[test]
fn reopen_deletes_short_bodies_and_ignores_them() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("format"), MARKER).unwrap();
    let short = vec![7u8; 100];
    let path = body_path(tmp.path(), &BaseId::hash(&short));
    fs::write(&path, &short).unwrap();

    let store = open(tmp.path(), 1 << 20);
    assert_eq!(store.len(), 0);
    assert_eq!(store.bytes(), 0);
    assert!(!path.exists());
}

#[test]
fn pick_skips_candidate_whose_file_length_changed() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);

    // `old` and `new` share the first block, so the probe below qualifies for
    // both: ratio 1.0 for `new`, exactly 0.5 for `old`.
    let old = body(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let new = body(&[1, 2, 3, 4, 9, 10, 11, 12]);
    let old_id = store.remember(&old);
    let new_id = store.remember(&new);
    assert_eq!(store.len(), 2);

    let probe = new.clone();
    assert_eq!(store.pick(&probe).unwrap().id, new_id);

    // Truncate the newest body: it must be skipped, not returned.
    fs::write(body_path(tmp.path(), &new_id), [0u8; 100]).unwrap();
    let picked = store.pick(&probe).unwrap();
    assert_eq!(picked.id, old_id);
    assert_eq!(picked.body, old);
    assert_eq!(picked.reused_bytes, 4096);
}

#[test]
fn pick_skips_candidate_whose_file_disappeared() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let old = body(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let new = body(&[1, 2, 3, 4, 9, 10, 11, 12]);
    let old_id = store.remember(&old);
    let new_id = store.remember(&new);

    fs::remove_file(body_path(tmp.path(), &new_id)).unwrap();
    let picked = store.pick(&new).unwrap();
    assert_eq!(picked.id, old_id);
    assert_eq!(picked.body, old);

    // Nothing left to load.
    fs::remove_file(body_path(tmp.path(), &old_id)).unwrap();
    assert!(store.pick(&old).is_none());
}

#[test]
fn reuse_ratio_of_exactly_one_half_is_accepted() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    let base = body(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let id = store.remember(&base);

    // The probe covers only the first of the two baseline blocks.
    let probe = body(&[1, 2, 3, 4, 101, 102, 103, 104]);
    let picked = store.pick(&probe).unwrap();
    assert_eq!(picked.id, id);
    assert_eq!(picked.body, base);
    assert_eq!(picked.reused_bytes, 4096);
}

#[test]
fn reuse_ratio_below_one_half_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let store = open(tmp.path(), 1 << 20);
    // Five baseline blocks: 2 covered blocks are 0.4, just below the threshold.
    let base = body(&[
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
    ]);
    let id = store.remember(&base);

    let probe = body(&[
        1, 2, 3, 4, 5, 6, 7, 8, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212,
    ]);
    assert!(store.pick(&probe).is_none());
    // The candidate is still indexed; only the probe was rejected.
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 5 * BLOCK as u64);

    // Adding the third shared block crosses 0.5 (3/5 = 0.6).
    let probe = body(&[
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 201, 202, 203, 204, 205, 206, 207, 208,
    ]);
    let picked = store.pick(&probe).unwrap();
    assert_eq!(picked.id, id);
    assert_eq!(picked.reused_bytes, 3 * BLOCK);
}

#[test]
fn foreign_files_survive_open_and_are_never_indexed() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("format"), MARKER).unwrap();

    let foreign_files = [
        "notes.txt",
        "README",
        "format.bak",
        ".DS_Store",
        // Uppercase hex is not the naming convention.
        &format!("{}.bin", "AB".repeat(32)),
        // 63 hex digits is not a digest.
        &format!("{}.bin", "a".repeat(63)),
        // A foreign extension after a valid-looking digest.
        &format!("{}.bin.bak", "a".repeat(64)),
    ];
    for name in foreign_files {
        fs::write(tmp.path().join(name), b"user data").unwrap();
    }
    fs::create_dir(tmp.path().join("subdir")).unwrap();
    fs::write(tmp.path().join("subdir/kept.bin"), b"nested").unwrap();

    let store = open(tmp.path(), 1 << 20);
    assert_eq!(store.len(), 0);
    for name in foreign_files {
        assert!(
            tmp.path().join(name).is_file(),
            "foreign file {name} was deleted"
        );
    }
    assert!(tmp.path().join("subdir/kept.bin").is_file());
}

#[test]
fn format_version_mismatch_rebuilds_only_owned_files() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("format"), b"r9842-history/2").unwrap();

    let body = body(&[1, 2, 3, 4]);
    let id = BaseId::hash(&body);
    let own_body = body_path(tmp.path(), &id);
    fs::write(&own_body, &body).unwrap();
    let own_temp = tmp
        .path()
        .join(format!("{}.42.7.tmp", hex::encode(id.as_bytes())));
    fs::write(&own_temp, b"partial").unwrap();
    let foreign = tmp.path().join("keep.txt");
    fs::write(&foreign, b"user data").unwrap();
    fs::create_dir(tmp.path().join("subdir")).unwrap();

    let store = open(tmp.path(), 1 << 20);
    assert_eq!(store.len(), 0);
    assert!(!own_body.exists());
    assert!(!own_temp.exists());
    assert!(foreign.is_file());
    assert!(tmp.path().join("subdir").is_dir());
    let marker = fs::read(tmp.path().join("format")).unwrap();
    assert_eq!(marker, MARKER);
}

#[test]
fn missing_format_marker_wipes_owned_files() {
    let tmp = TempDir::new().unwrap();
    let body = body(&[1, 2, 3, 4]);
    let id = BaseId::hash(&body);
    fs::write(body_path(tmp.path(), &id), &body).unwrap();
    let foreign = tmp.path().join("keep.txt");
    fs::write(&foreign, b"user data").unwrap();

    let store = open(tmp.path(), 1 << 20);
    assert_eq!(store.len(), 0);
    assert!(!body_path(tmp.path(), &id).exists());
    assert!(foreign.is_file());
    assert_eq!(fs::read(tmp.path().join("format")).unwrap(), MARKER);
}

#[test]
fn open_removes_leftover_temp_files() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("format"), MARKER).unwrap();

    let live = body(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let live_id = BaseId::hash(&live);
    fs::write(body_path(tmp.path(), &live_id), &live).unwrap();

    let digest = hex::encode(BaseId::hash(b"crash leftover").as_bytes());
    let with_suffix = tmp.path().join(format!("{digest}.777.123456789.tmp"));
    let bare = tmp.path().join(format!("{digest}.tmp"));
    fs::write(&with_suffix, b"half written").unwrap();
    fs::write(&bare, b"half written").unwrap();

    let store = open(tmp.path(), 1 << 20);
    assert!(!with_suffix.exists());
    assert!(!bare.exists());
    // The complete body is kept and indexed.
    assert_eq!(store.len(), 1);
    assert_eq!(store.bytes(), 8192);
    assert_eq!(store.pick(&live).unwrap().id, live_id);
}

#[test]
fn open_rejects_a_regular_file_path() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("not-a-dir");
    fs::write(&path, b"x").unwrap();
    let error = DiskHistory::open(path.clone(), 1024).unwrap_err();
    assert!(matches!(
        error,
        r9842_history::HistoryError::NotADirectory { .. }
    ));
}

#[test]
fn open_creates_missing_directories() {
    let tmp = TempDir::new().unwrap();
    let nested = tmp.path().join("a/b/c");
    let store = open(&nested, 1 << 20);
    assert_eq!(store.len(), 0);
    assert!(nested.join("format").is_file());
}

#[test]
fn concurrent_remembers_leave_no_temp_files() {
    let tmp = TempDir::new().unwrap();
    // Eight 16 KiB bodies fit comfortably, so none is evicted.
    let store = DiskHistory::open(tmp.path().to_path_buf(), 256 * 1024).unwrap();
    let store = std::sync::Arc::new(store);

    let bodies: Vec<Vec<u8>> = (0..8u8).map(|fill| body(&[fill; 16])).collect();
    let handles: Vec<_> = (0..8)
        .map(|index| {
            let store = std::sync::Arc::clone(&store);
            let body = bodies[index].clone();
            std::thread::spawn(move || {
                // Every thread remembers every body: identical ids race on the
                // same destination name and must not corrupt each other.
                for _ in 0..4 {
                    store.remember(&body);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    for entry in fs::read_dir(tmp.path()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp"),
            "temp file {name} survived the writers"
        );
    }
    assert_eq!(store.len(), bodies.len());
    for body in &bodies {
        let id = BaseId::hash(body);
        assert!(body_path(tmp.path(), &id).is_file());
        let picked = store.pick(body).unwrap();
        assert_eq!(picked.id, id);
        assert_eq!(picked.body, *body);
    }
}
