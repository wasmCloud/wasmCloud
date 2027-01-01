//! Identity the host holds for each workload.
//!
//! An issuer mints X.509-SVIDs and JWT-SVIDs for a workload. The host keeps
//! them here, renews them before they expire, presents them on the workload's
//! behalf and never hands them to the guest. The host generates every private
//! key and sends the issuer only a certificate signing request.
//!
//! Lifecycle, per workload id:
//! 1. A start binds what the control plane granted under its reservation,
//!    through [`crate::host::Host::workload_start_with_identity`] or the
//!    washlet.
//! 2. The host admits it with the digests of the components it loaded. A digest outside the approved set refuses the
//!    start; otherwise renewal begins, one task per credential.
//! 3. [`WorkloadCredentials::renew_lease`] replaces the scheduling lease the
//!    issuer is shown, and [`WorkloadCredentials::renew_grant`] the whole
//!    grant. Once the lease expires the host asks for nothing more.
//! 4. [`WorkloadCredentials::revoke`] stops renewal and drops the material
//!    as soon as the workload starts to stop; its mTLS destinations then
//!    refuse connections until [`WorkloadCredentials::release`] forgets it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use arc_swap::{ArcSwap, ArcSwapOption};
use async_trait::async_trait;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use tracing::{debug, warn};
use zeroize::{Zeroize as _, Zeroizing};

mod lease;
pub use lease::{Ed25519LeaseVerifier, LeaseClaims, LeaseRequest, LeaseVerifier};

use crate::host::client_identity::RotatingClientIdentity;
use crate::host::egress_credential::{CredentialError, EgressCredentialSource, SecretBytes};
use crate::host::http_client::{ClientTlsConfigResolver, ConnectionCloses, DestinationTls};
use crate::host::trust_bundle::{SpiffePeer, TrustBundles, TrustDomain};

/// First wait after a failed issuance. Doubles, with jitter, up to
/// [`MAX_BACKOFF`]. Also how often an expired lease is checked again.
const RETRY: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Longest one issuer call may take.
const ISSUE_TIMEOUT: Duration = Duration::from_secs(30);

/// Renewal never comes sooner than this after an issuance, nor later than
/// half of [`MAX_LIFETIME`], whatever lifetime the issuer claims. Credentials
/// living at most this long may expire before renewal; issuers need a margin
/// above this floor to maintain uninterrupted identity.
const MIN_RENEWAL: Duration = Duration::from_secs(30);
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_LEASE_TTL: Duration = Duration::from_secs(60 * 60);
/// Validation allowance only: this never extends the lease's actual expiry.
const LEASE_CLOCK_SKEW: Duration = Duration::from_secs(60);
const MAX_JWT_AUDIENCES: usize = 16;

/// Longest a connection to a SPIFFE-verified server is reused, so a peer
/// bundle that stops being refreshed is not trusted past this through an
/// open connection.
pub const SPIFFE_CONNECTION_REUSE: Duration = Duration::from_secs(5 * 60);

/// Proof from the control plane that this host may run a workload, presented
/// to the issuer with every request. Signed leases are authenticated before
/// they are bound or renewed when a lease verifier is configured.
/// The held token is zeroized on drop; earlier transport and protobuf copies
/// are outside this type's control.
pub struct SchedulingLease {
    token: Zeroizing<Vec<u8>>,
    expires_at: SystemTime,
    signed: bool,
    sequence: Option<u64>,
}

impl SchedulingLease {
    pub fn new(token: impl Into<Vec<u8>>, expires_at: SystemTime) -> Self {
        Self {
            token: Zeroizing::new(token.into()),
            expires_at,
            signed: false,
            sequence: None,
        }
    }

    /// Use this compact signed lease as the issuer token too. Legacy opaque
    /// token bytes cannot replace or poison an authenticated lease.
    /// The expiry passed to [`Self::new`] must equal the signed `exp` as
    /// integral Unix seconds, with no subsecond component.
    pub fn with_signed_lease(mut self, signed_lease: impl Into<Vec<u8>>) -> Self {
        self.token = Zeroizing::new(signed_lease.into());
        self.signed = true;
        self
    }

    pub(crate) fn is_signed(&self) -> bool {
        self.signed
    }

    pub fn expires_at(&self) -> SystemTime {
        self.expires_at
    }

    fn is_current(&self, now: SystemTime) -> bool {
        !self.token.is_empty() && self.expires_at > now
    }
}

impl std::fmt::Debug for SchedulingLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedulingLease")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// An HTTPS destination the workload's X.509-SVID is presented to. Its server
/// certificate is verified against the host's roots, by host name, unless the
/// destination names a SPIFFE server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtlsDestination {
    host: String,
    port: u16,
    server: Option<SpiffePeer>,
}

impl MtlsDestination {
    /// An exact host name or address and port. No wildcards. An IPv6
    /// address may be given with or without brackets.
    pub fn new(host: &str, port: u16) -> anyhow::Result<Self> {
        let host = canonical_host(host).filter(|_| port != 0).ok_or_else(|| {
            anyhow::anyhow!("an mTLS destination is an exact host and a port, not {host:?}:{port}")
        })?;
        Ok(Self {
            host,
            port,
            server: None,
        })
    }

    /// Verify the server as `server` by its X.509-SVID, against the host's
    /// trust bundles, in place of the host's roots and the host name.
    pub fn with_server(mut self, server: SpiffePeer) -> Self {
        self.server = Some(server);
        self
    }

    pub fn server(&self) -> Option<&SpiffePeer> {
        self.server.as_ref()
    }

    fn matches(&self, host: &str, port: u16) -> bool {
        self.port == port && canonical_host(host).is_some_and(|host| host == self.host)
    }
}

/// `host` as a URI names it: lowercase, with no trailing dot, and an IPv6
/// address bracketed in its shortest form. `None` if it is not one host.
fn canonical_host(host: &str) -> Option<String> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<std::net::Ipv6Addr>() {
        return Some(format!("[{ip}]"));
    }
    super::egress_credential::valid_dns_host(host).then(|| host.to_ascii_lowercase())
}

/// An exact ingress DNS name may be configured as fully qualified.
fn ingress_dns_name(host: &str) -> Option<String> {
    let host = host.strip_suffix('.').unwrap_or(host);
    (super::egress_credential::valid_dns_host(host) && host.parse::<std::net::Ipv4Addr>().is_err())
        .then(|| host.to_ascii_lowercase())
}

/// Which component bytes may run as an identity.
///
/// Whatever the policy, the host hashes the bytes it loads, compiles exactly
/// those bytes, and reports their digests to the [`IdentityIssuer`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DigestPolicy {
    /// Every loaded component must have one of these digests, as
    /// `sha256:<64 lowercase hex>` of the component's bytes. An empty list is
    /// refused rather than read as [`Self::Unpinned`].
    Pinned(Vec<String>),
    /// Run whatever components the control plane scheduled.
    Unpinned,
}

impl DigestPolicy {
    fn approved(&self) -> &[String] {
        match self {
            Self::Pinned(approved) => approved,
            Self::Unpinned => &[],
        }
    }

    fn approves(&self, digest: &str) -> bool {
        match self {
            Self::Pinned(approved) => approved.iter().any(|known| known == digest),
            Self::Unpinned => true,
        }
    }
}

/// What the control plane granted one workload.
#[derive(Debug)]
#[non_exhaustive]
pub struct IdentityGrant {
    /// The namespace `identity_ref` is resolved in.
    pub(crate) namespace: Option<String>,
    /// The named `WorkloadIdentity` the workload runs as, if it names one.
    pub(crate) identity_ref: Option<String>,
    /// Which components may load. Required.
    pub(crate) digest_policy: DigestPolicy,
    /// Required.
    pub(crate) scheduling_lease: SchedulingLease,
    /// Destinations the X.509-SVID is presented to. Empty requests none.
    pub(crate) mtls_destinations: Vec<MtlsDestination>,
    /// Audiences a JWT-SVID is kept for, one SVID per audience.
    pub(crate) jwt_audiences: Vec<String>,
    /// Exact host names the host's HTTPS ingress presents the X.509-SVID
    /// for, picked by SNI. Requests on such a connection must route to this
    /// workload. Empty presents it on none.
    pub(crate) ingress_hosts: Vec<String>,
    /// Peer trust domains whose callers the ingress accepts for this
    /// workload, besides the host's own. `None` accepts every trust domain
    /// the host holds a bundle for.
    pub(crate) peer_trust_domains: Option<Vec<TrustDomain>>,
}

impl IdentityGrant {
    pub fn with_namespace(mut self, namespace: String) -> Self {
        self.namespace = Some(namespace);
        self
    }
    pub fn with_identity_ref(mut self, identity_ref: String) -> Self {
        self.identity_ref = Some(identity_ref);
        self
    }
    pub fn with_mtls_destinations(mut self, destinations: Vec<MtlsDestination>) -> Self {
        self.mtls_destinations = destinations;
        self
    }
    /// Request at most 16 audiences; a larger grant is refused at bind time.
    pub fn with_jwt_audiences(mut self, audiences: Vec<String>) -> Self {
        self.jwt_audiences = audiences;
        self
    }
    pub fn with_ingress_hosts(mut self, hosts: Vec<String>) -> Self {
        self.ingress_hosts = hosts;
        self
    }

    pub fn ingress_hosts(&self) -> &[String] {
        &self.ingress_hosts
    }

