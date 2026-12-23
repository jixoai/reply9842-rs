//! Fake tunnel server used by the integration tests.
//!
//! Hand-written frame I/O over `r9842_wire`; no dependency on the parallel
//! `r9842-session` crate. The server:
//!
//! - completes `HELLO`/`HELLO_ACK` with the feature bits it is told to;
//! - reads `REQUEST` frames and replies with scripted response frames;
//! - records every `REQUEST`/`RESUME`/`CANCEL` it receives so tests can assert
//!   idem keys, resume offsets and cancel flags;
//! - drops the connection mid-response when a scenario says so.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use r9842_transport::tls::TlsAcceptor;
use r9842_wire::{
    Cancel, DecodePayload, DeltaMiss, EncodePayload, Feature, Frame, FrameType, Headers, Hello,
    HelloAck, Pong, Request, ResponseChunk, ResponseEnd, ResponseHead, Resume, ResumeInfo,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// What the fake server saw.
#[derive(Debug, Default, Clone)]
pub struct ServerLog {
    /// Every `HELLO` frame received.
    pub hellos: Vec<Hello>,
    /// Every `REQUEST` frame received.
    pub requests: Vec<Request>,
    /// Decoded dcz2 bodies, paired with each dcz2 request by index.
    pub deltas: Vec<DecodedDelta>,
    /// Decoded plain-zstd bodies, paired with each zstd request by index.
    pub zstds: Vec<DecodedZstd>,
    /// Every `RESUME` frame received.
    pub resumes: Vec<Resume>,
    /// Every `CANCEL` frame received.
    pub cancels: Vec<Cancel>,
    /// Number of connections accepted.
    pub connections: usize,
}

/// One dcz2 request body as the server decoded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedDelta {
    /// Base id that the request named.
    pub base_id: [u8; 32],
    /// Plaintext recovered with that base (or the decoder error text).
    pub plaintext: Result<Vec<u8>, String>,
}

/// One plain-zstd request body as the fake server decoded it.
///
/// The fake server has no dictionary store, so a `encoding=zstd` body is
/// self-contained: `r9842_codec::decompress` needs no base and no negotiated
/// feature. Recording the plaintext here is what lets a test prove that the
/// no-dictionary fallback is a byte-exact, decodable frame rather than merely
/// a smaller blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedZstd {
    /// Plaintext recovered from the frame (or the decoder error text).
    pub plaintext: Result<Vec<u8>, String>,
}

/// One connection's script.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Step {
    /// Read the next `REQUEST` and send this response.
    Respond(Response),
    /// Read the next `REQUEST`, send this head, two chunks, then close the
    /// socket without `RESPONSE_END` (a truncated response).
    DropMidBody(ResponseHead, Vec<Bytes>),
    /// Read the next `REQUEST` and answer `DELTA_MISS`.
    DeltaMiss,
    /// Read the next `RESUME` and answer with `RESUME_INFO` plus the remaining
    /// bytes, then `RESPONSE_END`.
    Resume {
        /// Status reported in `RESUME_INFO`; 0 means "head already known" is
        /// false, so a head is sent before the chunks.
        status: u16,
        /// Whether the client already saw the head (status != 0 path).
        complete_head: Option<ResponseHead>,
        /// Remaining plaintext the server replays.
        chunks: Vec<Bytes>,
    },
    /// Answer the next `RESUME` with `DELTA_MISS`.
    ResumeMiss,
    /// Answer the next `RESUME` with `RESUME_INFO` plus chunks, then hold the
    /// stream open until a `CANCEL` arrives.
    ///
    /// Used to assert which request id the client cancels: `RESUME` names a
    /// new stream (§4.8), so a CANCEL repeating the original `REQUEST` id must
    /// not be what this server considers in-flight.
    ResumeThenHold {
        /// Status reported in `RESUME_INFO`.
        status: u16,
        /// Head to send when `status == 0`.
        complete_head: Option<ResponseHead>,
        /// Plaintext replayed before waiting for the CANCEL.
        chunks: Vec<Bytes>,
    },
    /// Send this head and chunks, then abort the connection (RST) so the
    /// client observes an `Io` error rather than a clean EOF. This is the
    /// production resume trigger: a middlebox or reset peer.
    ResetMidBody(ResponseHead, Vec<Bytes>),
    /// Send the head, then abort (RST) before a single chunk.
    ResetAfterHead(ResponseHead),
    /// Send this head and chunks, then wait for a `CANCEL` (the downstream
    /// disappears while the tunnel is still healthy).
    HoldForCancel(ResponseHead, Vec<Bytes>),
    /// Answer the next `REQUEST` with `response` and keep answering every
    /// following `REQUEST` on this connection with it until the client closes.
    ///
    /// This models a live tunnel server whose connection survives past the
    /// script: a pooled session can then carry a second request, which is what
    /// multi-request integration tests need.
    ServeRepeatedly(Response),
}

