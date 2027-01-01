use super::*;

fn renewal(destinations: Vec<MtlsDestination>, audiences: &[&str]) -> IdentityGrant {
    let mut renewed = grant(destinations, audiences);
    renewed.scheduling_lease = SchedulingLease::new(
        b"renewed".to_vec(),
        SystemTime::now() + Duration::from_secs(900),
    );
    renewed
}

fn lease_expiry(credentials: &WorkloadCredentials) -> SystemTime {
    credentials.entry("w1").unwrap().lease_expires_at()
}

#[tokio::test]
async fn a_renewal_that_adds_an_audience_starts_keeping_its_svid() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials.bind("w1", grant(vec![], &["sts"])).unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| {
        credentials
            .jwt_source("w1", "sts")
            .unwrap()
            .current()
            .is_ok()
    })
    .await;
    assert!(credentials.jwt_source("w1", "vault").is_none());

    let renewed = renewal(vec![], &["sts", "vault"]);
    let expires = renewed.scheduling_lease.expires_at();
    credentials.renew_grant("w1", renewed).unwrap();
    assert_eq!(lease_expiry(&credentials), expires);
    let vault = credentials.jwt_source("w1", "vault").unwrap();
    eventually(|| vault.current().is_ok()).await;
    assert!(
        credentials
            .jwt_source("w1", "sts")
            .unwrap()
            .current()
            .is_ok()
    );
    assert_eq!(issuer.jwt_calls.load(Ordering::SeqCst), 2);

    credentials.release("w1");
    assert!(vault.current().is_err(), "an added audience is revoked too");
}

#[tokio::test]
async fn a_renewal_before_admit_is_kept_for_admit() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials.bind("w1", grant(vec![], &["sts"])).unwrap();
    credentials
        .renew_grant("w1", renewal(vec![], &["sts", "vault"]))
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    let vault = credentials.jwt_source("w1", "vault").unwrap();
    eventually(|| vault.current().is_ok()).await;
    credentials.release_all();
}

#[tokio::test]
async fn a_renewal_that_adds_a_destination_starts_presenting_the_x509_svid() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials.bind("w1", grant(vec![], &["sts"])).unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| {
        credentials
            .jwt_source("w1", "sts")
            .unwrap()
            .current()
            .is_ok()
    })
    .await;
    assert_eq!(issuer.x509_calls.load(Ordering::SeqCst), 0);
    assert!(!credentials.grants_mtls_destination("w1", "127.0.0.1", 8443));

    let destination = MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .renew_grant("w1", renewal(vec![destination], &["sts"]))
        .unwrap();
    assert!(credentials.grants_mtls_destination("w1", "127.0.0.1", 8443));
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    let another = MtlsDestination::new("127.0.0.1", 9443).unwrap();
    let both = vec![MtlsDestination::new("127.0.0.1", 8443).unwrap(), another];
    credentials
        .renew_grant("w1", renewal(both, &["sts"]))
        .unwrap();
    assert!(credentials.grants_mtls_destination("w1", "127.0.0.1", 9443));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        issuer.x509_calls.load(Ordering::SeqCst),
        1,
        "the X.509-SVID already renewing is not asked for twice"
    );
    credentials.release_all();
}

