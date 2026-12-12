mod common;

use std::sync::Arc;
use std::time::Duration;

use r9842_transport::TransportError;
use r9842_transport::tls::{TlsConnector, TlsListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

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
async fn trusted_private_ca_with_correct_name_is_accepted() {
    let ca = common::test_ca();
    let cert = common::ca_signed(&ca, "localhost");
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
        assert!(
            stream.get_ref().0.nodelay()?,
            "accepted TLS streams must have TCP_NODELAY set"
        );
        common::echo(&mut stream).await?;
        Ok::<(), TransportError>(())
    });

    let connector = TlsConnector::with_root_certificates(common::root_store(&ca)).unwrap();
    let mut client = connector.connect(addr, "localhost").await.unwrap();
    assert!(client.get_ref().0.nodelay().unwrap());
    client.write_all(b"private-ca").await.unwrap();
    let mut echoed = [0_u8; 10];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"private-ca");
    client.shutdown().await.unwrap();
    common::join(server).await.unwrap();
}

#[tokio::test]
async fn hostname_mismatch_is_rejected() {
    let ca = common::test_ca();
    let cert = common::ca_signed(&ca, "localhost");
    let listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let connector = TlsConnector::with_root_certificates(common::root_store(&ca)).unwrap();
    let error = connector.connect(addr, "example.com").await.unwrap_err();
    assert!(
        matches!(error, TransportError::Tls { .. }),
        "hostname mismatch must fail verification, got {error:?}"
    );
    assert!(common::join(server).await.is_err());
}

#[tokio::test]
async fn expired_certificate_is_rejected() {
    let ca = common::test_ca();
    let cert = common::ca_signed_expired(&ca, "localhost");
    let listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

    let connector = TlsConnector::with_root_certificates(common::root_store(&ca)).unwrap();
    let error = connector.connect(addr, "localhost").await.unwrap_err();
    assert!(
        matches!(error, TransportError::Tls { .. }),
        "expired certificate must fail verification, got {error:?}"
    );
    assert!(common::join(server).await.is_err());
}

#[tokio::test]
async fn client_rejects_server_that_does_not_select_alpn() {
    let cert = common::self_signed("localhost");
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(rustls::ALL_VERSIONS)
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert_der.clone()], cert.key_der.clone_key())
    .unwrap();
    config.alpn_protocols = Vec::new();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _peer) = listener.accept().await.unwrap();
        // Complete the TLS handshake without selecting ALPN and keep the
        // connection open long enough for the client to run its post-check.
        let mut stream = acceptor.accept(tcp).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = stream.shutdown().await;
    });

    let connector = TlsConnector::insecure().unwrap();
    let error = connector.connect(addr, "localhost").await.unwrap_err();
    assert!(
        matches!(
            error,
            TransportError::Alpn {
                negotiated: None,
                ..
            }
        ),
        "client must reject a server that selects no ALPN, got {error:?}"
    );
    common::join(server).await;
}

#[tokio::test]
async fn tls_handshake_timeout_is_reported() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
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
    // A direct dial's timeout stays the plain `Timeout` (and its text stays
    // `TLS handshake timed out after …`): there really is nothing between this
    // process and the server, so the deadline is all the evidence there is.
    // Only a dial through a proxy re-attributes the same symptom to
    // `ProxyTunnel` (see `tests/proxy.rs`).
    assert!(
        matches!(
            error,
            TransportError::Timeout {
                phase: "TLS handshake",
                ..
            }
        ),
        "expected a plain TLS handshake timeout, got {error:?}"
    );
    assert_eq!(error.to_string(), "TLS handshake timed out after 200ms");
    common::join(server).await;
}

#[tokio::test]
async fn tls_handshake_over_existing_tcp_stream() {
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
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut client = connector.connect_over(tcp, "localhost").await.unwrap();
    assert_eq!(
        client.get_ref().1.alpn_protocol(),
        Some(r9842_transport::ALPN)
    );
    client.write_all(b"over-existing").await.unwrap();
    let mut echoed = [0_u8; 13];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"over-existing");
    client.shutdown().await.unwrap();
    common::join(server).await.unwrap();
}

#[tokio::test]
async fn connect_host_resolves_and_completes_handshake() {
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
    // `localhost` may resolve to ::1 before 127.0.0.1; every resolved address
    // is tried inside the shared deadline.
    let mut client = connector
        .connect_host("localhost", addr.port(), "localhost")
        .await
        .unwrap();
    client.write_all(b"host-dial").await.unwrap();
    let mut echoed = [0_u8; 9];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"host-dial");
    client.shutdown().await.unwrap();
    common::join(server).await.unwrap();
}

#[tokio::test]
async fn failed_handshake_does_not_close_listener() {
    let cert = common::self_signed("localhost");
    let listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    // First connection sends a plaintext HTTP request instead of a ClientHello.
    let garbage = tokio::spawn(async move {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut buf = [0_u8; 64];
        let _ = tcp.read(&mut buf).await;
    });
    let bad = timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("first accept timed out")
        .expect_err("plaintext peer must not complete a TLS handshake");
    assert!(
        matches!(bad, TransportError::Tls { .. } | TransportError::Io(_)),
        "unexpected handshake error: {bad:?}"
    );
    common::join(garbage).await;

    // The same listener must still accept a valid client.
    let connector = TlsConnector::insecure().unwrap();
    let accept = listener.accept();
    let connect = connector.connect(addr, "localhost");
    let (accepted, connected) = tokio::join!(timeout(Duration::from_secs(5), accept), connect);
    let (mut server_stream, _peer) = accepted
        .expect("second accept timed out")
        .expect("listener must accept after a failed handshake");
    let mut client_stream = connected.expect("valid handshake failed");

    let exchange = async {
        client_stream.write_all(b"after-failure").await?;
        let mut buf = [0_u8; 13];
        server_stream.read_exact(&mut buf).await?;
        server_stream.write_all(&buf).await?;
        client_stream.read_exact(&mut buf).await?;
        Ok::<_, std::io::Error>(())
    };
    timeout(Duration::from_secs(2), exchange)
        .await
        .expect("echo timed out")
        .unwrap();
}

#[tokio::test]
async fn slow_tcp_connection_does_not_block_accept_tcp() {
    let cert = common::self_signed("localhost");
    let listener = TlsListener::bind(
        "127.0.0.1:0",
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    // Connect but never send a ClientHello.
    let slow = TcpStream::connect(addr).await.unwrap();
    let (first, _) = timeout(Duration::from_secs(1), listener.accept_tcp())
        .await
        .expect("accept_tcp must not wait for a handshake")
        .unwrap();

    // A second TCP connection must be accepted while the first is idle.
    let second_client = TcpStream::connect(addr).await.unwrap();
    let (second, _) = timeout(Duration::from_secs(1), listener.accept_tcp())
        .await
        .expect("accept_tcp must not be blocked by an idle first connection")
        .unwrap();

    assert!(first.nodelay().unwrap());
    assert!(second.nodelay().unwrap());
    drop(slow);
    drop(first);
    drop(second_client);
    drop(second);
}
