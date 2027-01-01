use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, IsCa, Issuer, KeyPair,
    SanType,
};

use super::*;

const SPIFFE_ID: &str = "spiffe://acme.test/tenant/t1/identity/i1";

struct FakeIssuer {
    ca: Issuer<'static, KeyPair>,
    ca_der: CertificateDer<'static>,
    lifetime: Duration,
    corrupt_x509: AtomicBool,
    x509_calls: AtomicUsize,
    jwt_calls: AtomicUsize,
    seen: Mutex<Vec<String>>,
    /// When set, each issuance waits for a permit.
    gate: Option<Arc<tokio::sync::Semaphore>>,
    /// The `aud` claim minted, when not the audience asked for.
    aud: Option<serde_json::Value>,
    /// The ID [`IdentityIssuer::x509_spiffe_id`] asks the host to request.
    asks_for: Option<String>,
    /// How many times the host asked [`IdentityIssuer::x509_spiffe_id`].
    spiffe_id_calls: AtomicUsize,
    /// The ID certified, whatever the request names.
    issues_as: String,
    /// The URI SANs of each X.509 request received.
    requested_uris: Mutex<Vec<Vec<String>>>,
}

impl FakeIssuer {
    fn build(lifetime: Duration) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_der = params.self_signed(&key).unwrap().der().clone();
        Self {
            ca: Issuer::new(params, key),
            ca_der,
            lifetime,
            corrupt_x509: AtomicBool::new(false),
            x509_calls: AtomicUsize::new(0),
            jwt_calls: AtomicUsize::new(0),
            seen: Mutex::default(),
            gate: None,
            aud: None,
            asks_for: None,
            spiffe_id_calls: AtomicUsize::new(0),
            issues_as: SPIFFE_ID.to_string(),
            requested_uris: Mutex::default(),
        }
    }

    /// An issuer that asks the host to request `asks_for` and certifies
    /// `issues_as`.
    fn asking_for(asks_for: &str, issues_as: &str) -> Arc<Self> {
        Arc::new(Self {
            asks_for: Some(asks_for.to_string()),
            issues_as: issues_as.to_string(),
            ..Self::build(Duration::from_secs(60))
        })
    }

    fn new(lifetime: Duration) -> Arc<Self> {
        Arc::new(Self::build(lifetime))
    }

    fn gated(lifetime: Duration) -> (Arc<Self>, Arc<tokio::sync::Semaphore>) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let issuer = Self {
            gate: Some(Arc::clone(&gate)),
            ..Self::build(lifetime)
        };
        (Arc::new(issuer), gate)
    }

    async fn wait(&self) {
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
    }

    fn host_tls(&self) -> Arc<rustls::ClientConfig> {
        crate::init_crypto();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.ca_der.clone()).unwrap();
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }

    fn server_config(&self) -> rustls::ServerConfig {
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &self.ca)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.ca_der.clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .unwrap();
        rustls::ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap()
    }
}

#[async_trait]
impl IdentityIssuer for FakeIssuer {
    async fn x509_spiffe_id(
        &self,
        _request: &IssueRequest<'_>,
    ) -> Result<Option<String>, IssuerError> {
        self.spiffe_id_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.asks_for.clone())
    }

    async fn issue_x509(
        &self,
        request: &IssueRequest<'_>,
        csr_der: &[u8],
    ) -> Result<X509Svid, IssuerError> {
        self.x509_calls.fetch_add(1, Ordering::SeqCst);
        let mut seen = request.loaded_digests.to_vec();
        seen.extend(request.namespace.map(str::to_string));
        *self.seen.lock().unwrap() = seen;
        self.wait().await;
        let mut csr = CertificateSigningRequestParams::from_der(&csr_der.to_vec().into()).unwrap();
        self.requested_uris.lock().unwrap().push(
            csr.params
                .subject_alt_names
                .iter()
                .filter_map(|san| match san {
                    SanType::URI(uri) => Some(uri.as_str().to_string()),
                    _ => None,
                })
                .collect(),
        );
        let now = time::OffsetDateTime::now_utc();
        csr.params.not_before = now - time::Duration::seconds(1);
        csr.params.not_after = now + time::Duration::milliseconds(self.lifetime.as_millis() as i64);
        csr.params.subject_alt_names =
            vec![SanType::URI(self.issues_as.as_str().try_into().unwrap())];
        csr.params.is_ca = IsCa::ExplicitNoCa;
        csr.params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        let cert = csr.signed_by(&self.ca).unwrap();
        let mut der = cert.der().to_vec();
        if self.corrupt_x509.load(Ordering::SeqCst) {
            *der.last_mut().unwrap() ^= 1;
        }
        Ok(X509Svid {
            chain: vec![CertificateDer::from(der)],
        })
    }

    async fn issue_jwt(
        &self,
        _request: &IssueRequest<'_>,
        audience: &str,
    ) -> Result<JwtSvid, IssuerError> {
        self.jwt_calls.fetch_add(1, Ordering::SeqCst);
        self.wait().await;
        let exp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 300;
        let aud = self.aud.clone().unwrap_or_else(|| audience.into());
        Ok(JwtSvid {
            token: super::super::egress_credential::SecretString::new(jwt(
                &serde_json::json!({ "aud": aud, "exp": exp }),
            )),
        })
    }
}

fn jwt(claims: &serde_json::Value) -> String {
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.c2ln",
        enc.encode(br#"{"alg":"ES256"}"#),
        enc.encode(claims.to_string())
    )
}

fn digest(byte: u8) -> String {
    sha256_digest(&[byte])
}

fn grant(destinations: Vec<MtlsDestination>, audiences: &[&str]) -> IdentityGrant {
    IdentityGrant {
        namespace: Some("tenant-a".into()),
        identity_ref: None,
        digest_policy: DigestPolicy::Pinned(vec![digest(1)]),
        scheduling_lease: SchedulingLease::new(
            b"lease".to_vec(),
            SystemTime::now() + Duration::from_secs(600),
        ),
        mtls_destinations: destinations,
        jwt_audiences: audiences.iter().map(|a| a.to_string()).collect(),
        ingress_hosts: Vec::new(),
        peer_trust_domains: None,
    }
}

fn store(issuer: Arc<FakeIssuer>) -> WorkloadCredentials {
    let tls = issuer.host_tls();
    let ca = issuer.ca_der.clone();
    WorkloadCredentials::new(issuer, tls)
        .with_x509_trust("acme.test", vec![ca])
        .unwrap()
        .with_retry(Duration::from_millis(20))
}

/// A pulled component whose bytes hash to `digest(byte)`.
fn loaded(byte: u8) -> LoadedDigests {
    LoadedDigests {
        component: Some("app".into()),
        content_digest: digest(byte),
        manifest_digest: None,
    }
}

fn app() -> [LoadedDigests; 1] {
    [loaded(1)]
}

async fn eventually(mut check: impl FnMut() -> bool) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held");
}

/// Move `workload_id`'s lease expiry, as time passing would.
fn set_lease_expiry(credentials: &WorkloadCredentials, workload_id: &str, at: SystemTime) {
    *credentials
        .entry(workload_id)
        .unwrap()
        .lease_expiry
        .lock()
        .unwrap() = at;
}

#[tokio::test]
async fn a_component_outside_the_approved_digests_is_refused() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    assert!(
        !credentials.admit("w1", &[]).unwrap(),
        "no grant, no identity"
    );
    credentials.bind("w1", grant(vec![], &["sts"])).unwrap();
    let err = credentials.admit("w1", &[loaded(2)]).unwrap_err();
    assert!(err.to_string().contains("not approved"), "{err}");
    assert!(credentials.admit("w1", &app()).unwrap());
    assert!(
        credentials.bind("w1", grant(vec![], &[])).is_err(),
        "a running workload's grant is not replaced"
    );
}

#[tokio::test]
async fn an_unpinned_grant_admits_any_component_and_reports_its_digest() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let mut unpinned = grant(vec![], &[]).with_ingress_hosts(vec!["svc.test".into()]);
    unpinned.digest_policy = DigestPolicy::Unpinned;
    credentials.bind("w1", unpinned).unwrap();
    assert!(
        credentials.admit("w1", &[]).is_err(),
        "an identity still needs a loaded component"
    );
    assert!(credentials.admit("w1", &[loaded(7)]).unwrap());
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert_eq!(
        *issuer.seen.lock().unwrap(),
        [digest(7), "tenant-a".to_string()]
    );
    credentials.release_all();
}