    /// Accept ingress callers only from the host's own trust domain and
    /// these peers, however many peer bundles the host holds. Empty accepts
    /// the host's own trust domain alone.
    pub fn with_peer_trust_domains(mut self, trust_domains: Vec<TrustDomain>) -> Self {
        self.peer_trust_domains = Some(trust_domains);
        self
    }

    /// `None` when the grant does not limit ingress callers by trust domain.
    pub fn peer_trust_domains(&self) -> Option<&[TrustDomain]> {
        self.peer_trust_domains.as_deref()
    }

    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }
    pub fn identity_ref(&self) -> Option<&str> {
        self.identity_ref.as_deref()
    }
    pub fn digest_policy(&self) -> &DigestPolicy {
        &self.digest_policy
    }
    pub fn scheduling_lease(&self) -> &SchedulingLease {
        &self.scheduling_lease
    }
    pub fn mtls_destinations(&self) -> &[MtlsDestination] {
        &self.mtls_destinations
    }
    pub fn jwt_audiences(&self) -> &[String] {
        &self.jwt_audiences
    }
    /// A grant pinned to `approved_digests`, which must not be empty.
    pub fn new(approved_digests: Vec<String>, scheduling_lease: SchedulingLease) -> Self {
        Self::with_policy(DigestPolicy::Pinned(approved_digests), scheduling_lease)
    }

    /// A grant for whatever components the control plane schedules; see
    /// [`DigestPolicy::Unpinned`].
    pub fn unpinned(scheduling_lease: SchedulingLease) -> Self {
        Self::with_policy(DigestPolicy::Unpinned, scheduling_lease)
    }

    fn with_policy(digest_policy: DigestPolicy, scheduling_lease: SchedulingLease) -> Self {
        Self {
            namespace: None,
            identity_ref: None,
            digest_policy,
            scheduling_lease,
            mtls_destinations: Vec::new(),
            jwt_audiences: Vec::new(),
            ingress_hosts: Vec::new(),
            peer_trust_domains: None,
        }
    }

    fn wants_x509(&self) -> bool {
        !self.mtls_destinations.is_empty() || !self.ingress_hosts.is_empty()
    }
}

/// What a signed lease must bind for `grant` to be held by `workload_id`.
fn lease_request<'a>(
    host_id: &'a str,
    workload_id: &'a str,
    owner: Option<&'a crate::types::WorkloadOwner>,
    grant: &'a IdentityGrant,
) -> LeaseRequest<'a> {
    LeaseRequest {
        host_id,
        workload_id,
        owner,
        namespace: grant.namespace.as_deref(),
        identity_ref: grant.identity_ref.as_deref(),
        approved_digests: grant.digest_policy.approved(),
        allow_any_digest: grant.digest_policy == DigestPolicy::Unpinned,
    }
}

/// Check a grant's shape and put its ingress hosts in canonical form.
fn validate_grant(grant: &mut IdentityGrant) -> anyhow::Result<()> {
    if let DigestPolicy::Pinned(approved) = &grant.digest_policy {
        anyhow::ensure!(
            !approved.is_empty(),
            "an identity grant that pins digests needs at least one"
        );
        for digest in approved {
            anyhow::ensure!(
                is_sha256_digest(digest),
                "approved digest {digest:?} is not sha256:<64 hex>"
            );
        }
    }
    anyhow::ensure!(
        grant.jwt_audiences.iter().all(|a| !a.is_empty()),
        "a JWT-SVID audience cannot be empty"
    );
    anyhow::ensure!(
        grant.jwt_audiences.len() <= MAX_JWT_AUDIENCES,
        "an identity grant may name at most {MAX_JWT_AUDIENCES} JWT-SVID audiences"
    );
    grant.ingress_hosts = grant
        .ingress_hosts
        .iter()
        .map(|host| {
            ingress_dns_name(host)
                .ok_or_else(|| anyhow::anyhow!("ingress host {host:?} is not an exact name"))
        })
        .collect::<anyhow::Result<_>>()?;
    let mut seen = std::collections::HashSet::new();
    for d in &grant.mtls_destinations {
        // The first match is used, so a duplicate could unpin a server.
        anyhow::ensure!(
            seen.insert((d.host.as_str(), d.port)),
            "mTLS destination {}:{} is listed twice",
            d.host,
            d.port
        );
    }
    Ok(())
}

/// Refuses `hosts` if another workload's identity already presents one.
/// Replicas of one identity may share a name: they present one SPIFFE ID.
fn ingress_hosts_free(
    entries: &HashMap<String, Arc<Entry>>,
    workload_id: &str,
    identity: Option<&(Option<String>, String)>,
    hosts: &[String],
) -> anyhow::Result<()> {
    if hosts.is_empty() {
        return Ok(());
    }
    for (other, entry) in entries {
        if other == workload_id || entry.released() {
            continue;
        }
        if identity.is_some() && entry.identity.as_ref() == identity {
            continue;
        }
        let presented = entry.ingress_hosts.load();
        if let Some(host) = hosts.iter().find(|host| presented.contains(host)) {
            anyhow::bail!("ingress host {host} already presents workload {other}'s identity");
        }
    }
    Ok(())
}

/// The digests of one component a workload loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoadedDigests {
    /// The component's name in the workload, or `None` for its service.
    pub component: Option<String>,
    /// `sha256:<hex>` of the bytes that run, as the host hashed them.
    pub content_digest: String,
    /// The OCI image manifest digest the host pulled the component by, if it
    /// pulled one for a start that arrived over the control plane.
    ///
    /// The host checked the manifest against this digest and the bytes against
    /// the manifest when it pulled them, and a later cache hit relies on the
    /// host's OCI cache keeping the two together. A reference that names an
    /// image index, by tag or by digest, gives the manifest selected from it,
    /// not the index's own digest. Never taken from a start request, so a
    /// native start reports none.
    pub manifest_digest: Option<String>,
}

/// What the host tells the issuer about the workload it asks for.
#[non_exhaustive]
pub struct IssueRequest<'a> {
    pub workload_id: &'a str,
    pub namespace: Option<&'a str>,
    pub identity_ref: Option<&'a str>,
    /// Digests of the components the host loaded, as `sha256:<hex>`.
    pub loaded_digests: &'a [String],
    /// The same components, each with its name, the digest of its bytes and,
    /// where the host pulled it, its OCI manifest digest. An issuer that
    /// approves by manifest digest must find one it approves on every entry.
    pub loaded_components: &'a [LoadedDigests],
    pub scheduling_lease: &'a [u8],
}

impl std::fmt::Debug for IssueRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssueRequest")
            .field("workload_id", &self.workload_id)
            .field("namespace", &self.namespace)
            .field("identity_ref", &self.identity_ref)
            .field("loaded_digests", &self.loaded_digests)
            .field("loaded_components", &self.loaded_components)
            .finish_non_exhaustive()
    }
}

/// An issued X.509-SVID: leaf first, then intermediates.
#[non_exhaustive]
pub struct X509Svid {
    pub(crate) chain: Vec<CertificateDer<'static>>,
}

/// An issued JWT-SVID. Its `aud` claim names exactly the audience asked for.
#[derive(Debug)]
#[non_exhaustive]
pub struct JwtSvid {
    pub(crate) token: super::egress_credential::SecretString,
}

impl X509Svid {
    pub fn chain(&self) -> &[CertificateDer<'_>] {
        &self.chain
    }
    pub fn new(chain: Vec<CertificateDer<'static>>) -> Self {
        Self { chain }
    }
}

impl JwtSvid {
    pub fn token(&self) -> &str {
        &self.token
    }
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: super::egress_credential::SecretString::new(token),
        }
    }
}

/// Why an issuer did not issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuerError {
    /// The issuer decided this workload may not have the credential.
    Refused(String),
    /// The issuer could not be reached or failed.
    Unavailable(String),
}

impl std::fmt::Display for IssuerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => write!(f, "issuer refused: {why}"),
            Self::Unavailable(why) => write!(f, "issuer unavailable: {why}"),
        }
    }
}

impl std::error::Error for IssuerError {}

/// Mints SVIDs for workloads this host runs.
///
/// The implementer authenticates as the host and decides, from the scheduling
/// lease alone, which identity the caller may act as. Nothing in the request
/// comes from the guest, but `workload_id`, `namespace`, `identity_ref`,
/// `loaded_digests` and `loaded_components` come from whoever may start
/// workloads on this host, so they are claims to check against the lease,
/// never grounds to issue. An
/// issuer must refuse a lease that was not minted for exactly this workload
/// id, namespace, identity and host, and digests the lease does not approve,
/// unless the lease explicitly allows any digest. Under such a lease it may
/// still refuse components by digest, against approvals of its own.
/// Calls that take longer than 30 seconds are abandoned and retried.
#[async_trait]
pub trait IdentityIssuer: Send + Sync + 'static {
    /// The SPIFFE ID the host puts in its X.509 request, for an issuer whose
    /// signing service reads the identity from the request.
    ///
    /// A key the host holds signs the request, so only the host can add the ID
    /// to it. An issuer that signs with a CA of its own sets the identity
    /// itself and keeps the default, `None`: the request then carries no name.
    /// An issuer that forwards the request to a service that takes the ID from
    /// its URI SAN, such as SPIRE's `MintX509SVID`, returns the ID here.
    ///
    /// Decide it from `request` the way [`Self::issue_x509`] does. The host
    /// puts it in the request as the only URI SAN, and discards an SVID that
    /// names any other ID. It is a claim for [`Self::issue_x509`] to check
    /// against the lease: this call authorizes nothing.
    async fn x509_spiffe_id(
        &self,
        _request: &IssueRequest<'_>,
    ) -> Result<Option<String>, IssuerError> {
        Ok(None)
    }

    /// Sign `csr_der`, a PKCS#10 request for a key the host holds.
    async fn issue_x509(
        &self,
        request: &IssueRequest<'_>,
        csr_der: &[u8],
    ) -> Result<X509Svid, IssuerError>;

    /// Mint a JWT-SVID for `audience` alone.
    async fn issue_jwt(
        &self,
        request: &IssueRequest<'_>,
        audience: &str,
    ) -> Result<JwtSvid, IssuerError>;
}

