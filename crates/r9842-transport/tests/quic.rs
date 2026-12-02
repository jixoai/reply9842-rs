#![cfg(feature = "quic")]

mod common;

use r9842_transport::TransportError;
use r9842_transport::quic::{QuicDialer, QuicListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
