//! Outbound proxy dialing (feature `proxy-dial`).
//!
//! Supported proxy endpoints:
//!
//! - `http://[user:pass@]host[:port]` — plain HTTP `CONNECT`;
//! - `https://[user:pass@]host[:port]` — `CONNECT` over a TLS connection to
//!   the proxy;
//! - `socks5://[user:pass@]host[:port]` and `socks5h://...` — SOCKS5
//!   (RFC 1928 CONNECT, RFC 1929 username/password authentication).
//!
//! The returned [`ProxyStream`] is a raw tunnel to the target. To speak TLS
//! through it, pass it to
//! [`TlsConnector::connect_over`](crate::tls::TlsConnector::connect_over) or use
//! [`TlsConnector::connect_via_proxy`](crate::tls::TlsConnector::connect_via_proxy).
//!
//! Two target modes are supported:
//!
//! - [`dial_via_proxy`] takes a [`SocketAddr`], so the target is resolved
//!   locally before the `CONNECT` request is sent.
//! - [`dial_via_proxy_authority`] sends a validated `host:port` authority to
//!   the proxy, which performs remote DNS (the `socks5h`-style behavior, also
//!   valid for HTTP CONNECT and SOCKS5 domain-name addressing).

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;

use crate::error::TransportError;

/// Default deadline for proxy connect, proxy handshake and DNS resolution.
pub const DEFAULT_PROXY_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_RESPONSE_HEAD: usize = 8 * 1024;

/// Proxy protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyProtocol {
    /// HTTP `CONNECT` over plain TCP.
    HttpConnect,
    /// HTTP `CONNECT` over TLS to an HTTPS proxy.
    HttpsConnect,
    /// SOCKS5 (RFC 1928) CONNECT.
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
    /// Optional proxy username (HTTP Basic or SOCKS5 RFC 1929).
    pub username: Option<String>,
    /// Proxy password (only meaningful when `username` is set).
    pub password: Option<String>,
    /// Skip certificate verification for an `https://` proxy.
    ///
    /// Mirrors the route's `insecure` switch. Only meaningful for
    /// [`ProxyProtocol::HttpsConnect`].
    pub insecure: bool,
}

/// A connected raw byte stream to the target, through either a plain or TLS
/// proxy endpoint.
#[derive(Debug)]
pub enum ProxyStream {
    /// Plain TCP connection (HTTP CONNECT or SOCKS5).
    Plain(TcpStream),
    /// TLS connection to an HTTPS proxy.
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

impl ProxySpec {
    /// Parses `http://[user:pass@]host[:port]`,
    /// `https://[user:pass@]host[:port]`, `socks5://...` or `socks5h://...`.
    ///
    /// The scheme is matched case-insensitively. A single trailing `/` is
    /// allowed; other paths, query strings and fragments are rejected.
    /// Credentials are percent-decoded and carried on the `ProxySpec` (HTTP
    /// proxies receive `Proxy-Authorization: Basic`, SOCKS5 uses RFC 1929).
    /// `http` defaults to port 80, `https` to 443 and the SOCKS schemes to 1080
    /// when no port is given. IPv6 literals must be bracketed.
    pub fn parse(url: &str) -> Result<Self, TransportError> {
        let (scheme, rest) = url.split_once("://").ok_or_else(|| {
            TransportError::config(format!(
                "proxy URL must start with http://, https://, socks5:// or socks5h://: {url}"
            ))
        })?;
        let protocol = if scheme.eq_ignore_ascii_case("http") {
            ProxyProtocol::HttpConnect
        } else if scheme.eq_ignore_ascii_case("https") {
            ProxyProtocol::HttpsConnect
        } else if scheme.eq_ignore_ascii_case("socks5") || scheme.eq_ignore_ascii_case("socks5h") {
            ProxyProtocol::Socks5
        } else {
            return Err(TransportError::config(format!(
                "unsupported proxy scheme {scheme:?}: expected http, https, socks5 or socks5h"
            )));
        };

        // Allow the common `http://host:port/` spelling, but no real path.
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Err(TransportError::config("proxy URL has no host"));
        }
        let (userinfo, hostport) = match rest.split_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, rest),
        };
        if hostport.contains('@') {
            return Err(TransportError::config(
                "proxy URL contains more than one '@' (percent-encode '@' in credentials)",
            ));
        }
        if hostport.contains('/') || hostport.contains('?') || hostport.contains('#') {
            return Err(TransportError::config(
                "proxy URL must not contain a path, query or fragment",
            ));
        }
        let (username, password) = match userinfo {
            None => (None, None),
            Some(userinfo) => {
                let (raw_user, raw_password) = match userinfo.split_once(':') {
                    Some((user, password)) => (user, Some(password)),
                    None => (userinfo, None),
                };
                if raw_user.is_empty() {
                    return Err(TransportError::config(
                        "proxy URL has an empty username before '@'",
                    ));
                }
                let user = percent_decode(raw_user)?;
                let password = match raw_password {
                    Some(raw) => Some(percent_decode(raw)?),
                    None => Some(String::new()),
                };
                validate_proxy_credential(&user, "username")?;
                if let Some(password) = password.as_deref() {
                    validate_proxy_credential(password, "password")?;
                }
                (Some(user), password)
            }
        };

        let authority = split_host_port(hostport)?;
        validate_host(authority.host, authority.bracketed)?;
        let port = match authority.port {
            Some(port) => parse_port(port, "proxy port")?,
            None => match protocol {
                ProxyProtocol::HttpConnect => 80,
                ProxyProtocol::HttpsConnect => 443,
                ProxyProtocol::Socks5 => 1080,
            },
        };
        Ok(Self {
            protocol,
            host: authority.host.to_owned(),
            port,
            username,
            password,
            insecure: false,
        })
    }

    /// Returns a copy that skips certificate verification when dialing an
    /// `https://` proxy (the route's `insecure` flag).
    #[must_use]
    pub fn with_insecure(mut self, insecure: bool) -> Self {
        self.insecure = insecure;
        self
    }

    /// `host:port`, with brackets around IPv6 literals.
    pub fn authority(&self) -> String {
        format_authority(&self.host, self.port)
    }

    /// Whether this proxy URL carries credentials.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.username.is_some()
    }
}

