//! A retained response must not occupy RAM in proportion to its body.
//!
//! The hole this closes: `Store` evicted map entries, but the pump held an
//! `Arc` to the buffer and kept appending, so a retained body lived entirely
//! in `BufferState::chunks` for the whole `RESUME` TTL — outside the store
//! budget. Measured on the pre-change build: a **32 MiB retained body with a
//! stalled client cost +33.8 MB of RSS**, independent of the 8 MiB budget.
//!
//! Now a retained body is spooled to the disk region as the pump produces it
//! and read back with `pread`; `chunks` stays empty and the resident cost is
//! the index.
//!
//! # Why the gate is live bytes, and why tests here are serialised
//!
//! The gate is on **live allocated bytes** for the reason `stream_memory.rs`
//! gives: RSS is page-granular and never shrinks promptly, so a correct build
//! and a regressed build can report the same number after the allocator has
//! retained the pages.
//!
//! The allocator counter, however, is process-wide, and `cargo test` runs test
//! functions concurrently in one process. Without serialisation a sibling
//! test's allocations land in this test's peak — measured, the same 32 MiB case
//! reported 18 MB polluted and 1.3 MB isolated. Hence [`serial`], and hence
//! `reset_peak` at the start of each test rather than "peak minus current
//! live", which would silently report zero for a body that is still resident
//! (the exact shape of the regression under test).

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use r9842_server::{IdemStore, ServerOptions};
use r9842_wire::{Feature, FrameType, RequestFlags, ResumeFlags};

use common::{Client, constant, pattern, start_fixture_full};

/// Pass-through allocator tracking live bytes and the window peak.
struct TrackingAlloc;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Live bytes at the moment of the reset; every peak is relative to it.
static BASELINE: AtomicUsize = AtomicUsize::new(0);

/// Serialises the tests in this file; see the module docs.
///
/// A `tokio::sync::Mutex`, not `std::sync::Mutex`: the guard has to be held
/// for the *whole* test body (the allocator counter it protects is
/// process-wide), and that body is full of awaits. A `std` guard held across
/// an await is exactly what `clippy::await_holding_lock` forbids — and here
/// the forbid is right, because the test would otherwise be showing a pattern
/// the server must never use. An async mutex is the honest representation:
/// waiting for it yields, and holding it across an await is its contract.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    SERIAL.lock().await
}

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
                let delta = new_size - layout.size();
                let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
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
    let baseline = LIVE.load(Ordering::Relaxed);
    BASELINE.store(baseline, Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
}

/// Peak live bytes **above the reset baseline**.
///
/// Deliberately not "peak minus current live": that formula silently returns
/// zero when the allocation under test is *still alive* at measurement time,
/// which is exactly the shape of the regression this file exists to catch.
fn peak_since_reset() -> usize {
    PEAK.load(Ordering::Relaxed)
        .saturating_sub(BASELINE.load(Ordering::Relaxed))
}

fn idem_in(dir: &std::path::Path) -> Arc<IdemStore> {
    Arc::new(IdemStore::open(dir.to_path_buf(), 256 << 20).expect("idem"))
}

