//! Idempotent replay: the plugin's contract, end to end.
//!
//! Every test here answers one question an operator would ask, and each is
//! written so it fails if the *criteria* regress — not merely if the plumbing
//! breaks. The criteria are the whole point: a replay of a wrong response is
//! worse than no replay, because the caller gets a plausible-looking answer and
//! never learns it was stale (`docs/wire-v3.md` §6, `replay.rs`).

mod common;

use bytes::Bytes;
use r9842_server::{IdemStore, ServerOptions, Snapshot, Stats};
use r9842_wire::{Feature, RequestFlags, ResponseEncoding};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use common::{pattern, start_fixture_full};

/// An upstream that counts the calls it receives.
///
/// The count is the only proof that a replay did *not* contact the upstream —
/// everything else (a correct body, a 200, a completed stream) is also true of
/// a fresh call.
#[derive(Clone, Default)]
struct Upstream {
    calls: Arc<AtomicU64>,
    status: u16,
}

impl Upstream {
    fn new(status: u16) -> Self {
        Self {
            calls: Arc::new(AtomicU64::new(0)),
            status,
        }
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// A handler returning `body` and bumping the counter.
    ///
    /// `use<>` (precise capturing) keeps the returned closure free of the
    /// `&self` lifetime, so it satisfies the fixture's `'static` bound. Without
    /// it, Rust 2024's `impl Trait` capture rules make the closure borrow
    /// `self` and the fixture cannot outlive the `Upstream` value.
    fn handler(
        &self,
        body: Bytes,
    ) -> impl Fn(&str, &str, &r9842_wire::Headers) -> (u16, Bytes) + Clone + use<> {
        let calls = Arc::clone(&self.calls);
        let status = self.status;
        move |_method, _path, _headers| {
            calls.fetch_add(1, Ordering::SeqCst);
            (status, body.clone())
        }
    }
}

async fn fixture(
    upstream: &Upstream,
    body: Bytes,
    options: ServerOptions,
    idem: Option<Arc<IdemStore>>,
) -> common::Fixture {
    start_fixture_full(upstream.handler(body), options, None, idem).await
}

/// The happy path, and the reason the plugin exists at all: the second request
/// with the same key must not reach the upstream.
#[tokio::test]
async fn a_repeated_request_is_answered_without_touching_the_upstream() {
    let body = pattern(4 * 1024);
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let fixture = fixture(
        &upstream,
        body.clone(),
        ServerOptions::default(),
        Some(idem),
    )
    .await;

    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    let flags = RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;
    let key = [0x11; 32];

    client
        .send_request(1, key, "/v1/messages", Bytes::from_static(b"prompt"), flags)
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 200);
    let (chunks, total) = client.read_to_end().await;
    assert_eq!(total, body.len() as u64);
    assert_eq!(chunks.concat(), body.to_vec());
    assert_eq!(
        upstream.calls(),
        1,
        "the first request must hit the upstream"
    );

    // Same key, same body: replay.
    client
        .send_request(2, key, "/v1/messages", Bytes::from_static(b"prompt"), flags)
        .await;
    let (status, _headers) = client.read_head().await;
    assert_eq!(status, 200, "the replayed status is the stored one");
    let (chunks, total) = client.read_to_end().await;
    assert_eq!(
        chunks.concat(),
        body.to_vec(),
        "a replay must deliver the stored bytes"
    );
    assert_eq!(total, body.len() as u64);
    assert_eq!(
        upstream.calls(),
        1,
        "a replay must not contact the upstream — that is its entire value"
    );

    fixture.server.shutdown().await.expect("shutdown");
}

