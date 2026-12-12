//! Integration tests for the `r9842` binary.
//!
//! Everything runs the real compiled binary as a child process:
//!
//! - `-version` and `-h` must succeed and print the documented text;
//! - bad flags exit non-zero with a readable message and never hang;
//! - an unreachable tunnel fails the startup probe with a non-zero exit;
//! - the end-to-end test starts a TLS fake tunnel, sends one local HTTP
//!   request, checks the JSONL event log, sends `SIGTERM` and asserts the
//!   process exits within 3 s and releases the listener port.
//!
//! Every spawned child is owned by [`e2e::ChildGuard`], which kills and reaps
//! it on drop, so a failing assertion cannot leave a daemon behind.

use std::process::Command;

use r9842_cli::args::{DEFAULT_SERVER, DEFAULT_SERVER_NAME};

/// Path of the binary built by this crate's test profile.
fn binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_r9842"))
}

/// Runs the binary to completion and returns its output.
fn output(args: &[&str]) -> std::process::Output {
    Command::new(binary())
        .args(args)
        .output()
        .expect("the r9842 binary runs")
}

#[test]
fn version_prints_the_crate_version_and_exits_zero() {
    let out = output(&["-version"]);
    assert!(out.status.success(), "status: {:?}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "version {} missing from {stdout:?}",
        env!("CARGO_PKG_VERSION")
    );
    assert!(stdout.contains("r9842"), "binary name missing: {stdout:?}");
    assert!(out.stderr.is_empty(), "stderr: {:?}", out.stderr);
}

#[test]
fn help_prints_usage_and_exits_zero() {
    for flag in ["-h", "--help"] {
        let out = output(&[flag]);
        assert!(out.status.success(), "{flag} status: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage:"), "{flag} stdout: {stdout:?}");
        for expected in ["-server", "-listen", "-transport", "-history-mb", "-log"] {
            assert!(
                stdout.contains(expected),
                "{flag} usage should document {expected}"
            );
        }
        // The documented defaults are the parser's constants, not a second
        // copy: this is the regression that lets `--rs` run bare.
        assert!(
            stdout.contains(&format!("(default {DEFAULT_SERVER})")),
            "{flag} should document the -server default: {stdout:?}"
        );
        assert!(
            stdout.contains(DEFAULT_SERVER_NAME),
            "{flag} should document the default SNI: {stdout:?}"
        );
        assert!(
            stdout.contains("With no flags"),
            "{flag} should document the bare invocation: {stdout:?}"
        );
        assert!(
            stdout.contains("127.0.0.1:18899"),
            "{flag} should document the default listener: {stdout:?}"
        );
    }
}

#[test]
fn empty_server_is_a_readable_usage_error() {
    let out = output(&["-server", ""]);
    assert!(!out.status.success(), "must not exit 0");
    assert_eq!(out.status.code(), Some(2), "usage errors use exit code 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid value `` for -server"),
        "stderr: {stderr:?}"
    );
    assert!(stderr.contains("expected host:port"), "stderr: {stderr:?}");
    assert!(
        stderr.contains("r9842 -h"),
        "stderr should point at -h: {stderr:?}"
    );
}

#[test]
fn invalid_transport_is_a_readable_usage_error() {
    let out = output(&["-server", "127.0.0.1:28443", "-transport", "udp"]);
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid value `udp` for -transport"),
        "stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("expected auto, tcp or quic"),
        "stderr: {stderr:?}"
    );
}

#[test]
fn invalid_local_addr_is_a_readable_runtime_error() {
    // Not a usage error: the flag's syntax is fine, the *address* is not, and
    // the client only learns that when it normalizes the configuration. Exit
    // code 1 (runtime), not 2, because the CLI does not own the address
    // parser — a second one here would drift from the kernel's.
    let out = output(&[
        "-server",
        "127.0.0.1:28443",
        "-local-addr",
        "no-such-interface-ip",
        "-listen",
        "127.0.0.1:0",
    ]);
    assert!(!out.status.success(), "a bad -local-addr must not exit 0");
    assert_eq!(out.status.code(), Some(1), "runtime errors use exit code 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no-such-interface-ip"),
        "the message must name the bad value: {stderr:?}"
    );
    assert!(
        stderr.contains("192.168.1.106"),
        "the message must show a valid spelling: {stderr:?}"
    );
    assert!(
        stderr.contains("local_addr"),
        "the message must name the field: {stderr:?}"
    );
    // Validation runs before the startup probe and the tunnel target here is
    // unreachable, so a handshake error would mean the address was accepted.
    assert!(
        !stderr.contains("tunnel handshake"),
        "the config error must fire before the startup probe: {stderr:?}"
    );
}

