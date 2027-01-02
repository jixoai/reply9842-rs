//! Local HTTP/1.1 entry point.
//!
//! The listener speaks HTTP/1.1 to the local client only. Every request is
//! normalized, planned, and executed by the [`Engine`]; the response head and
//! body are streamed to the downstream client as they arrive, one chunk at a
//! time, never buffered whole.
//!
//! Only `POST` is exercised in Phase 1; other methods are forwarded verbatim
//! because the wire protocol has no method restrictions beyond RFC 9110 token
//! syntax.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response as HttpResponse, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::ClientError;
use crate::events::{Event, Record};
use crate::normalize::{MAX_REQUEST_BODY, Normalizer, Rejection};
use crate::pipeline::{Engine, HeadInfo, RequestPlan};

/// Capacity of the per-request body channel.
const BODY_CHANNEL_CAPACITY: usize = 8;

/// Maximum time from request acceptance to a response head.
///
/// `docs/wire-v3.md` §9 budgets 10 s for dialing; the session adds its own
/// 190 s head deadline after HELLO, matching the server's 180 s large-context
/// tier plus margin. This outer bound also covers a dial that never reaches
/// HELLO, which no inner deadline can observe.
pub const RESPONSE_HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(200);

/// How long a shutdown waits for in-flight connections before aborting them.
pub const SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Maximum number of downstream connections served at once.
///
/// Without a cap, `accept` spawns a task per connection and every in-flight
/// one can hold up to [`MAX_REQUEST_BODY`] (32 MiB) of request bytes plus its
/// response buffer, so an unlimited listener is a memory-exhaustion vector.
///
/// The value is sized from measured production traffic rather than a guess.
/// On the production server (20 000 logged requests, 2026-12-04):
///
/// | metric | value |
/// |---|---|
/// | peak arrival rate | 14 req/s |
/// | latency p50 / mean | 10.2 s / 24.9 s |
/// | implied concurrency (p50 / mean) | 142 / 348 |
/// | body size p50 / p99 / max | 1.34 MB / 9.16 MB / 15.0 MB |
///
/// 1024 is ~3x the mean-implied concurrency, which leaves headroom for
/// burstiness while still bounding the worst case at roughly
/// 1024 * 1.34 MB ≈ 1.4 GB of bodies at the measured p50 size — and only
/// when every one of those connections is genuinely in flight.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 1024;

/// The bound HTTP listener, ready to be served.
pub struct HttpListener {
    listener: TcpListener,
    local_addr: SocketAddr,
    max_connections: usize,
}