/// A digest named by a start request is neither reported as a manifest digest
/// nor kept as the key the component's compile is shared under.
#[tokio::test]
async fn a_native_start_reports_only_the_digests_the_host_hashed() {
    use crate::types::{Component, Workload, WorkloadStartRequest, WorkloadState};

    let bytes = wat::parse_str("(component)").unwrap();
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    let host = crate::host::Host::builder()
        .with_workload_credentials(credentials.clone())
        .build()
        .unwrap()
        .start()
        .await
        .unwrap();
    let mut unpinned = grant(vec![], &[]);
    unpinned.digest_policy = DigestPolicy::Unpinned;
    let request = WorkloadStartRequest {
        workload_id: "w1".into(),
        workload: Workload {
            namespace: "tenant-a".into(),
            name: "app".into(),
            owner: None,
            plugin_secrets: Vec::new(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "app".into(),
                bytes: bytes.clone().into(),
                digest: Some(sha256_digest(b"claimed")),
                ..Default::default()
            }],
            host_interfaces: Vec::new(),
            volumes: Vec::new(),
        },
    };
    let started = host
        .workload_start_with_identity(request, unpinned)
        .await
        .unwrap();
    assert_eq!(
        started.workload_status.workload_state,
        WorkloadState::Running,
        "{}",
        started.workload_status.message
    );

    let parts = credentials.entry("w1").unwrap().request_parts().unwrap();
    let request = parts.request("w1");
    assert_eq!(request.loaded_digests, [sha256_digest(&bytes)]);
    assert!(
        request
            .loaded_components
            .iter()
            .all(|loaded| loaded.manifest_digest.is_none())
    );
    host.stop().await.unwrap();
}

#[tokio::test]
async fn pulled_manifest_digests_stay_paired_with_their_components() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    let manifest = sha256_digest(b"manifest");
    let service = LoadedDigests {
        component: None,
        ..loaded(2)
    };
    let mut unpinned = grant(vec![], &[]);
    unpinned.digest_policy = DigestPolicy::Unpinned;
    credentials.bind("w1", unpinned).unwrap();
    let pulled = |service: Option<String>| {
        [
            (Some("app".to_string()), Some("not-a-digest".to_string())),
            (service, Some(manifest.clone())),
        ]
    };
    credentials.record_pulled_manifests("w1", pulled(None));
    credentials
        .admit("w1", &[loaded(1), service.clone()])
        .unwrap();

    let parts = credentials.entry("w1").unwrap().request_parts().unwrap();
    let request = parts.request("w1");
    assert_eq!(request.loaded_digests, [digest(1), digest(2)]);
    assert_eq!(
        request.loaded_components,
        [
            loaded(1),
            LoadedDigests {
                manifest_digest: Some(manifest.clone()),
                ..service.clone()
            }
        ]
    );

    // Digests recorded for other components than the ones loaded, or in
    // another order, are reported for none of them.
    let mut unpinned = grant(vec![], &[]);
    unpinned.digest_policy = DigestPolicy::Unpinned;
    credentials.bind("w2", unpinned).unwrap();
    credentials.record_pulled_manifests("w2", pulled(Some("sidecar".into())));
    credentials
        .admit("w2", &[loaded(1), service.clone()])
        .unwrap();
    let parts = credentials.entry("w2").unwrap().request_parts().unwrap();
    assert_eq!(parts.request("w2").loaded_components, [loaded(1), service]);
    credentials.release_all();
}

#[tokio::test]
async fn a_grant_needs_a_lease_and_well_formed_digests() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    let mut bad = grant(vec![], &[]);
    bad.digest_policy = DigestPolicy::Pinned(vec!["latest".into()]);
    assert!(credentials.bind("w1", bad).is_err());
    let mut upper = grant(vec![], &[]);
    upper.digest_policy = DigestPolicy::Pinned(vec![
        digest(1).to_ascii_uppercase().replace("SHA256", "sha256"),
    ]);
    assert!(credentials.bind("w1", upper).is_err());
    let mut none = grant(vec![], &[]);
    none.digest_policy = DigestPolicy::Pinned(Vec::new());
    assert!(credentials.bind("w1", none).is_err());
    let mut unleased = grant(vec![], &[]);
    unleased.scheduling_lease = SchedulingLease::new(Vec::new(), SystemTime::now());
    assert!(credentials.bind("w1", unleased).is_err());
    assert!(!credentials.is_bound("w1"));
    assert!(
        credentials
            .renew_lease(
                "w1",
                None,
                SchedulingLease::new(b"x".to_vec(), SystemTime::now())
            )
            .is_err(),
        "not bound"
    );
}

#[tokio::test]
async fn the_jwt_svid_is_a_bearer_source_until_release() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    credentials
        .bind("w1", grant(vec![], &["sts.amazonaws.com"]))
        .unwrap();
    assert!(credentials.jwt_source("w1", "other").is_none());
    let source = credentials.jwt_source("w1", "sts.amazonaws.com").unwrap();
    assert_eq!(source.current(), Err(CredentialError::Unavailable));
    credentials.admit("w1", &app()).unwrap();
    eventually(|| source.current().is_ok()).await;
    let token = String::from_utf8(source.current().unwrap().as_bytes().to_vec()).unwrap();
    assert_eq!(jwt_claims(&token).unwrap().aud, ["sts.amazonaws.com"]);
    assert_eq!(
        issuer.x509_calls.load(Ordering::SeqCst),
        0,
        "no mTLS destinations"
    );

    credentials.release("w1");
    assert_eq!(source.current(), Err(CredentialError::Unavailable));
    assert!(!credentials.is_bound("w1"));
}

/// The JWT-SVID stops being served with the scheduling lease, however long
/// the token has left, and a renewed lease keeps it served.
#[tokio::test]
async fn the_jwt_svid_is_served_only_under_a_current_lease() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    let sources = ["lapses", "renewed"].map(|workload_id| {
        let granted = grant(vec![], &["sts.amazonaws.com"]);
        let expires = granted.scheduling_lease.expires_at();
        credentials.bind(workload_id, granted).unwrap();
        assert_eq!(
            credentials.entry(workload_id).unwrap().lease_expires_at(),
            expires
        );
        credentials.admit(workload_id, &app()).unwrap();
        credentials
            .jwt_source(workload_id, "sts.amazonaws.com")
            .unwrap()
    });
    let [lapses, renewed] = &sources;
    eventually(|| lapses.current().is_ok() && renewed.current().is_ok()).await;

    for workload_id in ["lapses", "renewed"] {
        set_lease_expiry(&credentials, workload_id, SystemTime::now());
    }
    assert_eq!(lapses.current(), Err(CredentialError::Unavailable));
    assert_eq!(renewed.current(), Err(CredentialError::Unavailable));

    credentials
        .renew_lease(
            "renewed",
            None,
            SchedulingLease::new(
                b"long".to_vec(),
                SystemTime::now() + Duration::from_secs(600),
            ),
        )
        .unwrap();
    assert_eq!(lapses.current(), Err(CredentialError::Unavailable));
    assert!(renewed.current().is_ok());
}

#[tokio::test]
async fn a_jwt_svid_for_more_than_its_audience_is_refused() {
    let issuer = Arc::new(FakeIssuer {
        aud: Some(serde_json::json!(["sts.amazonaws.com", "other"])),
        ..FakeIssuer::build(Duration::from_secs(60))
    });
    let credentials = store(Arc::clone(&issuer));
    credentials
        .bind("w1", grant(vec![], &["sts.amazonaws.com"]))
        .unwrap();
    let source = credentials.jwt_source("w1", "sts.amazonaws.com").unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| issuer.jwt_calls.load(Ordering::SeqCst) >= 2).await;
    assert_eq!(source.current(), Err(CredentialError::Unavailable));
}

#[tokio::test]
async fn release_drops_an_issuance_still_in_flight() {
    let (issuer, gate) = FakeIssuer::gated(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let destination = MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .bind("w1", grant(vec![destination], &["aud"]))
        .unwrap();
    let source = credentials.jwt_source("w1", "aud").unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| {
        issuer.x509_calls.load(Ordering::SeqCst) == 1
            && issuer.jwt_calls.load(Ordering::SeqCst) == 1
    })
    .await;

    credentials.release("w1");
    gate.add_permits(10);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(source.current(), Err(CredentialError::Unavailable));
    assert_eq!(credentials.spiffe_id("w1"), None);
    assert_eq!(
        issuer.x509_calls.load(Ordering::SeqCst),
        1,
        "renewal stopped"
    );
    assert_eq!(
        issuer.jwt_calls.load(Ordering::SeqCst),
        1,
        "renewal stopped"
    );

    credentials
        .bind("w1", grant(vec![], &["aud"]))
        .expect("a released id can be bound again");
}

#[tokio::test]
async fn one_credential_waiting_on_the_issuer_does_not_hold_up_another() {
    struct SlowX509(Arc<FakeIssuer>);
    #[async_trait]
    impl IdentityIssuer for SlowX509 {
        async fn issue_x509(
            &self,
            _request: &IssueRequest<'_>,
            _csr_der: &[u8],
        ) -> Result<X509Svid, IssuerError> {
            std::future::pending().await
        }
        async fn issue_jwt(
            &self,
            request: &IssueRequest<'_>,
            audience: &str,
        ) -> Result<JwtSvid, IssuerError> {
            self.0.issue_jwt(request, audience).await
        }
    }
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let tls = issuer.host_tls();
    let ca = issuer.ca_der.clone();
    let credentials = WorkloadCredentials::new(Arc::new(SlowX509(issuer)), tls)
        .with_x509_trust("acme.test", vec![ca])
        .unwrap();
    let destination = MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .bind("w1", grant(vec![destination], &["aud"]))
        .unwrap();
    let source = credentials.jwt_source("w1", "aud").unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| source.current().is_ok()).await;
}

