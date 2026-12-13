//! Outbound proxy dialing (feature `proxy-dial`).
//!
//! This round implements plain HTTP `CONNECT` to the proxy. SOCKS5 and proxy
//! authentication parse but return a clear [`TransportError::Unsupported`]
//! until they are implemented.
//!
//! The returned [`TcpStream`] is a raw tunnel to the target. To speak TLS
//! through it, pass it to
//! [`TlsConnector::connect_over`](crate::tls::TlsConnector::connect_over) or use
//! [`TlsConnector::connect_via_proxy`](crate::tls::TlsConnector::connect_via_proxy).
//!
//! Two target modes are supported:
//!
//! - [`dial_via_proxy`] takes a [`SocketAddr`], so the target is resolved
//!   locally before the CONNECT request is sent.
//! - [`dial_via_proxy_authority`] sends a validated `host:port` authority to
//!   the proxy, which performs remote DNS (the `socks5h`-style behavior, also
//!   valid for HTTP CONNECT).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;

use crate::error::TransportError;

/// Default deadline for proxy connect, CONNECT exchange and DNS resolution.
pub const DEFAULT_PROXY_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_RESPONSE_HEAD: usize = 8 * 1024;

/// Proxy protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyProtocol {
    /// HTTP `CONNECT` over plain TCP.
    HttpConnect,
    /// SOCKS5 (not implemented yet).
    Socks5,
}

/// A parsed proxy endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySpec {
    /// Wire protocol used to reach the proxy.
    pub protocol: ProxyProtocol,
    /// Proxy host name or IP literal.
    pub host: String,
    /// Proxy TCP port.
    pub port: u16,
}

impl ProxySpec {
    /// Parses `http://host[:port]`, `socks5://host[:port]` or
    /// `socks5h://host[:port]`.
    ///
    /// The scheme is matched case-insensitively. A single trailing `/` is
    /// allowed; other paths, query strings and fragments are rejected.
    /// Credentials return [`TransportError::Unsupported`] because proxy
    /// authentication is not implemented yet. `http` defaults to port 80 and
    /// the SOCKS schemes to port 1080 when no port is given. IPv6 literals must
    /// be bracketed.
    pub fn parse(url: &str) -> Result<Self, TransportError> {
        let (scheme, rest) = url.split_once("://").ok_or_else(|| {
            TransportError::config(format!(
                "proxy URL must start with http://, socks5:// or socks5h://: {url}"
            ))
        })?;
        let protocol = if scheme.eq_ignore_ascii_case("http") {
            ProxyProtocol::HttpConnect
        } else if scheme.eq_ignore_ascii_case("https") {
            return Err(TransportError::Unsupported {
                what: "HTTPS proxy transport",
            });
        } else if scheme.eq_ignore_ascii_case("socks5") || scheme.eq_ignore_ascii_case("socks5h") {
            ProxyProtocol::Socks5
        } else {
            return Err(TransportError::config(format!(
                "unsupported proxy scheme {scheme:?}: expected http, socks5 or socks5h"
            )));
        };

        // Allow the common `http://host:port/` spelling, but no real path.
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Err(TransportError::config("proxy URL has no host"));
        }
        if rest.contains('/') || rest.contains('?') || rest.contains('#') {
            return Err(TransportError::config(
                "proxy URL must not contain a path, query or fragment",
            ));
        }
        if rest.contains('@') {
            return Err(TransportError::Unsupported {
                what: "proxy authentication",
            });
        }

        let authority = split_host_port(rest)?;
        validate_host(authority.host, authority.bracketed)?;
        let port = match authority.port {
            Some(port) => parse_port(port, "proxy port")?,
            None => match protocol {
                ProxyProtocol::HttpConnect => 80,
                ProxyProtocol::Socks5 => 1080,
            },
        };
        Ok(Self {
            protocol,
            host: authority.host.to_owned(),
            port,
        })
    }

    /// `host:port`, with brackets around IPv6 literals.
    pub fn authority(&self) -> String {
        format_authority(&self.host, self.port)
    }
}

