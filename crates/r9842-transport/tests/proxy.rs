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

/// A SOCKS5 proxy (RFC 1928) with no authentication carries bytes end to end.
#[tokio::test]
async fn socks5_tunnel_carries_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut head = [0_u8; 3];
        stream.read_exact(&mut head).await.unwrap();
        assert_eq!(head, [0x05, 0x01, 0x00]);
        stream.write_all(&[0x05, 0x00]).await.unwrap();
        let mut request = Vec::new();
        let mut b = [0_u8; 1];
        for _ in 0..10 {
            stream.read_exact(&mut b).await.unwrap();
            request.push(b[0]);
            if request.len() >= 7 && request[1] == 0x01 {
                // Request: 05 01 00 ATYP ADDR... PORT(2)
                let need = match request[3] {
                    0x01 => 4 + 4 + 2,
                    0x04 => 4 + 16 + 2,
                    0x03 => 4 + 1 + usize::from(request.get(4).copied().unwrap_or(0)) + 2,
                    _ => continue,
                };
                if request.len() >= need {
                    break;
                }
            }
        }
        assert_eq!(&request[..4], &[0x05, 0x01, 0x00, 0x01]);
        assert_eq!(request[4..8], [127, 0, 0, 1]);
        assert_eq!(u16::from_be_bytes([request[8], request[9]]), 443);
        stream
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let mut buf = [0_u8; 32];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("socks5://{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_with_timeout(
        &proxy,
        "127.0.0.1:443".parse().unwrap(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    tunnel.write_all(b"through-socks5").await.unwrap();
    let mut echoed = [0_u8; 14];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"through-socks5");
    drop(tunnel);
    common::join(server).await;
}

/// A SOCKS5 proxy requiring username/password (RFC 1929) authenticates.
#[tokio::test]
async fn socks5_username_password_auth_carries_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut greeting = [0_u8; 4];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting[0], 0x05);
        assert!(greeting[2..4].contains(&0x02));
        stream.write_all(&[0x05, 0x02]).await.unwrap();
        let mut auth_head = [0_u8; 2];
        stream.read_exact(&mut auth_head).await.unwrap();
        assert_eq!(auth_head, [0x01, 4]);
        let mut user = [0_u8; 4];
        stream.read_exact(&mut user).await.unwrap();
        assert_eq!(&user, b"user");
        let mut plen = [0_u8; 1];
        stream.read_exact(&mut plen).await.unwrap();
        let mut pass = vec![0_u8; usize::from(plen[0])];
        stream.read_exact(&mut pass).await.unwrap();
        assert_eq!(&pass, b"p@ss");
        stream.write_all(&[0x01, 0x00]).await.unwrap();
        let mut request = [0_u8; 10];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..4], &[0x05, 0x01, 0x00, 0x01]);
        stream
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let mut buf = [0_u8; 32];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("socks5://user:p%40ss@{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_with_timeout(
        &proxy,
        "127.0.0.1:443".parse().unwrap(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    tunnel.write_all(b"auth-socks5").await.unwrap();
    let mut echoed = [0_u8; 11];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"auth-socks5");
    drop(tunnel);
    common::join(server).await;
}

/// A SOCKS5 proxy that requires auth while the URL has none says so.
#[tokio::test]
async fn socks5_auth_required_without_credentials_is_a_proxy_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut greeting = [0_u8; 3];
        stream.read_exact(&mut greeting).await.unwrap();
        stream.write_all(&[0x05, 0x02]).await.unwrap();
    });
    let proxy = ProxySpec::parse(&format!("socks5://{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(
        &proxy,
        "127.0.0.1:443".parse().unwrap(),
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    let text = error.to_string();
    assert!(text.starts_with("proxy error: "), "{text}");
    assert!(text.contains("requires username/password"), "{text}");
    assert!(!text.contains("protocol violation"), "{text}");
    common::join(server).await;
}

/// An HTTPS proxy completes TLS to the proxy, then CONNECT carries bytes.
#[tokio::test]
async fn https_proxy_tunnel_carries_bytes() {
    let cert = common::self_signed("localhost");
    // TLS proxy endpoint: does not require reply9842 ALPN, only TLS.
    let acceptor = {
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert_der.clone()], cert.key_der.clone_key())
            .unwrap();
        config.alpn_protocols = Vec::new();
        tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config))
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _peer) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            tls.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        let text = String::from_utf8(head).unwrap();
        assert!(
            text.starts_with("CONNECT 127.0.0.1:443 HTTP/1.1\r\n"),
            "{text:?}"
        );
        tls.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0_u8; 32];
        let read = tls.read(&mut buf).await.unwrap();
        tls.write_all(&buf[..read]).await.unwrap();
    });

    let proxy = ProxySpec::parse(&format!("https://localhost:{}", proxy_addr.port()))
        .unwrap()
        .with_insecure(true);
    let mut tunnel = dial_via_proxy_with_timeout(
        &proxy,
        "127.0.0.1:443".parse().unwrap(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    tunnel.write_all(b"https-proxy").await.unwrap();
    let mut echoed = [0_u8; 11];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"https-proxy");
    drop(tunnel);
    common::join(server).await;
}