#[tokio::test]
async fn an_expired_scheduling_lease_asks_the_issuer_nothing() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let mut expiring = grant(vec![], &["aud"]);
    expiring.scheduling_lease = SchedulingLease::new(
        b"old".to_vec(),
        SystemTime::now() + Duration::from_millis(200),
    );
    credentials.bind("w1", expiring).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    credentials.admit("w1", &app()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(issuer.jwt_calls.load(Ordering::SeqCst), 0);

    credentials
        .renew_lease(
            "w1",
            None,
            SchedulingLease::new(b"new".to_vec(), SystemTime::now() + Duration::from_secs(60)),
        )
        .unwrap();
    eventually(|| issuer.jwt_calls.load(Ordering::SeqCst) > 0).await;
}

/// Renewal is timed from the answer, not from the request: the wait on a slow
/// issuer comes out of neither the SVID's life nor the next renewal.
#[tokio::test]
async fn a_slow_issuance_renews_half_way_through_the_remaining_validity() {
    const LIFETIME: Duration = Duration::from_secs(100);
    const ISSUER_DELAY: Duration = Duration::from_secs(4);
    let (issuer, gate) = FakeIssuer::gated(LIFETIME);
    let credentials = store(Arc::clone(&issuer));
    bind_and_admit(&credentials);
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) == 1).await;
    // Real time, because an SVID's validity is on the system clock.
    tokio::time::sleep(ISSUER_DELAY).await;
    gate.add_permits(1);
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert_eq!(credentials.spiffe_id("w1").as_deref(), Some(SPIFFE_ID));
    assert_eq!(
        *issuer.seen.lock().unwrap(),
        vec![digest(1), "tenant-a".to_string()]
    );

    // `notAfter` is in whole seconds, so half the validity is up to half a
    // second short of `LIFETIME / 2`. Counting from the request instead would
    // add `ISSUER_DELAY / 2`.
    tokio::time::pause();
    tokio::time::advance(LIFETIME / 2 - Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(issuer.x509_calls.load(Ordering::SeqCst), 1, "too early");
    tokio::time::advance(Duration::from_millis(1500)).await;
    settle().await;
    assert_eq!(issuer.x509_calls.load(Ordering::SeqCst), 2, "too late");
}

/// Let every task that is ready run, without moving a paused clock.
async fn settle() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn renewal_is_bounded() {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    assert_eq!(
        renew_in(at, at + Duration::from_secs(600)),
        Duration::from_secs(300)
    );
    assert_eq!(renew_in(at, at), MIN_RENEWAL);
    assert_eq!(renew_in(at, at - Duration::from_secs(5)), MIN_RENEWAL);
    assert_eq!(
        renew_in(at, at + Duration::from_secs(365 * 24 * 3600)),
        MAX_LIFETIME / 2
    );
}

/// Serve TLS on `listener`, reporting each accepted client's SPIFFE ID.
fn serve(
    listener: tokio::net::TcpListener,
    config: rustls::ServerConfig,
) -> tokio::sync::mpsc::UnboundedReceiver<String> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let (seen, observed) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let peer = tls.get_ref().1.peer_certificates().unwrap()[0].clone();
                let _ = seen.send(
                    crate::host::trust_bundle::svid_id(&peer)
                        .unwrap()
                        .to_string(),
                );
                // Keep-alive, so a pooled connection is reused until it closes.
                loop {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = tls.read_u8().await else {
                            return;
                        };
                        request.push(byte);
                    }
                    if tls
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    observed
}

#[tokio::test]
async fn the_x509_svid_is_presented_only_to_granted_destinations() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let destination = MtlsDestination::new("127.0.0.1", port).unwrap();
    credentials
        .bind("w1", grant(vec![destination], &[]))
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let inner: Arc<dyn ClientTlsConfigResolver> =
        Arc::new(crate::host::http_client::default_client_tls_config());
    let resolver = credentials.tls_resolver(inner);
    assert!(
        resolver
            .config_for_destination("w1", "127.0.0.1", port + 1)
            .is_none()
    );
    assert!(
        resolver
            .config_for_destination("w2", "127.0.0.1", port)
            .is_none()
    );
    let config = resolver
        .config_for_destination("w1", "127.0.0.1", port)
        .unwrap();

    let mut observed = serve(listener, issuer.server_config());
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(config);
    let _tls = connector
        .connect("127.0.0.1".try_into().unwrap(), stream)
        .await
        .unwrap();
    assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID);

    credentials.revoke("w1");
    let refusing = resolver
        .config_for_destination("w1", "127.0.0.1", port)
        .expect("a revoked workload's destination still refuses");
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    assert!(
        tokio_rustls::TlsConnector::from(refusing)
            .connect("127.0.0.1".try_into().unwrap(), stream)
            .await
            .is_err()
    );

    credentials.release("w1");
    assert!(
        resolver
            .config_for_destination("w1", "127.0.0.1", port)
            .is_none()
    );
}

/// Once the SVID lapses with no renewal, the destination is refused again
/// and the pooled connection that presented it is closed.
#[tokio::test]
async fn an_expired_x509_svid_is_never_presented() {
    let (issuer, gate) = FakeIssuer::gated(Duration::from_millis(1500));
    let credentials = store(Arc::clone(&issuer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut observed = serve(listener, issuer.server_config());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", port).unwrap()], &[]),
        )
        .unwrap();
    gate.add_permits(1);
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
    let closes = |resolver: &Arc<dyn ClientTlsConfigResolver>| {
        resolver
            .destination_tls("w1", "127.0.0.1", port)
            .unwrap()
            .closes
            .is_some()
    };
    assert!(closes(&resolver));
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        Arc::clone(&resolver),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    let send = || {
        let request = hyper::Request::builder()
            .uri(format!("https://127.0.0.1:{port}/"))
            .body(wasmtime_wasi_http::WasiBody::default())
            .unwrap();
        let client = clients.client("w1");
        async move {
            tokio::time::timeout(Duration::from_secs(5), client.send_request(request, None))
                .await
                .unwrap()
        }
    };
    let (response, _io) = send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID);

    // The renewal waits on the gate, so the SVID lapses.
    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert!(credentials.spiffe_id("w1").is_none());
    assert!(!credentials.serves_as("w1", SPIFFE_ID));
    assert!(!closes(&resolver), "only the refusing config is left");
    assert!(send().await.is_err(), "neither reused nor reissued");
}

/// A host whose scheduling lease lapses stops presenting the SVID it holds,
/// however long that SVID has left, and closes connections that presented it.
#[tokio::test]
async fn an_svid_is_not_presented_past_its_scheduling_lease() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut observed = serve(listener, issuer.server_config());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", port).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        Arc::clone(&resolver),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    let send = || {
        let request = hyper::Request::builder()
            .uri(format!("https://127.0.0.1:{port}/"))
            .body(wasmtime_wasi_http::WasiBody::default())
            .unwrap();
        let client = clients.client("w1");
        async move {
            tokio::time::timeout(Duration::from_secs(5), client.send_request(request, None))
                .await
                .unwrap()
        }
    };
    // Real time, because the open connection has to close at the expiry. The
    // window starts once the SVID is issued, so it covers one request only.
    const LEFT: Duration = Duration::from_millis(1500);
    set_lease_expiry(&credentials, "w1", SystemTime::now() + LEFT);
    let (response, _io) = send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID);

    tokio::time::sleep(LEFT + Duration::from_millis(200)).await;
    assert!(credentials.spiffe_id("w1").is_none());
    assert!(send().await.is_err(), "neither reused nor presented again");
}

/// Renewing the lease keeps the SVID presentable past the lease it replaced.
#[tokio::test]
async fn a_renewed_lease_keeps_the_svid_presentable() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    bind_and_admit(&credentials);
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    set_lease_expiry(&credentials, "w1", SystemTime::now());
    assert!(credentials.spiffe_id("w1").is_none());
    credentials
        .renew_lease(
            "w1",
            None,
            SchedulingLease::new(
                b"long".to_vec(),
                SystemTime::now() + Duration::from_secs(600),
            ),
        )
        .unwrap();
    assert!(credentials.spiffe_id("w1").is_some());
}

/// A connection's close is fixed when it is made, at its SVID's expiry,
/// however long the pool waits before first polling it.
#[tokio::test]
async fn a_connections_close_is_fixed_when_it_is_made() {
    let issuer = FakeIssuer::new(Duration::from_secs(3));
    let credentials = store(Arc::clone(&issuer));
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", 8443).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
    let closes = resolver
        .destination_tls("w1", "127.0.0.1", 8443)
        .unwrap()
        .closes
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    tokio::time::timeout(Duration::from_millis(1800), closes)
        .await
        .expect("closes at the SVID's expiry, not a lifetime after the first poll");
}

