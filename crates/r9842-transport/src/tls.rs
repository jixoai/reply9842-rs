//! TCP + TLS transport with ALPN `reply9842/3`.
//!
//! Clients verify server certificates against the public WebPKI roots by
//! default. [`TlsConnector::insecure`] disables certificate validation and must
//! be chosen explicitly for self-signed deployments or loopback debugging.
//!
//! Every `connect`/`accept` performs the TLS handshake with a deadline and
//! verifies that ALPN selected [`ALPN`].
//!
//! # TLS over existing streams
//!
//! [`TlsConnector::connect_over`] runs the handshake over any
//! `AsyncRead + AsyncWrite` stream. This is how proxy tunnels (see
//! [`TlsConnector::connect_via_proxy`]) and source-bound sockets (see
//! [`TlsConnector::connect_bound`]) are combined with TLS. All entry points
//! keep the post-handshake ALPN check.
//!
//! # Deadlines
//!
//! [`TlsConnector::connect`] bounds the TCP connect (default 5 s) and the TLS
//! handshake (default 5 s) separately. [`TlsConnector::connect_host`] puts DNS
//! resolution, TCP connect and the TLS handshake under one deadline. The
//! `SocketAddr` entry point deliberately leaves DNS to the caller.

use std::io::{self, BufReader};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, ToSocketAddrs, lookup_host};
use tokio::time::timeout;
use tokio_rustls::{client, server};

use crate::error::TransportError;
use crate::verifier::{InsecureServerCertVerifier, crypto_provider};
use crate::{ALPN, ALPN_STR, DEFAULT_CONNECT_TIMEOUT, DEFAULT_HANDSHAKE_TIMEOUT};

/// Client-side TLS stream over a raw stream `S` (a TCP stream by default).
pub type ClientTlsStream<S = TcpStream> = client::TlsStream<S>;

/// Server-side TLS stream over TCP.
pub type ServerTlsStream = server::TlsStream<TcpStream>;

/// Builds the rustls client configuration used by this crate.
fn client_config(
    roots: RootCertStore,
    insecure: bool,
) -> Result<Arc<ClientConfig>, TransportError> {
    let provider = crypto_provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(config_error)?;
    let mut config = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureServerCertVerifier::new(provider)))
            .with_no_client_auth()
    } else {
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(Arc::new(config))
}

/// Builds a rustls client configuration for a plain HTTPS upstream
/// (non-tunnel), advertising ALPN `http/1.1`.
///
/// The tunnel connector (`reply9842/3`) cannot be reused for service-direct
/// routes: the upstream edge terminates normal HTTPS, so the ALPN list and the
/// post-handshake ALPN check differ.
pub fn https_client_config(insecure: bool) -> Result<Arc<ClientConfig>, TransportError> {
    let provider = crypto_provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(config_error)?;
    let mut config = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureServerCertVerifier::new(provider)))
            .with_no_client_auth()
    } else {
        builder
            .with_root_certificates(webpki_root_store())
            .with_no_client_auth()
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Builds a rustls client configuration for an `https://` proxy endpoint.
///
/// Unlike the tunnel and ordinary HTTPS configs this does not pin an ALPN
/// protocol: an HTTPS proxy is a TCP TLS endpoint that accepts CONNECT for any
/// HTTP version; leaving ALPN empty avoids mis-negotiating a connection the
/// proxy intends to use for HTTP/1.
#[cfg(feature = "proxy-dial")]
pub fn proxy_client_config(insecure: bool) -> Result<Arc<ClientConfig>, TransportError> {
    let provider = crypto_provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(config_error)?;
    let mut config = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureServerCertVerifier::new(provider)))
            .with_no_client_auth()
    } else {
        builder
            .with_root_certificates(webpki_root_store())
            .with_no_client_auth()
    };
    config.alpn_protocols = Vec::new();
    Ok(Arc::new(config))
}

fn config_error(err: rustls::Error) -> TransportError {
    TransportError::config(err.to_string())
}

pub(crate) fn webpki_root_store() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

