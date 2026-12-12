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

use std::io;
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
        ProxyProtocol::Socks5 => Err(TransportError::Unsupported {
            what: "SOCKS5 proxy dialing",
        }),
    }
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
                    .map_err(|source| TransportError::Dns {
                        host: host.to_owned(),
                        port,
                        source,
                    })?
                    .collect();
                let mut last_error = None;
                for target in addresses {
                    match http_connect(proxy, &target.to_string()).await {
                        Ok(stream) => return Ok(stream),
                        Err(error) => last_error = Some(error),
                    }
                }
                Err(last_error.unwrap_or_else(|| TransportError::Dns {
                    host: host.to_owned(),
                    port,
                    source: io::Error::new(
                        io::ErrorKind::NotFound,
                        "host resolved to no addresses",
                    ),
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
        ProxyProtocol::Socks5 => Err(TransportError::Unsupported {
            what: "SOCKS5 proxy dialing",
        }),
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
    read_connect_response(&mut stream).await?;
    Ok(stream)
}

async fn connect_proxy(proxy: &ProxySpec) -> Result<TcpStream, TransportError> {
    let addresses: Vec<SocketAddr> = lookup_host((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|source| TransportError::Dns {
            host: proxy.host.clone(),
            port: proxy.port,
            source,
        })?
        .collect();
    let mut last_error = None;
    for addr in addresses {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(source) => last_error = Some(TransportError::Connect { addr, source }),
        }
    }
    Err(last_error.unwrap_or_else(|| TransportError::Dns {
        host: proxy.host.clone(),
        port: proxy.port,
        source: io::Error::new(
            io::ErrorKind::NotFound,
            "proxy host resolved to no addresses",
        ),
    }))
}

async fn read_connect_response(stream: &mut TcpStream) -> Result<(), TransportError> {
    loop {
        let head = read_response_head(stream).await?;
        let status = parse_status_line(&head)?;
        // Skip informational responses such as `100 Continue`.
        if (100..200).contains(&status) {
            continue;
        }
        if !(200..300).contains(&status) {
            // The proxy's own answer, not anything the target sent. A 407 is
            // the conventional case (the client offers no credentials, and
            // proxy authentication is not implemented), so it gets the
            // specific reason rather than a bare status number.
            let reason = if status == 407 {
                "the proxy requires authentication, which this client does not send"
            } else {
                "the proxy refused the CONNECT request, so the connection never reached TLS"
            };
            return Err(TransportError::proxy(format!(
                "CONNECT to the target answered status {status}: {reason}"
            )));
        }
        return Ok(());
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