/// When the workload's scheduling lease expires, shared by its entry and
/// every credential source it hands out, so each stops at the same time.
type LeaseExpiry = Arc<Mutex<SystemTime>>;

fn read_expiry(expiry: &LeaseExpiry) -> SystemTime {
    *expiry.lock().unwrap_or_else(|e| e.into_inner())
}

/// A JWT-SVID the host renews, usable as a bearer egress credential while
/// both it and the scheduling lease are current.
struct JwtSvidSource {
    current: ArcSwapOption<(SecretBytes, SystemTime)>,
    revoked: tokio_util::sync::CancellationToken,
    lease_expiry: LeaseExpiry,
}

impl JwtSvidSource {
    fn new(lease_expiry: LeaseExpiry) -> Self {
        Self {
            current: ArcSwapOption::empty(),
            revoked: tokio_util::sync::CancellationToken::new(),
            lease_expiry,
        }
    }
}

impl JwtSvidSource {
    /// Drop the SVID and end every credential derived from it.
    fn revoke(&self) {
        self.current.store(None);
        self.revoked.cancel();
    }
}

impl EgressCredentialSource for JwtSvidSource {
    fn current(&self) -> Result<SecretBytes, CredentialError> {
        let now = SystemTime::now();
        if read_expiry(&self.lease_expiry) <= now {
            return Err(CredentialError::Unavailable);
        }
        match self.current.load().as_deref() {
            Some((token, expires)) if *expires > now => Ok(token.clone()),
            _ => Err(CredentialError::Unavailable),
        }
    }

    fn lease_expires_at(&self) -> Option<SystemTime> {
        Some(read_expiry(&self.lease_expiry))
    }

    fn revocation(&self) -> Option<super::egress_credential::CredentialRevocation> {
        Some(super::egress_credential::CredentialRevocation(
            self.revoked.child_token(),
        ))
    }
}

/// The configuration presenting one issued X.509-SVID, and its `notAfter`.
struct Presenting {
    spiffe_id: String,
    key: Arc<rustls::sign::CertifiedKey>,
    config: Arc<rustls::ClientConfig>,
    not_after: SystemTime,
}

/// Presents one fixed credential, so a connection's certificate and its
/// deadline always come from the same SVID.
#[derive(Debug)]
struct FixedClientCert(Arc<rustls::sign::CertifiedKey>);

impl FixedClientCert {
    /// `key`, gated by [`SvidKey`] so the SVID signs only while it and the
    /// workload's current authenticated lease are valid.
    fn new(
        key: &rustls::sign::CertifiedKey,
        not_after: SystemTime,
        revoked: tokio_util::sync::CancellationToken,
        lease_expiry: LeaseExpiry,
    ) -> Self {
        Self(Arc::new(rustls::sign::CertifiedKey {
            cert: key.cert.clone(),
            key: Arc::new(SvidKey {
                inner: Arc::clone(&key.key),
                validity: SvidValidity {
                    not_after,
                    revoked,
                    lease_expiry,
                },
            }),
            ocsp: key.ocsp.clone(),
        }))
    }
}

impl rustls::client::ResolvesClientCert for FixedClientCert {
    // Always present the SVID: returning `None` would send no client
    // certificate, so an expired or revoked SVID fails at signing instead.
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[rustls::SignatureScheme],
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// When one X.509-SVID stops being presentable.
#[derive(Debug, Clone)]
struct SvidValidity {
    not_after: SystemTime,
    revoked: tokio_util::sync::CancellationToken,
    /// Checked at signing too, since a handshake chosen just before the lease
    /// lapsed can reach its signature just after.
    lease_expiry: LeaseExpiry,
}

impl SvidValidity {
    fn check(&self) -> Result<(), rustls::Error> {
        let now = SystemTime::now();
        if self.revoked.is_cancelled()
            || self.not_after <= now
            || read_expiry(&self.lease_expiry) <= now
        {
            return Err(NotIssued::refuse());
        }
        Ok(())
    }
}

/// An SVID's private key that refuses to sign once the SVID or workload
/// lease has expired, or the identity is revoked, failing the handshake.
#[derive(Debug)]
struct SvidKey {
    inner: Arc<dyn rustls::sign::SigningKey>,
    validity: SvidValidity,
}

impl rustls::sign::SigningKey for SvidKey {
    fn choose_scheme(
        &self,
        offered: &[rustls::SignatureScheme],
    ) -> Option<Box<dyn rustls::sign::Signer>> {
        let inner = self.inner.choose_scheme(offered)?;
        Some(Box::new(SvidSigner {
            inner,
            validity: self.validity.clone(),
        }))
    }

    fn public_key(&self) -> Option<rustls::pki_types::SubjectPublicKeyInfoDer<'_>> {
        self.inner.public_key()
    }

    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        self.inner.algorithm()
    }
}

#[derive(Debug)]
struct SvidSigner {
    inner: Box<dyn rustls::sign::Signer>,
    validity: SvidValidity,
}

impl rustls::sign::Signer for SvidSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.validity.check()?;
        self.inner.sign(message)
    }

    fn scheme(&self) -> rustls::SignatureScheme {
        self.inner.scheme()
    }
}

type RenewalTasks = HashMap<Credential, tokio::task::JoinHandle<()>>;

/// What a renewed grant changed, to act on once it is stored.
struct GrantChange {
    added: Vec<Credential>,
    dropped: Vec<Credential>,
    /// Whether connections to mTLS destinations must check theirs again.
    destinations: bool,
    /// Whether ingress connections must check what they were served as.
    ingress: bool,
}

/// One workload's identity material.
struct Entry {
    host_id: String,
    owner: Option<crate::types::WorkloadOwner>,
    /// The grant's, kept apart so a handshake reads them with no lock.
    ingress_hosts: ArcSwap<Vec<String>>,
    /// The grant's namespace and identity_ref, when it names one.
    identity: Option<(Option<String>, String)>,
    grant: Mutex<IdentityGrant>,
    loaded: Mutex<Vec<LoadedDigests>>,
    /// Each component's name and the manifest digest the host pulled it by,
    /// which [`WorkloadCredentials::admit`] pairs with what it is given.
    pulled_manifests: Mutex<Vec<(Option<String>, Option<String>)>>,
    /// The identity, key and expiry of the same issuance.
    presenting: ArcSwapOption<Presenting>,
    /// The stamp of the latest SVID installed, from `presenting_stamps`, so
    /// pooled connections that presented a replaced SVID are closed rather
    /// than reused. Shared with `Inner::presenting_rotations`, where requests
    /// read it without a lock.
    presenting_rotation: Arc<std::sync::atomic::AtomicU64>,
    /// The host-wide stamp source: a workload id bound again stamps above
    /// every SVID its earlier binding installed.
    presenting_stamps: Arc<std::sync::atomic::AtomicU64>,
    /// Cancelled by revoke, closing every connection that presented an SVID.
    revoked: tokio_util::sync::CancellationToken,
    /// A child of `revoked` that every issued X.509-SVID's key checks before
    /// it signs. Cancelled and replaced when a renewed grant stops using one.
    x509_revoked: ArcSwap<tokio_util::sync::CancellationToken>,
    /// One for each audience the grant names now.
    jwts: Mutex<HashMap<String, Arc<JwtSvidSource>>>,
    /// Set by revoke. Every store of issued material holds this lock and
    /// checks it, so an issuance that finishes after revoke stores nothing.
    released: Mutex<bool>,
    /// `Some` once admitted: one task per credential.
    renewal: Mutex<Option<RenewalTasks>>,
    lease_changed: Arc<tokio::sync::Notify>,
    /// Wakes connections to check whether a renewal changed the grant for the
    /// destination each was made to.
    destinations_changed: Arc<tokio::sync::Notify>,
    /// The scheduling lease's expiry, kept in step with `grant`.
    lease_expiry: LeaseExpiry,
}

impl Entry {
    fn store<T>(&self, store: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let released = self.released.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(!*released, "the workload's identity was revoked");
        store()
    }

