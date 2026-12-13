#![cfg(feature = "proxy-dial")]

mod common;

use std::time::Duration;

use r9842_transport::TransportError;
use r9842_transport::proxy::{
    ProxyProtocol, ProxySpec, dial_via_proxy_authority_with_timeout,
    dial_via_proxy_host_with_timeout, dial_via_proxy_with_timeout, validate_authority,
};
use r9842_transport::tls::{TlsConnector, TlsListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).await.unwrap();
        assert!(read > 0, "client closed before sending the request");
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

#[tokio::test]
async fn http_connect_tunnel_carries_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        assert!(
            head.starts_with(&format!("CONNECT {target} HTTP/1.1\r\n")),
            "unexpected CONNECT request: {head:?}"
        );
        assert!(head.contains(&format!("Host: {target}\r\n")));
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0_u8; 32];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap();
    tunnel.write_all(b"through-the-proxy").await.unwrap();
    let mut echoed = [0_u8; 17];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"through-the-proxy");
    drop(tunnel);

    common::join(server).await;
}

/// A `403`/`407` from the proxy is an **answer**, not silence (#23 item 3).
///
/// The two statuses are different facts and the text must say which:
///
///  * `407` — the proxy requires credentials this client does not send;
///  * `403` — the proxy's policy refused the target, with no credentials
///    involved.
///
/// Both name the target **and** the proxy, so two proxy routes failing at the
/// same time are distinguishable in a one-line column. The GUI's short label
/// for a `Proxy` failure is 「代理拒绝」 (not 「代理未应答」, which means the
/// proxy never replied) — see `ledger.ts`'s `shortError`.
#[tokio::test]
async fn connect_rejection_is_a_proxy_error() {
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    // 403: policy refusal.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap_err();
    let TransportError::Proxy { message, .. } = &error else {
        panic!("expected a proxy error, got {error:?}");
    };
    assert!(message.contains("403"), "{message}");
    assert!(message.contains(&target.to_string()), "{message}");
    assert!(message.contains(&proxy_addr.to_string()), "{message}");
    assert!(message.contains("policy"), "{message}");
    assert!(
        !message.contains("requires authentication"),
        "403 is not a 407: {message}"
    );
    common::join(server).await;

    // 407: authentication required.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                  Proxy-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
    });
    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap_err();
    let TransportError::Proxy { message, .. } = &error else {
        panic!("expected a proxy error, got {error:?}");
    };
    assert!(message.contains("407"), "{message}");
    assert!(message.contains(&target.to_string()), "{message}");
    assert!(message.contains(&proxy_addr.to_string()), "{message}");
    assert!(message.contains("requires authentication"), "{message}");
    assert!(!message.contains("policy"), "407 is not a 403: {message}");
    common::join(server).await;
}

/// A `socks5://` route is a **proxy-path** refusal, not a protocol event.
///
/// The URL parses (`ProxyProtocol::Socks5`), but this build dials only HTTP
/// `CONNECT`. The error therefore belongs to the proxy route: it has the
/// `proxy error:` prefix, names both the target and the proxy, and says what
/// to do about it. Before #23 it was a bare `Unsupported`, which the client
/// printed as `protocol violation: SOCKS5 proxy dialing is not implemented
/// yet` — a violation claimed for a wire that was never opened.
#[tokio::test]
async fn socks5_parses_but_is_a_proxy_path_refusal() {
    let proxy = ProxySpec::parse("socks5://127.0.0.1:1080").unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_millis(100))
        .await
        .unwrap_err();
    let TransportError::Proxy { message, .. } = &error else {
        panic!("a SOCKS5 route is a proxy-path refusal, got {error:?}");
    };
    // Both ends are named, so two proxy routes are distinguishable.
    assert!(message.contains("127.0.0.1:443"), "{message}");
    assert!(message.contains("127.0.0.1:1080"), "{message}");
    assert!(message.contains("SOCKS5"), "{message}");
    assert!(message.contains("http://"), "{message}");
    // Not a protocol violation, and not the old "unimplemented" sentence.
    let text = error.to_string();
    assert!(!text.contains("protocol violation"), "{text}");
    assert!(!text.contains("is not implemented yet"), "{text}");

    // The same refusal through the host-based entry point, which is the one a
    // host config uses.
    let error =
        dial_via_proxy_host_with_timeout(&proxy, "127.0.0.1", 443, Duration::from_millis(100))
            .await
            .unwrap_err();
    assert!(matches!(error, TransportError::Proxy { .. }), "{error:?}");
    let text = error.to_string();
    assert!(text.contains("127.0.0.1:443"), "{text}");
    assert!(text.contains("SOCKS5"), "{text}");
    assert!(!text.contains("protocol violation"), "{text}");
}

