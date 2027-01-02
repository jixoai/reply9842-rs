//! Runtime options for the test server.

use std::time::Duration;

use r9842_wire::{
    DEFAULT_MAX_FRAME, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT,
    DEFAULT_MAX_REQUEST_BYTES, DEFAULT_RESUME_TTL_SECS, DecodeLimits, Feature,
};

use crate::error::{Error, Result};

/// Name advertised in `HELLO_ACK.server` by default.
pub const DEFAULT_SERVER_NAME: &str = "r9842-testserver";

/// Total process-memory target this server is designed to fit.
///
/// The maintainer's constraint for the production Rust server is **64 MB of process
/// memory**, not 64 MB of cache. The constants below derive from that number
/// rather than from the Go server's flags: the Go server sized its knobs for a
/// ~90 MB RSS host, and its `-tmp-mb 512` was a ceiling it never approached
/// (production held 608 KB of retained responses across 51 files).
///
/// [`ServerOptions::single_request_model_bytes`] sums these, and
/// `the_single_request_model_fits_the_budget_target` fails the build if a knob
/// change pushes that model past the target.
///
/// **That model is not a process bound.** It charges `max_request_bytes`
/// **once**, while up to `max_conns` requests can be in flight at once; the
/// true arithmetic worst case is
/// `max_conns × max_request_bytes` plus the fixed terms — 1044 MiB at the
/// defaults, not 52 MiB. `the_worst_case_is_far_above_the_target` records that
/// gap as an executable fact. Until an in-flight byte budget (admission
/// control) lands, size `-max-conns` against the largest body you expect.
pub const MEMORY_BUDGET_BYTES: u64 = 64 << 20;

/// What the process costs before any connection exists.
///
/// Measured idle RSS was 4.2–5.5 MB (debug build, `ps -o rss`, dictionary and
/// idem region open). This value doubles that to leave room for allocator
/// slack, the rustls and dictionary indexes, and a release-vs-debug delta in
/// either direction.
pub const IDLE_BASE_BYTES: u64 = 8 << 20;

/// Per-connection cost: TLS session state plus one frame-read window.
///
/// Measured 54 KiB per authenticated idle connection at 64 connections
/// (+3.4 MB total). A reader holds one
/// [`READ_CHUNK`](crate::framing::READ_CHUNK) buffer (16 KiB) and reclaims it
/// after a large frame is consumed, so the live cost is the TLS session plus
/// that buffer. 128 KiB is 2.4× the measured value: enough headroom for a
/// larger cipher suite or certificate chain, small enough that 32 connections
/// cost 4 MiB.
pub const PER_CONNECTION_BYTES: u64 = 128 << 10;

/// Default concurrent connection cap: **32, not 64**.
///
/// Two reasons, both structural:
///
/// * per-connection cost is memory the resume budget does not account for, so
///   64 connections reserve 8 MiB of the 64 MB target while 32 reserve 4 MiB,
///   and nothing in the protocol needs 64 concurrent sessions on one host;
/// * it matches the client's per-route pool cap
///   (`r9842_client::tunnel::DEFAULT_MAX_CONNECTIONS_PER_ROUTE = 32`), so one
///   route's clients cannot all queue behind the server's own cap.
///
/// The Go server's `-max-conns 64` is not a protocol constant: nothing about
/// the connection cap is exchanged on the wire (only `max_frame`,
/// `max_request_bytes` and `resume_ttl` are).
pub const DEFAULT_MAX_CONNS: usize = 32;

/// Default budget for retained responses: **64 MiB of disk, not of RAM**.
///
/// A retained response is immutable once written, so it is spooled to
/// `<idem-dir>` and read back with `pread` — the maintainer's rule is "持久化后，后续
/// 就是流式读取而已". This budget therefore bounds **disk**, never process
/// memory: only the index (key, status, headers, length, path) is resident.
///
/// # Why 64 MiB and not the old 8 MiB
///
/// The 8 MiB figure was a *RAM* reservation, sized so a burst of retained
/// bodies could not outgrow the 64 MB process target. As a disk budget that
/// number is actively wrong: the protocol allows a single response of
/// [`DEFAULT_MAX_RESPONSE_BYTES`](r9842_wire::DEFAULT_MAX_RESPONSE_BYTES)
/// (32 MiB), and a budget below that would evict the only body a client might
/// resume. That is a **feature removal, not an optimisation** — the previous
/// draft capped one retained response at `budget / max_conns` and was rejected
/// for exactly that reason.
///
/// 64 MiB holds two maximum-size responses concurrently while staying an order
/// of magnitude below the region's own `-idem-mb 512`. Production held 608 KB
/// of retained responses, so this is a ceiling, not a working set.
pub const DEFAULT_RESUME_BUDGET_BYTES: u64 = 64 << 20;

