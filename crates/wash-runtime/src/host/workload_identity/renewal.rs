use super::*;
use crate::host::trust_bundle::SpiffeId;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Credential {
    X509,
    Jwt(String),
}

impl std::fmt::Display for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::X509 => f.write_str("X.509-SVID"),
            Self::Jwt(audience) => write!(f, "JWT-SVID for {audience}"),
        }
    }
}

/// Keep one credential current until the entry is released or dropped.
pub(super) async fn renew(
    entry: Weak<Entry>,
    workload_id: String,
    credential: Credential,
    inner: Weak<Inner>,
) {
    let Some(retry) = inner.upgrade().map(|inner| inner.retry) else {
        return;
    };
    let mut backoff = retry;
    let mut lease_warned = false;
    loop {
        let (Some(held), Some(inner)) = (entry.upgrade(), inner.upgrade()) else {
            return;
        };
        let lease_changed = Arc::clone(&held.lease_changed);
        let changed = lease_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let trust_changed = Arc::clone(&inner.x509_trust_changed);
        let retrusted = trust_changed.notified();
        tokio::pin!(retrusted);
        if matches!(credential, Credential::X509) {
            retrusted.as_mut().enable();
        }
        let Some(parts) = held.request_parts() else {
            if !lease_warned {
                warn!(
                    workload_id,
                    "scheduling lease expired; not asking for credentials until it is renewed"
                );
                lease_warned = true;
            }
            drop((held, inner));
            tokio::select! {
                () = tokio::time::sleep(retry) => {}
                () = &mut changed => {}
            }
            continue;
        };
        lease_warned = false;
        let request = parts.request(&workload_id);
        let outcome =
            tokio::time::timeout(ISSUE_TIMEOUT, issue(&inner, &held, &request, &credential))
                .await
                .unwrap_or_else(|_| {
                    Err(anyhow::anyhow!(
                        "the issuer did not answer within {ISSUE_TIMEOUT:?}"
                    ))
                });
        drop((held, inner));
        let wait = match outcome {
            Ok(expires) => {
                backoff = retry;
                renew_in(SystemTime::now(), expires)
            }
            Err(err) => {
                warn!(workload_id, %credential, %err, "failed to renew the workload's credential");
                let wait = backoff.mul_f64(0.5 + fastrand::f64() / 2.0);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                if matches!(credential, Credential::X509) {
                    tokio::select! {
                        () = tokio::time::sleep(wait) => continue,
                        () = &mut retrusted => {}
                    }
                    backoff = retry;
                    // Spread, since every workload in backoff wakes together.
                    retry.min(RETRY).mul_f64(fastrand::f64())
                } else {
                    wait
                }
            }
        };
        // Lease updates wake an expired lease above, but must not bypass the
        // issuance interval for a credential already being renewed. They do
        // not interrupt error backoff either, which can last MAX_BACKOFF.
        tokio::time::sleep(wait).await;
    }
}

/// Wait half the remaining validity measured after the issuer has answered.
pub(super) fn renew_in(received: SystemTime, expires: SystemTime) -> Duration {
    let life = expires
        .duration_since(received)
        .unwrap_or_default()
        .min(MAX_LIFETIME);
    (life / 2).max(MIN_RENEWAL)
}

/// Issue `credential` and install it. Returns when it expires.
pub(super) async fn issue(
    inner: &Inner,
    entry: &Entry,
    request: &IssueRequest<'_>,
    credential: &Credential,
) -> anyhow::Result<SystemTime> {
    match credential {
        Credential::X509 => issue_x509(inner, entry, request).await,
        Credential::Jwt(audience) => issue_jwt(inner, entry, request, audience).await,
    }
}

