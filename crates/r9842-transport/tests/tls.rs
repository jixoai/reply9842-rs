mod common;

use std::time::Duration;

use r9842_transport::TransportError;
use r9842_transport::tls::{TlsConnector, TlsListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn tls_echo_negotiates_alpn() {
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
    let mut client = connector.connect(addr, "localhost").await.unwrap();
    assert_eq!(
        client.get_ref().1.alpn_protocol(),
        Some(r9842_transport::ALPN)
    );

    client.write_all(b"framed-bytes").await.unwrap();
    let mut echoed = [0_u8; 12];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"framed-bytes");

    client.shutdown().await.unwrap();
    common::join(server).await.unwrap();
}

#[tokio::test]
async fn default_verification_rejects_self_signed_certificate() {
    let cert = common::self_signed("localhost");
    let listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let connector = TlsConnector::verified().unwrap();
    let error = connector.connect(addr, "localhost").await.unwrap_err();
    assert!(
        matches!(error, TransportError::Tls { .. }),
        "self-signed certificate must fail verification, got {error:?}"
    );
    assert!(common::join(server).await.is_err());
}

#[tokio::test]
async fn tls_handshake_timeout_is_reported() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Accept the TCP connection but never answer the ClientHello.
    let server = tokio::spawn(async move {
        let (stream, _peer) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(stream);
    });

    let connector = TlsConnector::insecure()
        .unwrap()
        .with_handshake_timeout(Duration::from_millis(200));
    let error = connector.connect(addr, "localhost").await.unwrap_err();
    assert!(
        matches!(error, TransportError::Timeout { .. }),
        "expected a timeout, got {error:?}"
    );
    common::join(server).await;
}