/// Resident cap for retained responses when **no disk region** is configured.
///
/// A deployment without `-idem-dir` cannot spool, so retention falls back to
/// holding the body in `BufferState::chunks`. That mode keeps its old 8 MiB
/// ceiling — the value that fits the 64 MB process target — so the fallback
/// cannot repeat the hole this change closes. It is deliberately **not**
/// [`DEFAULT_RESUME_BUDGET_BYTES`]: the disk budget would be 64 MiB of RAM
/// here.
pub const MEMORY_RETENTION_BYTES: u64 = 8 << 20;

/// Settings for [`TestServer::start`](crate::TestServer::start).
///
/// Every default matches `docs/wire-v3.md` §9. The advertised feature set is
/// the AI-SSE group (`DELTA | DOWNLINK_ZSTD | RESUME | IDEMPOTENT_REPLAY`).
///
/// `IDEMPOTENT_REPLAY` is offered by default but is a **separate** bit on
/// purpose: a client that does not want its repeated requests served from the
/// idempotency region simply does not negotiate it, and pays nothing. It is
/// not folded into [`Feature::AI_SSE`](r9842_wire::Feature::AI_SSE) because
/// that constant describes the compression group (delta + downlink + resume
/// retention); replay is a *caching* behaviour with its own risk profile, and
/// an operator must be able to turn it off without giving up compression.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Feature bits advertised in `HELLO_ACK`; the effective set is the
    /// intersection with the client's `HELLO`.
    pub features: Feature,
    /// Maximum simultaneous connections; sockets accepted beyond this are
    /// closed before the TLS handshake.
    pub max_conns: usize,
    /// Largest frame payload this server accepts and advertises.
    pub max_frame: u32,
    /// Largest decoded request body accepted.
    pub max_request_bytes: u64,
    /// Longest silence tolerated on a connected session before it is closed
    /// and its connection permit released (`docs/wire-v3.md` §9: 120 s
    /// without any frame). Without this an idle or half-open session holds a
    /// `max_conns` slot forever and new clients are refused before TLS.
    pub idle_timeout: Duration,
    /// How long a retained response stays available for `RESUME`.
    pub resume_ttl: Duration,
    /// Disk bytes of retained responses kept before FIFO eviction starts.
    /// `0` means unbounded (never configure that).
    ///
    /// This is a **disk** budget. A retained response is spooled to
    /// `<idem-dir>` as the upstream produces it and read back with `pread`, so
    /// the bytes never become resident: the process holds only the index
    /// (key, status, headers, length, path — roughly 150 B per entry). It is
    /// deliberately absent from
    /// [`single_request_model_bytes`](Self::single_request_model_bytes).
    ///
    /// A deployment with no `-idem-dir` cannot spool and falls back to
    /// memory retention, where this value is charged against
    /// [`MEMORY_RETENTION_BYTES`](MEMORY_RETENTION_BYTES) instead — the
    /// server clamps it at startup so the fallback cannot hold a disk-sized
    /// reservation in RAM.
    pub resume_budget_bytes: u64,
    /// Upper bound for the upstream to produce a response head.
    ///
    /// The effective deadline is tiered by request body size, matching the Go
    /// server's 90 s/180 s split: large contexts take longer to first token and
    /// a flat 120 s cut them off early, while a small request should fail
    /// faster. [`Self::head_timeout_for`] applies the tiers.
    pub head_timeout: Duration,
    /// Deadline for the TCP connect and HTTP/1 handshake to the upstream.
    pub upstream_connect_timeout: Duration,
    /// Longest silence tolerated while reading an upstream body.
    ///
    /// This used to be 120 s, which killed a live SSE stream after two quiet
    /// minutes. It is now the Go server's 10-minute upstream request budget:
    /// an LLM that thinks before its next token is not a dead connection.
    pub upstream_idle_timeout: Duration,
    /// Value of `HELLO_ACK.server`.
    pub server_name: String,
    /// Consume a PROXY protocol v1 line before the TLS handshake.
    ///
    /// Enable only when a load balancer in front injects the header; the sniff
    /// is a no-op for a direct client, but a misdetection on the LB side is a
    /// deployment error, not something to paper over.
    pub proxy_protocol: bool,
    /// Also listen for QUIC on the same port number, over UDP.
    ///
    /// TCP and QUIC can share a port number because one is a stream socket and
    /// the other is datagram; this matches the Go server's single `-listen`
    /// flag. Off by default: the Go production server does not enable QUIC
    /// either, so leaving it off keeps the two server versions behaviourally
    /// identical on a transport that has never been validated in production.
    /// Turning it on is an operator decision.
    pub quic: bool,
    /// `Host` header override for the upstream, decoupled from the dial
    /// address; `None` sends the first base's authority.
    ///
    /// This is the server-side twin of the Go `-uphost`: the deployment dial
    /// addresses are loopback ports of a blue-green pair
    /// (`127.0.0.1:8080,127.0.0.1:8081`) while the real authority is a
    /// virtual host (`tunnel.example.com`). Sending the dial address as `Host`
    /// would make the upstream answer as the wrong vhost.
    ///
    /// It lives in `ServerOptions` rather than `ServerConfig` because
    /// `ServerConfig` literals in the integration tests list every field
    /// explicitly (they predate `..Default::default()`), so a new field there
    /// would break tests this change is not allowed to touch. The value flows
    /// `cli.rs` → `ServerOptions` → `Session`'s upstream set, and it never
    /// participates in parsing the `-upstream` list.
    pub uphost: Option<String>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            features: Feature::DELTA
                | Feature::DOWNLINK_ZSTD
                | Feature::RESUME
                | Feature::IDEMPOTENT_REPLAY,
            max_conns: DEFAULT_MAX_CONNS,
            max_frame: DEFAULT_MAX_FRAME,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            idle_timeout: Duration::from_secs(120),
            resume_ttl: Duration::from_secs(u64::from(DEFAULT_RESUME_TTL_SECS)),
            resume_budget_bytes: DEFAULT_RESUME_BUDGET_BYTES,
            head_timeout: HEAD_TIMEOUT_LARGE,
            upstream_connect_timeout: Duration::from_secs(5),
            upstream_idle_timeout: Duration::from_secs(600),
            server_name: DEFAULT_SERVER_NAME.to_owned(),
            proxy_protocol: false,
            quic: false,
            uphost: None,
        }
    }
}

