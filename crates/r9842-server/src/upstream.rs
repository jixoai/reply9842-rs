//! Upstream HTTP/1.1 forwarding.
//!
//! One exchange gets one upstream TCP connection: v3 forbids multiplexing on
//! one tunnel connection, and a dedicated socket makes `CANCEL` a plain abort.
//! The response body is streamed chunk by chunk into a
//! [`BufferState`](crate::buffer::BufferState); nothing is read to end.
//!
//! Nothing here spawns a task. The caller owns the exchange and drives
//! [`UpstreamResponse::pump`] concurrently with
//! [`UpstreamResponse::connection`], so dropping the caller's task cancels both
//! sides at once.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1::{Connection, SendRequest};
use hyper::{HeaderMap, Method, Request as HttpRequest, Response as HttpResponse};
use hyper_util::rt::TokioIo;
use r9842_wire::{Header, Headers};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::buffer::BufferState;
use crate::error::{Error, Result};
use crate::wirecodes::{self, UpstreamFailure};

/// Request body type used for every forwarded request.
pub(crate) type ClientBody = http_body_util::Full<Bytes>;

/// Upstream connection type: plain TCP carrying HTTP/1.1.
pub(crate) type UpstreamConnection = Connection<TokioIo<TcpStream>, ClientBody>;

/// A parsed upstream base URL: `http://host[:port]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamBase {
    host: String,
    port: u16,
    /// `host:port` exactly as used in the `Host` header.
    authority: String,
}

/// A list of upstream bases with failover on connect.
///
/// The Go server takes `-upstream http://a,http://b` and tries each candidate
/// when dialling, which is what keeps the tunnel up when one upstream is
/// restarting. Without it a single-upstream deployment is one outage away from
/// total unavailability — the production config already lists two.
///
/// The `Host` header is **independent of the dial address**, exactly as with
/// the Go server's `-uphost`: when an override is configured it is used for
/// every candidate, because the candidates are alternate addresses of one
/// logical upstream whose authority is a virtual host. With no override the
/// first base's authority is used, which keeps a single-base deployment working
/// without extra flags.
///
/// The distinction matters: a deployment that forwards to loopback ports (the
/// blue-green `127.0.0.1:8080,127.0.0.1:8081` pair) must still send
/// `Host: tunnel.example.com`, or the upstream's virtual-host routing answers
/// with the wrong vhost. Copying the dial address into `Host` is a routing
/// error, not a simplification.
#[derive(Debug, Clone)]
pub struct UpstreamSet {
    bases: Vec<UpstreamBase>,
    /// `-uphost` value; `None` means "use the first base's authority".
    host_override: Option<String>,
}

impl UpstreamSet {
    /// Parses a comma-separated list of `http://host[:port]` bases.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidUpstream`] when the list is empty or any entry
    /// is malformed.
    pub fn parse(spec: &str) -> crate::error::Result<Self> {
        Self::parse_with_host(spec, None)
    }

    /// Parses the bases and applies a `-uphost` override.
    ///
    /// `host` is the value sent as the `Host` header for every candidate;
    /// an empty string and `None` both mean "use the first base's authority",
    /// matching the flag's documented default. The value is **not** validated
    /// against the dial addresses: it is a virtual host name, so it is
    /// deliberately allowed to differ from them.
    ///
    /// # Errors
    ///
    /// Same as [`Self::parse`]; additionally rejects a `Host` value that
    /// cannot be represented in HTTP/1.1.
    pub fn parse_with_host(spec: &str, host: Option<&str>) -> crate::error::Result<Self> {
        let mut bases = Vec::new();
        for entry in spec.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            bases.push(UpstreamBase::parse(entry)?);
        }
        if bases.is_empty() {
            return Err(Error::InvalidUpstream {
                value: spec.to_owned(),
                reason: "at least one upstream is required",
            });
        }
        let host_override = match host.map(str::trim) {
            None | Some("") => None,
            Some(host) => {
                // `HeaderValue` is the same validation HTTP/1.1 applies when
                // the request is built; doing it here fails at startup instead
                // of on the first request.
                hyper::header::HeaderValue::from_str(host).map_err(|_| Error::InvalidUpstream {
                    value: host.to_owned(),
                    reason: "-uphost is not a valid HTTP header value",
                })?;
                Some(host.to_owned())
            }
        };
        Ok(Self {
            bases,
            host_override,
        })
    }

    /// The authority used for the `Host` header.
    ///
    /// The `-uphost` override when configured, otherwise the first base's
    /// authority. The override is what decouples the header from the dial
    /// address, so a loopback failover pair can still present its real vhost.
    #[must_use]
    pub fn authority(&self) -> &str {
        match self.host_override.as_deref() {
            Some(host) => host,
            None => self.bases.first().map_or("", |base| base.authority()),
        }
    }

    /// The `-uphost` override, when one was configured.
    #[must_use]
    pub fn host_override(&self) -> Option<&str> {
        self.host_override.as_deref()
    }

    /// Candidate count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bases.len()
    }

    /// Returns `true` when there are no candidates (never, after `parse`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bases.is_empty()
    }

    /// All candidate addresses, in order.
    #[must_use]
    pub fn candidates(&self) -> &[UpstreamBase] {
        &self.bases
    }
}