pub(crate) fn load_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, TransportError> {
    let mut reader = BufReader::new(pem);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| TransportError::config(format!("invalid certificate PEM: {err}")))?;
    if certs.is_empty() {
        return Err(TransportError::config(
            "certificate PEM contains no certificates",
        ));
    }
    Ok(certs)
}

pub(crate) fn load_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, TransportError> {
    let mut reader = BufReader::new(pem);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|err| TransportError::config(format!("invalid private key PEM: {err}")))?
        .ok_or_else(|| TransportError::config("private key PEM contains no private key"))
}

/// Builds a server TLS configuration from PEM-encoded certificate chain and
/// private key, with ALPN pinned to `reply9842/3`.
pub fn build_server_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ServerConfig>, TransportError> {
    build_server_config_with_versions(cert_pem, key_pem, rustls::ALL_VERSIONS)
}

pub(crate) fn build_server_config_with_versions(
    cert_pem: &[u8],
    key_pem: &[u8],
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Result<Arc<ServerConfig>, TransportError> {
    let certs = load_certs(cert_pem)?;
    let key = load_key(key_pem)?;
    let mut config = ServerConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(versions)
        .map_err(config_error)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(config_error)?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(Arc::new(config))
}

fn ensure_alpn(negotiated: Option<&[u8]>) -> Result<(), TransportError> {
    if negotiated == Some(ALPN) {
        Ok(())
    } else {
        Err(TransportError::Alpn {
            negotiated: negotiated.map(|p| String::from_utf8_lossy(p).into_owned()),
            expected: ALPN_STR,
        })
    }
}

fn handshake_error(err: io::Error) -> TransportError {
    let is_tls = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some();
    if is_tls {
        TransportError::Tls { source: err }
    } else {
        TransportError::Io(err)
    }
}

/// Host part of a `host:port` authority, brackets removed for IPv6.
#[cfg(feature = "proxy-dial")]
fn authority_host(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').map(|(host, _)| host).unwrap_or(rest)
    } else {
        authority
            .rsplit_once(':')
            .map(|(host, _)| host)
            .unwrap_or(authority)
    }
}

/// The exact-rule example for the proxy's routing table.
///
/// A target written as an IP literal gets an `IP-CIDR` rule (`IP-CIDR6` for an
/// IPv6 literal — mihomo parses the rule by address family and rejects a v6
/// prefix under `IP-CIDR`); a host name gets a `DOMAIN` rule. A rule placed
/// before `MATCH` overrides whatever broad rule selected a node.
#[cfg(feature = "proxy-dial")]
fn exact_rule(authority: &str) -> String {
    let host = authority_host(authority);
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(_)) => format!("IP-CIDR6,{host}/128,DIRECT"),
        Ok(std::net::IpAddr::V4(_)) => format!("IP-CIDR,{host}/32,DIRECT"),
        Err(_) => format!("DOMAIN,{host},DIRECT"),
    }
}

