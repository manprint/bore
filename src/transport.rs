//! Control-channel endpoint parsing and connection, including optional TLS.
//!
//! The client's `--to` value selects where and how to reach the server's control
//! port:
//!
//! - `https://host[:port]` — TLS (default port 443).
//! - `http://host[:port]` — plain TCP (default port 80).
//! - `host[:port]` — plain TCP (default the control port, [`CONTROL_PORT`]).
//!
//! TLS uses the `ring` crypto provider so static (musl) builds keep working.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{ring, CryptoProvider};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::{CertifiedKey, SingleCertAndKey};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, ServerConfig,
    SignatureScheme,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::{info, warn};

/// The rustls `ring` provider, the single construction point for every TLS
/// and QUIC config. rustls 0.23.48 deprecates `ring::default_provider` only
/// because ring has no post-quantum key exchange; the provider itself is
/// unchanged. Switching to aws-lc-rs is a separate decision (C toolchain on
/// every cross target).
pub fn ring_provider() -> CryptoProvider {
    #[allow(deprecated)]
    ring::default_provider()
}

use crate::client::connect_with_timeout;
use crate::shared::{CONTROL_PORT, NETWORK_TIMEOUT};

/// Failure category for a control connection attempt.  Link supervision uses
/// this typed marker instead of inspecting error strings, so a certificate
/// failure cannot accidentally enter an infinite reconnect loop.
#[derive(Debug)]
pub(crate) enum ConnectFailure {
    /// The TCP connection could not be established or was interrupted.
    Transport,
    /// The TLS handshake timed out or was interrupted by the peer/network.
    TlsTransient,
    /// TLS name verification, certificate parsing or handshake failed.
    Tls,
}

impl std::fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport => f.write_str("control transport failure"),
            Self::TlsTransient => f.write_str("transient control TLS transport failure"),
            Self::Tls => f.write_str("control TLS verification failure"),
        }
    }
}

impl std::error::Error for ConnectFailure {}

/// A control connection: either plain TCP or a TLS stream over TCP.
pub enum ControlStream {
    /// Plain TCP.
    Plain(TcpStream),
    /// TLS over TCP (boxed: the TLS stream is much larger than a bare socket).
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl ControlStream {
    /// Remote address of the underlying TCP socket (the bore server, or the
    /// proxy in front of it).
    pub fn peer_addr(&self) -> io::Result<std::net::SocketAddr> {
        match self {
            ControlStream::Plain(s) => s.peer_addr(),
            ControlStream::Tls(s) => s.get_ref().0.peer_addr(),
        }
    }
}

impl AsyncRead for ControlStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ControlStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            ControlStream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ControlStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            ControlStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            ControlStream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ControlStream::Plain(s) => Pin::new(s).poll_flush(cx),
            ControlStream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ControlStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            ControlStream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            ControlStream::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            ControlStream::Tls(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            ControlStream::Plain(s) => s.is_write_vectored(),
            ControlStream::Tls(s) => s.is_write_vectored(),
        }
    }
}

/// A parsed control endpoint derived from a `--to` value.
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// Host to connect to.
    pub host: String,
    /// Control port to connect to.
    pub port: u16,
    /// Whether the connection must be wrapped in TLS.
    pub tls: bool,
}

/// A fully constructed client TLS configuration owned by one scoped client.
///
/// Link sessions use this type to add a private CA while retaining rustls'
/// normal hostname verification.  Keeping the `Arc<ClientConfig>` behind a
/// crate-visible alias makes it possible for every carrier/redial dial to use
/// the exact same trust policy without introducing global mutable state.
pub(crate) type ClientTlsConfig = Arc<ClientConfig>;

impl Endpoint {
    /// Parse a `--to` value, honouring an optional `http://` / `https://` scheme.
    pub fn parse(to: &str) -> Self {
        let (tls, default_port, rest) = if let Some(rest) = to.strip_prefix("https://") {
            (true, 443, rest)
        } else if let Some(rest) = to.strip_prefix("http://") {
            (false, 80, rest)
        } else {
            (false, CONTROL_PORT, to)
        };
        // Drop any trailing path, e.g. "https://bore.tld/".
        let authority = rest.split('/').next().unwrap_or(rest);

        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() => match port.parse::<u16>() {
                Ok(port) => (host, port),
                Err(_) => (authority, default_port),
            },
            _ => (authority, default_port),
        };
        Endpoint {
            host: host.to_string(),
            port,
            tls,
        }
    }
}

/// Open a control connection to the endpoint.
///
/// `insecure` only applies to TLS endpoints: when set, the server certificate is
/// not verified (useful for self-signed certificates on a private deployment).
pub async fn connect(endpoint: &Endpoint, insecure: bool) -> Result<ControlStream> {
    connect_with_config(endpoint, insecure, None).await
}