struct Authority<'a> {
    host: &'a str,
    port: Option<&'a str>,
    bracketed: bool,
}

fn split_host_port(authority: &str) -> Result<Authority<'_>, TransportError> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| TransportError::config("authority has an unterminated IPv6 literal"))?;
        let host = &stripped[..end];
        let rest = &stripped[end + 1..];
        if host.is_empty() {
            return Err(TransportError::config("authority has an empty host"));
        }
        let port = if rest.is_empty() {
            None
        } else {
            Some(rest.strip_prefix(':').ok_or_else(|| {
                TransportError::config("unexpected characters after the IPv6 literal")
            })?)
        };
        Ok(Authority {
            host,
            port,
            bracketed: true,
        })
    } else {
        if authority.is_empty() {
            return Err(TransportError::config("authority has an empty host"));
        }
        Ok(match authority.rsplit_once(':') {
            Some((host, port)) => {
                if host.is_empty() {
                    return Err(TransportError::config("authority has an empty host"));
                }
                Authority {
                    host,
                    port: Some(port),
                    bracketed: false,
                }
            }
            None => Authority {
                host: authority,
                port: None,
                bracketed: false,
            },
        })
    }
}

fn validate_host(host: &str, bracketed: bool) -> Result<(), TransportError> {
    if host.is_empty() {
        return Err(TransportError::config("authority has an empty host"));
    }
    if bracketed {
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(TransportError::config(format!(
                "invalid bracketed IPv6 literal {host:?}"
            )));
        }
        return Ok(());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_ipv4() {
            return Ok(());
        }
        return Err(TransportError::config(
            "IPv6 literals must be bracketed, for example [::1]:443",
        ));
    }
    if host.contains(':') {
        return Err(TransportError::config(
            "IPv6 literals must be bracketed, for example [::1]:443",
        ));
    }
    if host.len() > 253 {
        return Err(TransportError::config("host name is longer than 253 bytes"));
    }
    if !host
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err(TransportError::config(format!(
            "host name {host:?} contains invalid characters"
        )));
    }
    if host
        .split('.')
        .any(|label| label.is_empty() || label.len() > 63)
    {
        return Err(TransportError::config(format!(
            "host name {host:?} has an empty or oversized DNS label"
        )));
    }
    Ok(())
}