/// The hole: a 32 MiB retained body whose client stops reading.
///
/// The upstream finishes the body while the client consumes nothing, so the
/// pump runs to the end with no downstream progress — the exact case that used
/// to accumulate the whole body. The bound is a quarter of the body: the
/// index, one frame and the pump's transient allocations are far below it,
/// while a build that keeps the body exceeds it.
///
/// The client stops reading **after the head** so the test does not accumulate
/// the body itself. Frames the server already wrote sit in the kernel socket
/// buffer, not this process's heap.
#[tokio::test]
async fn a_retained_response_with_a_stalled_client_does_not_hold_its_body() {
    let _serial = serial().await;
    const BODY: usize = 32 * 1024 * 1024;
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());

    let fixture = start_fixture_full(
        constant(200, pattern(BODY)),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;

    reset_peak();
    client
        .send_request(
            1,
            [0x81; 32],
            "/v1/large",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    // Read the head only, then stop. The pump now has no consumer.
    client.read_head().await;

    // Wait for the commit while consuming nothing.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while idem.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let peak = peak_since_reset();

    assert!(
        !idem.is_empty(),
        "the response must have been committed to the disk region"
    );
    assert!(
        peak < BODY / 4,
        "a {BODY}-byte retained response with a stalled client peaked at {peak} \
         bytes of live allocation; a retained body must be spooled to disk, not \
         accumulated in RAM (the bound is a quarter of the body because the \
         index plus one frame is far below it)"
    );
    drop(client);
    fixture.shutdown().await;
}

/// A retained body over the *old* 8 MiB budget must still be resumable.
///
/// This is the requirement the previous agent's rejected fix would have
/// broken: capping one retained response at `budget / max_conns` (256 KiB)
/// would have denied `RESUME` to everything larger. The budget is disk now, so
/// a 16 MiB body fits and resumes.
///
/// The offset is **non-zero and large**: a resume from 0 works even when the
/// chunk index has been lost, because walking an empty list yields offset 0 by
/// accident. Only a non-zero offset proves the cursor really is a byte offset.
#[tokio::test]
async fn a_retained_response_over_the_old_ram_budget_is_still_resumable() {
    let _serial = serial().await;
    const BODY: usize = 16 * 1024 * 1024;
    const FROM: u64 = 8 * 1024 * 1024;
    // Deliberately far above the old 8 MiB RAM reservation.
    const _: () = assert!(BODY as u64 > r9842_server::MEMORY_RETENTION_BYTES);

    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());
    let expected = pattern(BODY);
    let fixture = start_fixture_full(
        constant(200, expected.clone()),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x82; 32],
            "/v1/large",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    let (_, written) = client.read_to_end().await;
    assert_eq!(written as usize, BODY, "the whole body must arrive");
    drop(client);

    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    resumed
        .send_resume(2, [0x82; 32], FROM, ResumeFlags::NONE)
        .await;
    let frame = resumed.read_frame().await.expect("a frame must arrive");
    assert_eq!(
        frame.frame_type,
        FrameType::ResumeInfo,
        "a body over the old RAM budget must still be resumable"
    );
    let (chunks, _) = resumed.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(
        assembled.len(),
        BODY - FROM as usize,
        "the resume must start at the requested offset, not at zero"
    );
    assert_eq!(
        &assembled[..],
        &expected[FROM as usize..],
        "the resumed tail must be byte-identical from offset {FROM}"
    );
    fixture.shutdown().await;
}

/// Ten large retained bodies must end up on disk, not in RAM.
///
/// What this asserts is `idem.bytes()`: the region accounts the **whole** body
/// of every committed response, and its budget is a disk budget whose index
/// holds only `(status, headers, len, paths)`. A full-body account with a
/// small resident set can therefore only mean the bytes are on disk.
///
/// The RAM ceiling is deliberately loose because this harness runs **inside
/// the test process**: the upstream, the client transport and hyper's buffers
/// all allocate here too, and a tight bound would measure them. The precise
/// per-entry index cost is a unit test —
/// `buffer::tests::an_index_of_many_retained_bodies_is_kilobytes_not_megabytes`
/// — where no fixture noise exists.
#[tokio::test]
async fn ten_large_retained_bodies_live_on_disk() {
    let _serial = serial().await;
    const ENTRY: usize = 4 * 1024 * 1024;
    const COUNT: usize = 10;
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());

    let fixture = start_fixture_full(
        constant(200, pattern(ENTRY)),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;

    reset_peak();
    for index in 0..COUNT {
        let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
        // A zero idem key is refused by the wire codec, so every key carries a
        // non-zero marker byte.
        let mut key = [0x83u8; 32];
        key[0] = index as u8;
        client
            .send_request(
                index as u64 + 1,
                key,
                "/v1/k",
                Bytes::from_static(b"go"),
                RequestFlags::RESUME_ENABLED,
            )
            .await;
        client.read_head().await;
        // Wait for the commit, consuming no body bytes: a retained response
        // does not backpressure its pump, so the body completes regardless.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while idem.len() <= index && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(client);
    }
    let peak = peak_since_reset();

    assert_eq!(
        idem.len(),
        COUNT,
        "every response must be committed to the region"
    );
    assert_eq!(
        idem.bytes(),
        (COUNT * ENTRY) as u64,
        "the region must account every body in full, which is what proves the \
         bytes are on disk"
    );
    assert!(
        peak < ENTRY,
        "{COUNT} retained {ENTRY}-byte bodies peaked at {peak} bytes above the \
         baseline; more than one body's worth means bodies are resident (the \
         accumulated shape would be {} bytes)",
        COUNT * ENTRY
    );
    fixture.shutdown().await;
}