/// A complete scripted response.
#[derive(Debug, Clone)]
pub struct Response {
    /// Response head to send.
    pub head: ResponseHead,
    /// Plaintext chunks.
    pub chunks: Vec<Bytes>,
}

impl Response {
    /// A 200 identity response with `chunks` as the body.
    #[must_use]
    pub fn ok(chunks: Vec<Bytes>) -> Self {
        let body_len: i64 = chunks.iter().map(|c| c.len() as i64).sum();
        Self {
            head: ResponseHead {
                request_id: 1,
                status: 200,
                flags: r9842_wire::ResponseFlags::NONE,
                encoding: r9842_wire::ResponseEncoding::Identity,
                body_len,
                headers: Headers::new(),
            },
            chunks,
        }
    }

    /// A 200 response whose chunks form one zstd stream.
    ///
    /// Only the integration suite uses it; e2e/resume compile `common` too.
    #[allow(dead_code)]
    ///
    /// `body_len` is the *plaintext* length, which is what the session's
    /// reader validates against; the chunks carry the compressed stream.
    #[must_use]
    pub fn zstd(plaintext: &[u8]) -> Self {
        let compressed = r9842_codec::compress(plaintext, r9842_codec::Level::Fast)
            .expect("test zstd compression");
        let split = compressed.len() / 2;
        let chunks = vec![
            Bytes::from(compressed[..split].to_vec()),
            Bytes::from(compressed[split..].to_vec()),
        ];
        Self {
            head: ResponseHead {
                request_id: 1,
                status: 200,
                flags: r9842_wire::ResponseFlags::NONE,
                encoding: r9842_wire::ResponseEncoding::Zstd,
                body_len: plaintext.len() as i64,
                headers: Headers::new(),
            },
            chunks,
        }
    }

    /// Same response with explicit headers.
    #[allow(dead_code)]
    #[must_use]
    pub fn with_headers(mut self, headers: Headers) -> Self {
        self.head.headers = headers;
        self
    }
}

/// A running fake server.
pub struct FakeServer {
    /// Bound address.
    pub addr: SocketAddr,
    /// Shared observation log.
    pub log: Arc<Mutex<ServerLog>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

impl FakeServer {
    /// Binds a loopback port and serves each accepted connection with
    /// `connection_script(connection_index)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the listener cannot bind.
    pub async fn start<F>(script: F) -> std::io::Result<Self>
    where
        F: Fn(usize) -> Vec<Step> + Send + Sync + 'static,
    {
        Self::start_with_features(Feature::RESUME, script).await
    }

    /// Binds a loopback port and serves each connection with
    /// `connection_script(connection_index)`, advertising `features`.
    ///
    /// # Errors
    ///
    /// Returns an error when the listener cannot bind.
    pub async fn start_with_features<F>(features: Feature, script: F) -> std::io::Result<Self>
    where
        F: Fn(usize) -> Vec<Step> + Send + Sync + 'static,
    {
        let acceptor = test_acceptor()?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let log = Arc::new(Mutex::new(ServerLog::default()));
        let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let log_for_task = Arc::clone(&log);
        let script = Arc::new(script);
        let join = tokio::spawn(async move {
            let mut connection_index = 0usize;
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else { continue };
                        let steps = script(connection_index);
                        connection_index += 1;
                        let log = Arc::clone(&log_for_task);
                        let acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                let _ = serve_connection(stream, steps, log, features).await;
                            }
                        });
                    }
                }
            }
        });
        Ok(Self {
            addr,
            log,
            shutdown,
            join: Some(join),
        })
    }

    /// Stops the listener and joins the accept task.
    pub async fn stop(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }

    /// Snapshot of the observation log.
    pub fn snapshot(&self) -> ServerLog {
        self.log.lock().map(|log| log.clone()).unwrap_or_default()
    }
}

