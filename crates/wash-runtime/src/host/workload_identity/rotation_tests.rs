use super::*;

fn unrelated_ca() -> CertificateDer<'static> {
    FakeIssuer::new(Duration::from_secs(60)).ca_der.clone()
}

fn store_trusting(
    issuer: Arc<FakeIssuer>,
    bundle: Vec<CertificateDer<'static>>,
) -> WorkloadCredentials {
    let tls = issuer.host_tls();
    WorkloadCredentials::new(issuer, tls)
        .with_x509_trust("acme.test", bundle)
        .unwrap()
        .with_retry(Duration::from_millis(20))
}

#[tokio::test]
async fn an_overlapping_bundle_admits_a_new_ca_without_a_restart() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let old = unrelated_ca();
    let credentials = store_trusting(issuer.clone(), vec![old.clone()]);
    bind_and_admit(&credentials);
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) >= 1).await;
    assert_eq!(
        credentials.spiffe_id("w1"),
        None,
        "the new CA is not trusted yet"
    );

    credentials
        .replace_x509_trust_bundle(vec![old.clone(), issuer.ca_der.clone()])
        .unwrap();
    eventually(|| credentials.spiffe_id("w1").is_some()).await;

    credentials.replace_x509_trust_bundle(vec![old]).unwrap();
    assert!(
        credentials.spiffe_id("w1").is_some(),
        "an SVID already held is kept until it is renewed"
    );
    credentials
        .bind(
            "w2",
            grant(vec![MtlsDestination::new("127.0.0.1", 8443).unwrap()], &[]),
        )
        .unwrap();
    credentials.admit("w2", &app()).unwrap();
    let calls = issuer.x509_calls.load(Ordering::SeqCst);
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) > calls).await;
    assert_eq!(
        credentials.spiffe_id("w2"),
        None,
        "a dropped CA no longer verifies new SVIDs"
    );
    credentials.release_all();
}

#[test]
fn a_rejected_bundle_keeps_the_current_one() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(issuer.clone());
    let before = credentials.inner.x509_trust.load_full().unwrap();
    assert!(credentials.replace_x509_trust_bundle(vec![]).is_err());
    assert!(
        credentials
            .replace_x509_trust_bundle(vec![CertificateDer::from(vec![0u8; 8])])
            .is_err()
    );
    let after = credentials.inner.x509_trust.load_full().unwrap();
    assert!(Arc::ptr_eq(&before, &after));
    assert_eq!(after.domain, "acme.test");

    let untrusting = WorkloadCredentials::new(issuer.clone(), issuer.host_tls());
    assert!(
        untrusting
            .replace_x509_trust_bundle(vec![issuer.ca_der.clone()])
            .is_err(),
        "the trust domain is set only with with_x509_trust"
    );
}

#[tokio::test]
async fn a_replaced_bundle_retries_a_failed_issuance_without_waiting_out_backoff() {
    let issuer = FakeIssuer::new(Duration::from_secs(600));
    let old = unrelated_ca();
    let tls = issuer.host_tls();
    let credentials = WorkloadCredentials::new(issuer.clone(), tls)
        .with_x509_trust("acme.test", vec![old.clone()])
        .unwrap()
        .with_retry(Duration::from_secs(600));
    bind_and_admit(&credentials);
    eventually(|| issuer.x509_calls.load(Ordering::SeqCst) == 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(credentials.spiffe_id("w1"), None);

    tokio::time::pause();
    let started = tokio::time::Instant::now();
    credentials
        .replace_x509_trust_bundle(vec![old, issuer.ca_der.clone()])
        .unwrap();
    while credentials.spiffe_id("w1").is_none() {
        // Backoff alone would wait at least half of the 600s retry.
        assert!(started.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    credentials.release_all();
}
