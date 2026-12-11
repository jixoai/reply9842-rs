//! PROXY protocol v1: parse correctness and the sniff's no-op guarantee.

use crate::proxyproto::{ProxyHeader, looks_like_proxy};

#[test]
fn a_tcp4_line_parses_into_fields() {
    let header = ProxyHeader::parse("PROXY TCP4 192.168.1.10 10.0.0.7 54321 443").expect("parse");
    assert_eq!(
        header.source.map(|ip| ip.to_string()).as_deref(),
        Some("192.168.1.10")
    );
    assert_eq!(header.source_port, Some(54321));
    assert_eq!(
        header.destination.map(|ip| ip.to_string()).as_deref(),
        Some("10.0.0.7")
    );
    assert_eq!(header.destination_port, Some(443));
    assert!(!header.unknown);
}

#[test]
fn a_tcp6_line_parses() {
    let header = ProxyHeader::parse("PROXY TCP6 2001:db8::1 2001:db8::2 1234 443").expect("parse");
    assert!(header.source.is_some_and(|ip| ip.is_ipv6()));
}

#[test]
fn an_unknown_line_is_accepted_without_addresses() {
    // `PROXY UNKNOWN` is legal v1: a sender that does not know the addresses.
    let header = ProxyHeader::parse("PROXY UNKNOWN").expect("parse");
    assert!(header.unknown);
    assert!(header.source.is_none());
}

#[test]
fn a_malformed_line_is_rejected() {
    assert!(ProxyHeader::parse("PROXY").is_none());
    assert!(ProxyHeader::parse("PROXY UDP4 1.1.1.1 2.2.2.2 1 2").is_none());
    assert!(ProxyHeader::parse("PROXY TCP4 nope 2.2.2.2 1 2").is_none());
    assert!(ProxyHeader::parse("GET / HTTP/1.1").is_none());
}

#[test]
fn the_sniff_recognises_the_magic_only() {
    assert!(looks_like_proxy(b"PROXY "));
    assert!(looks_like_proxy(b"PROXY TCP4 1.1.1.1"));
    assert!(!looks_like_proxy(b"PROX"), "a short prefix is not a header");
    // A TLS ClientHello starts with 0x16; the two can never collide, which is
    // what makes a peeking sniff safe.
    assert!(!looks_like_proxy(&[0x16, 0x03, 0x01, 0x00, 0x00, 0x00]));
    assert!(!looks_like_proxy(b"P"));
}