async fn issue_x509(
    inner: &Inner,
    entry: &Entry,
    request: &IssueRequest<'_>,
) -> anyhow::Result<SystemTime> {
    let trust = inner
        .x509_trust
        .load_full()
        .ok_or_else(|| anyhow::anyhow!("no X.509-SVID trust domain and bundle configured"))?;
    let requested = match inner.issuer.x509_spiffe_id(request).await? {
        Some(id) => {
            let id = SpiffeId::parse(&id).context("the issuer asked for an invalid SPIFFE ID")?;
            anyhow::ensure!(
                !id.path().is_empty(),
                "the issuer asked for an X.509-SVID with no path"
            );
            anyhow::ensure!(
                id.trust_domain() == trust.domain,
                "the issuer asked for an X.509-SVID in another trust domain"
            );
            Some(id)
        }
        None => None,
    };
    let (csr, der) = {
        let mut key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = rcgen::CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        if let Some(id) = &requested {
            params.subject_alt_names = vec![rcgen::SanType::URI(id.as_str().try_into()?)];
        }
        let csr = params.serialize_request(&key);
        let der = Zeroizing::new(key.serialize_der());
        key.zeroize();
        (csr?, der)
    };
    let svid = inner.issuer.issue_x509(request, csr.der()).await?;
    // Verified against the bundle current when the issuer answers, which a
    // CA rotation may have replaced during the call.
    let trust = inner.x509_trust.load_full().unwrap_or(trust);
    let spiffe_id = trust.verify(&svid.chain)?;
    if let Some(requested) = &requested {
        anyhow::ensure!(
            spiffe_id == requested.as_str(),
            "the issued X.509-SVID names {spiffe_id}, not the {requested} the host asked for"
        );
    }
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.as_slice()));
    entry.store(|| {
        // A renewal may have dropped the last use of an SVID meanwhile.
        anyhow::ensure!(
            entry
                .grant
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .wants_x509(),
            "the grant no longer needs an X.509-SVID"
        );
        let (certified, expires) = RotatingClientIdentity::issued_key(svid.chain, &key)?;
        let mut config = (*inner.host_tls).clone();
        let client_cert = FixedClientCert::new(
            &certified,
            expires,
            (**entry.x509_revoked.load()).clone(),
            Arc::clone(&entry.lease_expiry),
        );
        // Ingress and egress share the same signing guard, including keys
        // retained after selection and before a TLS handshake signs.
        let key = Arc::clone(&client_cert.0);
        config.client_auth_cert_resolver = Arc::new(client_cert);
        config.resumption = rustls::client::Resumption::disabled();
        debug!(
            workload_id = request.workload_id,
            spiffe_id, "installed X.509-SVID"
        );
        entry.set_presenting(Arc::new(Presenting {
            spiffe_id,
            key,
            config: Arc::new(config),
            not_after: expires,
        }));
        Ok(expires)
    })
}

async fn issue_jwt(
    inner: &Inner,
    entry: &Entry,
    request: &IssueRequest<'_>,
    audience: &str,
) -> anyhow::Result<SystemTime> {
    let source = entry
        .jwts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(audience)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("audience {audience} is not granted"))?;
    let svid = inner.issuer.issue_jwt(request, audience).await?;
    let claims = jwt_claims(&svid.token)?;
    anyhow::ensure!(
        claims.aud == [audience],
        "the issued JWT-SVID must name {audience} as its only audience"
    );
    let expires = SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(claims.exp))
        .ok_or_else(|| anyhow::anyhow!("the issued JWT-SVID's exp is out of range"))?;
    anyhow::ensure!(
        expires > SystemTime::now(),
        "the issued JWT-SVID has already expired"
    );
    entry.store(|| {
        anyhow::ensure!(
            !source.revoked.is_cancelled(),
            "audience {audience} is no longer granted"
        );
        source.current.store(Some(Arc::new((
            SecretBytes::new(svid.token.as_bytes()),
            expires,
        ))));
        Ok(expires)
    })
}

pub(super) struct Claims {
    pub(super) exp: u64,
    pub(super) aud: Vec<String>,
}

/// The `exp` and `aud` claims of a compact JWS, unverified: the issuer is
/// trusted, and these only steer renewal and catch a misissued token.
pub(super) fn jwt_claims(token: &str) -> anyhow::Result<Claims> {
    use base64::Engine as _;
    anyhow::ensure!(
        token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte)),
        "the issued JWT-SVID has invalid compact JWS characters"
    );
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("the issued JWT-SVID is not a compact JWS");
    };
    anyhow::ensure!(
        !header.is_empty() && !signature.is_empty(),
        "the issued JWT-SVID has an empty JWS segment"
    );
    let decoder = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    decoder.decode(header)?;
    decoder.decode(signature)?;
    let payload = decoder.decode(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&payload)?;
    let exp = claims
        .get("exp")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("the issued JWT-SVID has no exp claim"))?;
    let aud = match claims.get("aud") {
        Some(serde_json::Value::String(aud)) => vec![aud.clone()],
        Some(serde_json::Value::Array(auds)) => auds
            .iter()
            .map(|a| a.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| {
                anyhow::anyhow!("the issued JWT-SVID has an aud that is not a string")
            })?,
        _ => Vec::new(),
    };
    Ok(Claims { exp, aud })
}
