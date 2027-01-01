//! Opt-in MQTT over TLS (`mqtts://`) connector with custom CA pinning.
//!
//! This module sits behind the off-by-default `mqtt-tls` cargo feature so default builds stay
//! 100% pure Rust with zero C or TLS dependencies. It implements [`MqttConnector`] using
//! `tokio-rustls` + `rustls` (with `ring` and TLS 1.2 + TLS 1.3 safe defaults) and verifies
//! server certificates strictly against either:
//! - an operator-pinned PEM CA bundle (`ca_cert_path`, loaded via bounded no-follow regular-file
//!   I/O; **exclusively** trusted and never merged with `webpki-roots`), or
//! - Mozilla's `webpki-roots` trust store when `ca_cert_path` is unset.
//!
//! Verification cannot be bypassed: self-signed brokers must use `ca_cert_path` (with optional
//! `server_name` when connecting by IP to a DNS-named certificate).
//!
//! References:
//! - [RFC 8446: The Transport Layer Security (TLS) Protocol Version 1.3](https://datatracker.ietf.org/doc/html/rfc8446)
//! - [RFC 5246: The Transport Layer Security (TLS) Protocol Version 1.2](https://datatracker.ietf.org/doc/html/rfc5246)
//! - [RFC 5280: Internet X.509 Public Key Infrastructure Certificate](https://datatracker.ietf.org/doc/html/rfc5280)
//! - [RFC 7468: Textual Encodings of PKIX, PKCS, and CMS Structures](https://datatracker.ietf.org/doc/html/rfc7468)
//! - [MQTT Version 3.1.1 (OASIS Standard)](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html)
//! - `docs/architecture.md`, MQTT TLS native-dependency justification

use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::secret::is_unprintable;

use super::mqtt::MqttConnector;
use crate::bounded_file::{FileReadError, read_regular_file};

/// Default maximum PEM CA bundle file size read into memory (1 MiB).
pub const DEFAULT_MAX_CA_CERT_BYTES: usize = 1024 * 1024;

/// Errors returned while configuring or initializing an [`MqttTlsConnector`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MqttTlsError {
    /// Reading the custom CA certificate file failed.
    #[error("failed to read MQTT TLS CA certificate file: {0}")]
    Io(#[from] io::Error),
    /// The CA certificate path resolved to a symlink, directory, FIFO, or other non-regular file.
    #[error("MQTT TLS CA certificate path must be a regular non-symlink file")]
    NonRegularFile,
    /// The CA certificate file exceeded `max_ca_cert_bytes`.
    #[error("MQTT TLS CA certificate file exceeds the configured limit of '{max_bytes}' bytes")]
    CertFileTooLarge {
        /// Configured upper bound in bytes.
        max_bytes: usize,
    },
    /// The PEM CA bundle was empty, malformed, or contained an invalid X.509 certificate.
    #[error("invalid MQTT TLS CA certificate: {0}")]
    InvalidCaCert(&'static str),
    /// The effective server name (`server_name` or `broker_host`) was not a valid DNS name or IP.
    #[error("invalid MQTT TLS server name")]
    InvalidServerName,
    /// TLS configuration parameters or protocol setup failed validation.
    #[error("invalid MQTT TLS configuration: {0}")]
    TlsConfig(&'static str),
}

impl From<FileReadError> for MqttTlsError {
    fn from(err: FileReadError) -> Self {
        match err {
            FileReadError::Io(io_err) => Self::Io(io_err),
            FileReadError::NonRegularFile => Self::NonRegularFile,
            FileReadError::TooLarge { max_bytes } => Self::CertFileTooLarge { max_bytes },
        }
    }
}

/// Configuration for [`MqttTlsConnector`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MqttTlsConfig {
    /// Broker hostname or IP address for the TCP connection.
    pub broker_host: String,
    /// Broker TCP port (typically `8883`).
    pub broker_port: u16,
    /// Optional path to a PEM-encoded CA certificate bundle. When set, only these CAs are
    /// trusted (never merged with `webpki-roots`).
    pub ca_cert_path: Option<PathBuf>,
    /// Optional DNS name or IP literal overriding `broker_host` for TLS SNI and SAN verification.
    pub server_name: Option<String>,
    /// Upper bound on CA certificate file size in bytes (default [`DEFAULT_MAX_CA_CERT_BYTES`]).
    pub max_ca_cert_bytes: usize,
}

impl MqttTlsConfig {
    /// Construct an [`MqttTlsConfig`] targeting `broker_host:broker_port` with safe defaults.
    #[must_use]
    pub fn new(broker_host: impl Into<String>, broker_port: u16) -> Self {
        Self {
            broker_host: broker_host.into(),
            broker_port,
            ca_cert_path: None,
            server_name: None,
            max_ca_cert_bytes: DEFAULT_MAX_CA_CERT_BYTES,
        }
    }
}

/// TLS-over-TCP connector implementing [`MqttConnector`] for [`super::MqttClient`].
#[derive(Clone)]
pub struct MqttTlsConnector {
    host: String,
    port: u16,
    server_name: ServerName<'static>,
    custom_ca: bool,
    connector: TlsConnector,
}

impl fmt::Debug for MqttTlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttTlsConnector")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("server_name", &self.server_name)
            .field("custom_ca", &self.custom_ca)
            .finish_non_exhaustive()
    }
}

