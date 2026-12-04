//! Async frame reader/writer and session plumbing over `r9842-wire`.
//!
//! This crate owns tunnel framing, the HELLO exchange, one-request-at-a-time
//! exchange, response streaming, resume frames and PING/PONG. It performs no
//! routing, no history handling, no header filtering and no HTTP serving; those
//! live in `r9842-client`.
//!
//! # Lifecycle
//!
//! A [`Session`] wraps one byte stream (a TLS-over-TCP connection or one QUIC
//! bidirectional stream) and is driven by:
//!
//! 1. [`Session::handshake`] — sends `HELLO` (protocol 3) and processes
//!    `HELLO_ACK`.
//! 2. [`Session::request`] — sends `REQUEST` and returns a
//!    [`ResponseReader`] that owns the head.
//! 3. [`ResponseReader::next_chunk`] — yields plaintext chunks until
//!    `RESPONSE_END`.
//! 4. [`Session::resume`] — sends `RESUME` after a disconnect and returns a
//!    reader for the continued stream.
//! 5. [`Session::cancel`] / [`Session::ping`] — control frames.
//!
//! # One reader at a time
//!
//! [`Session::request`] and [`Session::resume`] return a reader that borrows
//! the session mutably, so the borrow checker rejects a second concurrent
//! reader at compile time. There is no runtime lock and no `SessionBusy` race
//! inside safe code; the [`SessionError::SessionBusy`] variant exists for
//! callers that wrap the session in their own state machine.
//!
//! # Cancellation safety
//!
//! Frame reads are buffered inside the session, so dropping a read future
//! (for example a `tokio::time::timeout` around [`ResponseReader::next_chunk`])
//! does not lose bytes: the next read continues from the buffered prefix.
//! However:
//!
//! - dropping a [`ResponseReader`] mid-response, or cancelling
//!   [`Session::request`] / [`Session::resume`] while a response is pending,
//!   leaves the protocol state unknown: the session must be closed (prefer
//!   [`Session::cancel`] first when the request id is known);
//! - if a future is cancelled during a frame write, the stream may hold a
//!   partial frame. The session then reports [`SessionError::Unusable`] from
//!   every later operation.
//!
//! # PING/PONG
//!
//! `PING` frames received while waiting for a head or a chunk are answered
//! transparently and `PONG` frames are ignored. [`Session::ping`] is only
//! allowed while the session is idle (no reader alive); a frame other than
//! `PONG`/`PING` while waiting for the reply is a protocol violation.
//!
//! # Timeouts
//!
//! Only head-like waits are bounded by [`SessionConfig::head_timeout`]: the
//! `RESPONSE_HEAD` (or `RESUME_INFO`) and the `PONG` reply. Chunk waits are
//! unbounded because SSE responses may legitimately stay silent for minutes;
//! wrap them in an outer timeout if needed.
//!
//! # Response compression
//!
//! When `RESPONSE_HEAD.encoding=1`, chunk payloads are concatenated into one
//! zstd stream and decoded incrementally with
//! [`r9842_codec::StreamDecoder`] (window log ≤ 27). Compressed bytes are
//! bridged into the synchronous decoder through an owned feed; no runtime lock
//! serializes readers.
//!
//! If the head declares `body_len`, the reader fails with a protocol error as
//! soon as more plaintext than declared is produced. An unknown `body_len`
//! (`-1`, streaming) declares no length, so the protocol's
//! `DEFAULT_MAX_RESPONSE_BYTES` ceiling applies instead: a response that
//! crosses it is aborted, not silently truncated at the ceiling. Long SSE
//! responses are legitimate, but only up to that bound. The zstd window limit
//! separately bounds decoder memory.
//!
//! # SSE event ids
//!
//! Plaintext is scanned for `id:` fields as `text/event-stream` frames arrive.
//! The value is everything after `id:` up to the line end (one optional SP is
//! stripped), and the last `id` field seen wins, so a multi-line event yields
//! its final id. The last id is exposed through
//! [`ResponseReader::last_event_id`] for [`Session::resume`].
//!
//! # Resumed offsets
//!
//! [`ResponseReader::plaintext_written`] starts at zero for a fresh request and
//! at [`ResumeSpec::from`] for a resumed stream, so it is directly usable as
//! the next resume offset. If a server refines the offset using `event_id`
//! (allowed by `docs/wire-v3.md` §4.9), the local count cannot observe that
//! jump; the caller's downstream byte count stays authoritative.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod error;
mod feed;
mod reader;
mod session;
mod sse;
mod types;

pub use config::SessionConfig;
pub use error::SessionError;
pub use reader::ResponseReader;
pub use session::Session;
pub use types::{Negotiated, RequestSpec, ResumeOutcome, ResumeSpec};

pub use r9842_wire::{
    DEFAULT_MAX_FRAME, DEFAULT_MAX_REQUEST_BYTES, DEFAULT_RESUME_TTL_SECS, Feature,
    RequestEncoding, RequestFlags, ResponseEncoding, ResumeFlags,
};

// `Session` is generic over the stream; a `Debug` impl keeps `Result` panics
// readable in tests and callers without requiring `S: Debug`.
impl<S> std::fmt::Debug for Session<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("negotiated", &self.negotiated)
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}