/// Without a disk region, retention must still work — in memory.
///
/// This is the fallback the change promises, and both halves need proving: the
/// response must still be resumable (behaviour unchanged for a deployment that
/// never configured `-idem-dir`), and the RAM cap must be the clamped memory
/// ceiling rather than the disk budget.
#[tokio::test]
async fn without_a_region_a_retained_response_is_resumable_from_memory() {
    let _serial = serial().await;
    const BODY: usize = 2 * 1024 * 1024;
    let expected = pattern(BODY);
    let fixture = start_fixture_full(
        constant(200, expected.clone()),
        ServerOptions::default(),
        None,
        None,
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x84; 32],
            "/v1/mem",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    let (_, written) = client.read_to_end().await;
    assert_eq!(written as usize, BODY);
    drop(client);

    let from = 900_000u64;
    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    resumed
        .send_resume(2, [0x84; 32], from, ResumeFlags::NONE)
        .await;
    let frame = resumed.read_frame().await.expect("a frame must arrive");
    assert_eq!(
        frame.frame_type,
        FrameType::ResumeInfo,
        "memory retention must still resume without a disk region"
    );
    let (chunks, _) = resumed.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(&assembled[..], &expected[from as usize..]);
}

/// A memory-only retained body under the budget must still be resumable.
///
/// The tenant of the accounting fix: retention without a region keeps working.
/// A 32 KiB body against a 64 KiB ceiling is admitted, so `RESUME` must replay
/// it. This is the half that a "just stop retaining when there is no region"
/// change would break.
#[tokio::test]
async fn a_memory_retained_body_within_the_budget_is_resumable() -> Result<(), String> {
    let _serial = serial().await;
    const BUDGET: u64 = 64 * 1024;
    const BODY: usize = 32 * 1024;
    let expected = pattern(BODY);
    let options = ServerOptions {
        resume_budget_bytes: BUDGET,
        ..ServerOptions::default()
    };
    // No idem region: memory-only retention.
    let fixture = start_fixture_full(constant(200, expected.clone()), options, None, None).await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x87; 32],
            "/v1/charged",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    let (_, written) = client.read_to_end().await;
    assert_eq!(written as usize, BODY);
    drop(client);

    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    resumed
        .send_resume(2, [0x87; 32], 4096, ResumeFlags::NONE)
        .await;
    assert_eq!(
        resumed
            .read_frame()
            .await
            .expect("a frame must arrive")
            .frame_type,
        FrameType::ResumeInfo,
        "a memory-retained body inside the budget must stay resumable"
    );
    let (chunks, _) = resumed.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(
        &assembled[..],
        &expected[4096..],
        "the tail must be byte-identical"
    );
    fixture.shutdown().await;
    Ok(())
}

/// A memory-only retained body over the budget must be evicted, not replayed.
///
/// This is the end-to-end statement of the bug: the budget is 4 KiB, the body
/// is 64 KiB, and the ceiling is supposed to FIFO-evict. It never did, because
/// the memory-only path never charged a byte to `used_bytes` — the entry cost
/// nothing at insert time (the pump had not run) and nothing afterwards (nobody
/// called `Store::grow`). The eviction never triggered, so a client could
/// resume a body the budget said could not exist.
///
/// Both outcomes are integer decisions, not measurements: with accounting the
/// entry is gone and the key answers `DELTA_MISS`; without it the entry is
/// still live and the key answers `RESUME_INFO`.
#[tokio::test]
async fn a_memory_retained_body_over_the_budget_answers_delta_miss() -> Result<(), String> {
    let _serial = serial().await;
    const BUDGET: u64 = 4 * 1024;
    const BODY: usize = 64 * 1024;
    let options = ServerOptions {
        resume_budget_bytes: BUDGET,
        ..ServerOptions::default()
    };
    let fixture = start_fixture_full(constant(200, pattern(BODY)), options, None, None).await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x88; 32],
            "/v1/evicted",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    // The response must still complete: eviction costs resumability, never
    // delivery. A demoted buffer releases sent chunks, so the body still
    // arrives in full.
    let (_, written) = client.read_to_end().await;
    assert_eq!(
        written as usize, BODY,
        "the body must still reach the client"
    );
    drop(client);

    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    resumed
        .send_resume(2, [0x88; 32], 1024, ResumeFlags::NONE)
        .await;
    assert_eq!(
        resumed
            .read_frame()
            .await
            .expect("a frame must arrive")
            .frame_type,
        FrameType::DeltaMiss,
        "a body that outgrew the budget cannot still be retained: answering \
         RESUME_INFO here means the store was never charged for the appended \
         bytes, so the ceiling evicted nothing"
    );
    fixture.shutdown().await;
    Ok(())
}

