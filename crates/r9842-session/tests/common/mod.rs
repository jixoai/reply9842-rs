//! A handwritten fake server for `r9842-session` integration tests.
//!
//! It speaks the real frame format through `r9842-wire` and compresses with
//! `r9842-codec`, but implements only the scripted behaviours the tests need.
//! No server crate is involved.

#![allow(dead_code)]

use std::io::Write;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use r9842_codec::{Level, StreamEncoder};
use r9842_wire::{
    AuthMode, DEFAULT_MAX_FRAME, DEFAULT_MAX_REQUEST_BYTES, DEFAULT_RESUME_TTL_SECS, DecodePayload,
    DeltaMiss, EncodePayload, Frame, FrameType, Headers, Hello, HelloAck, Pong, Request,
    ResponseChunk, ResponseEncoding, ResponseEnd, ResponseFlags, ResponseHead, Resume, ResumeInfo,
    ResumeInfoFlags,
};

/// Everything the fake server observed.
#[derive(Debug, Default)]
pub struct Observed {
    pub hello: Option<Hello>,
    pub requests: Vec<Request>,
    pub resumes: Vec<Resume>,
    pub cancels: Vec<(u64, bool)>,
    pub pings: Vec<u64>,
    pub pongs: Vec<u64>,
}

/// A fake server bound to an ephemeral loopback port.
pub struct FakeServer {
    pub addr: std::net::SocketAddr,
    handle: tokio::task::JoinHandle<Observed>,
}

impl FakeServer {
    /// Spawns a server that runs `script` on the first accepted connection.
    pub async fn start<F, Fut>(script: F) -> Self
    where
        F: FnOnce(Conn) -> Fut + Send + 'static,
        Fut: Future<Output = Observed> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let conn = Conn::new(stream);
            script(conn).await
        });
        Self { addr, handle }
    }

    /// Waits for the server task and returns what it observed.
    pub async fn finish(self) -> Observed {
        self.handle.await.expect("server task")
    }
}

/// One accepted connection, driven by a script.
pub struct Conn {
    stream: TcpStream,
    buf: Vec<u8>,
    pub observed: Observed,
}

/// Error type for script steps.
pub type Step<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

