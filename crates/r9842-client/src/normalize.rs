//! Request normalization: target validation, header filtering, body limits.
//!
//! Two jobs:
//!
//! 1. Turn a locally received HTTP request into a wire-v3 `REQUEST` candidate:
//!    origin-form path, validated method/path syntax, hop-by-hop headers
//!    stripped, `Host` replaced by the configured upstream authority, duplicate
//!    header lines preserved in order.
//! 2. Enforce limits that protect the client and the tunnel: a 32 MiB body cap
//!    and rejection of absolute-form request targets.
//!
//! The header filter is deliberately explicit: in addition to the fixed list,
//! every header named by a `Connection` value is dropped, which is what
//! RFC 9110 §7.6.1 requires.
//!
//! # Why `Host` is never a rejection condition
//!
//! Proxy semantics: the downstream only ever talks to a local proxy, and the
//! upstream authority is decided by the tunnel configuration, not by anything
//! the downstream says. A real deployment sends
//! `POST http://127.0.0.1:18899/v1/messages` with `Host: api.anthropic.com`
//! (the SDK's own opinion about the upstream) or with the listener authority;
//! both are normal, and neither can redirect the tunnel. Rejecting on `Host`
//! therefore only breaks every real deployment, so the normalizer overwrites
//! `Host` with the configured authority unconditionally — the same behavior
//! the Go client has, where the server sets `Host` from `-uphost`
//! (`docs/wire-v3.md` §2).
//!
//! The authority-selection risk lives in the request *target* instead: an
//! absolute-form target is the way a downstream would try to make the proxy
//! dial somewhere else (SSRF / `Host` injection through the target), so
//! absolute-form remains a hard 400 ([`Rejection::AbsoluteForm`]).

use r9842_wire::{Header, Headers, Request};

use crate::target::Target;

/// Maximum request body buffered for one downstream request (32 MiB).
///
/// This is the absolute ceiling a local client may hand the proxy. The
/// tunnel's negotiated `max_frame` is lower in practice because a `REQUEST`
/// frame also carries fixed fields, the method, the path, the header block and
/// a u64 body-length prefix; [`MAX_REQUEST_BODY`] is `max_frame` minus a
/// reserved overhead so an accepted body can always be framed.
pub const MAX_REQUEST_BODY: usize = 32 * 1024 * 1024 - FRAME_OVERHEAD_RESERVE;

/// Bytes reserved inside `max_frame` for everything a `REQUEST` carries
/// besides the body: the 10-byte frame header, fixed fields, method, path,
/// header block and the u64 body-length prefix.
pub const FRAME_OVERHEAD_RESERVE: usize = 64 * 1024;

/// Headers the proxy owns and never forwards (`docs/wire-v3.md` §2).
///
/// `Content-Length` is in the list because body framing belongs to the
/// server; `Host` is replaced rather than merely dropped so the upstream
/// authority is explicit.
pub const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
];

/// A normalized request, ready to become a wire `REQUEST` frame.
#[derive(Clone, PartialEq, Eq)]
pub struct NormalizedRequest {
    /// Method as a validated RFC 9110 token.
    pub method: String,
    /// Origin-form path including query.
    pub path: String,
    /// Filtered headers with `Host` replaced.
    pub headers: Headers,
    /// Plaintext body.
    pub body: Vec<u8>,
    /// `Content-Type` of the request body, if the client sent one.
    pub content_type: Option<String>,
}

/// Why a downstream request was rejected before any tunnel work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The target was not origin-form (`http://...`, `host:port`, `*`).
    AbsoluteForm {
        /// The offending target.
        target: String,
    },
    /// The body exceeded [`MAX_REQUEST_BODY`].
    BodyTooLarge {
        /// Declared or observed size in bytes.
        size: u64,
        /// Configured limit.
        limit: usize,
    },
    /// The method or path is not valid v3 HTTP syntax.
    InvalidSyntax {
        /// Human-readable description.
        message: String,
    },
}