/// A proxy that is not running is a **proxy** failure, and its message names
/// the proxy — the most common real-world case (#23 item 1).
///
/// The reported symptom was `Connection refused (os error 61)` from
/// `http://127.0.0.1:17890` with Clash stopped. The GUI's failure buckets
/// filed it under 「其它」 because neither the type nor the text mentioned a
/// proxy. A refused proxy socket is now `TransportError::Proxy` carrying the
/// proxy's own `host:port`, so the text starts `proxy error: TCP connect to
/// the proxy 127.0.0.1:17890 failed`.
#[tokio::test]
async fn a_refused_proxy_socket_is_a_proxy_error_naming_the_proxy() {
    // Bind a port, learn it, close it: nothing listens there afterwards.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    drop(listener);

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_millis(500))
        .await
        .unwrap_err();
    let TransportError::Proxy { message, .. } = &error else {
        panic!("a refused proxy socket is a proxy fault, got {error:?}");
    };
    assert!(
        message.contains(&proxy_addr.to_string()),
        "the message must name the proxy address: {message}"
    );
    assert!(message.contains("failed"), "{message}");
    assert!(
        message.contains("proxy running") || message.contains("refused"),
        "the message must explain the refused socket: {message}"
    );
    // The same through the authority entry point, which is the shape the
    // client's proxy route uses.
    let error =
        dial_via_proxy_authority_with_timeout(&proxy, "127.0.0.1:443", Duration::from_millis(500))
            .await
            .unwrap_err();
    assert!(matches!(error, TransportError::Proxy { .. }), "{error:?}");
    assert!(
        error.to_string().contains(&proxy_addr.to_string()),
        "{error}"
    );
}

/// A proxy host name that does not resolve is the proxy's fault, and says so.
///
/// Before #23 this was a bare `TransportError::Dns`, whose text (`DNS lookup
/// for no-such-proxy-host.example.invalid:17890 failed`) reached the client
/// as `protocol violation: …`. It is a resolver failure on the proxy route.
#[tokio::test]
async fn an_unresolvable_proxy_host_is_a_proxy_error() {
    let proxy = ProxySpec::parse("http://no-such-proxy-host.example.invalid:17890").unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_millis(500))
        .await
        .unwrap_err();
    let TransportError::Proxy { message, .. } = &error else {
        panic!("an unresolvable proxy is a proxy fault, got {error:?}");
    };
    assert!(
        message.contains("no-such-proxy-host.example.invalid:17890"),
        "{message}"
    );
    assert!(message.contains("DNS lookup"), "{message}");
    assert!(message.contains("proxy"), "{message}");
}

#[tokio::test]
async fn http_connect_skips_informational_responses() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        assert!(head.starts_with(&format!("CONNECT {target} ")));
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0_u8; 8];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap();
    tunnel.write_all(b"1xx-ok!!").await.unwrap();
    let mut echoed = [0_u8; 8];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"1xx-ok!!");
    drop(tunnel);
    common::join(server).await;
}

#[tokio::test]
async fn non_utf8_header_bytes_are_tolerated() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nX-Opaque: \xFF\xFE\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0_u8; 8];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap();
    tunnel.write_all(b"obs-text").await.unwrap();
    let mut echoed = [0_u8; 8];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"obs-text");
    drop(tunnel);
    common::join(server).await;
}