#[test]
fn help_documents_local_addr() {
    let out = output(&["-h"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("-local-addr"),
        "usage should document -local-addr: {stdout:?}"
    );
}

#[test]
fn invalid_delta_value_is_a_readable_usage_error() {
    let out = output(&["-server", "127.0.0.1:28443", "-delta", "maybe"]);
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid value `maybe` for -delta"),
        "stderr: {stderr:?}"
    );
    assert!(stderr.contains("off or on"), "stderr: {stderr:?}");
}

#[test]
fn auto_is_rejected_with_the_migration_hint() {
    for flag in ["-delta", "-resume", "-downlink", "-replay"] {
        let out = output(&["-server", "127.0.0.1:28443", flag, "auto"]);
        assert!(!out.status.success(), "{flag} auto must not exit 0");
        assert_eq!(out.status.code(), Some(2), "{flag} auto is a usage error");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("auto 已移除"),
            "{flag}: stderr must say auto was removed: {stderr:?}"
        );
        assert!(stderr.contains("on/off"), "{flag}: stderr: {stderr:?}");
    }

    let out = output(&["-server", "127.0.0.1:28443", "-downlink", "auto"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("下行默认 off"), "stderr: {stderr:?}");
    assert!(stderr.contains("重放默认 on"), "stderr: {stderr:?}");
}

#[test]
fn no_replay_conflicts_with_replay_on() {
    let out = output(&["-server", "127.0.0.1:28443", "-replay", "on", "-no-replay"]);
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("conflict"), "stderr: {stderr:?}");
}

#[test]
fn unreachable_tunnel_fails_the_startup_probe() {
    // Reserve a port and release it again so the dial is refused immediately.
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);
    let server = format!("127.0.0.1:{port}");
    let out = output(&[
        "-listen",
        "127.0.0.1:0",
        "-server",
        &server,
        "-transport",
        "tcp",
        "-insecure",
    ]);
    assert!(!out.status.success(), "handshake failure must not exit 0");
    assert_eq!(out.status.code(), Some(1), "runtime errors use exit code 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("tunnel handshake") && stderr.contains(&server),
        "stderr: {stderr:?}"
    );
}

/// Process-lifecycle helpers that only make sense on Unix.
#[cfg(unix)]
mod e2e {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use bytes::{Bytes, BytesMut};
    use r9842_cli::READY_PREFIX;
    use r9842_transport::tls::TlsAcceptor;
    use r9842_wire::{
        AuthMode, DecodePayload, EncodePayload, Feature, Frame, FrameType, Headers, Hello,
        HelloAck, Ping, Pong, Request, ResponseChunk, ResponseEncoding, ResponseEnd, ResponseFlags,
        ResponseHead,
    };
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    /// Longest the child may take to exit after `SIGTERM`.
    const EXIT_BUDGET: Duration = Duration::from_secs(3);

