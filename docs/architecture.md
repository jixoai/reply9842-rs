# Architecture

`reply9842-rs` is an independent Rust implementation of the reply9842 tunnel.
The Go implementation is a behavioral reference only; the wire protocol is
independently versioned (`docs/wire-v3.md`) and is not required to interoperate
with Go v1/v2 deployments.

## Goals

1. A **small, embeddable kernel**: a library crate that can be linked into other
   Rust projects (and later exposed through a C ABI / UniFFI) without dragging
   in a GUI, an updater, a settings file, launchd integration or a stats UI.
2. **Feature-gated acceleration.** The AI-SSE optimizations are optional
   layers, not the core. A plain deployment gets a clean streaming tunnel proxy;
   AI workloads opt into delta upload, resume and downlink compression.
3. **Boring, explicit state machines.** Every byte that crosses the wire or the
   disk is specified and tested. No hidden goroutines/loops; no polling where a
   notification will do.

## Crates

| crate | responsibility | must not depend on |
|---|---|---|
| `r9842-wire` | frame/meta types, encode/decode, error codes, HELLO negotiation | tokio, I/O, zstd |
| `r9842-codec` | zstd framing, dcz2, BLAKE3/SHA-256 identity helpers | sockets, frames |
| `r9842-transport` | TCP+TLS, optional QUIC, ALPN, proxy CONNECT/SOCKS5, source binding | downstream HTTP serving logic |
| `r9842-client` | local HTTP/1.1 proxy, request pipeline, resume state machine, history, route scoring, events | GUI, settings files, update |
| `r9842-server` | upstream forwarding, dictionary store, response spool, resume/replay | GUI, CLI defaults |
| `r9842-conformance` | golden vectors, scripted client/server harness, fuzzing entry points | — |
| `r9842-cli` | thin binary wiring config → kernel | — |

Dependency direction is strictly one-way:

```
wire ← codec
wire ← transport? (transport is wire-agnostic)
wire + codec + transport ← client/server
client/server + wire + codec ← conformance
all ← cli
```

`r9842-wire` performs no I/O and has no async runtime. This makes the contract
cheap to fuzz and reuse from other runtimes.

## Features

Compile-time Cargo features decide what code exists; runtime config decides what
is enabled for a given request. Both are needed: an embedder that never wants
delta should not pay for zstd/blake3/history code, and an operator may want the
feature compiled in but disabled for a route.

| Cargo feature | default | includes | purpose |
|---|---|---|---|
| `ai-sse` | yes | `delta`, `resume`, `downlink-zstd` | umbrella for AI-SSE optimizations |
| `delta` | via umbrella | `r9842-codec/dcz2` | uplink base/delta encoding + history store |
| `resume` | via umbrella | spool/resume state machine | retain responses, byte-offset/SSE resume, idempotent replay |
| `downlink-zstd` | via umbrella | `r9842-codec/zstd` | streaming response compression |
| `quic` | yes | `quinn`, `rustls` QUIC | optional transport |
| `proxy-dial` | yes | HTTP CONNECT + SOCKS5 dialers | outbound through an airport/local proxy |
| `bind-source` | yes | source-address binding + custom DNS | survive TUN fake-IP hijacking |
| `server` | no | `r9842-server` | build the server; client-only embedders skip it |

Runtime switches use the same names with `off | on`:

- `on`: always enable the layer.
- `off`: never enable it, regardless of traffic shape.

Defaults are per layer: `replay` is on by default and `delta`/`downlink` are
off; the CLI passes `-resume on` so its previous default is preserved. The old
`auto` position and its never-shipped traffic classifier were removed in #18
(`auto` meant off for downlink and on for replay, which was the ambiguity).

The core proxy (framing, auth, routing, streaming) is always present and does
not depend on any AI-SSE feature.

## Kernel boundary

The client kernel is a state machine plus four injected dependencies:

```rust
trait HistoryStore { fn remember(&self, body: &[u8]) -> BaseId;
                     fn pick(&self, body: &[u8]) -> Option<PickedBase>;
                     fn forget(&self, id: BaseId); }
trait EventSink    { fn emit(&self, event: Event); }
trait RoutePolicy  { fn pick(&self, request: &RequestMeta) -> RouteId;
                     fn observe(&self, route: RouteId, result: &Outcome); }
trait Clock        { fn now(&self) -> Instant; }
```

