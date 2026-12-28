//! Idempotent replay: may a stored response be served to a repeated request?
//!
//! # What this decides, and what it deliberately does not
//!
//! A repeated `REQUEST` with the same `idem_key` may be answered from the
//! idempotency region instead of re-running the upstream call. That saves one
//! upstream round trip (the expensive part of a retry) but it is also the most
//! dangerous thing this server can do: **a wrong stored response is worse than
//! no replay at all**, because the caller gets a plausible-looking answer and
//! never learns it was stale.
//!
//! So the question this module answers is not "is there something stored under
//! this key" — that is a hash-table lookup — but "is the thing stored under
//! this key *a correct response*".
//!
//! # Relation to the Go implementation
//!
//! The Go server's `Entry.Reusable()` (`internal/spool/spool.go:855`) is the
//! ancestor of [`judge`] and the criteria here match it, with corrections:
//!
//! | criterion | Go | here |
//! |---|---|---|
//! | upstream finished | `complete` | [`Meta::final_`] |
//! | status is 2xx | `headSet && (200..300)` | `(200..300).contains(status)` |
//! | body not empty | `written > 0` | `body_len > 0` |
//! | not cancelled | implicit | [`LiveEntry`] check |
//! | no upstream error | `err != nil` | [`LiveEntry`] check |
//!
//! Three Go behaviours are **not** copied:
//!
//! 1. **`complete` is not persisted truthfully.** `hydrateOne` sets
//!    `complete: true` for every entry it finds on disk
//!    (`spool.go:1487`, "重启后不知上游状态，保守标记 Complete"). Rust
//!    persists `Meta::final_` at commit time, so [`judge`] can require it
//!    instead of assuming it. An entry whose sidecar says the upstream never
//!    finished can no longer be replayed after a restart.
//! 2. **A rejected entry is not evicted.** Go's `MarkUncacheable` only sets a
//!    flag (`spool.go:871`); `Reusable` consults it, but the body stays in the
//!    region until LRU eviction, occupying a budget meant for replayable
//!    responses. Worse, the flag is only set for `>= 400` — a 3xx is rejected
//!    by `Reusable` yet never marked, so it lingers with no record of why. Here
//!    a rejection removes the entry (`session::on_request`), which is what
//!    frees the budget and stops the next identical request from re-reading and
//!    re-rejecting the same dead body.
//! 3. **`callerKeyId` is taken from the client.** Go's key comment claims a
//!    cross-user isolation guarantee (`key.go:10-11`), but the server trusts
//!    the `idem_key` the client sends (`main.go:421`) and `RESUME` looks it up
//!    verbatim (`main.go:838`). Neither side checks that the key was derived
//!    from *this* connection's credential. Rust inherits the same shape: the
//!    session layer has an anonymous `auth_mode` today
//!    (`session.rs`, `HelloAck { auth_mode: Anonymous }`), so there is nothing
//!    to check against yet. **This is a known limitation, not a solved
//!    invariant**: whoever knows a `idem_key` can replay its response. Fixing
//!    it needs server-side credential binding (`auth_mode`), which is a
//!    separate change.
//!
//! # The "AI specification" question
//!
//! The maintainer asked for replay to be gated on "whether the response is correct,
//! as judged by an AI-aware specification", not merely on transport success.
//! **The Go repository contains no such check.** `message_stop`,
//! `finish_reason`, `stop_reason`, `end_turn`, `[DONE]`, `content_block_stop`
//! and `event: error` appear zero times in it (verified by grep over the whole
//! tree). The only SSE-aware code is `idem.StreamRequested()`
//! (`internal/idem/key.go:100-110`), a `strings.Contains(body, "\"stream\":true")`
//! probe with **no caller anywhere** — dead code. So stream awareness was
//! considered and never wired into the criteria.
//!
//! Consequently Go's criteria (and these) catch transport-level failure only:
//!
//! * **caught**: upstream unreachable, non-2xx, empty body, truncated body
//!   (Go's `net/http` turns a short `Content-Length` read and an unterminated
//!   chunked body into `io.ErrUnexpectedEOF`, so the pump's `Finish(err)` sees
//!   it), client cancellation;
//! * **not caught**: `200` whose body is `{"error": …}` (a rate limit or
//!   overload rendered as JSON), and `200` whose SSE stream was closed cleanly
//!   but without a terminal event (`message_stop` / `[DONE]`), which is exactly
//!   a semantic truncation.
//!
//! P1 therefore ships **structural** criteria only. Adding semantic checks
//! means choosing a set of terminal markers per API dialect, and a false
//! rejection silently disables the optimization for valid traffic — that is a
//! design decision for the maintainer, tracked as a separate discussion rather than
//! guessed at here. [`ReplayReject`] names the reasons so a future semantic
//! judge can be added without changing the call sites.

use crate::idem::Meta;

