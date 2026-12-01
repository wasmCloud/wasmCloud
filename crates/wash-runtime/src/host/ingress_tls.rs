//! TLS for the HTTP ingress listener.
//!
//! Builds the listener's rustls configuration from PEM files, requires and
//! verifies client certificates when a CA is configured, and optionally
//! re-reads the files on an interval so a rotated certificate, key or CA is
//! picked up without restarting the host. New connections use the latest
//! valid configuration; established connections keep the one they negotiated.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, ensure};
use arc_swap::ArcSwap;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use sha2::{Digest as _, Sha256};
use tokio_rustls::TlsAcceptor;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};
use zeroize::Zeroizing;

/// TLS configuration for [`IngressBuilder::tls`] / [`Ingress::new_with_tls`].
///
/// [`IngressBuilder::tls`]: crate::host::http::IngressBuilder::tls
/// [`Ingress::new_with_tls`]: crate::host::http::Ingress::new_with_tls
#[derive(Debug, Clone)]
pub struct TlsConfig {
    cert_path: PathBuf,
    key_path: PathBuf,
    ca_path: Option<PathBuf>,
    reload_interval: Option<Duration>,
}

impl TlsConfig {
    /// Serve TLS with the PEM certificate chain at `cert_path` and the PEM
    /// private key at `key_path`.
    pub fn new(cert_path: impl Into<PathBuf>, key_path: impl Into<PathBuf>) -> Self {
        Self {
            cert_path: cert_path.into(),
            key_path: key_path.into(),
            ca_path: None,
            reload_interval: None,
        }
    }

    /// Require every client to present a certificate that chains to a CA in
    /// the PEM bundle at `ca_path`.
    ///
    /// Handshakes without a valid client certificate fail. The verified leaf
    /// certificate is available to routers through [`IngressPeer`].
    pub fn with_ca(mut self, ca_path: impl Into<PathBuf>) -> Self {
        self.ca_path = Some(ca_path.into());
        self
    }

    /// Re-read the certificate, key and CA files every `interval` (at least
    /// one second), and serve new connections with them when they change.
    ///
    /// Polling supports atomically relinked Kubernetes Secret volumes. A file
    /// set that fails to load is reported and the running configuration is
    /// kept. This includes a replacement certificate chain outside its
    /// validity period.
    ///
    /// To revoke a CA, supply a valid replacement bundle excluding it.
    /// Empty, deleted or malformed CA files keep the previous CA trusted.
    /// Existing connections retain their negotiated trust until closed.
    pub fn with_reload_interval(mut self, interval: Duration) -> Self {
        self.reload_interval = Some(interval);
        self
    }
}

/// The connection an ingress request arrived on.
///
/// The ingress inserts one into every incoming request's extensions before
/// the [`Router`](crate::host::http::Router) sees it, so a router can decide
/// whether to honor routing information the caller supplied, such as a
/// gateway-set header. When a CA issues certificates to several identities,
/// authorize the gateway identity before accepting its headers:
///
/// ```rust,ignore
/// let trusted = req
///     .extensions()
///     .get::<IngressPeer>()
///     .and_then(IngressPeer::client_certificate)
///     .is_some_and(|cert| cert == trusted_gateway_cert_der);
/// ```
#[derive(Debug, Clone)]
pub struct IngressPeer {
    addr: SocketAddr,
    client_certificate: Option<Arc<[u8]>>,
}

impl IngressPeer {
    pub(crate) fn new(addr: SocketAddr, client_certificate: Option<&CertificateDer<'_>>) -> Self {
        Self {
            addr,
            client_certificate: client_certificate.map(|cert| Arc::from(cert.as_ref())),
        }
    }

    /// The TCP peer address of the connection.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The DER-encoded leaf certificate the peer presented.
    ///
    /// Only present when the listener was configured with
    /// [`TlsConfig::with_ca`], in which case the certificate has been verified
    /// against that CA during the handshake. `None` on plain HTTP and on TLS
    /// without a CA.
    pub fn client_certificate(&self) -> Option<&[u8]> {
        self.client_certificate.as_deref()
    }
}

/// A single read of the configured files.
#[derive(PartialEq, Eq)]
struct TlsFiles {
    cert: Vec<u8>,
    key: Zeroizing<Vec<u8>>,
    ca: Option<Vec<u8>>,
}