fn test_acceptor() -> std::io::Result<TlsAcceptor> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let cert_pem = cert.cert.pem();
    let key_pem = cert.key_pair.serialize_pem();
    TlsAcceptor::from_pem(cert_pem.as_bytes(), key_pem.as_bytes())
        .map_err(|error| std::io::Error::other(error.to_string()))
}

async fn serve_connection(
    mut stream: r9842_transport::tls::ServerTlsStream,
    steps: Vec<Step>,
    log: Arc<Mutex<ServerLog>>,
    features: Feature,
) -> std::io::Result<()> {
    {
        let mut guard = log
            .lock()
            .map_err(|_| std::io::Error::other("log poisoned"))?;
        guard.connections += 1;
    }
    let mut buffer = BytesMut::new();
    let hello = read_frame(&mut stream, &mut buffer).await?;
    if hello.frame_type != FrameType::Hello {
        return Err(std::io::Error::other("expected HELLO"));
    }
    let hello =
        Hello::from_frame(&hello).map_err(|error| std::io::Error::other(error.to_string()))?;
    {
        let mut guard = log
            .lock()
            .map_err(|_| std::io::Error::other("log poisoned"))?;
        guard.hellos.push(hello.clone());
    }
    let ack = HelloAck {
        protocol_version: r9842_wire::PROTOCOL_VERSION,
        features,
        max_frame: r9842_wire::DEFAULT_MAX_FRAME,
        max_request_bytes: r9842_wire::DEFAULT_MAX_REQUEST_BYTES,
        resume_ttl_secs: 600,
        auth_mode: r9842_wire::AuthMode::Anonymous,
        server: "fake-tunnel/1".to_owned(),
    };
    write_frame(
        &mut stream,
        &ack.to_frame()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
    )
    .await?;
    for step in steps {
        match step {
            Step::Respond(response) => {
                let request = read_request(&mut stream, &mut buffer, &log).await?;
                send_response(&mut stream, response, request.request_id).await?;
            }
            Step::DeltaMiss => {
                let request = read_request(&mut stream, &mut buffer, &log).await?;
                write_frame(
                    &mut stream,
                    &DeltaMiss {
                        request_id: request.request_id,
                    }
                    .to_frame()
                    .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
            }
            Step::DropMidBody(mut head, chunks) => {
                let request = read_request(&mut stream, &mut buffer, &log).await?;
                head.request_id = request.request_id;
                write_frame(
                    &mut stream,
                    &head
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
                for chunk in chunks {
                    write_frame(
                        &mut stream,
                        &ResponseChunk {
                            request_id: request.request_id,
                            data: chunk,
                        }
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                // Intentionally no RESPONSE_END: the connection dies here.
                stream.shutdown().await?;
                return Ok(());
            }
            Step::Resume {
                status,
                complete_head,
                chunks,
            } => {
                let resume = read_resume(&mut stream, &mut buffer, &log).await?;
                let info = ResumeInfo {
                    request_id: resume.request_id,
                    status,
                    flags: r9842_wire::ResumeInfoFlags::NONE,
                    written: resume.from,
                    headers: complete_head
                        .as_ref()
                        .map(|head| head.headers.clone())
                        .unwrap_or_default(),
                    upstream_error: String::new(),
                };
                write_frame(
                    &mut stream,
                    &info
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
                if status == 0 {
                    if let Some(mut head) = complete_head {
                        head.request_id = resume.request_id;
                        write_frame(
                            &mut stream,
                            &head
                                .to_frame()
                                .map_err(|error| std::io::Error::other(error.to_string()))?,
                        )
                        .await?;
                    }
                }
                let sent_chunks = chunks.clone();
                let replayed: u64 = sent_chunks
                    .iter()
                    .map(|chunk| chunk.len() as u64)
                    .sum::<u64>();
                for chunk in chunks {
                    write_frame(
                        &mut stream,
                        &ResponseChunk {
                            request_id: resume.request_id,
                            data: chunk,
                        }
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                // `body_written` is the total plaintext for the logical
                // response: the retained prefix plus everything replayed now.
                write_frame(
                    &mut stream,
                    &ResponseEnd {
                        request_id: resume.request_id,
                        body_written: resume.from.saturating_add(replayed),
                    }
                    .to_frame()
                    .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
            }
            Step::ResumeMiss => {
                let resume = read_resume(&mut stream, &mut buffer, &log).await?;
                write_frame(
                    &mut stream,
                    &DeltaMiss {
                        request_id: resume.request_id,
                    }
                    .to_frame()
                    .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
            }
            Step::ResumeThenHold {
                status,
                complete_head,
                chunks,
            } => {
                let resume = read_resume(&mut stream, &mut buffer, &log).await?;
                let info = ResumeInfo {
                    request_id: resume.request_id,
                    status,
                    flags: r9842_wire::ResumeInfoFlags::NONE,
                    written: resume.from,
                    headers: complete_head
                        .as_ref()
                        .map(|head| head.headers.clone())
                        .unwrap_or_default(),
                    upstream_error: String::new(),
                };
                write_frame(
                    &mut stream,
                    &info
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
                if status == 0
                    && let Some(mut head) = complete_head
                {
                    head.request_id = resume.request_id;
                    write_frame(
                        &mut stream,
                        &head
                            .to_frame()
                            .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                for chunk in chunks {
                    write_frame(
                        &mut stream,
                        &ResponseChunk {
                            request_id: resume.request_id,
                            data: chunk,
                        }
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                // Deliberately no `RESPONSE_END`: the client is expected to
                // abandon this stream through a downstream disconnect.
                wait_for_cancel(&mut stream, &mut buffer, &log).await?;
                return Ok(());
            }
            Step::ResetAfterHead(mut head) => {
                let request = read_request(&mut stream, &mut buffer, &log).await?;
                head.request_id = request.request_id;
                write_frame(
                    &mut stream,
                    &head
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
                reset_abortively(&stream)?;
                return Ok(());
            }
            Step::ResetMidBody(mut head, chunks) => {
                let request = read_request(&mut stream, &mut buffer, &log).await?;
                head.request_id = request.request_id;
                write_frame(
                    &mut stream,
                    &head
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
                for chunk in chunks {
                    write_frame(
                        &mut stream,
                        &ResponseChunk {
                            request_id: request.request_id,
                            data: chunk,
                        }
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                // Abortive close: SO_LINGER(0) on the raw socket turns the
                // close into a RST, which the client sees as an I/O error.
                reset_abortively(&stream)?;
                return Ok(());
            }
            Step::HoldForCancel(mut head, chunks) => {
                let request = read_request(&mut stream, &mut buffer, &log).await?;
                head.request_id = request.request_id;
                write_frame(
                    &mut stream,
                    &head
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
                for chunk in chunks {
                    write_frame(
                        &mut stream,
                        &ResponseChunk {
                            request_id: request.request_id,
                            data: chunk,
                        }
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                wait_for_cancel(&mut stream, &mut buffer, &log).await?;
                return Ok(());
            }
            Step::ServeRepeatedly(response) => {
                loop {
                    let request = match read_request(&mut stream, &mut buffer, &log).await {
                        Ok(request) => request,
                        // The client closed the pooled session: nothing left
                        // to serve.
                        Err(_) => return Ok(()),
                    };
                    send_response(&mut stream, response.clone(), request.request_id).await?;
                }
            }
        }
    }
    // Keep the connection alive briefly so the client's pooled session is not
    // closed underneath it; the client closes first in tests.
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut [0u8; 64])).await;
    Ok(())
}

async fn send_response<S>(
    stream: &mut S,
    mut response: Response,
    request_id: u64,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    response.head.request_id = request_id;
    write_frame(
        stream,
        &response
            .head
            .to_frame()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
    )
    .await?;
    for chunk in response.chunks {
        write_frame(
            stream,
            &ResponseChunk {
                request_id,
                data: chunk,
            }
            .to_frame()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await?;
    }
    write_frame(
        stream,
        &ResponseEnd {
            request_id,
            body_written: response.head.body_len.max(0) as u64,
        }
        .to_frame()
        .map_err(|error| std::io::Error::other(error.to_string()))?,
    )
    .await?;
    Ok(())
}

/// The plaintext a recorded request carried, whatever its wire encoding.
///
/// The fake server's base store is content-addressed by plaintext (`base_id`
/// is BLAKE3 of the decoded body, `docs/wire-v3.md` §4.3), so a request that
/// arrives as a plain zstd frame must be inflated before it can serve as a
/// base for a later dcz2 request.
fn request_plaintext(request: &Request) -> Option<Vec<u8>> {
    match request.encoding {
        r9842_wire::RequestEncoding::Identity => Some(request.body.to_vec()),
        r9842_wire::RequestEncoding::Zstd => r9842_codec::decompress(&request.body).ok(),
        // A dcz2 body needs a base of its own; the fake server never recurses
        // into one to answer a later lookup.
        _ => None,
    }
}

async fn read_request<S>(
    stream: &mut S,
    buffer: &mut BytesMut,
    log: &Arc<Mutex<ServerLog>>,
) -> std::io::Result<Request>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = read_frame(stream, buffer).await?;
    if frame.frame_type != FrameType::Request {
        return Err(std::io::Error::other(format!(
            "expected REQUEST, got {}",
            frame.frame_type
        )));
    }
    let request =
        Request::from_frame(&frame).map_err(|error| std::io::Error::other(error.to_string()))?;
    {
        let mut guard = log
            .lock()
            .map_err(|_| std::io::Error::other("log poisoned"))?;
        guard.requests.push(request.clone());
    }
    if request.encoding == r9842_wire::RequestEncoding::Dcz2 {
        // A dcz2 body is decoded through the base the request names. The
        // server keeps the bases it has seen as *decoded request plaintext*,
        // so a second request against the first body must decode — and so a
        // base that itself arrived as a zstd frame must still be recoverable.
        // Hashing `candidate.body` directly would only work while every
        // earlier request was identity.
        let base = {
            let guard = log
                .lock()
                .map_err(|_| std::io::Error::other("log poisoned"))?;
            guard
                .requests
                .iter()
                .rev()
                .skip(1)
                .filter_map(request_plaintext)
                .find(|plaintext| blake3_id(plaintext) == request.base_id)
        };
        let decoded = match base {
            Some(base) => {
                r9842_codec::decode_dcz2(&request.body, &base).map_err(|error| error.to_string())
            }
            None => Err("unknown base".to_owned()),
        };
        if let Ok(mut guard) = log.lock() {
            guard.deltas.push(DecodedDelta {
                base_id: request.base_id,
                plaintext: decoded,
            });
        }
    }
    if request.encoding == r9842_wire::RequestEncoding::Zstd {
        // A plain-zstd body needs no base and no negotiated feature: the
        // server decodes it with the same codec entry the production server
        // uses. Recording the plaintext proves the frame is complete and
        // CRC-valid, not just shorter.
        let decoded = r9842_codec::decompress(&request.body).map_err(|error| error.to_string());
        if let Ok(mut guard) = log.lock() {
            guard.zstds.push(DecodedZstd { plaintext: decoded });
        }
    }
    Ok(request)
}

/// Closes the underlying socket with `SO_LINGER(0)` so the peer sees a RST.
///
/// `TcpStream::set_linger` is marked deprecated because a non-zero linger can
/// block on drop; a *zero* linger is the opposite (abortive close) and returns
/// immediately, so it is exactly what this harness needs.
#[allow(deprecated)]
fn reset_abortively(stream: &r9842_transport::tls::ServerTlsStream) -> std::io::Result<()> {
    let (tcp, _tls) = stream.get_ref();
    tcp.set_linger(Some(std::time::Duration::ZERO))
}

/// BLAKE3 id of a body, matching `BaseId::hash`.
fn blake3_id(body: &[u8]) -> [u8; 32] {
    *blake3::hash(body).as_bytes()
}

/// Reads frames until a `CANCEL` arrives, recording it. Other frames are
/// answered so the client's session stays alive.
async fn wait_for_cancel<S>(
    stream: &mut S,
    buffer: &mut BytesMut,
    log: &Arc<Mutex<ServerLog>>,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "no CANCEL arrived",
            ));
        }
        let next = tokio::time::timeout(remaining, read_frame(stream, buffer)).await;
        let Ok(frame) = next else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "no CANCEL arrived",
            ));
        };
        let frame = frame?;
        match frame.frame_type {
            FrameType::Cancel => {
                let cancel = Cancel::from_frame(&frame)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                if let Ok(mut guard) = log.lock() {
                    guard.cancels.push(cancel);
                }
                return Ok(());
            }
            FrameType::Ping => {
                let ping = r9842_wire::Ping::from_frame(&frame)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                let pong = Pong { nonce: ping.nonce };
                write_frame(
                    stream,
                    &pong
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
            }
            _ => {}
        }
    }
}

async fn read_resume<S>(
    stream: &mut S,
    buffer: &mut BytesMut,
    log: &Arc<Mutex<ServerLog>>,
) -> std::io::Result<Resume>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let frame = read_frame(stream, buffer).await?;
        match frame.frame_type {
            FrameType::Resume => {
                let resume = Resume::from_frame(&frame)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                {
                    let mut guard = log
                        .lock()
                        .map_err(|_| std::io::Error::other("log poisoned"))?;
                    guard.resumes.push(resume.clone());
                }
                return Ok(resume);
            }
            FrameType::Cancel => {
                let cancel = Cancel::from_frame(&frame)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                if let Ok(mut guard) = log.lock() {
                    guard.cancels.push(cancel);
                }
            }
            FrameType::Ping => {
                let ping = r9842_wire::Ping::from_frame(&frame)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                let pong = Pong { nonce: ping.nonce };
                write_frame(
                    stream,
                    &pong
                        .to_frame()
                        .map_err(|error| std::io::Error::other(error.to_string()))?,
                )
                .await?;
            }
            other => {
                return Err(std::io::Error::other(format!(
                    "expected RESUME, got {other}"
                )));
            }
        }
    }
}

async fn read_frame<S>(stream: &mut S, buffer: &mut BytesMut) -> std::io::Result<Frame>
where
    S: AsyncRead + Unpin,
{
    loop {
        match Frame::decode_prefix(buffer) {
            Ok((frame, consumed)) => {
                let _ = buffer.split_to(consumed);
                return Ok(frame);
            }
            Err(error) if error.is_incomplete() => {
                let mut chunk = [0u8; 16 * 1024];
                let read = stream.read(&mut chunk).await?;
                if read == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "client closed the tunnel",
                    ));
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            Err(error) => {
                return Err(std::io::Error::other(error.to_string()));
            }
        }
    }
}

async fn write_frame<S>(stream: &mut S, frame: &Frame) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let encoded = frame
        .encode()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    stream.write_all(&encoded).await?;
    stream.flush().await
}

/// A raw HTTP/1.1 exchange over a fresh loopback connection.
///
/// Used instead of `hyper::client` because the tests need to send
/// absolute-form targets and deliberately duplicated header lines, which a
/// conforming client refuses to produce. The reader understands `Content-Length`
/// and chunked framing and stops as soon as the message is complete, so a
/// keep-alive connection cannot hang the test.
pub async fn raw_http(addr: SocketAddr, request: &str) -> std::io::Result<RawResponse> {
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut buffer = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(parsed) = try_parse(&buffer) {
            return Ok(parsed);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut chunk = [0u8; 16 * 1024];
        match tokio::time::timeout(remaining, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(read)) => buffer.extend_from_slice(&chunk[..read]),
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        }
    }
    Ok(parse_raw(&buffer))
}

/// Parsed raw HTTP response.
#[derive(Debug, Clone, Default)]
pub struct RawResponse {
    /// Status code.
    pub status: u16,
    /// Header lines lower-cased by name, in order.
    pub headers: Vec<(String, String)>,
    /// Decoded body (chunked framing removed).
    pub body: Vec<u8>,
    /// Raw bytes, for debugging.
    pub raw: Vec<u8>,
}

/// Attempts to parse a complete HTTP/1.1 response; `None` means "read more".
fn try_parse(bytes: &[u8]) -> Option<RawResponse> {
    let split = bytes.windows(4).position(|w| w == b"\r\n\r\n")?;
    let parsed = parse_head(&bytes[..split], bytes[split + 4..].to_vec(), bytes);
    let framing = parsed
        .header("transfer-encoding")
        .map(|value| value.eq_ignore_ascii_case("chunked"))
        .unwrap_or(false);
    if framing {
        // Only a `0\r\n` terminator completes the message; an aborted body is
        // reported by EOF, which `raw_http` turns into `parse_raw`.
        let (body, complete) = decode_chunked(&parsed.body);
        if !complete {
            return None;
        }
        let mut out = parsed;
        out.body = body;
        Some(out)
    } else if let Some(length) = parsed
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        if parsed.body.len() >= length {
            let mut out = parsed;
            out.body.truncate(length);
            return Some(out);
        }
        None
    } else {
        // No framing header: the body can only be delimited by EOF, which is
        // exactly what tests with `Connection: close` want.
        None
    }
}

/// Decodes chunked framing. Returns the decoded prefix and whether the
/// terminator chunk was seen; a truncated stream still returns every complete
/// chunk, which is what a downstream client observes before the abort.
fn decode_chunked(mut input: &[u8]) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    loop {
        let Some(newline) = input.windows(2).position(|w| w == b"\r\n") else {
            return (out, false);
        };
        let line = String::from_utf8_lossy(&input[..newline]);
        let size_text = line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            return (out, false);
        };
        input = &input[newline + 2..];
        if size == 0 {
            return (out, true);
        }
        if input.len() < size + 2 {
            return (out, false);
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
}

fn parse_raw(bytes: &[u8]) -> RawResponse {
    let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
        return RawResponse {
            raw: bytes.to_vec(),
            ..RawResponse::default()
        };
    };
    let parsed = parse_head(&bytes[..split], bytes[split + 4..].to_vec(), bytes);
    let framing = parsed
        .header("transfer-encoding")
        .map(|value| value.eq_ignore_ascii_case("chunked"))
        .unwrap_or(false);
    if framing {
        let (body, _complete) = decode_chunked(&parsed.body);
        RawResponse { body, ..parsed }
    } else {
        parsed
    }
}

fn parse_head(head: &[u8], body: Vec<u8>, raw: &[u8]) -> RawResponse {
    let mut out = RawResponse {
        body,
        raw: raw.to_vec(),
        ..RawResponse::default()
    };
    let mut lines = head.split(|&b| b == b'\r' || b == b'\n');
    if let Some(line) = lines.next() {
        let mut parts = line.split(|&b| b == b' ');
        let _ = parts.next();
        if let Some(code) = parts.next() {
            out.status = code
                .iter()
                .fold(0u16, |acc, &b| acc * 10 + u16::from(b - b'0'));
        }
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let name = String::from_utf8_lossy(&line[..colon]).to_ascii_lowercase();
            let value = String::from_utf8_lossy(&line[colon + 1..])
                .trim()
                .to_owned();
            out.headers.push((name, value));
        }
    }
    out
}

impl RawResponse {
    /// First value of `name`.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// All values of `name`.
    #[allow(dead_code)]
    #[must_use]
    pub fn header_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

/// Asserts that `addr` no longer accepts connections.
pub async fn assert_port_closed(addr: SocketAddr) {
    let result =
        tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect(addr)).await;
    let refused = matches!(result, Ok(Err(_)));
    assert!(refused, "port {addr} is still accepting connections");
}