    fn released(&self) -> bool {
        *self.released.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mtls_destination(&self, host: &str, port: u16) -> Option<MtlsDestination> {
        self.grant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mtls_destinations
            .iter()
            .find(|destination| destination.matches(host, port))
            .cloned()
    }

    /// The SVID to present now, if one is unexpired and not revoked, and the
    /// scheduling lease that placed the workload here is current.
    fn presentable(&self) -> Option<Arc<Presenting>> {
        let now = SystemTime::now();
        if self.released() || self.lease_expires_at() <= now {
            return None;
        }
        self.presenting
            .load_full()
            .filter(|presenting| presenting.not_after > now)
    }

    fn lease_expires_at(&self) -> SystemTime {
        read_expiry(&self.lease_expiry)
    }

    /// Install a newly issued SVID, stamping it after it is published.
    fn set_presenting(&self, presenting: Arc<Presenting>) {
        use std::sync::atomic::Ordering;
        self.presenting.store(Some(presenting));
        let stamp = self.presenting_stamps.fetch_add(1, Ordering::Relaxed) + 1;
        self.presenting_rotation.fetch_max(stamp, Ordering::Release);
    }

    /// Stop presenting an X.509-SVID, and refuse signatures with every key
    /// issued so far, including those a handshake already selected.
    fn drop_x509(&self) {
        self.presenting.store(None);
        self.x509_revoked
            .swap(Arc::new(self.revoked.child_token()))
            .cancel();
    }

    /// Replace `current` with `grant`, which the caller has checked, revoking
    /// what it drops. Cannot fail, so a refused grant changes nothing.
    fn apply_grant(&self, current: &mut IdentityGrant, grant: IdentityGrant) -> GrantChange {
        let (mut added, mut dropped) = (Vec::new(), Vec::new());
        match (current.wants_x509(), grant.wants_x509()) {
            (false, true) => added.push(Credential::X509),
            (true, false) => {
                self.drop_x509();
                dropped.push(Credential::X509);
            }
            _ => {}
        }
        let mut jwts = self.jwts.lock().unwrap_or_else(|e| e.into_inner());
        jwts.retain(|audience, source| {
            let kept = grant.jwt_audiences.contains(audience);
            if !kept {
                source.revoke();
                dropped.push(Credential::Jwt(audience.clone()));
            }
            kept
        });
        for audience in &grant.jwt_audiences {
            if !jwts.contains_key(audience) {
                let source = JwtSvidSource::new(Arc::clone(&self.lease_expiry));
                jwts.insert(audience.clone(), Arc::new(source));
                added.push(Credential::Jwt(audience.clone()));
            }
        }
        self.ingress_hosts
            .store(Arc::new(grant.ingress_hosts.clone()));
        *self.lease_expiry.lock().unwrap_or_else(|e| e.into_inner()) =
            grant.scheduling_lease.expires_at;
        let change = GrantChange {
            added,
            dropped,
            destinations: grant.mtls_destinations != current.mtls_destinations,
            ingress: grant.ingress_hosts != current.ingress_hosts
                || grant.peer_trust_domains != current.peer_trust_domains,
        };
        *current = grant;
        change
    }

    fn admitted(&self) -> bool {
        self.renewal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn stop(&self) {
        {
            let mut released = self.released.lock().unwrap_or_else(|e| e.into_inner());
            *released = true;
            // Keep just the destination policy usable by the TLS resolver.
            self.grant
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .scheduling_lease
                .token
                .zeroize();
            // No new stamp: cancelling `revoked` below already closes every
            // connection that presented the SVID, and a stamp would replace
            // the workload's other pooled connections for nothing.
            self.presenting.store(None);
            for jwt in self.jwts.lock().unwrap_or_else(|e| e.into_inner()).values() {
                jwt.revoke();
            }
        }
        self.revoked.cancel();
        abort(&self.renewal);
    }

    /// What to show the issuer, or `None` while the lease has expired.
    fn request_parts(&self) -> Option<RequestParts> {
        let grant = self.grant.lock().unwrap_or_else(|e| e.into_inner());
        if !grant.scheduling_lease.is_current(SystemTime::now()) {
            return None;
        }
        let loaded = self
            .loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Some(RequestParts {
            namespace: grant.namespace.clone(),
            identity_ref: grant.identity_ref.clone(),
            digests: loaded.iter().map(|l| l.content_digest.clone()).collect(),
            loaded,
            lease: grant.scheduling_lease.token.clone(),
        })
    }
}

fn abort(renewal: &Mutex<Option<RenewalTasks>>) {
    let tasks = renewal.lock().unwrap_or_else(|e| e.into_inner()).take();
    for task in tasks.into_iter().flat_map(HashMap::into_values) {
        task.abort();
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        abort(&self.renewal);
    }
}

struct RequestParts {
    namespace: Option<String>,
    identity_ref: Option<String>,
    digests: Vec<String>,
    loaded: Vec<LoadedDigests>,
    lease: Zeroizing<Vec<u8>>,
}

impl RequestParts {
    fn request<'a>(&'a self, workload_id: &'a str) -> IssueRequest<'a> {
        IssueRequest {
            workload_id,
            namespace: self.namespace.as_deref(),
            identity_ref: self.identity_ref.as_deref(),
            loaded_digests: &self.digests,
            loaded_components: &self.loaded,
            scheduling_lease: &self.lease,
        }
    }
}

struct Inner {
    host: Mutex<Option<Weak<super::HostLifetime>>>,
    issuer: Arc<dyn IdentityIssuer>,
    /// Server verification for every mTLS destination without a SPIFFE
    /// server.
    host_tls: Arc<rustls::ClientConfig>,
    bundles: TrustBundles,
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    /// Each bound workload's [`Entry::presenting_rotation`], read on every
    /// outbound request without taking `entries`. Written only under it.
    presenting_rotations: ArcSwap<HashMap<String, Arc<std::sync::atomic::AtomicU64>>>,
    presenting_stamps: Arc<std::sync::atomic::AtomicU64>,
    retry: Duration,
    x509_trust: ArcSwapOption<X509Trust>,
    /// Wakes X.509 renewals waiting out a failure when the bundle is replaced.
    x509_trust_changed: Arc<tokio::sync::Notify>,
    /// Wakes ingress connections when a renewed grant changes any workload's
    /// ingress hosts or peer trust domains.
    ingress_changed: Arc<tokio::sync::Notify>,
    released_sequences: moka::sync::Cache<String, u64>,
    lease_verifier: Option<Arc<dyn LeaseVerifier>>,
    allow_legacy_leases: bool,
}

impl Inner {
    fn entry_accepts_peer(&self, entry: &Entry, trust_domain: &str) -> bool {
        let grant = entry.grant.lock().unwrap_or_else(|e| e.into_inner());
        let Some(peers) = &grant.peer_trust_domains else {
            return true;
        };
        self.x509_trust
            .load()
            .as_ref()
            .is_some_and(|trust| trust.domain == trust_domain)
            || peers.iter().any(|peer| peer.as_str() == trust_domain)
    }
}

struct X509Trust {
    domain: String,
    verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
}

/// The identity a workload currently holds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActiveIdentity {
    pub namespace: Option<String>,
    pub identity_ref: Option<String>,
    /// When the scheduling lease expires, unless it is renewed first.
    pub expires_at: SystemTime,
    /// Whether the workload's components have passed the grant's
    /// [`DigestPolicy`]. `false` while its start is still under way, before
    /// the host has hashed what it loads.
    pub admitted: bool,
}

/// The identity material for every workload on this host.
///
/// Cloning is cheap and shares the store.
#[derive(Clone)]
pub struct WorkloadCredentials {
    inner: Arc<Inner>,
}

impl WorkloadCredentials {
    /// `host_tls` supplies server verification for mTLS destinations; its own
    /// client identity, if any, is never presented.
    /// Configure [`Self::with_x509_trust`] before admitting X.509 workloads.
    pub fn new(issuer: Arc<dyn IdentityIssuer>, host_tls: Arc<rustls::ClientConfig>) -> Self {
        Self {
            inner: Arc::new(Inner {
                host: Mutex::default(),
                issuer,
                host_tls,
                bundles: TrustBundles::new(),
                entries: Mutex::default(),
                presenting_rotations: ArcSwap::default(),
                presenting_stamps: Arc::default(),
                retry: RETRY,
                x509_trust: ArcSwapOption::empty(),
                x509_trust_changed: Arc::default(),
                ingress_changed: Arc::default(),
                // No capacity eviction: a stopped workload's replay protection
                // must last the full lease lifetime, regardless of churn.
                released_sequences: moka::sync::Cache::builder()
                    .time_to_live(MAX_LEASE_TTL + LEASE_CLOCK_SKEW)
                    .build(),
                lease_verifier: None,
                allow_legacy_leases: false,
            }),
        }
    }

    /// Authenticate starts and renewals with locally configured trust. Set
    /// before cloning. Unsigned leases are refused by default with a verifier.
    pub fn with_lease_verifier(mut self, verifier: Arc<dyn LeaseVerifier>) -> anyhow::Result<Self> {
        let inner = Arc::get_mut(&mut self.inner).ok_or_else(|| {
            anyhow::anyhow!("configure lease verification before cloning the store")
        })?;
        inner.lease_verifier = Some(verifier);
        Ok(self)
    }

    /// Temporary compatibility for one release. With a verifier, unsigned
    /// leases require this explicit opt-in; signed leases always authenticate.
    /// A workload started with a signed lease can never downgrade to unsigned.
    pub fn with_legacy_leases(mut self, allow: bool) -> anyhow::Result<Self> {
        let inner = Arc::get_mut(&mut self.inner)
            .ok_or_else(|| anyhow::anyhow!("configure legacy leases before cloning the store"))?;
        inner.allow_legacy_leases = allow;
        Ok(self)
    }