#[tokio::test]
async fn revocation_interrupts_a_pending_tls_handshake() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", port).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
    let tls = resolver.destination_tls("w1", "127.0.0.1", port).unwrap();
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        resolver,
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    let client = clients.client("w1");
    let request = hyper::Request::builder()
        .uri(format!("https://127.0.0.1:{port}/"))
        .body(wasmtime_wasi_http::WasiBody::default())
        .unwrap();
    let send = client.send_request(request, None);
    tokio::pin!(send);
    let (_socket, _) = tokio::select! {
        accepted = listener.accept() => accepted.unwrap(),
        _ = &mut send => panic!("the handshake completed without a server"),
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("the client never connected"),
    };
    let signer = || {
        tls.config
            .client_auth_cert_resolver
            .resolve(&[], &[])
            .expect("the SVID is always presented, never an empty certificate")
            .key
            .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
            .expect("the SVID's key signs ECDSA P-256")
    };
    assert!(signer().sign(b"handshake").is_ok());
    credentials.revoke("w1");
    assert!(
        signer().sign(b"handshake").is_err(),
        "a revoked SVID fails the handshake at signing"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .expect("revocation must wake the stalled handshake")
            .is_err()
    );
}

/// A revoke closes the connections that presented the SVID, idle or not.
#[tokio::test]
async fn revoking_an_identity_closes_its_pooled_connections() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut observed = serve(listener, issuer.server_config());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", port).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        credentials.tls_resolver(Arc::new(issuer.host_tls())),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    let send = || {
        let request = hyper::Request::builder()
            .uri(format!("https://127.0.0.1:{port}/"))
            .body(wasmtime_wasi_http::WasiBody::default())
            .unwrap();
        let client = clients.client("w1");
        async move {
            tokio::time::timeout(Duration::from_secs(5), client.send_request(request, None))
                .await
                .unwrap()
        }
    };
    let (response, _io) = send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID);
    drop(response);
    let (reused, _io) = send().await.unwrap();
    assert_eq!(reused.status(), 200);
    assert!(observed.try_recv().is_err(), "the connection was reused");
    drop(reused);

    credentials.revoke("w1");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(send().await.is_err(), "the pooled connection was closed");
}

#[tokio::test]
async fn a_scheduling_lease_only_moves_forward() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(issuer);
    let now = SystemTime::now();
    let mut expired = grant(vec![], &["aud"]);
    expired.scheduling_lease = SchedulingLease::new(b"old".to_vec(), now);
    assert!(credentials.bind("w1", expired).is_err());

    credentials.bind("w1", grant(vec![], &["aud"])).unwrap();
    let lease = |token: &[u8], at: SystemTime| SchedulingLease::new(token.to_vec(), at);
    assert!(
        credentials
            .renew_lease("w1", None, lease(b"", now + Duration::from_secs(900)))
            .is_err()
    );
    assert!(
        credentials
            .renew_lease("w1", None, lease(b"past", now))
            .is_err()
    );
    assert!(
        credentials
            .renew_lease("w1", None, lease(b"older", now + Duration::from_secs(60)))
            .is_err(),
        "expires before the lease it replaces"
    );
    credentials
        .renew_lease("w1", None, lease(b"newer", now + Duration::from_secs(900)))
        .unwrap();
    assert!(
        credentials
            .renew_lease("w2", None, lease(b"x", now + Duration::from_secs(900)))
            .is_err()
    );
}

#[tokio::test]
async fn a_renewal_must_name_the_bound_identity() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    credentials
        .bind(
            "w1",
            grant(vec![], &["aud"]).with_identity_ref("payments".into()),
        )
        .unwrap();
    let lease =
        || SchedulingLease::new(b"x".to_vec(), SystemTime::now() + Duration::from_secs(900));
    assert!(credentials.renew_lease("w1", None, lease()).is_err());
    assert!(
        credentials
            .renew_lease("w1", Some("billing"), lease())
            .is_err()
    );
    credentials
        .renew_lease("w1", Some("payments"), lease())
        .unwrap();
}

#[tokio::test]
async fn a_revoked_identity_cannot_be_rebound_until_released() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    credentials.bind("w1", grant(vec![], &["aud"])).unwrap();
    let source = credentials.jwt_source("w1", "aud").unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| source.current().is_ok()).await;

    assert!(!source.is_revoked());
    credentials.revoke("w1");
    assert_eq!(source.current(), Err(CredentialError::Unavailable));
    assert!(source.is_revoked(), "so an STS refresh built on it stops");
    assert!(credentials.jwt_source("w1", "aud").is_none());
    assert!(credentials.bind("w1", grant(vec![], &["aud"])).is_err());
    assert!(credentials.admit("w1", &app()).is_err());
    let lease = SchedulingLease::new(b"x".to_vec(), SystemTime::now() + Duration::from_secs(900));
    assert!(credentials.renew_lease("w1", None, lease).is_err());

    credentials.release("w1");
    credentials.bind("w1", grant(vec![], &["aud"])).unwrap();
}

#[tokio::test]
async fn release_all_drops_every_identity_and_frees_the_issuer() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let issued = |id: &str| {
        credentials
            .jwt_source(id, "aud")
            .is_some_and(|source| source.current().is_ok())
    };
    for id in ["w1", "w2"] {
        credentials.bind(id, grant(vec![], &["aud"])).unwrap();
        credentials.admit(id, &app()).unwrap();
    }
    eventually(|| issued("w1") && issued("w2")).await;
    credentials.release_all();
    assert!(!credentials.is_bound("w1") && !credentials.is_bound("w2"));

    // Renewal tasks hold the store weakly, so dropping it frees the issuer.
    credentials.bind("w3", grant(vec![], &["aud"])).unwrap();
    credentials.admit("w3", &app()).unwrap();
    eventually(|| issued("w3")).await;
    drop(credentials);
    eventually(|| Arc::strong_count(&issuer) == 1).await;
}