fn validate_proxy_credential(value: &str, what: &str) -> Result<(), TransportError> {
    if value
        .bytes()
        .any(|byte| byte < 0x20 && byte != b'\t' || byte == 0x7f)
    {
        return Err(TransportError::config(format!(
            "proxy {what} contains control characters"
        )));
    }
    Ok(())
}

fn percent_decode(input: &str) -> Result<String, TransportError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = bytes.get(index + 1).copied();
                let low = bytes.get(index + 2).copied();
                let digit = |byte: u8| -> Option<u8> {
                    match byte {
                        b'0'..=b'9' => Some(byte - b'0'),
                        b'a'..=b'f' => Some(byte - b'a' + 10),
                        b'A'..=b'F' => Some(byte - b'A' + 10),
                        _ => None,
                    }
                };
                let Some(high) = high.and_then(digit) else {
                    return Err(TransportError::config(
                        "proxy URL credentials contain an invalid percent escape",
                    ));
                };
                let Some(low) = low.and_then(digit) else {
                    return Err(TransportError::config(
                        "proxy URL credentials contain an invalid percent escape",
                    ));
                };
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| TransportError::config("proxy URL credentials are not valid UTF-8"))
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
) -> Result<ProxyStream, TransportError> {
    dial_via_proxy_with_timeout(proxy, target, DEFAULT_PROXY_DIAL_TIMEOUT).await
}

/// Dials `target` through `proxy`.
///
/// The target is resolved locally and the `CONNECT` authority is the resulting
/// IP literal. On success the returned stream is the raw tunnel to `target`.
/// The deadline covers proxy DNS resolution, every proxy TCP/ TLS connect
/// attempt and the proxy handshake.
///
/// A deadline hit is [`TransportError::Proxy`], not [`TransportError::Timeout`]:
/// the proxy (not the target) failed to answer the exchange, and calling it a
/// timeout of the tunnel would put a proxy fault in the same bucket as a
/// server that stopped answering TLS.
pub async fn dial_via_proxy_with_timeout(
    proxy: &ProxySpec,
    target: SocketAddr,
    deadline: Duration,
) -> Result<ProxyStream, TransportError> {
    proxy_connect(proxy, &target.to_string(), deadline).await
}

