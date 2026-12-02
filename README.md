# reply9842-rs

Rust implementation of the reply9842 streaming acceleration tunnel.

This is an **independent implementation** with its own wire protocol
(`reply9842/3`). It is not required to interoperate with the Go `reply9842`
v1/v2 protocols.

## Why

The kernel is designed to be embedded into other projects:

- a plain, fast streaming tunnel proxy with connection pooling and routing;
- optional **AI-SSE** acceleration layers (uplink delta, resume/replay,
  downlink zstd), enabled by default but switchable off at compile time or
  runtime;
- no GUI, updater, settings-file or platform-service code in the kernel crates.

## Layout

```
crates/r9842-wire        frame/meta types, encode/decode, error codes
crates/r9842-codec       zstd framing, dcz2, BLAKE3/SHA-256 helpers
crates/r9842-transport   TCP+TLS, QUIC, ALPN, proxy dialers
crates/r9842-client      local HTTP proxy, pipeline, resume, history       (next)
crates/r9842-server      upstream forwarding, stores, spool                (later)
crates/r9842-conformance golden vectors, scripted harness                  (next)
apps/gui                 nsh desktop app (TSX + Rust extension)            (later)
```

Normative documents:

- [`docs/wire-v3.md`](docs/wire-v3.md) — byte-level protocol
- [`docs/architecture.md`](docs/architecture.md) — crates, features, state machines

## Status

Phase 0: workspace bootstrap, wire spec, wire/codec/transport crates.
The Go implementation in `jixoai/reply9842` remains the production deployment
until the Rust client passes its conformance and soak tests.

## License

MIT
