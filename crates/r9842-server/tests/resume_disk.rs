//! A `RESUME` must survive a server restart.
//!
//! This is the behaviour P0-1 exists for: on a blue-green handover the new
//! process has to know what the old one was in the middle of. Without the disk
//! region the resume misses and the client must resend in full.

mod common;

use bytes::Bytes;
use r9842_server::{IdemStore, ServerOptions};
use r9842_wire::{
    DecodePayload, Feature, FrameType, RequestFlags, ResumeFlags, ResumeInfo, ResumeInfoFlags,
};
use std::sync::Arc;

use common::{Client, constant, pattern, start_fixture_full};

/// Body large enough that a full resend is clearly distinguishable.
fn body() -> Bytes {
    pattern(16 * 1024)
}

fn idem_in(dir: &std::path::Path) -> Arc<IdemStore> {
    Arc::new(IdemStore::open(dir.to_path_buf(), 8 << 20).expect("idem store"))
}

#[tokio::test]
async fn a_resume_misses_in_memory_but_hits_the_disk_region_after_restart() {
    let payload = body();
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());

    // ---- first server: serves the request and persists the response ----
    let first = start_fixture_full(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut client = Client::connect(first.addr, &first.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x61; 32],
            "/v1/chat",
            Bytes::from_static(b"hello"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    client.read_to_end().await;
    drop(client);

    // The persist runs on the pump task after the response ends, so wait for
    // it to land before pulling the server down.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while idem.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !idem.is_empty(),
        "the finished response must be written to the idem region"
    );

    // ---- restart: a new server over the same region, empty memory ----
    first.server.shutdown().await.expect("shutdown");
    let restored = idem_in(idem_dir.path());
    assert_eq!(
        restored.len(),
        1,
        "the reopened region must index the persisted entry"
    );

    let second = start_fixture_full(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        Some(restored),
    )
    .await;

    // ---- resume from the middle on the new server ----
    let mut client = Client::connect(second.addr, &second.cert, Feature::RESUME).await;
    let from = 1024u64;
    client
        .send_resume(2, [0x61; 32], from, ResumeFlags::NONE)
        .await;

    let frame = client.read_frame().await.expect("a frame must arrive");
    assert_eq!(
        frame.frame_type,
        FrameType::ResumeInfo,
        "the restarted server answered {:?}: it did not read the disk region",
        frame.frame_type
    );
    let info = ResumeInfo::from_frame(&frame).expect("resume info");
    assert_eq!(info.status, 200);
    assert!(
        info.flags.contains(ResumeInfoFlags::COMPLETE),
        "a persisted body is complete by construction"
    );

    // Only the tail is replayed: everything before `from` was already
    // delivered on the first connection.
    let (chunks, total) = client.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(
        assembled.len() as u64,
        payload.len() as u64 - from,
        "the replay must start at the requested offset"
    );
    assert_eq!(total, payload.len() as u64);
    assert_eq!(&assembled[..], &payload[from as usize..]);
}

#[tokio::test]
async fn without_a_region_a_restart_loses_the_entry() {
    // The control case: same flow, no `-idem-dir`. This proves the previous
    // test passes because of the disk region, not because a resume always
    // works.
    let payload = body();
    let first = start_fixture_full(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        None,
    )
    .await;
    let mut client = Client::connect(first.addr, &first.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x62; 32],
            "/v1/chat",
            Bytes::from_static(b"hello"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    client.read_to_end().await;
    drop(client);
    first.server.shutdown().await.expect("shutdown");

    let second = start_fixture_full(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        None,
    )
    .await;
    let mut client = Client::connect(second.addr, &second.cert, Feature::RESUME).await;
    client
        .send_resume(2, [0x62; 32], 1024, ResumeFlags::NONE)
        .await;

    let frame = client.read_frame().await.expect("a frame must arrive");
    assert_eq!(
        frame.frame_type,
        FrameType::DeltaMiss,
        "without a disk region the restarted server must report a miss"
    );
}

/// Byte-for-byte check that a rehydrated tail equals the original tail.
#[tokio::test]
async fn a_rehydrated_tail_is_byte_identical() {
    // Distinct byte values per position, so a wrong offset cannot coincidentally
    // match.
    let payload: Bytes = (0..32 * 1024).map(|index| (index % 251) as u8).collect();
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());

    let first = start_fixture_full(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut client = Client::connect(first.addr, &first.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x63; 32],
            "/v1/chat",
            Bytes::from_static(b"hello"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    client.read_head().await;
    client.read_to_end().await;
    drop(client);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while idem.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    first.server.shutdown().await.expect("shutdown");

    let second = start_fixture_full(
        constant(200, payload.clone()),
        ServerOptions::default(),
        None,
        Some(idem_in(idem_dir.path())),
    )
    .await;
    let mut client = Client::connect(second.addr, &second.cert, Feature::RESUME).await;
    let from = 7777u64;
    client
        .send_resume(2, [0x63; 32], from, ResumeFlags::NONE)
        .await;
    assert_eq!(client.read_frame().await.expect("frame").frame_type, FrameType::ResumeInfo);
    let (chunks, _) = client.read_to_end().await;
    let assembled: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(
        &assembled[..],
        &payload[from as usize..],
        "a rehydrated tail must be byte-identical from the requested offset"
    );
}

/// The persisted headers must come back, not a default set.
#[tokio::test]
async fn a_rehydrated_response_keeps_its_headers_and_status() {
    let payload = body();
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = idem_in(idem_dir.path());
    let first = start_fixture_full(
        // The fixture sets `content-type` and `x-upstream` itself and does not
        // let a handler add headers, so the assertion below checks those two.
        // Repeated-header survival is covered by the `convert_headers` unit
        // test, which can build a HeaderMap directly.
        |_method, _path, _headers| (207, Bytes::from_static(b"multi-status")),
        ServerOptions::default(),
        None,
        Some(Arc::clone(&idem)),
    )
    .await;
    let mut client = Client::connect(first.addr, &first.cert, Feature::RESUME).await;
    client
        .send_request(
            1,
            [0x64; 32],
            "/v1/chat",
            Bytes::from_static(b"hello"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 207);
    client.read_to_end().await;
    drop(client);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while idem.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    first.server.shutdown().await.expect("shutdown");

    let second = start_fixture_full(
        constant(200, payload),
        ServerOptions::default(),
        None,
        Some(idem_in(idem_dir.path())),
    )
    .await;
    let mut client = Client::connect(second.addr, &second.cert, Feature::RESUME).await;
    client
        .send_resume(2, [0x64; 32], 0, ResumeFlags::NONE)
        .await;
    let frame = client.read_frame().await.expect("frame");
    assert_eq!(frame.frame_type, FrameType::ResumeInfo);
    let info = ResumeInfo::from_frame(&frame).expect("info");
    assert_eq!(info.status, 207, "the persisted status must survive");
    assert_eq!(
        info.headers.get("x-upstream"),
        Some("fixture"),
        "the persisted headers must survive the restart"
    );
    assert_eq!(info.headers.get("content-type"), Some("text/plain"));
}
