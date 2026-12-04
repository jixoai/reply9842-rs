//! Peak memory for the response ceiling: the inflate must stop at the bound,
//! not at the end of the stream.
//!
//! The assertion is about *allocated bytes*, not about the error type. A client
//! that notices the ceiling only after materialising the whole inflate would
//! still pass a code-only test while the hole is open: a few KiB of compressed
//! bytes that inflate to 128 MiB take the process down before the error can be
//! reported. Building the bomb with `StreamEncoder` keeps the frame
//! non-single-segment, so the decoder's window is sized from the frame's window
//! descriptor (small) and not from the content size — otherwise the window
//! reservation alone would dominate the measurement.
//!
//! Cumulative allocation is the metric (see the server's
//! `tests/decode_limits.rs` for why a live/peak counter is not trustworthy).
//! This file holds a single test so nothing else runs in the measured window.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_codec::{Level, StreamEncoder};
use r9842_session::{
    Feature, RequestEncoding, RequestFlags, RequestSpec, Session, SessionConfig, SessionError,
};
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DEFAULT_MAX_RESPONSE_BYTES, Headers, ResponseEncoding,
};

use tokio::net::TcpStream;

// ---------------------------------------------------------------------------
// Allocation instrumentation
// ---------------------------------------------------------------------------

/// A pass-through allocator that counts *cumulative* bytes handed out.
struct CountingAlloc;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            ALLOCATED.fetch_add(new_size.saturating_sub(layout.size()), Ordering::Relaxed);
        }
        new
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// Inflate size: four ceilings, so "stopped at the bound" and "read it all"
/// are separated by hundreds of MiB, not by the assertion's margin.
const INFLATE: usize = 4 * DEFAULT_MAX_RESPONSE_BYTES as usize;

/// Ceiling plus generous slack for the decoder's own window and the session's
/// read buffer. A client that reads the whole stream allocates `INFLATE`.
const ALLOWED: usize = DEFAULT_MAX_RESPONSE_BYTES as usize + 32 * 1024 * 1024;

/// A non-single-segment zstd frame whose inflate size is `len`.
///
/// `compress` would emit a single-segment frame with the content size in the
/// header, and a decoder sizes its window from that size — allocating the whole
/// inflate up front regardless of any output cap. Streaming encoding leaves the
/// content size unknown, so only the (small) window descriptor is reserved.
fn streaming_bomb(len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = StreamEncoder::new(&mut out, Level::Fast).expect("encoder");
    let block = vec![b'A'; 64 * 1024];
    let mut left = len;
    while left > 0 {
        let take = left.min(block.len());
        encoder.write_all(&block[..take]).expect("write");
        left -= take;
    }
    encoder.finish().expect("finish");
    out
}

fn cfg() -> SessionConfig {
    SessionConfig {
        auth_token: None,
        features: Feature::AI_SSE,
        max_frame: DEFAULT_MAX_FRAME,
        client_name: "test-client/0.0".to_owned(),
        head_timeout: Duration::from_secs(5),
        ..SessionConfig::default()
    }
}

fn zstd_spec(request_id: u64) -> RequestSpec {
    RequestSpec {
        request_id,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Zstd,
        method: "POST".to_owned(),
        path: "/v1/chat?stream=true".to_owned(),
        headers: Headers::from(vec![r9842_wire::Header::new(
            "content-type",
            "application/json",
        )]),
        body: Bytes::from(r9842_codec::compress(b"{}", Level::Fast).expect("request")),
        flags: RequestFlags::ACCEPT_DOWN_ZSTD,
    }
}

/// A `body_len = -1` response whose inflate is four ceilings must be cut off
/// while inflating, not after.
#[tokio::test]
async fn an_unknown_length_inflate_is_cut_off_before_allocating_the_rest() {
    let compressed = streaming_bomb(INFLATE);
    let chunks: Vec<Vec<u8>> = compressed.chunks(4096).map(<[u8]>::to_vec).collect();
    let total_chunks = chunks.len();
    let declared_end = INFLATE as u64;

    let server = common::FakeServer::start(move |mut conn| async move {
        let _hello = conn
            .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
            .await
            .expect("hello");
        let _request = conn.read_request().await.expect("request");
        conn.send_head(77, 200, ResponseEncoding::Zstd, -1, Headers::new())
            .await
            .expect("head");
        let mut sent = 0usize;
        for chunk in &chunks {
            if conn.send_chunk(77, chunk).await.is_err() {
                break;
            }
            sent += 1;
        }
        if sent == total_chunks {
            let _ = conn.send_end(77, declared_end).await;
        }
        conn.observed
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg()).await.expect("handshake");
    let mut reader = session.request(zstd_spec(77)).await.expect("request");

    let baseline = ALLOCATED.load(Ordering::SeqCst);
    let started = Instant::now();
    let mut delivered = 0u64;
    // A completion and an error are both recorded rather than panicking in
    // place: the allocation assertion below must always be evaluated, so a
    // regression quotes the real heap figure instead of only "it completed".
    let mut error = None;
    let mut completed = false;
    loop {
        match reader.next_chunk().await {
            Ok(Some(chunk)) => delivered += chunk.len() as u64,
            Ok(None) => {
                completed = true;
                break;
            }
            Err(err) => {
                error = Some(err);
                break;
            }
        }
    }
    let allocated = ALLOCATED.load(Ordering::SeqCst).saturating_sub(baseline);
    let elapsed = started.elapsed();

    assert!(
        allocated < ALLOWED,
        "decoding a {INFLATE}-byte inflate under a -1 body_len allocated {allocated} bytes \
         (completed: {completed}); the ceiling must stop the inflate near {} bytes instead \
         of reading the whole stream",
        DEFAULT_MAX_RESPONSE_BYTES
    );
    assert!(
        !completed,
        "a {INFLATE}-byte inflate was reported complete under a -1 body_len \
         ({allocated} bytes allocated, {delivered} delivered)"
    );
    let error = error.expect("the ceiling violation must surface as an error");
    assert!(
        matches!(error, SessionError::Protocol(_)),
        "expected a protocol error, got {error:?}"
    );
    assert!(
        delivered <= DEFAULT_MAX_RESPONSE_BYTES,
        "{delivered} bytes were handed to the caller, above the ceiling"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the cutoff took {elapsed:?}; a bounded decode rejects as soon as the bound is crossed"
    );

    drop(reader);
    drop(session);
    let _ = tokio::time::timeout(Duration::from_secs(5), server.finish()).await;
}