impl UpstreamBase {
    /// Parses an `http://host[:port]` base URL.
    ///
    /// Plain HTTP only: the test server terminates TLS for the tunnel and
    /// forwards cleartext to its upstream, so `https://` is rejected instead of
    /// silently downgraded.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidUpstream`] for anything that is not an absolute
    /// `http://` URL with a host and no path, query or fragment.
    pub fn parse(value: &str) -> Result<Self> {
        let trimmed = value.trim();
        let Some(rest) = trimmed.strip_prefix("http://") else {
            return Err(Error::InvalidUpstream {
                value: value.to_owned(),
                reason: "must start with http://",
            });
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Err(Error::InvalidUpstream {
                value: value.to_owned(),
                reason: "missing host",
            });
        }
        if rest.contains('/') || rest.contains('?') || rest.contains('#') {
            return Err(Error::InvalidUpstream {
                value: value.to_owned(),
                reason: "must not contain a path, query or fragment",
            });
        }

        let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
            let Some(close) = bracketed.find(']') else {
                return Err(Error::InvalidUpstream {
                    value: value.to_owned(),
                    reason: "unterminated IPv6 literal",
                });
            };
            let host = format!("[{}]", &bracketed[..close]);
            let suffix = &bracketed[close + 1..];
            let port = match suffix.strip_prefix(':') {
                Some(port) => parse_port(value, port)?,
                None if suffix.is_empty() => 80,
                None => {
                    return Err(Error::InvalidUpstream {
                        value: value.to_owned(),
                        reason: "unexpected bytes after IPv6 literal",
                    });
                }
            };
            (host, port)
        } else {
            match rest.rsplit_once(':') {
                Some((host, port)) => (host.to_owned(), parse_port(value, port)?),
                None => (rest.to_owned(), 80),
            }
        };

        if host.is_empty() {
            return Err(Error::InvalidUpstream {
                value: value.to_owned(),
                reason: "missing host",
            });
        }
        let authority = if port == 80 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        Ok(Self {
            host,
            port,
            authority,
        })
    }

    /// Host without IPv6 brackets, for DNS and `TcpStream::connect`.
    #[must_use]
    pub fn host(&self) -> &str {
        self.host.trim_start_matches('[').trim_end_matches(']')
    }

    /// TCP port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `host:port` used as the `Host` header value.
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.authority
    }
}

fn parse_port(value: &str, port: &str) -> Result<u16> {
    match port.parse::<u16>() {
        Ok(0) | Err(_) => Err(Error::InvalidUpstream {
            value: value.to_owned(),
            reason: "port must be an integer in 1..=65535",
        }),
        Ok(port) => Ok(port),
    }
}

/// An upstream request ready to forward.
#[derive(Debug)]
pub(crate) struct UpstreamRequest {
    /// HTTP method.
    pub(crate) method: Method,
    /// Origin-form path with query.
    pub(crate) path: String,
    /// Request headers with hop-by-hop fields already removed.
    pub(crate) headers: Headers,
    /// Plaintext request body.
    pub(crate) body: Bytes,
}

/// Timing settings for one upstream exchange.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UpstreamSettings {
    /// Deadline for TCP connect plus the HTTP/1 handshake.
    pub(crate) connect_timeout: Duration,
    /// Deadline for the response head.
    pub(crate) head_timeout: Duration,
}

