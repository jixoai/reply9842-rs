//! Request-body decode limits: a high-ratio body must be cut off *during*
//! inflation, not after it.
//!
//! The assertions are deliberately about *allocated bytes*, not about the
//! `ERROR` frame. Answering `FRAME_TOO_LARGE` after allocating the inflated body
//! would still pass a code-only test while leaving the bug in place: a 1 MB
//! payload that inflates to 1 GB takes the process down before the `ERROR` can
//! be written.
//!
//! Each test measures one request under a global mutex with a counting
//! allocator, and the count is cumulative: see [`CountingAlloc`] for why a
//! live/peak counter is not trustworthy here.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use r9842_server::{Dictionary, ServerOptions};
use r9842_wire::{Feature, FrameType, RequestEncoding, RequestFlags};
use r9842_wire::DecodePayload;

use common::{Client, constant, start_fixture, start_fixture_with_dictionary};

// ---------------------------------------------------------------------------
// Allocation instrumentation
// ---------------------------------------------------------------------------

/// A pass-through allocator that counts *cumulative* bytes handed out.
///
/// Cumulative allocation is the metric that survives concurrent activity in
/// the same process. It cannot be netted out by an unrelated `free`: a decoder
/// that inflates 16 MiB has to request those bytes whether or not some other
/// thread released memory during the same window. Live/peak bytes, by contrast,
/// silently subtract an unrelated free and have hidden the bug in exactly this
/// situation.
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

/// Serialises the measured windows.
///
/// The counter is process-global while the tests run on several threads by
/// default. Holding this for the whole send/read window means the only
/// allocations folded into a reading come from the request under test (plus
/// whatever the runtime does on its own, which is orders of magnitude smaller
/// than the assertion thresholds).
///
/// A `tokio::sync::Mutex`, not a `std` one: the guard spans the request's
/// awaits, and a blocking guard held across an await point is both a clippy
/// error and a deadlock waiting to happen on a current-thread runtime.
static MEASURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Cumulative bytes allocated since [`HeapWatch::start`].
struct HeapWatch {
    baseline: usize,
}

impl HeapWatch {
    /// Takes the measurement lock and snapshots the counter.
    ///
    /// The returned guard must outlive this watch: dropping it re-arms the
    /// counter for the next measurement.
    async fn start() -> (Self, tokio::sync::MutexGuard<'static, ()>) {
        let guard = MEASURE_LOCK.lock().await;
        let baseline = ALLOCATED.load(Ordering::SeqCst);
        (Self { baseline }, guard)
    }

    fn allocated(&self) -> usize {
        ALLOCATED.load(Ordering::SeqCst).saturating_sub(self.baseline)
    }
}

// ---------------------------------------------------------------------------
// Payload construction
// ---------------------------------------------------------------------------

/// A body that compresses to almost nothing: `len` copies of one byte.
///
/// zstd encodes long runs as a handful of matched sequences, so the wire form
/// is a few KiB no matter how large `len` is — the classic decompression-bomb
/// shape, built with the same encoder the client would use.
fn bomb(len: usize) -> Vec<u8> {
    vec![b'A'; len]
}

/// A base body for the delta path: real content, so the server retains it.
fn delta_base(len: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(len);
    for index in 0..len {
        data.push((index % 251) as u8);
    }
    data
}

/// A zstd-encoded request whose inflate size is `len`.
fn zstd_request_body(len: usize) -> Vec<u8> {
    r9842_codec::compress(&bomb(len), r9842_codec::Level::Fast).expect("zstd encode")
}

// ---------------------------------------------------------------------------
// Wire helpers
// ---------------------------------------------------------------------------

/// Sends a `REQUEST` with an explicit encoding and body, bypassing the shape
/// checks the typed helpers apply.
async fn send_encoded_request(
    client: &mut Client,
    request_id: u64,
    encoding: RequestEncoding,
    base_id: [u8; 32],
    body: Bytes,
) {
    let request = r9842_wire::Request {
        request_id,
        idem_key: [request_id as u8; 32],
        result_id: *blake3::hash(&body).as_bytes(),
        base_id,
        flags: RequestFlags::NONE,
        encoding,
        method: "POST".to_owned(),
        path: "/v1/chat".to_owned(),
        headers: r9842_wire::Headers::new(),
        body,
    };
    client.write_payload(&request).await;
}