impl MqttTlsConnector {
    /// Validate `config`, load any pinned CA certificate bundle, and build the TLS connector.
    ///
    /// # Errors
    /// Returns [`MqttTlsError`] if `config` is invalid, `ca_cert_path` fails bounded no-follow
    /// reading or PEM/X.509 parsing, or the effective server name is invalid.
    pub fn new(config: MqttTlsConfig) -> Result<Self, MqttTlsError> {
        Self::new_with_provider(config, Arc::new(rustls::crypto::ring::default_provider()))
    }

    fn new_with_provider(
        config: MqttTlsConfig, provider: Arc<CryptoProvider>,
    ) -> Result<Self, MqttTlsError> {
        if config.broker_host.is_empty()
            || config
                .broker_host
                .chars()
                .any(|c| c.is_whitespace() || is_unprintable(c))
        {
            return Err(MqttTlsError::TlsConfig(
                "broker_host must be non-empty without whitespace or control characters",
            ));
        }
        if config.server_name.is_some()
            && ServerName::try_from(config.broker_host.as_str()).is_err()
        {
            return Err(MqttTlsError::TlsConfig(
                "broker_host must be a valid DNS hostname or IP address",
            ));
        }
        if config.broker_port == 0 {
            return Err(MqttTlsError::TlsConfig("broker_port must be >= 1"));
        }
        if config.max_ca_cert_bytes == 0 {
            return Err(MqttTlsError::TlsConfig("max_ca_cert_bytes must be >= 1"));
        }

        let raw_name = config.server_name.as_deref().unwrap_or(&config.broker_host);
        let server_name = ServerName::try_from(raw_name)
            .map_err(|_| MqttTlsError::InvalidServerName)?
            .to_owned();

        let (root_store, custom_ca) = if let Some(path) = &config.ca_cert_path {
            let bytes = read_regular_file(path, config.max_ca_cert_bytes)?;
            (parse_ca_pem(&bytes)?, true)
        } else {
            let mut store = RootCertStore::empty();
            store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            (store, false)
        };

        let client_config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| MqttTlsError::TlsConfig("unsupported TLS protocol versions"))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        Ok(Self {
            host: config.broker_host,
            port: config.broker_port,
            server_name,
            custom_ca,
            connector: TlsConnector::from(Arc::new(client_config)),
        })
    }

    /// Configured broker host.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Configured broker TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Whether an exclusive custom CA bundle is pinned instead of `webpki-roots`.
    #[must_use]
    pub const fn uses_custom_ca(&self) -> bool {
        self.custom_ca
    }
}

impl MqttConnector for MqttTlsConnector {
    type Stream = TlsStream<TcpStream>;

    fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
        let host = self.host.clone();
        let port = self.port;
        let server_name = self.server_name.clone();
        let connector = self.connector.clone();
        async move {
            let tcp = TcpStream::connect((host.as_str(), port)).await?;
            connector.connect(server_name, tcp).await
        }
    }
}

