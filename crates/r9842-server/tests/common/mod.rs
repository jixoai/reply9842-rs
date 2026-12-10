//! Shared fixtures: an upstream echo server, TLS material and a raw v3 client.
//!
//! Every helper binds a temporary port, so tests never collide.

#![allow(dead_code)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse, StatusCode};
use hyper_util::rt::TokioIo;
use r9842_server::{Dictionary, RelayServer, ServerConfig, ServerOptions};
use r9842_transport::tls::{ClientTlsStream, TlsConnector};
use r9842_wire::{
    DecodeLimits, DecodePayload, EncodePayload, ErrorCode, ErrorFrame, Feature, Frame, FrameType,
    Headers, Hello, PROTOCOL_VERSION, Request, RequestEncoding, RequestFlags, ResponseChunk,
    ResponseEnd, Resume, ResumeFlags,
};
use rustls::RootCertStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// How long a test waits for an expected frame.
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// A self-signed certificate for `localhost`.
pub struct TestCert {
    /// PEM certificate chain.
    pub cert_pem: String,
    /// PEM private key.
    pub key_pem: String,
    /// DER certificate, as a trust anchor for the test client.
    pub cert_der: rustls::pki_types::CertificateDer<'static>,
}

/// Generates a self-signed certificate for `localhost`.
pub fn self_signed() -> TestCert {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("rcgen must generate a certificate");
    TestCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
        cert_der: cert.der().clone(),
    }
}

/// A v3 client connector that trusts only the fixture certificate.
pub fn connector(cert: &TestCert) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots
        .add(cert.cert_der.clone())
        .expect("a generated certificate must be a valid root");
    TlsConnector::with_root_certificates(roots).expect("the client config must build")
}

/// A live test server plus its upstream.
pub struct Fixture {
    /// TLS material the server was started with.
    pub cert: TestCert,
    /// Server handle; shut it down explicitly to release the port.
    pub server: r9842_server::ServerHandle,
    /// Bound tunnel address.
    pub addr: SocketAddr,
    /// Upstream echo server.
    pub upstream: UpstreamHandle,
}

impl Fixture {
    /// Shuts the server and upstream down, then asserts both ports are free.
    pub async fn shutdown(self) {
        let addr = self.addr;
        let upstream_addr = self.upstream.addr;
        self.server
            .shutdown()
            .await
            .expect("server shutdown must succeed");
        self.upstream.shutdown().await;
        assert_port_released(addr).await;
        assert_port_released(upstream_addr).await;
    }
}

/// An upstream HTTP server.
pub struct UpstreamHandle {
    /// Bound address.
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl UpstreamHandle {
    /// Stops the upstream and waits for its accept loop to end.
    pub async fn shutdown(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Starts a test server whose upstream returns `(status, body)` for every
/// request, and whose tunnel advertises `options.features`.
pub async fn start_fixture<F>(handler: F, options: ServerOptions) -> Fixture
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    start_fixture_with_dictionary(handler, options, None).await
}

/// Same as [`start_fixture`], but with a delta dictionary attached.
pub async fn start_fixture_with_dictionary<F>(
    handler: F,
    options: ServerOptions,
    dictionary: Option<std::sync::Arc<Dictionary>>,
) -> Fixture
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    start_fixture_full(handler, options, dictionary, None).await
}

/// Starts a server with both a dictionary and a disk idempotency region.
///
/// The region is what makes a `RESUME` survive a restart; the resume tests
/// pass the same directory to two consecutive servers to prove it.
pub async fn start_fixture_full<F>(
    handler: F,
    options: ServerOptions,
    dictionary: Option<std::sync::Arc<Dictionary>>,
    idem: Option<std::sync::Arc<r9842_server::IdemStore>>,
) -> Fixture
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    start_fixture_with_upstreams(handler, options, dictionary, idem, None).await
}

/// Same as [`start_fixture_full`], but with a caller-supplied stats sink.
///
/// Needed by tests that assert on counters: every other fixture installs
/// `Stats::null()`, which discards everything.
pub async fn start_fixture_stats<F>(
    handler: F,
    options: ServerOptions,
    dictionary: Option<std::sync::Arc<Dictionary>>,
    idem: Option<std::sync::Arc<r9842_server::IdemStore>>,
    stats: std::sync::Arc<r9842_server::Stats>,
) -> Fixture
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    start_fixture_with_upstreams_and_stats(handler, options, dictionary, idem, None, stats).await
}