/// Runs the proxy exchange under one deadline, with proxy-path errors.
async fn proxy_connect(
    proxy: &ProxySpec,
    authority: &str,
    deadline: Duration,
) -> Result<ProxyStream, TransportError> {
    match proxy.protocol {
        ProxyProtocol::HttpConnect | ProxyProtocol::HttpsConnect => {
            timeout(deadline, http_connect(proxy, authority))
                .await
                .map_err(|_| {
                    // `TransportError::Proxy`'s Display already prefixes `proxy error:`,
                    // so the message starts at `CONNECT`.
                    TransportError::proxy(format!(
                        "CONNECT to {authority} through {} did not complete within {deadline:?} \
                         (the proxy never answered the CONNECT exchange; no TLS was attempted)",
                        proxy.authority()
                    ))
                })?
        }
        ProxyProtocol::Socks5 => timeout(deadline, socks5_connect(proxy, authority))
            .await
            .map_err(|_| {
                TransportError::proxy(format!(
                    "SOCKS5 CONNECT to {authority} through {} did not complete within {deadline:?} \
                     (the proxy never answered the SOCKS5 handshake)",
                    proxy.authority()
                ))
            })?,
    }
}

/// Resolves `host` locally and dials the resulting addresses through `proxy`
/// with [`DEFAULT_PROXY_DIAL_TIMEOUT`].
pub async fn dial_via_proxy_host(
    proxy: &ProxySpec,
    host: &str,
    port: u16,
) -> Result<ProxyStream, TransportError> {
    dial_via_proxy_host_with_timeout(proxy, host, port, DEFAULT_PROXY_DIAL_TIMEOUT).await
}