impl HttpListener {
    /// Binds the configured address.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Bind`] when the socket cannot be bound.
    pub async fn bind(addr: SocketAddr) -> Result<Self, ClientError> {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| ClientError::Bind { addr, source })?;
        let local_addr = listener
            .local_addr()
            .map_err(|source| ClientError::Bind { addr, source })?;
        Ok(Self {
            listener,
            local_addr,
            max_connections: MAX_CONCURRENT_CONNECTIONS,
        })
    }

    /// Overrides the connection cap (tests and embedders).
    ///
    /// Production code uses [`MAX_CONCURRENT_CONNECTIONS`]; this exists so the
    /// back-pressure path can be exercised deterministically with a cap of 1
    /// instead of 1024 real connections.
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = Self::clamp_max_connections(max_connections);
        self
    }

    /// A zero cap would make the `select` arm always ready and spin, so the
    /// value is clamped to at least one.
    #[must_use]
    fn clamp_max_connections(max_connections: usize) -> usize {
        max_connections.max(1)
    }

    /// The actual bound address; resolves port 0 to the kernel-assigned port.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Serves until `shutdown` flips to `true`, then drains in-flight
    /// connections for at most [`SHUTDOWN_DRAIN_TIMEOUT`].
    ///
    /// The drain is bounded because a long SSE body would otherwise keep
    /// `shutdown().await` blocked forever. Connections still live when the
    /// deadline passes are aborted.
    pub async fn serve(self, engine: Arc<Engine>, mut shutdown: watch::Receiver<bool>) {
        let HttpListener {
            listener,
            local_addr: _,
            max_connections,
        } = self;
        let normalizer = Arc::new(
            Normalizer::new(engine.config.upstream_host())
                .with_inject_headers(engine.config.inject_headers.clone())
                .with_local_api_key(engine.config.local_api_key.clone()),
        );
        let request_ids = Arc::clone(&engine.request_ids);
        let mut connections = JoinSet::new();

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                // At the cap, wait for one connection to finish instead of
                // accepting. The listener stays bound (the kernel keeps
                // queueing), so this is back-pressure, not a refusal.
                joined = connections.join_next(), if connections.len() >= max_connections => {
                    let _ = joined;
                }
                // The cap is enforced *here*, on the accept arm: without the
                // guard, accept is always ready and `select!` would spawn
                // past the cap whenever it happened to pick this branch.
                accepted = listener.accept(), if connections.len() < max_connections => {
                    let Ok((stream, _peer)) = accepted else {
                        continue;
                    };
                    let engine = Arc::clone(&engine);
                    let normalizer = Arc::clone(&normalizer);
                    let request_ids = Arc::clone(&request_ids);
                    let shutdown = shutdown.clone();
                    connections.spawn(async move {
                        serve_connection(stream, engine, normalizer, request_ids, shutdown).await;
                    });
                }
            }
        }

        // The listening socket must be released before draining in-flight
        // requests: a restart/apply rebinding the same fixed port otherwise
        // races the drain window (up to SHUTDOWN_DRAIN_TIMEOUT) and sees
        // AddrInUse. Active connections keep their accepted streams and are
        // drained/aborted below.
        drop(listener);

        // Bounded drain: graceful shutdown for up to the deadline, then abort
        // whatever is left so the caller is never blocked by one long stream.
        let drain = async { while connections.join_next().await.is_some() {} };
        match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, drain).await {
            Ok(()) => {}
            Err(_) => connections.abort_all(),
        }
    }
}