impl Rejection {
    /// Local HTTP status code used to answer this rejection.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::BodyTooLarge { .. } => 413,
            Self::AbsoluteForm { .. } | Self::InvalidSyntax { .. } => 400,
        }
    }

    /// Human-readable reason written into the local error response.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::AbsoluteForm { target } => {
                format!("absolute-form request target rejected: {target}")
            }
            Self::BodyTooLarge { size, limit } => {
                format!("request body of {size} bytes exceeds the {limit}-byte limit")
            }
            Self::InvalidSyntax { message } => message.clone(),
        }
    }
}

/// Who owns the `Host` decision.
#[derive(Clone)]
pub struct Normalizer {
    upstream_host: String,
    inject_headers: Vec<(String, String)>,
}

impl std::fmt::Debug for Normalizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Normalizer")
            .field("upstream_host", &self.upstream_host)
            .field(
                "inject_headers",
                &self
                    .inject_headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl std::fmt::Debug for NormalizedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Request headers can carry injected upstream credentials; never print
        // values, only names and non-header metadata.
        f.debug_struct("NormalizedRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field(
                "header_names",
                &self
                    .headers
                    .iter()
                    .map(|header| header.name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("body_len", &self.body.len())
            .field("content_type", &self.content_type)
            .finish()
    }
}

impl Normalizer {
    /// Creates a normalizer for the configured upstream authority.
    pub fn new(upstream_host: impl Into<String>) -> Self {
        Self {
            upstream_host: upstream_host.into(),
            inject_headers: Vec::new(),
        }
    }

    /// Adds request headers applied after filtering (`Config::inject_headers`).
    #[must_use]
    pub fn with_inject_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.inject_headers = headers;
        self
    }

    /// The `Host` value this normalizer always emits.
    #[must_use]
    pub fn upstream_host(&self) -> &str {
        &self.upstream_host
    }

    /// Validates the target/method and filters headers.
    ///
    /// Steps, in order:
    /// 1. reject absolute-form/authority-form/asterisk targets — the only
    ///    path a downstream has to influence which authority is dialed;
    /// 2. strip hop-by-hop headers, including tokens listed by `Connection`;
    /// 3. replace `Host` with the configured authority, whatever the client
    ///    sent (or did not send);
    /// 4. validate method/path with [`Request::validate_http_syntax`].
    ///
    /// A client `Host` is never a rejection condition: proxy semantics say
    /// the downstream sees a local proxy and the upstream authority comes
    /// from the tunnel configuration. See the module docs.
    ///
    /// # Errors
    ///
    /// Returns a [`Rejection`] describing the first violated rule.
    pub fn normalize(
        &self,
        method: &str,
        target: &Target,
        headers: &Headers,
        body: Vec<u8>,
    ) -> Result<NormalizedRequest, Rejection> {
        if !target.is_origin_form() {
            return Err(Rejection::AbsoluteForm {
                target: target.as_str().to_owned(),
            });
        }
        let mut filtered = filter_headers(headers, &self.upstream_host);
        for (name, value) in &self.inject_headers {
            if name.eq_ignore_ascii_case("host") {
                continue;
            }
            filtered.remove_all(name);
            filtered.push(name.clone(), value.clone());
        }

        let request = Request {
            request_id: 1,
            idem_key: [1u8; 32],
            result_id: [0u8; 32],
            base_id: [0u8; 32],
            flags: r9842_wire::RequestFlags::NONE,
            encoding: r9842_wire::RequestEncoding::Identity,
            method: method.to_owned(),
            path: target.as_str().to_owned(),
            headers: filtered.clone(),
            body: bytes::Bytes::new(),
        };
        request
            .validate_http_syntax()
            .map_err(|error| Rejection::InvalidSyntax {
                message: error.to_string(),
            })?;

        let content_type = filtered.get("content-type").map(ToOwned::to_owned);
        Ok(NormalizedRequest {
            method: method.to_owned(),
            path: target.as_str().to_owned(),
            headers: filtered,
            body,
            content_type,
        })
    }
}