/// Parse one or more PEM-encoded X.509 CA certificates into an exclusive [`RootCertStore`].
///
/// Total over arbitrary byte slices: never panics.
pub(crate) fn parse_ca_pem(bytes: &[u8]) -> Result<RootCertStore, MqttTlsError> {
    let mut store = RootCertStore::empty();
    let mut count = 0_usize;
    for item in CertificateDer::pem_slice_iter(bytes) {
        let cert = item.map_err(|_| MqttTlsError::InvalidCaCert("malformed PEM certificate"))?;
        store
            .add(cert)
            .map_err(|_| MqttTlsError::InvalidCaCert("invalid X.509 DER certificate"))?;
        count += 1;
    }
    if count == 0 {
        return Err(MqttTlsError::InvalidCaCert(
            "no PEM certificates found in CA bundle",
        ));
    }
    Ok(store)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use proptest::prelude::*;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
        KeyUsagePurpose, SanType,
    };
    use rustls::ServerConfig;
    use rustls_pki_types::PrivateKeyDer;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    struct TestPki {
        ca_pem: String,
        leaf_cert: CertificateDer<'static>,
        leaf_key: PrivateKeyDer<'static>,
    }

    fn generate_test_pki(
        alg: &'static rcgen::SignatureAlgorithm, sans: Vec<SanType>, expired: bool,
    ) -> TestPki {
        let ca_key = KeyPair::generate_for(alg).unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let mut ca_dn = DistinguishedName::new();
        ca_dn.push(DnType::CommonName, "tethercam Test CA");
        ca_params.distinguished_name = ca_dn;
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);

        let leaf_key = KeyPair::generate_for(alg).unwrap();
        let mut leaf_params = CertificateParams::default();
        leaf_params.subject_alt_names = sans;
        if expired {
            leaf_params.not_before = rcgen::date_time_ymd(2020, 1, 1);
            leaf_params.not_after = rcgen::date_time_ymd(2020, 1, 2);
        }
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        TestPki {
            ca_pem: ca_cert.pem(),
            leaf_cert: leaf_cert.der().clone(),
            leaf_key: PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        }
    }

    async fn spawn_tls_echo_server(
        pki: &TestPki, versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.leaf_cert.clone()], pki.leaf_key.clone_key())
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut tls) = acceptor.accept(tcp).await {
                let mut buf = [0_u8; 4];
                tls.read_exact(&mut buf).await.unwrap();
                tls.write_all(&buf).await.unwrap();
                tls.shutdown().await.unwrap();
            }
        });
        (addr, handle)
    }

    #[test]
    fn config_validation_pem_parsing_and_debug() {
        let dir = TempDir::new().unwrap();
        let pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName("broker.example.test".try_into().unwrap())],
            false,
        );
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, &pki.ca_pem).unwrap();

        // Validation errors.
        for bad_host in [
            "",
            " 192.0.2.20",
            "broker .example.test",
            "192.0.2.20\n",
            "192.0.2.20\0",
        ] {
            assert!(matches!(
                MqttTlsConnector::new(MqttTlsConfig::new(bad_host, 8883)),
                Err(MqttTlsError::TlsConfig(_))
            ));
        }
        for bad_host in [
            "bad..host",
            "mqtt://192.0.2.20",
            "192.0.2.20:8883",
            "[2001:db8::1]",
        ] {
            let mut cfg = MqttTlsConfig::new(bad_host, 8883);
            cfg.server_name = Some("broker.example.test".into());
            assert!(
                matches!(MqttTlsConnector::new(cfg), Err(MqttTlsError::TlsConfig(_))),
                "{bad_host:?}"
            );
        }
        let mut bad_sni = MqttTlsConfig::new("192.0.2.20", 8883);
        bad_sni.server_name = Some("bad..sni".into());
        assert!(matches!(
            MqttTlsConnector::new(bad_sni),
            Err(MqttTlsError::InvalidServerName)
        ));
        assert!(matches!(
            MqttTlsConnector::new(MqttTlsConfig::new("192.0.2.20", 0)),
            Err(MqttTlsError::TlsConfig(_))
        ));
        let mut zero_cap = MqttTlsConfig::new("192.0.2.20", 8883);
        zero_cap.max_ca_cert_bytes = 0;
        assert!(matches!(
            MqttTlsConnector::new(zero_cap),
            Err(MqttTlsError::TlsConfig(_))
        ));
        assert!(matches!(
            MqttTlsConnector::new(MqttTlsConfig::new("bad..host", 8883)),
            Err(MqttTlsError::InvalidServerName)
        ));

        // Direct protocol-version error branch in `new_with_provider`.
        let empty_provider = Arc::new(CryptoProvider {
            cipher_suites: Vec::new(),
            ..rustls::crypto::ring::default_provider()
        });
        assert!(matches!(
            MqttTlsConnector::new_with_provider(
                MqttTlsConfig::new("broker.example.test", 8883),
                empty_provider,
            ),
            Err(MqttTlsError::TlsConfig(_))
        ));

        // PEM parsing failures: empty, malformed base64, invalid DER inside PEM (direct & via new).
        assert!(matches!(
            parse_ca_pem(b""),
            Err(MqttTlsError::InvalidCaCert(_))
        ));
        assert!(matches!(
            parse_ca_pem(b"-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n"),
            Err(MqttTlsError::InvalidCaCert(_))
        ));
        let bad_der_path = dir.path().join("bad-der.pem");
        std::fs::write(
            &bad_der_path,
            b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let mut bad_der_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
        bad_der_cfg.ca_cert_path = Some(bad_der_path);
        assert!(matches!(
            MqttTlsConnector::new(bad_der_cfg),
            Err(MqttTlsError::InvalidCaCert(_))
        ));

        // Happy construction: default webpki-roots and custom CA + server_name + Debug formatting.
        let webpki_conn =
            MqttTlsConnector::new(MqttTlsConfig::new("broker.example.test", 8883)).unwrap();
        assert_eq!(webpki_conn.host(), "broker.example.test");
        assert_eq!(webpki_conn.port(), 8883);
        assert!(!webpki_conn.uses_custom_ca());
        let dbg = format!("{webpki_conn:?}");
        assert!(dbg.contains("broker.example.test"));
        assert!(dbg.contains("custom_ca: false"));

        let mut custom_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
        custom_cfg.max_ca_cert_bytes = pki.ca_pem.len();
        custom_cfg.ca_cert_path = Some(ca_path);
        custom_cfg.server_name = Some("broker.example.test".into());
        let custom_conn = MqttTlsConnector::new(custom_cfg).unwrap();
        assert!(custom_conn.uses_custom_ca());
        assert!(format!("{custom_conn:?}").contains("custom_ca: true"));
    }

    #[test]
    fn ca_file_security_rejects_missing_nonregular_and_oversized() {
        let dir = TempDir::new().unwrap();
        let pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName("broker.example.test".try_into().unwrap())],
            false,
        );
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, &pki.ca_pem).unwrap();

        let mut missing_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
        missing_cfg.ca_cert_path = Some(dir.path().join("missing.pem"));
        assert!(matches!(
            MqttTlsConnector::new(missing_cfg),
            Err(MqttTlsError::Io(_))
        ));

        let mut dir_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
        dir_cfg.ca_cert_path = Some(dir.path().to_path_buf());
        assert!(matches!(
            MqttTlsConnector::new(dir_cfg),
            Err(MqttTlsError::NonRegularFile)
        ));

        let mut tiny_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
        tiny_cfg.ca_cert_path = Some(ca_path.clone());
        tiny_cfg.max_ca_cert_bytes = 8;
        assert!(matches!(
            MqttTlsConnector::new(tiny_cfg),
            Err(MqttTlsError::CertFileTooLarge { max_bytes: 8 })
        ));

        #[cfg(unix)]
        {
            let link_path = dir.path().join("ca-link.pem");
            std::os::unix::fs::symlink(&ca_path, &link_path).unwrap();
            let mut link_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
            link_cfg.ca_cert_path = Some(link_path);
            assert!(matches!(
                MqttTlsConnector::new(link_cfg),
                Err(MqttTlsError::NonRegularFile)
            ));

            let fifo_path = dir.path().join("ca.fifo");
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&fifo_path)
                    .status()
                    .unwrap()
                    .success()
            );
            let mut fifo_cfg = MqttTlsConfig::new("127.0.0.1", 8883);
            fifo_cfg.ca_cert_path = Some(fifo_path);
            assert!(matches!(
                MqttTlsConnector::new(fifo_cfg),
                Err(MqttTlsError::NonRegularFile)
            ));
        }
    }

    #[tokio::test]
    async fn tls_handshake_accepts_dns_ip_and_tls12() {
        let dir = TempDir::new().unwrap();

        // 1. Happy path: DNS server_name override connecting to 127.0.0.1.
        let dns_pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName("broker.example.test".try_into().unwrap())],
            false,
        );
        let dns_ca_path = dir.path().join("dns-ca.pem");
        std::fs::write(&dns_ca_path, &dns_pki.ca_pem).unwrap();
        let (addr, server) = spawn_tls_echo_server(&dns_pki, rustls::ALL_VERSIONS).await;
        let mut cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        cfg.ca_cert_path = Some(dns_ca_path.clone());
        cfg.server_name = Some("broker.example.test".into());
        let connector = MqttTlsConnector::new(cfg).unwrap();
        let mut stream = connector.connect().await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0_u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        stream.shutdown().await.unwrap();
        server.await.unwrap();

        // 2. Happy path: IP SAN with server_name = None.
        let ip_pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::IpAddress("127.0.0.1".parse().unwrap())],
            false,
        );
        let ip_ca_path = dir.path().join("ip-ca.pem");
        std::fs::write(&ip_ca_path, &ip_pki.ca_pem).unwrap();
        let (addr, server) = spawn_tls_echo_server(&ip_pki, rustls::ALL_VERSIONS).await;
        let mut cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        cfg.ca_cert_path = Some(ip_ca_path);
        let connector = MqttTlsConnector::new(cfg).unwrap();
        let mut stream = connector.connect().await.unwrap();
        stream.write_all(b"ipv4").await.unwrap();
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ipv4");
        stream.shutdown().await.unwrap();
        server.await.unwrap();

        // 3. Happy path: TLS 1.2-only server (proves tls12 feature works end to end).
        let (addr, server) = spawn_tls_echo_server(&dns_pki, &[&rustls::version::TLS12]).await;
        let mut cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        cfg.ca_cert_path = Some(dns_ca_path);
        cfg.server_name = Some("broker.example.test".into());
        let connector = MqttTlsConnector::new(cfg).unwrap();
        let mut stream = connector.connect().await.unwrap();
        stream.write_all(b"12ok").await.unwrap();
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"12ok");
        stream.shutdown().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tls_handshake_rejects_untrusted_wrong_name_expired_and_io_errors() {
        let dir = TempDir::new().unwrap();
        let dns_pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName("broker.example.test".try_into().unwrap())],
            false,
        );
        let dns_ca_path = dir.path().join("dns-ca.pem");
        std::fs::write(&dns_ca_path, &dns_pki.ca_pem).unwrap();
        let other_pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName(
                "other-ca.example.test".try_into().unwrap(),
            )],
            false,
        );
        let other_ca_path = dir.path().join("other-ca.pem");
        std::fs::write(&other_ca_path, &other_pki.ca_pem).unwrap();

        // 1. Reject cert signed by a different CA (exclusive CA pinning).
        let (addr, server) = spawn_tls_echo_server(&dns_pki, rustls::ALL_VERSIONS).await;
        let mut wrong_ca_cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        wrong_ca_cfg.ca_cert_path = Some(other_ca_path);
        wrong_ca_cfg.server_name = Some("broker.example.test".into());
        assert!(
            MqttTlsConnector::new(wrong_ca_cfg)
                .unwrap()
                .connect()
                .await
                .is_err()
        );
        let _ = server.await;

        // 2. Reject self-signed cert when ca_cert_path = None (WebPKI default store).
        let (addr, server) = spawn_tls_echo_server(&dns_pki, rustls::ALL_VERSIONS).await;
        let mut webpki_cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        webpki_cfg.server_name = Some("broker.example.test".into());
        assert!(
            MqttTlsConnector::new(webpki_cfg)
                .unwrap()
                .connect()
                .await
                .is_err()
        );
        let _ = server.await;

        // 3. Reject wrong hostname / SAN mismatch.
        let (addr, server) = spawn_tls_echo_server(&dns_pki, rustls::ALL_VERSIONS).await;
        let mut wrong_name_cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        wrong_name_cfg.ca_cert_path = Some(dns_ca_path.clone());
        wrong_name_cfg.server_name = Some("other.example.test".into());
        assert!(
            MqttTlsConnector::new(wrong_name_cfg)
                .unwrap()
                .connect()
                .await
                .is_err()
        );
        let _ = server.await;

        // 4. Reject expired leaf certificate.
        let expired_pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName("broker.example.test".try_into().unwrap())],
            true,
        );
        let expired_ca_path = dir.path().join("expired-ca.pem");
        std::fs::write(&expired_ca_path, &expired_pki.ca_pem).unwrap();
        let (addr, server) = spawn_tls_echo_server(&expired_pki, rustls::ALL_VERSIONS).await;
        let mut expired_cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
        expired_cfg.ca_cert_path = Some(expired_ca_path);
        expired_cfg.server_name = Some("broker.example.test".into());
        assert!(
            MqttTlsConnector::new(expired_cfg)
                .unwrap()
                .connect()
                .await
                .is_err()
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn tls_connect_reports_closed_port_and_handshake_timeout() {
        let dir = TempDir::new().unwrap();
        let dns_pki = generate_test_pki(
            &rcgen::PKCS_ECDSA_P256_SHA256,
            vec![SanType::DnsName("broker.example.test".try_into().unwrap())],
            false,
        );
        let dns_ca_path = dir.path().join("dns-ca.pem");
        std::fs::write(&dns_ca_path, &dns_pki.ca_pem).unwrap();

        // 1. A reserved, non-listening port cannot complete a TCP connection.
        let (_closed_socket, closed_port) = crate::test_ports::closed_port();
        let mut closed_cfg = MqttTlsConfig::new("127.0.0.1", closed_port);
        closed_cfg.ca_cert_path = Some(dns_ca_path.clone());
        closed_cfg.server_name = Some("broker.example.test".into());
        let closed_conn = MqttTlsConnector::new(closed_cfg).unwrap();
        // A bound non-listening socket can leave the connection pending.
        let error = tokio::time::timeout(Duration::from_millis(500), closed_conn.connect())
            .await
            .unwrap_or(Err(std::io::Error::from(std::io::ErrorKind::TimedOut)))
            .unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
        ));

        // TCP cannot connect to the limited broadcast address; this exercises the actual
        // connect error even when the reserved loopback port stays pending until timeout.
        let mut broadcast_cfg = MqttTlsConfig::new("255.255.255.255", closed_port);
        broadcast_cfg.server_name = Some("broker.example.test".into());
        let broadcast_conn = MqttTlsConnector::new(broadcast_cfg).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), broadcast_conn.connect())
            .await
            .unwrap()
            .unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::TimedOut);

        // 2. Handshake timeout against a silent TCP peer.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let hold = tokio::spawn(async move {
            let (_sock, _) = silent.accept().await.unwrap();
            let _ = release_rx.await;
        });
        let mut timeout_cfg = MqttTlsConfig::new("127.0.0.1", silent_port);
        timeout_cfg.ca_cert_path = Some(dns_ca_path);
        timeout_cfg.server_name = Some("broker.example.test".into());
        let timeout_conn = MqttTlsConnector::new(timeout_cfg).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), timeout_conn.connect())
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        hold.await.unwrap();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn parse_ca_pem_never_panics_on_arbitrary_bytes(data in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_ca_pem(&data);
        }
    }
}