    pub(super) fn attach_to_host(&self, lifetime: &Arc<super::HostLifetime>) -> anyhow::Result<()> {
        let mut host = self
            .inner
            .host
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(previous) = host.as_ref() {
            anyhow::ensure!(
                previous.upgrade().is_none(),
                "workload credentials already belong to a live host"
            );
            anyhow::ensure!(
                self.entries().is_empty(),
                "the previous host still has bound workload credentials"
            );
        }
        *host = Some(Arc::downgrade(lifetime));
        Ok(())
    }

    pub(crate) fn verifies_leases(&self) -> bool {
        self.inner.lease_verifier.is_some()
    }

    fn authenticate_lease(
        &self,
        request: &LeaseRequest<'_>,
        lease: &SchedulingLease,
    ) -> anyhow::Result<Option<u64>> {
        let now = SystemTime::now();
        anyhow::ensure!(
            lease.is_current(now),
            "the scheduling lease is empty or has expired"
        );
        validate_lease_expiry(lease, now)?;
        if !lease.signed {
            anyhow::ensure!(
                self.inner.lease_verifier.is_none() || self.inner.allow_legacy_leases,
                "a signed scheduling lease is required"
            );
            return Ok(lease.sequence);
        }
        let verifier = self
            .inner
            .lease_verifier
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("this host has no lease verifier"))?;
        let claims = verifier.verify(&lease.token)?;
        Ok(Some(claims.validate(request, lease.expires_at, now)?))
    }