/// Why a stored response was **not** replayed.
///
/// Every variant is a decision the server made about a *found* entry. "No
/// entry at all" is not a rejection — it is a miss, and the request simply
/// goes to the upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayReject {
    /// The sidecar says the upstream never finished writing this response.
    ///
    /// Go cannot detect this after a restart (`hydrateOne` marks every entry
    /// complete); Rust persists the flag, so it can.
    Incomplete,
    /// The upstream's status was outside `200..300`, including `0` (no head).
    ///
    /// 3xx belongs here. Go's `Reusable` rejects 3xx but `MarkUncacheable` does
    /// not mark it, so the entry lingers; rejecting at replay time and evicting
    /// covers both.
    NonSuccess(u16),
    /// The upstream produced no bytes. A `200` with an empty body is the
    /// canonical "the upstream was broken but said nothing" case.
    EmptyBody,
    /// The client cancelled this exchange, so the stored bytes are a prefix the
    /// caller explicitly walked away from.
    Canceled,
    /// The upstream ended in error; the stored prefix is truncated.
    UpstreamError,
}

impl ReplayReject {
    /// Lower-case name used in counters and log lines.
    ///
    /// Stable strings, not a `Debug` format: an operator greps for these.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::NonSuccess(_) => "non-2xx",
            Self::EmptyBody => "empty-body",
            Self::Canceled => "canceled",
            Self::UpstreamError => "upstream-error",
        }
    }
}

/// The state of a stored entry that is **still in this process**, if any.
///
/// A committed entry read back from the disk region has no live state — its
/// sidecar is the only evidence, and [`judge`] reads it directly. But an entry
/// that some connection is still producing carries two facts the sidecar never
/// records: whether the client cancelled, and whether the upstream failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LiveState {
    /// The client sent `CANCEL` for this exchange.
    pub canceled: bool,
    /// The upstream ended in error.
    pub upstream_error: bool,
}

/// Whether `meta` describes a response that may be replayed.
///
/// `live` is [`LiveState::default`] for a committed on-disk entry: the disk
/// region only receives bodies at a clean upstream end, so both flags are
/// already false by construction.
///
/// No `#[must_use]`: `Result` already carries it, and a second attribute would
/// only duplicate the lint.
pub fn judge(meta: &Meta, live: LiveState) -> Result<(), ReplayReject> {
    // Order matters for diagnostics: the most explanatory reason wins. A
    // cancelled 500 is reported as `canceled`, not `non-2xx`, because the
    // cancellation is the more actionable fact.
    if live.canceled {
        return Err(ReplayReject::Canceled);
    }
    if live.upstream_error {
        return Err(ReplayReject::UpstreamError);
    }
    if !meta.final_ {
        return Err(ReplayReject::Incomplete);
    }
    if !(200..300).contains(&meta.status) {
        return Err(ReplayReject::NonSuccess(meta.status));
    }
    if meta.body_len == 0 {
        return Err(ReplayReject::EmptyBody);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(status: u16, body_len: u64, final_: bool) -> Meta {
        Meta {
            idem_key: "00".repeat(32),
            status,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body_len,
            final_,
            created_at: 0,
        }
    }

    #[test]
    fn a_completed_2xx_with_a_body_is_replayable() {
        assert_eq!(judge(&meta(200, 7, true), LiveState::default()), Ok(()));
        assert_eq!(judge(&meta(204, 1, true), LiveState::default()), Ok(()));
        assert_eq!(judge(&meta(299, 1, true), LiveState::default()), Ok(()));
    }

    #[test]
    fn non_2xx_is_rejected_including_3xx() {
        // Go rejects 3xx through `Reusable` but never marks it uncacheable, so
        // the body lingers. Here the reason is recorded and the entry removed.
        for status in [0, 100, 199, 300, 302, 400, 404, 429, 500, 502, 503] {
            assert_eq!(
                judge(&meta(status, 100, true), LiveState::default()),
                Err(ReplayReject::NonSuccess(status)),
                "status {status} must not be replayed"
            );
        }
    }

    #[test]
    fn an_empty_body_is_rejected() {
        // A 200 with 0 bytes is the "upstream said nothing" case the Go
        // `Reusable` check exists for.
        assert_eq!(
            judge(&meta(200, 0, true), LiveState::default()),
            Err(ReplayReject::EmptyBody)
        );
    }

    #[test]
    fn an_incomplete_entry_is_rejected() {
        // The fact Go cannot check after a restart (it marks every hydrated
        // entry complete).
        assert_eq!(
            judge(&meta(200, 100, false), LiveState::default()),
            Err(ReplayReject::Incomplete)
        );
    }

    #[test]
    fn cancellation_and_upstream_error_win_over_status() {
        // More actionable reason first: a cancelled 500 is "canceled".
        let live = LiveState {
            canceled: true,
            upstream_error: false,
        };
        assert_eq!(
            judge(&meta(500, 10, true), live),
            Err(ReplayReject::Canceled)
        );
        let live = LiveState {
            canceled: false,
            upstream_error: true,
        };
        assert_eq!(
            judge(&meta(200, 10, true), live),
            Err(ReplayReject::UpstreamError)
        );
    }

    #[test]
    fn reason_names_are_stable() {
        for (reason, name) in [
            (ReplayReject::Incomplete, "incomplete"),
            (ReplayReject::NonSuccess(500), "non-2xx"),
            (ReplayReject::EmptyBody, "empty-body"),
            (ReplayReject::Canceled, "canceled"),
            (ReplayReject::UpstreamError, "upstream-error"),
        ] {
            assert_eq!(reason.as_str(), name);
        }
    }
}