/// Open a control connection, optionally using a caller-owned TLS config.
///
/// `tls_config` is consulted only for TLS endpoints.  A supplied config is
/// always a verified config; `insecure` is retained for legacy callers and is
/// ignored when a scoped config is present.
pub(crate) async fn connect_with_config(
    endpoint: &Endpoint,
    insecure: bool,
    tls_config: Option<ClientTlsConfig>,
) -> Result<ControlStream> {
    let tcp = connect_with_timeout(&endpoint.host, endpoint.port)
        .await
        .map_err(|error| anyhow::Error::new(ConnectFailure::Transport).context(error))?;
    if !endpoint.tls {
        return Ok(ControlStream::Plain(tcp));
    }

    let config = tls_config
        .map(Ok)
        .unwrap_or_else(|| client_config(insecure).map(Arc::new))
        .map_err(|error| anyhow::Error::new(ConnectFailure::Tls).context(error))?;
    let connector = TlsConnector::from(config);
    let server_name = ServerName::try_from(endpoint.host.clone())
        .with_context(|| format!("invalid TLS server name: {}", endpoint.host))
        .map_err(|error| anyhow::Error::new(ConnectFailure::Tls).context(error))?;
    let tls = timeout(NETWORK_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| {
            anyhow::Error::new(ConnectFailure::TlsTransient)
                .context("timed out during TLS handshake")
        })?
        .map_err(|error| {
            let failure = if is_transient_tls_io(&error) {
                ConnectFailure::TlsTransient
            } else {
                ConnectFailure::Tls
            };
            anyhow::Error::new(failure)
                .context(error)
                .context("TLS handshake failed")
        })?;
    Ok(ControlStream::Tls(Box::new(tls)))
}

/// Classify an error returned while rustls is driving the TCP socket.  Rustls
/// reports certificate/name/protocol failures as `InvalidData`; socket
/// shutdowns and timeouts retain their I/O kind and are safe to retry.
fn is_transient_tls_io(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}

fn client_config(insecure: bool) -> Result<ClientConfig> {
    let builder = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?;
    let mut config = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
            .with_no_client_auth()
    } else {
        let roots = default_root_store(None)?;
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    // Offer `bore` via ALPN so a server demuxing SSH on the control port
    // (`--ssh-gateway`) can classify this connection at the ClientHello
    // instead of waiting on the post-TLS first-byte peek — a slow first
    // flight can otherwise exceed the peek timeout and be misrouted. Wire
    // compatible: a rustls server with no `alpn_protocols` configured (every
    // bore server, old and new) ignores the offer entirely.
    config.alpn_protocols = vec![b"bore".to_vec()];
    Ok(config)
}

/// Build a verified client configuration with optional additional PEM roots.
///
/// The system/webpki roots remain present.  Extra roots are additive and do
/// not disable hostname verification.  An explicitly supplied empty or
/// malformed PEM is rejected before any network dial.
pub(crate) fn client_config_with_extra_roots(ca_pem: Option<&[u8]>) -> Result<ClientTlsConfig> {
    let builder = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?;
    let roots = default_root_store(ca_pem)?;
    let mut config = builder.with_root_certificates(roots).with_no_client_auth();
    config.alpn_protocols = vec![b"bore".to_vec()];
    Ok(Arc::new(config))
}

