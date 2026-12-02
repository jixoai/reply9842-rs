#![cfg(feature = "quic")]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::QuicClientConfig;
use r9842_transport::TransportError;
use r9842_transport::quic::{QuicDialer, QuicListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Dials with a raw quinn client and an explicit ALPN offer.
async fn dial_raw(
    addr: SocketAddr,
    alpn: Option<&[u8]>,
) -> Result<quinn::Connection, quinn::ConnectionError> {
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let tls = common::insecure_client_config(alpn, &[&rustls::version::TLS13]);
    let crypto = QuicClientConfig::try_from(tls).unwrap();
    let config = quinn::ClientConfig::new(Arc::new(crypto));
    endpoint.set_default_client_config(config);
    endpoint.connect(addr, "localhost").unwrap().await
}

#[tokio::test]
async fn quic_echo_negotiates_alpn() {
    let cert = common::self_signed("localhost");
    let listener = QuicListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut session = listener.accept().await?;
        common::echo(&mut session).await?;
        Ok::<(), TransportError>(())
    });

    let dialer = QuicDialer::insecure().unwrap();
    let mut client = dialer.dial(addr, "localhost").await.unwrap();
    assert_eq!(
        client.connection().negotiated_alpn(),
        Some(r9842_transport::ALPN.to_vec())
    );

    client.write_all(b"quic-frame").await.unwrap();
    let mut echoed = [0_u8; 10];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"quic-frame");

    client.shutdown().await.unwrap();
    common::join(server).await.unwrap();
}

#[tokio::test]
async fn quic_connection_reuses_streams() {
    let cert = common::self_signed("localhost");
    let listener = QuicListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let connection = listener.accept_connection().await?;
        for expected in [b"one", b"two"] {
            let mut session = connection.accept_session().await?;
            let mut buf = [0_u8; 3];
            session.read_exact(&mut buf).await?;
            assert_eq!(&buf, expected);
            session.write_all(&buf).await?;
            session.shutdown().await?;
        }
        // Keep the connection alive until the client has consumed both echoes;
        // closing it here could race ahead of the final stream data.
        let _ = done_rx.await;
        Ok::<(), TransportError>(())
    });

    let dialer = QuicDialer::insecure().unwrap();
    let connection = dialer.connect(addr, "localhost").await.unwrap();
    for payload in [b"one", b"two"] {
        let mut session = connection.open_session().await.unwrap();
        session.write_all(payload).await.unwrap();
        session.shutdown().await.unwrap();
        let mut echoed = [0_u8; 3];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, payload);
    }

    done_tx.send(()).unwrap();
    common::join(server).await.unwrap();
}

#[tokio::test]
async fn default_verification_rejects_self_signed_certificate() {
    let cert = common::self_signed("localhost");
    let listener = QuicListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { listener.accept_connection().await.map(|_| ()) });

    let dialer = QuicDialer::verified().unwrap();
    let error = match dialer.connect(addr, "localhost").await {
        Ok(_) => panic!("self-signed certificate must be rejected"),
        Err(error) => error,
    };
    match error {
        TransportError::Quic {
            source: Some(source),
            ..
        } => {
            assert!(
                source
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("certificate")
                    || source
                        .to_string()
                        .to_ascii_lowercase()
                        .contains("unknown issuer"),
                "unexpected certificate error: {source}"
            );
        }
        other => panic!("expected a QUIC certificate error, got {other:?}"),
    }
    assert!(common::join(server).await.is_err());
}

#[tokio::test]
async fn wrong_alpn_is_rejected_during_handshake() {
    let cert = common::self_signed("localhost");
    let listener = QuicListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { listener.accept_connection().await.map(|_| ()) });

    let error = dial_raw(addr, Some(b"reply9842/2")).await.unwrap_err();
    assert!(
        error.to_string().contains("protocol"),
        "unexpected wrong-ALPN error: {error}"
    );
    assert!(common::join(server).await.is_err());
}

#[tokio::test]
async fn missing_alpn_is_rejected_during_handshake() {
    let cert = common::self_signed("localhost");
    let listener = QuicListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { listener.accept_connection().await.map(|_| ()) });

    let error = dial_raw(addr, None).await.unwrap_err();
    assert!(
        error.to_string().contains("protocol"),
        "unexpected missing-ALPN error: {error}"
    );
    assert!(common::join(server).await.is_err());
}

#[tokio::test]
async fn quic_handshake_timeout_is_reported() {
    // A bound UDP socket that never answers Initial packets is a black hole
    // for the handshake.
    let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = blackhole.local_addr().unwrap();

    let dialer = QuicDialer::insecure()
        .unwrap()
        .with_handshake_timeout(Duration::from_millis(100));
    let error = match dialer.connect(addr, "localhost").await {
        Ok(_) => panic!("a black-holed handshake must not succeed"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            TransportError::Timeout {
                phase: "QUIC handshake",
                ..
            }
        ),
        "expected a QUIC handshake timeout, got {error:?}"
    );
    drop(blackhole);
}

#[tokio::test]
async fn accept_session_times_out_when_peer_opens_nothing() {
    let cert = common::self_signed("localhost");
    let listener = QuicListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem.as_bytes(),
        cert.key_pem.as_bytes(),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let connection = listener.accept_connection().await?;
        let error = match connection
            .accept_session_with_timeout(Duration::from_millis(150))
            .await
        {
            Ok(_) => panic!("accept_session must time out when no stream is opened"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                TransportError::Timeout {
                    phase: "QUIC stream accept",
                    ..
                }
            ),
            "expected a stream-accept timeout, got {error:?}"
        );
        Ok::<(), TransportError>(())
    });

    let dialer = QuicDialer::insecure().unwrap();
    let connection = dialer.connect(addr, "localhost").await.unwrap();
    common::join(server).await.unwrap();
    drop(connection);
}
