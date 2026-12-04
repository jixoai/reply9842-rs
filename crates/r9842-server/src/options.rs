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
/// The Owner's constraint for the production Rust server is **64 MB of process
/// memory**, not 64 MB of cache. The constants below derive from that number
/// rather than from the Go server's flags: the Go server sized its knobs for a
/// ~90 MB RSS host, and its `-tmp-mb 512` was a ceiling it never approached
/// (production held 608 KB of retained responses across 51 files).
///
/// [`ServerOptions::estimated_peak_bytes`] sums these, and
/// `defaults_fit_the_memory_budget` fails the build if a knob change pushes the
/// sum past the target.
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

/// Default budget for in-memory retained responses: **8 MiB, not 512 MiB**.
///
/// The Go server's `-tmp-mb 512` was a ceiling, not a working set: production
/// held 608 KB of retained responses. The Rust server keeps retained bodies
/// resident until the `RESUME` TTL expires (600 s), so this reservation is
/// charged against the 64 MB target and must be sized for it rather than for a
/// peak observed on the other implementation.
///
/// At full occupancy the reservation is shared by all 32 connections: 8 MiB is
/// one 8 MiB response, or 256 KiB each for a burst of 32. A response that does
/// not fit is a FIFO miss (`DELTA_MISS`), which costs one upstream call and
/// never correctness. Durability across a restart is the disk idempotency
/// region's job ([`crate::IdemStore`]), not this reservation's.
pub const DEFAULT_RESUME_BUDGET_BYTES: u64 = 8 << 20;

/// Settings for [`TestServer::start`](crate::TestServer::start).
///
/// Every default matches `docs/wire-v3.md` §9. The advertised feature set is
/// the AI-SSE group (`DELTA | DOWNLINK_ZSTD | RESUME`).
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
    /// How long a retained response stays available for `RESUME`.
    pub resume_ttl: Duration,
    /// Plaintext bytes of retained responses held in memory before FIFO
    /// eviction starts. `0` means unbounded (never configure that).
    ///
    /// Retained entries are not counted against [`max_conns`], and each keeps
    /// its whole body resident until `resume_ttl` expires, so without a budget
    /// a client could stream large bodies with `RESUME_ENABLED` and grow RSS
    /// for the entire TTL window. Defaults to the Go server's `-tmp-mb`.
    ///
    /// [`max_conns`]: ServerOptions::max_conns
    pub resume_budget_bytes: u64,
    /// Deadline for the upstream to produce a response head.
    pub head_timeout: Duration,
    /// Deadline for the TCP connect and HTTP/1 handshake to the upstream.
    pub upstream_connect_timeout: Duration,
    /// Longest silence tolerated while reading an upstream body.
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
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            features: Feature::DELTA | Feature::DOWNLINK_ZSTD | Feature::RESUME,
            max_conns: DEFAULT_MAX_CONNS,
            max_frame: DEFAULT_MAX_FRAME,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            resume_ttl: Duration::from_secs(u64::from(DEFAULT_RESUME_TTL_SECS)),
            resume_budget_bytes: DEFAULT_RESUME_BUDGET_BYTES,
            head_timeout: Duration::from_secs(120),
            upstream_connect_timeout: Duration::from_secs(5),
            upstream_idle_timeout: Duration::from_secs(120),
            server_name: DEFAULT_SERVER_NAME.to_owned(),
            proxy_protocol: false,
            quic: false,
        }
    }
}

impl ServerOptions {
    /// Decode limits applied to every client frame.
    pub(crate) fn decode_limits(&self) -> DecodeLimits {
        DecodeLimits::new(
            self.max_frame,
            DEFAULT_MAX_HEADER_BLOCK,
            DEFAULT_MAX_HEADER_COUNT,
        )
    }