/// The head is how a client learns it was served from the region.
///
/// Both directions matter, and a test that only checked the replay would pass
/// if the server marked *every* response `Replay`:
///
///  * a normal upstream response never declares `Replay` — a client that
///    trusted the byte would otherwise be told a fresh call was a replay, and
///    the health card would count replays that never happened;
///  * the replay of that same response *does* declare it.
///
/// The bytes are the stored plaintext either way (the region is
/// plaintext-only, `idem.rs`), so `Replay` adds provenance without changing
/// how the client decodes: that is the whole reason one byte can carry it.
#[tokio::test]
async fn only_a_replay_declares_the_replay_encoding() {
    let body = pattern(1024);
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let fixture = fixture(
        &upstream,
        body.clone(),
        ServerOptions::default(),
        Some(idem),
    )
    .await;

    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    let flags = RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;
    let key = [0x22; 32];

    // The first request is a fresh upstream call, so its head must not claim
    // otherwise.
    client
        .send_request(7, key, "/v1/messages", Bytes::from_static(b"prompt"), flags)
        .await;
    let (status, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(status, 200);
    assert_ne!(
        encoding,
        ResponseEncoding::Replay,
        "a response produced by the upstream is not a replay"
    );
    let (chunks, _) = client.read_to_end().await;
    assert_eq!(chunks.concat(), body.to_vec());

    // The same key again is answered from the region, and says so.
    client
        .send_request(8, key, "/v1/messages", Bytes::from_static(b"prompt"), flags)
        .await;
    let (status, _, encoding) = client.read_head_with_encoding().await;
    assert_eq!(status, 200);
    assert_eq!(
        encoding,
        ResponseEncoding::Replay,
        "a served replay must declare itself in the head — the byte is the \
         only channel a client has for this fact"
    );
    let (chunks, _) = client.read_to_end().await;
    assert_eq!(
        chunks.concat(),
        body.to_vec(),
        "the replay carries the stored plaintext, so `Replay` decodes like identity"
    );
    assert_eq!(
        upstream.calls(),
        1,
        "the second answer came from the region"
    );

    fixture.server.shutdown().await.expect("shutdown");
}

/// The maintainer's original incident: an upstream failure must never be frozen.
///
/// A stored 500 that passes the criteria would be replayed forever, and the
/// caller would retry against a permanently poisoned cache.
#[tokio::test]
async fn an_upstream_5xx_is_not_replayed() {
    let body = Bytes::from_static(b"boom");
    let upstream = Upstream::new(500);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let fixture = fixture(&upstream, body, ServerOptions::default(), Some(idem)).await;

    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    let flags = RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;
    let key = [0x22; 32];

    for request_id in 1..=2 {
        client
            .send_request(
                request_id,
                key,
                "/v1/messages",
                Bytes::from_static(b"prompt"),
                flags,
            )
            .await;
        let (status, _) = client.read_head().await;
        assert_eq!(status, 500, "the caller must see the real status");
        client.read_to_end().await;
    }

    assert_eq!(
        upstream.calls(),
        2,
        "a 5xx must go to the upstream again, never be replayed from the region"
    );

    fixture.server.shutdown().await.expect("shutdown");
}

/// A 200 with zero bytes is the "upstream said nothing" case. Replaying it
/// would hand every retry an empty body that looks like a success.
#[tokio::test]
async fn an_empty_200_is_not_replayed() {
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let fixture = fixture(
        &upstream,
        Bytes::new(),
        ServerOptions::default(),
        Some(idem),
    )
    .await;

    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    let flags = RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;

    for request_id in 1..=2 {
        client
            .send_request(
                request_id,
                [0x33; 32],
                "/v1/messages",
                Bytes::from_static(b"p"),
                flags,
            )
            .await;
        client.read_head().await;
        let (_, total) = client.read_to_end().await;
        assert_eq!(total, 0, "an empty 200 is still an empty 200");
    }

    assert_eq!(
        upstream.calls(),
        2,
        "an empty body must not be reused: the retry has to ask again"
    );

    fixture.server.shutdown().await.expect("shutdown");
}

/// Turning the plugin off must be **fully** equivalent to the previous
/// behaviour: no replay even when the entry exists and would pass the criteria.
#[tokio::test]
async fn with_the_feature_withheld_every_request_reaches_the_upstream() {
    let body = pattern(2048);
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    // A deployment running with `-no-replay`: the bit is simply not offered.
    let options = ServerOptions {
        features: Feature::AI_SSE,
        ..ServerOptions::default()
    };
    let fixture = fixture(&upstream, body, options, Some(idem)).await;

    // The client asks for replay, but the server does not offer it; the
    // intersection drops the bit and the request flag is never set.
    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    for request_id in 1..=3 {
        client
            .send_request(
                request_id,
                [0x44; 32],
                "/v1/messages",
                Bytes::from_static(b"prompt"),
                RequestFlags::RESUME_ENABLED,
            )
            .await;
        client.read_head().await;
        client.read_to_end().await;
    }

    assert_eq!(
        upstream.calls(),
        3,
        "with the plugin off every request must reach the upstream"
    );

    fixture.server.shutdown().await.expect("shutdown");
}

/// A client that did not negotiate the feature must not be served from the
/// region, even though the server has a usable entry.
///
/// Serving a client from a cache it never asked for is invisible to it: it
/// would have no way to know it did not get a fresh upstream call.
#[tokio::test]
async fn a_client_that_did_not_ask_gets_a_fresh_upstream_call() {
    let body = pattern(1024);
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let fixture = fixture(&upstream, body, ServerOptions::default(), Some(idem)).await;

    // First client populates the region, negotiating the feature.
    let mut first = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    let key = [0x55; 32];
    first
        .send_request(
            1,
            key,
            "/v1/messages",
            Bytes::from_static(b"prompt"),
            RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY,
        )
        .await;
    first.read_head().await;
    first.read_to_end().await;
    assert_eq!(upstream.calls(), 1);

    // Second client does not advertise the feature at all.
    let mut second = common::Client::connect(fixture.addr, &fixture.cert, Feature::RESUME).await;
    second
        .send_request(
            2,
            key,
            "/v1/messages",
            Bytes::from_static(b"prompt"),
            RequestFlags::RESUME_ENABLED,
        )
        .await;
    second.read_head().await;
    second.read_to_end().await;

    assert_eq!(
        upstream.calls(),
        2,
        "a client that never asked for replay must still get a fresh call"
    );

    fixture.server.shutdown().await.expect("shutdown");
}

/// Replay must survive a restart: the region is what makes a blue-green
/// handover answer a repeated request without asking the new upstream.
#[tokio::test]
async fn a_completed_response_is_replayed_after_a_restart() {
    let body = pattern(6 * 1024);
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let key = [0x66; 32];
    let flags = RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;

    let first_idem =
        Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let first = fixture(
        &upstream,
        body.clone(),
        ServerOptions::default(),
        Some(Arc::clone(&first_idem)),
    )
    .await;
    let mut client = common::Client::connect(
        first.addr,
        &first.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    client
        .send_request(1, key, "/v1/messages", Bytes::from_static(b"prompt"), flags)
        .await;
    client.read_head().await;
    client.read_to_end().await;
    drop(client);

    // The commit runs on the pump task after the response ends.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while first_idem.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!first_idem.is_empty(), "the response must be committed");
    first.server.shutdown().await.expect("shutdown");

    // Restart over the same region, with a fresh upstream counter.
    let restarted = Upstream::new(200);
    let second_idem =
        Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    assert_eq!(
        second_idem.len(),
        1,
        "the reopened region must index the entry"
    );
    let second = fixture(
        &restarted,
        body.clone(),
        ServerOptions::default(),
        Some(second_idem),
    )
    .await;

    let mut client = common::Client::connect(
        second.addr,
        &second.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    client
        .send_request(2, key, "/v1/messages", Bytes::from_static(b"prompt"), flags)
        .await;
    let (status, _) = client.read_head().await;
    assert_eq!(status, 200);
    let (chunks, total) = client.read_to_end().await;
    assert_eq!(chunks.concat(), body.to_vec());
    assert_eq!(total, body.len() as u64);
    assert_eq!(
        restarted.calls(),
        0,
        "a replayed response must not reach the new process's upstream"
    );

    second.server.shutdown().await.expect("shutdown");
}

/// The stats the panel will read: hits, rejects, and the bytes saved.
#[tokio::test]
async fn the_snapshot_reports_hits_and_savings() {
    let body = pattern(4096);
    let upstream = Upstream::new(200);
    let stats_path = tempfile::tempdir().expect("stats dir");
    let stats_file = stats_path.path().join("server-stats.json");
    let stats = Arc::new(Stats::open(None, Some(stats_file.clone())).expect("stats"));
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));

    let fixture = common::start_fixture_stats(
        upstream.handler(body.clone()),
        ServerOptions::default(),
        None,
        Some(idem),
        Arc::clone(&stats),
    )
    .await;

    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    let flags = RequestFlags::RESUME_ENABLED | RequestFlags::IDEMPOTENT_REPLAY;
    for request_id in 1..=2 {
        client
            .send_request(
                request_id,
                [0x77; 32],
                "/v1/messages",
                Bytes::from_static(b"prompt"),
                flags,
            )
            .await;
        client.read_head().await;
        client.read_to_end().await;
    }

    let Snapshot {
        replay_hits,
        replay_saved_bytes,
        ..
    } = stats.snapshot();
    assert_eq!(
        replay_hits, 1,
        "exactly one of the two requests was a replay"
    );
    assert_eq!(
        replay_saved_bytes,
        body.len() as u64,
        "the saved bytes are the stored body's length"
    );
    stats.flush_stats().expect("flush");
    let written = std::fs::read_to_string(&stats_file).expect("stats file");
    assert!(
        written.contains("\"replay\""),
        "the snapshot must carry the plugin's block: {written}"
    );
    assert!(written.contains("\"hits\": 1"), "{written}");

    fixture.server.shutdown().await.expect("shutdown");
}

/// Replay implies retention: a client that asks only for replay (no
/// `RESUME_ENABLED`) must still have its response kept, or the next identical
/// request would have nothing to replay.
///
/// This is the coupling `on_request` spells out. It cannot be tested through
/// `RESUME` (which would populate the region on its own), so the assertion is
/// that the second request is answered without an upstream call even though
/// neither request set `RESUME_ENABLED`.
#[tokio::test]
async fn replay_without_resume_enabled_still_retains_and_replays() {
    let body = pattern(2048);
    let upstream = Upstream::new(200);
    let idem_dir = tempfile::tempdir().expect("idem dir");
    let idem = Arc::new(IdemStore::open(idem_dir.path().to_path_buf(), 8 << 20).expect("idem"));
    let fixture = fixture(
        &upstream,
        body.clone(),
        ServerOptions::default(),
        Some(idem),
    )
    .await;

    let mut client = common::Client::connect(
        fixture.addr,
        &fixture.cert,
        Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY,
    )
    .await;
    // Deliberately **not** `RESUME_ENABLED`.
    let flags = RequestFlags::IDEMPOTENT_REPLAY;
    for request_id in 1..=2 {
        client
            .send_request(
                request_id,
                [0x88; 32],
                "/v1/messages",
                Bytes::from_static(b"prompt"),
                flags,
            )
            .await;
        client.read_head().await;
        let (chunks, total) = client.read_to_end().await;
        assert_eq!(total, body.len() as u64);
        assert_eq!(chunks.concat(), body.to_vec());
    }

    assert_eq!(
        upstream.calls(),
        1,
        "replay alone must retain the response, so the repeat is a hit"
    );

    fixture.server.shutdown().await.expect("shutdown");
}
