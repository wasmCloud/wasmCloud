use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use serde_json::{Value, json};

use super::*;
use crate::host::WorkloadReservation as _;

fn lease_key() -> anyhow::Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(&[7; 32]).map_err(|_| anyhow::anyhow!("invalid test seed"))
}

fn signed_store() -> anyhow::Result<WorkloadCredentials> {
    let key = lease_key()?;
    let verifier =
        Ed25519LeaseVerifier::new([("operator-1".into(), key.public_key().as_ref().try_into()?)])?;
    store(FakeIssuer::new(Duration::from_secs(300))).with_lease_verifier(Arc::new(verifier))
}

fn claims(sequence: u64, lifetime: u64) -> anyhow::Result<Value> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs();
    Ok(json!({
        "host_id": "host-1", "workload_id": "w1", "namespace": "tenant-a",
        "identity_ref": "payments", "approved_digests": [digest(1)],
        "iat": now, "exp": now + lifetime, "seq": sequence
    }))
}

fn sign_claims(claims: &Value) -> anyhow::Result<SchedulingLease> {
    sign_with_header(
        claims,
        json!({"alg": "EdDSA", "typ": "wasmcloud-lease+jwt", "kid": "operator-1"}),
    )
}

fn sign_with_header(claims: &Value, header: Value) -> anyhow::Result<SchedulingLease> {
    let encode = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let input = format!(
        "{}.{}",
        encode.encode(serde_json::to_vec(&header)?),
        encode.encode(serde_json::to_vec(claims)?)
    );
    let signature = lease_key()?.sign(input.as_bytes());
    let token = format!("{input}.{}", encode.encode(signature.as_ref()));
    let expiry = claims["exp"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("missing test expiry"))?;
    Ok(SchedulingLease::new(
        b"untrusted legacy token".to_vec(),
        SystemTime::UNIX_EPOCH + Duration::from_secs(expiry),
    )
    .with_signed_lease(token.into_bytes()))
}

fn signed_grant(claims: &Value) -> anyhow::Result<IdentityGrant> {
    let mut grant = grant(vec![], &[])
        .with_identity_ref("payments".into())
        .with_ingress_hosts(vec!["pay.test".into()]);
    grant.scheduling_lease = sign_claims(claims)?;
    Ok(grant)
}

#[tokio::test]
async fn signed_start_and_renewal_authenticate_before_storing() -> anyhow::Result<()> {
    let credentials = signed_store()?;
    credentials.bind("w1", signed_grant(&claims(1, 600)?)?)?;
    credentials.admit("w1", &app())?;
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    assert!(credentials.serves_as("w1", SPIFFE_ID));
    credentials.renew_lease("w1", Some("payments"), sign_claims(&claims(2, 900)?)?)?;
    let grant = entry
        .grant
        .lock()
        .map_err(|_| anyhow::anyhow!("poisoned grant"))?;
    assert_eq!(grant.scheduling_lease.sequence, Some(2));
    assert_eq!(
        entry.lease_expires_at(),
        grant.scheduling_lease.expires_at()
    );
    assert_ne!(
        grant.scheduling_lease.token.as_slice(),
        b"untrusted legacy token"
    );
    assert!(entry.presentable().is_some());
    Ok(())
}

fn invalid_claims() -> anyhow::Result<Vec<Value>> {
    let original = claims(2, 900)?;
    let mut cases = Vec::new();
    for (field, value) in [
        ("host_id", json!("other-host")),
        ("workload_id", json!("other-workload")),
        ("namespace", json!("other-tenant")),
        ("identity_ref", json!("other-identity")),
        ("approved_digests", json!([digest(2)])),
        ("approved_digests", Value::Null),
        ("allow_any_digest", json!(true)),
        ("seq", json!(0)),
        (
            "iat",
            json!(
                original["exp"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("missing expiry"))?
                    + 1
            ),
        ),
    ] {
        let mut bad = original.clone();
        bad[field] = value;
        cases.push(bad);
    }
    cases.push(claims(
        2,
        (MAX_LEASE_TTL + LEASE_CLOCK_SKEW).as_secs() + 10,
    )?);
    Ok(cases)
}