/// Request bodies at or above this size get the long response-head tier.
///
/// 1 MiB, matching the Go server's `largeBodyThreshold` (1 << 20).
pub const LARGE_REQUEST_BODY_BYTES: u64 = 1 << 20;

/// Response-head deadline for a request below [`LARGE_REQUEST_BODY_BYTES`].
pub const HEAD_TIMEOUT_SMALL: Duration = Duration::from_secs(90);

/// Response-head deadline for a request at or above [`LARGE_REQUEST_BODY_BYTES`].
pub const HEAD_TIMEOUT_LARGE: Duration = Duration::from_secs(180);

impl ServerOptions {
    /// Decode limits applied to every client frame.
    pub(crate) fn decode_limits(&self) -> DecodeLimits {
        DecodeLimits::new(
            self.max_frame,
            DEFAULT_MAX_HEADER_BLOCK,
            DEFAULT_MAX_HEADER_COUNT,
        )
    }

    /// Resident bytes this option set costs for **one request in flight**.
    ///
    /// Derived from the structures, not from an RSS reading, so the check is
    /// stable in CI. It is **not** a process upper bound: it charges
    /// [`Self::max_request_bytes`] exactly once, while up to
    /// [`Self::max_conns`] requests can be in flight simultaneously. See
    /// [`Self::worst_case_composition`] for the real arithmetic ceiling, and
    /// `MEMORY_BUDGET_BYTES` for why the distinction matters.
    ///
    /// The terms:
    ///
    /// * the idle base ([`IDLE_BASE_BYTES`]: TLS acceptor, dictionary and idem
    ///   indexes, runtime);
    /// * every connection's TLS state and reader window
    ///   ([`PER_CONNECTION_BYTES`]);
    /// * retention's memory ceiling
    ///   ([`MEMORY_RETENTION_BYTES`](MEMORY_RETENTION_BYTES)) — **not**
    ///   [`Self::resume_budget_bytes`], which is disk;
    /// * the delta dictionary's **index** only. Its bodies are on disk and read
    ///   per request (`Dictionary::get` → `fs::read`), so the body budget is
    ///   deliberately absent from this sum;
    /// * **one** in-flight request's plaintext, bounded by
    ///   [`Self::max_request_bytes`] and shared with the upstream copy rather
    ///   than doubled.
    ///
    /// # Why the retained term is the memory ceiling, not the budget
    ///
    /// With a disk region (`-idem-dir`) a retained body is spooled as it is
    /// produced and read back with `pread`, so its resident cost is the index
    /// — a few hundred bytes per entry. Without one, retention falls back to
    /// `BufferState::chunks` and the server clamps the budget to
    /// [`MEMORY_RETENTION_BYTES`](MEMORY_RETENTION_BYTES) at startup.
    /// Charging that ceiling here is the honest upper bound for **both**
    /// deployments: it is what a memory-only server can hold, and a
    /// disk-backed server holds less.
    ///
    /// Charging [`Self::resume_budget_bytes`] instead would be dishonest in
    /// the other direction — it would let a *disk* setting appear to consume
    /// the process target, which is exactly the confusion that made an 8 MiB
    /// RAM reservation look like a ceiling on retained responses.
    ///
    /// It is a **derived** figure, matched to measurement in the module tests
    /// for the idle and per-connection terms; the in-flight term is the
    /// configured bound rather than a measured peak.
    #[must_use]
    pub fn single_request_model_bytes(&self) -> u64 {
        self.fixed_terms_bytes()
            .saturating_add(self.max_request_bytes)
    }