#[tokio::test]
async fn oversized_response_head_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        let payload = vec![b'A'; 9000];
        let _ = stream.write_all(&payload).await;
        let mut buf = [0_u8; 1];
        let _ = stream.read(&mut buf).await;
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(
        matches!(error, TransportError::Proxy { .. }),
        "expected a proxy error, got {error:?}"
    );
    assert!(error.to_string().contains("8 KiB"), "{error}");
    common::join(server).await;
}

#[tokio::test]
async fn connect_response_timeout_is_a_proxy_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_millis(100))
        .await
        .unwrap_err();
    // The proxy did not answer the CONNECT exchange: this is a proxy fault
    // before TLS, not a timeout of the target's handshake. It must not name
    // itself a protocol violation either.
    assert!(
        matches!(error, TransportError::Proxy { .. }),
        "expected a proxy error, got {error:?}"
    );
    let text = error.to_string();
    assert!(text.contains("did not complete within 100ms"), "{text}");
    assert!(
        text.contains("never answered the CONNECT exchange"),
        "{text}"
    );
    assert!(!text.contains("protocol violation"), "{text}");
    common::join(server).await;
}

#[tokio::test]
async fn remote_dns_authority_is_sent_verbatim() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        assert!(
            head.starts_with("CONNECT localhost:443 HTTP/1.1\r\n"),
            "unexpected CONNECT request: {head:?}"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        let mut buf = [0_u8; 8];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let mut tunnel =
        dial_via_proxy_authority_with_timeout(&proxy, "localhost:443", Duration::from_secs(2))
            .await
            .unwrap();
    tunnel.write_all(b"remote!!").await.unwrap();
    let mut echoed = [0_u8; 8];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"remote!!");
    drop(tunnel);
    common::join(server).await;
}

#[tokio::test]
async fn locally_resolved_host_is_sent_as_ip_literal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        assert!(
            head.starts_with("CONNECT 127.0.0.1:443 HTTP/1.1\r\n"),
            "unexpected CONNECT request: {head:?}"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        let mut buf = [0_u8; 8];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let mut tunnel =
        dial_via_proxy_host_with_timeout(&proxy, "127.0.0.1", 443, Duration::from_secs(2))
            .await
            .unwrap();
    tunnel.write_all(b"local!!!").await.unwrap();
    let mut echoed = [0_u8; 8];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"local!!!");
    drop(tunnel);
    common::join(server).await;
}

#[tokio::test]
async fn locally_resolved_ipv6_literal_is_bracketed_in_authority() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        assert!(
            head.starts_with("CONNECT [::1]:443 HTTP/1.1\r\n"),
            "unexpected CONNECT request: {head:?}"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        let mut buf = [0_u8; 8];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_host_with_timeout(&proxy, "::1", 443, Duration::from_secs(2))
        .await
        .unwrap();
    tunnel.write_all(b"ipv6!!!!").await.unwrap();
    let mut echoed = [0_u8; 8];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"ipv6!!!!");
    drop(tunnel);
    common::join(server).await;
}