#[test]
fn every_signed_binding_claim_is_checked_before_a_start_is_stored() -> anyhow::Result<()> {
    for bad in invalid_claims()? {
        let credentials = signed_store()?;
        assert!(credentials.bind("w1", signed_grant(&bad)?).is_err());
        assert!(!credentials.is_bound("w1"));
        assert!(credentials.ingress_svid("pay.test").is_none());
    }
    let credentials = signed_store()?;
    let mut bad_signature = signed_grant(&claims(1, 600)?)?;
    // Change the signature, leaving its encoding valid.
    let token = &mut bad_signature.scheduling_lease.token;
    let index = token.len() - 10;
    token[index] = if token[index] == b'A' { b'B' } else { b'A' };
    assert!(credentials.bind("w1", bad_signature).is_err());
    assert!(!credentials.is_bound("w1"));
    Ok(())
}

#[tokio::test]
async fn refused_renewals_preserve_presentation_and_cannot_lock_out_valid_renewals()
-> anyhow::Result<()> {
    let credentials = signed_store()?;
    credentials.bind("w1", signed_grant(&claims(1, 600)?)?)?;
    credentials.admit("w1", &app())?;
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    let before = entry.lease_expires_at();
    let presented = entry
        .presentable()
        .ok_or_else(|| anyhow::anyhow!("missing presentation"))?;
    let mut refused: Vec<_> = invalid_claims()?
        .iter()
        .map(sign_claims)
        .collect::<anyhow::Result<_>>()?;
    refused.push(sign_claims(&claims(1, 900)?)?);
    let mut bad_signature = sign_claims(&claims(2, 3600)?)?;
    let index = bad_signature.token.len() - 10;
    bad_signature.token[index] = b'!';
    refused.push(bad_signature);
    let mut bad_expiry = sign_claims(&claims(2, 900)?)?;
    bad_expiry.expires_at += Duration::from_secs(1);
    refused.push(bad_expiry);
    refused.push(SchedulingLease::new(
        b"forged".to_vec(),
        SystemTime::now() + MAX_LEASE_TTL,
    ));
    for lease in refused {
        assert!(
            credentials
                .renew_lease("w1", Some("payments"), lease)
                .is_err()
        );
        assert_eq!(entry.lease_expires_at(), before);
        assert!(
            entry
                .presentable()
                .is_some_and(|current| Arc::ptr_eq(&current, &presented))
        );
        assert!(credentials.serves_as("w1", SPIFFE_ID));
        assert_eq!(
            entry
                .grant
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned grant"))?
                .scheduling_lease
                .sequence,
            Some(1)
        );
    }
    credentials.renew_lease("w1", Some("payments"), sign_claims(&claims(2, 900)?)?)?;
    assert!(entry.lease_expires_at() > before);
    Ok(())
}

#[test]
fn signed_leases_cannot_downgrade_even_during_legacy_migration() -> anyhow::Result<()> {
    let credentials = signed_store()?.with_legacy_leases(true)?;
    credentials.bind("w1", signed_grant(&claims(1, 600)?)?)?;
    assert!(
        credentials
            .renew_lease(
                "w1",
                Some("payments"),
                SchedulingLease::new(
                    b"legacy".to_vec(),
                    SystemTime::now() + Duration::from_secs(900)
                )
            )
            .is_err()
    );
    assert!(credentials.bind("legacy", grant(vec![], &[])).is_ok());
    assert!(signed_store()?.bind("legacy", grant(vec![], &[])).is_err());
    Ok(())
}

#[test]
fn lease_headers_cannot_select_algorithms_keys_or_extensions() -> anyhow::Result<()> {
    let credentials = signed_store()?;
    for header in [
        json!({"alg":"none", "typ":"wasmcloud-lease+jwt", "kid":"operator-1"}),
        json!({"alg":"EdDSA", "typ":"JWT", "kid":"operator-1"}),
        json!({"alg":"EdDSA", "typ":"wasmcloud-lease+jwt", "kid":"unknown"}),
        json!({"alg":"EdDSA", "typ":"wasmcloud-lease+jwt", "kid":"operator-1", "crit":["b64"], "b64":false}),
    ] {
        let mut grant = signed_grant(&claims(1, 600)?)?;
        grant.scheduling_lease = sign_with_header(&claims(1, 600)?, header)?;
        assert!(credentials.bind("w1", grant).is_err());
        assert!(!credentials.is_bound("w1"));
    }
    Ok(())
}