#[tokio::test]
async fn a_renewal_that_unapproves_code_or_changes_identity_is_refused_and_changes_nothing() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(600)));
    let destination = || MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .bind(
            "w1",
            grant(vec![destination()], &["sts"])
                .with_ingress_hosts(vec!["svc.test".into()])
                .with_peer_trust_domains(Vec::new()),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let before = lease_expiry(&credentials);
    let renewal = |destinations, audiences: &[&str]| {
        renewal(destinations, audiences).with_peer_trust_domains(Vec::new())
    };

    // Each also drops everything the grant holds, which must not happen.
    let wrong_identity = renewal(vec![], &[]).with_identity_ref("other".into());
    let mut unapproved = renewal(vec![], &[]);
    unapproved.digest_policy = DigestPolicy::Pinned(vec![digest(2)]);
    let mut unpinned = renewal(vec![], &[]);
    unpinned.digest_policy = DigestPolicy::Unpinned;
    let mut earlier = renewal(vec![], &[]);
    earlier.scheduling_lease = SchedulingLease::new(
        b"earlier".to_vec(),
        SystemTime::now() + Duration::from_secs(60),
    );
    let mut unlimited = renewal(vec![], &[]);
    unlimited.peer_trust_domains = None;
    for (why, refused) in [
        ("names another identity", wrong_identity),
        ("no longer approves the loaded component", unapproved),
        ("stops pinning digests", unpinned),
        ("moves the lease backward", earlier),
        ("lifts the limit on peer trust domains", unlimited),
    ] {
        assert!(credentials.renew_grant("w1", refused).is_err(), "{why}");
        assert_eq!(lease_expiry(&credentials), before, "{why}");
    }
    assert!(credentials.grants_mtls_destination("w1", "127.0.0.1", 8443));
    assert!(credentials.jwt_source("w1", "sts").is_some());
    assert!(credentials.ingress_svid("svc.test").is_some());
    credentials.release_all();
}

fn renewing(credentials: &WorkloadCredentials) -> usize {
    let entry = credentials.entry("w1").unwrap();
    let renewal = entry.renewal.lock().unwrap();
    renewal.as_ref().unwrap().len()
}

#[tokio::test]
async fn a_dropped_audience_is_revoked_while_the_others_keep_renewing() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(600)));
    credentials
        .bind("w1", grant(vec![], &["sts", "vault"]))
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    let sts = credentials.jwt_source("w1", "sts").unwrap();
    let vault = credentials.jwt_source("w1", "vault").unwrap();
    eventually(|| sts.current().is_ok() && vault.current().is_ok()).await;

    credentials
        .renew_grant("w1", renewal(vec![], &["sts"]))
        .unwrap();
    assert!(vault.current().is_err() && vault.is_revoked());
    assert!(credentials.jwt_source("w1", "vault").is_none());
    assert!(sts.current().is_ok() && !sts.is_revoked());
    assert_eq!(renewing(&credentials), 1);

    credentials
        .renew_grant("w1", renewal(vec![], &["sts", "vault"]))
        .unwrap();
    let regranted = credentials.jwt_source("w1", "vault").unwrap();
    eventually(|| regranted.current().is_ok()).await;
    assert!(
        vault.is_revoked(),
        "a source handed out before stays revoked"
    );
    credentials.release_all();
}

/// A credential the issuer answers with after the grant dropped it is not
/// installed, whether or not its task was aborted in time.
#[tokio::test]
async fn an_issuance_in_flight_does_not_restore_a_dropped_credential() {
    let (issuer, gate) = FakeIssuer::gated(Duration::from_secs(600));
    let credentials = store(issuer);
    let destination = MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .bind("w1", grant(vec![destination], &["sts"]))
        .unwrap();
    let entry = credentials.entry("w1").unwrap();
    let parts = entry.request_parts().unwrap();
    let request = parts.request("w1");
    for credential in [Credential::X509, Credential::Jwt("sts".into())] {
        let mut issuing = Box::pin(renewal::issue(
            &credentials.inner,
            &entry,
            &request,
            &credential,
        ));
        assert!(futures::poll!(&mut issuing).is_pending());
        credentials.renew_grant("w1", renewal(vec![], &[])).unwrap();
        gate.add_permits(1);
        let err = issuing.await.unwrap_err().to_string();
        assert!(err.contains("no longer"), "{credential}: {err}");
        let destination = MtlsDestination::new("127.0.0.1", 8443).unwrap();
        credentials
            .renew_grant("w1", renewal(vec![destination], &["sts"]))
            .unwrap();
    }
    assert!(credentials.spiffe_id("w1").is_none());
    assert!(
        credentials
            .jwt_source("w1", "sts")
            .unwrap()
            .current()
            .is_err()
    );
    credentials.release_all();
}