#[tokio::test]
async fn tls_handshake_over_proxy_tunnel() {
    let cert = common::self_signed("localhost");
    let tls_listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let tls_addr = tls_listener.local_addr().unwrap();
    let tls_server = tokio::spawn(async move {
        let (mut stream, _peer) = tls_listener.accept().await?;
        common::echo(&mut stream).await?;
        Ok::<(), TransportError>(())
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let expected = tls_addr.to_string();
    let proxy_server = tokio::spawn(async move {
        let (mut client, _peer) = proxy_listener.accept().await.unwrap();
        let head = read_head(&mut client).await;
        assert!(
            head.starts_with(&format!("CONNECT {expected} HTTP/1.1\r\n")),
            "unexpected CONNECT request: {head:?}"
        );
        let mut upstream = TcpStream::connect(tls_addr).await.unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let connector = TlsConnector::insecure().unwrap();
    let mut client = connector
        .connect_via_proxy(&proxy, tls_addr, "localhost")
        .await
        .unwrap();
    assert_eq!(
        client.get_ref().1.alpn_protocol(),
        Some(r9842_transport::ALPN)
    );
    client.write_all(b"tunnel-tls").await.unwrap();
    let mut echoed = [0_u8; 10];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"tunnel-tls");
    client.shutdown().await.unwrap();

    common::join(tls_server).await.unwrap();
    common::join(proxy_server).await;
}

/// A proxy/portal that answers `CONNECT 200` and then sends an HTTP block
/// page instead of a TLS handshake.
///
/// The first record's content type is `H` (`GET / HTTP/1.1`), not a TLS type,
/// so rustls reports `InvalidContentType`. The bytes prove the target never
/// received the ClientHello, so this is the proxy path — and the same check
/// must not swallow a TLS alert or a certificate error (they are pinned in
/// `tls.rs`'s classifier test).
#[tokio::test]
async fn an_http_block_page_over_the_tunnel_is_a_proxy_tunnel_error() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut client, _peer) = proxy_listener.accept().await.unwrap();
        let head = read_head(&mut client).await;
        assert!(head.starts_with(&format!("CONNECT {target} ")));
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        // Plaintext HTTP, the shape of an interception page. `GET ` starts
        // with `0x47`, which is not a valid TLS content type.
        client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let connector = TlsConnector::insecure().unwrap();
    let error = connector
        .connect_via_proxy(&proxy, target, "localhost")
        .await
        .unwrap_err();
    let TransportError::ProxyTunnel { message, hint, .. } = &error else {
        panic!("an HTTP block page must be a proxy-path failure, got {error:?}");
    };
    assert!(message.contains("were not TLS"), "{message}");
    assert!(
        hint.contains("does not prove the flow reached the target"),
        "{hint}"
    );
    common::join(server).await;
}

/// A proxy that answers `CONNECT 200` and then forwards nothing, like Clash
/// sending the flow into a node that cannot reach the target port.
///
/// The TLS handshake generates no bytes, so the client's handshake deadline
/// expires. Over a proxy that failure must be attributed to the proxy path
/// (`ProxyTunnel`), not reported as a bare `TLS handshake timed out`.
#[tokio::test]
async fn proxy_connect_200_without_forwarding_is_a_proxy_tunnel_error() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut client, _peer) = proxy_listener.accept().await.unwrap();
        let head = read_head(&mut client).await;
        assert!(head.starts_with(&format!("CONNECT {target} ")));
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        // Keep the socket open but never forward a byte: the ClientHello is
        // swallowed, exactly what a node that cannot reach the port does.
        tokio::time::sleep(Duration::from_millis(400)).await;
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let connector = TlsConnector::insecure()
        .unwrap()
        .with_handshake_timeout(Duration::from_millis(200));
    let error = connector
        .connect_via_proxy(&proxy, target, "localhost")
        .await
        .unwrap_err();
    let TransportError::ProxyTunnel {
        message,
        hint,
        phase,
        timeout,
        ..
    } = &error
    else {
        panic!("expected ProxyTunnel, got {error:?}");
    };
    assert_eq!(*phase, "TLS handshake");
    assert_eq!(*timeout, Some(Duration::from_millis(200)));
    // The short line states the observation, with the technical phase and
    // deadline, and asserts no cause.
    assert!(
        message.contains("proxy CONNECT to 127.0.0.1:443"),
        "{message}"
    );
    assert!(message.contains("succeeded"), "{message}");
    assert!(message.contains("no TLS handshake followed"), "{message}");
    assert!(
        message.contains("TLS handshake timed out after 200ms"),
        "{message}"
    );
    assert!(!message.contains("protocol violation"), "{message}");
    assert!(
        !message.contains("not a server or certificate failure"),
        "CONNECT 200 does not prove the target was reached: {message}"
    );
    // The hint lists several causes and the order to verify them: the direct
    // dial is the step, not a conclusion.
    assert!(
        hint.contains("does not prove the flow reached the target"),
        "{hint}"
    );
    assert!(
        hint.contains("Check in this order: (1) dial the same target with a direct route"),
        "{hint}"
    );
    assert!(hint.contains("target port is closed"), "{hint}");
    assert!(hint.contains("IP-CIDR,127.0.0.1/32,DIRECT"), "{hint}");
    assert!(hint.contains("another node"), "{hint}");
    let text = error.to_string();
    assert_eq!(text, format!("{message}\n{hint}"));
    common::join(server).await;
}

