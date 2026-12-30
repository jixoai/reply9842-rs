//! Service-direct HTTPS forwarding (`RouteTarget::Service`).
//!
//! A service route speaks ordinary HTTPS (ALPN `http/1.1`) to the upstream
//! service instead of the reply9842 tunnel. It competes with tunnel routes on
//! predicted completion time in its plaintext byte domain, so it carries
//! requests when its latency/plaintext cost is lower or tunnel lines are
//! saturated; it is not a fixed fallback tier. It forwards normalized HTTP to
//! the global edge (for example CDN edge) in front of the service without
//! delta/zstd.
//!
//! The request has already been normalized by the local listener (`Host`
//! replaced with the configured authority, hop-by-hop headers stripped,
//! injected headers applied). This module only replaces `Host` with the
//! service route's own authority (`serverName` when present, else the server
//! host) and forwards the bytes over a fresh TLS connection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper::header::{HOST, HeaderName, HeaderValue};
use hyper::{Request as HttpRequest, Response as HttpResponse};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::net::{TcpStream, lookup_host};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use r9842_transport::tls::https_client_config;
use r9842_transport::{DEFAULT_CONNECT_TIMEOUT, DEFAULT_HANDSHAKE_TIMEOUT};

use crate::config::{Config, RouteConfig, RouteTarget};
use crate::error::SessionError;

/// Request body type used for service forwarding (the normalized body is
/// already bounded by [`crate::MAX_REQUEST_BODY`]).
pub(crate) type ServiceBody = Full<Bytes>;

/// How long a service route may take from DNS lookup to response head.
pub const SERVICE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A live service exchange: the response head has arrived and the connection
/// task must be kept running while the body is pumped.
pub struct ServiceExchange {
    /// The upstream response (status, headers, streaming body).
    response: Option<HttpResponse<Incoming>>,
    connection: Option<JoinHandle<()>>,
    /// DNS + TCP + TLS + HTTP connect time.
    connect_time: Duration,
    /// Time from sending the request to receiving the response head.
    send_time: Duration,
}

impl ServiceExchange {
    /// The response head (status/headers) before the body is taken.
    pub fn response(&self) -> &HttpResponse<Incoming> {
        self.response
            .as_ref()
            .expect("response present until taken")
    }

    /// Takes the response out; the connection task stays alive behind the
    /// returned body and is aborted when this exchange is dropped.
    pub fn take_response(&mut self) -> HttpResponse<Incoming> {
        self.response.take().expect("response taken once")
    }

    /// Time spent establishing the TCP, TLS and HTTP connection.
    #[must_use]
    pub fn connect_time(&self) -> Duration {
        self.connect_time
    }

    /// Time from sending the request to receiving the response head.
    #[must_use]
    pub fn send_time(&self) -> Duration {
        self.send_time
    }
}

impl Drop for ServiceExchange {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.abort();
        }
    }
}

impl ServiceExchange {
    /// Stops the background HTTP/1 connection task.
    pub fn finish(mut self) {
        if let Some(connection) = self.connection.take() {
            connection.abort();
        }
    }
}

fn service_error(phase: &str, detail: impl std::fmt::Display) -> SessionError {
    SessionError::Io(std::io::Error::other(format!(
        "service route {phase}: {detail}"
    )))
}

fn header_value(value: &str) -> Result<HeaderValue, SessionError> {
    HeaderValue::from_str(value).map_err(|_| service_error("request", "invalid header value"))
}

/// Builds the outbound HTTPS request from the normalized plan.
pub fn build_request(
    route: &RouteConfig,
    method: &str,
    path: &str,
    headers: &r9842_wire::Headers,
    body: &[u8],
) -> Result<HttpRequest<ServiceBody>, SessionError> {
    let parsed_method = hyper::Method::from_bytes(method.as_bytes())
        .map_err(|_| service_error("request", format!("invalid method {method:?}")))?;
    let mut builder = HttpRequest::builder().method(parsed_method).uri(path);
    for header in headers.iter() {
        if header.name.eq_ignore_ascii_case("host") {
            continue;
        }
        let name = HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| {
            service_error("request", format!("invalid header name {:?}", header.name))
        })?;
        builder = builder.header(name, header_value(&header.value)?);
    }
    // The edge/origin vhost is the service route's authority: `serverName`
    // when configured, else the host part of `server`. The port is omitted for
    // default HTTPS/HTTP ports.
    let authority = route.service_authority();
    builder = builder.header(HOST, header_value(&authority)?);
    builder
        .body(Full::new(Bytes::copy_from_slice(body)))
        .map_err(|_| service_error("request", "invalid request target"))
}

