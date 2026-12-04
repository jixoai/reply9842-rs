//! Response plaintext ceiling (`docs/wire-v3.md` §7/§9).
//!
//! A `RESPONSE_HEAD` with `body_len = -1` states no length in advance. Before
//! the fix the reader enforced *only* a declared `body_len`, so a server that
//! declared `-1` could stream an unbounded inflate into the client. These
//! tests pin the two halves of the rule: the ceiling applies when no length is
//! declared, and the declared length still applies when there is one.

mod common;

use std::time::Duration;

use common::{FakeServer, split_chunks, zstd_compress};

use bytes::Bytes;
use r9842_session::{
    Feature, RequestEncoding, RequestFlags, RequestSpec, Session, SessionConfig, SessionError,
};
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DEFAULT_MAX_RESPONSE_BYTES, Headers, ResponseEncoding,
};

use tokio::net::TcpStream;

const REQ_ID: u64 = 77;

fn cfg(features: Feature) -> SessionConfig {
    SessionConfig {
        auth_token: None,
        features,
        max_frame: DEFAULT_MAX_FRAME,
        client_name: "test-client/0.0".to_owned(),
        head_timeout: Duration::from_secs(5),
        ..SessionConfig::default()
    }
}

/// A request that asked for a compressed downlink.
fn zstd_spec(request_id: u64) -> RequestSpec {
    RequestSpec {
        request_id,
        idem_key: [0x11; 32],
        result_id: [0x22; 32],
        base_id: None,
        encoding: RequestEncoding::Zstd,
        method: "POST".to_owned(),
        path: "/v1/chat/completions?stream=true".to_owned(),
        headers: Headers::from(vec![r9842_wire::Header::new(
            "content-type",
            "application/json",
        )]),
        body: Bytes::from(zstd_compress(b"{\"stream\":true}")),
        flags: RequestFlags::ACCEPT_DOWN_ZSTD,
    }
}

/// Serves one zstd response: `body_len` as given, `chunks` of the compressed
/// stream, then `RESPONSE_END` claiming `body_written`.
///
/// Chunk writes are best-effort after the first one: a client that aborts at
/// the ceiling stops reading, and the remaining frames then fail to write.
/// That is the expected shape of the test, not a server bug.
async fn serve_zstd(
    mut conn: common::Conn,
    body_len: i64,
    chunks: Vec<Vec<u8>>,
    body_written: u64,
) -> common::Observed {
    let _hello = conn
        .accept_hello(Feature::AI_SSE, DEFAULT_MAX_FRAME, AuthMode::Anonymous)
        .await
        .expect("hello");
    let _request = conn.read_request().await.expect("request");
    conn.send_head(
        REQ_ID,
        200,
        ResponseEncoding::Zstd,
        body_len,
        Headers::new(),
    )
    .await
    .expect("head");
    let mut sent = 0usize;
    for chunk in &chunks {
        if conn.send_chunk(REQ_ID, chunk).await.is_err() {
            break;
        }
        sent += chunk.len();
    }
    if sent == chunks.iter().map(Vec::len).sum::<usize>() {
        let _ = conn.send_end(REQ_ID, body_written).await;
    }
    conn.observed
}

/// An inflate larger than the ceiling must be rejected when `body_len` is
/// `-1`, and the chunk that crosses the ceiling must not reach the caller.
#[tokio::test]
async fn an_unknown_length_response_over_the_ceiling_is_rejected() {
    // One byte over the ceiling: the smallest payload the rule must catch.
    let plaintext = vec![b'A'; DEFAULT_MAX_RESPONSE_BYTES as usize + 1];
    let compressed = zstd_compress(&plaintext);
    let total_plaintext = plaintext.len() as u64;
    let chunks = split_chunks(&compressed, 4096);

    let server = FakeServer::start(move |conn| async move {
        serve_zstd(conn, -1, chunks, total_plaintext).await
    })
    .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE))
        .await
        .expect("handshake");
    let mut reader = session.request(zstd_spec(REQ_ID)).await.expect("request");
    assert_eq!(reader.encoding(), ResponseEncoding::Zstd);

    let mut delivered = 0u64;
    let error = loop {
        match reader.next_chunk().await {
            Ok(Some(chunk)) => delivered += chunk.len() as u64,
            Ok(None) => panic!(
                "a {} -byte body shipped under a -1 body_len must not be reported \
                 complete; that is a silently accepted oversized response",
                DEFAULT_MAX_RESPONSE_BYTES
            ),
            Err(err) => break err,
        }
    };
    assert!(
        matches!(error, SessionError::Protocol(ref message) if message.contains("ceiling")),
        "expected a protocol error naming the plaintext ceiling, got {error:?}"
    );
    assert!(
        delivered <= DEFAULT_MAX_RESPONSE_BYTES,
        "the chunk that crossed the ceiling reached the caller: {delivered} bytes delivered"
    );
    assert_eq!(
        reader.plaintext_written(),
        delivered,
        "accounting must not claim bytes the caller never received"
    );
    drop(reader);
    // The abort leaves the session desynchronized, exactly like a declared
    // body_len violation.
    assert!(matches!(
        session.request(zstd_spec(REQ_ID + 1)).await,
        Err(SessionError::Unusable(_))
    ));
    let _ = server.finish().await;
}

