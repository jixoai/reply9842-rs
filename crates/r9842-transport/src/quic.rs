//! QUIC transport with ALPN `reply9842/3` (feature `quic`).
//!
//! One QUIC connection may carry many bidirectional streams; wire v3 treats
//! each stream as one session (one `HELLO`/`HELLO_ACK` exchange). This module
//! exposes both levels:
//!
//! - [`QuicDialer::dial`] returns a [`QuicStream`] for a single session.
//! - [`QuicDialer::connect`] and [`QuicListener::accept_connection`] return a
//!   [`QuicConnection`] that can open or accept more sessions.
//! - [`QuicListener::accept`] returns a [`QuicStream`] for the first session on
//!   a newly accepted connection.
//!
//! Connection parameters follow wire v3 §9: a 5 s handshake deadline, a 120 s
//! idle timeout and a 30 s keepalive interval. Opening or accepting a session
//! stream is additionally bounded by [`DEFAULT_SESSION_TIMEOUT`] (5 s) so a
//! peer cannot stall stream setup forever.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use quinn::crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig};
use quinn::{Endpoint, IdleTimeout, TransportConfig, VarInt};
use rustls::RootCertStore;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::timeout;

use crate::error::TransportError;
use crate::tls::{build_server_config_with_versions, webpki_root_store};
use crate::verifier::{InsecureServerCertVerifier, crypto_provider};
use crate::{ALPN, ALPN_STR, DEFAULT_HANDSHAKE_TIMEOUT};

/// QUIC connection idle timeout (wire v3 §9).
pub const DEFAULT_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// QUIC keepalive interval (wire v3 §9).
pub const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Default deadline for opening or accepting one session stream.
pub const DEFAULT_SESSION_TIMEOUT: Duration = DEFAULT_HANDSHAKE_TIMEOUT;

fn transport_config() -> Result<Arc<TransportConfig>, TransportError> {
    let mut transport = TransportConfig::default();
    let idle = IdleTimeout::try_from(DEFAULT_MAX_IDLE_TIMEOUT)
        .map_err(|_| TransportError::config("QUIC idle timeout is out of range"))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(DEFAULT_KEEPALIVE_INTERVAL));
    Ok(Arc::new(transport))
}

fn client_config(
    roots: RootCertStore,
    insecure: bool,
) -> Result<quinn::ClientConfig, TransportError> {
    let provider = crypto_provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| TransportError::config(err.to_string()))?;
    let mut tls = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureServerCertVerifier::new(provider)))
            .with_no_client_auth()
    } else {
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicClientConfig::try_from(tls)
        .map_err(|err| TransportError::config(format!("QUIC client TLS config: {err}")))?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport_config()?);
    Ok(config)
}

fn server_config(cert_pem: &[u8], key_pem: &[u8]) -> Result<quinn::ServerConfig, TransportError> {
    let tls = build_server_config_with_versions(cert_pem, key_pem, &[&rustls::version::TLS13])?;
    let crypto = QuicServerConfig::try_from(tls)
        .map_err(|err| TransportError::config(format!("QUIC server TLS config: {err}")))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(transport_config()?);
    Ok(config)
}

fn quic_error(err: impl std::error::Error + Send + Sync + 'static) -> TransportError {
    TransportError::quic_with_source(err)
}

fn negotiated_alpn(connection: &quinn::Connection) -> Option<Vec<u8>> {
    connection
        .handshake_data()
        .and_then(|data| data.downcast::<HandshakeData>().ok())
        .and_then(|data| data.protocol)
}

fn ensure_alpn(connection: &quinn::Connection) -> Result<(), TransportError> {
    let negotiated = negotiated_alpn(connection);
    if negotiated.as_deref() == Some(ALPN) {
        Ok(())
    } else {
        Err(TransportError::Alpn {
            negotiated: negotiated.map(|p| String::from_utf8_lossy(&p).into_owned()),
            expected: ALPN_STR,
        })
    }
}

struct ConnectionInner {
    // Keeps the UDP socket and endpoint driver alive for the lifetime of every
    // stream derived from this connection.
    _endpoint: Endpoint,
    connection: quinn::Connection,
}

/// A QUIC connection that can host multiple session streams.
#[derive(Clone)]
pub struct QuicConnection {
    inner: Arc<ConnectionInner>,
}

impl QuicConnection {
    fn new(endpoint: Endpoint, connection: quinn::Connection) -> Self {
        Self {
            inner: Arc::new(ConnectionInner {
                _endpoint: endpoint,
                connection,
            }),
        }
    }

    /// Peer UDP address.
    pub fn remote_address(&self) -> SocketAddr {
        self.inner.connection.remote_address()
    }