/// Reads one frame and returns it when it is an `ERROR`.
async fn next_error(client: &mut Client) -> Option<r9842_wire::ErrorFrame> {
    let frame = client.read_frame().await.expect("a frame must arrive");
    if frame.frame_type != FrameType::Error {
        return None;
    }
    Some(r9842_wire::ErrorFrame::from_frame(&frame).expect("ERROR must decode"))
}

/// Reads one frame and returns the `ERROR` code when the frame is one.
async fn next_error_code(client: &mut Client) -> Option<u16> {
    let frame = client.read_frame().await.expect("a frame must arrive");
    if frame.frame_type != FrameType::Error {
        return None;
    }
    let error = r9842_wire::ErrorFrame::from_frame(&frame).expect("ERROR must decode");
    Some(error.code.as_u16())
}

/// Proves the session survives the error already read for `request_id`: a
/// well-formed follow-up request on the same connection is still served.
///
/// A server that answered and then dropped the session would leave the client
/// with a half-read exchange, so "the connection survives" is part of the
/// contract being tested, not a courtesy.
async fn assert_session_survives(client: &mut Client, request_id: u64) {
    client
        .send_request(
            request_id + 1,
            [0x7e; 32],
            "/v1/chat",
            Bytes::from_static(b"still alive"),
            RequestFlags::NONE,
        )
        .await;
    let (frame_type, head) = client.read_frame_type_and_head().await;
    assert_eq!(
        frame_type,
        FrameType::ResponseHead,
        "the session did not survive the limit violation"
    );
    assert_eq!(head.expect("a head").0, 200);
    let (chunks, total) = client.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(
        assembled,
        b"ok",
        "the follow-up response body must be intact (total {total})"
    );
}

// ---------------------------------------------------------------------------
// The bomb tests
// ---------------------------------------------------------------------------