fn parse_port(port: &str, what: &str) -> Result<u16, TransportError> {
    let port = port
        .parse::<u16>()
        .map_err(|err| TransportError::config(format!("invalid {what} {port:?}: {err}")))?;
    if port == 0 {
        return Err(TransportError::config(format!("{what} must not be zero")));
    }
    Ok(port)
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Validates a `host:port` authority for remote proxy DNS.
///
/// The host must be an IP literal (IPv6 bracketed) or an ASCII DNS name made
/// of letters, digits, `-`, `_` and `.`; control characters, whitespace, `/`,
/// `@` and `:` outside an IPv6 literal are rejected. The port must be
/// non-zero.
pub fn validate_authority(authority: &str) -> Result<(), TransportError> {
    let split = split_host_port(authority)?;
    validate_host(split.host, split.bracketed)?;
    let port = split.port.ok_or_else(|| {
        TransportError::config(format!("target authority {authority:?} has no port"))
    })?;
    parse_port(port, "target port")?;
    Ok(())
}

/// Dials `target` through `proxy` with [`DEFAULT_PROXY_DIAL_TIMEOUT`].
pub async fn dial_via_proxy(
    proxy: &ProxySpec,
    target: SocketAddr,
) -> Result<TcpStream, TransportError> {
    dial_via_proxy_with_timeout(proxy, target, DEFAULT_PROXY_DIAL_TIMEOUT).await
}

/// Dials `target` through `proxy`.
///
/// The target is resolved locally and the CONNECT authority is the resulting
/// IP literal. On success the returned stream is the raw tunnel to `target`.
/// The deadline covers proxy DNS resolution, every proxy TCP connect attempt
/// and the CONNECT response.
///
/// A deadline hit is [`TransportError::Proxy`], not [`TransportError::Timeout`]:
/// the proxy (not the target) failed to answer the exchange, and calling it a
/// timeout of the tunnel would put a proxy fault in the same bucket as a
/// server that stopped answering TLS.
pub async fn dial_via_proxy_with_timeout(
    proxy: &ProxySpec,
    target: SocketAddr,
    deadline: Duration,
) -> Result<TcpStream, TransportError> {
    proxy_connect(proxy, &target.to_string(), deadline).await
}

/// Runs the `CONNECT` exchange under one deadline, with proxy-path errors.
async fn proxy_connect(
    proxy: &ProxySpec,
    authority: &str,
    deadline: Duration,
) -> Result<TcpStream, TransportError> {
    match proxy.protocol {
        ProxyProtocol::HttpConnect => timeout(deadline, http_connect(proxy, authority))
            .await
            .map_err(|_| {
                // `TransportError::Proxy`'s Display already prefixes `proxy error:`,
                // so the message starts at `CONNECT`.
                TransportError::proxy(format!(
                    "CONNECT to {authority} through {} did not complete within {deadline:?} \
                 (the proxy never answered the CONNECT exchange; no TLS was attempted)",
                    proxy.authority()
                ))
            })?,
        ProxyProtocol::Socks5 => Err(socks5_not_implemented(proxy, authority)),
    }
}

/// A SOCKS5 proxy route is a **proxy-path** refusal, not a protocol event.
///
/// `socks5://` parses (its URL is valid) but the transport dials only HTTP
/// `CONNECT` today. The refusal therefore belongs to the proxy route the user
/// configured: it names the proxy and the target, and it carries the
/// `proxy error:` prefix so the failure buckets file it under the proxy path.
/// Before #23 it was a bare [`TransportError::Unsupported`] (`SOCKS5 proxy
/// dialing is not implemented yet`), which the client mapped to
/// `SessionError::Protocol` and the panel printed as
/// `protocol violation: SOCKS5 proxy dialing is not implemented yet` — a
/// protocol violation claimed for something no wire ever carried.
fn socks5_not_implemented(proxy: &ProxySpec, authority: &str) -> TransportError {
    TransportError::proxy(format!(
        "CONNECT to {authority} through {} uses SOCKS5, which this build does not dial \
         (HTTP CONNECT works; leave this route disabled or switch its proxy to http://)",
        proxy.authority()
    ))
}

/// Resolves `host` locally and dials the resulting addresses through `proxy`
/// with [`DEFAULT_PROXY_DIAL_TIMEOUT`].
pub async fn dial_via_proxy_host(
    proxy: &ProxySpec,
    host: &str,
    port: u16,
) -> Result<TcpStream, TransportError> {
    dial_via_proxy_host_with_timeout(proxy, host, port, DEFAULT_PROXY_DIAL_TIMEOUT).await
}

/// Resolves `host` locally and dials the resulting addresses through `proxy`.
///
/// Addresses are tried in resolver order; the CONNECT authority is the
/// resolved IP literal, so the proxy does not perform DNS for the target. The
/// whole operation shares one deadline.
pub async fn dial_via_proxy_host_with_timeout(
    proxy: &ProxySpec,
    host: &str,
    port: u16,
    deadline: Duration,
) -> Result<TcpStream, TransportError> {
    // Local DNS accepts a host name or an IP literal (IPv4, or unbracketed
    // IPv6 as expected by the resolver); the CONNECT authority is then built
    // by `SocketAddr`, which adds IPv6 brackets.
    if host.parse::<IpAddr>().is_err() {
        validate_host(host, false)?;
    }
    if port == 0 {
        return Err(TransportError::config("target port must not be zero"));
    }
    match proxy.protocol {
        ProxyProtocol::HttpConnect => {
            let exchange = async {
                let addresses: Vec<SocketAddr> = lookup_host((host, port))
                    .await
                    .map_err(|source| {
                        // The target could not be resolved locally, but the
                        // failure belongs to this proxy route: the target has
                        // nothing to do with the tunnel, and a bare `Dns` would
                        // be filed as a transport fault with no proxy named.
                        dns_target_error(&proxy.authority(), &format!("{host}:{port}"), source)
                    })?
                    .collect();
                let mut last_error = None;
                for target in addresses {
                    match http_connect(proxy, &target.to_string()).await {
                        Ok(stream) => return Ok(stream),
                        Err(error) => last_error = Some(error),
                    }
                }
                Err(last_error.unwrap_or_else(|| {
                    TransportError::proxy(format!(
                        "DNS lookup for the target {host}:{port} returned no addresses, so the \
                         proxy {} was never asked",
                        proxy.authority()
                    ))
                }))
            };
            timeout(deadline, exchange).await.map_err(|_| {
                TransportError::proxy(format!(
                    "CONNECT for {host}:{port} through {} did not complete within \
                         {deadline:?} (the proxy never answered the CONNECT exchange; no TLS \
                         was attempted)",
                    proxy.authority()
                ))
            })?
        }
        ProxyProtocol::Socks5 => Err(socks5_not_implemented(proxy, &format!("{host}:{port}"))),
    }
}

/// Sends `authority` to `proxy` for remote DNS and returns the raw tunnel.
///
/// The authority is validated with [`validate_authority`] and passed verbatim
/// in the CONNECT request, so the proxy resolves the host name (the
/// `socks5h`-style behavior, also valid for HTTP CONNECT). Uses
/// [`DEFAULT_PROXY_DIAL_TIMEOUT`].
pub async fn dial_via_proxy_authority(
    proxy: &ProxySpec,
    authority: &str,
) -> Result<TcpStream, TransportError> {
    dial_via_proxy_authority_with_timeout(proxy, authority, DEFAULT_PROXY_DIAL_TIMEOUT).await
}

/// Sends a validated `host:port` authority to `proxy` for remote DNS.
///
/// The deadline covers proxy DNS resolution, TCP connect and the CONNECT
/// response.
pub async fn dial_via_proxy_authority_with_timeout(
    proxy: &ProxySpec,
    authority: &str,
    deadline: Duration,
) -> Result<TcpStream, TransportError> {
    validate_authority(authority)?;
    proxy_connect(proxy, authority, deadline).await
}

async fn http_connect(proxy: &ProxySpec, authority: &str) -> Result<TcpStream, TransportError> {
    let mut stream = connect_proxy(proxy).await?;
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    read_connect_response(proxy, authority, &mut stream).await?;
    Ok(stream)
}

/// Attributes a **proxy host** name that failed to resolve (#23).
///
/// The name that failed is the proxy's own, so the failure belongs to the
/// proxy path: the variant is [`TransportError::Proxy`], whose Display supplies
/// the `proxy error:` prefix the failure buckets key on, and the message names
/// the exact `host:port` the user configured. The resolver's own words are
/// kept in the message and the error in the chain, because they are what
/// distinguishes NXDOMAIN from a timeout or a broken resolver.
///
/// Pure on purpose: the source is a parameter, so the attribution can be
/// pinned without a resolver. The integration test that dialed a `.invalid`
/// proxy name relied on the **host's** resolver answering NXDOMAIN inside a
/// 500 ms dial budget; on the Linux CI runner it did not, and the outer CONNECT
/// deadline fired first (`CONNECT … did not complete within 500ms`). That
/// measured resolver latency, not this crate.
pub(crate) fn dns_proxy_error(
    proxy: &str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> TransportError {
    TransportError::proxy_with_source(
        format!("DNS lookup for the proxy {proxy} failed: {source}"),
        source,
    )
}

/// Attributes a **target** name that failed local resolution on a proxy route.
///
/// The target has nothing to do with the tunnel, and a bare
/// [`TransportError::Dns`] would be filed as a transport fault with no proxy
/// named, so the failure is the proxy path's: [`TransportError::Proxy`], naming
/// both ends. The caller must have already established that the route is a
/// proxy route; this function adds no route logic.
///
/// Pure for the same reason as [`dns_proxy_error`]: the outcome must not depend
/// on how the host's resolver fails or how fast.
pub(crate) fn dns_target_error(
    proxy: &str,
    target: &str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> TransportError {
    TransportError::proxy_with_source(
        format!(
            "DNS lookup for the target {target} failed before the proxy {proxy} was asked: {source}"
        ),
        source,
    )
}

/// Dials the **proxy itself**. Every failure here is a proxy-path failure, so
/// each is wrapped as [`TransportError::Proxy`] carrying the proxy's own
/// `host:port` — the target never enters this function.
///
/// Before #23 a refused proxy (`Clash` not running on `127.0.0.1:17890`) came
/// back as a bare [`TransportError::Connect`], which the client mapped to
/// `SessionError::Io`. Its text read `TCP connect to 127.0.0.1:17890 failed:
/// connection refused` — no mention of a proxy, so the GUI's failure buckets
/// filed the most common real-world failure (the proxy is not started) under
/// 「其它」. Wrapping it keeps the proxy attribution that the rest of this
/// module already has.
async fn connect_proxy(proxy: &ProxySpec) -> Result<TcpStream, TransportError> {
    let proxy_authority = proxy.authority();
    let addresses: Vec<SocketAddr> = lookup_host((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|source| {
            // A proxy host name that does not resolve is the proxy's fault,
            // not the target's: the target has not been named yet.
            dns_proxy_error(&proxy_authority, source)
        })?
        .collect();
    let mut last_error = None;
    for addr in addresses {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                stream.set_nodelay(true).map_err(|source| {
                    TransportError::proxy_with_source(
                        format!("the proxy socket {addr} could not be configured: {source}"),
                        source,
                    )
                })?;
                return Ok(stream);
            }
            Err(source) => {
                last_error = Some(TransportError::proxy_with_source(
                    format!(
                        "TCP connect to the proxy {addr} failed: {source} (is the proxy running?)"
                    ),
                    source,
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        TransportError::proxy(format!(
            "DNS lookup for the proxy {proxy_authority} returned no addresses"
        ))
    }))
}

/// Reads the `CONNECT` answer, attributing the proxy's **own** status to the
/// proxy path.
///
/// `authority` is the target the `CONNECT` named, so a failure names both
/// ends: the target (which the proxy could not reach) and the proxy (which
/// answered). Before #23 only the status number and the generic target
/// appeared, and a `407` read `proxy error: CONNECT to the target answered
/// status 407: the proxy requires authentication…` — no target address, no
/// proxy address, so two proxy routes failing at once were indistinguishable
/// in a one-line UI.
async fn read_connect_response(
    proxy: &ProxySpec,
    authority: &str,
    stream: &mut TcpStream,
) -> Result<(), TransportError> {
    loop {
        let head = read_response_head(stream).await?;
        let status = parse_status_line(&head)?;
        // Skip informational responses such as `100 Continue`.
        if (100..200).contains(&status) {
            continue;
        }
        if !(200..300).contains(&status) {
            // The proxy's own answer, not anything the target sent. The proxy
            // **did** answer, which is why the wording says so: a 407 is
            // "authentication required", not "no answer". The reason text is a
            // function of the status so a future status cannot silently reuse
            // the 407 sentence (a mutation that flattens this to a constant
            // must fail `proxy_status_reason_is_a_function_of_the_status`).
            return Err(TransportError::proxy(format!(
                "CONNECT to {authority} through {} answered status {status}: {}",
                proxy.authority(),
                connect_refusal_reason(status)
            )));
        }
        return Ok(());
    }
}

/// Why the proxy refused a `CONNECT`, in the proxy's own terms.
///
/// `407` and `403` are the two the field reports (`407` = credentials
/// required, `403` = a policy refusal), and they are **different** facts: the
/// proxy answered in both cases, so neither may be described as "no answer".
/// Everything else gets the status-specific fallback, which still says the
/// proxy answered.
fn connect_refusal_reason(status: u16) -> &'static str {
    match status {
        407 => "the proxy requires authentication, and this client sends no credentials",
        403 => "the proxy's policy refused this target (no credentials were required)",
        _ => "the proxy refused the CONNECT request, so the connection never reached TLS",
    }
}

async fn read_response_head(stream: &mut TcpStream) -> Result<Vec<u8>, TransportError> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        if head.len() >= MAX_RESPONSE_HEAD {
            return Err(TransportError::proxy("proxy response head exceeds 8 KiB"));
        }
        let read = stream.read(&mut byte).await?;
        if read == 0 {
            return Err(TransportError::proxy(
                "proxy closed before completing the CONNECT response",
            ));
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return Ok(head);
        }
    }
}

fn parse_status_line(head: &[u8]) -> Result<u16, TransportError> {
    // Header fields may carry arbitrary obs-text bytes; only the status line
    // is constrained to ASCII.
    let line_end = head
        .windows(2)
        .position(|window| window == b"\r\n")
        .ok_or_else(|| TransportError::proxy("proxy response has no status line"))?;
    let status_line = std::str::from_utf8(&head[..line_end])
        .ok()
        .filter(|line| line.is_ascii())
        .ok_or_else(|| TransportError::proxy("proxy status line is not valid ASCII"))?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().ok_or_else(|| {
        TransportError::proxy(format!("malformed proxy status line: {status_line:?}"))
    })?;
    if !version.starts_with("HTTP/") {
        return Err(TransportError::proxy(format!(
            "malformed proxy status line: {status_line:?}"
        )));
    }
    parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| {
            TransportError::proxy(format!("malformed proxy status line: {status_line:?}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `CONNECT` refusal reason is a **function of the status**, so the
    /// two statuses the field reports cannot collapse into one sentence.
    ///
    /// The mutation this pins: replacing `connect_refusal_reason` with a
    /// constant (`|_| "the proxy refused the CONNECT request"`) leaves the
    /// whole suite green before this test exists, and makes a 407 read as a
    /// policy refusal. A 407 is credentials; a 403 is policy — both are the
    /// proxy **answering**, never "no answer".
    #[test]
    fn proxy_status_reason_is_a_function_of_the_status() {
        let auth = connect_refusal_reason(407);
        let policy = connect_refusal_reason(403);
        let other = connect_refusal_reason(500);
        assert!(
            auth.contains("authentication"),
            "407 must say credentials are required: {auth}"
        );
        assert!(
            policy.contains("policy"),
            "403 must say the policy refused: {policy}"
        );
        assert_ne!(auth, policy, "407 and 403 are different facts");
        assert_ne!(auth, other, "407 must not reuse the generic status text");
        assert_ne!(policy, other);
        // Every reason says the proxy answered, because the status arrived.
        // "No answer" is the timeout arm's sentence, not this one.
        for reason in [auth, policy, other] {
            assert!(
                !reason.contains("no answer") && !reason.contains("never answered"),
                "{reason}"
            );
        }
    }

    /// A **proxy** host name that failed to resolve is a proxy fault naming
    /// both the proxy and the resolver's reason (#23).
    ///
    /// This replaces the integration test
    /// `proxy::an_unresolvable_proxy_host_is_a_proxy_error`, which dialed
    /// `no-such-proxy-host.example.invalid` under a 500 ms deadline and asserted
    /// the message said `DNS lookup`. On the Linux CI runner the local resolver
    /// did not answer NXDOMAIN inside that budget, the outer CONNECT deadline
    /// fired first (`CONNECT to 127.0.0.1:443 through
    /// no-such-proxy-host.example.invalid:17890 did not complete within 500ms`),
    /// and the assertion failed. That test measured resolver latency; this one
    /// measures the attribution, with no resolver or socket in the call.
    ///
    /// The mutation this pins: making the DNS branch return
    /// `TransportError::Dns { .. }` (the pre-#23 shape) or a `Connect`/`Io`
    /// instead fails the variant assertion, and dropping the proxy authority
    /// from the message fails the text assertions — `Dns` would print `DNS
    /// lookup for …` with no `proxy error:` prefix and no proxy address.
    #[test]
    fn a_proxy_dns_failure_is_a_proxy_error_naming_the_proxy() {
        let source = std::io::Error::other("Temporary failure in name resolution");
        let error = dns_proxy_error("no-such-proxy-host.example.invalid:17890", source);

        let TransportError::Proxy { message, .. } = &error else {
            panic!("an unresolvable proxy is a proxy fault, got {error:?}");
        };
        assert!(
            message.contains("no-such-proxy-host.example.invalid:17890"),
            "the message must name the proxy: {message}"
        );
        assert!(message.contains("DNS lookup"), "{message}");
        assert!(message.contains("proxy"), "{message}");
        assert!(
            message.contains("Temporary failure in name resolution"),
            "the resolver's own words must survive: {message}"
        );
        let text = error.to_string();
        assert!(text.starts_with("proxy error: "), "{text}");
        assert!(!text.contains("protocol violation"), "{text}");
        // The two sentences must not collapse: the timeout arm says the proxy
        // never answered, which is not what a failed lookup observed.
        assert!(!text.contains("did not complete"), "{text}");
        assert!(
            std::error::Error::source(&error).is_some(),
            "the resolver error stays chained"
        );
    }

    /// A **target** name that failed local resolution on a proxy route is a
    /// proxy error naming both ends, and never a protocol violation (#23).
    ///
    /// Pins the branch that `dial_via_proxy_host_with_timeout` takes before the
    /// proxy is asked. No resolver is involved here: the source is injected.
    ///
    /// The mutation this pins: returning a bare `TransportError::Dns` fails the
    /// variant and drops the `proxy error:` prefix *and* the proxy address; the
    /// target address disappearing fails the text assertion.
    #[test]
    fn a_target_dns_failure_on_a_proxy_route_names_both_ends() {
        let source = std::io::Error::other("Temporary failure in name resolution");
        let error = dns_target_error(
            "127.0.0.1:17890",
            "no-such-target.example.invalid:443",
            source,
        );

        let TransportError::Proxy { message, .. } = &error else {
            panic!("a target DNS failure on a proxy route is a proxy fault, got {error:?}");
        };
        assert!(
            message.contains("no-such-target.example.invalid:443"),
            "the message must name the target: {message}"
        );
        assert!(
            message.contains("127.0.0.1:17890"),
            "the message must name the proxy: {message}"
        );
        assert!(message.contains("DNS lookup"), "{message}");
        assert!(!message.contains("protocol violation"), "{message}");
        let text = error.to_string();
        assert!(text.starts_with("proxy error: "), "{text}");
        assert!(!text.contains("protocol violation"), "{text}");
        assert!(
            std::error::Error::source(&error).is_some(),
            "the resolver error stays chained"
        );
    }

    /// The SOCKS5 refusal names both ends and carries no "unimplemented"
    /// wording, so the client cannot print it as a protocol violation.
    #[test]
    fn the_socks5_refusal_names_both_ends() {
        let proxy = ProxySpec::parse("socks5://127.0.0.1:1080").unwrap();
        let error = socks5_not_implemented(&proxy, "10.0.0.1:443");
        let TransportError::Proxy { message, .. } = &error else {
            panic!("a SOCKS5 refusal must be a proxy error, got {error:?}");
        };
        assert!(message.contains("10.0.0.1:443"), "{message}");
        assert!(message.contains("127.0.0.1:1080"), "{message}");
        assert!(message.contains("SOCKS5"), "{message}");
        assert!(!message.contains("not implemented yet"), "{message}");
        let text = error.to_string();
        assert!(text.starts_with("proxy error: "), "{text}");
        assert!(!text.contains("protocol violation"), "{text}");
    }
}
