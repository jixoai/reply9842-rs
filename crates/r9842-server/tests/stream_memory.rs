//! A non-retained response must be streamed, not accumulated.
//!
//! The maintainer's constraint is 64 MB of process memory, and the rule behind it is
//! that immutable content is streamed rather than held. A response without
//! `RESUME_ENABLED` is exactly that case: nothing can ever replay it, so keeping
//! its whole body resident buys nothing.
//!
//! Before this was fixed, a 16 MiB upstream response cost +69 MB of RSS — an
//! amplification of more than four, because the body was accumulated in
//! `BufferState::chunks` and copied again for each `RESPONSE_CHUNK`.
//!
//! The gate is on **live allocated bytes** across the response, not on RSS:
//! RSS is page-granular and a correct build can still show the pages the
//! allocator has not returned. A live counter falls back when the buffer
//! releases, so a build that accumulates the body shows a peak proportional to
//! the body and a build that streams does not.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use r9842_server::ServerOptions;
use r9842_wire::RequestFlags;

use common::{Client, constant, start_fixture};

/// Pass-through allocator tracking live bytes and the window peak.
struct TrackingAlloc;

static LIVE: AtomicUsize = AtomicUsize::new(0);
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
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}

fn peak_since_reset() -> usize {
    PEAK.load(Ordering::Relaxed) - LIVE.load(Ordering::Relaxed)
}

/// A 16 MiB response with `RESUME` off must not allocate 16 MiB of buffer.
///
/// The server may hold one chunk plus the pump's high-water mark, both far
/// below the body size, so the bound is set at a quarter of the body. A build
/// that accumulates would exceed it by roughly the body size.
#[tokio::test]
async fn a_non_retained_response_is_not_accumulated() {
    const BODY: usize = 16 * 1024 * 1024;
    let fixture = start_fixture(
        constant(200, common::pattern(BODY)),
        ServerOptions::default(),
    )
    .await;
    let mut client =
        Client::connect(fixture.addr, &fixture.cert, r9842_wire::Feature::RESUME).await;

    reset_peak();
    client
        .send_request(
            1,
            [0x91; 32],
            "/v1/stream",
            Bytes::from_static(b"go"),
            // Deliberately *without* RESUME_ENABLED: this is the streaming path.
            RequestFlags::NONE,
        )
        .await;
    client.read_head().await;
    let (chunks, written) = client.read_to_end().await;
    let peak = peak_since_reset();

    assert_eq!(written as usize, BODY, "the whole body must arrive");
    assert_eq!(
        chunks.iter().map(Bytes::len).sum::<usize>(),
        BODY,
        "the client must receive every byte"
    );
    assert!(
        peak < BODY / 4,
        "a {BODY}-byte non-retained response peaked at {peak} bytes of live \
         allocation; it must stream, not accumulate (the bound is a quarter of \
         the body because one chunk plus the pump high-water is far below it)"
    );
    fixture.shutdown().await;
}

/// The retained path must still keep the body, because `RESUME` replays it.
///
/// This is the counterpart that stops the streaming fix from being over-applied:
/// a retained response that released its chunks could not be resumed.
///
/// `RESUME` arrives on a **new** connection: a second request on the same
/// connection is `SESSION_BUSY` by design, and the resume flow this server
/// supports is "reconnect, then ask". The first connection is dropped after the
/// response completes, which is what a reconnect looks like to the server.
#[tokio::test]
async fn a_retained_response_still_keeps_its_body() {
    const BODY: usize = 2 * 1024 * 1024;
    let fixture = start_fixture(
        constant(200, common::pattern(BODY)),
        ServerOptions::default(),
    )
    .await;
    let mut client =
        Client::connect(fixture.addr, &fixture.cert, r9842_wire::Feature::RESUME).await;

    client
        .send_request(
            1,
            [0x92; 32],
            "/v1/stream",
            Bytes::from_static(b"go"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    let (_, written) = client.read_to_end().await;
    assert_eq!(written as usize, BODY);
    drop(client);

    // Reconnect and ask for the tail. The body is well inside the default 8 MiB
    // retention budget, so this must hit.
    let mut resumed =
        Client::connect(fixture.addr, &fixture.cert, r9842_wire::Feature::RESUME).await;
    resumed
        .send_resume(2, [0x92; 32], 4096, r9842_wire::ResumeFlags::NONE)
        .await;
    let frame = resumed.read_frame().await.expect("a frame must arrive");
    assert_eq!(
        frame.frame_type,
        r9842_wire::FrameType::ResumeInfo,
        "a retained response must remain resumable"
    );
    let (tail, _) = resumed.read_to_end().await;
    assert_eq!(
        tail.iter().map(Bytes::len).sum::<usize>(),
        BODY - 4096,
        "the resumed tail must be exactly what remains"
    );
    fixture.shutdown().await;
}