Host applications provide implementations. The default CLI ships disk-backed
history and JSONL events, but neither is required by the kernel. The server has
the same shape for its dictionary store and response spool.

No kernel type contains a home directory, a log path, a LaunchAgent or a GUI
concept.

## Request pipeline

```
downstream HTTP
  → request normalizer (method/path/headers, body buffering under limit)
  → route picker
  → [delta layer] choose base, encode dcz2
  → transport session (HELLO once, one request in flight)
  → server
      → base lookup / decode / integrity check
      → upstream HTTP
      → [downlink-zstd layer] compress + flush policy
      → [resume layer] spool + retention
  → client response pump
      → [downlink-zstd layer] decode
      → [resume layer] track plaintext offset + last SSE event id
  → downstream HTTP (flush per chunk)
```

Layers are traits/middlewares over a `RequestExchange`/`ResponseStream` pair;
turning a layer off removes the code path entirely (compile-time) or bypasses it
(runtime). The response pump never buffers a whole response; it forwards chunks
and flushes per the protocol's 4 KiB / 200 ms policy.

### Resume state machine

```
Idle → RequestSent → HeadReady → Streaming → Completed
                         │           │
                         │           ├─ tunnel error → Reconnecting → (ResumeInfo | DeltaMiss)
                         │           │        ResumeInfo → Streaming (from plaintext offset)
                         │           │        DeltaMiss → re-issue full REQUEST (same idem_key)
                         │           └─ downstream gone → CANCEL(keep_upstream = resume enabled)
                         └─ ERROR / FrameDone
```

Key invariants:

- The client tracks **plaintext bytes written downstream**, not bytes received
  from the tunnel.
- A response without `RESPONSE_END` is never reported as complete.
- A resume never appends duplicate bytes: the server replays from the exact
  offset the client already delivered.
- Completed but non-reusable responses (non-2xx, empty, upstream error) are
  discarded and re-executed on the next identical request; failures are never
  frozen.

## On-disk state

All persistent state is a cache and may be discarded:

- Client history: content-addressed bodies + in-memory fingerprints. A format
  marker (`version` file) makes a Rust client wipe a foreign/older directory
  instead of misreading it.
- Server dictionary store: content-addressed base bodies.
- Server response spool: plaintext-at-rest by default (v3 decision). This makes
  resume a simple `pread` from a plaintext offset and removes the compressed
  cursor complexity of the Go server. A future `spool-compressed` feature may
  trade disk for bytes if benchmarks justify it; it is not part of v3.

The engine never interprets another implementation's cache files. A version
mismatch means "delete and rebuild", not "migrate".

## Security

- Tunnel auth is mandatory by default (token in `HELLO`, constant-time compare).
  `auth_mode=0` exists for loopback/trusted deployments and logs a warning.
- The server strips hop-by-hop headers, owns `Host`/framing, and never lets a
  client choose an arbitrary upstream host.
- TLS verification is on by default; `insecure` is an explicit per-route option.
- Proxy credentials and auth tokens are never logged.

## GUI host (future): nsh

The kernel stays GUI-agnostic. The Rust-version desktop app is planned as an
[nsh](https://github.com/nsh-org/nsh) app created with the `mixed` template:

```
apps/gui/                 nsh app (excluded from the kernel Cargo workspace)
  App.tsx                 UI
  nsh.json                "dependencies": ext/gui-native (path)
  ext/gui-native/         Rust crate that depends on r9842-client by path
```

- The Rust extension crate owns a `ClientHandle`: `start(config, event_sink)`,
  `stop()`, `snapshot()`; events flow to TSX through typed IPC.
- The UI (charts, settings, tray/menu, start/stop) lives in TSX/AppKit host,
  not in the kernel.
- `nsh package` / `nsh update-manifest` handle distribution and signing; the
  kernel repo does not ship GUI packaging.
- Because nsh's Rust side may not run on tokio, the kernel exposes both an
  async API and a runtime-owning `spawn` API (dedicated tokio runtime/thread)
  that is safe to call from a host event loop.

This gives one process, one binary, no IPC between UI and kernel—the same
property the current Go + mygo app has, without coupling the kernel to a UI
framework.

## Out of scope (for the kernel)

GUI, tray, auto-update, npm packaging, LaunchAgent/Windows service management,
and stats rendering. Those live in host applications that depend on the kernel.
