//! Wire protocol v3 for reply9842.
//!
//! See `docs/wire-v3.md` at the repository root for the normative byte layout.
//!
//! This crate performs no I/O and has no async runtime. It owns:
//! - frame encoding/decoding (`Frame`, `FrameType`)
//! - request/response/hello/resume payloads
//! - header-block encoding
//! - protocol error codes and error type