    /// The local UDP address this connection's socket is bound to.
    ///
    /// This is the endpoint's own socket address, not quinn's
    /// `Connection::local_ip` — that one returns `None` for client
    /// connections by design, so it cannot report a source binding. A
    /// connection made through [`QuicDialer::connect`] reports the wildcard
    /// address (`0.0.0.0:<port>` / `[::]:<port>`); one made through
    /// [`QuicDialer::connect_bound`] reports the bound IP, which is what lets a
    /// caller prove that source binding took effect.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner._endpoint.local_addr()
    }

    /// ALPN protocol selected during the handshake, if any.
    pub fn negotiated_alpn(&self) -> Option<Vec<u8>> {
        negotiated_alpn(&self.inner.connection)
    }

    /// Opens a new bidirectional stream for one session.
    ///
    /// Bounded by [`DEFAULT_SESSION_TIMEOUT`] (5 s) so a peer that exhausts its
    /// stream limit cannot stall the caller forever. Use
    /// [`Self::open_session_with_timeout`] for another deadline.
    pub async fn open_session(&self) -> Result<QuicStream, TransportError> {
        self.open_session_with_timeout(DEFAULT_SESSION_TIMEOUT)
            .await
    }

    /// Opens a new bidirectional stream with an explicit deadline.
    pub async fn open_session_with_timeout(
        &self,
        deadline: Duration,
    ) -> Result<QuicStream, TransportError> {
        let (send, recv) = tokio::time::timeout(deadline, self.inner.connection.open_bi())
            .await
            .map_err(|_| TransportError::Timeout {
                phase: "QUIC stream open",
                timeout: deadline,
            })?
            .map_err(quic_error)?;
        Ok(QuicStream {
            send,
            recv,
            connection: self.clone(),
        })
    }

    /// Accepts the next bidirectional stream opened by the peer.
    ///
    /// Bounded by [`DEFAULT_SESSION_TIMEOUT`] (5 s). Use
    /// [`Self::accept_session_with_timeout`] for another deadline.
    pub async fn accept_session(&self) -> Result<QuicStream, TransportError> {
        self.accept_session_with_timeout(DEFAULT_SESSION_TIMEOUT)
            .await
    }

    /// Accepts the next bidirectional stream with an explicit deadline.
    pub async fn accept_session_with_timeout(
        &self,
        deadline: Duration,
    ) -> Result<QuicStream, TransportError> {
        let (send, recv) = tokio::time::timeout(deadline, self.inner.connection.accept_bi())
            .await
            .map_err(|_| TransportError::Timeout {
                phase: "QUIC stream accept",
                timeout: deadline,
            })?
            .map_err(quic_error)?;
        Ok(QuicStream {
            send,
            recv,
            connection: self.clone(),
        })
    }

    /// Closes the connection with application error code 0.
    pub fn close(&self, reason: &[u8]) {
        self.inner.connection.close(VarInt::from_u32(0), reason);
    }
}

/// One bidirectional QUIC stream, treated as one wire-v3 session.
///
/// The value owns a handle to its [`QuicConnection`], so it stays usable even
/// if the dialer or listener is dropped.
pub struct QuicStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    connection: QuicConnection,
}

impl QuicStream {
    /// The connection hosting this stream.
    pub fn connection(&self) -> &QuicConnection {
        &self.connection
    }
}

impl AsyncRead for QuicStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
    }
}

/// Client-side QUIC dialer.
pub struct QuicDialer {
    config: quinn::ClientConfig,
    handshake_timeout: Duration,
}

impl QuicDialer {
    /// Verifies the server against the built-in WebPKI roots.
    pub fn verified() -> Result<Self, TransportError> {
        Self::build(webpki_root_store(), false)
    }

    /// Disables server certificate verification.
    ///
    /// This must only be used for self-signed deployments or loopback
    /// debugging.
    pub fn insecure() -> Result<Self, TransportError> {
        Self::build(RootCertStore::empty(), true)
    }

    /// Verifies the server against a caller-provided root store.
    pub fn with_root_certificates(roots: RootCertStore) -> Result<Self, TransportError> {
        Self::build(roots, false)
    }

    fn build(roots: RootCertStore, insecure: bool) -> Result<Self, TransportError> {
        Ok(Self {
            config: client_config(roots, insecure)?,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        })
    }