impl TlsFiles {
    // Include file boundaries so changing the split between PEM bundles also
    // changes the digest. Only the digest outlives the reload attempt.
    fn digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        for bytes in [self.cert.as_slice(), self.key.as_slice()]
            .into_iter()
            .chain(self.ca.as_deref())
        {
            digest.update(bytes.len().to_le_bytes());
            digest.update(bytes);
        }
        digest.finalize().into()
    }
}

struct Loaded {
    digest: [u8; 32],
    acceptor: TlsAcceptor,
}

struct TlsState {
    config: TlsConfig,
    current: ArcSwap<Loaded>,
}

/// The ingress listener's current TLS configuration and its reload task.
pub(crate) struct IngressTls {
    state: Arc<TlsState>,
    _reload_task: Option<AbortOnDropHandle<()>>,
}

impl std::fmt::Debug for IngressTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngressTls")
            .field("config", &self.state.config)
            .finish_non_exhaustive()
    }
}

impl IngressTls {
    /// Load `config`, and start reloading it if it names an interval.
    ///
    /// Dropping the last ingress handle cancels its reload task, including
    /// when it is sleeping between polls.
    pub(crate) async fn load(config: TlsConfig) -> Result<Arc<Self>> {
        let interval = config.reload_interval;
        ensure!(
            interval.is_none_or(|interval| interval >= Duration::from_secs(1)),
            "the ingress TLS reload interval must be at least 1s"
        );
        crate::init_crypto();
        let files = read_files(&config).await?;
        let chain = parse_certs(&files.cert, &config.cert_path, "certificate")?;
        let acceptor = acceptor(&files, &config, chain)?;
        let state = Arc::new(TlsState {
            current: ArcSwap::from_pointee(Loaded {
                digest: files.digest(),
                acceptor,
            }),
            config,
        });
        let reload_task = interval.map(|interval| {
            AbortOnDropHandle::new(tokio::spawn(reload_loop(Arc::clone(&state), interval)))
        });
        Ok(Arc::new(Self {
            state,
            _reload_task: reload_task,
        }))
    }

    /// The acceptor new connections should use.
    pub(crate) fn acceptor(&self) -> TlsAcceptor {
        self.state.current.load().acceptor.clone()
    }
}

impl TlsState {
    /// Re-read the files, replacing the configuration if they changed.
    ///
    /// Returns whether it changed. A failed read or build keeps the current
    /// configuration, and so does a file set still being written: a change
    /// is applied only once a second read, [`SETTLE`] later, matches it.
    async fn reload(&self) -> Result<bool> {
        let files = read_files(&self.config).await?;
        self.reload_if_stable(files).await
    }

    async fn reload_if_stable(&self, files: TlsFiles) -> Result<bool> {
        let digest = files.digest();
        if digest == self.current.load().digest {
            return Ok(false);
        }
        // Kubernetes swaps a Secret volume atomically, but a file rewritten in
        // place can be read half-written, and a truncated chain or CA bundle
        // may still parse. Retry on the next tick if it moved.
        tokio::time::sleep(SETTLE).await;
        if read_files(&self.config).await? != files {
            return Ok(false);
        }
        let chain = parse_certs(&files.cert, &self.config.cert_path, "certificate")?;
        let (not_before, not_after) = super::client_identity::chain_validity(&chain)?;
        let now = SystemTime::now();
        ensure!(
            now >= not_before,
            "replacement certificate chain is not valid yet"
        );
        ensure!(now < not_after, "replacement certificate chain has expired");
        let acceptor = acceptor(&files, &self.config, chain)?;
        self.current.store(Arc::new(Loaded { digest, acceptor }));
        Ok(true)
    }
}

/// How long a changed file set must stay unchanged before it is applied.
const SETTLE: Duration = Duration::from_millis(250);