    /// Verify issued X.509-SVIDs against this trust domain and CA bundle.
    /// Configure before cloning the store. Issuance fails closed without it.
    /// The trust domain is fixed for the store's lifetime; the bundle can be
    /// replaced with [`Self::replace_x509_trust_bundle`].
    pub fn with_x509_trust(
        mut self,
        trust_domain: &str,
        trust_bundle: Vec<CertificateDer<'static>>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            valid_trust_domain(trust_domain),
            "invalid SPIFFE trust domain"
        );
        let trust = X509Trust::new(trust_domain.to_owned(), trust_bundle)?;
        let inner = Arc::get_mut(&mut self.inner)
            .ok_or_else(|| anyhow::anyhow!("configure X.509 trust before cloning the store"))?;
        inner.x509_trust = ArcSwapOption::from_pointee(trust);
        Ok(self)
    }

    /// Replace the CA bundle issued X.509-SVIDs are verified against, keeping
    /// the trust domain set by [`Self::with_x509_trust`]. Takes effect at the
    /// next issuance of every workload; SVIDs already held stay presented
    /// until renewed. An issuance that failed is retried at once.
    ///
    /// To rotate the CA, install a bundle holding the old and new CAs before
    /// the issuer signs with the new one, and drop the old CA only once every
    /// SVID it signed has been renewed. Refused, keeping the current bundle,
    /// for an empty or unparseable bundle or a store with no X.509 trust.
    pub fn replace_x509_trust_bundle(
        &self,
        trust_bundle: Vec<CertificateDer<'static>>,
    ) -> anyhow::Result<()> {
        let domain = self
            .inner
            .x509_trust
            .load()
            .as_ref()
            .map(|trust| trust.domain.clone())
            .ok_or_else(|| anyhow::anyhow!("this store has no X.509 trust domain to update"))?;
        let trust = X509Trust::new(domain, trust_bundle)?;
        self.inner.x509_trust.store(Some(Arc::new(trust)));
        self.inner.x509_trust_changed.notify_waiters();
        Ok(())
    }

    #[cfg(test)]
    fn with_retry(mut self, retry: Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.retry = retry;
        }
        self
    }

    /// The trust bundles SPIFFE peers are verified against, the host's own
    /// trust domain's and each federated one's. Empty until the control plane
    /// installs them, so until then no SPIFFE peer verifies.
    pub fn trust_bundles(&self) -> &TrustBundles {
        &self.inner.bundles
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Entry>>> {
        self.inner.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn entry(&self, workload_id: &str) -> Option<Arc<Entry>> {
        self.entries().get(workload_id).cloned()
    }

    /// Record what `workload_id` was granted, under its start's reservation.
    /// Only the host binds, through [`crate::host::Host::workload_start_with_identity`]
    /// or the washlet, so nothing can replace a grant between a start's bind
    /// and its admit.
    ///
    /// Refused once the workload has been admitted: a running workload's grant
    /// changes only through [`Self::renew_lease`], [`Self::renew_grant`] or a
    /// new start. Refused too without a scheduling lease, or if it pins
    /// digests but lists none.
    pub(crate) fn bind_for_host(
        &self,
        host_id: &str,
        workload_id: &str,
        owner: Option<&crate::types::WorkloadOwner>,
        mut grant: IdentityGrant,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!workload_id.is_empty(), "workload id is required");
        anyhow::ensure!(
            !grant.scheduling_lease.token.is_empty(),
            "an identity grant needs a scheduling lease"
        );
        anyhow::ensure!(
            grant.scheduling_lease.is_current(SystemTime::now()),
            "the identity grant's scheduling lease has expired"
        );
        grant.scheduling_lease.sequence = self.authenticate_lease(
            &lease_request(host_id, workload_id, owner, &grant),
            &grant.scheduling_lease,
        )?;
        validate_grant(&mut grant)?;
        let identity = grant
            .identity_ref
            .clone()
            .map(|name| (grant.namespace.clone(), name));
        let mut entries = self.entries();
        if let Some(previous) = self.inner.released_sequences.get(workload_id) {
            anyhow::ensure!(
                grant
                    .scheduling_lease
                    .sequence
                    .is_some_and(|sequence| sequence > previous),
                "the scheduling lease sequence was already used by a released workload"
            );
        }
        if let Some(entry) = entries.get(workload_id) {
            anyhow::ensure!(
                !entry.admitted() && !entry.released(),
                "workload {workload_id} already runs with an identity, or is stopping"
            );
            if let Some(previous) = entry
                .grant
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .scheduling_lease
                .sequence
            {
                anyhow::ensure!(
                    grant
                        .scheduling_lease
                        .sequence
                        .is_some_and(|sequence| sequence > previous),
                    "the scheduling lease sequence is stale or unsigned"
                );
            }
        }
        ingress_hosts_free(
            &entries,
            workload_id,
            identity.as_ref(),
            &grant.ingress_hosts,
        )?;
        let lease_expiry: LeaseExpiry = Arc::new(Mutex::new(grant.scheduling_lease.expires_at));
        let jwts = grant
            .jwt_audiences
            .iter()
            .map(|audience| {
                let source = JwtSvidSource::new(Arc::clone(&lease_expiry));
                (audience.clone(), Arc::new(source))
            })
            .collect();
        let ingress_hosts = ArcSwap::from_pointee(grant.ingress_hosts.clone());
        let presenting_rotation = Arc::<std::sync::atomic::AtomicU64>::default();
        let revoked = tokio_util::sync::CancellationToken::new();
        self.inner.presenting_rotations.rcu(|rotations| {
            let mut rotations = (**rotations).clone();
            rotations.insert(workload_id.to_string(), Arc::clone(&presenting_rotation));
            rotations
        });
        entries.insert(
            workload_id.to_string(),
            Arc::new(Entry {
                host_id: host_id.to_owned(),
                owner: owner.cloned(),
                ingress_hosts,
                identity,
                grant: Mutex::new(grant),
                loaded: Mutex::default(),
                pulled_manifests: Mutex::default(),
                presenting: ArcSwapOption::empty(),
                presenting_rotation,
                presenting_stamps: Arc::clone(&self.inner.presenting_stamps),
                x509_revoked: ArcSwap::from_pointee(revoked.child_token()),
                revoked,
                jwts: Mutex::new(jwts),
                released: Mutex::new(false),
                renewal: Mutex::new(None),
                lease_changed: Arc::default(),
                destinations_changed: Arc::default(),
                lease_expiry,
            }),
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bind(&self, workload_id: &str, grant: IdentityGrant) -> anyhow::Result<()> {
        self.bind_for_host("host-1", workload_id, None, grant)
    }

    /// Record the manifest digest each of `workload_id`'s images was pulled
    /// by, as the component's name (`None` for the service) and its digest, to
    /// report once it is admitted. [`Self::admit`] reports none of them unless
    /// they name the components it is given, in the same order.
    ///
    /// Only for digests the host's own pull verified, under the start's
    /// reservation: an issuer may approve code by them.
    #[cfg_attr(not(feature = "washlet"), allow(dead_code))]
    pub(crate) fn record_pulled_manifests(
        &self,
        workload_id: &str,
        manifests: impl IntoIterator<Item = (Option<String>, Option<String>)>,
    ) {
        if let Some(entry) = self.entry(workload_id) {
            *entry
                .pulled_manifests
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = manifests
                .into_iter()
                .map(|(component, digest)| {
                    (component, digest.filter(|digest| is_sha256_digest(digest)))
                })
                .collect();
        }
    }

    /// Whether `workload_id` has a grant.
    pub fn is_bound(&self, workload_id: &str) -> bool {
        self.entries().contains_key(workload_id)
    }

    /// The identity `workload_id` holds now: bound, not revoked, and with a
    /// current scheduling lease. An identity bound for a start still under way
    /// counts, whether or not an SVID has been issued for it yet; its
    /// [`ActiveIdentity::admitted`] is `false` until its components are checked.
    pub fn active_identity(&self, workload_id: &str) -> Option<ActiveIdentity> {
        let entry = self.entry(workload_id)?;
        let expires_at = entry.lease_expires_at();
        if entry.released() || expires_at <= SystemTime::now() {
            return None;
        }
        let grant = entry.grant.lock().unwrap_or_else(|e| e.into_inner());
        Some(ActiveIdentity {
            namespace: grant.namespace.clone(),
            identity_ref: grant.identity_ref.clone(),
            expires_at,
            admitted: entry.admitted(),
        })
    }

    /// Whether `host:port` is one of `workload_id`'s granted mTLS
    /// destinations, whether or not an SVID is currently presentable.
    pub(crate) fn grants_mtls_destination(&self, workload_id: &str, host: &str, port: u16) -> bool {
        self.entry(workload_id)
            .is_some_and(|entry| entry.mtls_destination(host, port).is_some())
    }

    /// Replace `workload_id`'s scheduling lease with one that expires later.
    ///
    /// Refused for an empty or already expired lease, and for one that
    /// expires before the lease it replaces, so an older lease replayed
    /// cannot shorten or roll back the current one. Refused too unless
    /// `identity_ref` is the one the workload was bound with, so a renewal
    /// meant for another identity under the same id is never installed.
    /// With a verifier, authenticate every binding claim and require a higher
    /// signed sequence before changing any stored state. Expiry must be within
    /// one hour plus 60 seconds of host clock skew.
    pub fn renew_lease(
        &self,
        workload_id: &str,
        identity_ref: Option<&str>,
        mut lease: SchedulingLease,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!lease.token.is_empty(), "the scheduling lease is empty");
        anyhow::ensure!(
            lease.is_current(SystemTime::now()),
            "the scheduling lease has already expired"
        );
        validate_lease_expiry(&lease, SystemTime::now())?;
        let entry = self.entry(workload_id).ok_or_else(|| {
            anyhow::anyhow!("workload {workload_id} has no identity on this host")
        })?;
        entry.store(|| {
            let mut grant = entry.grant.lock().unwrap_or_else(|e| e.into_inner());
            anyhow::ensure!(
                grant.identity_ref.as_deref() == identity_ref,
                "the renewal names a different identity than workload {workload_id} runs as"
            );
            lease.sequence = self.authenticate_lease(
                &lease_request(&entry.host_id, workload_id, entry.owner.as_ref(), &grant),
                &lease,
            )?;
            if let Some(previous) = grant.scheduling_lease.sequence {
                anyhow::ensure!(
                    lease.sequence.is_some_and(|sequence| sequence > previous),
                    "the scheduling lease sequence is stale or unsigned"
                );
            }
            anyhow::ensure!(
                lease.expires_at >= grant.scheduling_lease.expires_at,
                "the scheduling lease expires before the one it would replace"
            );
            *entry.lease_expiry.lock().unwrap_or_else(|e| e.into_inner()) = lease.expires_at;
            grant.scheduling_lease = lease;
            entry.lease_changed.notify_waiters();
            Ok(())
        })
    }

    /// Replace `workload_id`'s grant with `grant`, its lease checked as
    /// [`Self::renew_lease`] checks one.
    ///
    /// The workload runs under the new grant at once, whether it adds to the
    /// old one or drops from it:
    ///
    /// - An added JWT-SVID audience starts being kept. A dropped one is
    ///   revoked, along with every credential derived from its SVID. Granting
    ///   it again does not bring those back: ask [`Self::jwt_source`] for the
    ///   new source and rebuild them from it.
    /// - Connections open to an added, dropped or changed mTLS destination
    ///   close, requests in flight included. A dropped destination is then an
    ///   ordinary one: the SVID is not presented to it, and its server is
    ///   verified as any other the workload may reach.
    /// - Ingress hosts and peer trust domains apply to the next handshake and
    ///   to the next request on a connection already open. A connection served
    ///   under a dropped host, or whose X.509 caller's trust domain was
    ///   dropped, closes, requests in flight included, unless another replica
    ///   of the identity still serves that host to that trust domain.
    /// - The X.509-SVID is dropped once neither a destination nor an ingress
    ///   host needs it.
    ///
    /// Refused are a grant that approves digests that leave out a loaded
    /// component, one that names another namespace or identity, and one that
    /// lifts a limit rather than widening it: [`DigestPolicy::Pinned`] to
    /// [`DigestPolicy::Unpinned`], or a list of peer trust domains to none. A
    /// refused grant changes nothing, so the workload's lease lapses unless a
    /// valid one follows.
    ///
    /// Call from within a Tokio runtime. Only Rust embedders renew a grant;
    /// the `WorkloadIdentityRenew` RPC renews the lease alone.
    pub fn renew_grant(&self, workload_id: &str, mut grant: IdentityGrant) -> anyhow::Result<()> {
        let now = SystemTime::now();
        anyhow::ensure!(
            !grant.scheduling_lease.token.is_empty(),
            "the scheduling lease is empty"
        );
        anyhow::ensure!(
            grant.scheduling_lease.is_current(now),
            "the scheduling lease has already expired"
        );
        validate_lease_expiry(&grant.scheduling_lease, now)?;
        validate_grant(&mut grant)?;
        // Checked before anything changes: an added credential needs a task.
        let runtime = tokio::runtime::Handle::try_current()
            .context("a grant is renewed from within a Tokio runtime")?;
        let entry = self.entry(workload_id).ok_or_else(|| {
            anyhow::anyhow!("workload {workload_id} has no identity on this host")
        })?;
        // Verified before taking the store's lock, which every workload shares.
        grant.scheduling_lease.sequence = self.authenticate_lease(
            &lease_request(&entry.host_id, workload_id, entry.owner.as_ref(), &grant),
            &grant.scheduling_lease,
        )?;
        // Held from here, so no bind or admit interleaves and new ingress
        // hosts are checked against every other workload's.
        let entries = self.entries();
        anyhow::ensure!(
            entries
                .get(workload_id)
                .is_some_and(|bound| Arc::ptr_eq(bound, &entry)),
            "workload {workload_id} was replaced during the renewal"
        );
        let change = entry.store(|| {
            let mut current = entry.grant.lock().unwrap_or_else(|e| e.into_inner());
            anyhow::ensure!(
                current.namespace == grant.namespace && current.identity_ref == grant.identity_ref,
                "the renewal names a different identity than workload {workload_id} runs as"
            );
            if let Some(previous) = current.scheduling_lease.sequence {
                anyhow::ensure!(
                    grant
                        .scheduling_lease
                        .sequence
                        .is_some_and(|sequence| sequence > previous),
                    "the scheduling lease sequence is stale or unsigned"
                );
            }
            anyhow::ensure!(
                grant.scheduling_lease.expires_at >= current.scheduling_lease.expires_at,
                "the scheduling lease expires before the one it would replace"
            );
            if let Some(digest) = entry
                .loaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|loaded| &loaded.content_digest)
                .find(|digest| !grant.digest_policy.approves(digest))
            {
                anyhow::bail!("the renewed grant no longer approves loaded digest {digest}");
            }
            anyhow::ensure!(
                grant.digest_policy != DigestPolicy::Unpinned
                    || current.digest_policy == DigestPolicy::Unpinned,
                "the renewed grant stops pinning component digests"
            );
            ingress_hosts_free(
                &entries,
                workload_id,
                entry.identity.as_ref(),
                &grant.ingress_hosts,
            )?;

            // Leaving the list out would accept every federated trust domain.
            anyhow::ensure!(
                grant.peer_trust_domains.is_some() || current.peer_trust_domains.is_none(),
                "the renewed grant drops the limit on peer trust domains"
            );

            Ok(entry.apply_grant(&mut current, grant))
        })?;
        entry.lease_changed.notify_waiters();
        if change.destinations {
            entry.destinations_changed.notify_waiters();
        }
        if change.ingress {
            self.inner.ingress_changed.notify_waiters();
        }

        // A workload not yet admitted starts every credential at admit.
        let mut renewal = entry.renewal.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tasks) = renewal.as_mut()
            && !entry.released()
        {
            for credential in change.dropped {
                debug!(workload_id, %credential, "renewed grant drops a credential");
                if let Some(task) = tasks.remove(&credential) {
                    task.abort();
                }
            }
            for credential in change.added {
                debug!(workload_id, %credential, "renewed grant adds a credential");
                let task = self.spawn_renewal(&runtime, &entry, workload_id, credential.clone());
                tasks.insert(credential, task);
            }
        }
        Ok(())
    }

    fn spawn_renewal(
        &self,
        runtime: &tokio::runtime::Handle,
        entry: &Arc<Entry>,
        workload_id: &str,
        credential: Credential,
    ) -> tokio::task::JoinHandle<()> {
        runtime.spawn(renew(
            Arc::downgrade(entry),
            workload_id.to_string(),
            credential,
            Arc::downgrade(&self.inner),
        ))
    }

    /// Check the digests of what loaded for `workload_id` and start renewing
    /// its credentials. Returns `false`, doing nothing, for a workload with no
    /// grant.
    ///
    /// `loaded` names each component with the digest of the bytes that will
    /// run. One the grant's [`DigestPolicy`] does not approve refuses the start.
    pub(crate) fn admit(
        &self,
        workload_id: &str,
        loaded: &[LoadedDigests],
    ) -> anyhow::Result<bool> {
        // Held throughout, so a bind cannot replace the entry being admitted.
        let entries = self.entries();
        let Some(entry) = entries.get(workload_id).cloned() else {
            return Ok(false);
        };
        anyhow::ensure!(
            !entry.released(),
            "workload {workload_id}'s identity was revoked"
        );
        anyhow::ensure!(
            !loaded.is_empty(),
            "an identity needs at least one loaded component"
        );
        let wants_x509 = {
            let grant = entry.grant.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(unapproved) = loaded
                .iter()
                .find(|loaded| !grant.digest_policy.approves(&loaded.content_digest))
            {
                let digest = &unapproved.content_digest;
                let name = unapproved.component.as_deref().unwrap_or("service");
                warn!(
                    workload_id,
                    component = name,
                    digest,
                    "refused to start a workload whose component is not approved for its identity"
                );
                anyhow::bail!(
                    "component {name} has digest {digest}, which is not approved for this \
                     workload's identity"
                );
            }
            grant.wants_x509()
        };
        let mut loaded = loaded.to_vec();
        let manifests = std::mem::take(
            &mut *entry
                .pulled_manifests
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        if manifests.len() == loaded.len()
            && manifests
                .iter()
                .zip(&loaded)
                .all(|((name, _), loaded)| *name == loaded.component)
        {
            for (component, (_, manifest)) in loaded.iter_mut().zip(manifests) {
                component.manifest_digest = manifest;
            }
        } else if !manifests.is_empty() {
            warn!(
                workload_id,
                "the pulled manifest digests do not name the loaded components; reporting none"
            );
        }
        *entry.loaded.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
        let runtime =
            tokio::runtime::Handle::try_current().context("a workload starts within a runtime")?;
        let tasks: RenewalTasks = {
            let jwts = entry.jwts.lock().unwrap_or_else(|e| e.into_inner());
            wants_x509
                .then_some(Credential::X509)
                .into_iter()
                .chain(jwts.keys().cloned().map(Credential::Jwt))
                .map(|credential| {
                    let task =
                        self.spawn_renewal(&runtime, &entry, workload_id, credential.clone());
                    (credential, task)
                })
                .collect()
        };
        let previous = {
            // Checked under the renewal lock, which a revoke takes after
            // marking the entry, so it either sees these tasks or they see it.
            let mut renewal = entry.renewal.lock().unwrap_or_else(|e| e.into_inner());
            if entry.released() {
                tasks.values().for_each(tokio::task::JoinHandle::abort);
                anyhow::bail!("workload {workload_id}'s identity was revoked");
            }
            renewal.replace(tasks)
        };
        drop(entries);
        for task in previous.into_iter().flat_map(HashMap::into_values) {
            task.abort();
        }
        Ok(true)
    }

    /// Stop renewing `workload_id`'s credentials and drop them, including
    /// any issuance still in flight. Its mTLS destinations refuse connections
    /// from then on, until [`Self::release`].
    pub fn revoke(&self, workload_id: &str) {
        if let Some(entry) = self.entry(workload_id) {
            entry.stop();
        }
    }

    /// [`Self::revoke`], then forget `workload_id`, so it can be bound again.
    pub fn release(&self, workload_id: &str) {
        let mut entries = self.entries();
        if let Some(entry) = entries.remove(workload_id) {
            self.stop_released_entry(workload_id, &entry);
        }
    }

    /// [`Self::release`] `workload_id` if it was bound but never admitted.
    pub(crate) fn release_unadmitted(&self, workload_id: &str) {
        let mut entries = self.entries();
        if entries
            .get(workload_id)
            .is_some_and(|entry| !entry.admitted())
            && let Some(entry) = entries.remove(workload_id)
        {
            self.stop_released_entry(workload_id, &entry);
        }
    }

    // Call while holding entries, so no start can bind between removing the
    // old entry and retaining its final authenticated sequence.
    fn stop_released_entry(&self, workload_id: &str, entry: &Entry) {
        entry.stop();
        self.inner.presenting_rotations.rcu(|rotations| {
            let mut rotations = (**rotations).clone();
            if rotations
                .get(workload_id)
                .is_some_and(|slot| Arc::ptr_eq(slot, &entry.presenting_rotation))
            {
                rotations.remove(workload_id);
            }
            rotations
        });
        if let Some(sequence) = entry
            .grant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scheduling_lease
            .sequence
        {
            self.inner
                .released_sequences
                .insert(workload_id.to_owned(), sequence);
        }
    }

    /// Stop all issuance while retaining the fail-closed policy during shutdown.
    pub(super) fn revoke_all(&self) {
        for entry in self.entries().values() {
            entry.stop();
        }
    }

    /// [`Self::release`] every workload, as the host stops.
    pub fn release_all(&self) {
        let mut entries = self.entries();
        for (workload_id, entry) in entries.drain() {
            self.stop_released_entry(&workload_id, &entry);
        }
    }

    /// The SPIFFE ID of `workload_id`'s current X.509-SVID.
    pub fn spiffe_id(&self, workload_id: &str) -> Option<String> {
        Some(self.entry(workload_id)?.presentable()?.spiffe_id.clone())
    }

    /// Whether a request for `workload_id` may be answered on a connection
    /// whose client authenticated `served`: only when the workload presents
    /// that SPIFFE ID itself. A replica the issuer has not yet issued an SVID
    /// never answers for a sibling's, since its identity rests only on the
    /// unsigned start message; see [`Self::awaiting_issuance`].
    pub(crate) fn serves_as(&self, workload_id: &str, served: &str) -> bool {
        self.entry(workload_id)
            .and_then(|entry| entry.presentable())
            .is_some_and(|svid| svid.spiffe_id == served)
    }

    /// Whether a new connection to `server_name` could still be served as
    /// `spiffe_id`, so one already open may stay open. Like the handshake,
    /// this counts any replica that lists the name, which during a rollout
    /// need not be the one a request routes to.
    pub(crate) fn serves_name(&self, server_name: &str, spiffe_id: &str) -> bool {
        let Some(name) = ingress_dns_name(server_name) else {
            return false;
        };
        self.entries().values().any(|entry| {
            entry.ingress_hosts.load().contains(&name)
                && entry
                    .presentable()
                    .is_some_and(|svid| svid.spiffe_id == spiffe_id)
        })
    }

    /// Notified when a renewed grant changes any workload's ingress hosts or
    /// peer trust domains.
    pub(crate) fn ingress_changed(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.inner.ingress_changed)
    }

    /// Whether `workload_id` has no SVID of its own yet while a replica of
    /// the same identity presents `served`. Ingress answers such a request
    /// with 503 instead of 421, so the client retries rather than treating
    /// the route as misdirected.
    pub(crate) fn awaiting_issuance(&self, workload_id: &str, served: &str) -> bool {
        let entries = self.entries();
        let Some(entry) = entries
            .get(workload_id)
            .filter(|e| !e.released() && e.lease_expires_at() > SystemTime::now())
        else {
            return false;
        };
        // One whose grant needs no SVID will never be issued one.
        let wants_x509 = entry
            .grant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wants_x509();
        wants_x509
            && entry.presentable().is_none()
            && entry.identity.is_some()
            && entries.values().any(|other| {
                other.identity == entry.identity
                    && other
                        .presentable()
                        .is_some_and(|svid| svid.spiffe_id == served)
            })
    }

    /// The JWT-SVID for `audience`, as a bearer credential the host keeps
    /// current. `None` when the grant does not name that audience.
    pub fn jwt_source(
        &self,
        workload_id: &str,
        audience: &str,
    ) -> Option<Arc<dyn EgressCredentialSource>> {
        let entry = self.entry(workload_id).filter(|entry| !entry.released())?;
        let source = entry
            .jwts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(audience)?
            .clone();
        Some(source)
    }

    /// The SPIFFE ID the ingress presents for `server_name`, and an
    /// X.509-SVID for it. `None` while no workload listing the name has one
    /// to present. A returned key continues to enforce SVID and lease expiry
    /// and revocation on every signature, even when retained by a resolver.
    pub fn ingress_svid(
        &self,
        server_name: &str,
    ) -> Option<(String, Arc<rustls::sign::CertifiedKey>)> {
        let name = ingress_dns_name(server_name)?;
        self.entries().values().find_map(|entry| {
            if !entry.ingress_hosts.load().contains(&name) {
                return None;
            }
            let svid = entry.presentable()?;
            Some((svid.spiffe_id.clone(), Arc::clone(&svid.key)))
        })
    }

    /// Whether any workload presenting `spiffe_id` for `server_name` accepts
    /// a caller from `trust_domain`. Replicas of one identity may hold
    /// different grants during a rollout, and the handshake comes before the
    /// request is routed to one of them.
    pub(crate) fn ingress_accepts_peer(
        &self,
        server_name: &str,
        spiffe_id: &str,
        trust_domain: &str,
    ) -> bool {
        let Some(name) = ingress_dns_name(server_name) else {
            return false;
        };
        self.entries().values().any(|entry| {
            entry.ingress_hosts.load().contains(&name)
                && entry
                    .presentable()
                    .is_some_and(|svid| svid.spiffe_id == spiffe_id)
                && self.inner.entry_accepts_peer(entry, trust_domain)
        })
    }

    /// Whether `workload_id`'s ingress accepts a caller from `trust_domain`:
    /// the host's own, or one its grant lists, or any when the grant lists
    /// none.
    pub(crate) fn accepts_peer(&self, workload_id: &str, trust_domain: &str) -> bool {
        self.entry(workload_id)
            .is_some_and(|entry| self.inner.entry_accepts_peer(&entry, trust_domain))
    }

    /// Wrap `inner` so each workload's X.509-SVID is presented to the
    /// destinations its grant names, and to no others.
    ///
    /// While there is no unexpired SVID (before the first arrives, after one
    /// lapses, and once the identity is revoked), connections to a granted
    /// destination fail their handshake rather than go out without it, and a
    /// pooled connection is closed when the SVID it presented expires.
    pub fn tls_resolver(
        &self,
        inner: Arc<dyn ClientTlsConfigResolver>,
    ) -> Arc<dyn ClientTlsConfigResolver> {
        let mut not_issued = (*self.inner.host_tls).clone();
        let provider = Arc::clone(not_issued.crypto_provider());
        not_issued
            .dangerous()
            .set_certificate_verifier(Arc::new(NotIssued(provider)));
        not_issued.client_auth_cert_resolver = RotatingClientIdentity::empty();
        not_issued.resumption = rustls::client::Resumption::disabled();
        Arc::new(IdentityTls {
            inner,
            credentials: self.clone(),
            not_issued: Arc::new(not_issued),
        })
    }
}

