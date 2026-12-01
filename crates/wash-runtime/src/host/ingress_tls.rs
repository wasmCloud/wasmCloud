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
use tracing::{debug, error, warn};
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
    gateway_identities: Option<Arc<[String]>>,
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
            gateway_identities: None,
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

    /// Restrict which verified clients may supply `X-Workload-Id`.
    ///
    /// An identity must exactly match a DNS or URI subject alternative name
    /// in the verified leaf certificate, including a SPIFFE ID for URI SANs.
    /// Matching is case-sensitive, with no wildcard or prefix expansion and
    /// no common-name fallback. Requires [`Self::with_ca`] at listener startup.
    /// An empty list trusts no client's header. If unset, every CA-verified
    /// client may supply the header. Other clients can still send requests,
    /// but their `X-Workload-Id` headers are removed before routing.
    pub fn with_gateway_identities(mut self, identities: Vec<String>) -> Self {
        self.gateway_identities = Some(identities.into());
        self
    }

    /// The shortest interval [`TlsConfig::with_reload_interval`] accepts.
    pub const MIN_RELOAD_INTERVAL: Duration = Duration::from_secs(1);

    /// Re-read the certificate, key and CA files every `interval`, and serve
    /// new connections with them when they change.
    ///
    /// # Errors
    ///
    /// Fails if `interval` is shorter than [`TlsConfig::MIN_RELOAD_INTERVAL`].
    ///
    /// # Reload behavior
    ///
    /// Polling supports atomically relinked Kubernetes Secret volumes. A file
    /// set that fails to load is reported and the running configuration is
    /// kept. This includes a replacement certificate chain outside its
    /// validity period.
    ///
    /// To revoke a CA, supply a replacement bundle excluding it. A CA file
    /// that is deleted, empty or holds no certificates on two reloads in a row
    /// rejects every client until a bundle with certificates loads. A malformed
    /// CA file keeps the previous CA trusted and is logged as an error.
    /// CA changes also require readable, valid serving files: an unreadable
    /// key or invalid replacement chain blocks revocation, even by CA deletion.
    /// Restore valid serving files or stop the host in that case. An unchanged
    /// serving chain that has expired does not block CA changes. Existing
    /// connections retain their negotiated trust until closed.
    pub fn with_reload_interval(mut self, interval: Duration) -> Result<Self> {
        ensure!(
            interval >= Self::MIN_RELOAD_INTERVAL,
            "the ingress TLS reload interval must be at least 1s"
        );
        self.reload_interval = Some(interval);
        Ok(self)
    }
}

/// The connection an ingress request arrived on.
///
/// The ingress inserts one into every incoming request's extensions before
/// the [`Router`](crate::host::http::Router) sees it, so a router can decide
/// whether to honor routing information the caller supplied, such as a
/// gateway-set header. Use [`TlsConfig::with_gateway_identities`] to restrict
/// `X-Workload-Id` to gateway SANs when a CA issues certificates to several
/// identities. Custom routers can also check the certificate directly:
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

    /// Authorize routing headers separately from TLS client authentication.
    pub(crate) fn trusts_workload_id(&self, identities: Option<&[String]>) -> bool {
        let Some(der) = self.client_certificate() else {
            return false;
        };
        let Some(identities) = identities else {
            return true;
        };
        let Ok((remaining, cert)) = x509_parser::parse_x509_certificate(der) else {
            return false;
        };
        if !remaining.is_empty() {
            return false;
        }
        let Ok(Some(san)) = cert.subject_alternative_name() else {
            return false;
        };
        san.value.general_names.iter().any(|name| {
            use x509_parser::extensions::GeneralName;
            let (GeneralName::DNSName(name) | GeneralName::URI(name)) = name else {
                return false;
            };
            !name.is_empty() && identities.iter().any(|identity| identity == name)
        })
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
    /// Digest of the serving certificate chain alone, so a reload that keeps
    /// it does not recheck its validity period.
    cert_digest: [u8; 32],
    /// Whether this configuration rejects every client certificate.
    denies_all: bool,
    acceptor: TlsAcceptor,
}