    /// Resident bytes that do **not** scale with in-flight request bodies:
    /// the idle base, every connection's TLS state and reader window, and
    /// retention's RAM ceiling.
    ///
    /// Shared by [`Self::single_request_model_bytes`] and
    /// [`Self::worst_case_composition`] so both models charge the same fixed
    /// cost — the point of the pair is the in-flight term, not the constants.
    #[must_use]
    pub fn fixed_terms_bytes(&self) -> u64 {
        let connections = PER_CONNECTION_BYTES.saturating_mul(self.max_conns as u64);
        IDLE_BASE_BYTES
            .saturating_add(connections)
            .saturating_add(MEMORY_RETENTION_BYTES)
    }

    /// The arithmetic **worst case**: every connection carrying a
    /// maximum-size request body at the same moment.
    ///
    /// `fixed_terms_bytes() + max_conns × max_request_bytes`.
    ///
    /// This is the honest process bound the server actually permits today:
    /// there is no admission control on aggregate in-flight plaintext, so
    /// `max_conns` requests of `max_request_bytes` each can be resident
    /// simultaneously. At the defaults (32 × 32 MiB) that is 1044 MiB, roughly
    /// 16× the 64 MiB target.
    ///
    /// Exists to be **asserted**, not optimised away: see the
    /// `the_worst_case_is_far_above_the_target` test, which fails if this ever
    /// stops exceeding [`MEMORY_BUDGET_BYTES`] — the signal that someone added
    /// admission control and the deployment docs, not the test, need updating.
    #[must_use]
    pub fn worst_case_composition(&self) -> u64 {
        self.fixed_terms_bytes()
            .saturating_add(self.max_request_bytes.saturating_mul(self.max_conns as u64))
    }

    /// How much retention this deployment actually admits.
    ///
    /// The disk budget when a region is configured; the memory ceiling
    /// otherwise. Callers pass the storage the deployment really has, so a
    /// configuration cannot claim 64 MiB of disk retention while holding
    /// bodies in RAM.
    #[must_use]
    pub fn retention_cap_bytes(&self, has_disk_region: bool) -> u64 {
        if has_disk_region {
            self.resume_budget_bytes
        } else if self.resume_budget_bytes == 0 {
            // `0` is "unbounded"; in memory-only mode that means unbounded
            // RAM, which is not a configuration this server honours.
            MEMORY_RETENTION_BYTES
        } else {
            self.resume_budget_bytes.min(MEMORY_RETENTION_BYTES)
        }
    }