/// Attributes a post-`CONNECT` handshake failure to the proxy path.
///
/// `CONNECT 200` proves only that the proxy accepted the request — a
/// rule-based router may answer before it has connected upstream. The failure
/// is therefore attributed to the **proxy path** without claiming which cause
/// it was: a node that cannot reach the target, a closed/resetting target
/// port, a handshake that outlasts the deadline because the proxy adds a hop,
/// or an intermediary resetting the flow. The hint lists those causes and the
/// order to verify them (direct dial first).
///
/// Re-attributed: a timeout, an I/O close, and a rustls `InvalidContentType`
/// (the tunnel carried something that is not TLS — an HTML error page). A TLS
/// alert, certificate verdict or any other rustls error proves the peer
/// answered with TLS, so those keep [`TransportError::Tls`]; a `Config` error
/// is local misuse. The same timeout on a direct dial stays
/// [`TransportError::Timeout`].
#[cfg(feature = "proxy-dial")]
fn proxy_tunnel_error(authority: &str, error: TransportError) -> TransportError {
    let (phase, timeout, detail, source) = match error {
        TransportError::Timeout { phase, timeout } => (
            phase,
            Some(timeout),
            format!("{phase} timed out after {timeout:?}"),
            None,
        ),
        TransportError::Io(source) => (
            "TLS handshake",
            None,
            format!("the connection closed before any TLS response ({source})"),
            Some(Box::new(source) as Box<dyn std::error::Error + Send + Sync>),
        ),
        // Only a wrong record content type means "this is not TLS at all".
        // Every other `InvalidMessage` (unknown version, missing key exchange,
        // unexpected handshake message, ...) is a fault of a TLS peer, so it
        // stays `Tls`: attributing it to the proxy would be unfounded.
        TransportError::Tls { source }
            if matches!(
                source
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<rustls::Error>()),
                Some(rustls::Error::InvalidMessage(
                    rustls::InvalidMessage::InvalidContentType
                ))
            ) =>
        {
            (
                "TLS handshake",
                None,
                format!("the bytes over the tunnel were not TLS ({source})"),
                Some(Box::new(source) as Box<dyn std::error::Error + Send + Sync>),
            )
        }
        other => return other,
    };
    let rule = exact_rule(authority);
    TransportError::ProxyTunnel {
        target: authority.to_owned(),
        phase,
        timeout,
        message: format!(
            "proxy CONNECT to {authority} succeeded, but no TLS handshake followed ({detail})"
        ),
        hint: format!(
            "CONNECT 200 only says the proxy accepted the request; it does not prove the flow \
             reached the target. Possible causes: the proxy selected a node or path that cannot \
             reach {authority}; the target port is closed or resets connections; the target is \
             slow enough that the proxy's extra hop pushed the handshake past the deadline; or \
             something on the path resets or blocks TLS. Check in this order: (1) dial the same \
             target with a direct route — if that completes, the failure is on the proxy path; \
             (2) look at the router's rule for this target — a broad rule (for example \
             `GEOIP,CN,DIRECT` does not match a target outside mainland China) can fall through \
             to `MATCH` and select a node; put `{rule}` ahead of `MATCH`, or switch to a node \
             that can reach the port; (3) repeat with another node, and compare a direct \
             `openssl s_client` against the same target."
        ),
        source,
    }
}

/// Client-side TLS connector.
pub struct TlsConnector {
    config: Arc<ClientConfig>,
    handshake_timeout: Duration,
    connect_timeout: Duration,
}

impl TlsConnector {
    /// Verifies the server against the built-in WebPKI roots.
    pub fn verified() -> Result<Self, TransportError> {
        Self::build(webpki_root_store(), false)
    }

    /// Disables server certificate verification.
    ///
    /// This must only be used for self-signed deployments or loopback
    /// debugging. The TLS signature check still runs, but no certificate or
    /// hostname validation is performed.
    pub fn insecure() -> Result<Self, TransportError> {
        Self::build(RootCertStore::empty(), true)
    }

    /// Verifies the server against a caller-provided root store (for a private
    /// CA, for example).
    pub fn with_root_certificates(roots: RootCertStore) -> Result<Self, TransportError> {
        Self::build(roots, false)
    }

    /// Wraps an existing rustls client configuration.
    ///
    /// The configuration must advertise [`ALPN`]; this is checked here so that
    /// a custom verifier or client-auth configuration cannot silently drop the
    /// protocol identifier. The negotiated protocol is still checked after
    /// every handshake.
    pub fn from_config(config: Arc<ClientConfig>) -> Result<Self, TransportError> {
        if !config
            .alpn_protocols
            .iter()
            .any(|protocol| protocol.as_slice() == ALPN)
        {
            return Err(TransportError::config(format!(
                "client config must advertise the required ALPN protocol {ALPN_STR}"
            )));
        }
        Ok(Self {
            config,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        })
    }

    fn build(roots: RootCertStore, insecure: bool) -> Result<Self, TransportError> {
        Self::from_config(client_config(roots, insecure)?)
    }

