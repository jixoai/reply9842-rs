# Phase 1 contracts: session, history, client

Status: **normative for Phase 1 crate APIs**. The wire protocol is
`docs/wire-v3.md`; this file fixes the Rust-internal boundaries so the crates
can be built in parallel without renegotiating APIs.

## Dependency graph

```
r9842-wire ──┐
r9842-codec ─┼─→ r9842-session ──┐
r9842-transport ┘                 ├─→ r9842-client
r9842-history ────────────────────┘
```

- `r9842-session` owns tunnel framing, HELLO, one-request-at-a-time exchange,
  response streaming, resume frames, PING/PONG.
- `r9842-history` owns the content-addressed base history (disk bodies +
  in-memory fingerprints). It knows nothing about HTTP or sessions.
- `r9842-client` owns the local HTTP listener, request normalization, route
  policy, feature gating, resume orchestration and events.

## r9842-history

```rust
pub struct DiskHistory;

impl DiskHistory {
    /// Opens (or creates) the history directory. A `format` file with
    /// `r9842-history/1` is required; a foreign or older marker means the
    /// directory is wiped and recreated (it is only a cache).
    pub fn open(dir: PathBuf, budget_bytes: u64) -> Result<Self, HistoryError>;

    /// Stores a body and returns its BLAKE3 id. Bodies smaller than 4 KiB are
    /// ignored (they never make a useful dictionary) and return the id anyway.
    pub fn remember(&self, body: &[u8]) -> BaseId;

    /// Picks the newest candidate whose 4 KiB block reuse ratio is >= 0.5 and
    /// whose body can be loaded from disk. Returns the base id, the plaintext
    /// body and the reused byte count (for route estimation).
    pub fn pick(&self, body: &[u8]) -> Option<PickedBase>;

    /// Drops a candidate (used when the server reports DELTA_MISS).
    pub fn forget(&self, id: &BaseId) -> bool;

    pub fn len(&self) -> usize;
    pub fn bytes(&self) -> u64;
}

pub struct PickedBase {
    pub id: BaseId,
    pub body: Vec<u8>,
    pub reused_bytes: usize,
}
```

Semantics to port from the Go `internal/basefind` reference:

- block size 4 KiB, miss step 1 KiB, `minReuseRatio = 0.5`;
- FIFO history by byte budget; eviction deletes the body file;
- body files named by the 64-hex BLAKE3 id, written atomically (unique tmp +
  rename); cleanup only touches names this crate owns;
- in-memory sketch is 64-bit window hashes (no need to match Go's `maphash`
  values; they are local-only);
- `open` rebuilds the index from filenames + file sizes, drops/repairs unknown
  files, and enforces the budget at startup.

The API is **synchronous** (std::fs). The client wraps `pick`/`remember` in
`tokio::task::spawn_blocking`. Do not hold a lock while reading a body;
`pick` copies the candidate list, scans fingerprints, then reads at most one
body outside the lock.

## r9842-session

```rust
pub struct SessionConfig {
    pub auth_token: Option<Vec<u8>>,
    pub features: Feature,        // what the client supports
    pub max_frame: u32,           // default DEFAULT_MAX_FRAME
    pub client_name: String,      // e.g. "r9842-client/0.1.0"
    pub head_timeout: Duration,   // default 120 s
}

pub struct Session<S> { /* owns the framed stream */ }

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Session<S> {
    /// Sends HELLO (protocol 3), reads HELLO_ACK, stores the negotiated
    /// feature set. Rejects auth failures and version mismatches.
    pub async fn handshake(stream: S, cfg: SessionConfig) -> Result<Self, SessionError>;

    pub fn features(&self) -> Feature;      // negotiated intersection
    pub fn max_frame(&self) -> u32;

    /// Sends REQUEST and returns a reader. `DeltaMiss` is surfaced as
    /// `SessionError::DeltaMiss { request_id, idem_key }` *before* any
    /// response head; the caller may re-issue the same logical request.
    pub async fn request(&mut self, spec: RequestSpec) -> Result<ResponseReader<'_, S>, SessionError>;

    /// Sends RESUME and reads RESUME_INFO or DELTA_MISS.
    pub async fn resume(&mut self, spec: ResumeSpec) -> Result<ResumeOutcome<'_, S>, SessionError>;

    /// Sends CANCEL (keep_upstream = resume retention requested or not).
    pub async fn cancel(&mut self, request_id: u64, keep_upstream: bool) -> Result<(), SessionError>;

    pub async fn ping(&mut self, nonce: u64) -> Result<u64, SessionError>;
}

pub struct RequestSpec {
    pub request_id: u64,
    pub idem_key: [u8; 32],
    pub result_id: [u8; 32],
    pub base_id: Option<[u8; 32]>,
    pub encoding: RequestEncoding,   // Identity | Zstd | Dcz2
    pub method: String,
    pub path: String,
    pub headers: Headers,
    pub body: Bytes,                 // already encoded
    pub flags: RequestFlags,
}

pub struct ResponseReader<'a, S> { /* borrows the session */ }

impl ResponseReader<'_, S> {
    /// Waits for the response head (bounded by `head_timeout`). Error frames
    /// become `SessionError::Remote(ErrorFrame)`.
    pub async fn head(&mut self) -> Result<&ResponseHead, SessionError>;
    pub fn status(&self) -> u16;
    pub fn headers(&self) -> &Headers;
    pub fn encoding(&self) -> ResponseEncoding;

    /// Next plaintext chunk (compressed chunks are decoded here when
    /// `encoding=1`, using codec's streaming decoder with the window limit).
    /// `None` means RESPONSE_END. PING frames are answered transparently.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, SessionError>;

    /// Bytes of plaintext produced so far (resume offset authority).
    pub fn plaintext_written(&self) -> u64;
    /// Last SSE event id seen in the stream (empty when none).
    pub fn last_event_id(&self) -> &str;
}
```