struct IdentityTls {
    inner: Arc<dyn ClientTlsConfigResolver>,
    credentials: WorkloadCredentials,
    not_issued: Arc<rustls::ClientConfig>,
}

impl ClientTlsConfigResolver for IdentityTls {
    fn config_for(&self, workload_id: &str) -> Arc<rustls::ClientConfig> {
        self.inner.config_for(workload_id)
    }

    fn host_config(&self) -> Arc<rustls::ClientConfig> {
        self.inner.host_config()
    }

    fn rotation(&self, workload_id: &str) -> u64 {
        // Lock-free: asked on every outbound request.
        let presenting = self
            .credentials
            .inner
            .presenting_rotations
            .load()
            .get(workload_id)
            .map_or(0, |slot| slot.load(std::sync::atomic::Ordering::Acquire));
        self.inner.rotation(workload_id) + presenting
    }

    fn host_trusts_destination_overrides(&self) -> bool {
        // The identity grant uses host trust. Other destinations fall through
        // to the wrapped resolver and retain its trust policy.
        self.inner.host_trusts_destination_overrides()
    }

    fn destination_tls(&self, workload_id: &str, host: &str, port: u16) -> Option<DestinationTls> {
        let Some(entry) = self.credentials.entry(workload_id) else {
            return self.inner.destination_tls(workload_id, host, port);
        };
        let Some(destination) = entry.mtls_destination(host, port) else {
            let mut tls = self.inner.destination_tls(workload_id, host, port)?;
            let changed = destination_changed(&entry, host, port, None);
            tls.closes = Some(match tls.closes {
                Some(closes) => Box::pin(async move {
                    tokio::select! {
                        () = closes => {}
                        () = changed => {}
                    }
                }),
                None => Box::pin(changed),
            });
            return Some(tls);
        };
        let Some(presenting) = entry.presentable() else {
            return Some(DestinationTls::new(Arc::clone(&self.not_issued)));
        };
        let mut left = presenting
            .not_after
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        let lease = presented_until(Arc::downgrade(&entry), presenting.not_after);
        let changed = destination_changed(&entry, host, port, Some(destination.clone()));
        let (config, dropped) = match destination.server() {
            None => (Arc::clone(&presenting.config), None),
            Some(server) => {
                let bundles = &self.credentials.inner.bundles;
                let mut config = (*presenting.config).clone();
                config
                    .dangerous()
                    .set_certificate_verifier(bundles.server_verifier(server.clone()));
                left = left.min(SPIFFE_CONNECTION_REUSE);
                let Some((until, dropped)) = bundles.tls_lease(server.trust_domain()) else {
                    return Some(DestinationTls::new(Arc::clone(&self.not_issued)));
                };
                left = left.min(until.duration_since(SystemTime::now()).unwrap_or_default());
                (Arc::new(config), Some(dropped))
            }
        };
        let deadline = tokio::time::Instant::now() + left;
        Some(DestinationTls {
            config,
            closes: Some(Box::pin(async move {
                let dropped = async move {
                    match dropped {
                        Some(dropped) => dropped.await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = tokio::time::sleep_until(deadline) => {}
                    () = lease => {}
                    () = changed => {}
                    () = dropped => {}
                }
            })),
        })
    }

    fn destination_tls_added(
        &self,
        workload_id: &str,
        host: &str,
        port: u16,
    ) -> Option<ConnectionCloses> {
        let inner = self.inner.destination_tls_added(workload_id, host, port);
        let Some(entry) = self.credentials.entry(workload_id) else {
            return inner;
        };
        let changed = destination_changed(&entry, host, port, None);
        Some(match inner {
            Some(inner) => Box::pin(async move {
                tokio::select! {
                    () = inner => {}
                    () = changed => {}
                }
            }),
            None => Box::pin(changed),
        })
    }
}

/// Resolves once the grant for `host:port` is no longer `granted`, so a
/// connection closes when a renewal adds, drops or changes the destination it
/// was made to: its SVID and server check are no longer the ones to use.
fn destination_changed(
    entry: &Arc<Entry>,
    host: &str,
    port: u16,
    granted: Option<MtlsDestination>,
) -> impl Future<Output = ()> + Send + Sync + 'static {
    let (entry, host) = (Arc::downgrade(entry), host.to_string());
    async move {
        loop {
            let Some(held) = entry.upgrade() else {
                return;
            };
            let destinations_changed = Arc::clone(&held.destinations_changed);
            let renewed = destinations_changed.notified();
            tokio::pin!(renewed);
            renewed.as_mut().enable();
            if held.mtls_destination(&host, port) != granted {
                return;
            }
            drop(held);
            renewed.await;
        }
    }
}

