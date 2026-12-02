#![cfg(feature = "proxy-dial")]

use std::time::Duration;

use r9842_transport::proxy::{ProxySpec, dial_via_proxy_with_timeout};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn http_connect_tunnel_carries_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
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

    server.await.unwrap();
}

#[tokio::test]
async fn connect_rejection_is_a_proxy_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });

    let proxy = ProxySpec::parse(&format!("http://{proxy_addr}")).unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(
        matches!(error, r9842_transport::TransportError::Proxy { .. }),
        "expected a proxy error, got {error:?}"
    );

    server.await.unwrap();
}

#[tokio::test]
async fn socks5_parses_but_is_not_implemented() {
    let proxy = ProxySpec::parse("socks5://127.0.0.1:1080").unwrap();
    let target: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
    let error = dial_via_proxy_with_timeout(&proxy, target, Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        r9842_transport::TransportError::Unsupported { .. }
    ));
}
