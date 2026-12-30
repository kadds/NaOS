//! Common pure-Rust TLS foundation for NaOS (`rustls` + `rustls-rustcrypto`).
//!
//! Root certificate loading order:
//! 1. Explicit `--cacert <path>`: load only that file.
//! 2. Default system bundle `/etc/ssl/certs/ca-bundle.pem`: if present and valid, use it.
//! 3. Built-in `webpki-roots` fallback (logged once at debug level).

use std::fmt;
use std::fs;
use std::io::{self, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

pub use rustls;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme, StreamOwned};

/// Default system CA bundle path on NaOS.
pub const DEFAULT_CA_BUNDLE_PATH: &str = "/etc/ssl/certs/ca-bundle.pem";

static FALLBACK_LOG_ONCE: Once = Once::new();

/// Source from which the root certificate store was populated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaSource {
    ExplicitFile(PathBuf),
    SystemBundle(PathBuf),
    BuiltInWebPki,
}

/// Errors returned by `naos-tls`.
#[derive(Debug)]
pub enum TlsError {
    Io(io::Error),
    InvalidPem(String),
    EmptyCaBundle(PathBuf),
    InvalidServerName(String),
    Rustls(rustls::Error),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::Io(e) => write!(f, "I/O error: {e}"),
            TlsError::InvalidPem(msg) => write!(f, "invalid PEM data: {msg}"),
            TlsError::EmptyCaBundle(p) => {
                write!(f, "no valid CA certificates found in {}", p.display())
            }
            TlsError::InvalidServerName(name) => write!(f, "invalid TLS server name: {name}"),
            TlsError::Rustls(e) => write!(f, "TLS error: {e}"),
        }
    }
}

impl std::error::Error for TlsError {}

impl From<io::Error> for TlsError {
    fn from(e: io::Error) -> Self {
        TlsError::Io(e)
    }
}

impl From<rustls::Error> for TlsError {
    fn from(e: rustls::Error) -> Self {
        TlsError::Rustls(e)
    }
}

/// Options for building a TLS client configuration.
#[derive(Debug, Clone, Default)]
pub struct ClientTlsOptions {
    /// Explicit CA certificate bundle path (`--cacert`).
    pub cacert: Option<PathBuf>,
    /// Skip server certificate and hostname verification (`-k`).
    pub insecure_skip_verify: bool,
    /// Optional ALPN protocols (e.g. `[b"http/1.1".to_vec()]`).
    pub alpn_protocols: Vec<Vec<u8>>,
}

/// Return the pure-Rust `CryptoProvider` backed by `rustls-rustcrypto`.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls_rustcrypto::provider())
}

/// Parse PEM-encoded certificates from bytes into a `RootCertStore`.
pub fn load_certs_from_pem(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let mut reader = BufReader::new(pem);
    let mut certs = Vec::new();
    for item in rustls_pemfile::certs(&mut reader) {
        let cert = item.map_err(|e| TlsError::InvalidPem(e.to_string()))?;
        certs.push(cert);
    }
    Ok(certs)
}

/// Parse the first PEM-encoded private key from bytes.
pub fn load_private_key_from_pem(pem: &[u8]) -> Result<PrivateKeyDer<'static>, TlsError> {
    let mut reader = BufReader::new(pem);
    match rustls_pemfile::private_key(&mut reader) {
        Ok(Some(key)) => Ok(key),
        Ok(None) => Err(TlsError::InvalidPem("no private key found in PEM".into())),
        Err(e) => Err(TlsError::InvalidPem(e.to_string())),
    }
}

fn load_store_from_file(path: &Path) -> Result<RootCertStore, TlsError> {
    let pem = fs::read(path)?;
    let certs = load_certs_from_pem(&pem)?;
    let mut store = RootCertStore::empty();
    let (added, _ignored) = store.add_parsable_certificates(certs);
    if added == 0 {
        return Err(TlsError::EmptyCaBundle(path.to_path_buf()));
    }
    Ok(store)
}