struct TlsState {
    config: TlsConfig,
    current: ArcSwap<Loaded>,
    /// The file set whose missing or empty CA bundle was seen on the previous
    /// tick. Rejecting every client takes two ticks in a row, so a CA file
    /// rewritten in place is not mistaken for a revocation.
    pending_deny: std::sync::Mutex<Option<[u8; 32]>>,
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
        ensure!(
            config.gateway_identities.is_none() || config.ca_path.is_some(),
            "ingress gateway identities require a client CA"
        );
        let interval = config.reload_interval;
        crate::init_crypto();
        // At startup a missing or empty CA file is a configuration error, not
        // a revocation, so the host refuses to start.
        let files = read_files(&config, CaAbsence::Fail).await?;
        let chain = parse_certs(&files.cert, &config.cert_path, "certificate")?;
        let acceptor = acceptor(&files, &config, chain, CaAbsence::Fail)?;
        let state = Arc::new(TlsState {
            current: ArcSwap::from_pointee(Loaded {
                digest: files.digest(),
                cert_digest: Sha256::digest(&files.cert).into(),
                denies_all: false,
                acceptor,
            }),
            config,
            pending_deny: std::sync::Mutex::new(None),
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

    /// The immutable header policy, independent of the reload task's lifetime.
    pub(crate) fn gateway_identities(&self) -> Option<Arc<[String]>> {
        self.state.config.gateway_identities.clone()
    }
}

impl TlsState {
    /// Re-read the files, replacing the configuration if they changed.
    ///
    /// Returns whether it changed. A failed read or build keeps the current
    /// configuration, and so does a file set still being written: a change
    /// is applied only once a second read, [`SETTLE`] later, matches it.
    async fn reload(&self) -> Result<bool> {
        let files = read_files(&self.config, CaAbsence::DenyAll).await?;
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
        if read_files(&self.config, CaAbsence::DenyAll).await? != files {
            return Ok(false);
        }
        let current = self.current.load_full();
        let denies_all = has_no_ca_certs(&files);
        {
            let mut pending = self
                .pending_deny
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if denies_all && !current.denies_all && *pending != Some(digest) {
                *pending = Some(digest);
                warn!(
                    ca = ?self.config.ca_path,
                    "the ingress client CA file is missing or holds no certificates; \
                     every client will be rejected if it still is on the next reload"
                );
                return Ok(false);
            }
            *pending = None;
        }
        let chain = parse_certs(&files.cert, &self.config.cert_path, "certificate")?;
        let cert_digest: [u8; 32] = Sha256::digest(&files.cert).into();
        // Only a replacement chain is checked: a CA change must apply even
        // when the chain already being served has expired.
        if cert_digest != current.cert_digest {
            let (not_before, not_after) = super::client_identity::chain_validity(&chain)?;
            let now = SystemTime::now();
            ensure!(
                now >= not_before,
                "replacement certificate chain is not valid yet"
            );
            ensure!(now < not_after, "replacement certificate chain has expired");
        }
        let acceptor = acceptor(&files, &self.config, chain, CaAbsence::DenyAll)?;
        self.current.store(Arc::new(Loaded {
            digest,
            cert_digest,
            denies_all,
            acceptor,
        }));
        Ok(true)
    }
}

/// Whether `files` names a CA bundle with no certificates in it, which on
/// reload means rejecting every client. A malformed bundle is not one.
fn has_no_ca_certs(files: &TlsFiles) -> bool {
    files
        .ca
        .as_deref()
        .is_some_and(|ca| CertificateDer::pem_slice_iter(ca).next().is_none())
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
                } else if err.chain().any(|cause| cause.is::<CaError>()) {
                    error!(
                        err = ?err,
                        ca = ?tls.config.ca_path,
                        "failed to reload the ingress client CA; keeping the running client trust, \
                         so a CA being revoked may still be trusted"
                    );
                    last_failure = Some(failure);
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

/// What a configured CA file with no certificates means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaAbsence {
    /// A configuration error: the load fails. Used at startup.
    Fail,
    /// A revocation of every CA: all client certificates are rejected. Used
    /// on reload, so removing the bundle fails closed.
    DenyAll,
}

async fn read_files(config: &TlsConfig, absence: CaAbsence) -> Result<TlsFiles> {
    let cert = read(&config.cert_path, "certificate").await?;
    let key = Zeroizing::new(read(&config.key_path, "private key").await?);
    let ca = match &config.ca_path {
        Some(path) => match tokio::fs::read(path).await {
            Err(err)
                if absence == CaAbsence::DenyAll && err.kind() == std::io::ErrorKind::NotFound =>
            {
                Some(Vec::new())
            }
            result => Some(
                result
                    .map_err(CaError::Read)
                    .with_context(|| format!("failed to read CA file: {}", path.display()))?,
            ),
        },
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
    absence: CaAbsence,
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
            let certs = CertificateDer::pem_slice_iter(ca)
                .collect::<Result<Vec<_>, _>>()
                .map_err(CaError::Malformed)
                .with_context(|| format!("failed to parse CA file: {}", ca_path.display()))?;
            if certs.is_empty() {
                ensure!(
                    absence == CaAbsence::DenyAll,
                    "no certificates found in CA file: {}",
                    ca_path.display()
                );
                error!(
                    ca = %ca_path.display(),
                    "the ingress client CA file is missing or holds no certificates; \
                     rejecting every client certificate until a CA bundle loads"
                );
                builder.with_client_cert_verifier(Arc::new(DenyAllClients::new()))
            } else {
                let mut roots = RootCertStore::empty();
                for cert in certs {
                    roots.add(cert).map_err(CaError::Invalid).with_context(|| {
                        format!("invalid CA certificate in {}", ca_path.display())
                    })?;
                }
                let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
                    .build()
                    .context("failed to build the client certificate verifier")?;
                builder.with_client_cert_verifier(verifier)
            }
        }
        _ => builder.with_no_client_auth(),
    };

    let mut server_config = builder
        .with_single_cert(cert_chain, key)
        .context("failed to create TLS configuration")?;
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

/// A CA bundle that could not be used, kept in the error chain so the reload
/// loop can report a failed CA change at error level: until it is fixed, a CA
/// the operator meant to replace stays trusted.
#[derive(Debug)]
enum CaError {
    Read(std::io::Error),
    Malformed(rustls::pki_types::pem::Error),
    Invalid(rustls::Error),
}

impl std::fmt::Display for CaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(err) => write!(f, "{err}"),
            Self::Malformed(err) => write!(f, "malformed PEM: {err}"),
            Self::Invalid(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for CaError {}

/// Rejects every client certificate. Installed when a reload finds the CA
/// bundle removed, so revoking trust by deleting it fails closed.
#[derive(Debug)]
struct DenyAllClients {
    schemes: Vec<rustls::SignatureScheme>,
}

impl DenyAllClients {
    fn new() -> Self {
        let schemes = rustls::crypto::CryptoProvider::get_default()
            .map(|provider| {
                provider
                    .signature_verification_algorithms
                    .supported_schemes()
            })
            .unwrap_or_default();
        Self { schemes }
    }
}

impl rustls::server::danger::ClientCertVerifier for DenyAllClients {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.schemes.clone()
    }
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

        /// Another client identity issued by the same ingress CA.
        pub(crate) fn client_with_sans(
            &self,
            names: Vec<rcgen::SanType>,
        ) -> anyhow::Result<Arc<rustls::ClientConfig>> {
            let key = KeyPair::generate()?;
            let mut params = CertificateParams::new(Vec::<String>::new())?;
            params.subject_alt_names = names;
            // A matching common name must never substitute for a SAN.
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "gateway");
            let cert = params.signed_by(&key, &self.ca)?;
            let mut roots = rustls::RootCertStore::empty();
            roots.add(self.ca.der().clone())?;
            Ok(Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_client_auth_cert(
                        vec![cert.der().clone()],
                        PrivateKeyDer::try_from(key.serialize_der()).map_err(anyhow::Error::msg)?,
                    )?,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_pki::TestPki;
    use super::*;

    #[tokio::test]
    async fn gateway_identities_require_a_client_ca() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        for identities in [vec![], vec!["gateway".into()]] {
            let result = IngressTls::load(
                TlsConfig::new(&pki.cert_path, &pki.key_path).with_gateway_identities(identities),
            )
            .await;
            assert!(result.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn gateway_identity_parsing_fails_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let tls = IngressTls::load(
            TlsConfig::new(&pki.cert_path, &pki.key_path)
                .with_ca(&pki.ca_path)
                .with_gateway_identities(vec!["gateway".into()]),
        )
        .await?;
        let addr = "127.0.0.1:1234".parse()?;
        let identities = tls.gateway_identities();
        assert!(!IngressPeer::new(addr, None).trusts_workload_id(identities.as_deref()));
        let malformed = CertificateDer::from(vec![0, 1, 2]);
        assert!(
            !IngressPeer::new(addr, Some(&malformed)).trusts_workload_id(identities.as_deref())
        );
        let mut trailing = pki.client_cert.as_ref().to_vec();
        trailing.push(0);
        let trailing = CertificateDer::from(trailing);
        assert!(!IngressPeer::new(addr, Some(&trailing)).trusts_workload_id(identities.as_deref()));
        Ok(())
    }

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
    async fn removing_the_ca_bundle_rejects_every_client() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let ca_pem = std::fs::read(&pki.ca_path)?;
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await?;

        std::fs::remove_file(&pki.ca_path)?;
        // The first tick that sees it gone keeps the CA, as a file rewritten
        // in place would look the same; the second rejects every client.
        assert!(!tls.state.reload().await?);
        handshake(&tls, pki.client_config(Some(&pki))).await?;
        assert!(tls.state.reload().await?);
        assert!(
            handshake(&tls, pki.client_config(Some(&pki)))
                .await
                .is_err()
        );
        for empty in ["", " \n", "not a certificate"] {
            std::fs::write(&pki.ca_path, &ca_pem)?;
            assert!(tls.state.reload().await?);
            handshake(&tls, pki.client_config(Some(&pki))).await?;

            std::fs::write(&pki.ca_path, empty)?;
            assert!(!tls.state.reload().await?, "{empty:?}");
            handshake(&tls, pki.client_config(Some(&pki))).await?;
            assert!(tls.state.reload().await?, "{empty:?}");
            assert!(
                handshake(&tls, pki.client_config(Some(&pki)))
                    .await
                    .is_err(),
                "{empty:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_ca_written_back_in_place_is_not_a_revocation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let ca_pem = std::fs::read(&pki.ca_path)?;
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await?;

        // Truncated for one tick, then written back.
        std::fs::write(&pki.ca_path, "")?;
        assert!(!tls.state.reload().await?);
        std::fs::write(&pki.ca_path, &ca_pem)?;
        assert!(!tls.state.reload().await?);
        handshake(&tls, pki.client_config(Some(&pki))).await?;
        assert!(!tls.state.current.load().denies_all);
        Ok(())
    }

    #[tokio::test]
    async fn removing_the_ca_applies_while_the_served_certificate_is_expired() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])?;
        params.not_before = (now - 2 * day).into();
        params.not_after = (now - day).into();
        pki.write_server_cert(params);
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await?;

        std::fs::remove_file(&pki.ca_path)?;
        assert!(!tls.state.reload().await?);
        assert!(tls.state.reload().await?);
        assert!(tls.state.current.load().denies_all);
        Ok(())
    }

    #[tokio::test]
    async fn an_unreadable_ca_file_is_reported_as_a_ca_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await?;

        // A directory in its place fails to read with something other than
        // NotFound, and must not be taken for a removal.
        std::fs::remove_file(&pki.ca_path)?;
        std::fs::create_dir(&pki.ca_path)?;
        let err = tls.state.reload().await.unwrap_err();
        assert!(err.chain().any(|cause| cause.is::<CaError>()), "{err:#}");
        handshake(&tls, pki.client_config(Some(&pki))).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_malformed_ca_bundle_keeps_the_previous_ca() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        let other_dir = tempfile::tempdir()?;
        let other = TestPki::new(other_dir.path());
        let tls =
            IngressTls::load(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .await?;

        for malformed in [
            "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n",
            "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n",
        ] {
            std::fs::write(&pki.ca_path, malformed)?;
            let err = tls.state.reload().await.unwrap_err();
            assert!(
                err.chain().any(|cause| cause.is::<CaError>()),
                "{malformed:?}: {err:#}"
            );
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
    async fn an_empty_ca_bundle_fails_at_startup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = TestPki::new(dir.path());
        std::fs::write(&pki.ca_path, "")?;
        let config = TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path);
        assert!(IngressTls::load(config.clone()).await.is_err());
        std::fs::remove_file(&pki.ca_path)?;
        assert!(IngressTls::load(config).await.is_err());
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
        let first_read = read_files(&tls.state.config, CaAbsence::DenyAll)
            .await
            .unwrap();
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
                .with_reload_interval(Duration::from_secs(1))?,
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

    #[test]
    fn reload_intervals_below_one_second_are_rejected() {
        let config = TlsConfig::new("cert.pem", "key.pem");
        for interval in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_millis(999),
        ] {
            let err = config.clone().with_reload_interval(interval).unwrap_err();
            assert!(err.to_string().contains("must be at least 1s"));
        }
        let config = config
            .with_reload_interval(TlsConfig::MIN_RELOAD_INTERVAL)
            .unwrap();
        assert_eq!(config.reload_interval, Some(Duration::from_secs(1)));
    }
}