    /// Overrides the handshake deadline (default 5 s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Connects to `addr` and completes the QUIC handshake.
    ///
    /// The local UDP socket is bound to the wildcard address of `addr`'s
    /// family, so the kernel picks the source address and quinn reports
    /// [`QuicConnection::local_ip`] as `None`. Use
    /// [`Self::connect_bound`] when the source address must be fixed.
    pub async fn connect(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<QuicConnection, TransportError> {
        self.connect_from(addr, server_name, None).await
    }

    /// Connects to `addr` with the local UDP socket bound to `local`.
    ///
    /// # Why this exists (same reason as `Dialer.LocalAddr` in the Go
    /// reference, `internal/transport/tunnel.go`)
    ///
    /// A proxy in TUN global mode takes over the IPv4 routes
    /// (`0.0.0.0/1` + `128.0.0.0/1` → utun), so even traffic to the tunnel
    /// server is routed into the proxy. The proxy has no correct direct rule
    /// for a non-standard port such as 28443, cuts the handshake mid-way, and
    /// the client only sees a connection failure — it looks like the server
    /// died, while the local network was hijacked. Binding the socket to the
    /// physical NIC's real IP makes the kernel use that NIC's own ARP/route
    /// instead of the TUN route.
    ///
    /// QUIC is UDP, so unlike TCP there is no `TcpSocket::bind`: the equivalent
    /// is a UDP socket bound to `local:0`, which is exactly what
    /// [`Endpoint::client`] does with the address it is given. The Go
    /// reference does the same (`net.ListenUDP` + `quic.Dial`).
    ///
    /// The address family of `local` must match `addr`; a mismatch is rejected
    /// before any socket is created
    /// ([`TransportError::SourceFamilyMismatch`]). A bind failure keeps the
    /// requested local address ([`TransportError::Bind`]) so it is visible in
    /// the error instead of surfacing as an opaque handshake failure.
    pub async fn connect_bound(
        &self,
        local: IpAddr,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<QuicConnection, TransportError> {
        self.connect_from(addr, server_name, Some(local)).await
    }

    async fn connect_from(
        &self,
        addr: SocketAddr,
        server_name: &str,
        local: Option<IpAddr>,
    ) -> Result<QuicConnection, TransportError> {
        let bind_addr = match local {
            Some(ip) => {
                if ip.is_ipv4() != addr.is_ipv4() {
                    return Err(TransportError::SourceFamilyMismatch {
                        local: ip,
                        remote: addr,
                    });
                }
                SocketAddr::new(ip, 0)
            }
            None => match addr {
                SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            },
        };
        let mut endpoint = Endpoint::client(bind_addr).map_err(|source| TransportError::Bind {
            addr: bind_addr,
            source,
        })?;
        endpoint.set_default_client_config(self.config.clone());
        let connecting = endpoint.connect(addr, server_name).map_err(quic_error)?;
        let connection = match timeout(self.handshake_timeout, connecting).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(err)) => {
                endpoint.close(VarInt::from_u32(0), b"handshake failed");
                return Err(quic_error(err));
            }
            Err(_) => {
                endpoint.close(VarInt::from_u32(0), b"handshake timeout");
                return Err(TransportError::Timeout {
                    phase: "QUIC handshake",
                    timeout: self.handshake_timeout,
                });
            }
        };
        if let Err(err) = ensure_alpn(&connection) {
            connection.close(VarInt::from_u32(0), b"ALPN mismatch");
            return Err(err);
        }
        Ok(QuicConnection::new(endpoint, connection))
    }

    /// Connects and opens the first session stream.
    pub async fn dial(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<QuicStream, TransportError> {
        self.connect(addr, server_name).await?.open_session().await
    }
}

/// QUIC listener that yields sessions.
pub struct QuicListener {
    endpoint: Endpoint,
    handshake_timeout: Duration,
}

impl QuicListener {
    /// Binds a UDP endpoint and builds the server configuration from PEM
    /// certificate and key.
    pub fn bind(addr: SocketAddr, cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TransportError> {
        let config = server_config(cert_pem, key_pem)?;
        let endpoint = Endpoint::server(config, addr)?;
        Ok(Self {
            endpoint,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        })
    }

    /// Local UDP address the listener is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Overrides the handshake deadline (default 5 s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Accepts the next connection and completes its handshake.
    pub async fn accept_connection(&self) -> Result<QuicConnection, TransportError> {
        let incoming = self.endpoint.accept().await.ok_or_else(|| {
            TransportError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "QUIC endpoint is closed",
            ))
        })?;
        let connecting = incoming.accept().map_err(quic_error)?;
        let connection = match timeout(self.handshake_timeout, connecting).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(err)) => return Err(quic_error(err)),
            Err(_) => {
                return Err(TransportError::Timeout {
                    phase: "QUIC handshake",
                    timeout: self.handshake_timeout,
                });
            }
        };
        if let Err(err) = ensure_alpn(&connection) {
            connection.close(VarInt::from_u32(0), b"ALPN mismatch");
            return Err(err);
        }
        Ok(QuicConnection::new(self.endpoint.clone(), connection))
    }

    /// Accepts the next connection and its first session stream.
    ///
    /// The handshake is bounded by the handshake deadline and the first stream
    /// by [`DEFAULT_SESSION_TIMEOUT`], so this does not wait forever on a peer
    /// that connects but never opens a stream.
    pub async fn accept(&self) -> Result<QuicStream, TransportError> {
        self.accept_with_timeout(DEFAULT_SESSION_TIMEOUT).await
    }

    /// Accepts the next connection and its first session stream, using
    /// `stream_timeout` for the stream-open wait.
    pub async fn accept_with_timeout(
        &self,
        stream_timeout: Duration,
    ) -> Result<QuicStream, TransportError> {
        self.accept_connection()
            .await?
            .accept_session_with_timeout(stream_timeout)
            .await
    }

    /// Closes the QUIC endpoint and all connections it owns.
    pub fn close(&self) {
        self.endpoint.close(VarInt::from_u32(0), b"listener closed");
    }
}