/// Strips hop-by-hop headers and replaces `Host`.
///
/// Duplicate header lines keep their relative order: filtering is a retain over
/// a flat list, never a map round-trip.
#[must_use]
pub fn filter_headers(headers: &Headers, upstream_host: &str) -> Headers {
    // RFC 9110 §7.6.1: `Connection` also lists hop-by-hop header names.
    let mut connection_tokens: Vec<String> = Vec::new();
    for value in headers.get_all("connection") {
        for token in value.split(',') {
            let token = token.trim();
            if !token.is_empty() {
                connection_tokens.push(token.to_ascii_lowercase());
            }
        }
    }

    let mut out = Headers::with_capacity(headers.len());
    for header in headers.iter() {
        let name = header.name.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&name.as_str()) || name == "host" {
            continue;
        }
        if connection_tokens.iter().any(|token| token == &name) {
            continue;
        }
        out.push_header(Header::new(header.name.clone(), header.value.clone()));
    }
    out.push("Host", upstream_host);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut headers = Headers::new();
        for (name, value) in pairs {
            headers.push(*name, *value);
        }
        headers
    }

    #[test]
    fn strips_hop_by_hop_and_replaces_host() {
        let input = headers(&[
            ("Host", "magpie.aiweb.xin:28443"),
            ("Connection", "keep-alive, x-noise"),
            ("Keep-Alive", "timeout=5"),
            ("X-Noise", "1"),
            ("Content-Length", "3"),
            ("Transfer-Encoding", "chunked"),
            ("Proxy-Authorization", "secret"),
            ("TE", "trailers"),
            ("Trailer", "x-t"),
            ("Upgrade", "h2"),
            ("Content-Type", "application/json"),
        ]);
        let filtered = filter_headers(&input, "magpie.aiweb.xin:28443");
        let names: Vec<String> = filtered
            .iter()
            .map(|header| header.name.to_ascii_lowercase())
            .collect();
        for hop in [
            "connection",
            "keep-alive",
            "x-noise",
            "content-length",
            "transfer-encoding",
            "proxy-authorization",
            "te",
            "trailer",
            "upgrade",
        ] {
            assert!(
                !names.contains(&hop.to_owned()),
                "{hop} was forwarded: {names:?}"
            );
        }
        assert_eq!(names, vec!["content-type", "host"]);
        assert_eq!(filtered.get("host"), Some("magpie.aiweb.xin:28443"));
    }

    #[test]
    fn duplicate_headers_keep_order() {
        let input = headers(&[
            ("X-Multi", "one"),
            ("Accept", "a"),
            ("X-Multi", "two"),
            ("X-Multi", "three"),
        ]);
        let filtered = filter_headers(&input, "h:1");
        let values: Vec<&str> = filtered.get_all("x-multi").collect();
        assert_eq!(values, ["one", "two", "three"]);
        assert_eq!(filtered.get("host"), Some("h:1"));
    }

    #[test]
    fn rejects_absolute_form_and_bad_syntax() {
        let normalizer = Normalizer::new("magpie.aiweb.xin:28443");
        for target in ["http://evil/x", "https://evil/x", "*", "host:443"] {
            let rejected = normalizer
                .normalize("GET", &Target::parse(target), &Headers::new(), Vec::new())
                .unwrap_err();
            assert!(matches!(rejected, Rejection::AbsoluteForm { .. }));
            assert_eq!(rejected.status(), 400);
        }
        let rejected = normalizer
            .normalize("GE T", &Target::parse("/x"), &Headers::new(), Vec::new())
            .unwrap_err();
        assert!(matches!(rejected, Rejection::InvalidSyntax { .. }));
        // A space in the target cannot come out of hyper, but a control byte
        // can: both are absolute-form rejections by the origin-form rule.
        let rejected = normalizer
            .normalize(
                "GET",
                &Target::parse("/has\u{7f}"),
                &Headers::new(),
                Vec::new(),
            )
            .unwrap_err();
        assert!(matches!(rejected, Rejection::AbsoluteForm { .. }));
    }

    #[test]
    fn accepts_and_overwrites_a_foreign_host() {
        // The real deployment shape: an agent SDK talks to the local proxy but
        // keeps its own `Host`. The client must accept it and overwrite it with
        // the configured authority.
        let normalizer = Normalizer::new("magpie.aiweb.xin:28443");
        let normalized = normalizer
            .normalize(
                "POST",
                &Target::parse("/v1/messages"),
                &headers(&[
                    ("Host", "api.anthropic.com"),
                    ("Content-Type", "application/json"),
                ]),
                b"{}".to_vec(),
            )
            .expect("a foreign Host must be accepted");
        assert_eq!(
            normalized.headers.get("host"),
            Some("magpie.aiweb.xin:28443"),
            "Host must be the configured authority, not the client value"
        );
        assert_eq!(normalized.headers.get_all("host").count(), 1);
    }

    #[test]
    fn accepts_a_request_without_a_host_header() {
        // HTTP/1.1 requires `Host`, but hyper and some test harnesses can hand
        // us a request without one; the normalizer supplies it.
        let normalizer = Normalizer::new("magpie.aiweb.xin:28443");
        let normalized = normalizer
            .normalize(
                "POST",
                &Target::parse("/v1/messages"),
                &headers(&[("Content-Type", "application/json")]),
                b"{}".to_vec(),
            )
            .expect("a request without Host must be accepted");
        assert_eq!(
            normalized.headers.get("host"),
            Some("magpie.aiweb.xin:28443")
        );
    }

    #[test]
    fn accepts_normal_request_and_extracts_content_type() {
        let normalizer = Normalizer::new("magpie.aiweb.xin:28443");
        let normalized = normalizer
            .normalize(
                "POST",
                &Target::parse("/v1/messages?beta=true"),
                &headers(&[
                    ("Host", "magpie.aiweb.xin"),
                    ("Content-Type", "application/json"),
                ]),
                b"{}".to_vec(),
            )
            .unwrap();
        assert_eq!(normalized.path, "/v1/messages?beta=true");
        assert_eq!(normalized.content_type.as_deref(), Some("application/json"));
        assert_eq!(
            normalized.headers.get("host"),
            Some("magpie.aiweb.xin:28443")
        );
    }

    #[test]
    fn injected_headers_replace_client_values() {
        let normalizer = Normalizer::new("magpie.aiweb.xin:28443").with_inject_headers(vec![
            (
                "Authorization".to_owned(),
                "Bearer token-api-key".to_owned(),
            ),
            ("x-api-key".to_owned(), "token-api-key".to_owned()),
        ]);
        let normalized = normalizer
            .normalize(
                "POST",
                &Target::parse("/v1/messages"),
                &headers(&[
                    ("Authorization", "Bearer client-value"),
                    ("Authorization", "Bearer second"),
                    ("x-api-key", "client-key"),
                    ("Content-Type", "application/json"),
                ]),
                b"{}".to_vec(),
            )
            .unwrap();
        assert_eq!(
            normalized.headers.get("authorization"),
            Some("Bearer token-api-key")
        );
        assert_eq!(normalized.headers.get_all("authorization").count(), 1);
        assert_eq!(normalized.headers.get("x-api-key"), Some("token-api-key"));
        assert_eq!(
            normalized.headers.get("content-type"),
            Some("application/json")
        );
        // Debug never prints injected values.
        let debug = format!("{normalizer:?} {normalized:?}");
        assert!(debug.contains("Authorization"));
        assert!(!debug.contains("Bearer token-api-key"));
        assert!(!debug.contains("token-api-key"));
    }
}