impl Conn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            observed: Observed::default(),
        }
    }

    /// Reads the next frame.
    pub async fn read_frame(&mut self) -> Step<Frame> {
        loop {
            match Frame::decode_prefix_with_limit(&self.buf, DEFAULT_MAX_FRAME) {
                Ok((frame, used)) => {
                    self.buf.drain(..used);
                    return Ok(frame);
                }
                Err(err) if err.is_incomplete() => {}
                Err(err) => return Err(Box::new(err)),
            }
            let mut tmp = [0u8; 16 * 1024];
            let read = self.stream.read(&mut tmp).await?;
            if read == 0 {
                return Err("connection closed".into());
            }
            self.buf.extend_from_slice(&tmp[..read]);
        }
    }

    /// Sends a frame.
    pub async fn write(&mut self, frame: &Frame) -> Step<()> {
        let bytes = frame.encode()?;
        self.stream.write_all(&bytes).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// Sends a frame built from a raw payload (for malformed payload tests).
    pub async fn write_raw_payload(&mut self, frame_type: FrameType, payload: &[u8]) -> Step<()> {
        let frame = Frame::new(frame_type, Bytes::copy_from_slice(payload));
        self.write(&frame).await
    }

    /// Sends raw bytes (for partial-frame and truncation tests).
    pub async fn write_raw(&mut self, bytes: &[u8]) -> Step<()> {
        self.stream.write_all(bytes).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// Reads `HELLO` and replies with `HELLO_ACK`.
    pub async fn accept_hello(
        &mut self,
        advertised: r9842_wire::Feature,
        server_max_frame: u32,
        auth_mode: AuthMode,
    ) -> Step<Hello> {
        let frame = self.read_frame().await?;
        assert_eq!(frame.frame_type, FrameType::Hello);
        let hello = Hello::from_frame(&frame)?;
        let ack = HelloAck {
            protocol_version: r9842_wire::PROTOCOL_VERSION,
            features: advertised,
            max_frame: server_max_frame,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            resume_ttl_secs: DEFAULT_RESUME_TTL_SECS,
            auth_mode,
            server: "fake-server/0.0".to_owned(),
        };
        self.write(&ack.to_frame()?).await?;
        self.observed.hello = Some(hello.clone());
        Ok(hello)
    }

    /// Sends a `HELLO_ACK` with a modified protocol version.
    pub async fn send_hello_ack_version(&mut self, version: u16) -> Step<()> {
        let ack = HelloAck {
            protocol_version: r9842_wire::PROTOCOL_VERSION,
            features: r9842_wire::Feature::NONE,
            max_frame: DEFAULT_MAX_FRAME,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            resume_ttl_secs: DEFAULT_RESUME_TTL_SECS,
            auth_mode: AuthMode::Anonymous,
            server: "fake-server/0.0".to_owned(),
        };
        let mut payload = ack.encode_payload()?.to_vec();
        payload[0..2].copy_from_slice(&version.to_be_bytes());
        self.write_raw_payload(FrameType::HelloAck, &payload).await
    }

    /// Reads `REQUEST`.
    pub async fn read_request(&mut self) -> Step<Request> {
        let frame = self.read_frame().await?;
        assert_eq!(frame.frame_type, FrameType::Request);
        let request = Request::from_frame(&frame)?;
        self.observed.requests.push(request.clone());
        Ok(request)
    }

    /// Reads `RESUME`.
    pub async fn read_resume(&mut self) -> Step<Resume> {
        let frame = self.read_frame().await?;
        assert_eq!(frame.frame_type, FrameType::Resume);
        let resume = Resume::from_frame(&frame)?;
        self.observed.resumes.push(resume.clone());
        Ok(resume)
    }

    /// Sends `RESPONSE_HEAD`.
    pub async fn send_head(
        &mut self,
        request_id: u64,
        status: u16,
        encoding: ResponseEncoding,
        body_len: i64,
        headers: Headers,
    ) -> Step<()> {
        let head = ResponseHead {
            request_id,
            status,
            flags: ResponseFlags::NONE,
            encoding,
            body_len,
            headers,
        };
        self.write(&head.to_frame()?).await
    }

    /// Sends one plaintext `RESPONSE_CHUNK`.
    pub async fn send_chunk(&mut self, request_id: u64, data: &[u8]) -> Step<()> {
        let chunk = ResponseChunk {
            request_id,
            data: Bytes::copy_from_slice(data),
        };
        self.write(&chunk.to_frame()?).await
    }

    /// Sends `RESPONSE_END`.
    pub async fn send_end(&mut self, request_id: u64, body_written: u64) -> Step<()> {
        let end = ResponseEnd {
            request_id,
            body_written,
        };
        self.write(&end.to_frame()?).await
    }

    /// Sends a request-level or connection-level `ERROR`.
    pub async fn send_error(
        &mut self,
        request_id: u64,
        code: r9842_wire::ErrorCode,
        message: &str,
    ) -> Step<()> {
        let error = r9842_wire::ErrorFrame::new(request_id, code, message.to_owned());
        self.write(&error.to_frame()?).await
    }

    /// Sends `DELTA_MISS`.
    pub async fn send_delta_miss(&mut self, request_id: u64) -> Step<()> {
        let miss = DeltaMiss { request_id };
        self.write(&miss.to_frame()?).await
    }

    /// Sends `PING`.
    pub async fn send_ping(&mut self, nonce: u64) -> Step<()> {
        self.write(&r9842_wire::Ping { nonce }.to_frame()?).await
    }

    /// Sends `PONG`.
    pub async fn send_pong(&mut self, nonce: u64) -> Step<()> {
        self.write(&Pong { nonce }.to_frame()?).await
    }

    /// Sends `RESUME_INFO`.
    pub async fn send_resume_info(
        &mut self,
        request_id: u64,
        status: u16,
        compressed: bool,
        written: u64,
        headers: Headers,
    ) -> Step<()> {
        let mut flags = ResumeInfoFlags::NONE;
        if compressed {
            flags.insert(ResumeInfoFlags::COMPRESSED);
        }
        let info = ResumeInfo {
            request_id,
            status,
            flags,
            written,
            headers,
            upstream_error: String::new(),
        };
        self.write(&info.to_frame()?).await
    }

    /// Reads a `CANCEL`.
    pub async fn expect_cancel(&mut self) -> Step<(u64, bool)> {
        let frame = self.read_frame().await?;
        assert_eq!(frame.frame_type, FrameType::Cancel);
        let cancel = r9842_wire::Cancel::from_frame(&frame)?;
        self.observed
            .cancels
            .push((cancel.request_id, cancel.keep_upstream));
        Ok((cancel.request_id, cancel.keep_upstream))
    }

    /// Reads a `PING`, records it, and replies with `PONG`.
    pub async fn expect_ping_and_reply(&mut self) -> Step<u64> {
        let frame = self.read_frame().await?;
        assert_eq!(frame.frame_type, FrameType::Ping);
        let ping = r9842_wire::Ping::from_frame(&frame)?;
        self.observed.pings.push(ping.nonce);
        self.send_pong(ping.nonce).await?;
        Ok(ping.nonce)
    }

    /// Reads a `PONG` written by the client in answer to a server `PING`.
    pub async fn expect_pong(&mut self) -> Step<u64> {
        let frame = self.read_frame().await?;
        assert_eq!(frame.frame_type, FrameType::Pong);
        let pong = Pong::from_frame(&frame)?;
        self.observed.pongs.push(pong.nonce);
        Ok(pong.nonce)
    }

    /// Verifies the connection stays silent for `wait` (no trailing frames).
    pub async fn expect_quiet(&mut self, wait: Duration) -> Step<()> {
        match tokio::time::timeout(wait, self.stream.read(&mut [0u8; 1])).await {
            Ok(Ok(0)) | Err(_) => Ok(()),
            Ok(Ok(_)) => Err("unexpected trailing bytes".into()),
            Ok(Err(err)) => Err(err.into()),
        }
    }
}

/// Compresses `plaintext` as one zstd frame (no dictionary, CRC on).
pub fn zstd_compress(plaintext: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = StreamEncoder::new(&mut out, Level::Fast).expect("encoder");
    encoder.write_all(plaintext).expect("write");
    encoder.finish().expect("finish");
    out
}

/// Splits `bytes` into chunks of at most `size`, preserving every byte.
pub fn split_chunks(bytes: &[u8], size: usize) -> Vec<Vec<u8>> {
    bytes.chunks(size.max(1)).map(<[u8]>::to_vec).collect()
}