#[tokio::test]
async fn derived_oauth_and_aws_credentials_stop_at_the_shared_lease_expiry() -> anyhow::Result<()> {
    use crate::host::egress_credential::SecretString;
    use crate::host::egress_sigv4::{
        AwsCredentialSource as _, AwsCredentials, LeasedAwsCredentials,
    };
    use crate::host::token_exchange::{Grant, TokenExchange};

    let issuer = FakeIssuer::new(Duration::from_secs(300));
    let tls = issuer.host_tls();
    let credentials = store(issuer);
    credentials.bind("w1", grant(vec![], &["sts"]))?;
    credentials.admit("w1", &app())?;
    let source = credentials
        .jwt_source("w1", "sts")
        .ok_or_else(|| anyhow::anyhow!("missing JWT source"))?;
    eventually(|| source.current().is_ok()).await;
    let exchange = TokenExchange::new(
        "https://issuer.test/token",
        Grant::TokenExchange,
        source.clone(),
        tls,
    )?;
    exchange.hold_test_token();
    let aws = LeasedAwsCredentials::default();
    aws.renew_from(
        AwsCredentials {
            access_key_id: "access-key".into(),
            secret_access_key: SecretString::new("secret"),
            session_token: None,
            expires_at: None,
        },
        Duration::from_secs(3600),
        Some(source.clone()),
    );
    assert!(exchange.current().is_ok());
    let cached_aws = aws.current()?;
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    *entry
        .lease_expiry
        .lock()
        .map_err(|_| anyhow::anyhow!("poisoned lease"))? = SystemTime::UNIX_EPOCH;
    assert!(!source.is_revoked());
    assert!(source.current().is_err());
    assert!(exchange.current().is_err());
    assert!(aws.current().is_err());

    credentials.renew_lease(
        "w1",
        None,
        SchedulingLease::new(
            b"renewed".to_vec(),
            SystemTime::now() + Duration::from_secs(900),
        ),
    )?;
    assert!(exchange.current().is_ok());
    assert!(Arc::ptr_eq(&cached_aws, &aws.current()?));
    credentials.revoke("w1");
    assert!(exchange.current().is_err());
    assert!(aws.current().is_err());
    Ok(())
}

#[test]
fn operator_signed_jws_is_verified_by_the_host() -> anyhow::Result<()> {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../../../runtime-operator/pkg/workloadidentity/testdata/lease.json"
    ))?;
    let decode = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let public = decode.decode(
        vector["public_key"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing public key"))?,
    )?;
    let key: [u8; 32] = public.as_slice().try_into()?;
    let verifier = Ed25519LeaseVerifier::new([("operator-1".into(), key)])?;
    let token = vector["signed_lease"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing lease"))?;
    let claims = verifier.verify(token.as_bytes())?;
    let digests = vec![format!("sha256:{}", "a".repeat(64))];
    let owner = crate::types::WorkloadOwner::new("Workload", "payments", "w1")?;
    let request = LeaseRequest::new("host-1", "w1", Some("tenant-a"), Some("payments"), &digests)
        .with_owner(&owner);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    assert_eq!(
        claims.validate(&request, now + Duration::from_secs(600), now)?,
        42
    );
    Ok(())
}

#[tokio::test]
async fn signed_binding_uses_the_actual_host_id() -> anyhow::Result<()> {
    let credentials = signed_store()?;
    let host = crate::host::Host::builder()
        .with_id("actual-host")?
        .with_workload_credentials(credentials.clone())
        .build()?;
    let reservation = host
        .workload_reserve("w1")
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(
        host.bind_reserved_identity("w1", reservation, None, signed_grant(&claims(1, 600)?)?)
            .is_err()
    );
    assert!(!credentials.is_bound("w1"));
    host.workload_release("w1", reservation).await;
    Ok(())
}

#[test]
fn an_unadmitted_signed_grant_cannot_be_replaced_with_an_old_sequence() -> anyhow::Result<()> {
    let credentials = signed_store()?;
    credentials.bind("w1", signed_grant(&claims(2, 600)?)?)?;
    assert!(
        credentials
            .bind("w1", signed_grant(&claims(1, 900)?)?)
            .is_err()
    );
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    assert_eq!(
        entry
            .grant
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned grant"))?
            .scheduling_lease
            .sequence,
        Some(2)
    );
    Ok(())
}

#[tokio::test]
async fn native_signed_start_checks_namespace_and_admits_approved_bytes() -> anyhow::Result<()> {
    use crate::types::{Component, Workload, WorkloadStartRequest, WorkloadState};

    let bytes = wat::parse_str("(component)")?;
    let digest = sha256_digest(&bytes);
    let owner = crate::types::WorkloadOwner::new("Workload", "payments", "w1")?;
    let mut signed = claims(1, 600)?;
    signed["owner"] = json!({"kind":"Workload", "name":"payments", "uid":"w1"});
    signed["approved_digests"] = json!([digest]);
    let mut grant = signed_grant(&signed)?;
    grant.digest_policy = DigestPolicy::Pinned(vec![digest.clone()]);
    let request = |namespace: &str| WorkloadStartRequest {
        workload_id: "w1".into(),
        workload: Workload {
            namespace: namespace.into(),
            owner: Some(owner.clone()),
            plugin_secrets: Vec::new(),
            name: "payments".into(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "app".into(),
                bytes: bytes.clone().into(),
                ..Default::default()
            }],
            host_interfaces: Vec::new(),
            volumes: Vec::new(),
        },
    };
    let credentials = signed_store()?;
    let host = crate::host::Host::builder()
        .with_id("host-1")?
        .with_workload_credentials(credentials.clone())
        .build()?
        .start()
        .await?;
    let refused = host
        .workload_start_with_identity(request("other-namespace"), grant)
        .await?;
    assert_eq!(refused.workload_status.workload_state, WorkloadState::Error);
    assert!(!credentials.is_bound("w1"));
    let mut grant = signed_grant(&signed)?;
    grant.digest_policy = DigestPolicy::Pinned(vec![digest]);
    let started = host
        .workload_start_with_identity(request("tenant-a"), grant)
        .await?;
    assert_eq!(
        started.workload_status.workload_state,
        WorkloadState::Running,
        "{}",
        started.workload_status.message
    );
    assert!(credentials.is_bound("w1"));
    host.stop().await?;
    Ok(())
}

