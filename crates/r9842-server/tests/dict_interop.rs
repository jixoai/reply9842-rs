//! Cross-implementation dictionary compatibility.
//!
//! The Go server (`internal/store/store.go`) and this crate use the same
//! on-disk convention for a dictionary body: the raw plaintext, named
//! `<lowercase hex(BLAKE3-256(body))>.bin`, in a flat directory, indexed from
//! the filename plus `stat` alone. Neither side writes a body header, so a file
//! written by one implementation is readable by the other.
//!
//! The one asymmetry is the `format` marker. `Dictionary::open` keys a
//! *directory* (not a file) and wipes every `<64 hex>.bin` it finds when the
//! marker is missing or unrecognised, so a directory prepared only by the Go
//! server is reset on first Rust open. The tests below pin both halves: a
//! foreign body survives a reopen when the marker is present, and does not
//! survive when it is absent.

use std::fs;

use r9842_codec::BaseId;
use r9842_server::dictionary::{Dictionary, MIN_DICT_BODY};

const BUDGET: u64 = 1 << 20;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A body shaped like a Go `dicts/*.bin`: raw plaintext, BLAKE3-256 hex stem.
fn foreign_body() -> Vec<u8> {
    (0..MIN_DICT_BODY * 2)
        .map(|index| (index * 7 % 251) as u8)
        .collect()
}

/// A `.bin` this process did not write is indexed and resolves as a base.
#[test]
fn a_foreign_body_file_is_indexed_when_the_directory_carries_the_marker() {
    let dir = tempfile::tempdir().expect("temp dir");
    // The first open creates `format` and an empty index. Any dictionary
    // directory a Rust server has already served from is in this state.
    drop(Dictionary::open(dir.path().to_path_buf(), BUDGET).expect("open"));
    assert!(
        dir.path().join("format").exists(),
        "the first open must have written the format marker"
    );

    let payload = foreign_body();
    let id = BaseId::hash(&payload);
    let path = dir.path().join(format!("{}.bin", hex(id.as_bytes())));
    fs::write(&path, &payload).expect("write foreign body");

    let store = Dictionary::open(dir.path().to_path_buf(), BUDGET).expect("reopen");

    assert_eq!(store.len(), 1, "the foreign body must be indexed");
    assert_eq!(
        store.get(&id).as_deref(),
        Some(payload.as_slice()),
        "the foreign body must resolve byte for byte"
    );
}

/// Without the marker the directory is treated as foreign and reset, so the
/// same file is deleted rather than indexed. This is why copying a Go
/// dictionary into a *fresh* directory loses it, and why the copy has to land
/// in a directory that already has a `format` file.
#[test]
fn a_markerless_directory_discards_the_foreign_body() {
    let dir = tempfile::tempdir().expect("temp dir");
    let payload = foreign_body();
    let id = BaseId::hash(&payload);
    let path = dir.path().join(format!("{}.bin", hex(id.as_bytes())));
    fs::write(&path, &payload).expect("write foreign body");

    let store = Dictionary::open(dir.path().to_path_buf(), BUDGET).expect("open");

    assert!(store.is_empty(), "a markerless directory starts empty");
    assert!(
        !path.exists(),
        "the unrecognised body must be removed, not indexed"
    );
}