/// A live upstream exchange: head information plus the two futures to drive.
#[derive(Debug)]
pub(crate) struct UpstreamResponse {
    /// Upstream status code.
    pub(crate) status: u16,
    /// Filtered response headers.
    pub(crate) headers: Headers,
    /// Task driving the HTTP/1 connection; aborting it closes the socket.
    pub(crate) connection: JoinHandle<()>,
    /// The response body stream.
    pub(crate) body: Incoming,
    /// Keep-alive sender; dropping it closes the upstream connection.
    pub(crate) sender: SendRequest<ClientBody>,
}

/// Bytes of a streaming (non-retained) response the pump may run ahead of the
/// downstream writer.
///
/// In retention mode the whole body must stay resident, so the pump never
/// waits. In streaming mode this is the only thing stopping a fast upstream
/// and a slow client from turning a live buffer into the whole body: a
/// `RESPONSE_CHUNK` carries at most 32 KiB, so 4 MiB is roughly 128 chunks of
/// slack — enough to absorb a scheduling hiccup without letting memory track
/// body size.
pub(crate) const STREAM_HIGH_WATER: u64 = 4 << 20;

/// How long the pump tolerates a downstream that consumes nothing.
///
/// A client that stops reading this long cannot resume anyway (the response is
/// un-retained by definition here), so stopping the upstream is the right move
/// rather than accumulating its body.
const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(120);

impl UpstreamResponse {
    /// Streams the body into `buffer` while driving the connection.
    ///
    /// Returns after the body ended and the buffer is marked complete, or
    /// after a failure was recorded in the buffer.
    ///
    /// `retain` is the retention handle when the request is resumable. It
    /// decides **where each chunk goes**: the disk spool when the deployment
    /// has a region, the resident buffer otherwise. It also charges the store
    /// budget as the body grows, which is what makes a growing retained body
    /// bounded rather than only charged at its length at insert time.
    pub(crate) async fn pump(
        self,
        buffer: Arc<BufferState>,
        idle_timeout: Duration,
        retain: Option<Arc<crate::spill::Retain>>,
    ) {
        let Self {
            connection,
            mut body,
            sender,
            ..
        } = self;
        // Keep the sender and the connection task alive until the body ends;
        // dropping either closes the upstream stream.
        let _sender = sender;
        loop {
            // Backpressure before the next read. Retention mode returns
            // immediately, so retained responses still buffer completely; a
            // streaming buffer stays at one chunk plus `STREAM_HIGH_WATER`.
            if !buffer
                .wait_for_room(STREAM_HIGH_WATER, STREAM_STALL_TIMEOUT)
                .await
            {
                buffer.fail(
                    wirecodes::DOWNSTREAM_GONE,
                    "the downstream stopped consuming the response",
                );
                break;
            }
            match timeout(idle_timeout, body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        // `data` is a slice of hyper's read window, not an
                        // allocation of its own. Both destinations detach it
                        // (`BufferState::push` for the resident buffer, the
                        // writer for the spill file), because a retained slice
                        // would pin the whole window and force the reader to
                        // reallocate on every read. See `buffer::detach_chunk`.
                        let data = data.clone();
                        match retain.as_ref() {
                            // The retention handle writes the bytes first and
                            // only then publishes the length, so a reader never
                            // sees an offset the file does not hold.
                            Some(retain) => retain.append(&buffer, data),
                            None => {
                                buffer.push(data);
                            }
                        }
                    }
                }
                Ok(Some(Err(_))) => {
                    buffer.fail(wirecodes::UPSTREAM_RESET, "upstream connection reset");
                    break;
                }
                Ok(None) => {
                    buffer.finish();
                    // The body is complete: this is the only moment a
                    // retained response can be committed to the region, and
                    // the commit is a rename plus a sidecar, not a copy — the
                    // bytes have been on disk since the first chunk.
                    if let Some(retain) = retain.as_ref() {
                        retain.persist(&buffer);
                    }
                    break;
                }
                Err(_) => {
                    buffer.fail(wirecodes::UPSTREAM_TIMEOUT, "upstream body went idle");
                    break;
                }
            }
        }
        connection.abort();
        let _ = connection.await;
    }
}