/// Dial phase: DNS, optional source-bound TCP, TLS (ALPN `http/1.1`), and the
/// hyper HTTP/1 handshake.
async fn dial(
    route: &RouteConfig,
    cfg: &Config,
    sni: &str,
    host: &str,
    port: u16,
) -> Result<(SendRequest<ServiceBody>, JoinHandle<()>), SessionError> {
    // `serverName` (or the host) is the certificate name; for the tunnel port
    // the TLS certificate covers `tunnel.example.com`, and for the CDN edge
    // service line the same name is used for both SNI and `Host`.
    let tls_config = https_client_config(route.insecure)
        .map_err(|error| service_error("TLS configuration", error))?;
    let tls = TlsConnector::from(Arc::clone(&tls_config));
    let server_name = ServerName::try_from(sni.to_owned())
        .map_err(|_| service_error("TLS", format!("invalid server name {sni:?}")))?;

    let deadline = tokio::time::Instant::now() + SERVICE_CONNECT_TIMEOUT;
    let addresses: Vec<SocketAddr> = timeout(SERVICE_CONNECT_TIMEOUT, lookup_host((host, port)))
        .await
        .map_err(|_| SessionError::Timeouts {
            phase: "service DNS lookup",
        })?
        .map_err(|source| service_error("DNS lookup", source))?
        .collect();
    if addresses.is_empty() {
        return Err(service_error(
            "DNS lookup",
            format!("{host}:{port} resolved to no addresses"),
        ));
    }

    let mut last_error: Option<SessionError> = None;
    for address in addresses {
        let remaining = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_millis(50));
        let attempt = async {
            let tcp = connect_tcp(route, cfg, address).await?;
            let stream = timeout(
                remaining.min(DEFAULT_HANDSHAKE_TIMEOUT),
                tls.connect(server_name.clone(), tcp),
            )
            .await
            .map_err(|_| SessionError::Timeouts {
                phase: "service TLS handshake",
            })?
            .map_err(|source| service_error("TLS handshake", source))?;
            // We only speak HTTP/1.1. The rustls config advertises exactly
            // `http/1.1`; reject a peer that negotiated something else instead
            // of writing HTTP/1 bytes into an HTTP/2 connection.
            let negotiated = stream
                .get_ref()
                .1
                .alpn_protocol()
                .map(|value| value.to_vec());
            if negotiated.as_deref() != Some(b"http/1.1") {
                return Err(service_error(
                    "TLS ALPN",
                    format!(
                        "expected http/1.1, got {:?}",
                        negotiated.map(|value| String::from_utf8_lossy(&value).into_owned())
                    ),
                ));
            }
            let (sender, connection) =
                timeout(DEFAULT_CONNECT_TIMEOUT, handshake(TokioIo::new(stream)))
                    .await
                    .map_err(|_| SessionError::Timeouts {
                        phase: "service HTTP handshake",
                    })?
                    .map_err(|source| service_error("HTTP handshake", source))?;
            let task = tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok((sender, task))
        }
        .await;
        match attempt {
            Ok(pair) => return Ok(pair),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        service_error(
            "DNS lookup",
            format!("{host}:{port} resolved to no addresses"),
        )
    }))
}

async fn connect_tcp(
    route: &RouteConfig,
    cfg: &Config,
    address: SocketAddr,
) -> Result<TcpStream, SessionError> {
    let source = match &route.target {
        RouteTarget::Service { local_addr } => local_addr.or(cfg.local_addr_ip()),
        _ => None,
    };
    let Some(ip) = source else {
        let stream = timeout(DEFAULT_CONNECT_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| SessionError::Timeouts {
                phase: "service TCP connect",
            })?
            .map_err(|source| service_error("TCP connect", source))?;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    };
    #[cfg(feature = "bind-source")]
    {
        let binding = r9842_transport::source::SourceBinding::from_ip(ip);
        r9842_transport::source::connect_tcp(address, binding, DEFAULT_CONNECT_TIMEOUT)
            .await
            .map_err(|source| service_error("TCP connect", source))
    }
    #[cfg(not(feature = "bind-source"))]
    {
        let _ = (ip, address);
        Err(SessionError::UnsupportedFeature(
            "source-address binding is not compiled in".to_owned(),
        ))
    }
}

