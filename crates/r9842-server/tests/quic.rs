//! QUIC listening on the production server.
//!
//! These tests exercise the wiring, not the transport: `r9842-transport` already
//! has its own QUIC suite. What is new here is that `RelayServer` binds a UDP
//! endpoint next to its TCP listener and serves the *same* sessions over it.
//!
//! # Why a port is reserved for both families
//!
//! The server binds TCP first and then QUIC on the same port number. Asking for
//! `127.0.0.1:0` only lets *TCP* pick a free port; the QUIC bind then fails if
//! that port's UDP side is already taken by another process. The Go server hit
//! exactly this (`reserveTCPAddr` checked TCP only and produced intermittent
//! `address already in use` failures), so every fixture here pre-reserves a
//! port that is free for **both** TCP and UDP.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use r9842_server::{RelayServer, ServerConfig, ServerOptions, Stats};
use r9842_transport::quic::QuicDialer;
use r9842_wire::{
    DecodeLimits, DecodePayload, EncodePayload, Feature, Frame, FrameType, Headers, Hello,
    PROTOCOL_VERSION, Request, RequestEncoding, RequestFlags, ResponseChunk, ResponseEnd,
    ResponseHead,
};
use rustls::RootCertStore;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use common::{TestCert, UpstreamHandle, constant, pattern, start_upstream};

/// A live QUIC-enabled server plus its upstream.
struct QuicFixture {
    cert: TestCert,
    addr: SocketAddr,
    server: r9842_server::ServerHandle,
    upstream: UpstreamHandle,
}

/// A `(tcp, udp)` pair that is free on the loopback interface.
///
/// Lifted from the Go server's `reserveTCPAddr`, which was fixed after
/// `address already in use` flakes: a TCP-only reservation is not enough once
/// the same port number must also be bindable over UDP.
fn reserve_tcp_udp_addr() -> SocketAddr {
    for _ in 0..20 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("tcp probe");
        let addr = listener.local_addr().expect("tcp addr");
        match std::net::UdpSocket::bind(addr) {
            Ok(udp) => {
                drop(udp);
                drop(listener);
                return addr;
            }
            // The port is taken on the UDP side; pick another TCP port.
            Err(_) => drop(listener),
        }
    }
    panic!("could not find a port free for both TCP and UDP in 20 attempts");
}