/// A pooled connection made before the SVID arrived would keep presenting
/// nothing after it did, so none is made.
#[tokio::test]
async fn the_pool_never_keeps_a_connection_made_before_the_svid() {
    let (issuer, gate) = FakeIssuer::gated(Duration::from_secs(60));
    let credentials = store(Arc::clone(&issuer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut observed = serve(listener, issuer.server_config());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", port).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();

    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        credentials.tls_resolver(Arc::new(issuer.host_tls())),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    let send = || {
        let request = hyper::Request::builder()
            .uri(format!("https://127.0.0.1:{port}/"))
            .body(wasmtime_wasi_http::WasiBody::default())
            .unwrap();
        let client = clients.client("w1");
        async move {
            tokio::time::timeout(Duration::from_secs(5), client.send_request(request, None))
                .await
                .unwrap()
        }
    };
    assert!(send().await.is_err(), "refused until the SVID is issued");

    gate.add_permits(1);
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let (response, _io) = send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID);
}

#[test]
fn a_jwt_without_exp_is_refused() {
    assert!(jwt_claims(&jwt(&serde_json::json!({ "aud": "a" }))).is_err());
    assert!(jwt_claims("not.a.jwt.at.all").is_err());
    let claims = jwt_claims(&jwt(&serde_json::json!({ "aud": ["a", "b"], "exp": 5 }))).unwrap();
    assert!(claims.aud == ["a", "b"] && claims.exp == 5);
    assert!(jwt_claims(&jwt(&serde_json::json!({ "aud": ["a", 7], "exp": 5 }))).is_err());
}

#[test]
fn an_mtls_destination_is_exact() {
    assert!(MtlsDestination::new("*.example.com", 443).is_err());
    assert!(MtlsDestination::new("example.com:443", 443).is_err());
    assert!(MtlsDestination::new("example.com", 0).is_err());
    let d = MtlsDestination::new("Example.com", 443).unwrap();
    assert!(d.matches("example.COM", 443) && !d.matches("example.com", 8443));
    assert!(!d.matches("example.com.", 443));
    for v6 in ["::1", "[::1]", "0:0:0:0:0:0:0:1"] {
        let d = MtlsDestination::new(v6, 443).unwrap();
        assert!(d.matches("[::1]", 443), "{v6}");
        assert!(!d.matches("[::2]", 443) && !d.matches("::1", 8443), "{v6}");
    }
    assert!(MtlsDestination::new("[example.com]", 443).is_err());
}

#[test]
fn an_issue_request_never_prints_its_lease() {
    let digests = vec![digest(1)];
    let request = IssueRequest {
        workload_id: "w1",
        namespace: None,
        identity_ref: None,
        loaded_digests: &digests,
        loaded_components: &[],
        scheduling_lease: b"secret-lease",
    };
    let printed = format!("{request:?}");
    assert!(printed.contains("w1"), "{printed}");
    // As text, and as the list of bytes a derived `Debug` prints.
    for lease in ["secret-lease", "115"] {
        assert!(!printed.contains(lease), "{printed}");
    }
}

#[tokio::test]
async fn a_granted_mtls_destination_is_network_only() {
    use crate::host::http::OutgoingHandler as _;
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    credentials
        .bind(
            "w1",
            grant(
                vec![MtlsDestination::new("db.internal", 8443).unwrap()],
                &[],
            ),
        )
        .unwrap();
    let handler = crate::host::http::DefaultOutgoingHandler::default();
    let granted: hyper::Uri = "https://db.internal:8443/".parse().unwrap();
    assert!(
        !handler.network_only("w1", &granted),
        "nothing installed yet"
    );

    handler.install_workload_credentials(credentials);
    assert!(handler.network_only("w1", &granted));
    assert!(!handler.network_only("w2", &granted));
    for other in ["http://db.internal:8443/", "https://db.internal/"] {
        assert!(
            !handler.network_only("w1", &other.parse().unwrap()),
            "{other}"
        );
    }
}

#[tokio::test]
async fn an_empty_workload_cannot_acquire_an_identity() {
    let issuer = FakeIssuer::new(Duration::from_secs(300));
    let credentials = store(Arc::clone(&issuer));
    credentials
        .bind("w1", grant(Vec::new(), &["audience"]))
        .unwrap();
    assert!(credentials.admit("w1", &[]).is_err());
    assert_eq!(issuer.jwt_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn mtls_hosts_and_jwt_framing_are_strict() {
    for host in [
        "api..example.com",
        "api.example.com.",
        "api.example.com...",
        " api.example.com",
        "api.-example.com",
        "api-.example.com",
        "api.example.com?",
        "api.example.com#",
        "user@api.example.com",
    ] {
        assert!(MtlsDestination::new(host, 443).is_err(), "{host}");
    }
    let valid = jwt(&serde_json::json!({"aud":"a", "exp":5}));
    let parts: Vec<_> = valid.split('.').collect();
    for invalid in [
        format!(".{}.c2ln", parts[1]),
        format!("{}.{}.", parts[0], parts[1]),
        format!("{valid}\n"),
        format!("{valid} "),
        format!("{valid}.extra"),
    ] {
        assert!(jwt_claims(&invalid).is_err());
    }
    assert!(!format!("{:?}", JwtSvid::new("private-token-value")).contains("private-token-value"));
}

#[tokio::test]
async fn lease_refresh_wakes_a_waiting_renewal() {
    let issuer = FakeIssuer::new(Duration::from_secs(300));
    let credentials = WorkloadCredentials::new(issuer.clone(), issuer.host_tls())
        .with_retry(Duration::from_secs(60));
    credentials.bind("w1", grant(Vec::new(), &["a"])).unwrap();
    // Expire the bound lease before admission without a short validity window
    // that can lapse before bind has checked it on a busy runner.
    credentials
        .entry("w1")
        .unwrap()
        .grant
        .lock()
        .unwrap()
        .scheduling_lease
        .expires_at = SystemTime::now();
    credentials.admit("w1", &app()).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(issuer.jwt_calls.load(Ordering::SeqCst), 0);
    credentials
        .renew_lease(
            "w1",
            None,
            SchedulingLease::new(
                b"second".to_vec(),
                SystemTime::now() + Duration::from_secs(600),
            ),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while issuer.jwt_calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    credentials.release_all();
}

#[tokio::test]
async fn a_cached_client_resolves_credentials_installed_later() {
    let issuer = FakeIssuer::new(Duration::from_secs(300));
    let credentials = store(issuer.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut observed = serve(listener, issuer.server_config());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", port).unwrap()], &[]),
        )
        .unwrap();
    let clients = crate::host::http_client::WorkloadClients::new(issuer.host_tls());
    let early = clients.client("w1");
    let resolver = clients.resolver();
    assert!(resolver.destination_tls("w1", "127.0.0.1", port).is_none());
    assert!(clients.install_workload_credentials(credentials.clone()));
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let request = hyper::Request::get(format!("https://127.0.0.1:{port}/"))
        .body(wasmtime_wasi_http::WasiBody::default())
        .unwrap();
    let (response, _io) =
        tokio::time::timeout(Duration::from_secs(5), early.send_request(request, None))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID);
    let userinfo = hyper::Request::get(format!("https://guest@127.0.0.1:{port}/"))
        .body(wasmtime_wasi_http::WasiBody::default())
        .unwrap();
    assert!(early.send_request(userinfo, None).await.is_err());
    credentials.release_all();
}

mod federation {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
    use rcgen::ExtendedKeyUsagePurpose;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::host::trust_bundle::{SpiffePeer, TrustBundle, TrustDomain};

    const PEER_SERVER: &str = "spiffe://peer.test/wi/server";
    pub(super) const CALLER: &str = "spiffe://acme.test/wi/caller";

    pub(super) fn ca() -> (Issuer<'static, KeyPair>, CertificateDer<'static>) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let der = params.self_signed(&key).unwrap().der().clone();
        (Issuer::new(params, key), der)
    }

    pub(super) fn svid(
        ca: &Issuer<'static, KeyPair>,
        id: &str,
    ) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![SanType::URI(id.try_into().unwrap())];
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ClientAuth,
            ExtendedKeyUsagePurpose::ServerAuth,
        ];
        let cert = params.signed_by(&key, ca).unwrap();
        (
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
    }

    pub(super) fn bundle(
        domain: &str,
        ca: &CertificateDer<'_>,
        jwt: Option<&EcdsaKeyPair>,
    ) -> TrustBundle {
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut keys = vec![serde_json::json!({
            "kty": "EC", "use": "x509-svid",
            "x5c": [base64::engine::general_purpose::STANDARD.encode(ca)],
        })];
        if let Some(key) = jwt {
            let point = key.public_key().as_ref();
            keys.push(serde_json::json!({
                "kty": "EC", "use": "jwt-svid", "kid": "k1", "crv": "P-256",
                "x": enc.encode(&point[1..33]), "y": enc.encode(&point[33..]),
            }));
        }
        let json = serde_json::json!({ "keys": keys }).to_string();
        TrustBundle::from_spiffe_json(TrustDomain::new(domain).unwrap(), json.as_bytes()).unwrap()
    }

    pub(super) fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(60)
    }

    /// A peer-domain TLS server that requires a client certificate from the
    /// local domain and answers each request with the client's SPIFFE ID.
    async fn peer_server(
        local_ca: &CertificateDer<'static>,
        peer_ca: &Issuer<'static, KeyPair>,
        id: &str,
    ) -> u16 {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(local_ca.clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .unwrap();
        let (chain, key) = svid(peer_ca, id);
        let config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut byte = [0u8; 1];
                    let _ = tls.read(&mut byte).await;
                    let _ = tls.write_all(b"ok").await;
                });
            }
        });
        port
    }

    async fn connect(config: Arc<rustls::ClientConfig>, port: u16) -> bool {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let Ok(mut tls) = tokio_rustls::TlsConnector::from(config)
            .connect("127.0.0.1".try_into().unwrap(), stream)
            .await
        else {
            return false;
        };
        tls.write_all(b"x").await.unwrap();
        let mut reply = [0u8; 2];
        tls.read_exact(&mut reply).await.is_ok()
    }

    #[tokio::test]
    async fn a_spiffe_server_is_verified_against_its_federated_bundle() {
        let issuer = FakeIssuer::new(Duration::from_secs(3600));
        let credentials = store(Arc::clone(&issuer));
        let (peer_ca, peer_ca_der) = ca();
        let port = peer_server(&issuer.ca_der, &peer_ca, PEER_SERVER).await;
        let to = |peer: &str| {
            MtlsDestination::new("127.0.0.1", port)
                .unwrap()
                .with_server(SpiffePeer::parse(peer).unwrap())
        };
        credentials
            .bind("domain", grant(vec![to("spiffe://peer.test")], &[]))
            .unwrap();
        credentials
            .bind("exact", grant(vec![to("spiffe://peer.test/wi/other")], &[]))
            .unwrap();
        for workload in ["domain", "exact"] {
            credentials.admit(workload, &app()).unwrap();
        }
        eventually(|| {
            credentials.spiffe_id("domain").is_some() && credentials.spiffe_id("exact").is_some()
        })
        .await;
        let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
        let config = |workload: &str| {
            resolver
                .config_for_destination(workload, "127.0.0.1", port)
                .unwrap()
        };

        assert!(
            !connect(config("domain"), port).await,
            "no peer bundle, no connection"
        );
        credentials
            .trust_bundles()
            .replace([bundle("peer.test", &peer_ca_der, None)], later())
            .unwrap();
        assert!(connect(config("domain"), port).await);
        assert!(
            !connect(config("exact"), port).await,
            "the server is not the ID the destination names"
        );

        let (other_ca, other_der) = ca();
        drop(other_ca);
        credentials
            .trust_bundles()
            .replace([bundle("peer.test", &other_der, None)], later())
            .unwrap();
        assert!(
            !connect(config("domain"), port).await,
            "verified against the peer's bundle, not the host's roots"
        );
    }

    /// The client for requests carrying a secret reaches a destination the
    /// grant names for mTLS over that grant's TLS: it presents the workload's
    /// X.509-SVID and checks the server's SPIFFE ID against its federated
    /// bundle. Both when it shares the workload's pool and when it has its own.
    #[tokio::test]
    async fn a_secret_to_a_granted_destination_uses_the_workloads_mtls() {
        struct Split {
            workload: Arc<rustls::ClientConfig>,
            host: Arc<rustls::ClientConfig>,
        }
        impl ClientTlsConfigResolver for Split {
            fn config_for(&self, _workload_id: &str) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.workload)
            }
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.host)
            }
        }

        let issuer = FakeIssuer::new(Duration::from_secs(3600));
        let credentials = store(Arc::clone(&issuer));
        let (peer_ca, peer_ca_der) = ca();
        credentials
            .trust_bundles()
            .replace([bundle("peer.test", &peer_ca_der, None)], later())
            .unwrap();
        let peer = |id: &str| {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(issuer.ca_der.clone()).unwrap();
            let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
                .build()
                .unwrap();
            let (chain, key) = svid(&peer_ca, id);
            rustls::ServerConfig::builder()
                .with_client_cert_verifier(verifier)
                .with_single_cert(chain, key)
                .unwrap()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut observed = serve(listener, peer(PEER_SERVER));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let impostor = listener.local_addr().unwrap().port();
        let _impostor = serve(listener, peer("spiffe://peer.test/wi/impostor"));

        let to = |port| {
            MtlsDestination::new("127.0.0.1", port)
                .unwrap()
                .with_server(SpiffePeer::parse(PEER_SERVER).unwrap())
        };
        credentials
            .bind("w1", grant(vec![to(port), to(impostor)], &[]))
            .unwrap();
        credentials.admit("w1", &app()).unwrap();
        eventually(|| credentials.spiffe_id("w1").is_some()).await;
        let identity = Arc::new(std::sync::OnceLock::from(credentials.clone()));

        let quotas = || crate::host::quota::QuotaRegistry::new(Default::default(), None);
        let shared =
            crate::host::http_client::WorkloadClients::with_quotas(issuer.host_tls(), quotas())
                .with_identity_cell(Arc::clone(&identity));
        let split = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
            Arc::new(Split {
                workload: issuer.host_tls(),
                host: issuer.host_tls(),
            }),
            quotas(),
        )
        .with_identity_cell(Arc::clone(&identity));
        assert!(!Arc::ptr_eq(
            &split.client("w1").tls_config(),
            &split.client_carrying_secret("w1").tls_config(),
        ));

        for (shape, clients) in [("shared", shared), ("split", split)] {
            let send = |port: u16| {
                let request = hyper::Request::builder()
                    .uri(format!("https://127.0.0.1:{port}/"))
                    .body(wasmtime_wasi_http::WasiBody::default())
                    .unwrap();
                let client = clients.client_carrying_secret("w1");
                async move {
                    tokio::time::timeout(Duration::from_secs(5), client.send_request(request, None))
                        .await
                        .unwrap()
                }
            };

            let (response, _io) = send(port).await.unwrap();
            assert_eq!(response.status(), 200, "{shape}");
            assert_eq!(observed.recv().await.unwrap(), SPIFFE_ID, "{shape}");
            let err = send(impostor)
                .await
                .err()
                .expect("the server is not the ID the destination names");
            assert!(
                matches!(err, wasmtime_wasi_http::Error::TlsProtocolError),
                "{shape}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn removing_a_federation_closes_its_connections() {
        let issuer = FakeIssuer::new(Duration::from_secs(3600));
        let credentials = store(Arc::clone(&issuer));
        let (_, peer_ca_der) = ca();
        credentials
            .trust_bundles()
            .replace([bundle("peer.test", &peer_ca_der, None)], later())
            .unwrap();
        let destination = MtlsDestination::new("peer.example", 8443)
            .unwrap()
            .with_server(SpiffePeer::parse("spiffe://peer.test").unwrap());
        credentials
            .bind("w1", grant(vec![destination], &[]))
            .unwrap();
        credentials.admit("w1", &app()).unwrap();
        eventually(|| credentials.spiffe_id("w1").is_some()).await;
        let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
        let closes = || {
            resolver
                .destination_tls("w1", "peer.example", 8443)
                .unwrap()
                .closes
                .unwrap()
        };

        let first = closes();
        credentials
            .trust_bundles()
            .replace([bundle("peer.test", &peer_ca_der, None)], later())
            .unwrap();
        let mut first = std::pin::pin!(first);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            futures::poll!(first.as_mut()).is_pending(),
            "a refresh keeps the connection"
        );
        credentials.trust_bundles().replace([], later()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), first)
            .await
            .expect("removing the federation closes the connection");

        credentials
            .trust_bundles()
            .replace([bundle("peer.test", &peer_ca_der, None)], later())
            .unwrap();
        let rotated = closes();
        let (_, rotated_ca) = ca();
        credentials
            .trust_bundles()
            .insert(bundle("peer.test", &rotated_ca, None), later())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), rotated)
            .await
            .expect("replacing the TLS roots closes the connection");

        let expiring = closes();
        tokio::time::pause();
        let mut expiring = std::pin::pin!(expiring);
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            futures::poll!(expiring.as_mut()).is_ready(),
            "the bundle lease bounds connection reuse"
        );
        credentials
            .trust_bundles()
            .insert(
                bundle("peer.test", &rotated_ca, None),
                SystemTime::now() + 2 * SPIFFE_CONNECTION_REUSE,
            )
            .unwrap();
        let capped = closes();
        let mut capped = std::pin::pin!(capped);
        tokio::time::advance(SPIFFE_CONNECTION_REUSE - Duration::from_secs(1)).await;
        assert!(futures::poll!(capped.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(
            futures::poll!(capped.as_mut()).is_ready(),
            "reused for at most five minutes"
        );
    }

    #[tokio::test]
    async fn an_ingress_host_presents_one_workloads_svid() {
        let issuer = FakeIssuer::new(Duration::from_secs(3600));
        let credentials = store(Arc::clone(&issuer));
        let serving = |hosts: &[&str]| IdentityGrant {
            ingress_hosts: hosts.iter().map(|h| h.to_string()).collect(),
            ..grant(vec![], &[])
        };
        assert!(credentials.bind("w0", serving(&["[::1]"])).is_err());
        assert!(credentials.bind("w0", serving(&["10.0.0.1"])).is_err());
        let twice = IdentityGrant {
            mtls_destinations: vec![
                MtlsDestination::new("svc.test", 443).unwrap(),
                MtlsDestination::new("SVC.test", 443)
                    .unwrap()
                    .with_server(SpiffePeer::parse("spiffe://peer.test").unwrap()),
            ],
            ..grant(vec![], &[])
        };
        let err = credentials.bind("w0", twice).unwrap_err();
        assert!(err.to_string().contains("listed twice"), "{err}");
        credentials.bind("w1", serving(&["Svc.Test."])).unwrap();
        let err = credentials.bind("w2", serving(&["svc.test"])).unwrap_err();
        assert!(err.to_string().contains("already presents"), "{err}");
        assert!(
            credentials.ingress_svid("svc.test").is_none(),
            "nothing to present before issuance"
        );
        credentials.admit("w1", &app()).unwrap();
        eventually(|| credentials.ingress_svid("SVC.test").is_some()).await;
        let w1 = credentials.spiffe_id("w1").unwrap();
        assert_eq!(credentials.ingress_svid("svc.test").unwrap().0, w1);
        assert!(credentials.ingress_svid("other.test").is_none());
        credentials.revoke("w1");
        assert!(credentials.ingress_svid("svc.test").is_none());
        // The revoked entry stays until released, and never shadows the next.
        credentials.bind("w2", serving(&["svc.test"])).unwrap();
        credentials.admit("w2", &app()).unwrap();
        eventually(|| credentials.ingress_svid("svc.test").is_some()).await;
        for _ in 0..16 {
            assert!(credentials.ingress_svid("svc.test").is_some());
        }

        let replica = |id: &str| IdentityGrant {
            identity_ref: Some(id.into()),
            ..serving(&["api.test"])
        };
        credentials.bind("r1", replica("api")).unwrap();
        credentials.bind("r2", replica("api")).unwrap();
        let err = credentials.bind("r3", replica("other")).unwrap_err();
        assert!(err.to_string().contains("already presents"), "{err}");
        credentials.admit("r1", &app()).unwrap();
        eventually(|| credentials.spiffe_id("r1").is_some()).await;
        let served = credentials.spiffe_id("r1").unwrap();
        assert!(credentials.serves_as("r1", &served));
        assert!(
            !credentials.serves_as("r2", &served),
            "a replica not yet issued never answers for a sibling's SVID"
        );
        assert!(
            credentials.awaiting_issuance("r2", &served),
            "a replica not yet issued is told to retry"
        );
        assert!(!credentials.awaiting_issuance("r1", &served));
        assert!(!credentials.serves_as("w2", "spiffe://acme.test/other"));
        assert!(!credentials.serves_as("unknown", &served));
        *credentials
            .entry("r2")
            .unwrap()
            .lease_expiry
            .lock()
            .unwrap() = SystemTime::UNIX_EPOCH;
        assert!(
            !credentials.awaiting_issuance("r2", &served),
            "the replica's own lease expired"
        );
        assert!(credentials.serves_as("r1", &served));
    }

    #[tokio::test]
    async fn a_workload_serving_its_svid_preserves_the_listeners_client_ca() {
        use crate::host::ingress_tls::{IngressTls, TlsConfig, test_pki::TestPki};

        let issuer = FakeIssuer::new(Duration::from_secs(3600));
        let credentials = store(Arc::clone(&issuer));
        credentials
            .bind(
                "w1",
                grant(vec![], &[]).with_ingress_hosts(vec!["svc.test".into()]),
            )
            .unwrap();
        credentials.admit("w1", &app()).unwrap();
        eventually(|| credentials.ingress_svid("svc.test").is_some()).await;
        credentials
            .trust_bundles()
            .replace([bundle("acme.test", &issuer.ca_der, None)], later())
            .unwrap();
        let verifier = credentials
            .trust_bundles()
            .server_verifier(SpiffePeer::parse(SPIFFE_ID).unwrap());
        let slot = Arc::new(std::sync::OnceLock::from(credentials));

        let dir = tempfile::tempdir().unwrap();
        let pki = TestPki::new(dir.path());
        let tls = IngressTls::load(
            TlsConfig::new(&pki.cert_path, &pki.key_path)
                .with_ca(&pki.ca_path)
                .with_reload_interval(Duration::from_secs(1))
                .unwrap(),
        )
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handshake = async |identity: Option<&TestPki>| {
            let mut config = (*pki.client_config(identity)).clone();
            config
                .dangerous()
                .set_certificate_verifier(verifier.clone());
            let client = async {
                let tcp = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                tokio_rustls::TlsConnector::from(Arc::new(config))
                    .connect("svc.test".try_into().unwrap(), tcp)
                    .await
            };
            let server = async {
                let (tcp, _) = listener.accept().await.unwrap();
                crate::host::ingress_identity::accept(
                    &tls.acceptor(),
                    tls.requires_client_certificate(),
                    &slot,
                    tcp,
                )
                .await
            };
            tokio::join!(client, server)
        };
        assert!(handshake(None).await.1.is_err());
        let (connected, accepted) = handshake(Some(&pki)).await;
        assert!(connected.is_ok(), "the workload presented its SVID");
        assert!(accepted.is_ok(), "the listener authenticated its client");

        let initial = tls.acceptor();
        std::fs::remove_file(&pki.ca_path).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::ptr_eq(initial.config(), tls.acceptor().config()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the listener applied the CA removal");
        assert!(handshake(Some(&pki)).await.1.is_err());
    }

    /// The ingress side of a federated call: the workload's SVID is served by
    /// SNI, a client SVID is verified, and a request routed elsewhere is
    /// refused.
    #[tokio::test]
    async fn ingress_serves_the_workloads_svid_and_verifies_the_caller() {
        use crate::host::ingress_identity::{PEER_ID_HEADER, PEER_SVID_HEADER, accept, admit};
        let issuer = FakeIssuer::new(Duration::from_secs(3600));
        let credentials = store(Arc::clone(&issuer));
        credentials
            .bind(
                "w1",
                IdentityGrant {
                    ingress_hosts: vec!["svc.test".into()],
                    ..grant(vec![], &[])
                },
            )
            .unwrap();
        credentials.admit("w1", &app()).unwrap();
        eventually(|| credentials.ingress_svid("svc.test").is_some()).await;
        let jwt_key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
        credentials
            .trust_bundles()
            .replace(
                [bundle("acme.test", &issuer.ca_der, Some(&jwt_key))],
                later(),
            )
            .unwrap();

        let default = {
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(vec!["default.test".into()])
                .unwrap()
                .self_signed(&key)
                .unwrap();
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
                )
                .unwrap()
        };
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(default));
        let slot: crate::host::ingress_identity::IdentitySlot = Arc::default();
        let _ = slot.set(credentials.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted, mut connections) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (acceptor, slot, accepted) = (acceptor.clone(), slot.clone(), accepted.clone());
                tokio::spawn(async move {
                    let outcome = accept(&acceptor, false, &slot, tcp).await;
                    let ok = outcome.is_ok();
                    let (tls, connection) = match outcome {
                        Ok((tls, connection)) => (Some(tls), connection),
                        Err(_) => (None, None),
                    };
                    let _ = accepted.send((ok, connection));
                    if let Some(mut tls) = tls {
                        let mut byte = [0u8; 1];
                        let _ = tls.read(&mut byte).await;
                    }
                });
            }
        });

        let client = |cert: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>| {
            let builder = rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(
                    credentials
                        .trust_bundles()
                        .server_verifier(SpiffePeer::parse(SPIFFE_ID).unwrap()),
                );
            Arc::new(match cert {
                Some((chain, key)) => builder.with_client_auth_cert(chain, key).unwrap(),
                None => builder.with_no_client_auth(),
            })
        };
        let dial = |config: Arc<rustls::ClientConfig>, name: &'static str| async move {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let mut tls = tokio_rustls::TlsConnector::from(config)
                .connect(name.try_into().unwrap(), stream)
                .await
                .ok()?;
            tls.write_all(b"x").await.ok()?;
            Some(tls)
        };

        let caller = svid(&issuer.ca, CALLER);
        let (_, caller_expires) = crate::host::client_identity::chain_validity(&caller.0).unwrap();
        let _held = dial(client(Some(caller)), "svc.test")
            .await
            .expect("the client verified the workload's SVID");
        let (ok, connection) = connections.recv().await.unwrap();
        let x509 = connection.filter(|_| ok).unwrap();
        let mut headers = hyper::HeaderMap::new();
        headers.insert(PEER_ID_HEADER, "spiffe://forged.test/a".parse().unwrap());
        crate::host::ingress_identity::strip(&mut headers);
        assert_eq!(admit(&x509, "w2", &mut headers), Err(421));
        admit(&x509, "w1", &mut headers).unwrap();
        assert_eq!(headers[PEER_ID_HEADER], CALLER);
        assert_eq!(headers[PEER_SVID_HEADER], "x509");
        assert!(
            crate::host::ingress_identity::x509_peer(
                &x509,
                "w1",
                caller_expires + Duration::from_secs(1)
            )
            .is_none()
        );

        let (stranger_ca, _) = ca();
        let stranger = svid(&stranger_ca, CALLER);
        assert!(
            dial(client(Some(stranger)), "svc.test").await.is_none() || {
                let (ok, _) = connections.recv().await.unwrap();
                !ok
            }
        );

        let _anonymous = dial(client(None), "svc.test")
            .await
            .expect("a client may present no certificate");
        let (_, connection) = loop {
            let next = connections.recv().await.unwrap();
            if next.0 {
                break next;
            }
        };
        let connection = connection.unwrap();
        let token = {
            let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            let exp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 60;
            let signing = format!(
                "{}.{}",
                enc.encode(r#"{"alg":"ES256","kid":"k1"}"#),
                enc.encode(
                    serde_json::json!({ "sub": CALLER, "aud": SPIFFE_ID, "exp": exp }).to_string()
                )
            );
            let signature = jwt_key
                .sign(&aws_lc_rs::rand::SystemRandom::new(), signing.as_bytes())
                .unwrap();
            format!("{signing}.{}", enc.encode(signature.as_ref()))
        };
        let mut headers = hyper::HeaderMap::new();
        admit(&connection, "w1", &mut headers).unwrap();
        assert!(!headers.contains_key(PEER_ID_HEADER), "no proof, no peer");
        headers.insert(
            hyper::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        admit(&connection, "w1", &mut headers).unwrap();
        assert_eq!(headers[PEER_ID_HEADER], CALLER);
        assert_eq!(headers[PEER_SVID_HEADER], "jwt");

        credentials.trust_bundles().clear();
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        admit(&connection, "w1", &mut headers).unwrap();
        assert!(
            !headers.contains_key(PEER_ID_HEADER),
            "a dropped bundle verifies nothing"
        );
        let mut headers = hyper::HeaderMap::new();
        admit(&x509, "w1", &mut headers).unwrap();
        assert!(
            !headers.contains_key(PEER_ID_HEADER),
            "a connection verified before the bundle was dropped carries no peer after"
        );
    }
}