/// Dials the upstream, sends the request and returns once the response head
/// arrives.
///
/// # Errors
///
/// Returns an [`UpstreamFailure`] describing why no usable exchange was
/// established. The buffer is untouched in that case.
pub(crate) async fn execute(
    upstreams: &UpstreamSet,
    request: UpstreamRequest,
    settings: UpstreamSettings,
    buffer: &BufferState,
) -> std::result::Result<UpstreamResponse, UpstreamFailure> {
    // Failover happens **only while dialling**: once a connection is
    // established the request goes out on it, because the body may already be
    // partially written and replaying it on another candidate is not safe.
    // That matches the Go server's `upstreamSet.dial`, which retries the
    // candidates inside `DialContext` and nothing else.
    let mut last_error = UpstreamFailure::Connect;
    let mut dialed = None;
    for candidate in upstreams.candidates() {
        let connect = timeout(
            settings.connect_timeout,
            TcpStream::connect((candidate.host(), candidate.port())),
        )
        .await;
        let tcp = match connect {
            Err(_) | Ok(Err(_)) => continue,
            Ok(Ok(tcp)) => tcp,
        };
        // Best effort: an error here costs latency, never correctness.
        let _ = tcp.set_nodelay(true);
        let io = TokioIo::new(tcp);
        let handshake = hyper::client::conn::http1::handshake(io);
        match timeout(settings.connect_timeout, handshake).await {
            Err(_) | Ok(Err(_)) => {
                last_error = UpstreamFailure::Connect;
                continue;
            }
            Ok(Ok(pair)) => {
                dialed = Some(pair);
                break;
            }
        }
    }
    let Some((mut sender, connection)) = dialed else {
        return Err(last_error);
    };

    let request =
        build_http_request(upstreams.authority(), request).map_err(UpstreamFailure::Invalid)?;

    // `send_request` only queues the request; the connection future must run
    // concurrently for it to be written and for the response to come back.
    // The guard aborts that task if this function is dropped (a cancel during
    // the head wait) or returns an error, so no half-open upstream survives.
    let connection = ConnectionGuard::spawn(connection);
    let head = timeout(settings.head_timeout, sender.send_request(request)).await;
    let response: HttpResponse<Incoming> = match head {
        Err(_) => return Err(UpstreamFailure::TimeoutNoHead),
        Ok(Err(_)) => return Err(UpstreamFailure::BadResponse),
        Ok(Ok(response)) => response,
    };
    let connection = connection
        .into_handle()
        .ok_or_else(|| UpstreamFailure::BadResponse)?;

    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let headers = convert_headers(&parts.headers);
    buffer.set_head(status, headers.clone());

    Ok(UpstreamResponse {
        status,
        headers,
        connection,
        body,
        sender,
    })
}

/// Owns the connection task during the head wait.
///
/// [`execute`] spawns the HTTP/1 connection so `send_request` can be written
/// and answered. If the exchange is dropped (client cancelled or disconnected)
/// or fails, the guard aborts the task so the upstream socket closes too.
struct ConnectionGuard {
    handle: Option<JoinHandle<()>>,
}

impl ConnectionGuard {
    /// Spawns the connection future on the current runtime.
    fn spawn(connection: UpstreamConnection) -> Self {
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        Self {
            handle: Some(handle),
        }
    }