fn builtin_webpki_store() -> RootCertStore {
    let mut store = RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    store
}

/// Load a `RootCertStore` following NaOS CA resolution policy.
pub fn load_root_store(cacert: Option<&Path>) -> Result<(RootCertStore, CaSource), TlsError> {
    load_root_store_with_default(cacert, Path::new(DEFAULT_CA_BUNDLE_PATH))
}

/// Load a `RootCertStore` with a caller-supplied default system bundle path (for testing).
pub fn load_root_store_with_default(
    cacert: Option<&Path>,
    default_bundle: &Path,
) -> Result<(RootCertStore, CaSource), TlsError> {
    if let Some(explicit) = cacert {
        let store = load_store_from_file(explicit)?;
        return Ok((store, CaSource::ExplicitFile(explicit.to_path_buf())));
    }

    if default_bundle.exists() {
        match load_store_from_file(default_bundle) {
            Ok(store) => {
                return Ok((store, CaSource::SystemBundle(default_bundle.to_path_buf())));
            }
            Err(TlsError::EmptyCaBundle(_)) => {
                log::warn!(
                    "naos-tls: system CA bundle {} contained no valid certificates, falling back to built-in webpki-roots",
                    default_bundle.display()
                );
            }
            Err(e) => return Err(e),
        }
    } else {
        FALLBACK_LOG_ONCE.call_once(|| {
            log::debug!(
                "naos-tls: {} not found, using built-in webpki-roots",
                default_bundle.display()
            );
        });
    }

    Ok((builtin_webpki_store(), CaSource::BuiltInWebPki))
}

/// Certificate verifier that disables server certificate validation (`-k`).
#[derive(Debug)]
struct NoCertificateVerification {
    supported_schemes: Vec<SignatureScheme>,
}

impl NoCertificateVerification {
    fn new(provider: &CryptoProvider) -> Self {
        Self {
            supported_schemes: provider.signature_verification_algorithms.supported_schemes(),
        }
    }
}

impl ServerCertVerifier for NoCertificateVerification {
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
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_schemes.clone()
    }
}

/// Build a `rustls::ClientConfig` using pure-Rust `rustls-rustcrypto`.
pub fn build_client_config(opts: &ClientTlsOptions) -> Result<(Arc<ClientConfig>, CaSource), TlsError> {
    build_client_config_with_default(opts, Path::new(DEFAULT_CA_BUNDLE_PATH))
}

/// Build a `rustls::ClientConfig` with a custom default bundle path.
pub fn build_client_config_with_default(
    opts: &ClientTlsOptions,
    default_bundle: &Path,
) -> Result<(Arc<ClientConfig>, CaSource), TlsError> {
    let provider = crypto_provider();

    let (mut config, source) = if opts.insecure_skip_verify {
        let verifier = Arc::new(NoCertificateVerification::new(&provider));
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        (cfg, CaSource::BuiltInWebPki)
    } else {
        let (store, src) = load_root_store_with_default(opts.cacert.as_deref(), default_bundle)?;
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(store)
            .with_no_client_auth();
        (cfg, src)
    };

    if !opts.alpn_protocols.is_empty() {
        config.alpn_protocols = opts.alpn_protocols.clone();
    }

    Ok((Arc::new(config), source))
}

/// Build a `rustls::ServerConfig` from PEM-encoded certificate chain and private key.
pub fn build_server_config(cert_pem: &[u8], key_pem: &[u8]) -> Result<Arc<ServerConfig>, TlsError> {
    let certs = load_certs_from_pem(cert_pem)?;
    if certs.is_empty() {
        return Err(TlsError::InvalidPem("no server certificates found".into()));
    }
    let key = load_private_key_from_pem(key_pem)?;
    let cfg = ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(Arc::new(cfg))
}

/// Parse a host or IP string into a `ServerName<'static>`.
pub fn parse_server_name(host: &str) -> Result<ServerName<'static>, TlsError> {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(trimmed.to_owned())
        .map_err(|_| TlsError::InvalidServerName(host.to_string()))
}