#[test]
fn a_future_lease_cannot_pin_subsequent_renewals() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    let now = SystemTime::now();
    let mut future = grant(vec![], &[]);
    future.scheduling_lease = SchedulingLease::new(b"future".to_vec(), now + MAX_LEASE_TTL * 2);
    assert!(credentials.bind("w1", future).is_err());
    credentials.bind("w1", grant(vec![], &[])).unwrap();
    assert!(
        credentials
            .renew_lease(
                "w1",
                None,
                SchedulingLease::new(b"future".to_vec(), now + MAX_LEASE_TTL * 2,)
            )
            .is_err()
    );
    credentials
        .renew_lease(
            "w1",
            None,
            SchedulingLease::new(b"real".to_vec(), now + Duration::from_secs(900)),
        )
        .unwrap();
    let entry = credentials.entry("w1").unwrap();
    assert_eq!(
        &*entry.grant.lock().unwrap().scheduling_lease.token,
        b"real"
    );
    let boundary = SchedulingLease::new(b"boundary".to_vec(), now + MAX_LEASE_TTL);
    assert!(validate_lease_expiry(&boundary, now).is_ok());
}

#[test]
fn jwt_audience_fan_out_is_bounded() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(60)));
    let mut allowed = grant(vec![], &[]);
    allowed.jwt_audiences = (0..MAX_JWT_AUDIENCES)
        .map(|index| format!("aud-{index}"))
        .collect();
    credentials.bind("w1", allowed).unwrap();
    assert_eq!(
        credentials.entry("w1").unwrap().jwts.lock().unwrap().len(),
        MAX_JWT_AUDIENCES
    );
    let mut excessive = grant(vec![], &[]);
    excessive.jwt_audiences = vec!["aud".into(); MAX_JWT_AUDIENCES + 1];
    assert!(credentials.bind("w2", excessive).is_err());
    assert!(!credentials.is_bound("w2"));
}

