//! PROXY protocol v1 support.
//!
//! # Why
//!
//! The production deployment runs with `-proxy-protocol` because the tunnel
//! sits behind a load balancer that injects a `PROXY ...` line before the TLS
//! ClientHello. Without support the server reads the `PROXY` text as TLS
//! handshake bytes and every connection fails.
//!
//! # How it works
//!
//! `TcpStream::peek` inspects the first 6 bytes **without consuming them**:
//!
//! * starts with `"PROXY "` → read the whole line (CRLF-terminated) and discard
//!   it, then hand the socket to TLS
//! * anything else → leave the socket untouched, so a direct client behaves
//!   exactly as before
//!
//! Peeking rather than reading is what makes this safe: a direct client's first
//! bytes must reach the TLS handshake unchanged, and `peek` guarantees we
//! never consume a byte we did not mean to.
//!
//! A TLS ClientHello always starts with `0x16` (handshake record type), which
//! cannot collide with `"PROXY "` (`0x50 0x52 0x4f 0x58 0x59 0x20`), so the
//! sniff is unambiguous.
//!
//! # Limits
//!
//! v1 only, and the header is **discarded** — the server does not act on the
//! client address today (the tunnel authenticates by TLS, not by source IP).
//! [`ProxyHeader::parse`] does extract the fields so a future rate limiter or
//! access log can use them.

use std::net::IpAddr;

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

/// The 6-byte prefix that identifies a v1 header.
const MAGIC: &[u8] = b"PROXY ";

/// Longest v1 line the spec allows (`PROXY` + two address:port pairs + CRLF).
const MAX_LINE: usize = 108;

/// Fields of a parsed v1 header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyHeader {
    /// Source address of the connection, when the header carries one.
    pub source: Option<IpAddr>,
    /// Source port, when present.
    pub source_port: Option<u16>,
    /// Destination address, when present.
    pub destination: Option<IpAddr>,
    /// Destination port, when present.
    pub destination_port: Option<u16>,
    /// `true` for `PROXY UNKNOWN` (a header that carries no addresses).
    pub unknown: bool,
}

impl ProxyHeader {
    /// Parses a v1 line, without its trailing CRLF.
    ///
    /// Accepts both `PROXY TCP4 ...` / `PROXY TCP6 ...` and `PROXY UNKNOWN`.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let rest = line.strip_prefix("PROXY ")?;
        if rest.trim() == "UNKNOWN" {
            return Some(Self {
                source: None,
                source_port: None,
                destination: None,
                destination_port: None,
                unknown: true,
            });
        }
        let mut parts = rest.split_whitespace();
        match parts.next()? {
            "TCP4" | "TCP6" => {}
            _ => return None,
        }
        // v1 field order is `PROXY <proto> <src-ip> <dst-ip> <src-port>
        // <dst-port>` — the two addresses come **before** the two ports. Reading
        // them interleaved silently produces "source port = destination IP",
        // which fails `parse::<u16>()` and makes the whole header unparsable.
        let source: IpAddr = parts.next()?.parse().ok()?;
        let destination: IpAddr = parts.next()?.parse().ok()?;
        let source_port: u16 = parts.next()?.parse().ok()?;
        let destination_port: u16 = parts.next()?.parse().ok()?;
        Some(Self {
            source: Some(source),
            source_port: Some(source_port),
            destination: Some(destination),
            destination_port: Some(destination_port),
            unknown: false,
        })
    }
}

/// Whether the first bytes of a connection look like a v1 header.
//[must_use]
pub fn looks_like_proxy(prefix: &[u8]) -> bool {
    prefix.len() >= MAGIC.len() && &prefix[..MAGIC.len()] == MAGIC
}

/// Strips a v1 header from `stream` if one is present.
///
/// Returns the parsed header when one was consumed, `None` when the connection
/// carries no header (the common case for a direct client).
///
/// # Errors
///
/// Returns an IO error when reading the line fails, or when the header is
/// longer than [`MAX_LINE`] (a malformed or non-v1 sender).
pub async fn strip(stream: &TcpStream) -> std::io::Result<Option<ProxyHeader>> {
    let mut prefix = [0u8; MAGIC.len()];
    // `peek` does not consume: a direct client's ClientHello stays in the
    // socket for the TLS handshake.
    let mut filled = 0usize;
    while filled < prefix.len() {
        let read = stream.peek(&mut prefix[filled..]).await?;
        if read == 0 {
            // The peer closed before sending anything; let TLS report it.
            return Ok(None);
        }
        filled += read;
    }
    if !looks_like_proxy(&prefix) {
        return Ok(None);
    }

    // The header is present, so consuming it is correct. Read byte by byte up
    // to the CRLF: the line length is bounded, and reading more than the line
    // would eat TLS bytes.
    let mut line = Vec::with_capacity(MAX_LINE);
    let mut byte = [0u8; 1];
    loop {
        let read = stream.peek(&mut byte).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed inside a PROXY header",
            ));
        }
        // Consume the peeked byte.
        let mut consumed = [0u8; 1];
        stream.try_read(&mut consumed)?;
        line.push(consumed[0]);
        if line.len() > MAX_LINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "PROXY header exceeds 108 bytes (not a v1 header?)",
            ));
        }
        if line.ends_with(b"\r\n") {
            break;
        }
    }

    let text = String::from_utf8_lossy(&line);
    let text = text.trim_end_matches("\r\n");
    Ok(ProxyHeader::parse(text))
}