#[tokio::test]
async fn retained_tls_signers_follow_authenticated_lease_expiry_and_revocation()
-> anyhow::Result<()> {
    let credentials = signed_store()?;
    credentials.bind("w1", signed_grant(&claims(1, 600)?)?)?;
    credentials.admit("w1", &app())?;
    eventually(|| credentials.spiffe_id("w1").is_some()).await;
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    let (_, ingress) = credentials
        .ingress_svid("pay.test")
        .ok_or_else(|| anyhow::anyhow!("missing ingress key"))?;
    let presenting = entry
        .presentable()
        .ok_or_else(|| anyhow::anyhow!("missing presentation"))?;
    let schemes = [rustls::SignatureScheme::ECDSA_NISTP256_SHA256];
    let egress = presenting
        .config
        .client_auth_cert_resolver
        .resolve(&[], &schemes)
        .ok_or_else(|| anyhow::anyhow!("missing egress key"))?;
    let ingress_signer = ingress
        .key
        .choose_scheme(&schemes)
        .ok_or_else(|| anyhow::anyhow!("missing ingress signer"))?;
    let egress_signer = egress
        .key
        .choose_scheme(&schemes)
        .ok_or_else(|| anyhow::anyhow!("missing egress signer"))?;
    assert!(ingress_signer.sign(b"before expiry").is_ok());
    assert!(egress_signer.sign(b"before expiry").is_ok());

    *entry
        .lease_expiry
        .lock()
        .map_err(|_| anyhow::anyhow!("poisoned lease"))? = SystemTime::UNIX_EPOCH;
    let ingress_refused = ingress_signer.sign(b"after expiry").is_err();
    let egress_refused = egress_signer.sign(b"after expiry").is_err();
    assert!(
        ingress_refused && egress_refused,
        "expired lease: ingress refused={ingress_refused}, egress refused={egress_refused}"
    );

    credentials.renew_lease("w1", Some("payments"), sign_claims(&claims(2, 900)?)?)?;
    assert!(ingress_signer.sign(b"after renewal").is_ok());
    assert!(egress_signer.sign(b"after renewal").is_ok());
    credentials.revoke("w1");
    assert!(ingress_signer.sign(b"after revocation").is_err());
    assert!(egress_signer.sign(b"after revocation").is_err());
    Ok(())
}

