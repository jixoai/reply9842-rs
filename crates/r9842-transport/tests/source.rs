#![cfg(feature = "bind-source")]

mod common;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use r9842_transport::TransportError;
use r9842_transport::source::{SourceBinding, connect_tcp};
use r9842_transport::tls::{TlsConnector, TlsListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn binds_requested_ip_and_connects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (_stream, peer) = listener.accept().await.unwrap();
        assert_eq!(peer.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    });

    let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let stream = connect_tcp(addr, SourceBinding::Ip(local), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(stream.local_addr().unwrap().ip(), local);
    drop(stream);
    common::join(server).await;
}

#[tokio::test]
async fn family_mismatch_is_reported_before_connecting() {
    let remote: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);

    let error = connect_tcp(remote, SourceBinding::Ip(v6), Duration::from_millis(100))
        .await
        .unwrap_err();
    match error {
        TransportError::SourceFamilyMismatch {
            local,
            remote: reported,
        } => {
            assert_eq!(local, v6);
            assert_eq!(reported, remote);
        }
        other => panic!("expected a family mismatch, got {other:?}"),
    }

    let socket_binding = SourceBinding::Socket("[::1]:0".parse().unwrap());
    let error = connect_tcp(remote, socket_binding, Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(matches!(error, TransportError::SourceFamilyMismatch { .. }));
}

#[tokio::test]
async fn bind_failure_keeps_local_address() {
    let remote: SocketAddr = "127.0.0.1:9".parse().unwrap();
    // TEST-NET-1 is never a local address.
    let local: IpAddr = "192.0.2.1".parse().unwrap();

    let error = connect_tcp(remote, SourceBinding::Ip(local), Duration::from_millis(100))
        .await
        .unwrap_err();
    match error {
        TransportError::Bind { addr, .. } => {
            assert_eq!(addr, SocketAddr::new(local, 0));
        }
        other => panic!("expected a bind error, got {other:?}"),
    }
}

#[tokio::test]
async fn tls_handshake_over_source_bound_stream() {
    let cert = common::self_signed("localhost");
    let listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await?;
        common::echo(&mut stream).await?;
        Ok::<(), TransportError>(())
    });

    let connector = TlsConnector::insecure().unwrap();
    let mut client = connector
        .connect_bound(
            addr,
            SourceBinding::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "localhost",
        )
        .await
        .unwrap();
    assert_eq!(
        client.get_ref().1.alpn_protocol(),
        Some(r9842_transport::ALPN)
    );
    client.write_all(b"bound-tls").await.unwrap();
    let mut echoed = [0_u8; 9];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"bound-tls");
    client.shutdown().await.unwrap();
    common::join(server).await.unwrap();
}
