//! Runtime options for the test server.

use std::time::Duration;

use r9842_wire::{
    DEFAULT_MAX_FRAME, DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_COUNT,
    DEFAULT_MAX_REQUEST_BYTES, DEFAULT_RESUME_TTL_SECS, DecodeLimits, Feature,
};

use crate::error::{Error, Result};

/// Name advertised in `HELLO_ACK.server` by default.
pub const DEFAULT_SERVER_NAME: &str = "r9842-testserver";

/// Default concurrent connection cap.
pub const DEFAULT_MAX_CONNS: usize = 64;

/// Default budget for in-memory retained responses, matching the Go server's
/// `-tmp-mb 512`.
pub const DEFAULT_RESUME_BUDGET_BYTES: u64 = 512 << 20;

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