/// Resolves `host` locally and dials the resulting addresses through `proxy`.
///
/// Addresses are tried in resolver order; the `CONNECT` authority (or SOCKS5
/// destination) is the resolved IP literal, so the proxy does not perform DNS
/// for the target. The whole operation shares one deadline.
pub async fn dial_via_proxy_host_with_timeout(
    proxy: &ProxySpec,
    host: &str,
    port: u16,
    deadline: Duration,
) -> Result<ProxyStream, TransportError> {
    // Local DNS accepts a host name or an IP literal (IPv4, or unbracketed
    // IPv6 as expected by the resolver); the authority is then built by
    // `SocketAddr`, which adds IPv6 brackets.
    if host.parse::<IpAddr>().is_err() {
        validate_host(host, false)?;
    }
    if port == 0 {
        return Err(TransportError::config("target port must not be zero"));
    }
    let exchange = async {
        let addresses: Vec<SocketAddr> = lookup_host((host, port))
            .await
            .map_err(|source| {
                // The target could not be resolved locally, but the failure
                // belongs to this proxy route: the target has nothing to do
                // with the tunnel, and a bare `Dns` would be filed as a
                // transport fault with no proxy named.
                dns_target_error(&proxy.authority(), &format!("{host}:{port}"), source)
            })?
            .collect();
        let mut last_error = None;
        for target in addresses {
            match proxy_connect(proxy, &target.to_string(), deadline).await {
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

/// Sends `authority` to `proxy` for remote DNS and returns the raw tunnel.
///
/// The authority is validated with [`validate_authority`] and passed verbatim
/// in the `CONNECT` request (or SOCKS5 domain-name CONNECT), so the proxy
/// resolves the host name. Uses [`DEFAULT_PROXY_DIAL_TIMEOUT`].
pub async fn dial_via_proxy_authority(
    proxy: &ProxySpec,
    authority: &str,
) -> Result<ProxyStream, TransportError> {
    dial_via_proxy_authority_with_timeout(proxy, authority, DEFAULT_PROXY_DIAL_TIMEOUT).await
}

/// Sends a validated `host:port` authority to `proxy` for remote DNS.
///
/// The deadline covers proxy DNS resolution, proxy TCP/TLS connect, optional
/// authentication and the CONNECT response.
pub async fn dial_via_proxy_authority_with_timeout(
    proxy: &ProxySpec,
    authority: &str,
    deadline: Duration,
) -> Result<ProxyStream, TransportError> {
    validate_authority(authority)?;
    proxy_connect(proxy, authority, deadline).await
}

/// Connects to the proxy endpoint itself, completing TLS for `https://`.
async fn connect_proxy(proxy: &ProxySpec) -> Result<ProxyStream, TransportError> {
    let tcp = connect_proxy_tcp(proxy).await?;
    match proxy.protocol {
        ProxyProtocol::HttpsConnect => {
            let config = crate::tls::proxy_client_config(proxy.insecure)?;
            let server_name = ServerName::try_from(proxy.host.clone()).map_err(|error| {
                TransportError::proxy(format!(
                    "HTTPS proxy {} has an invalid server name {:?}: {error}",
                    proxy.authority(),
                    proxy.host
                ))
            })?;
            let connector = tokio_rustls::TlsConnector::from(config);
            let stream = connector.connect(server_name, tcp).await.map_err(|error| {
                TransportError::proxy_with_source(
                    format!(
                        "TLS handshake with the HTTPS proxy {} failed: {error}",
                        proxy.authority()
                    ),
                    error,
                )
            })?;
            Ok(ProxyStream::Tls(Box::new(stream)))
        }
        _ => Ok(ProxyStream::Plain(tcp)),
    }
}

async fn http_connect(proxy: &ProxySpec, authority: &str) -> Result<ProxyStream, TransportError> {
    let mut stream = connect_proxy(proxy).await?;
    let auth = match (&proxy.username, &proxy.password) {
        (Some(username), password) => {
            let credentials = format!("{username}:{}", password.as_deref().unwrap_or(""));
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes());
            format!("Proxy-Authorization: Basic {encoded}\r\n")
        }
        (None, _) => String::new(),
    };
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth}\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    read_connect_response(proxy, authority, &mut stream).await?;
    Ok(stream)
}

async fn socks5_connect(proxy: &ProxySpec, authority: &str) -> Result<ProxyStream, TransportError> {
    let mut stream = connect_proxy_tcp(proxy).await?;
    let proxy_authority = proxy.authority();

    // Greeting: offer no-auth, plus username/password when credentials exist.
    let mut methods = Vec::with_capacity(2);
    methods.push(0x00);
    if proxy.username.is_some() {
        methods.push(0x02);
    }
    let mut greeting = Vec::with_capacity(2 + methods.len());
    greeting.push(0x05);
    greeting.push(methods.len() as u8);
    greeting.extend_from_slice(&methods);
    stream.write_all(&greeting).await?;
    stream.flush().await?;

    let mut selected = [0_u8; 2];
    read_socks_exact(proxy, authority, &mut stream, &mut selected).await?;
    if selected[0] != 0x05 {
        return Err(TransportError::proxy(format!(
            "SOCKS5 proxy {proxy_authority} answered version {} for target {authority}",
            selected[0]
        )));
    }
    match selected[1] {
        0x00 => {}
        0x02 => {
            let Some(username) = proxy.username.as_deref() else {
                return Err(TransportError::proxy(format!(
                    "SOCKS5 proxy {proxy_authority} requires username/password authentication for \
                     target {authority}, but the proxy URL has no credentials"
                )));
            };
            let password = proxy.password.as_deref().unwrap_or("");
            if username.len() > 255 || password.len() > 255 {
                return Err(TransportError::config(
                    "SOCKS5 proxy credentials must each be at most 255 bytes",
                ));
            }
            let mut auth = Vec::with_capacity(3 + username.len() + password.len());
            auth.push(0x01);
            auth.push(username.len() as u8);
            auth.extend_from_slice(username.as_bytes());
            auth.push(password.len() as u8);
            auth.extend_from_slice(password.as_bytes());
            stream.write_all(&auth).await?;
            stream.flush().await?;
            let mut reply = [0_u8; 2];
            read_socks_exact(proxy, authority, &mut stream, &mut reply).await?;
            if reply[0] != 0x01 || reply[1] != 0x00 {
                return Err(TransportError::proxy(format!(
                    "SOCKS5 proxy {proxy_authority} rejected the username/password authentication \
                     for target {authority} (status {})",
                    reply[1]
                )));
            }
        }
        0xff => {
            return Err(TransportError::proxy(format!(
                "SOCKS5 proxy {proxy_authority} accepted none of the offered authentication \
                 methods for target {authority}"
            )));
        }
        other => {
            return Err(TransportError::proxy(format!(
                "SOCKS5 proxy {proxy_authority} selected unsupported authentication method \
                 {other} for target {authority}"
            )));
        }
    }

    // CONNECT request.
    let authority_split = split_host_port(authority)?;
    let port = authority_split
        .port
        .ok_or_else(|| {
            TransportError::config(format!("target authority {authority:?} has no port"))
        })
        .and_then(|port| parse_port(port, "target port"))?;
    let mut request = Vec::with_capacity(7 + authority_split.host.len());
    request.extend_from_slice(&[0x05, 0x01, 0x00]);
    match authority_split.host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(0x01);
            request.extend_from_slice(&ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(0x04);
            request.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            if authority_split.host.len() > 255 {
                return Err(TransportError::config(
                    "SOCKS5 target host name is longer than 255 bytes",
                ));
            }
            request.push(0x03);
            request.push(authority_split.host.len() as u8);
            request.extend_from_slice(authority_split.host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;
    stream.flush().await?;

    let mut head = [0_u8; 4];
    read_socks_exact(proxy, authority, &mut stream, &mut head).await?;
    if head[0] != 0x05 {
        return Err(TransportError::proxy(format!(
            "SOCKS5 proxy {proxy_authority} answered version {} for target {authority}",
            head[0]
        )));
    }
    if head[1] != 0x00 {
        return Err(TransportError::proxy(format!(
            "SOCKS5 proxy {proxy_authority} refused CONNECT to {authority}: {}",
            socks5_reply_reason(head[1])
        )));
    }
    let address_bytes = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut length = [0_u8; 1];
            read_socks_exact(proxy, authority, &mut stream, &mut length).await?;
            usize::from(length[0])
        }
        other => {
            return Err(TransportError::proxy(format!(
                "SOCKS5 proxy {proxy_authority} answered an unknown address type {other} for \
                 target {authority}"
            )));
        }
    };
    let mut bind = vec![0_u8; address_bytes + 2];
    read_socks_exact(proxy, authority, &mut stream, &mut bind).await?;
    Ok(ProxyStream::Plain(stream))
}

fn socks5_reply_reason(code: u8) -> &'static str {
    match code {
        0x01 => "general SOCKS server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown SOCKS5 reply code",
    }
}

async fn read_socks_exact(
    proxy: &ProxySpec,
    authority: &str,
    stream: &mut TcpStream,
    buf: &mut [u8],
) -> Result<(), TransportError> {
    stream.read_exact(buf).await.map(|_| ()).map_err(|source| {
        TransportError::proxy_with_source(
            format!(
                "SOCKS5 proxy {} closed or failed while negotiating CONNECT to {authority}: \
                 {source}",
                proxy.authority()
            ),
            source,
        )
    })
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
async fn connect_proxy_tcp(proxy: &ProxySpec) -> Result<TcpStream, TransportError> {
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
    stream: &mut ProxyStream,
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
                connect_refusal_reason(status, proxy.has_credentials())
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
fn connect_refusal_reason(status: u16, has_credentials: bool) -> &'static str {
    match status {
        407 if has_credentials => {
            "the proxy rejected the supplied credentials (check user:pass in the proxy URL)"
        }
        407 => "the proxy requires authentication, and this client sends no credentials",
        403 => "the proxy's policy refused this target (no credentials were required)",
        _ => "the proxy refused the CONNECT request, so the connection never reached TLS",
    }
}

async fn read_response_head(stream: &mut ProxyStream) -> Result<Vec<u8>, TransportError> {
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
    #[test]
    fn proxy_status_reason_is_a_function_of_the_status() {
        let auth = connect_refusal_reason(407, false);
        let auth_with_creds = connect_refusal_reason(407, true);
        let policy = connect_refusal_reason(403, false);
        let other = connect_refusal_reason(500, false);
        assert!(
            auth.contains("authentication"),
            "407 must say credentials are required: {auth}"
        );
        assert!(
            auth_with_creds.contains("rejected"),
            "407 with credentials must say they were rejected: {auth_with_creds}"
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
        for reason in [auth, auth_with_creds, policy, other] {
            assert!(
                !reason.contains("no answer") && !reason.contains("never answered"),
                "{reason}"
            );
        }
    }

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

    #[test]
    fn proxy_url_credentials_are_parsed_and_percent_decoded() {
        let spec = ProxySpec::parse("http://user:p%40ss%3Aword@127.0.0.1:8080").unwrap();
        assert_eq!(spec.username.as_deref(), Some("user"));
        assert_eq!(spec.password.as_deref(), Some("p@ss:word"));
        assert!(spec.has_credentials());

        let bare = ProxySpec::parse("http://user@127.0.0.1:8080").unwrap();
        assert_eq!(bare.password.as_deref(), Some(""));
    }

    #[test]
    fn proxy_url_schemes_include_https_and_default_ports() {
        let https = ProxySpec::parse("https://proxy.example:8443").unwrap();
        assert_eq!(https.protocol, ProxyProtocol::HttpsConnect);
        assert_eq!(https.port, 8443);
        let https_default = ProxySpec::parse("https://proxy.example").unwrap();
        assert_eq!(https_default.port, 443);
        let socks_default = ProxySpec::parse("socks5://127.0.0.1").unwrap();
        assert_eq!(socks_default.port, 1080);
    }
}