#[tokio::test]
async fn the_x509_svid_is_dropped_with_its_last_use() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(600)));
    let destination = || MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .bind(
            "w1",
            grant(vec![destination()], &["sts"]).with_ingress_hosts(vec!["svc.test".into()]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let (_, key) = credentials.ingress_svid("svc.test").unwrap();
    let schemes = [rustls::SignatureScheme::ECDSA_NISTP256_SHA256];
    let signer = key.key.choose_scheme(&schemes).unwrap();

    credentials
        .renew_grant("w1", renewal(vec![destination()], &["sts"]))
        .unwrap();
    assert!(credentials.ingress_svid("svc.test").is_none());
    assert!(credentials.spiffe_id("w1").is_some(), "still presented");
    assert_eq!(renewing(&credentials), 2);

    credentials
        .renew_grant("w1", renewal(vec![], &["sts"]))
        .unwrap();
    assert!(!credentials.grants_mtls_destination("w1", "127.0.0.1", 8443));
    assert!(credentials.spiffe_id("w1").is_none());
    assert!(
        signer.sign(b"late handshake").is_err(),
        "a key selected before the renewal no longer signs"
    );
    assert_eq!(renewing(&credentials), 1);

    credentials
        .renew_grant("w1", renewal(vec![destination()], &["sts"]))
        .unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    credentials.release_all();
}

#[tokio::test]
async fn an_unpinned_grant_may_be_renewed_or_pinned_to_what_it_loaded() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(600)));
    let with_policy = |mut grant: IdentityGrant, policy| {
        grant.digest_policy = policy;
        grant
    };
    let renew = |policy| credentials.renew_grant("w1", with_policy(renewal(vec![], &[]), policy));
    credentials
        .bind(
            "w1",
            with_policy(grant(vec![], &[]), DigestPolicy::Unpinned),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();

    renew(DigestPolicy::Unpinned).unwrap();
    assert!(renew(DigestPolicy::Pinned(vec![digest(2)])).is_err());
    assert!(renew(DigestPolicy::Pinned(Vec::new())).is_err());
    renew(DigestPolicy::Pinned(vec![digest(1)])).unwrap();
    assert!(renew(DigestPolicy::Unpinned).is_err(), "now pinned");
    credentials.release_all();
}

#[tokio::test]
async fn the_active_identity_follows_renewals_and_ends_with_the_lease() {
    let credentials = store(FakeIssuer::new(Duration::from_secs(600)));
    let bind = |id: &str| {
        let granted = grant(vec![], &[]).with_identity_ref("i1".into());
        let expires_at = granted.scheduling_lease.expires_at();
        credentials.bind(id, granted).unwrap();
        ActiveIdentity {
            namespace: Some("tenant-a".into()),
            identity_ref: Some("i1".into()),
            expires_at,
            admitted: false,
        }
    };
    assert_eq!(credentials.active_identity("w1"), None);
    let mut held = bind("w1");
    assert_eq!(credentials.active_identity("w1"), Some(held.clone()));
    credentials.admit("w1", &app()).unwrap();
    held.admitted = true;
    assert_eq!(credentials.active_identity("w1"), Some(held.clone()));

    let lease = SchedulingLease::new(
        b"renewed".to_vec(),
        SystemTime::now() + Duration::from_secs(700),
    );
    held.expires_at = lease.expires_at();
    credentials.renew_lease("w1", Some("i1"), lease).unwrap();
    assert_eq!(credentials.active_identity("w1"), Some(held.clone()));
    let renewed = renewal(vec![], &[]).with_identity_ref("i1".into());
    held.expires_at = renewed.scheduling_lease.expires_at();
    credentials.renew_grant("w1", renewed).unwrap();
    assert_eq!(credentials.active_identity("w1"), Some(held));

    set_lease_expiry(&credentials, "w1", SystemTime::now());
    assert_eq!(credentials.active_identity("w1"), None, "lapsed");
    bind("revoked");
    credentials.revoke("revoked");
    assert!(credentials.is_bound("revoked"));
    assert_eq!(credentials.active_identity("revoked"), None);
    bind("released");
    credentials.release("released");
    assert_eq!(credentials.active_identity("released"), None);
    bind("stopped");
    credentials.release_all();
    assert_eq!(credentials.active_identity("stopped"), None);
}