async fn serve_connection(
    stream: TcpStream,
    engine: Arc<Engine>,
    normalizer: Arc<Normalizer>,
    request_ids: Arc<std::sync::atomic::AtomicU64>,
    shutdown: watch::Receiver<bool>,
) {
    let io = TokioIo::new(stream);
    let service = service_fn(move |request: HttpRequest<Incoming>| {
        let engine = Arc::clone(&engine);
        let normalizer = Arc::clone(&normalizer);
        let request_ids = Arc::clone(&request_ids);
        async move {
            // One process-wide id per request, so events and records can be
            // correlated even across connections.
            let request_id = allocate_request_id(request_ids.as_ref());
            Ok::<_, Infallible>(handle(request, engine, normalizer, request_id).await)
        }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder.keep_alive(true);
    let connection = builder.serve_connection(io, service);
    let mut pinned = std::pin::pin!(connection);
    let mut shutdown = shutdown;
    tokio::select! {
        _ = &mut pinned => {}
        result = shutdown.changed() => {
            if result.is_ok() && *shutdown.borrow() {
                pinned.as_mut().graceful_shutdown();
            }
            let _ = pinned.await;
        }
    }
}

/// Allocates a non-zero process-wide request id.
fn allocate_request_id(counter: &std::sync::atomic::AtomicU64) -> u64 {
    loop {
        let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// The downstream body type returned by every response.
pub type BoxedBody = BoxBody<Bytes, crate::error::StreamError>;

fn full_body(status: StatusCode, message: &str) -> HttpResponse<BoxedBody> {
    let full = http_body_util::Full::new(Bytes::from(message.to_owned()))
        .map_err(|never: Infallible| match never {});
    let body: BoxedBody = BodyExt::boxed(full);
    let mut response = HttpResponse::new(body);
    *response.status_mut() = status;
    response
}

fn status_of(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY)
}

async fn handle(
    request: HttpRequest<Incoming>,
    engine: Arc<Engine>,
    normalizer: Arc<Normalizer>,
    request_id: u64,
) -> HttpResponse<BoxedBody> {
    let method = request.method().as_str().to_owned();
    let target = request.uri().to_string();

    // Authentication runs over the headers only, before the request body is
    // read, so an unauthenticated caller cannot make the listener buffer a
    // body or trigger any tunnel work. It is also checked before target
    // validation: an unauthenticated caller learns nothing about the target.
    if normalizer.requires_local_api_key() {
        let authorized = normalizer.authorize(
            request
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes())),
        );
        if !authorized {
            return reject(
                &engine,
                request_id,
                &method,
                &target,
                Rejection::Unauthorized,
            );
        }
    }

    // Reject non-origin-form targets before reading the body so a proxy-style
    // client cannot make the tunnel dial an arbitrary authority. This is the
    // only authority-affecting check: a client `Host` is *not* a rejection
    // condition (see `normalize` module docs), because the normalizer always
    // overwrites it with the configured upstream authority.
    let parsed_target = crate::target::Target::parse(&target);
    if !parsed_target.is_origin_form() {
        return reject(
            &engine,
            request_id,
            &method,
            &target,
            Rejection::AbsoluteForm {
                target: target.clone(),
            },
        );
    }

    let (parts, body) = request.into_parts();
    let body_bytes = match read_body_limited(body, MAX_REQUEST_BODY).await {
        Ok(bytes) => bytes,
        Err(rejection) => return reject(&engine, request_id, &method, &target, rejection),
    };

    let mut headers = r9842_wire::Headers::with_capacity(parts.headers.len());
    // `HeaderMap::iter` yields every value of a repeated name in insertion
    // order, so duplicate lines survive instead of collapsing to one.
    for (name, value) in parts.headers.iter() {
        let Ok(text) = std::str::from_utf8(value.as_bytes()) else {
            return reject(
                &engine,
                request_id,
                &method,
                &target,
                Rejection::InvalidSyntax {
                    message: format!("header `{name}` is not valid UTF-8"),
                },
            );
        };
        headers.push(name.as_str(), text);
    }

    let normalized = match normalizer.normalize(&method, &parsed_target, &headers, body_bytes) {
        Ok(normalized) => normalized,
        Err(rejection) => return reject(&engine, request_id, &method, &target, rejection),
    };

    let plan = match RequestPlan::build(normalized) {
        Ok(plan) => plan,
        Err(error) => {
            return full_body(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
    };
    let (head_tx, head_rx) = oneshot::channel();
    let (body_tx, body_rx) =
        mpsc::channel::<Result<Bytes, crate::error::StreamError>>(BODY_CHANNEL_CAPACITY);
    let engine_for_task = Arc::clone(&engine);
    let (body_tx, body_rx) = (body_tx, body_rx);
    let task: JoinHandle<crate::pipeline::Outcome> = tokio::spawn(async move {
        engine_for_task
            .run(plan, request_id, head_tx, body_tx)
            .await
    });

    // The head wait covers dialing, HELLO and the upstream response head, so
    // it is the request path's total pre-body deadline (the session has its
    // own 190 s head deadline once connected).
    let head = match tokio::time::timeout(RESPONSE_HEAD_TIMEOUT, head_rx).await {
        Ok(Ok(head)) => head,
        Ok(Err(_)) => {
            task.abort();
            return full_body(
                StatusCode::BAD_GATEWAY,
                "tunnel request ended before producing a response head",
            );
        }
        Err(_) => {
            task.abort();
            return full_body(
                StatusCode::GATEWAY_TIMEOUT,
                "tunnel request produced no response head before the deadline",
            );
        }
    };

    let status = status_of(head.status);
    let stream = BodyStream {
        receiver: body_rx,
        task: Some(task),
    };
    let body: BoxedBody = BodyExt::boxed(stream);
    let mut response = HttpResponse::new(body);
    *response.status_mut() = status;
    copy_response_headers(&head, response.headers_mut());
    // The session layer decodes `encoding=zstd` chunks before they reach the
    // pipeline, so the downstream body is always plaintext. `head.encoding`
    // stays available for diagnostics in the event record.
    response
}

fn reject(
    engine: &Arc<Engine>,
    request_id: u64,
    method: &str,
    target: &str,
    rejection: Rejection,
) -> HttpResponse<BoxedBody> {
    let status = rejection.status();
    engine.sink.emit(Event::Started {
        request_id,
        method: method.to_owned(),
        path: target.to_owned(),
        route: String::new(),
    });
    engine.sink.emit(Event::Failed {
        record: Record {
            request_id,
            method: method.to_owned(),
            path: target.to_owned(),
            status,
            err: rejection.message(),
            ..Record::default()
        },
    });
    full_body(status_of(status), &rejection.message())
}

fn copy_response_headers(head: &HeadInfo, out: &mut hyper::HeaderMap) {
    for header in head.headers.iter() {
        let name = header.name.to_ascii_lowercase();
        // Response framing belongs to the local hyper connection; hop-by-hop
        // headers have no meaning on this hop.
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "connection" | "keep-alive" | "upgrade"
        ) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            hyper::header::HeaderName::from_bytes(header.name.as_bytes()),
            hyper::header::HeaderValue::from_str(&header.value),
        ) {
            out.append(name, value);
        }
    }
}

/// Downstream body pump: forwards chunks as they arrive and aborts the engine
/// task when the downstream disappears.
struct BodyStream {
    receiver: mpsc::Receiver<Result<Bytes, crate::error::StreamError>>,
    task: Option<JoinHandle<crate::pipeline::Outcome>>,
}

impl hyper::body::Body for BodyStream {
    type Data = Bytes;
    type Error = crate::error::StreamError;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        match this.receiver.poll_recv(cx) {
            std::task::Poll::Ready(Some(Ok(bytes))) => {
                std::task::Poll::Ready(Some(Ok(Frame::data(bytes))))
            }
            std::task::Poll::Ready(Some(Err(error))) => std::task::Poll::Ready(Some(Err(error))),
            std::task::Poll::Ready(None) => {
                this.task.take();
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Drop for BodyStream {
    fn drop(&mut self) {
        // Do **not** abort the engine task: a downstream disconnect must still
        // send CANCEL(keep_upstream), which only happens after the engine
        // observes the closed body channel. Closing the receiver here is what
        // makes the next `send` fail.
        self.receiver.close();
        self.task.take();
    }
}

/// Reads the request body, failing with [`Rejection::BodyTooLarge`] once the
/// limit is exceeded.
async fn read_body_limited(body: Incoming, limit: usize) -> Result<Vec<u8>, Rejection> {
    let mut collected = Vec::new();
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(_) => {
                return Err(Rejection::InvalidSyntax {
                    message: "request body could not be read".to_owned(),
                });
            }
        };
        if let Ok(data) = frame.into_data() {
            let size = collected.len().saturating_add(data.len());
            if size > limit {
                return Err(Rejection::BodyTooLarge {
                    size: size as u64,
                    limit,
                });
            }
            collected.extend_from_slice(&data);
        }
    }
    Ok(collected)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cap is a production constant sized from measured traffic; assert it
    /// stays in the range the sizing comment justifies (>= 3x the 348
    /// mean-implied concurrency observed on 2026-12-04, and low enough that
    /// 1024 p50-sized bodies stay around 1.4 GB).
    #[test]
    fn default_cap_matches_the_measured_sizing() {
        const {
            assert!(
                MAX_CONCURRENT_CONNECTIONS >= 1024,
                "cap must leave headroom over measured concurrency"
            );
        }
        const {
            assert!(
                MAX_CONCURRENT_CONNECTIONS <= 4096,
                "cap must bound worst-case memory near the documented figure"
            );
        }
    }

    #[test]
    fn with_max_connections_clamps_to_at_least_one() {
        // A zero cap would make the select arm always ready and spin, so it
        // must never be reachable.
        assert_eq!(HttpListener::clamp_max_connections(0), 1);
        assert_eq!(HttpListener::clamp_max_connections(1), 1);
        assert_eq!(HttpListener::clamp_max_connections(1024), 1024);
    }

    /// Shutting down frees the listening port before in-flight connections
    /// finish draining, so a fixed-port restart can rebind immediately.
    #[tokio::test]
    async fn shutdown_releases_the_listening_port_before_drain() {
        let cfg = crate::config::Config::new("127.0.0.1:0".parse().expect("addr"), "127.0.0.1:1");
        let cfg = std::sync::Arc::new(cfg.normalize().expect("normalize"));
        let listener = HttpListener::bind(cfg.listen).await.expect("bind");
        let addr = listener.local_addr();
        let engine = std::sync::Arc::new(Engine {
            config: std::sync::Arc::clone(&cfg),
            policy: std::sync::Arc::new(
                crate::route::RoutePolicy::new(&cfg.routes).expect("policy"),
            ),
            pools: Vec::new(),
            sink: std::sync::Arc::new(crate::events::NoopSink),
            history: None,
            request_ids: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(listener.serve(engine, shutdown_rx));
        // Hold an active connection across shutdown: partial headers keep the
        // connection task alive in the drain set.
        let mut holder = tokio::net::TcpStream::connect(addr).await.expect("holder");
        use tokio::io::AsyncWriteExt;
        holder
            .write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n")
            .await
            .expect("write partial");
        let _ = shutdown_tx.send(true);
        tokio::task::yield_now().await;
        // Rebind must succeed quickly while the old connection drains.
        let rebound = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            tokio::net::TcpListener::bind(addr),
        )
        .await
        .expect("listener did not release its port before drain")
        .expect("rebind failed");
        drop(rebound);
        let _ = handle.await;
        drop(holder);
    }

    /// End-to-end proof that the cap actually back-pressures.
    ///
    /// The first connection holds the only slot by *never finishing its
    /// request* (hyper keeps waiting for the remaining headers), so a second
    /// connection carrying a **complete** request must not be served while
    /// the cap is full. With `with_max_connections(0)` clamped to 1 this is
    /// observable within a short timeout: no response bytes arrive.
    ///
    /// This is the assertion that would have caught the original bug (an
    /// unlimited listener serves the second connection immediately).
    #[tokio::test]
    async fn the_cap_actually_back_pressures() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let cfg = crate::config::Config::new("127.0.0.1:0".parse().expect("addr"), "127.0.0.1:1");
        let cfg = std::sync::Arc::new(cfg.normalize().expect("normalize"));
        let listener = HttpListener::bind(cfg.listen).await.expect("bind");
        let addr = listener.local_addr();
        let engine = std::sync::Arc::new(Engine {
            config: std::sync::Arc::clone(&cfg),
            policy: std::sync::Arc::new(
                crate::route::RoutePolicy::new(&cfg.routes).expect("policy"),
            ),
            pools: Vec::new(),
            sink: std::sync::Arc::new(crate::events::NoopSink),
            history: None,
            request_ids: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(listener.with_max_connections(1).serve(engine, shutdown_rx));

        // Holds the slot: headers never terminate, so hyper waits forever.
        let mut holder = tokio::net::TcpStream::connect(addr).await.expect("holder");
        holder
            .write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n")
            .await
            .expect("write partial");

        // A complete request on a second connection. If the cap works, this
        // stays unanswered.
        let mut blocked = tokio::net::TcpStream::connect(addr).await.expect("blocked");
        blocked
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("write complete");
        let read =
            tokio::time::timeout(Duration::from_millis(500), blocked.read(&mut [0u8; 32])).await;
        assert!(
            read.is_err(),
            "a complete request was served while the cap was full: the cap is not applied"
        );

        // Drop the holder: its task ends, the slot frees, the queued complete
        // request is then accepted and answered (with a 5xx from the dead
        // tunnel target, which is still a *response*).
        drop(holder);
        let read = tokio::time::timeout(Duration::from_secs(5), blocked.read(&mut [0u8; 32])).await;
        assert!(
            read.is_ok(),
            "the queued request was never served after the slot freed"
        );

        let _ = shutdown_tx.send(true);
        let _ = handle.await;
    }
}