async fn reload_loop(tls: Arc<TlsState>, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    // The last failure warned about, so a file set that stays broken is
    // reported once rather than on every tick.
    let mut last_failure: Option<String> = None;
    loop {
        ticker.tick().await;
        match tls.reload().await {
            Ok(changed) => {
                if changed {
                    debug!(
                        cert = %tls.config.cert_path.display(),
                        "ingress TLS configuration reloaded; new connections will use it"
                    );
                }
                last_failure = None;
            }
            Err(err) => {
                let failure = format!("{err:#}");
                if last_failure.as_deref() == Some(failure.as_str()) {
                    debug!(
                        err = ?err,
                        cert = %tls.config.cert_path.display(),
                        "ingress TLS configuration still fails to reload"
                    );
                } else {
                    warn!(
                        err = ?err,
                        cert = %tls.config.cert_path.display(),
                        "failed to reload the ingress TLS configuration; keeping the running one"
                    );
                    last_failure = Some(failure);
                }
            }
        }
    }
}

async fn read_files(config: &TlsConfig) -> Result<TlsFiles> {
    let cert = read(&config.cert_path, "certificate").await?;
    let key = Zeroizing::new(read(&config.key_path, "private key").await?);
    let ca = match &config.ca_path {
        Some(path) => Some(read(path, "CA").await?),
        None => None,
    };
    Ok(TlsFiles { cert, key, ca })
}

async fn read(path: &Path, label: &str) -> Result<Vec<u8>> {
    tokio::fs::read(path)
        .await
        .with_context(|| format!("failed to read {label} file: {}", path.display()))
}