#[test]
fn signed_owner_is_checked_on_bind_and_renew() -> anyhow::Result<()> {
    let owner = crate::types::WorkloadOwner::new("WorkloadDeployment", "payments", "owner-1")?;
    let owner_claim = json!({"kind":"WorkloadDeployment", "name":"payments", "uid":"owner-1"});
    let mut valid = claims(1, 600)?;
    valid["owner"] = owner_claim.clone();
    for field in ["kind", "name", "uid"] {
        let credentials = signed_store()?;
        let mut bad = valid.clone();
        bad["owner"][field] = json!("other");
        assert!(
            credentials
                .bind_for_host("host-1", "w1", Some(&owner), signed_grant(&bad)?)
                .is_err()
        );
        assert!(!credentials.is_bound("w1"));
    }
    let credentials = signed_store()?;
    assert!(
        credentials
            .bind_for_host("host-1", "w1", None, signed_grant(&valid)?)
            .is_err()
    );
    assert!(
        credentials
            .bind_for_host(
                "host-1",
                "w1",
                Some(&owner),
                signed_grant(&claims(1, 600)?)?
            )
            .is_err()
    );
    credentials.bind_for_host("host-1", "w1", Some(&owner), signed_grant(&valid)?)?;
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    let before = entry.lease_expires_at();
    let mut renewal = claims(2, 900)?;
    renewal["owner"] = owner_claim;
    let mut bad = renewal.clone();
    bad["owner"]["uid"] = json!("replaced-owner");
    assert!(
        credentials
            .renew_lease("w1", Some("payments"), sign_claims(&bad)?)
            .is_err()
    );
    assert_eq!(entry.lease_expires_at(), before);
    credentials.renew_lease("w1", Some("payments"), sign_claims(&renewal)?)?;
    Ok(())
}

#[test]
fn released_workload_sequences_survive_every_release_path() -> anyhow::Result<()> {
    for release in 0..3 {
        let credentials = signed_store()?.with_legacy_leases(true)?;
        credentials.bind("w1", signed_grant(&claims(1, 600)?)?)?;
        credentials.renew_lease("w1", Some("payments"), sign_claims(&claims(5, 900)?)?)?;
        match release {
            0 => credentials.release("w1"),
            1 => credentials.release_unadmitted("w1"),
            _ => credentials.release_all(),
        }
        assert!(!credentials.is_bound("w1"));
        assert_eq!(
            credentials.inner.released_sequences.policy().max_capacity(),
            None
        );
        assert_eq!(
            credentials.inner.released_sequences.policy().time_to_live(),
            Some(MAX_LEASE_TTL + LEASE_CLOCK_SKEW)
        );
        for sequence in [1, 4, 5] {
            assert!(
                credentials
                    .bind("w1", signed_grant(&claims(sequence, 1000)?)?)
                    .is_err()
            );
            assert!(!credentials.is_bound("w1"));
        }
        assert!(credentials.bind("w1", grant(vec![], &[])).is_err());
        credentials.bind("w1", signed_grant(&claims(6, 1000)?)?)?;
    }
    Ok(())
}

#[tokio::test]
async fn heartbeat_reports_configured_lease_verification() -> anyhow::Result<()> {
    use crate::host::HostApi as _;
    let label = "runtime.wasmcloud.dev/verifies-identity-leases";
    for signed in [false, true] {
        let credentials = if signed {
            signed_store()?
        } else {
            store(FakeIssuer::new(Duration::from_secs(300)))
        };
        let host = crate::host::Host::builder()
            .with_label(label, (!signed).to_string())
            .with_workload_credentials(credentials)
            .build()?;
        let heartbeat = host.heartbeat().await?;
        assert_eq!(heartbeat.labels.get(label), Some(&signed.to_string()));
        // The label has to survive the conversion to the washlet's wire type.
        #[cfg(feature = "washlet")]
        {
            let heartbeat: crate::washlet::types::v2::HostHeartbeat = heartbeat.into();
            assert_eq!(heartbeat.labels.get(label), Some(&signed.to_string()));
        }
    }
    let host = crate::host::Host::builder()
        .with_label(label, "true")
        .build()?;
    assert_eq!(
        host.heartbeat()
            .await?
            .labels
            .get(label)
            .map(String::as_str),
        Some("false")
    );
    Ok(())
}