/// A normal streaming response with `body_len = -1` must be unaffected: the
/// ceiling is a bound, not a refusal to stream.
#[tokio::test]
async fn an_unknown_length_response_under_the_ceiling_still_streams() {
    let plaintext = b"data: {\"delta\":\"streaming\"}\n\n".repeat(512);
    let compressed = zstd_compress(&plaintext);
    let total = plaintext.len() as u64;
    let chunks = split_chunks(&compressed, 700);

    let server =
        FakeServer::start(move |conn| async move { serve_zstd(conn, -1, chunks, total).await })
            .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE))
        .await
        .expect("handshake");
    let mut reader = session.request(zstd_spec(REQ_ID)).await.expect("request");

    let mut collected = Vec::new();
    while let Some(chunk) = reader.next_chunk().await.expect("chunk") {
        collected.extend_from_slice(&chunk);
    }
    assert_eq!(collected, plaintext);
    assert_eq!(reader.plaintext_written(), total);
    drop(reader);
    server.finish().await;
}

/// The identical oversized body is a *failure*, not a body truncated at the
/// ceiling that the caller is told to treat as complete.
///
/// This distinguishes "rejected" from "silently cut": a reader that returned
/// `Ok(None)` after the first 32 MiB would look like a successful short
/// response to every caller.
#[tokio::test]
async fn an_oversized_response_is_never_reported_as_complete() {
    let plaintext = vec![b'B'; DEFAULT_MAX_RESPONSE_BYTES as usize * 2];
    let compressed = zstd_compress(&plaintext);
    let total = plaintext.len() as u64;
    let chunks = split_chunks(&compressed, 8192);

    let server =
        FakeServer::start(move |conn| async move { serve_zstd(conn, -1, chunks, total).await })
            .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE))
        .await
        .expect("handshake");
    let mut reader = session.request(zstd_spec(REQ_ID)).await.expect("request");

    let mut completed = false;
    let mut delivered = 0u64;
    let mut saw_error = false;
    loop {
        match reader.next_chunk().await {
            Ok(Some(chunk)) => delivered += chunk.len() as u64,
            Ok(None) => {
                completed = true;
                break;
            }
            Err(err) => {
                assert!(
                    matches!(err, SessionError::Protocol(_)),
                    "expected a protocol error, got {err:?}"
                );
                saw_error = true;
                break;
            }
        }
    }
    assert!(
        !completed,
        "a response that inflates to {total} bytes was reported complete under a -1 body_len"
    );
    assert!(saw_error, "the ceiling violation must surface as an error");
    assert!(
        delivered <= DEFAULT_MAX_RESPONSE_BYTES,
        "{delivered} bytes were handed to the caller, above the ceiling"
    );
    drop(reader);
    let _ = server.finish().await;
}

/// A declared `body_len` larger than the ceiling is still capped by the
/// ceiling (§7: "32 MiB, or `body_len` when it is >= 0, whichever is smaller").
#[tokio::test]
async fn a_declared_body_len_above_the_ceiling_is_capped_by_the_ceiling() {
    // Declares twice the ceiling but ships that much plaintext: without the
    // `min(body_len, ceiling)` rule this would be accepted as declared.
    let plaintext = vec![b'C'; DEFAULT_MAX_RESPONSE_BYTES as usize + 1];
    let compressed = zstd_compress(&plaintext);
    let declared = plaintext.len() as i64;
    let total = plaintext.len() as u64;
    let chunks = split_chunks(&compressed, 4096);

    let server =
        FakeServer::start(
            move |conn| async move { serve_zstd(conn, declared, chunks, total).await },
        )
        .await;

    let stream = TcpStream::connect(server.addr).await.expect("connect");
    let mut session = Session::handshake(stream, cfg(Feature::AI_SSE))
        .await
        .expect("handshake");
    let mut reader = session.request(zstd_spec(REQ_ID)).await.expect("request");

    let mut delivered = 0u64;
    let error = loop {
        match reader.next_chunk().await {
            Ok(Some(chunk)) => delivered += chunk.len() as u64,
            Ok(None) => panic!("a body above the ceiling must not complete"),
            Err(err) => break err,
        }
    };
    assert!(
        matches!(error, SessionError::Protocol(ref message) if message.contains("ceiling")),
        "a declared length above the ceiling must be reported as the ceiling violation, got {error:?}"
    );
    assert!(delivered <= DEFAULT_MAX_RESPONSE_BYTES);
    drop(reader);
    let _ = server.finish().await;
}