/// A host-name authority gets a `DOMAIN` rule in the advice, an IPv4 literal
/// an `IP-CIDR` one, an IPv6 literal an `IP-CIDR6` one: mihomo parses the rule
/// by address family, so `IP-CIDR` with a v6 prefix is rejected.
#[tokio::test]
async fn proxy_tunnel_advice_matches_the_authority_form() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut client, _peer) = proxy_listener.accept().await.unwrap();
        let _head = read_head(&mut client).await;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let connector = TlsConnector::insecure()
        .unwrap()
        .with_handshake_timeout(Duration::from_millis(100));
    let error = connector
        .connect_via_proxy_authority(&proxy, "tunnel.example.test:28444", "tunnel.example.test")
        .await
        .unwrap_err();
    assert!(
        matches!(error, TransportError::ProxyTunnel { .. }),
        "{error:?}"
    );
    let text = error.to_string();
    assert!(text.contains("DOMAIN,tunnel.example.test,DIRECT"), "{text}");
    assert!(!text.contains("IP-CIDR"), "{text}");
    common::join(server).await;
}

#[test]
fn proxy_spec_parse_accepts_common_forms() {
    let spec = ProxySpec::parse("http://127.0.0.1:8080/").unwrap();
    assert_eq!(spec.protocol, ProxyProtocol::HttpConnect);
    assert_eq!(spec.host, "127.0.0.1");
    assert_eq!(spec.port, 8080);

    let spec = ProxySpec::parse("HTTP://127.0.0.1:8080").unwrap();
    assert_eq!(spec.port, 8080);

    let spec = ProxySpec::parse("http://127.0.0.1").unwrap();
    assert_eq!(spec.port, 80);

    let spec = ProxySpec::parse("socks5h://127.0.0.1").unwrap();
    assert_eq!(spec.protocol, ProxyProtocol::Socks5);
    assert_eq!(spec.port, 1080);

    let spec = ProxySpec::parse("http://[::1]:8080/").unwrap();
    assert_eq!(spec.host, "::1");
    assert_eq!(spec.authority(), "[::1]:8080");
}

#[test]
fn proxy_spec_parse_rejects_bad_inputs() {
    for url in [
        "127.0.0.1:8080",
        "ftp://127.0.0.1:8080",
        "http://",
        "http://127.0.0.1:0",
        "http://127.0.0.1:not-a-port",
        "http://127.0.0.1:99999",
        "http://127.0.0.1:8080/path",
        "http://127.0.0.1:8080//",
        "http://127.0.0.1:8080?query",
        "http://127.0.0.1:8080#fragment",
        "http://[::1:8080",
        "http://::1:8080",
        "http://[not-v6]:8080",
        "http://ho st:8080",
        "http://user:pass@127.0.0.1:8080",
    ] {
        assert!(
            ProxySpec::parse(url).is_err(),
            "{url:?} should not parse as a proxy URL"
        );
    }

    assert!(matches!(
        ProxySpec::parse("https://127.0.0.1:8443"),
        Err(TransportError::Unsupported { .. })
    ));
    assert!(matches!(
        ProxySpec::parse("http://user:pass@127.0.0.1:8080"),
        Err(TransportError::Unsupported { .. })
    ));
}

#[test]
fn authority_validation_is_strict() {
    for authority in [
        "example.com:443",
        "127.0.0.1:443",
        "[::1]:443",
        "host_name.example:8443",
    ] {
        assert!(
            validate_authority(authority).is_ok(),
            "{authority:?} should be a valid authority"
        );
    }

    for authority in [
        "example.com",
        "::1:443",
        "exa mple.com:443",
        "example.com:0",
        "example.com:99999",
        "host:443\r\nX-Injected: yes",
        "host:443\x00",
        "[::1]",
        "[]:443",
    ] {
        assert!(
            validate_authority(authority).is_err(),
            "{authority:?} should not be a valid authority"
        );
    }
}