    /// `HELLO_ACK.resume_ttl_secs`.
    ///
    /// [`Self::validate`] already rejects values that do not fit the u32 field,
    /// so the `match` arm is only a defensive fallback for a programmatically
    /// built option set.
    pub(crate) fn resume_ttl_secs(&self) -> u32 {
        u32::try_from(self.resume_ttl.as_secs()).unwrap_or(u32::MAX)
    }

    /// Response-head deadline for an upstream request of `body_len` bytes.
    ///
    /// Mirrors the Go server's `noHeadTimeoutFor`: below 1 MiB the 90 s tier
    /// fails a stuck small request quickly; at or above it the 180 s tier gives
    /// a large-context model time to produce its first token. `head_timeout`
    /// stays an operator/programmatic upper bound, so a smaller configured
    /// value applies to both tiers.
    pub(crate) fn head_timeout_for(&self, body_len: u64) -> Duration {
        if body_len >= LARGE_REQUEST_BODY_BYTES {
            self.head_timeout.min(HEAD_TIMEOUT_LARGE)
        } else {
            self.head_timeout.min(HEAD_TIMEOUT_SMALL)
        }
    }

    /// Rejects values the server cannot honour.
    pub(crate) fn validate(&self) -> Result<()> {
        if self.max_conns == 0 {
            return Err(Error::Config {
                field: "max_conns",
                reason: "must be at least 1",
            });
        }
        if self.max_frame == 0 {
            return Err(Error::Config {
                field: "max_frame",
                reason: "must be at least 1",
            });
        }
        if self.max_request_bytes == 0 {
            return Err(Error::Config {
                field: "max_request_bytes",
                reason: "must be at least 1",
            });
        }
        if self.idle_timeout.is_zero() {
            return Err(Error::Config {
                field: "idle_timeout",
                reason: "must be greater than zero",
            });
        }
        if self.resume_ttl.is_zero() {
            return Err(Error::Config {
                field: "resume_ttl",
                reason: "must be at least 1 second",
            });
        }
        if u32::try_from(self.resume_ttl.as_secs()).is_err() {
            return Err(Error::Config {
                field: "resume_ttl",
                reason: "exceeds the u32 field width",
            });
        }
        Ok(())
    }
}