    /// Overrides the TLS handshake deadline (default 5 s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Overrides the TCP connect deadline (default 5 s).
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// The underlying rustls configuration.
    pub fn config(&self) -> &Arc<ClientConfig> {
        &self.config
    }

    /// Connects to `addr` and completes a TLS handshake.
    ///
    /// `server_name` is used both as the SNI value and as the name checked
    /// against the server certificate. It is always explicit: when dialing an
    /// IP address, the caller must still supply the name the certificate is
    /// valid for.
    ///
    /// DNS resolution is the caller's responsibility. The TCP connect is
    /// bounded by [`Self::with_connect_timeout`] and the handshake by
    /// [`Self::with_handshake_timeout`]. Use [`Self::connect_host`] when DNS
    /// must share the deadline.
    pub async fn connect(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<ClientTlsStream, TransportError> {
        let tcp = timeout(self.connect_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| TransportError::Timeout {
                phase: "TCP connect",
                timeout: self.connect_timeout,
            })?
            .map_err(|source| TransportError::Connect { addr, source })?;
        tcp.set_nodelay(true)?;
        self.connect_over(tcp, server_name).await
    }

    /// Resolves `host`, connects to one of its addresses and completes a TLS
    /// handshake within a single deadline.
    ///
    /// DNS resolution, every TCP connect attempt and the TLS handshake share
    /// the handshake deadline (default 5 s). Addresses are tried in resolver
    /// order; the last error is returned when all of them fail.
    pub async fn connect_host(
        &self,
        host: &str,
        port: u16,
        server_name: &str,
    ) -> Result<ClientTlsStream, TransportError> {
        if port == 0 {
            return Err(TransportError::config("remote port must not be zero"));
        }
        let deadline = self.handshake_timeout;
        let dial = async {
            let addresses: Vec<SocketAddr> = lookup_host((host, port))
                .await
                .map_err(|source| TransportError::Dns {
                    host: host.to_owned(),
                    port,
                    source,
                })?
                .collect();
            let mut last_error = None;
            for addr in addresses {
                let attempt = async {
                    let tcp = TcpStream::connect(addr)
                        .await
                        .map_err(|source| TransportError::Connect { addr, source })?;
                    tcp.set_nodelay(true)?;
                    self.connect_over(tcp, server_name).await
                };
                match attempt.await {
                    Ok(stream) => return Ok(stream),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(last_error.unwrap_or_else(|| TransportError::Dns {
                host: host.to_owned(),
                port,
                source: io::Error::new(io::ErrorKind::NotFound, "host resolved to no addresses"),
            }))
        };
        timeout(deadline, dial)
            .await
            .map_err(|_| TransportError::Timeout {
                phase: "TCP connect + TLS handshake",
                timeout: deadline,
            })?
    }

    /// Completes a TLS handshake over an already-connected stream.
    ///
    /// Use this for proxy tunnels, source-bound sockets or any other
    /// `AsyncRead + AsyncWrite` transport. The handshake is bounded by the
    /// configured handshake deadline and the negotiated ALPN is checked
    /// afterwards; the stream is not otherwise modified (in particular, the
    /// caller keeps responsibility for `TCP_NODELAY` on its own socket).
    pub async fn connect_over<S>(
        &self,
        stream: S,
        server_name: &str,
    ) -> Result<ClientTlsStream<S>, TransportError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let server_name = ServerName::try_from(server_name.to_owned())
            .map_err(|err| TransportError::config(format!("invalid server name: {err}")))?;
        let connector = tokio_rustls::TlsConnector::from(self.config.clone());
        let stream = timeout(
            self.handshake_timeout,
            connector.connect(server_name, stream),
        )
        .await
        .map_err(|_| TransportError::Timeout {
            phase: "TLS handshake",
            timeout: self.handshake_timeout,
        })?
        .map_err(handshake_error)?;
        ensure_alpn(stream.get_ref().1.alpn_protocol())?;
        Ok(stream)
    }

    /// Dials `target` through `proxy` and completes a TLS handshake.
    ///
    /// The proxy dial uses [`DEFAULT_PROXY_DIAL_TIMEOUT`](crate::proxy::DEFAULT_PROXY_DIAL_TIMEOUT);
    /// the handshake then uses this connector's handshake deadline.
    ///
    /// A handshake that fails after the proxy accepted `CONNECT` is reported
    /// as [`TransportError::ProxyTunnel`] with a multi-cause explanation;
    /// failures of the `CONNECT` exchange itself are [`TransportError::Proxy`].
    /// Neither is reported as a TLS or timeout error of the target, because
    /// `CONNECT 200` does not prove the proxy reached it.
    #[cfg(feature = "proxy-dial")]
    pub async fn connect_via_proxy(
        &self,
        proxy: &crate::proxy::ProxySpec,
        target: SocketAddr,
        server_name: &str,
    ) -> Result<ClientTlsStream<crate::proxy::ProxyStream>, TransportError> {
        let authority = target.to_string();
        let stream = crate::proxy::dial_via_proxy(proxy, target).await?;
        self.connect_over(stream, server_name)
            .await
            .map_err(|error| proxy_tunnel_error(&authority, error))
    }

    /// Dials a `host:port` authority through `proxy` (remote DNS) and completes
    /// a TLS handshake.
    ///
    /// The authority is sent to the proxy verbatim after strict validation; no
    /// local DNS resolution happens for the target. A handshake that fails
    /// after the proxy accepted `CONNECT` is reported as
    /// [`TransportError::ProxyTunnel`]; see [`Self::connect_via_proxy`].
    #[cfg(feature = "proxy-dial")]
    pub async fn connect_via_proxy_authority(
        &self,
        proxy: &crate::proxy::ProxySpec,
        authority: &str,
        server_name: &str,
    ) -> Result<ClientTlsStream<crate::proxy::ProxyStream>, TransportError> {
        let stream = crate::proxy::dial_via_proxy_authority_with_timeout(
            proxy,
            authority,
            crate::proxy::DEFAULT_PROXY_DIAL_TIMEOUT,
        )
        .await?;
        self.connect_over(stream, server_name)
            .await
            .map_err(|error| proxy_tunnel_error(authority, error))
    }

    /// Connects to `remote` through a source-bound socket and completes a TLS
    /// handshake.
    ///
    /// The TCP connect uses this connector's connect deadline; the handshake
    /// uses the handshake deadline.
    #[cfg(feature = "bind-source")]
    pub async fn connect_bound(
        &self,
        remote: SocketAddr,
        source: crate::source::SourceBinding,
        server_name: &str,
    ) -> Result<ClientTlsStream, TransportError> {
        let tcp = crate::source::connect_tcp(remote, source, self.connect_timeout).await?;
        self.connect_over(tcp, server_name).await
    }
}

/// Server-side TLS acceptor built from PEM certificate and key.
#[derive(Clone)]
pub struct TlsAcceptor {
    acceptor: tokio_rustls::TlsAcceptor,
    handshake_timeout: Duration,
}

impl TlsAcceptor {
    /// Builds an acceptor from a PEM certificate chain and private key.
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, TransportError> {
        let config = build_server_config(cert_pem, key_pem)?;
        Ok(Self::from_config(config))
    }

    /// Wraps an existing rustls server configuration.
    ///
    /// The configuration is expected to advertise [`ALPN`]; the
    /// negotiated protocol is checked after every handshake regardless.
    pub fn from_config(config: Arc<ServerConfig>) -> Self {
        Self {
            acceptor: tokio_rustls::TlsAcceptor::from(config),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        }
    }

    /// Overrides the handshake deadline (default 5 s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Completes the server side of a TLS handshake over an accepted socket.
    ///
    /// `TCP_NODELAY` is enabled before the handshake, matching
    /// [`TlsListener::accept_tcp`], so small protocol frames are not delayed by
    /// Nagle's algorithm.
    pub async fn accept_stream(&self, tcp: TcpStream) -> Result<ServerTlsStream, TransportError> {
        tcp.set_nodelay(true)?;
        let stream = timeout(self.handshake_timeout, self.acceptor.accept(tcp))
            .await
            .map_err(|_| TransportError::Timeout {
                phase: "TLS handshake",
                timeout: self.handshake_timeout,
            })?
            .map_err(handshake_error)?;
        ensure_alpn(stream.get_ref().1.alpn_protocol())?;
        Ok(stream)
    }

    /// Alias for [`Self::accept_stream`].
    pub async fn accept(&self, tcp: TcpStream) -> Result<ServerTlsStream, TransportError> {
        self.accept_stream(tcp).await
    }
}

/// TCP listener with a TLS acceptor attached.
///
/// [`TlsListener::accept`] performs the handshake inline, so a peer that
/// connects but never sends a ClientHello can delay the accept loop for up to
/// the handshake timeout. Servers **must** accept TCP connections with
/// [`TlsListener::accept_tcp`] and spawn [`TlsListener::accept_stream`] for
/// each connection instead; a `Semaphore` can bound concurrent handshakes.
pub struct TlsListener {
    listener: TcpListener,
    acceptor: TlsAcceptor,
}

impl TlsListener {
    /// Binds `addr` and builds the acceptor from PEM certificate and key.
    pub async fn bind(
        addr: impl ToSocketAddrs,
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<Self, TransportError> {
        let acceptor = TlsAcceptor::from_pem(cert_pem, key_pem)?;
        let listener = TcpListener::bind(addr).await?;
        Ok(Self { listener, acceptor })
    }

    /// Accepts one TCP connection without running a TLS handshake.
    ///
    /// `TCP_NODELAY` is already enabled on the returned socket. Spawn
    /// [`Self::accept_stream`] (or [`TlsAcceptor::accept_stream`] on a cloned
    /// acceptor) for each returned stream so one slow peer cannot stall the
    /// accept loop:
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use r9842_transport::tls::TlsListener;
    /// # async fn serve(listener: Arc<TlsListener>) -> std::io::Result<()> {
    /// loop {
    ///     let (tcp, peer) = listener.accept_tcp().await?;
    ///     let listener = listener.clone();
    ///     tokio::spawn(async move {
    ///         let _handshake = listener.accept_stream(tcp).await;
    ///         // session handling for `peer` ...
    ///         # let _ = peer;
    ///     });
    /// }
    /// # }
    /// ```
    pub async fn accept_tcp(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let (tcp, peer) = self.listener.accept().await?;
        tcp.set_nodelay(true)?;
        Ok((tcp, peer))
    }

    /// Completes a TLS handshake over a socket returned by
    /// [`Self::accept_tcp`].
    pub async fn accept_stream(&self, tcp: TcpStream) -> Result<ServerTlsStream, TransportError> {
        self.acceptor.accept_stream(tcp).await
    }

    /// Accepts one TCP connection and completes its TLS handshake inline.
    ///
    /// This is a convenience for single-connection tests and tools. In a
    /// server accept loop it serializes handshakes; prefer
    /// [`Self::accept_tcp`] plus a spawned [`Self::accept_stream`]. A failed
    /// handshake does not close the listener: the next call can accept again.
    pub async fn accept(&self) -> Result<(ServerTlsStream, SocketAddr), TransportError> {
        let (tcp, peer) = self.accept_tcp().await?;
        let stream = self.accept_stream(tcp).await?;
        Ok((stream, peer))
    }

    /// Local address the listener is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Overrides the handshake deadline (default 5 s).
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.acceptor = self.acceptor.with_handshake_timeout(timeout);
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

    use super::*;

    #[derive(Debug)]
    struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

    impl ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    fn no_verify_config(alpn: Option<&[u8]>) -> Arc<ClientConfig> {
        let provider = crypto_provider();
        let mut config = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(rustls::ALL_VERSIONS)
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
            .with_no_client_auth();
        if let Some(alpn) = alpn {
            config.alpn_protocols = vec![alpn.to_vec()];
        }
        Arc::new(config)
    }

    fn test_cert() -> (String, String) {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        (cert.pem(), key_pair.serialize_pem())
    }

    #[tokio::test]
    async fn server_rejects_wrong_alpn() {
        let (cert_pem, key_pem) = test_cert();
        let listener = TlsListener::bind("127.0.0.1:0", cert_pem.as_bytes(), key_pem.as_bytes())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(no_verify_config(Some(b"reply9842/2")));
        let result = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await;

        assert!(result.is_err(), "wrong ALPN must fail the handshake");
        assert!(
            server.await.unwrap().is_err(),
            "server must not accept a wrong ALPN"
        );
    }

    #[tokio::test]
    async fn server_enforces_alpn_when_client_offers_none() {
        let (cert_pem, key_pem) = test_cert();
        let listener = TlsListener::bind("127.0.0.1:0", cert_pem.as_bytes(), key_pem.as_bytes())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(no_verify_config(None));
        // rustls completes this TLS 1.3 handshake without ALPN; our server-side
        // post-handshake check must still refuse the connection.
        let client = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await;
        assert!(client.is_ok(), "handshake itself succeeds without ALPN");
        assert!(matches!(
            server.await.unwrap(),
            Err(TransportError::Alpn {
                negotiated: None,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn from_config_requires_alpn() {
        let config = no_verify_config(None);
        assert!(matches!(
            TlsConnector::from_config(config),
            Err(TransportError::Config { .. })
        ));
    }

    /// The classifier's boundary, pinned without a socket.
    ///
    /// Two mutations that used to leave the suite green now fail:
    ///
    ///  * widening `InvalidContentType` back to `InvalidMessage` re-attributes
    ///    a server's *TLS* fault (`UnknownProtocolVersion`, …) to the proxy;
    ///  * forcing the not-TLS check off keeps a 403 interception page as a
    ///    `Tls` error, which reads as a certificate problem.
    #[cfg(feature = "proxy-dial")]
    #[test]
    fn only_non_tls_bytes_are_re_attributed_from_a_tls_error() {
        fn shape(rustls_error: rustls::Error) -> &'static str {
            let source = io::Error::other(rustls_error);
            match proxy_tunnel_error("127.0.0.1:443", TransportError::Tls { source }) {
                TransportError::ProxyTunnel { .. } => "proxy",
                TransportError::Tls { .. } => "tls",
                _ => "other",
            }
        }

        // A record whose content type is not TLS at all: an HTML error page.
        assert_eq!(
            shape(rustls::Error::InvalidMessage(
                rustls::InvalidMessage::InvalidContentType
            )),
            "proxy"
        );

        // Every other rustls error proves a TLS peer answered.
        for error in [
            rustls::Error::InvalidMessage(rustls::InvalidMessage::UnknownProtocolVersion),
            rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidServerName),
            rustls::Error::InvalidMessage(rustls::InvalidMessage::MissingKeyExchange),
            rustls::Error::InvalidMessage(rustls::InvalidMessage::NoSignatureSchemes),
            rustls::Error::InvalidMessage(rustls::InvalidMessage::UnexpectedMessage("x")),
            rustls::Error::AlertReceived(rustls::AlertDescription::HandshakeFailure),
            rustls::Error::InvalidCertificate(rustls::CertificateError::Expired),
        ] {
            assert_eq!(
                shape(error.clone()),
                "tls",
                "{error:?} came from a TLS peer, so it is not the proxy's fault"
            );
        }
    }

    /// The advice's rule form follows the authority's address family.
    #[cfg(feature = "proxy-dial")]
    #[test]
    fn the_advice_rule_matches_the_authority_family() {
        assert_eq!(
            exact_rule("198.51.100.10:28443"),
            "IP-CIDR,198.51.100.10/32,DIRECT"
        );
        assert_eq!(exact_rule("[::1]:28443"), "IP-CIDR6,::1/128,DIRECT");
        assert_eq!(
            exact_rule("tunnel.example.com:28443"),
            "DOMAIN,tunnel.example.com,DIRECT"
        );
    }
}