/// HTTP proxy Basic authentication sends Proxy-Authorization; wrong creds -> 407 wording.
#[tokio::test]
async fn http_proxy_basic_auth_is_sent_and_rejected_credentials_are_named() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let head = read_head(&mut stream).await;
        assert!(
            head.contains("Proxy-Authorization: Basic dXNlcjpwQHNz\r\n"),
            "{head:?}"
        );
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0_u8; 32];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });
    let proxy = ProxySpec::parse(&format!("http://user:p%40ss@{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_with_timeout(
        &proxy,
        "127.0.0.1:443".parse().unwrap(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    tunnel.write_all(b"auth-http").await.unwrap();
    let mut echoed = [0_u8; 9];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"auth-http");
    drop(tunnel);
    common::join(server).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let _head = read_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let proxy = ProxySpec::parse(&format!("http://user:wrong@{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(
        &proxy,
        "127.0.0.1:443".parse().unwrap(),
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    let text = error.to_string();
    assert!(text.contains("rejected the supplied credentials"), "{text}");
    common::join(server).await;
}

/// Sends a validated `host:port` authority to a SOCKS5 proxy as a domain name.
#[tokio::test]
async fn socks5_remote_dns_domain_name_is_sent_verbatim() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut greeting = [0_u8; 3];
        stream.read_exact(&mut greeting).await.unwrap();
        stream.write_all(&[0x05, 0x00]).await.unwrap();
        let mut request = Vec::new();
        let mut b = [0_u8; 1];
        while request.len() < 5 {
            stream.read_exact(&mut b).await.unwrap();
            request.push(b[0]);
        }
        let len = usize::from(request[4]);
        while request.len() < 5 + len + 2 {
            stream.read_exact(&mut b).await.unwrap();
            request.push(b[0]);
        }
        assert_eq!(request[3], 0x03);
        assert_eq!(&request[5..5 + len], b"tunnel.example.test");
        stream
            .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut buf = [0_u8; 8];
        let read = stream.read(&mut buf).await.unwrap();
        stream.write_all(&buf[..read]).await.unwrap();
    });
    let proxy = ProxySpec::parse(&format!("socks5h://{proxy_addr}")).unwrap();
    let mut tunnel = dial_via_proxy_authority_with_timeout(
        &proxy,
        "tunnel.example.test:28443",
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    tunnel.write_all(b"remote!!").await.unwrap();
    let mut echoed = [0_u8; 8];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"remote!!");
    drop(tunnel);
    common::join(server).await;
}

/// A proxy that is not running is a **proxy** failure, and its message names
/// the proxy — the most common real-world case (#23 item 1).
///
/// The reported symptom was `Connection refused (os error 61)` from
/// `http://127.0.0.1:3128` with the local proxy stopped. The GUI's failure buckets
/// filed it under 「其它」 because neither the type nor the text mentioned a
/// proxy. A refused proxy socket is now `TransportError::Proxy` carrying the
/// proxy's own `host:port`, so the text starts `proxy error: TCP connect to
/// the proxy 127.0.0.1:3128 failed`.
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

/// A proxy that answers `CONNECT 200` and then forwards nothing, like a routing proxy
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
        .connect_via_proxy_authority(&proxy, "tunnel.example.test:28443", "tunnel.example.test")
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
        "http://user@127.0.0.1:8080@127.0.0.1:8080",
        "http://:pass@127.0.0.1:8080",
        "http://user:%zz@127.0.0.1:8080",
    ] {
        assert!(
            ProxySpec::parse(url).is_err(),
            "{url:?} should not parse as a proxy URL"
        );
    }

    assert_eq!(
        ProxySpec::parse("https://127.0.0.1:8443").unwrap().protocol,
        ProxyProtocol::HttpsConnect
    );
    assert!(ProxySpec::parse("http://user:pass@127.0.0.1:8080").is_ok());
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
