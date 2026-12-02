//! Outbound proxy dialing (feature `proxy-dial`).
//!
//! This round implements plain HTTP `CONNECT` to the proxy. SOCKS5 and proxy
//! authentication parse but return a clear [`TransportError::Unsupported`]
//! until they are implemented.

use std::net::SocketAddr;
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
    /// Parses `http://host:port`, `socks5://host:port` or
    /// `socks5h://host:port`.
    ///
    /// Paths, query strings and credentials are rejected; credentials return
    /// [`TransportError::Unsupported`] because proxy authentication is not
    /// implemented yet.
    pub fn parse(url: &str) -> Result<Self, TransportError> {
        let (protocol, rest) = if let Some(rest) = url.strip_prefix("http://") {
            (ProxyProtocol::HttpConnect, rest)
        } else if let Some(rest) = url.strip_prefix("socks5://") {
            (ProxyProtocol::Socks5, rest)
        } else if let Some(rest) = url.strip_prefix("socks5h://") {
            (ProxyProtocol::Socks5, rest)
        } else if url.starts_with("https://") {
            return Err(TransportError::Unsupported {
                what: "HTTPS proxy transport",
            });
        } else {
            return Err(TransportError::config(format!(
                "proxy URL must start with http://, socks5:// or socks5h://: {url}"
            )));
        };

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

        let (host, port) = split_host_port(rest)?;
        let port = port
            .parse::<u16>()
            .map_err(|err| TransportError::config(format!("invalid proxy port {port:?}: {err}")))?;
        if port == 0 {
            return Err(TransportError::config("proxy port must not be zero"));
        }
        Ok(Self {
            protocol,
            host: host.to_owned(),
            port,
        })
    }

    /// `host:port`, with brackets around IPv6 literals.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn split_host_port(authority: &str) -> Result<(&str, &str), TransportError> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| TransportError::config("proxy URL has an unterminated IPv6 literal"))?;
        let host = &stripped[..end];
        let rest = &stripped[end + 1..];
        let port = rest
            .strip_prefix(':')
            .ok_or_else(|| TransportError::config("proxy URL has no port"))?;
        if host.is_empty() {
            return Err(TransportError::config("proxy URL has an empty host"));
        }
        Ok((host, port))
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or_else(|| TransportError::config("proxy URL has no port"))?;
        if host.is_empty() {
            return Err(TransportError::config("proxy URL has an empty host"));
        }
        Ok((host, port))
    }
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
/// On success the returned stream is the raw tunnel to `target`. The deadline
/// covers DNS resolution, the proxy TCP connect and the CONNECT response.
pub async fn dial_via_proxy_with_timeout(
    proxy: &ProxySpec,
    target: SocketAddr,
    deadline: Duration,
) -> Result<TcpStream, TransportError> {
    match proxy.protocol {
        ProxyProtocol::HttpConnect => http_connect(proxy, target, deadline).await,
        ProxyProtocol::Socks5 => Err(TransportError::Unsupported {
            what: "SOCKS5 proxy dialing",
        }),
    }
}

async fn http_connect(
    proxy: &ProxySpec,
    target: SocketAddr,
    deadline: Duration,
) -> Result<TcpStream, TransportError> {
    let exchange = async {
        let mut addresses = lookup_host((proxy.host.as_str(), proxy.port))
            .await
            .map_err(|err| TransportError::Proxy {
                message: format!("proxy DNS lookup failed: {err}"),
            })?;
        let proxy_addr = addresses.next().ok_or_else(|| TransportError::Proxy {
            message: format!("proxy host {:?} has no addresses", proxy.host),
        })?;

        let mut stream =
            TcpStream::connect(proxy_addr)
                .await
                .map_err(|source| TransportError::Connect {
                    addr: proxy_addr,
                    source,
                })?;
        stream.set_nodelay(true)?;

        let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        read_connect_response(&mut stream).await?;
        Ok(stream)
    };

    timeout(deadline, exchange)
        .await
        .map_err(|_| TransportError::Timeout {
            phase: "proxy CONNECT",
            timeout: deadline,
        })?
}

async fn read_connect_response(stream: &mut TcpStream) -> Result<(), TransportError> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        if head.len() >= MAX_RESPONSE_HEAD {
            return Err(TransportError::Proxy {
                message: "proxy response head exceeds 8 KiB".to_owned(),
            });
        }
        let read = stream.read(&mut byte).await?;
        if read == 0 {
            return Err(TransportError::Proxy {
                message: "proxy closed before completing the CONNECT response".to_owned(),
            });
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let head = std::str::from_utf8(&head).map_err(|_| TransportError::Proxy {
        message: "proxy response head is not valid UTF-8".to_owned(),
    })?;
    let status_line = head.lines().next().ok_or_else(|| TransportError::Proxy {
        message: "proxy response has no status line".to_owned(),
    })?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().ok_or_else(|| TransportError::Proxy {
        message: format!("malformed proxy status line: {status_line:?}"),
    })?;
    if !version.starts_with("HTTP/") {
        return Err(TransportError::Proxy {
            message: format!("malformed proxy status line: {status_line:?}"),
        });
    }
    let status = parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| TransportError::Proxy {
            message: format!("malformed proxy status line: {status_line:?}"),
        })?;
    if !(200..300).contains(&status) {
        return Err(TransportError::Proxy {
            message: format!("proxy CONNECT rejected with status {status}"),
        });
    }
    Ok(())
}