#[test]
fn issued_svids_require_trusted_chains_and_leaf_constraints() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(issuer.clone());
    let trust = credentials.inner.x509_trust.load_full().unwrap();
    let key = KeyPair::generate().unwrap();
    let params = || {
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::URI(SPIFFE_ID.try_into().unwrap())];
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        params
    };
    let leaf = params().signed_by(&key, &issuer.ca).unwrap();
    assert_eq!(trust.verify(&[leaf.der().clone()]).unwrap(), SPIFFE_ID);
    assert!(trust.verify(&[]).is_err());
    let other = FakeIssuer::new(Duration::from_secs(60));
    let foreign = params().signed_by(&key, &other.ca).unwrap();
    assert!(
        trust
            .verify(&[foreign.der().clone(), other.ca_der.clone()])
            .is_err()
    );
    let mut corrupt = leaf.der().to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(trust.verify(&[CertificateDer::from(corrupt)]).is_err());

    let mut invalid = Vec::new();
    let mut wrong_domain = params();
    wrong_domain.subject_alt_names =
        vec![SanType::URI("spiffe://other.test/app".try_into().unwrap())];
    invalid.push(wrong_domain);
    let mut ca = params();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    invalid.push(ca);
    let mut absent_constraints = params();
    absent_constraints.is_ca = IsCa::NoCa;
    invalid.push(absent_constraints);
    for usages in [
        vec![],
        vec![rcgen::KeyUsagePurpose::KeyEncipherment],
        vec![
            rcgen::KeyUsagePurpose::DigitalSignature,
            rcgen::KeyUsagePurpose::KeyCertSign,
        ],
        vec![
            rcgen::KeyUsagePurpose::DigitalSignature,
            rcgen::KeyUsagePurpose::CrlSign,
        ],
    ] {
        let mut bad = params();
        bad.key_usages = usages;
        invalid.push(bad);
    }
    let mut server_only = params();
    server_only.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    invalid.push(server_only);
    let mut expired = params();
    expired.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(2);
    expired.not_after = time::OffsetDateTime::now_utc() - time::Duration::days(1);
    invalid.push(expired);
    let mut future = params();
    future.not_before = time::OffsetDateTime::now_utc() + time::Duration::days(1);
    invalid.push(future);
    for params in invalid {
        let cert = params.signed_by(&key, &issuer.ca).unwrap();
        assert!(trust.verify(&[cert.der().clone()]).is_err());
    }
    for domain in [
        "",
        "acme.test/path",
        "ACME.test",
        "acme.test:443",
        "acme.test%2f",
    ] {
        assert!(
            WorkloadCredentials::new(issuer.clone(), issuer.host_tls())
                .with_x509_trust(domain, vec![issuer.ca_der.clone()])
                .is_err(),
            "{domain}"
        );
    }
    assert!(
        WorkloadCredentials::new(issuer.clone(), issuer.host_tls())
            .with_x509_trust("acme.test", vec![])
            .is_err()
    );
}