/// Same as [`start_fixture_full`], but `upstream_spec` overrides the upstream
/// list. Used by the failover test, which needs a dead first candidate.
pub async fn start_fixture_with_upstreams<F>(
    handler: F,
    options: ServerOptions,
    dictionary: Option<std::sync::Arc<Dictionary>>,
    idem: Option<std::sync::Arc<r9842_server::IdemStore>>,
    upstream_spec: Option<String>,
) -> Fixture
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    start_fixture_with_upstreams_and_stats(
        handler,
        options,
        dictionary,
        idem,
        upstream_spec,
        std::sync::Arc::new(r9842_server::Stats::null()),
    )
    .await
}

/// The innermost fixture builder: every knob explicit.
pub async fn start_fixture_with_upstreams_and_stats<F>(
    handler: F,
    options: ServerOptions,
    dictionary: Option<std::sync::Arc<Dictionary>>,
    idem: Option<std::sync::Arc<r9842_server::IdemStore>>,
    upstream_spec: Option<String>,
    stats: std::sync::Arc<r9842_server::Stats>,
) -> Fixture
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    let cert = self_signed();
    let upstream = start_upstream(handler).await;
    let server = RelayServer::start(
        "127.0.0.1:0",
        ServerConfig {
            cert_pem: cert.cert_pem.as_bytes().to_vec(),
            key_pem: cert.key_pem.as_bytes().to_vec(),
            upstream_base: upstream_spec
                .clone()
                .unwrap_or_else(|| format!("http://{}", upstream.addr)),
            options,
            dictionary,
            stats,
            idem,
        },
    )
    .await
    .expect("the test server must start");
    let addr = server.local_addr();
    Fixture {
        cert,
        server,
        addr,
        upstream,
    }
}