/// To download from a public web server, whose certificate is verified.
pub(crate) fn web_client_config() -> Result<ClientTlsConfig> {
    let mut config = client_config(false)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn default_root_store(ca_pem: Option<&[u8]>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = ca_pem {
        anyhow::ensure!(!pem.is_empty(), "CA certificate file is empty");
        let mut found = false;
        for certificate in CertificateDer::pem_slice_iter(pem) {
            let certificate = certificate.context("failed to parse CA certificate PEM")?;
            roots
                .add(certificate)
                .context("failed to add CA certificate to trust store")?;
            found = true;
        }
        anyhow::ensure!(found, "CA certificate PEM contains no certificates");
    }
    Ok(roots)
}

/// Build a `TlsConnector` for connecting to a vhost provider's local HTTPS
/// backend (`--backend-tls`).
///
/// Certificate verification is skipped (accept-any, reusing [`NoVerifier`]) so a
/// self-signed local backend works with no extra configuration — the target is
/// the provider's own service, reached through the already-authenticated tunnel.
/// Only `http/1.1` is offered via ALPN: bore relays the backend leg as HTTP/1.x
/// (it parses and rewrites HTTP/1.x request/response heads), so negotiating
/// HTTP/2 would corrupt that path; the `bore` control-plane ALPN is deliberately
/// NOT offered to a foreign server.
pub(crate) fn insecure_tls_connector() -> Result<TlsConnector> {
    // Built once: the configuration is constant, and this runs for every
    // proxied request of a `--backend-tls` vhost.
    static CONNECTOR: std::sync::OnceLock<TlsConnector> = std::sync::OnceLock::new();
    if let Some(connector) = CONNECTOR.get() {
        return Ok(connector.clone());
    }
    let mut config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .context("failed to configure backend TLS protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(CONNECTOR
        .get_or_init(|| TlsConnector::from(Arc::new(config)))
        .clone())
}

/// Parse a backend TLS SNI/server name into an owned (`'static`) rustls
/// `ServerName`. Returns an error (never panics) on an invalid name.
pub(crate) fn backend_server_name(name: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(name.to_owned())
        .with_context(|| format!("invalid backend TLS SNI: {name}"))
}

/// Build a TLS acceptor for the server from PEM-encoded certificate and key.
pub fn server_tls_from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<TlsAcceptor> {
    let key = certified_key(cert_pem, key_pem)?;
    acceptor_serving(Arc::new(SingleCertAndKey::from(key)))
}

fn certified_key(cert_pem: &[u8], key_pem: &[u8]) -> Result<CertifiedKey> {
    let certs = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to parse certificate PEM")?;
    anyhow::ensure!(!certs.is_empty(), "no certificates found in cert file");
    let key = PrivateKeyDer::from_pem_slice(key_pem).context("failed to parse private key PEM")?;
    CertifiedKey::from_der(certs, key, &ring_provider()).context("invalid certificate or key")
}

fn acceptor_serving(cert: Arc<dyn ResolvesServerCert>) -> Result<TlsAcceptor> {
    let config = ServerConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_cert_resolver(cert);
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Build a TLS acceptor by reading the certificate and key from files.
pub fn load_server_tls(cert_file: &str, key_file: &str) -> Result<TlsAcceptor> {
    server_tls_from_pem(&read_file(cert_file)?, &read_file(key_file)?)
}

fn read_file(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let path = path.as_ref();
    std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))
}

/// A server certificate that follows its files: once they are replaced, every
/// acceptor made from it (clones included) serves the new one to new
/// connections, without a restart.
#[derive(Debug)]
pub struct ReloadingCert {
    cert_file: PathBuf,
    key_file: PathBuf,
    current: RwLock<Arc<CertifiedKey>>,
}

/// When each of the two files last changed.
type CertStamp = [Option<SystemTime>; 2];

impl ReloadingCert {
    /// Read the certificate and key; an unusable pair is an error.
    pub fn load(cert_file: PathBuf, key_file: PathBuf) -> Result<Arc<Self>> {
        let current = certified_key(&read_file(&cert_file)?, &read_file(&key_file)?)?;
        Ok(Arc::new(ReloadingCert {
            cert_file,
            key_file,
            current: RwLock::new(Arc::new(current)),
        }))
    }

    /// An acceptor that always serves the current certificate.
    pub fn acceptor(self: &Arc<Self>) -> Result<TlsAcceptor> {
        acceptor_serving(Arc::clone(self) as Arc<dyn ResolvesServerCert>)
    }

    fn stamp(&self) -> CertStamp {
        [&self.cert_file, &self.key_file]
            .map(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok())
    }

    /// Re-read the files whenever they change. A pair that does not load (half
    /// written, or a new certificate with the old key) leaves the current one in
    /// place and is tried again.
    pub(crate) async fn watch(self: Arc<Self>, every: Duration) {
        let mut loaded = self.stamp();
        let mut complained = loaded;
        loop {
            tokio::time::sleep(every).await;
            let now = self.stamp();
            if now == loaded {
                continue;
            }
            let read = || certified_key(&read_file(&self.cert_file)?, &read_file(&self.key_file)?);
            match read() {
                Ok(new) => {
                    *self.current.write().unwrap() = Arc::new(new);
                    loaded = now;
                    info!(cert = %self.cert_file.display(), "TLS certificate reloaded");
                }
                Err(err) if complained != now => {
                    complained = now;
                    warn!(
                        err = format!("{err:#}"),
                        "TLS certificate reload failed; keeping the old one"
                    );
                }
                Err(_) => {}
            }
        }
    }
}

impl ResolvesServerCert for ReloadingCert {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.current.read().unwrap()))
    }
}