#[tokio::test]
async fn an_unpinned_grant_needs_a_lease_that_allows_any_digest() -> anyhow::Result<()> {
    let unpinned = |claims: &Value| -> anyhow::Result<IdentityGrant> {
        let mut grant = signed_grant(claims)?;
        grant.digest_policy = DigestPolicy::Unpinned;
        Ok(grant)
    };
    let credentials = signed_store()?;
    let mut nothing_approved = claims(1, 600)?;
    nothing_approved["approved_digests"] = json!([]);
    let mut contradictory = claims(1, 600)?;
    contradictory["allow_any_digest"] = json!(true);
    // The list is a required claim, even when it must be empty.
    let mut null_list = contradictory.clone();
    null_list["approved_digests"] = Value::Null;
    let mut no_list = contradictory.clone();
    if let Some(claims) = no_list.as_object_mut() {
        claims.remove("approved_digests");
    }
    for bad in [
        claims(1, 600)?,
        nothing_approved.clone(),
        contradictory,
        null_list,
        no_list,
    ] {
        assert!(credentials.bind("w1", unpinned(&bad)?).is_err());
        assert!(!credentials.is_bound("w1"));
    }

    let mut any_digest = nothing_approved;
    any_digest["allow_any_digest"] = json!(true);
    credentials.bind("w1", unpinned(&any_digest)?)?;
    credentials.admit("w1", &[loaded(7)])?;

    // A lease renewed alone is held to the policy the grant was bound with.
    assert!(
        credentials
            .renew_lease("w1", Some("payments"), sign_claims(&claims(2, 900)?)?)
            .is_err()
    );
    let mut renewed = claims(2, 900)?;
    renewed["approved_digests"] = json!([]);
    renewed["allow_any_digest"] = json!(true);
    credentials.renew_lease("w1", Some("payments"), sign_claims(&renewed)?)?;
    credentials.release_all();
    Ok(())
}

#[test]
fn claims_built_from_a_request_carry_its_digest_policy() -> anyhow::Result<()> {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let expires = now + Duration::from_secs(600);
    let digests = [digest(1)];
    let pinned = LeaseRequest::new("host-1", "w1", None, None, &digests);
    let unpinned = LeaseRequest::new("host-1", "w1", None, None, &digests).allowing_any_digest();
    for (request, other) in [(&pinned, &unpinned), (&unpinned, &pinned)] {
        let claims = LeaseClaims::new(request, now, expires, 1)?;
        assert!(claims.validate(request, expires, now).is_ok());
        assert!(claims.validate(other, expires, now).is_err());

        // Hosts that predate the claim refuse unknown ones.
        let wire = serde_json::to_value(&claims)?;
        assert_eq!(
            wire.get("allow_any_digest").is_some(),
            request.allows_any_digest()
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_signed_grant_renewal_authenticates_the_grant_it_carries() -> anyhow::Result<()> {
    let credentials = signed_store()?;
    credentials.bind("w1", signed_grant(&claims(1, 600)?)?)?;
    credentials.admit("w1", &app())?;
    let renewed = |claims: &Value| -> anyhow::Result<IdentityGrant> {
        Ok(signed_grant(claims)?.with_jwt_audiences(vec!["sts".into()]))
    };

    assert!(
        credentials
            .renew_grant("w1", renewed(&claims(1, 900)?)?)
            .is_err()
    );
    let mut other_digests = claims(2, 900)?;
    other_digests["approved_digests"] = json!([digest(1), digest(2)]);
    assert!(
        credentials
            .renew_grant("w1", renewed(&other_digests)?)
            .is_err(),
        "the lease must vouch for the digests the grant carries"
    );
    assert!(credentials.jwt_source("w1", "sts").is_none());

    let mut approved = renewed(&other_digests)?;
    approved.digest_policy = DigestPolicy::Pinned(vec![digest(1), digest(2)]);
    credentials.renew_grant("w1", approved)?;
    assert!(credentials.jwt_source("w1", "sts").is_some());
    let entry = credentials
        .entry("w1")
        .ok_or_else(|| anyhow::anyhow!("missing entry"))?;
    let grant = entry
        .grant
        .lock()
        .map_err(|_| anyhow::anyhow!("poisoned grant"))?;
    assert_eq!(grant.scheduling_lease.sequence, Some(2));
    Ok(())
}