#[tokio::test]
async fn an_added_ingress_host_is_presented_unless_another_identity_holds_it() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    credentials
        .bind(
            "other",
            grant(vec![], &[])
                .with_identity_ref("other".into())
                .with_ingress_hosts(vec!["taken.test".into()]),
        )
        .unwrap();
    credentials
        .bind("w1", grant(vec![], &[]).with_identity_ref("i1".into()))
        .unwrap();
    credentials.admit("w1", &app()).unwrap();

    let named = |hosts: &[&str]| {
        renewal(vec![], &[])
            .with_identity_ref("i1".into())
            .with_ingress_hosts(hosts.iter().map(|h| h.to_string()).collect())
    };
    assert!(
        credentials
            .renew_grant("w1", named(&["taken.test"]))
            .is_err()
    );
    credentials
        .renew_grant("w1", named(&["SVC.test."]))
        .unwrap();
    eventually(|| credentials.ingress_svid("svc.test").is_some()).await;
    assert!(credentials.ingress_svid("taken.test").is_none());
    credentials.release_all();
}

/// A server that asks for a client certificate but takes connections without
/// one, and reports for each request whether its connection presented one.
async fn optional_client_auth_server(
    issuer: &FakeIssuer,
) -> (u16, tokio::sync::mpsc::UnboundedReceiver<bool>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    crate::init_crypto();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &issuer.ca)
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(issuer.ca_der.clone()).unwrap();
    let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
        .allow_unauthenticated()
        .build()
        .unwrap();
    let config = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (requests, presented) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let (acceptor, requests) = (acceptor.clone(), requests.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let with_cert = tls.get_ref().1.peer_certificates().is_some();
                loop {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = tls.read_u8().await else {
                            return;
                        };
                        request.push(byte);
                    }
                    let _ = requests.send(with_cert);
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                }
            });
        }
    });
    (port, presented)
}

async fn get(clients: &crate::host::http_client::WorkloadClients, port: u16) -> bool {
    use http_body_util::BodyExt as _;

    let request = hyper::Request::builder()
        .uri(format!("https://127.0.0.1:{port}/"))
        .body(wasmtime_wasi_http::WasiBody::default())
        .unwrap();
    let client = clients.client("w1");
    let sent = client.send_request(request, None);
    match tokio::time::timeout(Duration::from_secs(5), sent)
        .await
        .unwrap()
    {
        Ok((response, _io)) => response.into_body().collect().await.is_ok(),
        Err(_) => false,
    }
}

#[tokio::test]
async fn an_added_destination_closes_connections_made_before_it_was_granted() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    let (port, mut presented) = optional_client_auth_server(&issuer).await;
    let (other_port, mut other) = optional_client_auth_server(&issuer).await;
    credentials.bind("w1", grant(vec![], &[])).unwrap();
    credentials.admit("w1", &app()).unwrap();
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        credentials.tls_resolver(Arc::new(issuer.host_tls())),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    assert!(get(&clients, port).await);
    assert_eq!(presented.recv().await, Some(false));
    assert!(get(&clients, other_port).await);
    assert_eq!(other.recv().await, Some(false));

    let destination = || MtlsDestination::new("127.0.0.1", port).unwrap();
    credentials
        .renew_grant("w1", renewal(vec![destination()], &[]))
        .unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert!(get(&clients, port).await);
    assert_eq!(
        presented.recv().await,
        Some(true),
        "the pooled connection was not reused"
    );
    assert!(get(&clients, other_port).await);
    assert_eq!(other.recv().await, Some(false), "still not granted");
    credentials.release_all();
}