/// A certificate verifier that accepts any server certificate (`--insecure`).
#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_host_only_uses_default_port() {
        let endpoint = Endpoint::parse("bore.tld");
        assert_eq!(endpoint.host, "bore.tld");
        assert_eq!(endpoint.port, CONTROL_PORT);
        assert!(!endpoint.tls);
    }

    #[test]
    fn parse_host_port() {
        let endpoint = Endpoint::parse("bore.tld:1000");
        assert_eq!(endpoint.host, "bore.tld");
        assert_eq!(endpoint.port, 1000);
        assert!(!endpoint.tls);
    }

    #[test]
    fn extra_root_loader_rejects_empty_or_non_pem_input() {
        assert!(client_config_with_extra_roots(Some(&[])).is_err());
        assert!(client_config_with_extra_roots(Some(b"not-a-certificate")).is_err());
        assert!(client_config_with_extra_roots(None).is_ok());
    }

    #[test]
    fn parse_non_numeric_port_is_treated_as_host() {
        let endpoint = Endpoint::parse("bore.tld:nope");
        assert_eq!(endpoint.host, "bore.tld:nope");
        assert_eq!(endpoint.port, CONTROL_PORT);
    }

    #[test]
    fn parse_https_defaults_to_443_and_tls() {
        let endpoint = Endpoint::parse("https://bore.tld");
        assert_eq!(endpoint.host, "bore.tld");
        assert_eq!(endpoint.port, 443);
        assert!(endpoint.tls);
    }

    #[test]
    fn parse_http_defaults_to_80_plain() {
        let endpoint = Endpoint::parse("http://bore.tld");
        assert_eq!(endpoint.host, "bore.tld");
        assert_eq!(endpoint.port, 80);
        assert!(!endpoint.tls);
    }

    #[test]
    fn parse_https_with_explicit_port() {
        let endpoint = Endpoint::parse("https://bore.tld:8443");
        assert_eq!(endpoint.host, "bore.tld");
        assert_eq!(endpoint.port, 8443);
        assert!(endpoint.tls);
    }

    #[test]
    fn parse_https_strips_trailing_path() {
        let endpoint = Endpoint::parse("https://bore.tld/");
        assert_eq!(endpoint.host, "bore.tld");
        assert_eq!(endpoint.port, 443);
    }

    #[test]
    fn insecure_tls_connector_builds() {
        // The backend TLS connector must build with the accept-any verifier and
        // an http/1.1-only ALPN offer.
        assert!(insecure_tls_connector().is_ok());
    }

    #[test]
    fn tls_io_classification_keeps_socket_failures_retryable() {
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
        ] {
            assert!(is_transient_tls_io(&io::Error::from(kind)));
        }
        assert!(!is_transient_tls_io(&io::Error::new(
            io::ErrorKind::InvalidData,
            "certificate rejected",
        )));
    }

    #[test]
    fn backend_server_name_valid() {
        assert!(backend_server_name("localhost").is_ok());
        assert!(backend_server_name("app.internal").is_ok());
    }

    #[test]
    fn backend_server_name_rejects_garbage() {
        // An invalid SNI must return an error, never panic.
        assert!(backend_server_name("").is_err());
        assert!(backend_server_name("not a host").is_err());
    }

    fn pem(name: &str) -> (Vec<u8>, String, String) {
        let made = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        let der = made.cert.der().to_vec();
        (der, made.cert.pem(), made.signing_key.serialize_pem())
    }

    /// The certificate `acceptor` serves right now.
    async fn served(acceptor: &TlsAcceptor) -> Vec<u8> {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let acceptor = acceptor.clone();
        let server = tokio::spawn(async move { acceptor.accept(server).await });
        let name = ServerName::try_from("localhost").unwrap();
        let tls = insecure_tls_connector()
            .unwrap()
            .connect(name, client)
            .await
            .unwrap();
        server.await.unwrap().unwrap();
        tls.get_ref().1.peer_certificates().unwrap()[0].to_vec()
    }

    /// A renewed certificate reaches an acceptor that was cloned before the
    /// renewal, and a pair that does not match never replaces a working one.
    #[tokio::test]
    async fn a_renewed_certificate_is_served_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (cert_file, key_file) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        let (old, cert, key) = pem("old");
        std::fs::write(&cert_file, cert).unwrap();
        std::fs::write(&key_file, key).unwrap();

        let source = ReloadingCert::load(cert_file.clone(), key_file.clone()).unwrap();
        let acceptor = source.acceptor().unwrap().clone();
        tokio::spawn(source.watch(Duration::from_millis(20)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(served(&acceptor).await, old);

        let (new, cert, key) = pem("new");
        std::fs::write(&cert_file, cert).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            served(&acceptor).await,
            old,
            "new certificate with the old key"
        );
        std::fs::write(&key_file, key).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while served(&acceptor).await != new {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the renewed certificate was never served");
    }
}