/// Connects to the service route and sends `request`, returning once the
/// response head has arrived. The caller must keep the returned exchange
/// alive while pumping the body; dropping it aborts the connection task.
pub async fn send(
    route: &RouteConfig,
    cfg: &Config,
    request: HttpRequest<ServiceBody>,
    head_timeout: Duration,
) -> Result<ServiceExchange, SessionError> {
    let (host, port) = route
        .host_port()
        .map_err(|error| SessionError::Protocol(error.to_string()))?;
    let sni = route
        .sni()
        .map_err(|error| SessionError::Protocol(error.to_string()))?;
    let connect_started = Instant::now();
    let (mut sender, task) = dial(route, cfg, &sni, &host, port).await?;
    let connect_time = connect_started.elapsed();
    let send_started = Instant::now();
    let response = match timeout(head_timeout, sender.send_request(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            task.abort();
            return Err(service_error("response head", error));
        }
        Err(_) => {
            task.abort();
            return Err(SessionError::Timeouts {
                phase: "service response head",
            });
        }
    };
    let send_time = send_started.elapsed();
    Ok(ServiceExchange {
        response: Some(response),
        connection: Some(task),
        connect_time,
        send_time,
    })
}

/// One live HTTPS probe of a service-direct route.
///
/// The probe performs the same DNS, TCP and TLS (ALPN `http/1.1`) dial a
/// request does, then sends one `HEAD /` and answers once the response head
/// arrives. Any HTTP status proves the HTTPS endpoint answered; no body or
/// authentication is required.
#[derive(Debug, Clone)]
pub struct ServiceProbe {
    /// Negotiated application protocol.
    pub protocol: String,
    /// DNS + TCP + TLS + HTTP/1.1 handshake time, in milliseconds.
    pub handshake_ms: u64,
    /// Time from sending `HEAD /` to receiving the response head, in milliseconds.
    pub rtt_ms: u64,
    /// Transport label (`https`).
    pub transport: String,
    /// HTTP status code returned by the endpoint.
    pub status: u16,
}

/// Dials `route` and sends one `HEAD /` over HTTPS, returning the handshake
/// and response-head measurements.
///
/// # Errors
///
/// Returns the kernel's own [`SessionError`] when DNS, TCP, TLS, ALPN, HTTP
/// handshake or the response-head deadline fails.
pub async fn probe(
    route: &RouteConfig,
    cfg: &Config,
    head_timeout: Duration,
) -> Result<ServiceProbe, SessionError> {
    let (host, port) = route
        .host_port()
        .map_err(|error| SessionError::Protocol(error.to_string()))?;
    let sni = route
        .sni()
        .map_err(|error| SessionError::Protocol(error.to_string()))?;
    let started = Instant::now();
    let (mut sender, task) = dial(route, cfg, &sni, &host, port).await?;
    let handshake_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let request = build_request(route, "HEAD", "/", &r9842_wire::Headers::new(), &[])?;
    let ping = Instant::now();
    let response = match timeout(head_timeout, sender.send_request(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            task.abort();
            return Err(service_error("response head", error));
        }
        Err(_) => {
            task.abort();
            return Err(SessionError::Timeouts {
                phase: "service response head",
            });
        }
    };
    let rtt_ms = u64::try_from(ping.elapsed().as_millis()).unwrap_or(u64::MAX);
    let status = response.status().as_u16();
    task.abort();
    Ok(ServiceProbe {
        protocol: "http/1.1".to_owned(),
        handshake_ms,
        rtt_ms,
        transport: "https".to_owned(),
        status,
    })
}

/// Converts a hyper response header map into the wire header list, dropping
/// hop-by-hop and framing fields (the local listener owns downstream framing).
pub fn response_headers(headers: &hyper::HeaderMap) -> r9842_wire::Headers {
    let mut out = r9842_wire::Headers::with_capacity(headers.len());
    for name in headers.keys() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "content-length"
        ) {
            continue;
        }
        for value in headers.get_all(name).iter() {
            if let Ok(text) = value.to_str() {
                out.push_header(r9842_wire::Header::new(name.as_str(), text));
            }
        }
    }
    out
}