/// Asserts nothing still listens on `addr` over UDP.
///
/// Retries: `QuicListener::close` stops accepting immediately, but quinn's
/// endpoint driver only drops the UDP socket once its last connection is gone,
/// so an immediate re-bind can race the driver's shutdown.
async fn assert_udp_port_released(addr: SocketAddr) {
    // The transport does not set SO_REUSEPORT, so a successful re-bind proves
    // the old endpoint really released the port.
    for _ in 0..50 {
        if std::net::UdpSocket::bind(addr).is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the UDP port {addr} must be free after shutdown");
}

/// A QUIC dialer that trusts only the fixture certificate.
fn quic_dialer(cert: &TestCert) -> QuicDialer {
    let mut roots = RootCertStore::empty();
    roots
        .add(cert.cert_der.clone())
        .expect("a generated certificate must be a valid root");
    QuicDialer::with_root_certificates(roots).expect("the QUIC client config must build")
}

/// Destructures a fixture into the pieces a test needs, keeping the upstream
/// handle so its port is released at the end.
fn split_fixture(
    fixture: QuicFixture,
) -> (
    TestCert,
    SocketAddr,
    r9842_server::ServerHandle,
    UpstreamHandle,
) {
    (fixture.cert, fixture.addr, fixture.server, fixture.upstream)
}

/// Starts a relay server with QUIC enabled on a pre-reserved TCP+UDP port.
async fn start_quic_fixture(options: ServerOptions) -> QuicFixture {
    let cert = common::self_signed();
    let upstream = start_upstream(constant(200, pattern(4096))).await;
    let addr = reserve_tcp_udp_addr();
    let server = RelayServer::start(
        addr,
        ServerConfig {
            cert_pem: cert.cert_pem.as_bytes().to_vec(),
            key_pem: cert.key_pem.as_bytes().to_vec(),
            upstream_base: format!("http://{}", upstream.addr),
            options,
            dictionary: None,
            stats: Arc::new(Stats::null()),
            idem: None,
        },
    )
    .await
    .expect("the QUIC-enabled server must start");
    QuicFixture {
        cert,
        addr,
        server,
        upstream,
    }
}

/// Minimal framed client over any byte stream, so the same helper drives a
/// QUIC session and a TCP one.
struct FrameClient<S> {
    stream: S,
    buffer: Vec<u8>,
    limits: DecodeLimits,
}

impl<S> FrameClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn new(stream: S) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            limits: DecodeLimits::default(),
        }
    }

    async fn write_payload<P: EncodePayload>(&mut self, payload: &P) {
        let frame = payload.to_frame().expect("the payload must encode");
        self.write_frame(&frame).await;
    }

    async fn write_frame(&mut self, frame: &Frame) {
        let bytes = frame.encode().expect("the frame must encode");
        self.stream
            .write_all(&bytes)
            .await
            .expect("the frame write must succeed");
        self.stream.flush().await.expect("the flush must succeed");
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        loop {
            match Frame::decode_prefix_with_limits(&self.buffer, &self.limits) {
                Ok((frame, consumed)) => {
                    self.buffer.drain(..consumed);
                    return Ok(frame);
                }
                Err(error) if error.is_incomplete() => {}
                Err(error) => return Err(format!("bad frame from the server: {error}")),
            }
            let mut chunk = [0u8; 8192];
            let read = tokio::time::timeout(common::FRAME_TIMEOUT, self.stream.read(&mut chunk))
                .await
                .map_err(|_| "timed out waiting for a frame".to_owned())?
                .map_err(|error| format!("read failed: {error}"))?;
            if read == 0 {
                return Err("the server closed the connection".to_owned());
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    /// Sends `HELLO` and asserts `HELLO_ACK` comes back.
    async fn handshake(&mut self, features: Feature) -> Frame {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            client: "r9842-server-quic-tests/0".to_owned(),
            features,
            max_frame: r9842_wire::DEFAULT_MAX_FRAME,
            auth_token: Bytes::new(),
        };
        self.write_payload(&hello).await;
        let frame = self.read_frame().await.expect("HELLO_ACK must arrive");
        assert_eq!(frame.frame_type, FrameType::HelloAck, "expected HELLO_ACK");
        frame
    }

    /// One identity `REQUEST`, returning the status and total bytes.
    async fn request(&mut self, path: &str, body: Bytes) -> (u16, Vec<Bytes>, u64) {
        let request = Request {
            request_id: 1,
            idem_key: [0x11; 32],
            result_id: *blake3::hash(&body).as_bytes(),
            base_id: [0; 32],
            flags: RequestFlags::NONE,
            encoding: RequestEncoding::Identity,
            method: "POST".to_owned(),
            path: path.to_owned(),
            headers: Headers::new(),
            body,
        };
        self.write_payload(&request).await;

        let frame = self.read_frame().await.expect("RESPONSE_HEAD must arrive");
        assert_eq!(frame.frame_type, FrameType::ResponseHead, "expected a head");
        let head = ResponseHead::from_frame(&frame).expect("the head must decode");

        let mut chunks = Vec::new();
        loop {
            let frame = self
                .read_frame()
                .await
                .expect("a response frame must arrive");
            match frame.frame_type {
                FrameType::ResponseChunk => {
                    let chunk =
                        ResponseChunk::from_frame(&frame).expect("RESPONSE_CHUNK must decode");
                    chunks.push(chunk.data);
                }
                FrameType::ResponseEnd => {
                    let end = ResponseEnd::from_frame(&frame).expect("RESPONSE_END must decode");
                    return (head.status, chunks, end.body_written);
                }
                other => panic!("unexpected {other} before RESPONSE_END"),
            }
        }
    }
}

/// The acceptance criterion: a real `QuicDialer` completes `HELLO`/`HELLO_ACK`
/// and one request against the production server.
#[tokio::test]
async fn quic_round_trip_serves_a_request() {
    let options = ServerOptions {
        quic: true,
        ..ServerOptions::default()
    };
    let (cert, addr, server) = {
        let fixture = start_quic_fixture(options).await;
        (fixture.cert, fixture.addr, fixture.server)
    };

    let dialer = quic_dialer(&cert);
    let stream = dialer
        .dial(addr, "localhost")
        .await
        .expect("the QUIC handshake and first session must succeed");
    let mut client = FrameClient::new(stream);

    client.handshake(Feature::NONE).await;
    let (status, chunks, total) = client
        .request("/v1/chat", Bytes::from_static(b"hello quic"))
        .await;
    assert_eq!(status, 200, "the fixture upstream answers 200");
    let body: Vec<u8> = chunks.iter().flat_map(|c| c.to_vec()).collect();
    assert_eq!(
        body.len() as u64,
        total,
        "chunks must account for the total"
    );
    assert_eq!(
        body,
        pattern(4096).to_vec(),
        "the body must be the upstream's"
    );

    server.shutdown().await.expect("shutdown must succeed");
    assert_udp_port_released(addr).await;
}

/// Without `-quic` no UDP endpoint exists, so a QUIC dial must fail while TCP
/// still serves. This is what proves the flag actually gates.
#[tokio::test]
async fn quic_is_absent_when_the_flag_is_off() {
    let options = ServerOptions {
        quic: false,
        ..ServerOptions::default()
    };
    // Reserve a port so the TCP listener has a known number; QUIC is off, so
    // there is nothing bound on the UDP side of it.
    let addr = reserve_tcp_udp_addr();
    let cert = common::self_signed();
    let upstream = start_upstream(constant(200, pattern(256))).await;
    let server = RelayServer::start(
        addr,
        ServerConfig {
            cert_pem: cert.cert_pem.as_bytes().to_vec(),
            key_pem: cert.key_pem.as_bytes().to_vec(),
            upstream_base: format!("http://{}", upstream.addr),
            options,
            dictionary: None,
            stats: Arc::new(Stats::null()),
            idem: None,
        },
    )
    .await
    .expect("the TCP-only server must start");

    // TCP still works.
    let connector = common::connector(&cert);
    let tcp = connector
        .connect(addr, "localhost")
        .await
        .expect("TCP must still serve with QUIC off");
    let mut tcp_client = FrameClient::new(tcp);
    tcp_client.handshake(Feature::NONE).await;

    // QUIC must not: nothing listens on that UDP port. A short handshake
    // deadline keeps the test fast either way (refused or black-holed).
    let dialer = quic_dialer(&cert).with_handshake_timeout(Duration::from_millis(750));
    let result = dialer.dial(addr, "localhost").await;
    assert!(
        result.is_err(),
        "a QUIC dial must fail when -quic is off, got a live session"
    );

    server.shutdown().await.expect("shutdown must succeed");
    assert_udp_port_released(addr).await;
    drop(upstream);
}

/// The cap is one semaphore for both transports. With `max_conns = 1` a QUIC
/// peer must not be *served a session* while a TCP connection holds the only
/// permit.
///
/// # What this can and cannot assert
///
/// TCP refuses over-cap sockets before any TLS byte (the socket is dropped at
/// accept time). QUIC cannot: `QuicListener::accept_connection` completes the
/// handshake before returning, so the earliest the server can see the cap is
/// after the handshake. The guarantee is therefore "no session is served", not
/// "the handshake fails" — an over-cap QUIC peer completes a handshake and is
/// then closed without ever getting a `HELLO_ACK`. That is still what stops a
/// QUIC bypass: no permit means no session, no upstream request, no pump.
///
/// This is the test that catches a QUIC bypass of the cap.
#[tokio::test]
async fn the_concurrency_cap_covers_both_transports() {
    let options = ServerOptions {
        quic: true,
        max_conns: 1,
        ..ServerOptions::default()
    };
    let (cert, addr, server, upstream) = split_fixture(start_quic_fixture(options).await);

    // One raw TCP connection holds the only permit. It never sends a ClientHello
    // by design: the permit is taken at accept time, before the handshake.
    let tcp = TcpStream::connect(addr).await.expect("raw TCP connect");
    // Give the accept loop a moment to acquire the permit for this socket.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let dialer = quic_dialer(&cert).with_handshake_timeout(Duration::from_millis(2500));
    // The handshake may complete; the session must not.
    let over_cap = serve_quic_session(&dialer, addr).await;
    assert!(
        over_cap.is_err(),
        "QUIC must not be served a session while a TCP connection holds the only permit"
    );

    // Freeing the permit must make QUIC work again, proving the refusal above
    // was the cap and not a broken QUIC path.
    drop(tcp);
    tokio::time::sleep(Duration::from_millis(100)).await;
    serve_quic_session(&dialer, addr)
        .await
        .expect("QUIC must be served once the permit is free");

    server.shutdown().await.expect("shutdown must succeed");
    upstream.shutdown().await;
}

/// Dials QUIC and drives a `HELLO` up to `HELLO_ACK`.
///
/// Returns `Err` when the server refused the session, whether by failing the
/// handshake or by closing the connection before answering `HELLO`.
async fn serve_quic_session(dialer: &QuicDialer, addr: SocketAddr) -> Result<(), String> {
    let stream = dialer
        .dial(addr, "localhost")
        .await
        .map_err(|error| format!("dial: {error}"))?;
    let mut client = FrameClient::new(stream);
    let hello = Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "r9842-server-quic-tests/0".to_owned(),
        features: Feature::NONE,
        max_frame: r9842_wire::DEFAULT_MAX_FRAME,
        auth_token: Bytes::new(),
    };
    client.write_payload(&hello).await;
    let frame = client
        .read_frame()
        .await
        .map_err(|error| format!("read: {error}"))?;
    assert_eq!(frame.frame_type, FrameType::HelloAck, "expected HELLO_ACK");
    Ok(())
}

/// An open QUIC session must not outlive `ServerHandle::shutdown`.
#[tokio::test]
async fn shutdown_covers_quic_sessions() {
    let options = ServerOptions {
        quic: true,
        ..ServerOptions::default()
    };
    let (cert, addr, server, upstream) = split_fixture(start_quic_fixture(options).await);

    let dialer = quic_dialer(&cert);
    let stream = dialer.dial(addr, "localhost").await.expect("QUIC dial");
    let mut client = FrameClient::new(stream);
    client.handshake(Feature::NONE).await;

    // Shut down with the session still open; the accept loop must stop and the
    // QUIC session task must not be orphaned.
    let shutdown = tokio::time::timeout(Duration::from_secs(10), server.shutdown()).await;
    let result = shutdown.expect("shutdown must not hang on an open QUIC session");
    result.expect("shutdown must succeed");
    upstream.shutdown().await;

    // No task may outlive the handle. The allowance is the test's own runtime
    // task; one leaked QUIC session task would push the count to 2 and fail,
    // which is why this asserts tasks and not just the port.
    common::assert_no_leaked_tasks(1).await;
    assert_udp_port_released(addr).await;
}