`SessionError` variants at minimum:

- `Io`, `Frame` (decode), `Protocol` (unexpected frame type),
- `Remote(ErrorFrame)` — request-level or connection-level `ERROR` frame,
- `DeltaMiss { request_id, idem_key }` — not a failure; caller re-issues,
- `ResumeMiss { request_id }`,
- `AuthFailed`, `UnsupportedFeature`, `Timeouts { phase }`.

Rules:

- one request in flight per session; a second `request` while a reader is alive
  is a local error (`SessionBusy`);
- `next_chunk` must be cancellation-safe from the caller's perspective (the
  client may drop the future on downstream disconnect; the session is then
  unusable and must be closed — document this);
- `ResponseReader` borrows `&mut Session`, so the borrow checker prevents two
  readers;
- headers are filtered for hop-by-hop only in `r9842-client`, not here.

## r9842-client (Phase 1 core, features wired later)

```rust
pub struct Config {
    pub listen: SocketAddr,
    pub server: String,            // host:port
    pub server_name: Option<String>,
    pub auth_token: Option<Vec<u8>>,
    pub transport: TransportKind,  // Auto | Tcp | Quic
    pub features: FeaturePolicy,   // per-layer Off | On
    pub history_dir: PathBuf,
    pub history_bytes: u64,
    pub routes: Vec<RouteConfig>,
    pub secrets: Arc<dyn Fn() -> Option<Vec<u8>>>,
}

pub trait EventSink: Send + Sync {
    fn emit(&self, event: Event);
}

pub struct Client;
impl Client {
    pub async fn start(cfg: Config, sink: Arc<dyn EventSink>) -> Result<ClientHandle, ClientError>;
}

pub struct ClientHandle { /* listener task + shutdown */ }
impl ClientHandle {
    pub fn local_addr(&self) -> SocketAddr;
    pub async fn shutdown(self);
}
```

Phase 1 scope for `r9842-client`:

- HTTP/1.1 listener (hyper), one tunnel request per downstream request;
- request normalization: buffer the request body under a limit, copy headers,
  reject absolute-form/Host spoofing, strip hop-by-hop;
- route policy: ordered routes, per-request pick, failure down-weighting,
  connection pools per route;
- plain streaming (identity encoding) end to end;
- resume state machine: track plaintext bytes written downstream + last SSE
  event id, reconnect on the **recorded route first and then the other tunnel
  routes** (a cut path must not make a healthy alternate useless), `RESUME`,
  `DELTA_MISS` → one full re-issue with the same idem key, downstream-gone →
  `CANCEL`;
- `EventSink` events: `Started`, `Headed`, `Bytes`, `Completed`, `Failed`,
  `Resumed`, `DeltaMiss`, `RouteChanged`;
- feature policy plumbing: `Off` bypasses the layer, `On` always enables it.
  The old `Auto` position was removed in #18; configuration files still
  deserialize it to each layer's old effective value.
- `tokio` runtime ownership: expose both `async fn start` and a
  `spawn(cfg, sink) -> ClientHandle` that creates its own runtime on a
  dedicated thread (for nsh/Go hosts).

## Gates

Per crate:

```
cargo fmt --all --check
cargo clippy -p <crate> --all-targets --all-features -- -D warnings
cargo test -p <crate> --all-features
```

Workspace-wide after integration:

```
cargo test --workspace --all-features
cargo test --workspace --no-default-features
```

## Non-goals in Phase 1

- no server crate, no spool/dictionary persistence;
- no QUIC-mode reconnect logic beyond what transport provides;
- no GUI/nsh app, no updater, no on-disk settings file (host-provided config);
- no fuzzing (Phase 2 conformance).
