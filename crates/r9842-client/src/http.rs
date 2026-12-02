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

/// The bound HTTP listener, ready to be served.
pub struct HttpListener {
    listener: TcpListener,
    local_addr: SocketAddr,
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
        })
    }

    /// The actual bound address; resolves port 0 to the kernel-assigned port.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Serves until `shutdown` flips to `true`, then drains in-flight
    /// connections.
    ///
    /// Returns once the accept loop has stopped and every connection task has
    /// finished.
    pub async fn serve(self, engine: Arc<Engine>, mut shutdown: watch::Receiver<bool>) {
        let normalizer = Arc::new(Normalizer::new(engine.config.upstream_host()));
        let mut connections = JoinSet::new();
        let mut next_request_id: u64 = 1;

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                accepted = self.listener.accept() => {
                    let Ok((stream, _peer)) = accepted else {
                        continue;
                    };
                    let engine = Arc::clone(&engine);
                    let normalizer = Arc::clone(&normalizer);
                    let shutdown = shutdown.clone();
                    let request_id = next_request_id;
                    next_request_id = next_request_id.saturating_add(1);
                    connections.spawn(async move {
                        serve_connection(stream, engine, normalizer, request_id, shutdown).await;
                    });
                }
            }
        }

        while connections.join_next().await.is_some() {}
    }
}

async fn serve_connection(
    stream: TcpStream,
    engine: Arc<Engine>,
    normalizer: Arc<Normalizer>,
    first_request_id: u64,
    shutdown: watch::Receiver<bool>,
) {
    let io = TokioIo::new(stream);
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(first_request_id));
    let service = service_fn(move |request: HttpRequest<Incoming>| {
        let engine = Arc::clone(&engine);
        let normalizer = Arc::clone(&normalizer);
        let counter = Arc::clone(&counter);
        async move {
            let request_id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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

    // Reject non-origin-form targets before reading the body so a proxy-style
    // client cannot make the tunnel dial an arbitrary authority.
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

    let head = match head_rx.await {
        Ok(head) => head,
        Err(_) => {
            task.abort();
            return full_body(
                StatusCode::BAD_GATEWAY,
                "tunnel request ended before producing a response head",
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
    if head.encoding == "zstd" {
        // Phase 1 has no downlink decoder; the tunnel must not compress. Reaching
        // this branch means the server ignored the negotiated feature set.
        return full_body(
            StatusCode::BAD_GATEWAY,
            "server compressed a response but downlink-zstd is not implemented",
        );
    }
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