/// Starts a plain HTTP upstream.
pub async fn start_upstream<F>(handler: F) -> UpstreamHandle
where
    F: Fn(&str, &str, &Headers) -> (u16, Bytes) + Send + Sync + Clone + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the upstream must bind");
    let addr = listener
        .local_addr()
        .expect("the upstream must have an address");
    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _peer)) = listener.accept().await else {
                return;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: HttpRequest<Incoming>| {
                    let handler = handler.clone();
                    async move {
                        let method = request.method().as_str().to_owned();
                        let path = request.uri().to_string();
                        let mut headers = Headers::new();
                        for (name, value) in request.headers().iter() {
                            if let Ok(text) = value.to_str() {
                                headers.push(name.as_str(), text);
                            }
                        }
                        let (status, body) = handler(&method, &path, &headers);
                        // Drain the request body before answering. The server
                        // writes the whole body before it reads the head, so
                        // replying early closes the connection under a body
                        // still in flight and hyper reports "could not be
                        // parsed" instead of delivering the response. This is a
                        // fixture artefact; a real upstream reads its input.
                        //
                        // Independent of any particular test: it is what makes
                        // any fixture exchange with a non-trivial request body
                        // deterministic. The decode-limit tests depend on it,
                        // but so would any future test posting a body larger
                        // than one socket buffer.
                        use http_body_util::BodyExt as _;
                        let _ = request.into_body().collect().await;
                        let status = StatusCode::from_u16(status)
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                        Ok::<_, Infallible>(
                            HttpResponse::builder()
                                .status(status)
                                .header("content-type", "text/plain")
                                .header("x-upstream", "fixture")
                                .body(Full::new(body))
                                .expect("the fixture response must build"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    UpstreamHandle { addr, task }
}

/// A handler that always returns the same status and body.
pub fn constant(status: u16, body: Bytes) -> impl Fn(&str, &str, &Headers) -> (u16, Bytes) + Clone {
    move |_method, _path, _headers| (status, body.clone())
}

/// A deterministic body of `len` bytes that repeats every 251 bytes.
///
/// The period is prime, so a resumed slice can be checked byte-for-byte without
/// also matching an accidental alignment.
pub fn pattern(len: usize) -> Bytes {
    let mut data = Vec::with_capacity(len);
    for index in 0..len {
        data.push((index % 251) as u8);
    }
    Bytes::from(data)
}

/// A raw v3 client connection.
pub struct Client {
    stream: ClientTlsStream,
    limits: DecodeLimits,
    /// Bytes read but not yet consumed by a frame decode.
    buffer: Vec<u8>,
}

impl Client {
    /// Connects, sends `HELLO` and asserts `HELLO_ACK` arrives.
    pub async fn connect(addr: SocketAddr, cert: &TestCert, features: Feature) -> Self {
        let mut client = Self::connect_raw(addr, cert).await;
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            client: "r9842-testserver-tests/0".to_owned(),
            features,
            max_frame: r9842_wire::DEFAULT_MAX_FRAME,
            auth_token: Bytes::new(),
        };
        client.write_payload(&hello).await;
        let frame = client.read_frame().await.expect("HELLO_ACK must arrive");
        assert_eq!(frame.frame_type, FrameType::HelloAck, "expected HELLO_ACK");
        client
    }

    /// Connects without sending `HELLO`.
    pub async fn connect_raw(addr: SocketAddr, cert: &TestCert) -> Self {
        let connector = connector(cert);
        let stream = timeout(FRAME_TIMEOUT, connector.connect(addr, "localhost"))
            .await
            .expect("the TLS handshake must not time out")
            .expect("the TLS handshake must succeed");
        Self {
            stream,
            limits: DecodeLimits::default(),
            buffer: Vec::new(),
        }
    }

    /// Writes a typed payload as one frame.
    pub async fn write_payload<P: EncodePayload>(&mut self, payload: &P) {
        let frame = payload.to_frame().expect("the payload must encode");
        self.write_frame(&frame).await;
    }

    /// Writes raw bytes, for frames the wire crate refuses to encode.
    pub async fn raw_write(&mut self, bytes: &[u8]) {
        self.stream
            .write_all(bytes)
            .await
            .expect("the raw write must succeed");
        self.stream.flush().await.expect("the flush must succeed");
    }

    /// Writes one already-encoded frame.
    pub async fn write_frame(&mut self, frame: &Frame) {
        let bytes = frame.encode().expect("the frame must encode");
        self.stream
            .write_all(&bytes)
            .await
            .expect("the frame write must succeed");
        self.stream.flush().await.expect("the flush must succeed");
    }

    /// Reads one frame, honouring [`FRAME_TIMEOUT`].
    pub async fn read_frame(&mut self) -> Result<Frame, String> {
        loop {
            match Frame::decode_prefix_with_limits(&self.buffer, &self.limits) {
                Ok((frame, consumed)) => {
                    // Pipelined frames stay buffered for the next call.
                    self.buffer.drain(..consumed);
                    return Ok(frame);
                }
                Err(error) if error.is_incomplete() => {}
                Err(error) => return Err(format!("bad frame from the server: {error}")),
            }
            let mut chunk = [0u8; 8192];
            let read = timeout(FRAME_TIMEOUT, self.stream.read(&mut chunk))
                .await
                .map_err(|_| "timed out waiting for a frame".to_owned())?
                .map_err(|error| format!("read failed: {error}"))?;
            if read == 0 {
                return Err("the server closed the connection".to_owned());
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    /// Sends one identity `REQUEST`.
    pub async fn send_request(
        &mut self,
        request_id: u64,
        idem_key: [u8; 32],
        path: &str,
        body: Bytes,
        flags: RequestFlags,
    ) {
        let request = Request {
            request_id,
            idem_key,
            result_id: *blake3::hash(&body).as_bytes(),
            base_id: [0; 32],
            flags,
            encoding: RequestEncoding::Identity,
            method: "POST".to_owned(),
            path: path.to_owned(),
            headers: Headers::new(),
            body,
        };
        self.write_payload(&request).await;
    }

    /// Sends a dcz2 request compressed against `base`.
    ///
    /// Used by the delta tests: the payload is a real dcz2 stream, and
    /// `base_id` is the BLAKE3 the server must resolve from its dictionary.
    pub async fn send_delta_request(
        &mut self,
        request_id: u64,
        idem_key: [u8; 32],
        path: &str,
        body: &[u8],
        base: &[u8],
        flags: RequestFlags,
    ) {
        let payload = r9842_codec::encode_dcz2(body, base, r9842_codec::Level::Default)
            .expect("dcz2 encoding");
        let request = Request {
            request_id,
            idem_key,
            result_id: *blake3::hash(body).as_bytes(),
            base_id: *blake3::hash(base).as_bytes(),
            flags,
            encoding: RequestEncoding::Dcz2,
            method: "POST".to_owned(),
            path: path.to_owned(),
            headers: Headers::new(),
            body: Bytes::from(payload),
        };
        self.write_payload(&request).await;
    }

    /// Sends a `RESUME` asking the server to continue at `from`.
    pub async fn send_resume(
        &mut self,
        request_id: u64,
        idem_key: [u8; 32],
        from: u64,
        flags: ResumeFlags,
    ) {
        let resume = Resume {
            request_id,
            idem_key,
            from,
            event_id: String::new(),
            flags,
        };
        self.write_payload(&resume).await;
    }

    /// Reads the next frame, returning its type and — for a `RESPONSE_HEAD` —
    /// the decoded status and headers.
    ///
    /// `DELTA_MISS` carries no response, so a delta test has to branch on the
    /// frame type rather than assume a head arrives. Returning the decoded
    /// head here avoids a consumed-frame problem: `read_head` would expect a
    /// second frame that never comes.
    pub async fn read_frame_type_and_head(&mut self) -> (FrameType, Option<(u16, Headers)>) {
        let frame = self.read_frame().await.expect("a frame must arrive");
        let frame_type = frame.frame_type;
        let head = if frame_type == FrameType::ResponseHead {
            let head = r9842_wire::ResponseHead::from_frame(&frame).expect("the head must decode");
            Some((head.status, head.headers))
        } else {
            None
        };
        (frame_type, head)
    }

    /// Reads `RESPONSE_HEAD`, returning its status and headers.
    ///
    /// The encoding is deliberately **not** asserted here: a replayed response
    /// declares [`ResponseEncoding::Replay`] while a normal one never does,
    /// and which one is correct depends on the test. The two facts that hold
    /// for every response this server emits — `body_len == -1` and
    /// `flags == NONE` — are asserted, because a regression in either is a
    /// protocol bug in every test at once.
    pub async fn read_head(&mut self) -> (u16, Headers) {
        let (status, headers, _encoding) = self.read_head_with_encoding().await;
        (status, headers)
    }

    /// Reads `RESPONSE_HEAD`, returning its status, headers and encoding.
    ///
    /// Use this when the test is about *which* encoding the head declares —
    /// the replay tests are, since that byte is how a client tells a served
    /// replay from a fresh upstream call.
    pub async fn read_head_with_encoding(
        &mut self,
    ) -> (u16, Headers, r9842_wire::ResponseEncoding) {
        let frame = self.read_frame().await.expect("RESPONSE_HEAD must arrive");
        assert_eq!(frame.frame_type, FrameType::ResponseHead, "expected a head");
        let head = r9842_wire::ResponseHead::from_frame(&frame).expect("the head must decode");
        assert_eq!(head.body_len, -1);
        assert_eq!(head.flags, r9842_wire::ResponseFlags::NONE);
        (head.status, head.headers, head.encoding)
    }

    /// Reads chunks until `RESPONSE_END`, returning every chunk and the total.
    pub async fn read_to_end(&mut self) -> (Vec<Bytes>, u64) {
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
                    return (chunks, end.body_written);
                }
                FrameType::Error => {
                    let error = ErrorFrame::from_frame(&frame).expect("ERROR must decode");
                    panic!(
                        "unexpected ERROR {}: {}",
                        error.code.as_u16(),
                        error.message
                    );
                }
                other => panic!("unexpected {other} before RESPONSE_END"),
            }
        }
    }

    /// Reads one frame and asserts it is an `ERROR` carrying `code`.
    pub async fn expect_error(&mut self, code: u16) -> ErrorFrame {
        let frame = self.read_frame().await.expect("an ERROR frame must arrive");
        assert_eq!(
            frame.frame_type,
            FrameType::Error,
            "expected an ERROR frame"
        );
        let error = ErrorFrame::from_frame(&frame).expect("the ERROR must decode");
        assert_eq!(
            error.code,
            ErrorCode::from_u16(code),
            "unexpected error code {} ({})",
            error.code.as_u16(),
            error.message
        );
        error
    }

    /// Asserts the server closed the connection.
    pub async fn expect_closed(&mut self) {
        let mut buffer = [0u8; 1024];
        match timeout(Duration::from_secs(5), self.stream.read(&mut buffer)).await {
            Ok(Ok(0)) => {}
            Ok(Ok(extra)) => panic!("expected EOF after the final frame, read {extra} bytes"),
            Ok(Err(_)) => {}
            Err(_) => panic!("the server did not close the connection"),
        }
    }
}

/// Asserts a listener can bind `addr` again, proving nothing still listens.
pub async fn assert_port_released(addr: SocketAddr) {
    // tokio sets SO_REUSEADDR, so a successful bind proves the old listener
    // really closed rather than merely lingering in TIME_WAIT.
    TcpListener::bind(addr)
        .await
        .expect("the port must be free after shutdown");
}

/// Waits until at most `allowed` runtime tasks remain alive.
pub async fn assert_no_leaked_tasks(allowed: usize) {
    let handle = tokio::runtime::Handle::current();
    let mut alive = handle.metrics().num_alive_tasks();
    for _ in 0..300 {
        if alive <= allowed {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        alive = handle.metrics().num_alive_tasks();
    }
    panic!("{alive} tasks are still alive (allowed {allowed})");
}

/// Opens a raw TCP connection without TLS, for cap tests.
pub async fn raw_connect(addr: SocketAddr) -> TcpStream {
    TcpStream::connect(addr)
        .await
        .expect("raw connect must work")
}

/// A body that yields `chunks` with `delay` between them.
///
/// Used to keep a response deliberately mid-stream so a test can cancel or
/// disconnect before the response completes.
pub struct SlowBody {
    receiver: tokio::sync::mpsc::Receiver<Bytes>,
}

impl hyper::body::Body for SlowBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        this.receiver
            .poll_recv(cx)
            .map(|item| item.map(|data| Ok(hyper::body::Frame::data(data))))
    }
}

/// Starts a test server whose upstream streams slowly.
///
/// Each response sends `count` pieces of `chunk` with `delay` between them, so
/// callers can reliably observe a response that is still in progress.
pub async fn start_slow_fixture(
    chunk: Bytes,
    count: usize,
    delay: Duration,
    options: ServerOptions,
) -> Fixture {
    let cert = self_signed();
    let upstream = start_slow_upstream(chunk, count, delay).await;
    let server = RelayServer::start(
        "127.0.0.1:0",
        ServerConfig {
            cert_pem: cert.cert_pem.as_bytes().to_vec(),
            key_pem: cert.key_pem.as_bytes().to_vec(),
            upstream_base: format!("http://{}", upstream.addr),
            options,
            dictionary: None,
            stats: std::sync::Arc::new(r9842_server::Stats::null()),
            idem: None,
        },
    )
    .await
    .expect("the test server must start");
    let addr = server.local_addr();
    Fixture {
        cert,
        server,
        addr,
        upstream,
    }
}

/// Starts a plain HTTP upstream that streams slowly.
pub async fn start_slow_upstream(chunk: Bytes, count: usize, delay: Duration) -> UpstreamHandle {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the upstream must bind");
    let addr = listener
        .local_addr()
        .expect("the upstream must have an address");
    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _peer)) = listener.accept().await else {
                return;
            };
            let chunk = chunk.clone();
            tokio::spawn(async move {
                let service = service_fn(move |_request: HttpRequest<Incoming>| {
                    let chunk = chunk.clone();
                    async move {
                        let (sender, receiver) = tokio::sync::mpsc::channel(1);
                        tokio::spawn(async move {
                            for _ in 0..count {
                                if sender.send(chunk.clone()).await.is_err() {
                                    return;
                                }
                                tokio::time::sleep(delay).await;
                            }
                        });
                        Ok::<_, Infallible>(
                            HttpResponse::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/plain")
                                .body(SlowBody { receiver })
                                .expect("the slow response must build"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    UpstreamHandle { addr, task }
}