#[tokio::test]
async fn invalid_issuance_keeps_the_previous_svid() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", 8443).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let original = credentials
        .entry("w1")
        .unwrap()
        .presenting
        .load_full()
        .unwrap();
    issuer.corrupt_x509.store(true, Ordering::SeqCst);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) >= 3).await;
    let kept = credentials
        .entry("w1")
        .unwrap()
        .presenting
        .load_full()
        .unwrap();
    assert!(Arc::ptr_eq(&original, &kept));
    credentials.release_all();
}

#[tokio::test]
async fn lease_updates_cannot_bypass_the_renewal_floor() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials.bind("w1", grant(vec![], &["aud"])).unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| {
        credentials
            .jwt_source("w1", "aud")
            .unwrap()
            .current()
            .is_ok()
    })
    .await;
    credentials
        .renew_lease(
            "w1",
            None,
            SchedulingLease::new(
                b"new".to_vec(),
                SystemTime::now() + Duration::from_secs(900),
            ),
        )
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(issuer.jwt_calls.load(Ordering::SeqCst), 1);
    credentials.release_all();
}

#[test]
fn lease_ttl_allows_bounded_clock_skew_without_extending_expiry() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    for ahead in [Duration::ZERO, Duration::from_secs(1), LEASE_CLOCK_SKEW] {
        let expires = now + MAX_LEASE_TTL + ahead;
        let lease = SchedulingLease::new(b"lease".to_vec(), expires);
        assert!(validate_lease_expiry(&lease, now).is_ok());
        assert_eq!(lease.expires_at(), expires);
        assert!(!lease.is_current(expires));
    }
    let too_far = SchedulingLease::new(
        b"future".to_vec(),
        now + MAX_LEASE_TTL + LEASE_CLOCK_SKEW + Duration::from_secs(1),
    );
    assert!(validate_lease_expiry(&too_far, now).is_err());
}

#[path = "lease_tests.rs"]
mod lease_tests;

fn bind_and_admit(credentials: &WorkloadCredentials) {
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", 8443).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
}

#[tokio::test]
async fn an_issuer_that_names_no_id_gets_a_request_with_no_name() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(issuer.clone());
    bind_and_admit(&credentials);
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert_eq!(
        *issuer.requested_uris.lock().unwrap(),
        [Vec::<String>::new()]
    );
    credentials.release_all();
}

#[tokio::test]
async fn the_id_an_issuer_names_is_the_only_uri_san_of_the_request() {
    let issuer = FakeIssuer::asking_for(SPIFFE_ID, SPIFFE_ID);
    let credentials = store(issuer.clone());
    bind_and_admit(&credentials);
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert_eq!(
        *issuer.requested_uris.lock().unwrap(),
        [vec![SPIFFE_ID.to_string()]]
    );
    assert_eq!(credentials.spiffe_id("w1").as_deref(), Some(SPIFFE_ID));
    credentials.release_all();
}

#[tokio::test]
async fn an_svid_naming_another_id_than_the_one_asked_for_is_discarded() {
    let issuer = FakeIssuer::asking_for(SPIFFE_ID, "spiffe://acme.test/tenant/t1/identity/another");
    let credentials = store(issuer.clone());
    bind_and_admit(&credentials);
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) >= 2).await;
    assert_eq!(credentials.spiffe_id("w1"), None);
    credentials.release_all();
}

#[tokio::test]
async fn an_id_outside_the_trust_domain_or_not_an_id_is_never_requested() {
    for asked in [
        "spiffe://elsewhere.test/tenant/t1",
        "spiffe://acme.test",
        "not a spiffe id",
    ] {
        let issuer = FakeIssuer::asking_for(asked, SPIFFE_ID);
        let credentials = store(issuer.clone());
        bind_and_admit(&credentials);
        eventually(|| issuer.spiffe_id_calls.load(Ordering::SeqCst) >= 2).await;
        assert_eq!(issuer.x509_calls.load(Ordering::SeqCst), 0, "{asked}");
        assert_eq!(credentials.spiffe_id("w1"), None, "{asked}");
        credentials.release_all();
    }
}

#[path = "rotation_tests.rs"]
mod rotation_tests;

#[path = "grant_renewal_tests.rs"]
mod grant_renewal_tests;

#[path = "peer_scope_tests.rs"]
mod peer_scope_tests;

/// A renewed SVID raises the resolver's rotation, which is what makes the
/// workload's pooled clients close connections that presented the old one.
#[tokio::test]
async fn a_renewed_svid_raises_the_rotation() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", 8443).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let resolver = credentials.tls_resolver(Arc::new(issuer.host_tls()));
    let issued = resolver.rotation("w1");
    assert!(issued > 0, "an issued SVID is a rotation");
    assert_eq!(
        resolver.rotation("w2"),
        0,
        "a workload without one has none"
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) >= 2).await;
    eventually(|| resolver.rotation("w1") > issued).await;
    let renewed = resolver.rotation("w1");

    // Released and bound again under the same id, a workload's first SVID
    // still ranks above every one its earlier binding installed, so a client
    // cached under those is replaced.
    credentials.release("w1");
    assert_eq!(resolver.rotation("w1"), 0, "a released workload has none");
    credentials
        .bind(
            "w1",
            grant(vec![MtlsDestination::new("127.0.0.1", 8443).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| resolver.rotation("w1") > renewed).await;

    // Revocation closes the SVID's connections itself, so it leaves the
    // workload's other pooled connections alone.
    let before = resolver.rotation("w1");
    credentials.revoke("w1");
    assert_eq!(resolver.rotation("w1"), before);
    credentials.release_all();
}
