//! Production wire-v3 relay server.
//!
//! # What this crate is
//!
//! [`r9842-testserver`] is a scripted test double: no dictionary, no spool, no
//! idempotent replay. It answers `DELTA_MISS` to every dcz2 request
//! *by design*, so a client's delta layer can never engage against it.
//!
//! This crate is the production counterpart. The delta path is the reason it
//! exists: a client compresses an uplink body against a previously sent base,
//! and the server must be able to resolve that base again.
//!
//! # Delta round trip
//!
//! ```text
//! client                                    server
//!   │  REQUEST { base_id: Some(b), body: dcz2 }
//!   │────────────────────────────────────────────►
//!   │                            Dictionary::get(b) ──► plaintext base
//!   │                            decode_dcz2(body, base)
//!   │                              └─ verifies SHA-256(base) from the header
//!   │                            Dictionary::insert(plaintext)  ← next base
//!   │  RESPONSE_HEAD ◄──────────────────────────────
//! ```
//!
//! Two identities appear here and they are **not** interchangeable:
//!
//! * `BaseId` — BLAKE3-256 of the base body. Carried in the `REQUEST` frame's
//!   `base_id` field, and the key of [`dictionary::Dictionary`].
//! * `DictSha` — SHA-256 of the base body. Carried in the dcz2 header, checked
//!   by [`r9842_codec::decode_dcz2`] to prove the resolved base is the exact
//!   dictionary the client compressed against.
//!
//! A server that keyed the dictionary by `DictSha` would work for encoding but
//! could not look a base up from the frame alone.
//!
//! # Status
//!
//! Phase 1: the dictionary and the dcz2 decision it drives. Streaming spool,
//! idempotent replay and multi-route upstream forwarding follow.
//!
//! [`r9842-testserver`]: https://docs.rs/r9842-testserver

pub mod cli;
pub mod dictionary;

#[cfg(test)]
mod dictionary_tests;

pub use dictionary::Dictionary;