/// Wrap a synchronous `TcpStream` in a TLS client stream and complete the handshake.
pub fn connect_sync(
    stream: TcpStream,
    server_name: &str,
    config: Arc<ClientConfig>,
) -> Result<StreamOwned<ClientConnection, TcpStream>, TlsError> {
    let name = parse_server_name(server_name)?;
    let conn = ClientConnection::new(config, name)?;
    let mut tls = StreamOwned::new(conn, stream);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    Ok(tls)
}

#[cfg(feature = "tokio")]
pub mod async_tls {
    use super::*;
    use tokio::io::{AsyncRead, AsyncWrite};
    pub use tokio_rustls::client::TlsStream as ClientTlsStream;
    pub use tokio_rustls::server::TlsStream as ServerTlsStream;
    pub use tokio_rustls::{TlsAcceptor, TlsConnector};

    /// Perform an async TLS client handshake over any `AsyncRead + AsyncWrite + Unpin` stream.
    pub async fn connect_async<IO>(
        stream: IO,
        server_name: &str,
        config: Arc<ClientConfig>,
    ) -> Result<ClientTlsStream<IO>, TlsError>
    where
        IO: AsyncRead + AsyncWrite + Unpin,
    {
        let name = parse_server_name(server_name)?;
        let connector = TlsConnector::from(config);
        let tls = connector.connect(name, stream).await?;
        Ok(tls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    use rustls::ServerConnection;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use time::{Duration, OffsetDateTime};

    fn make_ca_and_leaf(
        dns_name: &str,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> (String, String, String) {
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "NaOS Test Root CA");
        let ca_key = KeyPair::generate().expect("ca key");
        let ca_cert = ca_params.self_signed(&ca_key).expect("ca self-signed");

        let mut leaf_params =
            CertificateParams::new(vec![dns_name.to_string()]).expect("leaf params");
        leaf_params.not_before = not_before;
        leaf_params.not_after = not_after;
        let leaf_key = KeyPair::generate().expect("leaf key");
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &ca_cert, &ca_key)
            .expect("leaf sign");

        (
            ca_cert.pem(),
            leaf_cert.pem(),
            leaf_key.serialize_pem(),
        )
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "naos-tls-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn missing_default_bundle_falls_back_to_webpki() {
        let dir = temp_dir("fallback");
        let missing = dir.join("nonexistent-ca.pem");
        let (store, source) = load_root_store_with_default(None, &missing).expect("fallback");
        assert_eq!(source, CaSource::BuiltInWebPki);
        assert!(!store.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_bundle_preferred_when_present() {
        let dir = temp_dir("sysbundle");
        let now = OffsetDateTime::now_utc();
        let (ca_pem, _, _) = make_ca_and_leaf(
            "localhost",
            now - Duration::hours(1),
            now + Duration::hours(24),
        );
        let bundle = dir.join("ca-bundle.pem");
        fs::write(&bundle, &ca_pem).expect("write bundle");

        let (store, source) = load_root_store_with_default(None, &bundle).expect("load bundle");
        assert_eq!(source, CaSource::SystemBundle(bundle));
        assert_eq!(store.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_cacert_overrides_system_bundle() {
        let dir = temp_dir("explicit");
        let now = OffsetDateTime::now_utc();
        let (ca_pem, _, _) = make_ca_and_leaf(
            "localhost",
            now - Duration::hours(1),
            now + Duration::hours(24),
        );
        let explicit = dir.join("custom-ca.pem");
        fs::write(&explicit, &ca_pem).expect("write explicit");
        let missing_sys = dir.join("missing.pem");

        let (store, source) =
            load_root_store_with_default(Some(&explicit), &missing_sys).expect("load explicit");
        assert_eq!(source, CaSource::ExplicitFile(explicit));
        assert_eq!(store.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn run_handshake(
        leaf_pem: String,
        leaf_key_pem: String,
        connect_name: &str,
        client_opts: ClientTlsOptions,
    ) -> Result<String, TlsError> {
        let server_cfg = build_server_config(leaf_pem.as_bytes(), leaf_key_pem.as_bytes())?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let server_thread = thread::spawn(move || {
            if let Ok((sock, _)) = listener.accept() {
                let conn = ServerConnection::new(server_cfg).expect("server conn");
                let mut tls = StreamOwned::new(conn, sock);
                let mut buf = [0u8; 64];
                if let Ok(n) = tls.read(&mut buf) {
                    let _ = tls.write_all(&buf[..n]);
                    let _ = tls.flush();
                }
            }
        });

        let (client_cfg, _) = build_client_config(&client_opts)?;
        let stream = TcpStream::connect(addr)?;
        let res = connect_sync(stream, connect_name, client_cfg).and_then(|mut tls| {
            tls.write_all(b"ping-tls")?;
            tls.flush()?;
            let mut out = [0u8; 32];
            let n = tls.read(&mut out)?;
            Ok(String::from_utf8_lossy(&out[..n]).into_owned())
        });
        let _ = server_thread.join();
        res
    }

    #[test]
    fn valid_self_signed_ca_handshake_succeeds() {
        let dir = temp_dir("handshake-ok");
        let now = OffsetDateTime::now_utc();
        let (ca_pem, leaf_pem, leaf_key) = make_ca_and_leaf(
            "service.naos.test",
            now - Duration::hours(1),
            now + Duration::hours(24),
        );
        let ca_path = dir.join("ca.pem");
        fs::write(&ca_path, &ca_pem).expect("write ca");

        let reply = run_handshake(
            leaf_pem,
            leaf_key,
            "service.naos.test",
            ClientTlsOptions {
                cacert: Some(ca_path),
                insecure_skip_verify: false,
                alpn_protocols: vec![],
            },
        )
        .expect("tls handshake should succeed");
        assert_eq!(reply, "ping-tls");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostname_mismatch_and_expired_cert_rejected() {
        let dir = temp_dir("handshake-fail");
        let now = OffsetDateTime::now_utc();
        let (ca_pem, leaf_pem, leaf_key) = make_ca_and_leaf(
            "expected.naos.test",
            now - Duration::hours(1),
            now + Duration::hours(24),
        );
        let ca_path = dir.join("ca.pem");
        fs::write(&ca_path, &ca_pem).expect("write ca");

        // Wrong hostname
        let err = run_handshake(
            leaf_pem.clone(),
            leaf_key.clone(),
            "wrong.naos.test",
            ClientTlsOptions {
                cacert: Some(ca_path.clone()),
                insecure_skip_verify: false,
                alpn_protocols: vec![],
            },
        );
        assert!(err.is_err(), "hostname mismatch must be rejected");

        // Expired cert
        let (exp_ca, exp_leaf, exp_key) = make_ca_and_leaf(
            "expired.naos.test",
            now - Duration::hours(48),
            now - Duration::hours(1),
        );
        let exp_ca_path = dir.join("exp-ca.pem");
        fs::write(&exp_ca_path, &exp_ca).expect("write exp ca");
        let err_exp = run_handshake(
            exp_leaf,
            exp_key,
            "expired.naos.test",
            ClientTlsOptions {
                cacert: Some(exp_ca_path),
                insecure_skip_verify: false,
                alpn_protocols: vec![],
            },
        );
        assert!(err_exp.is_err(), "expired certificate must be rejected");

        // Insecure skip verify accepts self-signed without CA
        let ok = run_handshake(
            leaf_pem,
            leaf_key,
            "wrong.naos.test",
            ClientTlsOptions {
                cacert: None,
                insecure_skip_verify: true,
                alpn_protocols: vec![],
            },
        )
        .expect("insecure skip verify should accept");
        assert_eq!(ok, "ping-tls");

        let _ = fs::remove_dir_all(&dir);
    }
}
