//! Opening a populated dictionary must not read its bodies.
//!
//! The idle footprint of the server is part of its contract: the Owner's target
//! is 64 MB of process memory, and a dictionary is **on-disk** content whose
//! only in-memory part is an index. `Dictionary::open` used to `fs::read` every
//! body just to learn a length that `metadata()` had already returned, so
//! starting with a 256 MB dictionary read 256 MB into RAM before serving a
//! single request.
//!
//! The assertion is on **live allocated bytes**, not RSS:
//!
//! * RSS is page-granular and never shrinks promptly, so a correct build and a
//!   regressed build can both report the same number after the allocator has
//!   retained the pages;
//! * a live counter (`alloc - dealloc`) falls back to zero as soon as the read
//!   buffer is dropped, so a build that read the bodies still shows the spike
//!   during the window and a build that did not never allocates it at all.
//!
//! Measuring the *peak within the window* would need allocator hooks; measuring
//! the cumulative allocation across a window with no other work is enough,
//! because nothing else in this test allocates megabytes.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use r9842_server::{Dictionary, MIN_DICT_BODY};

/// A pass-through allocator that tracks live bytes and the window maximum.
struct TrackingAlloc;

/// Live bytes handed out and not yet freed.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Highest `LIVE` seen since the last [`reset_peak`].
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            if new_size >= layout.size() {
                let live = LIVE
                    .fetch_add(new_size - layout.size(), Ordering::Relaxed)
                    + (new_size - layout.size());
                PEAK.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new
    }
}

#[global_allocator]
static ALLOC: TrackingAlloc = TrackingAlloc;

fn reset_peak() {
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}

fn peak_since_reset() -> usize {
    PEAK.load(Ordering::Relaxed) - LIVE.load(Ordering::Relaxed)
}

/// Writes `count` dictionary bodies of `size` bytes each into `dir`.
///
/// The bodies are written directly rather than through `Dictionary::insert`
/// so the setup allocation is not attributed to the open window under test. The
/// format marker must be present, otherwise `open` treats the directory as
/// foreign and wipes the bodies it finds.
fn seed(dir: &std::path::Path, count: usize, size: usize) {
    std::fs::write(dir.join("format"), b"r9842-server-dict/1").expect("marker");
    for index in 0..count {
        let mut name = String::with_capacity(68);
        // 64 hex characters, derived from the index so every name is distinct.
        name.push_str(&format!("{:064x}", index as u128));
        name.push_str(".bin");
        std::fs::write(dir.join(name), vec![0u8; size]).expect("seed body");
    }
}

/// Opening a dictionary of many MiB must not allocate anything proportional to
/// the bodies.
///
/// The bound is deliberately loose in absolute terms and tight relative to the
/// corpus: 64 MiB of bodies must be indexed with well under 1/8 of that in
/// allocations, which only holds if the bodies are never read.
#[test]
fn opening_a_populated_dictionary_does_not_allocate_the_bodies() {
    const BODIES: usize = 8;
    const SIZE: usize = 8 * 1024 * 1024;
    // A dictionary only retains bodies at or above this size, so a fixture
    // below it would index nothing and make the test vacuous.
    const _: () = assert!(MIN_DICT_BODY <= SIZE);
    let dir = tempfile::tempdir().expect("dict dir");
    seed(dir.path(), BODIES, SIZE);

    reset_peak();
    let store = Dictionary::open(dir.path().to_path_buf(), 128 << 20).expect("open");
    let allocated = peak_since_reset();

    assert_eq!(store.len(), BODIES, "every body must still be indexed");
    // 8 bodies of 8 MiB = 64 MiB on disk. Reading them would show up as ~8 MiB
    // of live allocation at any instant (one `fs::read` buffer at a time); the
    // index alone is a few hundred bytes per entry.
    assert!(
        allocated < 1024 * 1024,
        "opening {BODIES}×{SIZE}-byte bodies allocated {allocated} bytes; the \
         index must be built from metadata, not from reading the bodies"
    );
}

/// The bodies must still be readable after being indexed from metadata alone.
///
/// Without this the previous test could be satisfied by an index that records
/// names but cannot resolve them.
#[test]
fn an_index_built_from_metadata_still_resolves_bodies() {
    const BODIES: usize = 4;
    const SIZE: usize = MIN_DICT_BODY * 4;
    let dir = tempfile::tempdir().expect("dict dir");

    // Insert through the real path so the ids are the ones the store can
    // resolve, then reopen and read them back.
    let ids = {
        let store = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("open");
        (0..BODIES)
            .map(|index| store.insert(&vec![index as u8; SIZE]))
            .collect::<Vec<_>>()
    };

    let reopened = Dictionary::open(dir.path().to_path_buf(), 1 << 20).expect("reopen");
    reset_peak();
    for (index, id) in ids.iter().enumerate() {
        let body = reopened.get(id).expect("an indexed body must resolve");
        assert_eq!(body.len(), SIZE);
        assert!(
            body.iter().all(|byte| *byte == index as u8),
            "body {index} must come back byte-identical"
        );
    }
}
