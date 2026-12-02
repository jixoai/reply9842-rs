//! Disk-backed content-addressed body history.
//!
//! The delta upload layer asks this crate for a recently sent request body to
//! use as a dcz dictionary ([`DiskHistory::pick`]). Bodies are stored on disk
//! by their BLAKE3 id; memory only holds a sketch of 64-bit block
//! fingerprints (one `u64` per aligned 4 KiB block, about 0.2% of the body
//! size). The choice is a 4 KiB block reuse ratio with a 0.5 threshold,
//! ported from the Go `internal/basefind` reference.
//!
//! # Directory layout
//!
//! ```text
//! <dir>/
//!   format                         exact bytes `r9842-history/1`
//!   <64-hex BLAKE3 id>.bin         one plaintext body per id
//! ```
//!
//! Bodies are written to a unique `<id>.<pid>.<nanos>.tmp` and renamed into
//! place; leftover temporary files are removed by [`DiskHistory::open`].
//! Cleanup only touches names this crate owns: the format marker, `.bin` files
//! whose stem is exactly 64 lowercase hex digits, and `.tmp` files named
//! `<64-hex>.<pid>.<nanos>.tmp` (or the bare `<64-hex>.tmp`). Foreign files are
//! never deleted.
//!
//! A missing or different format marker makes `open` wipe the owned files and
//! recreate the directory: history is a cache, never data to migrate.
//!
//! # Retention
//!
//! Bodies smaller than 4 KiB are not stored (they cannot cover one block) but
//! their id is still returned. Retention is FIFO under a hard byte budget:
//! remembering a body that overflows the budget deletes the oldest bodies, and
//! a body larger than the whole budget is not retained either. `open` sorts the
//! existing bodies by modification time (newest first) and keeps the newest
//! prefix that fits, deleting the rest.
//!
//! # Locking and I/O
//!
//! All methods take `&self`; the type is `Send + Sync`. `pick` snapshots the
//! candidate list under the lock, computes the request fingerprints and scans
//! with no lock held, and reads at most one body from disk outside the lock
//! (after a ratio hit). A body that vanished, was truncated or was replaced is
//! skipped in favour of the next older candidate.
//!
//! # Errors
//!
//! Only [`DiskHistory::open`] reports errors ([`HistoryError`]). `remember`,
//! `pick` and `forget` treat the history as a best-effort cache: a failed body
//! write is not retained, a failed read drops the candidate for this call, and
//! a failed unlink still removes the in-memory entry.
#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod error;
mod naming;
mod sketch;
mod store;

pub use error::HistoryError;
pub use store::{DiskHistory, PickedBase};