fn acceptor(
    files: &TlsFiles,
    config: &TlsConfig,
    cert_chain: Vec<CertificateDer<'static>>,
) -> Result<TlsAcceptor> {
    let key = PrivateKeyDer::from_pem_slice(&files.key).with_context(|| {
        format!(
            "failed to parse private key file: {}",
            config.key_path.display()
        )
    })?;

    let builder = ServerConfig::builder();
    let builder = match (&files.ca, &config.ca_path) {
        (Some(ca), Some(ca_path)) => {
            let mut roots = RootCertStore::empty();
            for cert in parse_certs(ca, ca_path, "CA")? {
                roots
                    .add(cert)
                    .with_context(|| format!("invalid CA certificate in {}", ca_path.display()))?;
            }
            let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
                .build()
                .context("failed to build the client certificate verifier")?;
            builder.with_client_cert_verifier(verifier)
        }
        _ => builder.with_no_client_auth(),
    };

    let mut server_config = builder
        .with_single_cert(cert_chain, key)
        .context("failed to create TLS configuration")?;
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

fn parse_certs(pem: &[u8], path: &Path, label: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse {label} file: {}", path.display()))?;
    ensure!(
        !certs.is_empty(),
        "no certificates found in {label} file: {}",
        path.display()
    );
    Ok(certs)
}

/// Certificates for exercising the ingress listener: a CA, a server leaf for
/// `127.0.0.1` and a client leaf, both issued by that CA.
#[cfg(test)]
pub(crate) mod test_pki {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

    pub(crate) struct TestPki {
        pub(crate) ca_path: PathBuf,
        pub(crate) cert_path: PathBuf,
        pub(crate) key_path: PathBuf,
        pub(crate) client_cert: CertificateDer<'static>,
        client_key_der: Vec<u8>,
        ca: CertifiedIssuer<'static, KeyPair>,
    }

    impl TestPki {
        pub(crate) fn new(dir: &Path) -> Self {
            let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

            let client_key = KeyPair::generate().unwrap();
            let client_cert = CertificateParams::new(vec!["gateway".to_string()])
                .unwrap()
                .signed_by(&client_key, &ca)
                .unwrap();

            let pki = Self {
                ca_path: dir.join("ca.pem"),
                cert_path: dir.join("server.crt"),
                key_path: dir.join("server.key"),
                client_cert: client_cert.der().clone(),
                client_key_der: client_key.serialize_der(),
                ca,
            };
            std::fs::write(&pki.ca_path, pki.ca.pem()).unwrap();
            pki.issue_server_cert();
            pki
        }

        /// Write a fresh server certificate and key over the current ones,
        /// returning the new certificate.
        pub(crate) fn issue_server_cert(&self) -> CertificateDer<'static> {
            self.write_server_cert(CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap())
        }

        pub(super) fn write_server_cert(
            &self,
            params: CertificateParams,
        ) -> CertificateDer<'static> {
            let key = KeyPair::generate().unwrap();
            let cert = params.signed_by(&key, &self.ca).unwrap();
            std::fs::write(&self.cert_path, cert.pem()).unwrap();
            std::fs::write(&self.key_path, key.serialize_pem()).unwrap();
            cert.der().clone()
        }

        /// A client trusting this CA's server, presenting the client
        /// certificate of `identity`, if any.
        pub(crate) fn client_config(
            &self,
            identity: Option<&TestPki>,
        ) -> Arc<rustls::ClientConfig> {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(self.ca.der().clone()).unwrap();
            let builder = rustls::ClientConfig::builder().with_root_certificates(roots);
            let config = match identity {
                Some(identity) => {
                    let key = PrivateKeyDer::try_from(identity.client_key_der.clone()).unwrap();
                    builder
                        .with_client_auth_cert(vec![identity.client_cert.clone()], key)
                        .unwrap()
                }
                None => builder.with_no_client_auth(),
            };
            Arc::new(config)
        }

        pub(crate) fn server_name() -> ServerName<'static> {
            ServerName::try_from("127.0.0.1").unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_pki::TestPki;
    use super::*;

    /// Run a handshake between `tls` and a client using `client`. Returns the
    /// certificate the server saw from the client and the one the client saw
    /// from the server.
    async fn handshake(
        tls: &IngressTls,
        client: Arc<rustls::ClientConfig>,
    ) -> Result<(Option<Vec<u8>>, Vec<u8>)> {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let acceptor = tls.acceptor();
        let connector = tokio_rustls::TlsConnector::from(client);
        let (server, client) = tokio::join!(
            acceptor.accept(server_io),
            connector.connect(TestPki::server_name(), client_io)
        );
        let server = server.context("server handshake")?;
        let client = client.context("client handshake")?;
        let seen_by_server = server
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|cert| cert.to_vec());
        let seen_by_client = client
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .context("server presented no certificate")?
            .to_vec();
        Ok((seen_by_server, seen_by_client))
    }

    #[tokio::test]
    async fn a_configured_ca_requires_a_verified_client_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let pki = TestPki::new(dir.path());
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await
                .unwrap();

        let (seen, _) = handshake(&tls, pki.client_config(Some(&pki)))
            .await
            .unwrap();
        assert_eq!(seen.as_deref(), Some(pki.client_cert.as_ref()));

        assert!(
            handshake(&tls, pki.client_config(None)).await.is_err(),
            "a client without a certificate must be refused"
        );

        let other_dir = tempfile::tempdir().unwrap();
        let other = TestPki::new(other_dir.path());
        assert!(
            handshake(&tls, pki.client_config(Some(&other)))
                .await
                .is_err(),
            "a client certificate from another CA must be refused"
        );
    }

    #[tokio::test]
    async fn without_a_ca_no_client_certificate_is_requested() {
        let dir = tempfile::tempdir().unwrap();
        let pki = TestPki::new(dir.path());
        let tls = IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path))
            .await
            .unwrap();

        let (seen, _) = handshake(&tls, pki.client_config(Some(&pki)))
            .await
            .unwrap();
        assert_eq!(seen, None);
    }

    #[tokio::test]
    async fn ca_revocation_requires_a_valid_replacement_bundle() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let other_dir = tempfile::tempdir()?;
        let other = TestPki::new(other_dir.path());
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await?;

        std::fs::remove_file(&pki.ca_path)?;
        assert!(tls.state.reload().await.is_err());
        handshake(&tls, pki.client_config(Some(&pki))).await?;
        for invalid in ["", " \n", "not a certificate"] {
            std::fs::write(&pki.ca_path, invalid)?;
            assert!(tls.state.reload().await.is_err());
            handshake(&tls, pki.client_config(Some(&pki))).await?;
        }

        std::fs::copy(&other.ca_path, &pki.ca_path)?;
        assert!(tls.state.reload().await?);
        assert!(
            handshake(&tls, pki.client_config(Some(&pki)))
                .await
                .is_err()
        );
        assert!(handshake(&tls, pki.client_config(None)).await.is_err());
        handshake(&tls, pki.client_config(Some(&other))).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_reload_serves_the_rotated_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let pki = TestPki::new(dir.path());
        let tls = IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path))
            .await
            .unwrap();
        let (_, first) = handshake(&tls, pki.client_config(None)).await.unwrap();

        assert!(
            !tls.state.reload().await.unwrap(),
            "unchanged files are not a change"
        );

        let rotated = pki.issue_server_cert();
        assert!(tls.state.reload().await.unwrap());
        let (_, served) = handshake(&tls, pki.client_config(None)).await.unwrap();
        assert_ne!(served, first);
        assert_eq!(served, rotated.to_vec());

        std::fs::write(&pki.key_path, "not a key").unwrap();
        assert!(tls.state.reload().await.is_err());
        let (_, kept) = handshake(&tls, pki.client_config(None)).await.unwrap();
        assert_eq!(
            kept,
            rotated.to_vec(),
            "a broken file set keeps the running one"
        );
    }

    #[tokio::test]
    async fn reload_keeps_serving_when_the_replacement_is_expired_or_not_yet_valid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let tls = IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path)).await?;
        let (_, original) = handshake(&tls, pki.client_config(None)).await?;

        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        for (start, end) in [(now - 2 * day, now - day), (now + day, now + 2 * day)] {
            let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])?;
            params.not_before = start.into();
            params.not_after = end.into();
            pki.write_server_cert(params);

            assert!(tls.state.reload().await.is_err());
            let (_, served) = handshake(&tls, pki.client_config(None)).await?;
            assert_eq!(served, original);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_file_set_still_being_written_is_not_applied() {
        let dir = tempfile::tempdir().unwrap();
        let pki = TestPki::new(dir.path());
        let tls = IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path))
            .await
            .unwrap();
        let (_, first) = handshake(&tls, pki.client_config(None)).await.unwrap();

        // The final files, then a valid but stale set the tick reads first,
        // standing in for a partly written chain that still parses.
        let last = pki.issue_server_cert();
        let (last_cert, last_key) = (
            std::fs::read(&pki.cert_path).unwrap(),
            std::fs::read(&pki.key_path).unwrap(),
        );
        pki.issue_server_cert();
        let first_read = read_files(&tls.state.config).await.unwrap();
        std::fs::write(&pki.key_path, last_key).unwrap();
        std::fs::write(&pki.cert_path, last_cert).unwrap();
        assert!(
            !tls.state.reload_if_stable(first_read).await.unwrap(),
            "a file set that moved between reads is not applied"
        );
        let (_, kept) = handshake(&tls, pki.client_config(None)).await.unwrap();
        assert_eq!(kept, first);

        assert!(
            tls.state.reload().await.unwrap(),
            "the next tick applies it"
        );
        let (_, served) = handshake(&tls, pki.client_config(None)).await.unwrap();
        assert_eq!(served, last.to_vec());
    }

    #[tokio::test]
    async fn polling_rotates_client_trust_and_stops_with_the_listener() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let other_dir = tempfile::tempdir()?;
        let other = TestPki::new(other_dir.path());
        let tls = IngressTls::load(
            TlsConfig::new(&pki.cert_path, &pki.key_path)
                .with_ca(&pki.ca_path)
                .with_reload_interval(Duration::from_secs(1)),
        )
        .await?;
        let initial = tls.state.current.load_full();
        std::fs::copy(&other.ca_path, &pki.ca_path)?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::ptr_eq(&initial, &tls.state.current.load_full()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        let (seen, _) = handshake(&tls, pki.client_config(Some(&other))).await?;
        assert_eq!(seen.as_deref(), Some(other.client_cert.as_ref()));
        assert!(
            handshake(&tls, pki.client_config(Some(&pki)))
                .await
                .is_err()
        );

        let state = Arc::downgrade(&tls.state);
        drop(tls);
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.strong_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn reload_intervals_below_one_second_are_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        for interval in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_millis(999),
        ] {
            let config =
                TlsConfig::new(&pki.cert_path, &pki.key_path).with_reload_interval(interval);
            let err = IngressTls::load(config).await.unwrap_err();
            assert!(err.to_string().contains("must be at least 1s"));
        }
        IngressTls::load(
            TlsConfig::new(&pki.cert_path, &pki.key_path)
                .with_reload_interval(Duration::from_secs(1)),
        )
        .await?;
        Ok(())
    }
}