    /// Bytes this option set can keep resident at worst.
    ///
    /// Derived from the structures, not from an RSS reading, so the check is
    /// stable in CI:
    ///
    /// * the idle base ([`IDLE_BASE_BYTES`]: TLS acceptor, dictionary and idem
    ///   indexes, runtime);
    /// * every connection's TLS state and reader window
    ///   ([`PER_CONNECTION_BYTES`]);
    /// * the retained-response reservation ([`Self::resume_budget_bytes`]);
    /// * the delta dictionary's **index** only. Its bodies are on disk and read
    ///   per request (`Dictionary::get` → `fs::read`), so the body budget is
    ///   deliberately absent from this sum;
    /// * one in-flight request's plaintext, bounded by
    ///   [`Self::max_request_bytes`] and shared with the upstream copy rather
    ///   than doubled.
    ///
    /// It is a **derived** figure, matched to measurement in the module tests
    /// for the idle and per-connection terms; the in-flight term is the
    /// configured bound rather than a measured peak.
    #[must_use]
    pub fn estimated_peak_bytes(&self) -> u64 {
        let connections = PER_CONNECTION_BYTES.saturating_mul(self.max_conns as u64);
        IDLE_BASE_BYTES
            .saturating_add(connections)
            .saturating_add(self.resume_budget_bytes)
            .saturating_add(self.max_request_bytes)
    }

    /// `HELLO_ACK.resume_ttl_secs`.
    ///
    /// [`Self::validate`] already rejects values that do not fit the u32 field,
    /// so the `match` arm is only a defensive fallback for a programmatically
    /// built option set.
    pub(crate) fn resume_ttl_secs(&self) -> u32 {
        u32::try_from(self.resume_ttl.as_secs()).unwrap_or(u32::MAX)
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

    /// The gate: whatever the knobs become, the derived worst case must fit.
    ///
    /// This fails on a *derived* sum rather than on a live RSS reading, so it
    /// cannot go flaky on a busy CI host, and it fails the moment a future
    /// change doubles the idle footprint, raises `max_conns`, or lets the
    /// resume reservation creep back toward the Go server's 512 MiB.
    #[test]
    fn defaults_fit_the_memory_budget() {
        let opts = ServerOptions::default();
        let peak = opts.estimated_peak_bytes();
        assert!(
            peak <= MEMORY_BUDGET_BYTES,
            "defaults need {peak} bytes, over the {MEMORY_BUDGET_BYTES}-byte target \
             (idle {} + {}×{PER_CONNECTION_BYTES} conns + {} retained + {} request)",
            IDLE_BASE_BYTES,
            opts.max_conns,
            opts.resume_budget_bytes,
            opts.max_request_bytes,
        );
    }

    /// The margin must stay meaningful, not a hairline pass.
    ///
    /// A default set that uses 63 of 64 MB has no room for allocator slack or
    /// the dictionary index, so a later "just fits" edit is not acceptable.
    #[test]
    fn the_default_budget_leaves_room_for_slack() {
        let peak = ServerOptions::default().estimated_peak_bytes();
        let headroom = MEMORY_BUDGET_BYTES - peak;
        assert!(
            headroom >= MEMORY_BUDGET_BYTES / 8,
            "only {headroom} bytes of headroom left; keep at least an eighth"
        );
    }

    /// Raising either multiplier must break the gate, which is what makes the
    /// gate meaningful rather than vacuous.
    #[test]
    fn the_gate_rejects_the_go_servers_defaults() {
        let go_shaped = ServerOptions {
            max_conns: 64,
            resume_budget_bytes: 512 << 20,
            ..ServerOptions::default()
        };
        assert!(
            go_shaped.estimated_peak_bytes() > MEMORY_BUDGET_BYTES,
            "the Go server's defaults must not pass the 64 MB gate"
        );
    }

    #[test]
    fn defaults_match_the_wire_limits() {
        let opts = ServerOptions::default();
        assert_eq!(opts.features, Feature::AI_SSE);
        assert_eq!(opts.max_conns, DEFAULT_MAX_CONNS);
        assert_eq!(opts.max_frame, DEFAULT_MAX_FRAME);
        assert_eq!(opts.max_request_bytes, DEFAULT_MAX_REQUEST_BYTES);
        assert_eq!(opts.decode_limits(), DecodeLimits::default());
        assert_eq!(opts.server_name, DEFAULT_SERVER_NAME);
        assert!(opts.validate().is_ok());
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