/// Resolves when a connection that presented an SVID expiring at `not_after`
/// must close: at that expiry, on revoke, or once the scheduling lease lapses
/// without being renewed.
async fn presented_until(entry: std::sync::Weak<Entry>, not_after: SystemTime) {
    loop {
        let Some(held) = entry.upgrade() else {
            return;
        };
        let revoked = held.revoked.clone();
        let lease_changed = Arc::clone(&held.lease_changed);
        let renewed = lease_changed.notified();
        tokio::pin!(renewed);
        // `notify_waiters` wakes a `Notified` from its creation, so one made
        // before the lease is read still wakes on a renewal in between.
        renewed.as_mut().enable();
        let until = not_after.min(held.lease_expires_at());
        drop(held);

        let Ok(left) = until.duration_since(SystemTime::now()) else {
            return;
        };
        if left.is_zero() || revoked.is_cancelled() {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(left) => {}
            () = &mut renewed => {}
            () = revoked.cancelled() => return,
        }
    }
}

/// Fails every handshake: the destination is granted, but there is no
/// unexpired SVID to present to it.
#[derive(Debug)]
struct NotIssued(Arc<rustls::crypto::CryptoProvider>);

impl NotIssued {
    fn refuse() -> rustls::Error {
        rustls::Error::General("the workload has no current X.509-SVID to present".into())
    }
}

impl ServerCertVerifier for NotIssued {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Err(Self::refuse())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(Self::refuse())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(Self::refuse())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

mod renewal;
use renewal::{Credential, renew};
#[cfg(test)]
use renewal::{jwt_claims, renew_in};

fn validate_lease_expiry(lease: &SchedulingLease, now: SystemTime) -> anyhow::Result<()> {
    anyhow::ensure!(
        lease.expires_at.duration_since(now).unwrap_or_default()
            <= MAX_LEASE_TTL + LEASE_CLOCK_SKEW,
        "the scheduling lease exceeds the maximum TTL of {MAX_LEASE_TTL:?} plus {LEASE_CLOCK_SKEW:?} clock skew"
    );
    Ok(())
}

impl X509Trust {
    fn new(domain: String, trust_bundle: Vec<CertificateDer<'static>>) -> anyhow::Result<Self> {
        crate::init_crypto();
        let mut roots = rustls::RootCertStore::empty();
        for cert in trust_bundle {
            roots.add(cert)?;
        }
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
        Ok(Self { domain, verifier })
    }

    fn verify(&self, chain: &[CertificateDer<'_>]) -> anyhow::Result<String> {
        let Some((leaf, intermediates)) = chain.split_first() else {
            anyhow::bail!("the issued X.509-SVID chain is empty");
        };
        let id = crate::host::trust_bundle::validated_issued_svid_id(leaf)?;
        anyhow::ensure!(
            id.trust_domain() == self.domain,
            "the issued X.509-SVID belongs to another trust domain"
        );
        self.verifier
            .verify_client_cert(leaf, intermediates, UnixTime::now())?;
        Ok(id.as_str().to_owned())
    }
}

fn valid_trust_domain(domain: &str) -> bool {
    (1..=255).contains(&domain.len())
        && domain.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'_')
        })
}

fn is_sha256_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `sha256:<hex>` of `bytes`, as the host records what it loaded and keys its
/// compiles.
pub fn sha256_digest(bytes: &[u8]) -> String {
    crate::engine::content_digest(bytes)
}

#[cfg(test)]
mod tests;