    /// Hands the task over to the caller, or `None` when it already finished.
    fn into_handle(mut self) -> Option<JoinHandle<()>> {
        self.handle.take()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Builds the forwarded request.
///
/// `authority` is the `Host` value, and it is passed in rather than taken from
/// a `UpstreamBase` for two reasons: with failover the dial address varies per
/// candidate while the authority must stay fixed, and with `-uphost` the
/// authority is a virtual host name that is deliberately unrelated to the
/// address. A client-supplied `Host` is still dropped — the upstream authority
/// is the server's decision, matching the Go server's `req.Host = -uphost`.
fn build_http_request(
    authority: &str,
    request: UpstreamRequest,
) -> Result<HttpRequest<ClientBody>> {
    let mut builder = HttpRequest::builder()
        .method(request.method)
        .uri(request.path.as_str());
    for header in request.headers.iter() {
        // A client cannot choose the upstream authority: `-uphost` (or the
        // first base) decides it. Dropping the header here is what makes that
        // decision authoritative instead of a default a client can override.
        if header.name.eq_ignore_ascii_case("host") {
            continue;
        }
        let name = hyper::header::HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| {
            Error::InvalidUpstream {
                value: header.name.clone(),
                reason: "header name cannot be represented in HTTP/1.1",
            }
        })?;
        let value = hyper::header::HeaderValue::from_str(&header.value).map_err(|_| {
            Error::InvalidUpstream {
                value: header.value.clone(),
                reason: "header value cannot be represented in HTTP/1.1",
            }
        })?;
        builder = builder.header(name, value);
    }
    builder = builder.header(hyper::header::HOST, authority);
    builder
        .body(ClientBody::new(request.body))
        .map_err(|_| Error::InvalidUpstream {
            value: request.path,
            reason: "invalid request target",
        })
}

/// Copies upstream response headers, dropping hop-by-hop and framing fields.
/// Converts an upstream [`HeaderMap`] into the wire header list.
///
/// **Iterates every value of every name**, not `HeaderMap::iter()`: that
/// iterator yields one entry per name, so a response with two `set-cookie`
/// headers would reach the client with only one of them. The Go server keeps
/// both, and a dropped `set-cookie` is a silently broken login.
fn convert_headers(headers: &HeaderMap) -> Headers {
    let mut out = Headers::with_capacity(headers.len());
    for name in headers.keys() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "content-length"
        ) {
            continue;
        }
        // Every value under this name, in arrival order.
        for value in headers.get_all(name).iter() {
            if let Ok(text) = value.to_str() {
                out.push_header(Header::new(name.as_str(), text));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bases() {
        let base = UpstreamBase::parse("http://127.0.0.1:9000").unwrap();
        assert_eq!(base.host(), "127.0.0.1");
        assert_eq!(base.port(), 9000);
        assert_eq!(base.authority(), "127.0.0.1:9000");

        let base = UpstreamBase::parse("http://example.test/").unwrap();
        assert_eq!(base.port(), 80);
        assert_eq!(base.authority(), "example.test");

        let base = UpstreamBase::parse("http://[::1]:8080").unwrap();
        assert_eq!(base.host(), "::1");
        assert_eq!(base.port(), 8080);
        assert_eq!(base.authority(), "[::1]:8080");
    }

    #[test]
    fn rejects_bad_bases() {
        for value in [
            "https://example.test",
            "example.test",
            "http://",
            "http://example.test/path",
            "http://example.test:0",
            "http://[::1",
        ] {
            assert!(
                UpstreamBase::parse(value).is_err(),
                "{value} must be rejected"
            );
        }
    }

    #[test]
    fn drops_framing_headers_from_responses() {
        let mut map = HeaderMap::new();
        map.insert("content-type", "text/plain".parse().unwrap());
        map.insert("transfer-encoding", "chunked".parse().unwrap());
        map.insert("connection", "keep-alive".parse().unwrap());
        let headers = convert_headers(&map);
        let names: Vec<&str> = headers.iter().map(|header| header.name.as_str()).collect();
        assert_eq!(names, ["content-type"]);
    }

    #[test]
    fn a_comma_separated_list_parses_into_candidates() {
        let set = UpstreamSet::parse("http://127.0.0.1:9001,http://127.0.0.1:9002").expect("parse");
        assert_eq!(set.len(), 2);
        assert_eq!(set.candidates()[0].port(), 9001);
        assert_eq!(set.candidates()[1].port(), 9002);
        // With no -uphost the Host header comes from the first candidate and
        // does not change with the address.
        assert_eq!(set.authority(), "127.0.0.1:9001");
        assert_eq!(set.host_override(), None);
    }

    /// `-uphost` decouples the `Host` header from the dial address.
    ///
    /// This is the deployment shape that needs it: two loopback candidates
    /// (blue-green) behind one virtual host. Without the override the upstream
    /// receives `127.0.0.1:8080` as `Host` and answers with the wrong vhost.
    #[test]
    fn an_uphost_override_wins_over_the_first_base() {
        let set = UpstreamSet::parse_with_host(
            "http://127.0.0.1:8080,http://127.0.0.1:8081",
            Some("tunnel.example.com"),
        )
        .expect("parse");
        assert_eq!(set.len(), 2, "the override must not change the candidates");
        assert_eq!(set.candidates()[0].port(), 8080);
        assert_eq!(set.candidates()[1].port(), 8081);
        assert_eq!(set.authority(), "tunnel.example.com");
        assert_eq!(set.host_override(), Some("tunnel.example.com"));
    }

    /// Empty and missing overrides are the same thing: "no override".
    ///
    /// A deploy script that expands an unset variable must not turn into
    /// `Host: ` (an empty header), which is a malformed request.
    #[test]
    fn an_empty_override_falls_back_to_the_first_base() {
        for host in [None, Some(""), Some("   ")] {
            let set = UpstreamSet::parse_with_host("http://127.0.0.1:9001", host).expect("parse");
            assert_eq!(set.authority(), "127.0.0.1:9001");
            assert_eq!(set.host_override(), None);
        }
    }

    /// An unrepresentable override fails at startup, not on the first request.
    #[test]
    fn an_invalid_override_is_rejected() {
        let error = UpstreamSet::parse_with_host("http://127.0.0.1:9001", Some("bad\nhost"))
            .expect_err("newline in a header value");
        assert!(format!("{error}").contains("-uphost"), "{error}");
    }

    /// The client still cannot choose the upstream authority.
    ///
    /// A forwarded request must carry the configured authority even when the
    /// client sent its own `Host`.
    #[test]
    fn a_client_host_header_is_replaced_by_the_configured_authority() {
        let mut headers = Headers::new();
        headers.push_header(Header::new("host", "attacker.example"));
        headers.push_header(Header::new("accept", "*/*"));
        let request = UpstreamRequest {
            method: Method::GET,
            path: "/v1/models".to_owned(),
            headers,
            body: Bytes::new(),
        };
        let built = build_http_request("tunnel.example.com", request).expect("build");
        assert_eq!(
            built.headers().get(hyper::header::HOST).unwrap(),
            "tunnel.example.com"
        );
        assert_eq!(built.headers().get("accept").unwrap(), "*/*");
        assert!(built.headers().get("host").is_some());
        assert_eq!(
            built.headers().get_all("host").iter().count(),
            1,
            "exactly one Host line must reach the upstream"
        );
    }

    #[test]
    fn whitespace_and_trailing_commas_are_tolerated() {
        // Deployment scripts concatenate flags; a stray space must not become
        // a candidate.
        let set =
            UpstreamSet::parse(" http://127.0.0.1:9001 , ,http://127.0.0.1:9002 ").expect("parse");
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn an_empty_list_is_rejected() {
        let error = UpstreamSet::parse("  ,  ,  ").expect_err("empty");
        assert!(
            format!("{error}").contains("at least one upstream"),
            "{error}"
        );
    }

    #[test]
    fn a_malformed_entry_rejects_the_whole_list() {
        // A typo must fail at startup, not silently reduce the candidate set.
        let error = UpstreamSet::parse("http://127.0.0.1:9001,https://x").expect_err("bad entry");
        assert!(format!("{error}").contains("http://"), "{error}");
    }

    #[test]
    fn a_single_base_still_works() {
        let set = UpstreamSet::parse("http://127.0.0.1:9001").expect("parse");
        assert_eq!(set.len(), 1);
        assert_eq!(set.authority(), "127.0.0.1:9001");
    }

    #[test]
    fn every_value_of_a_repeated_header_survives() {
        // `HeaderMap::iter()` yields one entry per name, so a naive conversion
        // silently drops the second `set-cookie` — a broken login that looks
        // like a working response.
        let mut map = HeaderMap::new();
        map.append("set-cookie", "a=1".parse().unwrap());
        map.append("set-cookie", "b=2".parse().unwrap());
        map.insert("content-type", "text/plain".parse().unwrap());

        let headers = convert_headers(&map);
        let cookies: Vec<&str> = headers
            .iter()
            .filter(|header| header.name == "set-cookie")
            .map(|header| header.value.as_str())
            .collect();
        assert_eq!(
            cookies,
            ["a=1", "b=2"],
            "both cookies must reach the client"
        );
    }
}