/// Parses a comma-separated feature list such as `delta,resume,downlink`.
///
/// Accepted names (case-insensitive): `delta`, `downlink` (aliases
/// `downlink-zstd`, `zstd`), `resume`, `replay` (aliases `idempotent-replay`).
/// Empty entries are ignored, so `"delta,resume,"` is valid, and `none`
/// contributes no bits.
///
/// # Errors
///
/// Returns [`Error::Config`] for an unknown name.
pub fn parse_feature_list(list: &str) -> Result<Feature> {
    let mut features = Feature::NONE;
    for raw in list.split(',') {
        let name = raw.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("none") {
            continue;
        }
        if name.eq_ignore_ascii_case("delta") {
            features.insert(Feature::DELTA);
        } else if name.eq_ignore_ascii_case("downlink")
            || name.eq_ignore_ascii_case("downlink-zstd")
            || name.eq_ignore_ascii_case("downlink_zstd")
            || name.eq_ignore_ascii_case("zstd")
        {
            features.insert(Feature::DOWNLINK_ZSTD);
        } else if name.eq_ignore_ascii_case("resume") {
            features.insert(Feature::RESUME);
        } else if name.eq_ignore_ascii_case("replay")
            || name.eq_ignore_ascii_case("idempotent-replay")
            || name.eq_ignore_ascii_case("idempotent_replay")
        {
            features.insert(Feature::IDEMPOTENT_REPLAY);
        } else {
            return Err(Error::Config {
                field: "features",
                reason: "unknown feature name; expected delta, downlink, resume or replay",
            });
        }
    }
    Ok(features)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate for the **single-request model**: whatever the knobs become, a
    /// request in flight must fit the budget target.
    ///
    /// This fails on a *derived* sum rather than on a live RSS reading, so it
    /// cannot go flaky on a busy CI host, and it fails the moment a future
    /// change doubles the idle footprint or lets the retention reservation
    /// creep back toward a RAM budget.
    ///
    /// It deliberately does **not** claim the process fits the target — it
    /// cannot, and `the_worst_case_is_far_above_the_target` records that. Read
    /// the two together: this one guards the per-request shape, that one
    /// guards the truth about concurrency.
    #[test]
    fn the_single_request_model_fits_the_budget_target() {
        let opts = ServerOptions::default();
        let peak = opts.single_request_model_bytes();
        assert!(
            peak <= MEMORY_BUDGET_BYTES,
            "defaults need {peak} bytes, over the {MEMORY_BUDGET_BYTES}-byte target \
             (idle {} + {}×{PER_CONNECTION_BYTES} conns + {} retention + {} request)",
            IDLE_BASE_BYTES,
            opts.max_conns,
            MEMORY_RETENTION_BYTES,
            opts.max_request_bytes,
        );
    }

    /// The margin must stay meaningful, not a hairline pass.
    ///
    /// A default set that uses 63 of 64 MB has no room for allocator slack or
    /// the dictionary index, so a later "just fits" edit is not acceptable.
    #[test]
    fn the_default_budget_leaves_room_for_slack() {
        let peak = ServerOptions::default().single_request_model_bytes();
        let headroom = MEMORY_BUDGET_BYTES - peak;
        assert!(
            headroom >= MEMORY_BUDGET_BYTES / 8,
            "only {headroom} bytes of headroom left; keep at least an eighth"
        );
    }

    /// A **disk** budget must not be chargeable to RAM, and a RAM cap must
    /// still be enforced when there is no region.
    ///
    /// The old shape of this test set `resume_budget_bytes = 512 MiB` and
    /// expected the memory gate to reject it. That premise changed: 512 MiB is
    /// a *disk* reservation now, read back with `pread`, so it legitimately
    /// costs nothing in RSS. What must still be enforced is a deployment that
    /// tries to hold that many bytes in RAM — which is what
    /// `retention_cap_bytes(false)` clamps.
    #[test]
    fn a_disk_budget_never_becomes_a_ram_reservation() {
        let go_shaped = ServerOptions {
            max_conns: 64,
            resume_budget_bytes: 512 << 20,
            ..ServerOptions::default()
        };
        assert_eq!(
            go_shaped.retention_cap_bytes(true),
            512 << 20,
            "with a disk region the configured disk budget is what applies"
        );
        assert_eq!(
            go_shaped.retention_cap_bytes(false),
            MEMORY_RETENTION_BYTES,
            "without a disk region the cap must fall back to the RAM ceiling, \
             not to the disk budget"
        );
        assert!(
            go_shaped.single_request_model_bytes() <= MEMORY_BUDGET_BYTES,
            "a disk-only setting must not appear in the resident estimate"
        );
    }

    /// Raising `max_conns` must break the gate once it goes far enough, which
    /// is what makes the gate meaningful rather than vacuous.
    #[test]
    fn the_gate_rejects_an_absurd_connection_count() {
        let absurd = ServerOptions {
            max_conns: 4096,
            ..ServerOptions::default()
        };
        assert!(
            absurd.single_request_model_bytes() > MEMORY_BUDGET_BYTES,
            "4096 connections cannot fit the 64 MB target"
        );
    }

    /// **A fact, not a target.** The real arithmetic ceiling is far above the
    /// 64 MiB budget, and this test exists to keep saying so.
    ///
    /// The default option set charges `max_request_bytes` **once**
    /// ([`ServerOptions::single_request_model_bytes`]) while up to `max_conns`
    /// requests can be in flight, each bounded by `max_request_bytes`. With no
    /// admission control on aggregate in-flight plaintext, the worst case is
    /// `fixed_terms_bytes() + max_conns × max_request_bytes` — 1044 MiB at the
    /// defaults (1024 MiB of it request bodies), 16.3× the target.
    ///
    /// # Why this asserts "over budget" rather than "under"
    ///
    /// This test is expected to **pass**, and what it passes on is the gap.
    /// If someone later adds admission control that bounds total in-flight
    /// bytes, this assertion starts failing — that is the signal. When it
    /// does: **update the deployment documentation**, not the test's premise.
    /// `DEPLOY.md` §4 and the "Before production" list state the 1044 MiB
    /// figure as a known gap; a real byte budget makes those paragraphs
    /// obsolete in the *good* direction, and the honest change is to rewrite
    /// them around the new bound while keeping this test's arithmetic as the
    /// record of why it used to matter.
    ///
    /// Deleting this test because it "no longer applies" would erase the only
    /// executable evidence that the single-request model was ever mistaken for
    /// a process bound.
    #[test]
    fn the_worst_case_is_far_above_the_target() {
        let opts = ServerOptions::default();
        let fixed = opts.fixed_terms_bytes();
        let bodies = opts.max_request_bytes.saturating_mul(opts.max_conns as u64);
        let worst = opts.worst_case_composition();
        assert_eq!(
            worst,
            fixed.saturating_add(bodies),
            "the worst case is the fixed terms plus one body per connection"
        );
        assert_eq!(
            worst, 1_094_713_344,
            "the default worst case is 1044 MiB (1,094,713,344 bytes): \
             8 MiB idle + 32×128 KiB conns + 8 MiB retention + 32×32 MiB bodies"
        );
        assert!(
            worst > MEMORY_BUDGET_BYTES,
            "if this ever passes the other way, someone bounded in-flight bytes — \
             update the docs, not this test"
        );
        // The gap is not marginal: it is more than an order of magnitude, which
        // is what makes "52 MiB" a misleading summary rather than a rounding
        // error.
        assert!(
            worst > MEMORY_BUDGET_BYTES * 15,
            "the worst case ({worst}) must exceed fifteen budgets; if it no \
             longer does, the single-request model is closer to a real bound \
             and DEPLOY.md §4 needs a rewrite"
        );
    }

    #[test]
    fn defaults_match_the_wire_limits() {
        let opts = ServerOptions::default();
        assert_eq!(opts.features, Feature::AI_SSE | Feature::IDEMPOTENT_REPLAY);
        assert_eq!(opts.max_conns, DEFAULT_MAX_CONNS);
        assert_eq!(opts.max_frame, DEFAULT_MAX_FRAME);
        assert_eq!(opts.max_request_bytes, DEFAULT_MAX_REQUEST_BYTES);
        assert_eq!(opts.decode_limits(), DecodeLimits::default());
        assert_eq!(opts.server_name, DEFAULT_SERVER_NAME);
        assert_eq!(opts.head_timeout_for(0), HEAD_TIMEOUT_SMALL);
        assert_eq!(
            opts.head_timeout_for(LARGE_REQUEST_BODY_BYTES - 1),
            HEAD_TIMEOUT_SMALL
        );
        assert_eq!(
            opts.head_timeout_for(LARGE_REQUEST_BODY_BYTES),
            HEAD_TIMEOUT_LARGE
        );
        assert_eq!(opts.upstream_idle_timeout, Duration::from_secs(600));
        assert!(opts.validate().is_ok());
    }

    #[test]
    fn replay_is_offered_separately_from_the_compression_group() {
        // The maintainer's requirement: replay is an optional plugin, not a
        // hard-wired part of the AI-SSE group. `AI_SSE` must therefore **not**
        // contain it — an operator turning replay off keeps every compression
        // layer, and a client that does not negotiate the bit is unaffected.
        let opts = ServerOptions::default();
        assert!(opts.features.contains(Feature::IDEMPOTENT_REPLAY));
        assert!(!Feature::AI_SSE.contains(Feature::IDEMPOTENT_REPLAY));

        // And the two are separable in configuration.
        let compression_only = ServerOptions {
            features: Feature::AI_SSE,
            ..ServerOptions::default()
        };
        assert!(
            !compression_only
                .features
                .contains(Feature::IDEMPOTENT_REPLAY)
        );
        assert!(compression_only.features.contains(Feature::RESUME));
    }

    #[test]
    fn feature_list_parsing() {
        assert_eq!(parse_feature_list("").unwrap(), Feature::NONE);
        assert_eq!(
            parse_feature_list("delta, resume ,downlink").unwrap(),
            Feature::AI_SSE
        );
        assert_eq!(
            parse_feature_list("replay,zstd").unwrap(),
            Feature::IDEMPOTENT_REPLAY | Feature::DOWNLINK_ZSTD
        );
        assert!(parse_feature_list("bogus").is_err());
    }

    #[test]
    fn invalid_options_are_rejected() {
        let no_conns = ServerOptions {
            max_conns: 0,
            ..ServerOptions::default()
        };
        assert!(no_conns.validate().is_err());

        let no_frame = ServerOptions {
            max_frame: 0,
            ..ServerOptions::default()
        };
        assert!(no_frame.validate().is_err());
    }
}