    fn binary() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_BIN_EXE_r9842"))
    }

    /// A child that is always killed and reaped, even when a test panics.
    struct ChildGuard {
        child: Child,
        status: Option<ExitStatus>,
    }

    impl ChildGuard {
        fn spawn(command: &mut Command) -> Self {
            let child = command.spawn().expect("the r9842 binary starts");
            Self {
                child,
                status: None,
            }
        }

        fn id(&self) -> u32 {
            self.child.id()
        }

        /// Polls `try_wait` until the child exits or `budget` runs out.
        fn wait_within(&mut self, budget: Duration) -> Option<ExitStatus> {
            if self.status.is_some() {
                return self.status;
            }
            let deadline = Instant::now() + budget;
            loop {
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        self.status = Some(status);
                        return Some(status);
                    }
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ok(None) => return None,
                    Err(_) => return None,
                }
            }
        }

        /// Sends `SIGTERM` (the test-side equivalent of Ctrl-C).
        fn terminate(&self) {
            let status = Command::new("kill")
                .args(["-TERM", &self.id().to_string()])
                .status()
                .expect("kill runs");
            assert!(status.success(), "kill -TERM failed: {status:?}");
        }

        /// Forcibly kills a child that did not exit on its own.
        fn kill_now(&mut self) {
            if self.status.is_some() {
                return;
            }
            let _ = Command::new("kill")
                .args(["-KILL", &self.id().to_string()])
                .status();
            if let Ok(status) = self.child.wait() {
                self.status = Some(status);
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.status.is_none() {
                self.kill_now();
            }
        }
    }

    /// One fake TLS tunnel server: completes `HELLO`, answers every `REQUEST`
    /// with a fixed identity response and counts the requests it served.
    ///
    /// With `hold` the response is never terminated: the first chunk is sent
    /// and the connection then stays silent, which is what the drain test
    /// needs (an in-flight response at `SIGTERM`).
    struct FakeTunnel {
        addr: SocketAddr,
        requests: Arc<AtomicU64>,
        shutdown: tokio::sync::watch::Sender<bool>,
        join: Option<JoinHandle<()>>,
    }

    impl FakeTunnel {
        async fn start() -> std::io::Result<Self> {
            Self::start_with(false).await
        }

        async fn start_with(hold: bool) -> std::io::Result<Self> {
            let acceptor = acceptor()?;
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let addr = listener.local_addr()?;
            let requests = Arc::new(AtomicU64::new(0));
            let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
            let counter = Arc::clone(&requests);
            let join = tokio::spawn(async move {
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        accepted = listener.accept() => {
                            let Ok((stream, _peer)) = accepted else { continue };
                            let acceptor = acceptor.clone();
                            let counter = Arc::clone(&counter);
                            connections.spawn(async move {
                                if let Ok(tls) = acceptor.accept(stream).await {
                                    let _ = serve_connection(tls, counter, hold).await;
                                }
                            });
                        }
                    }
                }
                connections.abort_all();
                while connections.join_next().await.is_some() {}
            });
            Ok(Self {
                addr,
                requests,
                shutdown,
                join: Some(join),
            })
        }

        fn request_count(&self) -> u64 {
            self.requests.load(Ordering::Relaxed)
        }

        async fn stop(mut self) {
            let _ = self.shutdown.send(true);
            if let Some(join) = self.join.take() {
                let _ = join.await;
            }
        }
    }

    fn acceptor() -> std::io::Result<TlsAcceptor> {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let cert_pem = cert.cert.pem();
        let key_pem = cert.key_pair.serialize_pem();
        TlsAcceptor::from_pem(cert_pem.as_bytes(), key_pem.as_bytes())
            .map_err(|error| std::io::Error::other(error.to_string()))
    }

    async fn serve_connection(
        mut stream: r9842_transport::tls::ServerTlsStream,
        requests: Arc<AtomicU64>,
        hold: bool,
    ) -> std::io::Result<()> {
        let mut buffer = BytesMut::new();
        let frame = read_frame(&mut stream, &mut buffer).await?;
        if frame.frame_type != FrameType::Hello {
            return Err(std::io::Error::other("expected HELLO"));
        }
        let _hello =
            Hello::from_frame(&frame).map_err(|error| std::io::Error::other(error.to_string()))?;
        let ack = HelloAck {
            protocol_version: r9842_wire::PROTOCOL_VERSION,
            features: Feature::RESUME,
            max_frame: r9842_wire::DEFAULT_MAX_FRAME,
            max_request_bytes: r9842_wire::DEFAULT_MAX_REQUEST_BYTES,
            resume_ttl_secs: 600,
            auth_mode: AuthMode::Anonymous,
            server: "cli-fake/1".to_owned(),
        };
        write_frame(
            &mut stream,
            &ack.to_frame()
                .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await?;

        loop {
            // A probe connection sends no request; EOF ends it quietly.
            let frame = match read_frame(&mut stream, &mut buffer).await {
                Ok(frame) => frame,
                Err(_) => return Ok(()),
            };
            match frame.frame_type {
                FrameType::Request => {
                    let request = Request::from_frame(&frame)
                        .map_err(|error| std::io::Error::other(error.to_string()))?;
                    requests.fetch_add(1, Ordering::Relaxed);
                    if hold {
                        send_head_and_hold(&mut stream, request.request_id).await?;
                    } else {
                        send_hello(&mut stream, request.request_id).await?;
                    }
                }
                FrameType::Ping => {
                    let ping = Ping::from_frame(&frame)
                        .map_err(|error| std::io::Error::other(error.to_string()))?;
                    write_frame(
                        &mut stream,
                        &Pong { nonce: ping.nonce }
                            .to_frame()
                            .map_err(|error| std::io::Error::other(error.to_string()))?,
                    )
                    .await?;
                }
                // CANCEL and any later control frames need no answer.
                _ => {}
            }
        }
    }

    /// Sends a head and one chunk, then stays silent with the body open.
    ///
    /// The local HTTP client has seen a `200` and one chunk, and the request is
    /// still in flight when the process receives its signal.
    async fn send_head_and_hold<S>(stream: &mut S, request_id: u64) -> std::io::Result<()>
    where
        S: AsyncWrite + Unpin,
    {
        let head = ResponseHead {
            request_id,
            status: 200,
            flags: ResponseFlags::NONE,
            encoding: ResponseEncoding::Identity,
            body_len: -1,
            headers: Headers::new(),
        };
        write_frame(
            stream,
            &head
                .to_frame()
                .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await?;
        write_frame(
            stream,
            &ResponseChunk {
                request_id,
                data: Bytes::from_static(b"partial"),
            }
            .to_frame()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await?;
        // Silence longer than any drain budget: only the client's shutdown can
        // end this response.
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(())
    }

    /// Answers one request with `200 identity hello`.
    async fn send_hello<S>(stream: &mut S, request_id: u64) -> std::io::Result<()>
    where
        S: AsyncWrite + Unpin,
    {
        let body = Bytes::from_static(b"hello");
        let head = ResponseHead {
            request_id,
            status: 200,
            flags: ResponseFlags::NONE,
            encoding: ResponseEncoding::Identity,
            body_len: 5,
            headers: Headers::new(),
        };
        write_frame(
            stream,
            &head
                .to_frame()
                .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await?;
        write_frame(
            stream,
            &ResponseChunk {
                request_id,
                data: body.clone(),
            }
            .to_frame()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await?;
        write_frame(
            stream,
            &ResponseEnd {
                request_id,
                body_written: body.len() as u64,
            }
            .to_frame()
            .map_err(|error| std::io::Error::other(error.to_string()))?,
        )
        .await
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
                            "tunnel peer closed",
                        ));
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                Err(error) => return Err(std::io::Error::other(error.to_string())),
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

    /// Sends one raw HTTP/1.1 request and reads the whole response.
    fn raw_http(addr: SocketAddr, request: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        let mut out = Vec::new();
        let mut chunk = [0u8; 8 * 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => out.extend_from_slice(&chunk[..read]),
                Err(_) => break,
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn http_status(response: &str) -> Option<u16> {
        response
            .lines()
            .next()?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    /// Waits for the `r9842: listening on <addr>` stderr line.
    fn wait_for_ready(rx: &mpsc::Receiver<String>, budget: Duration) -> SocketAddr {
        let deadline = Instant::now() + budget;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("no `{READY_PREFIX}` line on stderr within {budget:?}");
            }
            match rx.recv_timeout(remaining) {
                Ok(line) => {
                    if let Some(addr) = line.strip_prefix(READY_PREFIX) {
                        return addr
                            .trim()
                            .parse()
                            .unwrap_or_else(|error| panic!("bad ready address {addr:?}: {error}"));
                    }
                }
                Err(error) => panic!("stderr ended before the ready line: {error}"),
            }
        }
    }

    fn log_contains_completed(path: &std::path::Path) -> bool {
        std::fs::read_to_string(path)
            .map(|text| {
                text.lines().any(|line| {
                    line.contains("\"event\":\"completed\"")
                        && line.contains("\"status\":200")
                        && line.contains("\"down_raw\":5")
                })
            })
            .unwrap_or(false)
    }

    /// A child plus the locals that must outlive its argument list.
    struct Launched {
        child: ChildGuard,
        stderr: mpsc::Receiver<String>,
        _server: String,
    }

    /// Starts the binary against `tunnel`, logging to `log`.
    fn launch(
        listen: &str,
        tunnel: &FakeTunnel,
        log: &std::path::Path,
        history: &std::path::Path,
    ) -> Launched {
        let server = format!("127.0.0.1:{}", tunnel.addr.port());
        let listen_arg = std::ffi::OsStr::new(listen);
        let server_arg = std::ffi::OsStr::new(&server);
        let log_arg = log.as_os_str();
        let history_arg = history.as_os_str();
        let mut command = Command::new(binary());
        command
            .args([
                std::ffi::OsStr::new("-listen"),
                listen_arg,
                std::ffi::OsStr::new("-server"),
                server_arg,
                std::ffi::OsStr::new("-server-name"),
                std::ffi::OsStr::new("localhost"),
                std::ffi::OsStr::new("-insecure"),
                std::ffi::OsStr::new("-transport"),
                std::ffi::OsStr::new("tcp"),
                std::ffi::OsStr::new("-history-dir"),
                history_arg,
                std::ffi::OsStr::new("-log"),
                log_arg,
                std::ffi::OsStr::new("-delta"),
                std::ffi::OsStr::new("off"),
                std::ffi::OsStr::new("-resume"),
                std::ffi::OsStr::new("on"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = ChildGuard::spawn(&mut command);
        let stderr = child.child.stderr.take().expect("stderr is piped");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Launched {
            child,
            stderr: rx,
            _server: server,
        }
    }

    /// Asserts the child exits 0 within the signal budget and frees `addr`.
    fn shutdown_and_check_port(mut child: ChildGuard, addr: SocketAddr) {
        child.terminate();
        let started = Instant::now();
        let status = child
            .wait_within(EXIT_BUDGET)
            .unwrap_or_else(|| panic!("r9842 did not exit within {EXIT_BUDGET:?} of SIGTERM"));
        assert!(
            started.elapsed() <= EXIT_BUDGET,
            "exit took {:?}, budget {EXIT_BUDGET:?}",
            started.elapsed()
        );
        assert!(
            status.success(),
            "a signal-driven shutdown must exit 0, got {status:?}"
        );
        // Print the observed latency so the 3 s budget has evidence, not just
        // a passing/failing assertion.
        eprintln!(
            "r9842 exited {:?} after SIGTERM (budget {EXIT_BUDGET:?})",
            started.elapsed()
        );
        // The listener socket is gone once the process exited.
        assert!(
            TcpStream::connect(addr).is_err(),
            "port {addr} is still accepting connections"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serves_one_request_then_sigterm_exits_in_budget_and_frees_the_port() {
        let tunnel = FakeTunnel::start().await.expect("fake tunnel binds");
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("events.jsonl");
        let history = dir.path().join("history");
        let launched = launch("127.0.0.1:0", &tunnel, &log, &history);
        let addr = wait_for_ready(&launched.stderr, Duration::from_secs(10));

        let response = raw_http(
            addr,
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .expect("local HTTP request completes");
        assert_eq!(http_status(&response), Some(200), "response: {response:?}");
        assert!(response.contains("hello"), "response body: {response:?}");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !log_contains_completed(&log) {
            assert!(
                Instant::now() < deadline,
                "no completed event in {:?}: {:?}",
                log,
                std::fs::read_to_string(&log)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let log_text = std::fs::read_to_string(&log).expect("event log readable");
        assert!(
            !log_text.contains("Authorization"),
            "the event log must never contain credentials: {log_text}"
        );
        assert!(
            log_text.contains("\"route\":\"default\""),
            "event log should name the route: {log_text}"
        );
        assert!(
            tunnel.request_count() >= 1,
            "fake tunnel saw no REQUEST frame"
        );

        shutdown_and_check_port(launched.child, addr);
        tunnel.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sigterm_during_a_streaming_response_exits_in_budget() {
        // The tunnel answers with a head and one chunk, then holds the body
        // open. The client's 2 s drain must bound the shutdown anyway.
        let tunnel = FakeTunnel::start_with(true).await.expect("fake tunnel");
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("events.jsonl");
        let history = dir.path().join("history");
        let launched = launch("127.0.0.1:0", &tunnel, &log, &history);
        let addr = wait_for_ready(&launched.stderr, Duration::from_secs(10));

        // The request can never complete, so it runs on its own thread; the
        // client's drain is the only thing that can end it.
        let client = std::thread::spawn(move || {
            raw_http(
                addr,
                "GET /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.contains("\"event\":\"headed\"") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no headed event in {log:?}: {text:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            tunnel.request_count() >= 1,
            "fake tunnel saw {} requests",
            tunnel.request_count()
        );

        shutdown_and_check_port(launched.child, addr);
        let _ = client.join();
        tunnel.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bind_failure_reports_a_readable_error_and_exits_nonzero() {
        let tunnel = FakeTunnel::start().await.expect("fake tunnel binds");
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("occupy a port");
        let addr = occupied.local_addr().expect("occupied addr").to_string();
        let server = format!("127.0.0.1:{}", tunnel.addr.port());
        let listen = std::ffi::OsStr::new(&addr);
        let server_arg = std::ffi::OsStr::new(&server);
        let mut command = Command::new(binary());
        command
            .args([
                std::ffi::OsStr::new("-listen"),
                listen,
                std::ffi::OsStr::new("-server"),
                server_arg,
                std::ffi::OsStr::new("-server-name"),
                std::ffi::OsStr::new("localhost"),
                std::ffi::OsStr::new("-insecure"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = ChildGuard::spawn(&mut command);
        let status = child
            .wait_within(Duration::from_secs(10))
            .expect("bind failures are immediate");
        assert_eq!(status.code(), Some(1), "bind failure must exit 1");
        let mut stderr = String::new();
        child
            .child
            .stderr
            .take()
            .expect("stderr is piped")
            .read_to_string(&mut stderr)
            .expect("stderr readable");
        assert!(
            stderr.contains("failed to bind local listener"),
            "stderr: {stderr:?}"
        );
        drop(occupied);

        tunnel.stop().await;
    }
}
