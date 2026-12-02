//! TCP + TLS transport with ALPN `reply9842/3`.
//!
//! Clients verify server certificates against the public WebPKI roots by
//! default. [`TlsConnector::insecure`] disables certificate validation and must
//! be chosen explicitly for self-signed deployments or loopback debugging.
//!
//! Every `connect`/`accept` performs the TLS handshake with a deadline and
//! verifies that ALPN selected [`ALPN`].

use std::io::{self, BufReader};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};
use tokio::time::timeout;
use tokio_rustls::{client, server};

use crate::error::TransportError;
use crate::verifier::{InsecureServerCertVerifier, crypto_provider};
use crate::{ALPN, ALPN_STR, DEFAULT_HANDSHAKE_TIMEOUT};

/// Client-side TLS stream over TCP.
pub type ClientTlsStream = client::TlsStream<TcpStream>;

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

/// Client-side TLS connector.
pub struct TlsConnector {
    config: Arc<ClientConfig>,
    handshake_timeout: Duration,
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
    pub async fn connect(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<ClientTlsStream, TransportError> {
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|source| TransportError::Connect { addr, source })?;
        tcp.set_nodelay(true)?;
        let server_name = ServerName::try_from(server_name.to_owned())
            .map_err(|err| TransportError::config(format!("invalid server name: {err}")))?;
        let connector = tokio_rustls::TlsConnector::from(self.config.clone());
        let stream = timeout(self.handshake_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| TransportError::Timeout {
                phase: "TLS handshake",
                timeout: self.handshake_timeout,
            })?
            .map_err(handshake_error)?;
        ensure_alpn(stream.get_ref().1.alpn_protocol())?;
        Ok(stream)
    }
}

/// Server-side TLS acceptor built from PEM certificate and key.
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
    pub async fn accept(&self, tcp: TcpStream) -> Result<ServerTlsStream, TransportError> {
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
}

/// TCP listener that only yields fully handshaken TLS streams.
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

    /// Accepts one TCP connection and completes its TLS handshake.
    pub async fn accept(&self) -> Result<(ServerTlsStream, SocketAddr), TransportError> {
        let (tcp, peer) = self.listener.accept().await?;
        tcp.set_nodelay(true)?;
        let stream = self.acceptor.accept(tcp).await?;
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
}