#[tokio::test]
async fn a_dropped_destination_closes_its_connections_and_is_shown_no_svid() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    let (port, mut presented) = optional_client_auth_server(&issuer).await;
    let (kept_port, mut kept) = optional_client_auth_server(&issuer).await;
    let destination = |port| MtlsDestination::new("127.0.0.1", port).unwrap();
    credentials
        .bind(
            "w1",
            grant(vec![destination(port), destination(kept_port)], &[]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        credentials.tls_resolver(Arc::new(issuer.host_tls())),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    for (port, presented) in [(port, &mut presented), (kept_port, &mut kept)] {
        assert!(get(&clients, port).await);
        assert_eq!(presented.recv().await, Some(true));
    }

    credentials
        .renew_grant("w1", renewal(vec![destination(kept_port)], &[]))
        .unwrap();
    assert!(get(&clients, port).await);
    assert_eq!(
        presented.recv().await,
        Some(false),
        "neither the pooled connection nor the SVID was used again"
    );
    assert!(get(&clients, kept_port).await);
    assert_eq!(kept.recv().await, Some(true), "still granted");

    // The same count of destinations, so only their contents tell.
    credentials
        .renew_grant("w1", renewal(vec![destination(port)], &[]))
        .unwrap();
    assert!(get(&clients, kept_port).await);
    assert_eq!(kept.recv().await, Some(false));
    assert!(get(&clients, port).await);
    assert_eq!(presented.recv().await, Some(true));
    credentials.release_all();
}

#[tokio::test]
async fn a_pinned_destination_is_verified_despite_an_earlier_connection() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let credentials = store(issuer.clone());
    let (port, mut presented) = optional_client_auth_server(&issuer).await;
    credentials.bind("w1", grant(vec![], &[])).unwrap();
    credentials.admit("w1", &app()).unwrap();
    let clients = crate::host::http_client::WorkloadClients::with_tls_config_resolver(
        credentials.tls_resolver(Arc::new(issuer.host_tls())),
        crate::host::quota::QuotaRegistry::new(Default::default(), None),
    );
    assert!(get(&clients, port).await);
    assert_eq!(presented.recv().await, Some(false));
    let unpinned = MtlsDestination::new("127.0.0.1", port).unwrap();
    credentials
        .renew_grant("w1", renewal(vec![unpinned], &[]))
        .unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert!(get(&clients, port).await);
    assert_eq!(presented.recv().await, Some(true));

    let (_, peer_ca) = super::federation::ca();
    credentials
        .trust_bundles()
        .replace(
            [super::federation::bundle("peer.test", &peer_ca, None)],
            super::federation::later(),
        )
        .unwrap();
    let pinned = MtlsDestination::new("127.0.0.1", port)
        .unwrap()
        .with_server(
            crate::host::trust_bundle::SpiffePeer::parse("spiffe://peer.test/wi/server").unwrap(),
        );
    credentials
        .renew_grant("w1", renewal(vec![pinned], &[]))
        .unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    assert!(
        !get(&clients, port).await,
        "the server has no SPIFFE ID, so it is refused"
    );
    assert!(presented.try_recv().is_err(), "no request reached it");
    credentials.release_all();
}

#[test]
fn a_renewal_outside_a_runtime_changes_nothing() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let credentials = store(FakeIssuer::new(Duration::from_secs(600)));
    credentials.bind("w1", grant(vec![], &["sts"])).unwrap();
    runtime.block_on(async { credentials.admit("w1", &app()).unwrap() });
    let before = lease_expiry(&credentials);
    assert!(
        credentials
            .renew_grant("w1", renewal(vec![], &["sts", "vault"]))
            .is_err()
    );
    assert_eq!(lease_expiry(&credentials), before);
    assert!(credentials.jwt_source("w1", "vault").is_none());

    runtime.block_on(async {
        credentials
            .renew_grant("w1", renewal(vec![], &["sts", "vault"]))
            .unwrap();
        let vault = credentials.jwt_source("w1", "vault").unwrap();
        eventually(|| vault.current().is_ok()).await;
        credentials.release_all();
    });
}
