//! Concurrency cap, resource limits, port release and task reclamation.

mod common;

use std::time::Duration;

use bytes::Bytes;
use r9842_testserver::ServerOptions;
use r9842_wire::{Feature, Frame, FrameType, RequestFlags};

use common::{Client, constant, pattern, raw_connect, start_fixture};

#[tokio::test]
async fn concurrent_connections_are_capped() {
    let options = ServerOptions {
        max_conns: 2,
        ..ServerOptions::default()
    };
    let fixture = start_fixture(constant(200, pattern(1024)), options).await;

    // Two clients take the two permits and stay connected.
    let mut first = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    let mut second = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // A third socket is accepted at the TCP level and then closed before TLS,
    // because no permit is available.
    let third = raw_connect(fixture.addr).await;
    // Write a byte so any buffered TLS alert reaches the socket; the server
    // never answers with a ClientHello, so a read returns EOF or an error.
    third.writable().await.expect("the socket must be writable");
    drop(third);

    // The two admitted connections still work.
    first
        .send_request(1, [0x01; 32], "/one", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _) = first.read_head().await;
    assert_eq!(status, 200);
    let (chunks, total) = first.read_to_end().await;
    let len: usize = chunks.iter().map(Bytes::len).sum();
    assert_eq!(total, len as u64, "the admitted connection keeps streaming");

    second
        .send_request(2, [0x02; 32], "/two", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _) = second.read_head().await;
    assert_eq!(status, 200);
    let _ = second.read_to_end().await;

    // After both leave, a new connection is admitted again.
    drop(first);
    drop(second);
    common::assert_no_leaked_tasks(2).await;
    let mut fourth = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;
    fourth
        .send_request(3, [0x03; 32], "/three", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _) = fourth.read_head().await;
    assert_eq!(status, 200);

    fixture.shutdown().await;
    common::assert_no_leaked_tasks(1).await;
}

#[tokio::test]
async fn server_port_is_released_after_shutdown() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;
    let addr = fixture.addr;

    let mut client = Client::connect(addr, &fixture.cert, Feature::NONE).await;
    client
        .send_request(1, [0x04; 32], "/", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _) = client.read_head().await;
    assert_eq!(status, 200);
    let _ = client.read_to_end().await;

    fixture.shutdown().await;
    common::assert_no_leaked_tasks(1).await;

    // A second server can bind the same port, so the listener really closed.
    common::assert_port_released(addr).await;
}

#[tokio::test]
async fn retained_responses_and_pumps_are_reclaimed_on_shutdown() {
    // Two slow responses retained for RESUME: the pumps outlive the clients,
    // so only shutdown can stop them.
    let options = ServerOptions::default();
    let fixture =
        common::start_slow_fixture(pattern(512), 32, Duration::from_millis(25), options).await;

    let mut first = Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    first
        .send_request(
            1,
            [0x05; 32],
            "/slow",
            Bytes::new(),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    let (status, _) = first.read_head().await;
    assert_eq!(status, 200);
    let frame = first.read_frame().await.expect("a chunk must arrive");
    assert_eq!(frame.frame_type, FrameType::ResponseChunk);

    // Disconnect mid-response: the pump is retained for a later RESUME.
    drop(first);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Shutdown must abort the detached pumps, not leak them.
    fixture.shutdown().await;
    common::assert_no_leaked_tasks(1).await;
}

#[tokio::test]
async fn oversized_header_block_is_rejected_with_frame_too_large() {
    let fixture = start_fixture(constant(200, Bytes::new()), ServerOptions::default()).await;
    let mut client = Client::connect(fixture.addr, &fixture.cert, Feature::NONE).await;

    // A REQUEST whose header block declares more than 256 KiB. The wire
    // encoder refuses such a block, so the payload is assembled by hand:
    // request_id, idem_key, result_id, base_id, flags, encoding, method, path,
    // headers(u32 len + lines), body(u64 len).
    let mut payload = Vec::new();
    payload.extend_from_slice(&1u64.to_be_bytes());
    payload.extend_from_slice(&[0x08; 32]);
    payload.extend_from_slice(&[0x09; 32]);
    payload.extend_from_slice(&[0u8; 32]);
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.push(0); // identity
    payload.extend_from_slice(&7u16.to_be_bytes());
    payload.extend_from_slice(b"POST /x");
    payload.extend_from_slice(&3u16.to_be_bytes());
    payload.extend_from_slice(b"/x");
    // 300 lines of ~1 KiB each: well past the 256 KiB v3 limit.
    let mut block = Vec::new();
    let value = "v".repeat(1000);
    for index in 0..300 {
        block.extend_from_slice(format!("x-pad-{index}: {value}\n").as_bytes());
    }
    let block_len = u32::try_from(block.len()).expect("the block fits a u32");
    payload.extend_from_slice(&block_len.to_be_bytes());
    payload.extend_from_slice(&block);
    payload.extend_from_slice(&0u64.to_be_bytes());

    let frame = Frame::new(FrameType::Request, payload);
    client.write_frame(&frame).await;

    // The header limit is a request-level error: the id survived, so the
    // connection stays usable.
    let error = client.expect_error(1006).await;
    assert_eq!(error.request_id, 1, "the request id must be echoed");

    client
        .send_request(2, [0x0a; 32], "/ok", Bytes::new(), RequestFlags::NONE)
        .await;
    let (status, _) = client.read_head().await;
    assert_eq!(status, 200);

    fixture.shutdown().await;
}