/// A zstd body whose inflate size is far above `max_request_bytes` must be
/// rejected with `1006`, *without* the decoder materialising it.
///
/// 64 KiB limit, 16 MiB inflate: 256× over. The wire form is a few KiB, so the
/// frame itself is comfortably legal and only the decode can catch it.
#[tokio::test]
async fn a_zstd_bomb_is_rejected_with_frame_too_large_and_keeps_the_session() {
    const LIMIT: u64 = 64 * 1024;
    const INFLATE: usize = 16 * 1024 * 1024;

    let fixture = start_fixture(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions {
            max_request_bytes: LIMIT,
            ..ServerOptions::default()
        },
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // Decode the payload outside the measured window: building it also
    // allocates its 16 MiB plaintext.
    let body = zstd_request_body(INFLATE);
    assert!(
        (body.len() as u64) < LIMIT,
        "the bomb's wire form ({} bytes) must fit the frame limit for this test to \
         exercise the decode path",
        body.len()
    );

    let (watch, _measured) = HeapWatch::start().await;
    let started = Instant::now();
    send_encoded_request(&mut client, 1, RequestEncoding::Zstd, [0; 32], body.into()).await;
    let code = next_error_code(&mut client).await;
    let elapsed = started.elapsed();
    let allocated = watch.allocated();

    assert_eq!(
        code,
        Some(FRAME_TOO_LARGE_CODE),
        "a zstd bomb must be answered with 1006 FRAME_TOO_LARGE"
    );

    assert!(
        allocated < 2 * 1024 * 1024,
        "decoding a {INFLATE}-byte body against a {LIMIT}-byte limit grew the heap by \
         {allocated} bytes; the decoder allocated the inflate instead of stopping at the limit"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the rejection took {elapsed:?}; a bounded decode returns immediately"
    );

    // The follow-up proves the session is still usable.
    assert_session_survives(&mut client, 1).await;
    fixture.shutdown().await;
}

/// The same bomb on the delta path: a dcz2 body compressed against a base the
/// server already holds must be bounded too. Fixing only one of the two decode
/// sites would leave this one open.
#[tokio::test]
async fn a_dcz2_bomb_is_rejected_with_frame_too_large_and_keeps_the_session() {
    const LIMIT: u64 = 64 * 1024;
    const INFLATE: usize = 16 * 1024 * 1024;

    let dir = tempfile::tempdir().expect("dict dir");
    let dictionary = std::sync::Arc::new(
        Dictionary::open(dir.path().to_path_buf(), 8 << 20).expect("dictionary"),
    );
    let fixture = start_fixture_with_dictionary(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions {
            max_request_bytes: LIMIT,
            ..ServerOptions::default()
        },
        Some(std::sync::Arc::clone(&dictionary)),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;

    // 1) Retain a base so the delta path can resolve it. The body is small
    //    enough to pass the limit and large enough for `MIN_DICT_BODY`.
    let base = delta_base(8 * 1024);
    client
        .send_request(
            1,
            [0x11; 32],
            "/v1/chat",
            Bytes::from(base.clone()),
            RequestFlags::NONE,
        )
        .await;
    client.read_head().await;
    client.read_to_end().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while dictionary.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!dictionary.is_empty(), "the base must be retained");

    // 2) The bomb: dcz2 against that base, inflating to 16 MiB.
    let payload = r9842_codec::encode_dcz2(
        &bomb(INFLATE),
        &base,
        r9842_codec::Level::Fast,
    )
    .expect("dcz2 encode");
    assert!(
        (payload.len() as u64) < LIMIT,
        "the dcz2 bomb's wire form ({} bytes) must fit the frame limit",
        payload.len()
    );

    let (watch, _measured) = HeapWatch::start().await;
    let started = Instant::now();
    send_encoded_request(
        &mut client,
        2,
        RequestEncoding::Dcz2,
        *blake3::hash(&base).as_bytes(),
        Bytes::from(payload),
    )
    .await;
    let code = next_error_code(&mut client).await;
    let elapsed = started.elapsed();
    let allocated = watch.allocated();

    assert_eq!(
        code,
        Some(FRAME_TOO_LARGE_CODE),
        "a dcz2 bomb must be answered with 1006 FRAME_TOO_LARGE, not DELTA_MISS \
         (a miss would let the client resend the same inflated body in full)"
    );

    assert!(
        allocated < 2 * 1024 * 1024,
        "decoding a {INFLATE}-byte dcz2 body against a {LIMIT}-byte limit grew the heap \
         by {allocated} bytes"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the rejection took {elapsed:?}"
    );

    assert_session_survives(&mut client, 2).await;
    fixture.shutdown().await;
}

/// A body just under the limit must still decode: the cap is a bound, not a
/// refusal to serve large requests.
#[tokio::test]
async fn a_body_just_under_the_limit_still_decodes() {
    const LIMIT: u64 = 2 * 1024 * 1024;
    // 3/4 of the limit, so the cap is not what makes this pass.
    const PLAINTEXT: usize = (LIMIT as usize) * 3 / 4;

    let fixture = start_fixture(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions {
            max_request_bytes: LIMIT,
            ..ServerOptions::default()
        },
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    let body = zstd_request_body(PLAINTEXT);
    send_encoded_request(&mut client, 1, RequestEncoding::Zstd, [0; 32], body.into()).await;
    let (frame_type, head) = client.read_frame_type_and_head().await;
    assert_eq!(
        frame_type,
        FrameType::ResponseHead,
        "a body under max_request_bytes must be served"
    );
    assert_eq!(head.expect("a head").0, 200);
    client.read_to_end().await;
    fixture.shutdown().await;
}

/// `max_request_bytes` defaults to 32 MiB, and a body at that size must
/// survive the default limit — proving the fix did not over-tighten.
#[tokio::test]
async fn the_default_limit_still_admits_a_large_body() {
    const PLAINTEXT: usize = 31 * 1024 * 1024;

    let fixture = start_fixture(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions::default(),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    let body = zstd_request_body(PLAINTEXT);
    send_encoded_request(&mut client, 1, RequestEncoding::Zstd, [0; 32], body.into()).await;
    let (frame_type, head) = client.read_frame_type_and_head().await;
    assert_eq!(
        frame_type,
        FrameType::ResponseHead,
        "a 31 MiB body must fit the default 32 MiB max_request_bytes"
    );
    assert_eq!(head.expect("a head").0, 200);
    client.read_to_end().await;
    fixture.shutdown().await;
}

/// An `Identity` body above the limit is still caught by the post-decode check.
///
/// The decoders never see this path, so it is the one case where the second
/// check is the only guard; dropping it would reopen the hole for a peer that
/// simply declares `encoding=0`.
#[tokio::test]
async fn an_identity_body_above_the_limit_is_still_rejected() {
    const LIMIT: u64 = 64 * 1024;
    const PLAINTEXT: usize = 128 * 1024;

    let fixture = start_fixture(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions {
            max_request_bytes: LIMIT,
            ..ServerOptions::default()
        },
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    send_encoded_request(
        &mut client,
        1,
        RequestEncoding::Identity,
        [0; 32],
        Bytes::from(vec![b'x'; PLAINTEXT]),
    )
    .await;
    let code = next_error_code(&mut client).await;
    assert_eq!(
        code,
        Some(FRAME_TOO_LARGE_CODE),
        "an identity body past max_request_bytes must be rejected"
    );
    assert_session_survives(&mut client, 1).await;
    fixture.shutdown().await;
}

/// A frame that declares a window far larger than any legitimate encoder
/// produces must be rejected before the decoder reserves memory for it.
///
/// This is the second half of the fix and a different axis from the output
/// cap: `zstd` sizes its sliding output buffer from the *declared* window, so a
/// 275-byte frame that says `window = 2^27` makes the decoder reserve 128 MiB
/// of address space before it emits a single byte. Measured on the unfixed
/// server, the same frame moved the virtual size by 128.4 MiB with an output
/// limit of 1 KiB — the output cap alone never fires, because the reservation
/// happens first.
///
/// The frame below is a genuine single-segment encoding of a 256 KiB run, so
/// its blocks and checksum are valid; only the header is rewritten to carry an
/// explicit 2^27 window descriptor. That is exactly the shape an attacker
/// produces by hand, and it decodes successfully when the window is not
/// bounded — so this test cannot pass by the payload merely being corrupt.
#[tokio::test]
async fn a_frame_declaring_an_absurd_window_is_rejected_before_allocating() {
    const LIMIT: u64 = 64 * 1024;
    // Large enough that an unbounded decode of this frame also blows the
    // allocation assertion, so the test proves both halves at once: the frame
    // is absurd *and* it inflates to far more than the limit.
    const PLAINTEXT: usize = 16 * 1024 * 1024;

    let fixture = start_fixture(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions {
            max_request_bytes: LIMIT,
            ..ServerOptions::default()
        },
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    let valid = r9842_codec::compress(&bomb(PLAINTEXT), r9842_codec::Level::Fast)
        .expect("zstd encode");

    // Rewrite the header so the frame declares an explicit 2^27 window.
    //
    // The encoder's own header is either single-segment (no window descriptor,
    // the content size doubles as the window) or already non-single-segment.
    // Both are normalised to "non-single-segment, unknown content size, window
    // descriptor 2^27": that is the cheapest frame an attacker can build, and
    // zstd sizes its sliding output buffer from exactly this declared window.
    let descriptor = valid[4];
    let single = descriptor & 0b0010_0000 != 0;
    let fcs_flag = descriptor >> 6;
    let fcs_len = [1usize, 2, 4, 8][fcs_flag as usize];
    // Where the block data starts in the original frame.
    let blocks_at = 5 + usize::from(!single) + fcs_len;
    let mut forged = Vec::with_capacity(valid.len() + 1);
    forged.extend_from_slice(&valid[..4]);
    // fcs flag 0 => no content size, which is legal and keeps the header small.
    forged.push(0x04);
    forged.push(17 << 3); // window descriptor exponent 17 => 2^27
    forged.extend_from_slice(&valid[blocks_at..]);

    let (watch, _measured) = HeapWatch::start().await;
    send_encoded_request(
        &mut client,
        1,
        RequestEncoding::Zstd,
        [0; 32],
        Bytes::from(forged),
    )
    .await;
    let error = next_error(&mut client).await;
    let allocated = watch.allocated();

    let (code, message) = match error {
        Some(error) => (error.code.as_u16(), error.message.clone()),
        None => panic!("a frame declaring a 2^27 window must be rejected"),
    };
    // Memory first: this is the assertion that proves the fix, and it must fail
    // on the unfixed server even though the decoder there *does* eventually
    // return an error (via the post-decode size check). The accepted ceiling is
    // 2^23 (8 MiB); the frame asks for 2^27 (128 MiB), so anything near 100 MiB
    // means the window was reserved before the header was rejected.
    assert!(
        allocated < 12 * 1024 * 1024,
        "a frame declaring a 2^27 window caused {allocated} bytes of allocation; the \
         decoder reserved the window before the header was rejected"
    );
    assert_eq!(
        code, FRAME_TOO_LARGE_CODE,
        "an oversized window is a resource limit (1006), not an integrity failure"
    );
    assert!(
        message.contains("window"),
        "the message must name what was rejected, got {message:?}"
    );

    assert_session_survives(&mut client, 1).await;
    fixture.shutdown().await;
}

/// A legitimate delta declaring window log 23 must survive a *small*
/// `max_request_bytes`.
///
/// This is the only regression guard for `MIN_REQUEST_WINDOW_LOG`, and it needs
/// a small limit to work at all. At the 32 MiB default the derived window log is
/// 25 (`needed_log(32 MiB) = 25`), which is above the floor, so the constant
/// never binds and `delta.rs` — which uses the default — cannot notice a change
/// to it. Only a limit whose derived log falls *below* the floor makes the floor
/// observable, and here `needed_log(64 KiB) = 16`.
///
/// The frame is built to declare exactly 23, which is what forces the floor.
/// Since the encoder pledges its content size (so its output is single-segment
/// and declares the *body* size, log 16 for 48 KiB), the header is rewritten to
/// the non-single-segment shape a peer uses when it cannot state its length —
/// zstd's level-19 window, no content size. That is the case the floor exists
/// for, and the blocks are kept so the frame still decodes; without the rewrite
/// the test would pass vacuously on a lowered floor.
///
/// The dictionary is seeded directly rather than grown through a request: a
/// 256 KiB base cannot fit a 64 KiB `max_request_bytes`, and a server whose
/// dictionary was populated by earlier traffic — or reloaded from disk at
/// startup — is the normal production shape anyway.
#[tokio::test]
async fn a_delta_declaring_window_log_23_survives_a_small_max_request_bytes() {
    const LIMIT: u64 = 64 * 1024;
    /// Window log implied by [`LIMIT`] alone, with no floor applied.
    const OUTPUT_DERIVED_LOG: u32 = 16;
    /// The floor this suite pins.
    const FLOOR: u32 = 23;

    let dir = tempfile::tempdir().expect("dict dir");
    let dictionary = std::sync::Arc::new(
        Dictionary::open(dir.path().to_path_buf(), 8 << 20).expect("dictionary"),
    );

    // 1) Seed a 256 KiB base. This is the smallest dictionary that makes the
    //    level-19 encoder declare window log 23.
    let base = delta_base(256 * 1024);
    let base_id = dictionary.insert(&base);
    assert!(!base_id.is_zero(), "the base must be retained");

    let fixture = start_fixture_with_dictionary(
        constant(200, Bytes::from_static(b"ok")),
        ServerOptions {
            max_request_bytes: LIMIT,
            ..ServerOptions::default()
        },
        Some(std::sync::Arc::clone(&dictionary)),
    )
    .await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::DELTA).await;

    // 2) A 48 KiB delta body: under the limit, and far smaller on the wire
    //    because it is a prefix of the base with one edited byte.
    // 2) A 48 KiB delta body: under the limit, and far smaller on the wire
    //    because it is a prefix of the base with one edited byte.
    let mut body = base[..48 * 1024].to_vec();
    body[0] = body[0].wrapping_add(1);
    let payload = r9842_codec::encode_dcz2(&body, &base, r9842_codec::Level::Best)
        .expect("dcz2 encode");

    // 3) Rewrite the frame header to declare exactly log 23.
    //
    //    This step is what keeps the test honest now that the encoder pledges
    //    its content size: a pledged frame is single-segment and declares the
    //    *body* size (log 16 for 48 KiB), so it could not pin a floor of 23 at
    //    all. Forging the declaration is also closer to what the floor really
    //    guards — a peer's encoder choosing a wider window than its body, which
    //    is exactly what level 19 does against a large dictionary when no
    //    content size is pledged. The blocks and checksum are kept, so the
    //    frame still decodes; only its header is rewritten.
    let payload = with_declared_window_log(payload, FLOOR);
    let declared_log = dcz2_window_log(&payload);

    // 4) Prove the frame really reaches the floor. Without these the test could
    //    pass vacuously (a frame declaring less than the floor cannot detect a
    //    lowered floor).
    assert_eq!(
        declared_log, FLOOR,
        "the rewritten frame must declare exactly log {FLOOR}; it declares {declared_log}"
    );
    assert!(
        declared_log > OUTPUT_DERIVED_LOG,
        "the frame must ask for more than the output-derived log {OUTPUT_DERIVED_LOG}"
    );
    assert!(
        (payload.len() as u64) < LIMIT,
        "the delta payload ({} bytes) must fit the frame limit",
        payload.len()
    );

    // 5) It must be served. Lowering the floor below 23 makes the decoder
    //    reject a frame declaring log 23 under a 64 KiB limit, which is the
    //    regression this test exists for.
    send_encoded_request(
        &mut client,
        1,
        RequestEncoding::Dcz2,
        *base_id.as_array(),
        Bytes::from(payload),
    )
    .await;
    let frame = client.read_frame().await.expect("a frame must arrive");
    if frame.frame_type == FrameType::Error {
        let error = r9842_wire::ErrorFrame::from_frame(&frame).expect("ERROR must decode");
        panic!(
            "a delta declaring window log {declared_log} was refused under a \
             {LIMIT}-byte max_request_bytes: ERROR {} {} — the window floor must be \
             at least {FLOOR}",
            error.code.as_u16(),
            error.message
        );
    }
    assert_eq!(
        frame.frame_type,
        FrameType::ResponseHead,
        "expected the delta to resolve and be forwarded"
    );
    let head = r9842_wire::ResponseHead::from_frame(&frame).expect("the head must decode");
    assert_eq!(head.status, 200);
    client.read_to_end().await;
    fixture.shutdown().await;
}

/// Rewrites a dcz2 payload's frame header so it declares `window_log`.
///
/// Produces the non-single-segment shape an encoder emits when it does not know
/// its body size: no content size, an explicit `Window_Descriptor` with the
/// requested exponent and a zero mantissa (so the window is exactly
/// `2^log`). The frame's blocks and checksum are kept, so a decoder that does
/// not enforce the window still decodes it — which is what makes the floor
/// testable at all.
fn with_declared_window_log(payload: Vec<u8>, window_log: u32) -> Vec<u8> {
    let frame = &payload[r9842_codec::DCZ2_HEADER_LEN..];
    let descriptor = frame[4];
    let single = descriptor & 0b0010_0000 != 0;
    let fcs_len = match descriptor >> 6 {
        0 => usize::from(single),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let blocks_at = 5 + usize::from(!single) + fcs_len;
    assert!(
        window_log >= 10,
        "a window descriptor cannot declare a log below 10"
    );

    let mut out = payload[..r9842_codec::DCZ2_HEADER_LEN].to_vec();
    out.extend_from_slice(&frame[..4]);
    // fcs flag 0, single-segment 0, checksum 1, no dictionary ID.
    out.push(0b0000_0100);
    out.push(((window_log - 10) << 3) as u8);
    out.extend_from_slice(&frame[blocks_at..]);
    out
}

/// Declared zstd window log of a dcz2 payload's single frame.
fn dcz2_window_log(payload: &[u8]) -> u32 {
    let frame = &payload[r9842_codec::DCZ2_HEADER_LEN..];
    assert_eq!(
        &frame[..4],
        &[0x28, 0xb5, 0x2f, 0xfd],
        "expected a zstd frame after the dcz2 header"
    );
    let descriptor = frame[4];
    if descriptor & 0b0010_0000 != 0 {
        // Single-segment: the content size doubles as the window.
        let fcs_len = [1usize, 2, 4, 8][(descriptor >> 6) as usize];
        let mut fcs = 0u64;
        for index in 0..fcs_len {
            fcs |= (frame[5 + index] as u64) << (8 * index);
        }
        if fcs_len == 2 {
            fcs += 256;
        }
        return u64::BITS - fcs.leading_zeros();
    }
    // Window_Descriptor: exponent in the high five bits, mantissa in the low
    // three. A zero mantissa gives exactly 2^(10 + exponent).
    10 + u32::from(frame[5] >> 3)
}

/// The wire code `FRAME_TOO_LARGE` (`docs/wire-v3.md` §8), spelled out so a
/// renumbering in the spec has to touch this test too.
const FRAME_TOO_LARGE_CODE: u16 = 1006;