/// An expired memory-only entry must be reclaimed **without any traffic**.
///
/// `insert` runs `drop_expired`, so a busy server reclaims on its own. An idle
/// one never inserts, so before the sweep a completed memory-only body stayed
/// resident for the rest of the process's life — the second half of the 64 MB
/// hole. The sweep runs every `ttl / 4` (clamped to ≥1 s), so a 1 s TTL must
/// answer `DELTA_MISS` within a few seconds of silence.
///
/// The wait is polled up to a deadline rather than slept exactly, so a slow CI
/// host reports the same outcome; the assertion itself is the integer
/// `frame_type == DELTA_MISS`, not a timer.
#[tokio::test]
async fn an_expired_memory_only_entry_is_reclaimed_without_traffic() -> Result<(), String> {
    let _serial = serial().await;
    const BODY: usize = 4096;
    let options = ServerOptions {
        resume_ttl: Duration::from_secs(1),
        ..ServerOptions::default()
    };
    let fixture = start_fixture_full(constant(200, pattern(BODY)), options, None, None).await;

    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x89; 32],
            "/v1/expires",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    let (_, written) = client.read_to_end().await;
    assert_eq!(written as usize, BODY);
    drop(client);

    // Silence: nothing is sent to the server while the entry expires.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let mut resumed = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    resumed
        .send_resume(2, [0x89; 32], 0, ResumeFlags::NONE)
        .await;
    assert_eq!(
        resumed
            .read_frame()
            .await
            .expect("a frame must arrive")
            .frame_type,
        FrameType::DeltaMiss,
        "an entry past its TTL must be gone after a period of silence; \
         answering RESUME_INFO means nothing reclaims expiry while idle"
    );
    fixture.shutdown().await;
    Ok(())
}

/// Resuming from disk must not be pathologically slower than from RAM.
///
/// Reported, not graded tightly: this is a local page-cached file, so the
/// difference is microseconds per chunk, and a wall-clock bound on a shared CI
/// host would be noise. The printed figure is what the change report quotes;
/// the assertion only catches a pathological regression — a per-chunk re-read
/// of the whole body, or a full-body copy on the resume path.
#[tokio::test]
async fn a_disk_resume_is_not_pathologically_slower_than_a_memory_resume() {
    let _serial = serial().await;
    const BODY: usize = 8 * 1024 * 1024;
    const FROM: u64 = 1024;
    let expected = pattern(BODY);

    // Disk-backed resume.
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());
    let disk = start_fixture_full(
        constant(200, expected.clone()),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut seed = Client::connect(disk.addr, &disk.cert, Feature::RESUME).await;
    seed.send_request(
        1,
        [0x85; 32],
        "/v1/lat",
        Bytes::from_static(b"go"),
        RequestFlags::RESUME_ENABLED,
    )
    .await;
    seed.read_head().await;
    seed.read_to_end().await;
    drop(seed);

    let mut resumed = Client::connect(disk.addr, &disk.cert, Feature::RESUME).await;
    let started = std::time::Instant::now();
    resumed
        .send_resume(2, [0x85; 32], FROM, ResumeFlags::NONE)
        .await;
    assert_eq!(
        resumed.read_frame().await.expect("frame").frame_type,
        FrameType::ResumeInfo
    );
    let (chunks, _) = resumed.read_to_end().await;
    let disk_elapsed = started.elapsed();
    assert_eq!(
        chunks.iter().map(Bytes::len).sum::<usize>(),
        BODY - FROM as usize
    );
    disk.shutdown().await;

    // Memory-backed resume: same body, no region.
    let memory = start_fixture_full(
        constant(200, expected.clone()),
        ServerOptions::default(),
        None,
        None,
    )
    .await;
    let mut seed = Client::connect(memory.addr, &memory.cert, Feature::RESUME).await;
    seed.send_request(
        3,
        [0x86; 32],
        "/v1/lat",
        Bytes::from_static(b"go"),
        RequestFlags::RESUME_ENABLED,
    )
    .await;
    seed.read_head().await;
    seed.read_to_end().await;
    drop(seed);

    let mut resumed = Client::connect(memory.addr, &memory.cert, Feature::RESUME).await;
    let started = std::time::Instant::now();
    resumed
        .send_resume(4, [0x86; 32], FROM, ResumeFlags::NONE)
        .await;
    assert_eq!(
        resumed.read_frame().await.expect("frame").frame_type,
        FrameType::ResumeInfo
    );
    let (chunks, _) = resumed.read_to_end().await;
    let ram_elapsed = started.elapsed();
    assert_eq!(
        chunks.iter().map(Bytes::len).sum::<usize>(),
        BODY - FROM as usize
    );
    memory.shutdown().await;

    eprintln!("RESUME_LATENCY ram={ram_elapsed:?} disk={disk_elapsed:?}");
    // Generous on purpose: this catches a whole-body copy, not disk speed.
    assert!(
        disk_elapsed < ram_elapsed * 10 + Duration::from_millis(250),
        "a disk resume took {disk_elapsed:?} against {ram_elapsed:?} from RAM; \
         that suggests the body is being copied, not streamed"
    );
}
