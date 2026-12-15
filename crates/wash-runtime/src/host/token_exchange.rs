//! Access tokens obtained with a workload's JWT-SVID at an OAuth token
//! endpoint, so no client secret exists anywhere.
//!
//! Three grants: RFC 8693 token exchange with the SVID as `subject_token`,
//! RFC 7523 §2.1 with it as the authorization grant, and RFC 7523 §2.2 with it
//! as the client's own authentication. The issued token is checked before it
//! is served, and leased only until it expires, counted from just before the
//! request that obtained it. Dropping a [`TokenRefresh`] forgets the token
//! locally. The endpoint is not told (no RFC 7009 revocation), so the token
//! stays valid upstream until it expires.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use http_body_util::{BodyExt as _, Full, Limited};
use serde::Deserialize;
use tracing::warn;
use zeroize::Zeroizing;

use crate::host::dpop::{DPOP, DpopKey, response_nonce};
use crate::host::egress_credential::{
    CredentialError, CredentialRevocation, EgressCredentialSource, LeasedSource, SecretBytes,
};
use crate::host::http_client::{Alpn, https_connector};

const TOKEN_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const JWT_BEARER: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const CLIENT_ASSERTION_JWT: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const TOKEN_TYPE_JWT: &str = "urn:ietf:params:oauth:token-type:jwt";
const TOKEN_TYPE_ACCESS: &str = "urn:ietf:params:oauth:token-type:access_token";

const MAX_RESPONSE: usize = 64 * 1024;
const RETRY: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MIN_SKEW: Duration = Duration::from_secs(30);
/// The shortest wait between renewals. A token that arrives nearly expired,
/// from a skewed issuer clock say, would otherwise renew in a tight loop that
/// no failure backs off. The lease still ends at the token's own deadline.
const MIN_REFRESH: Duration = Duration::from_secs(1);
const CLOCK_SKEW: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(30);

/// How the SVID is presented to the token endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    /// RFC 8693, the SVID as `subject_token`.
    TokenExchange,
    /// RFC 7523 §2.1, the SVID as the authorization grant.
    JwtBearer,
    /// `client_credentials`, the SVID as the client assertion (RFC 7523 §2.2).
    ClientAssertion,
}

/// How a token is presented once issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenType {
    Bearer,
    Dpop,
}

/// One token endpoint, one grant, one set of requested parameters.
pub struct TokenExchange {
    endpoint: http::Uri,
    grant: Grant,
    subject: Arc<dyn EgressCredentialSource>,
    client_id: Option<String>,
    audiences: Vec<String>,
    resources: Vec<String>,
    scope: Option<String>,
    authorization_details: Option<String>,
    expected_audience: Option<String>,
    max_lifetime: Duration,
    default_lifetime: Duration,
    dpop: Option<Arc<DpopKey>>,
    // Issued by this token endpoint, independently of any resource server.
    endpoint_nonce: Mutex<Option<String>>,
    tls: Arc<rustls::ClientConfig>,
    held: LeasedSource,
    token_type: Mutex<Option<TokenType>>,
    refreshing: AtomicBool,
}

/// A token as the endpoint issued it, after every check passed.
pub struct IssuedToken {
    pub access_token: Zeroizing<String>,
    pub token_type: TokenType,
    pub lifetime: Duration,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<serde_json::Value>,
    issued_token_type: Option<String>,
    scope: Option<String>,
    error: Option<String>,
}

impl Drop for TokenResponse {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.access_token.zeroize();
    }
}

impl TokenExchange {
    #[cfg(test)]
    pub(crate) fn hold_test_token(&self) {
        self.held.renew(
            SecretBytes::new(b"access-token-for-test".to_vec()),
            Duration::from_secs(3600),
        );
    }

    /// `subject` serves the workload's JWT-SVID, as
    /// [`crate::host::workload_identity::WorkloadCredentials::jwt_source`] does.
    pub fn new(
        endpoint: &str,
        grant: Grant,
        subject: Arc<dyn EgressCredentialSource>,
        tls: Arc<rustls::ClientConfig>,
    ) -> anyhow::Result<Self> {
        let endpoint: http::Uri = endpoint.parse()?;
        anyhow::ensure!(
            endpoint.scheme() == Some(&http::uri::Scheme::HTTPS),
            "the token endpoint must be https"
        );
        let held = LeasedSource::with_revocation(subject.revocation());
        Ok(Self {
            endpoint,
            grant,
            subject,
            client_id: None,
            audiences: Vec::new(),
            resources: Vec::new(),
            scope: None,
            authorization_details: None,
            expected_audience: None,
            max_lifetime: Duration::from_secs(24 * 3600),
            default_lifetime: Duration::from_secs(300),
            dpop: None,
            endpoint_nonce: Mutex::default(),
            tls,
            held,
            token_type: Mutex::default(),
            refreshing: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_endpoint(mut self, endpoint: http::Uri) -> Self {
        self.endpoint = endpoint;
        self
    }

    #[cfg(all(test, feature = "wasm_component_model_implements"))]
    pub(crate) fn with_test_token(self, token: &[u8], token_type: TokenType) -> Self {
        self.held
            .renew(SecretBytes::new(token), Duration::from_secs(60));
        *self.token_type.lock().unwrap_or_else(|e| e.into_inner()) = Some(token_type);
        self
    }

    pub fn with_client_id(mut self, client_id: &str) -> Self {
        self.client_id = Some(client_id.to_string());
        self
    }

    /// RFC 8693 `audience`. Sent only with [`Grant::TokenExchange`].
    pub fn with_audience(mut self, audience: &str) -> Self {
        self.audiences.push(audience.to_string());
        self
    }

    /// RFC 8707 `resource`, an absolute URI without a fragment.
    pub fn with_resource(mut self, resource: &str) -> anyhow::Result<Self> {
        iri_string::types::UriAbsoluteStr::new(resource).map_err(|_| {
            anyhow::anyhow!("a resource indicator is an absolute URI without a fragment")
        })?;
        self.resources.push(resource.to_string());
        Ok(self)
    }

    pub fn with_scope(mut self, scope: &str) -> Self {
        self.scope = Some(scope.to_string());
        self
    }

    /// RFC 9396 `authorization_details`: an array of objects, each with a
    /// string `type`.
    pub fn with_authorization_details(
        mut self,
        details: serde_json::Value,
    ) -> anyhow::Result<Self> {
        let entries = details
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| anyhow::anyhow!("authorization_details is a non-empty array"))?;
        anyhow::ensure!(
            entries
                .iter()
                .all(|e| e.get("type").is_some_and(|t| t.is_string())),
            "every authorization_details entry has a string `type`"
        );
        self.authorization_details = Some(serde_json::to_string(&details)?);
        Ok(self)
    }

    /// Refuse a JWT access token whose `aud` does not include `audience`.
    pub fn expecting_audience(mut self, audience: &str) -> Self {
        self.expected_audience = Some(audience.to_string());
        self
    }

    /// The longest `expires_in` accepted, and the lease when none is given.
    pub fn with_lifetimes(mut self, max: Duration, default: Duration) -> Self {
        self.max_lifetime = max;
        self.default_lifetime = default.min(max);
        self
    }

    /// Ask for a token bound to `key` (RFC 9449). A Bearer token is then
    /// refused as a downgrade.
    pub fn with_dpop(mut self, key: Arc<DpopKey>) -> Self {
        self.dpop = Some(key);
        self
    }

    pub fn dpop_key(&self) -> Option<&Arc<DpopKey>> {
        self.dpop.as_ref()
    }

    /// The type of the token currently served.
    pub fn token_type(&self) -> Option<TokenType> {
        *self.token_type.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Exchange the current SVID for a token, without leasing it.
    pub async fn exchange(&self) -> anyhow::Result<IssuedToken> {
        let mut issued = self.exchange_until_closed().await?;
        if let Some(remaining) = self.remaining_authority()? {
            issued.lifetime = issued.lifetime.min(remaining);
        }
        Ok(issued)
    }

    fn remaining_authority(&self) -> Result<Option<Duration>, CredentialError> {
        if self.is_revoked() {
            return Err(CredentialError::Unavailable);
        }
        self.subject
            .lease_expires_at()
            .map(|deadline| {
                deadline
                    .duration_since(SystemTime::now())
                    .ok()
                    .filter(|left| !left.is_zero())
                    .ok_or(CredentialError::Unavailable)
            })
            .transpose()
    }

    async fn exchange_until_closed(&self) -> anyhow::Result<IssuedToken> {
        tokio::select! {
            biased;
            () = self.held.closed() => anyhow::bail!("the token exchange is closed"),
            result = self.request_token() => {
                anyhow::ensure!(!self.is_revoked(), "the token exchange is closed");
                result
            }
        }
    }

    async fn request_token(&self) -> anyhow::Result<IssuedToken> {
        let mut sent = Instant::now();
        let (mut status, nonce_received, mut response) = self.attempt().await?;
        let retry = status == http::StatusCode::BAD_REQUEST
            && response.error.as_deref() == Some("use_dpop_nonce")
            && nonce_received;
        if retry {
            sent = Instant::now();
            (status, _, response) = self.attempt().await?;
        }
        self.check(status, response, sent.elapsed())
    }

    /// One post with the SVID read afresh, so a retry carries whatever the
    /// identity source serves now rather than a replay of the last assertion.
    async fn attempt(&self) -> anyhow::Result<(http::StatusCode, bool, TokenResponse)> {
        anyhow::ensure!(!self.is_revoked(), "the token exchange is closed");
        let svid = self
            .subject
            .current()
            .map_err(|e| anyhow::anyhow!("no workload identity to exchange: {e}"))?;
        let svid = std::str::from_utf8(svid.as_bytes())?;
        let body = self.form(svid);
        tokio::time::timeout(TIMEOUT, self.post(&body))
            .await
            .map_err(|_| anyhow::anyhow!("the token endpoint did not answer in time"))?
    }

    fn form(&self, svid: &str) -> Zeroizing<String> {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        match self.grant {
            Grant::TokenExchange => {
                pairs.extend([
                    ("grant_type", TOKEN_EXCHANGE),
                    ("subject_token", svid),
                    ("subject_token_type", TOKEN_TYPE_JWT),
                    ("requested_token_type", TOKEN_TYPE_ACCESS),
                ]);
                pairs.extend(self.audiences.iter().map(|a| ("audience", a.as_str())));
            }
            Grant::JwtBearer => pairs.extend([("grant_type", JWT_BEARER), ("assertion", svid)]),
            Grant::ClientAssertion => pairs.extend([
                ("grant_type", "client_credentials"),
                ("client_assertion_type", CLIENT_ASSERTION_JWT),
                ("client_assertion", svid),
            ]),
        }
        if let Some(client_id) = &self.client_id {
            pairs.push(("client_id", client_id));
        }
        pairs.extend(self.resources.iter().map(|r| ("resource", r.as_str())));
        if let Some(scope) = &self.scope {
            pairs.push(("scope", scope));
        }
        if let Some(details) = &self.authorization_details {
            pairs.push(("authorization_details", details));
        }
        crate::host::aws_sts::form(&pairs)
    }

    async fn post(&self, body: &str) -> anyhow::Result<(http::StatusCode, bool, TokenResponse)> {
        let mut request = http::Request::post(self.endpoint.clone())
            .header(
                http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(http::header::ACCEPT, "application/json")
            .body(Full::new(bytes::Bytes::from_owner(Zeroizing::new(
                body.as_bytes().to_vec(),
            ))))?;
        if let Some(key) = &self.dpop {
            let nonce = self
                .endpoint_nonce
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let proof = key.proof_with_nonce(&http::Method::POST, &self.endpoint, None, nonce)?;
            request.headers_mut().insert(DPOP, proof);
        }
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https_connector(&self.tls, Alpn::Http1));
        let response = client.request(request).await?;
        let (parts, body) = response.into_parts();
        let nonce = response_nonce(&parts.headers);
        let nonce_received = if let (Some(_), Some(nonce)) = (&self.dpop, nonce) {
            *self
                .endpoint_nonce
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(nonce.to_owned());
            true
        } else {
            false
        };
        let mut body = std::pin::pin!(Limited::new(body, MAX_RESPONSE));
        let mut read = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE));
        while let Some(frame) = body.frame().await {
            let frame =
                frame.map_err(|e| anyhow::anyhow!("failed to read the token response: {e}"))?;
            if let Ok(chunk) = frame.into_data() {
                read.extend_from_slice(&chunk);
                wipe(chunk);
            }
        }
        let body = read;
        let parsed: TokenResponse = serde_json::from_slice(&body).map_err(|_| {
            anyhow::anyhow!("the token endpoint answered {} without JSON", parts.status)
        })?;
        Ok((parts.status, nonce_received, parsed))
    }

    fn check(
        &self,
        status: http::StatusCode,
        mut response: TokenResponse,
        elapsed: Duration,
    ) -> anyhow::Result<IssuedToken> {
        if !status.is_success() {
            // The refresh task logs this error. Only known protocol codes
            // may cross from a token response into a diagnostic.
            let error = response
                .error
                .as_deref()
                .filter(|code| {
                    matches!(
                        *code,
                        "invalid_request"
                            | "invalid_client"
                            | "invalid_grant"
                            | "unauthorized_client"
                            | "unsupported_grant_type"
                            | "invalid_scope"
                            | "invalid_target"
                            | "use_dpop_nonce"
                            | "invalid_dpop_proof"
                            | "server_error"
                            | "temporarily_unavailable"
                    )
                })
                .unwrap_or("unrecognized OAuth error");
            anyhow::bail!("the token endpoint refused the exchange ({status}, {error})");
        }
        let access_token = Zeroizing::new(
            response
                .access_token
                .take()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| anyhow::anyhow!("the token response has no access_token"))?,
        );
        let token_type = match response.token_type.as_deref() {
            Some(t) if t.eq_ignore_ascii_case("dpop") && self.dpop.is_some() => TokenType::Dpop,
            Some(t) if t.eq_ignore_ascii_case("bearer") && self.dpop.is_none() => TokenType::Bearer,
            _ => anyhow::bail!(
                "the token endpoint did not issue the requested {} token type",
                if self.dpop.is_some() {
                    "DPoP"
                } else {
                    "Bearer"
                }
            ),
        };
        if self.grant == Grant::TokenExchange {
            anyhow::ensure!(
                response.issued_token_type.as_deref() == Some(TOKEN_TYPE_ACCESS),
                "the token endpoint did not issue an access token"
            );
        }
        let lifetime = match &response.expires_in {
            None => self.default_lifetime,
            Some(raw) => {
                let secs = match raw {
                    serde_json::Value::Number(n) => n.as_u64(),
                    serde_json::Value::String(s) => s.parse().ok(),
                    _ => None,
                };
                match secs {
                    Some(secs) if secs > 0 && secs <= self.max_lifetime.as_secs() => {
                        Duration::from_secs(secs)
                    }
                    _ => anyhow::bail!(
                        "the token's expires_in is not a whole number of seconds in (0, {}]",
                        self.max_lifetime.as_secs()
                    ),
                }
            }
        };
        if let (Some(requested), Some(granted)) = (&self.scope, &response.scope) {
            let requested: Vec<&str> = requested.split(' ').collect();
            if granted.split(' ').any(|scope| !requested.contains(&scope)) {
                anyhow::bail!("the token endpoint granted an unrequested scope");
            }
        }
        // expires_in counts from the request. JWT exp is an absolute deadline
        // and check_jwt measures its remaining time at receipt.
        let lifetime = self.check_jwt(&access_token, lifetime.saturating_sub(elapsed))?;
        anyhow::ensure!(
            !lifetime.is_zero(),
            "the access token expired before it arrived"
        );
        Ok(IssuedToken {
            access_token,
            token_type,
            lifetime,
        })
    }

    /// A token that parses as a JWT is checked against what was asked for. Its
    /// signature is the resource server's business; a token without a JWT
    /// shape is opaque and passes.
    fn check_jwt(&self, token: &str, lifetime: Duration) -> anyhow::Result<Duration> {
        let Some(claims) = jwt_claims(token) else {
            anyhow::ensure!(
                self.expected_audience.is_none(),
                "an audience is expected but the access token is not a JWT"
            );
            return Ok(lifetime);
        };
        if let Some(expected) = &self.expected_audience {
            let matches = match claims.get("aud") {
                Some(serde_json::Value::String(aud)) => aud == expected,
                Some(serde_json::Value::Array(auds)) => auds.iter().any(|a| a == expected.as_str()),
                _ => false,
            };
            anyhow::ensure!(matches, "the access token is not for audience {expected}");
        }
        if let Some(key) = &self.dpop {
            let jkt = claims.pointer("/cnf/jkt").and_then(|j| j.as_str());
            anyhow::ensure!(
                jkt.is_some(),
                "a DPoP access token carries no cnf.jkt binding"
            );
            anyhow::ensure!(
                jkt == Some(key.thumbprint()),
                "the access token is bound to another key"
            );
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        if let Some(nbf) = claims.get("nbf") {
            let nbf = numeric_date(nbf, "nbf")?;
            anyhow::ensure!(
                nbf <= now + CLOCK_SKEW.as_secs_f64(),
                "the access token is not valid yet"
            );
        }
        match claims.get("exp") {
            None => Ok(lifetime),
            Some(exp) => {
                let exp = numeric_date(exp, "exp")?;
                anyhow::ensure!(exp > now, "the access token has already expired");
                Ok(Duration::try_from_secs_f64(exp - now)
                    .map_or(lifetime, |left| lifetime.min(left)))
            }
        }
    }
}

impl EgressCredentialSource for TokenExchange {
    fn current(&self) -> Result<SecretBytes, CredentialError> {
        self.remaining_authority()?;
        self.held.current()
    }

    fn lease_expires_at(&self) -> Option<std::time::SystemTime> {
        self.subject.lease_expires_at()
    }

    fn revocation(&self) -> Option<CredentialRevocation> {
        self.held.revocation()
    }

    fn is_revoked(&self) -> bool {
        self.held.is_revoked() || self.subject.is_revoked()
    }
}

/// Keeps a [`TokenExchange`] holding a current token until dropped, which
/// stops the refresh and closes the exchange for good. The token is forgotten
/// locally, not revoked at the endpoint.
#[must_use = "the refresh stops and the token is forgotten when this is dropped"]
pub struct TokenRefresh {
    task: tokio::task::JoinHandle<()>,
    exchange: Arc<TokenExchange>,
}

impl Drop for TokenRefresh {
    fn drop(&mut self) {
        self.task.abort();
        self.exchange.held.close();
    }
}

/// Keep `exchange` holding a current token until the returned guard is
/// dropped or the subject is revoked, which closes the exchange for good, even
/// mid-exchange. Each token is renewed well before it expires; failures back
/// off exponentially with jitter. An exchange is refreshed at most once in its
/// life, so a second call is refused.
pub fn spawn_token_refresh(exchange: Arc<TokenExchange>) -> anyhow::Result<TokenRefresh> {
    anyhow::ensure!(
        !exchange.refreshing.swap(true, Ordering::AcqRel),
        "this token exchange is already refreshed"
    );
    let held = Arc::clone(&exchange);
    let revoked = exchange.subject.revocation().unwrap_or_default();
    let task = tokio::spawn(async move {
        let mut failures: u32 = 0;
        while !revoked.is_cancelled() {
            // Cached presentation rechecks the renewable subject deadline on each use.
            let wait = match exchange.exchange_until_closed().await {
                _ if revoked.is_cancelled() => break,
                Ok(issued) => {
                    failures = 0;
                    *exchange
                        .token_type
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(issued.token_type);
                    exchange.held.renew(
                        SecretBytes::new(issued.access_token.as_bytes()),
                        issued.lifetime,
                    );
                    refresh_after(issued.lifetime)
                }
                Err(err) => {
                    warn!(endpoint_host = exchange.endpoint.host(), %err, "failed to exchange a workload identity for an access token");
                    failures = failures.saturating_add(1);
                    backoff(failures)
                }
            };
            tokio::select! {
                () = revoked.cancelled() => break,
                () = tokio::time::sleep(wait) => {}
            }
        }
        exchange.held.close();
    });
    Ok(TokenRefresh {
        task,
        exchange: held,
    })
}

/// Clear a chunk the response was read into, when nothing else shares it.
fn wipe(chunk: bytes::Bytes) {
    use zeroize::Zeroize as _;
    if let Ok(mut owned) = chunk.try_into_mut() {
        owned.as_mut().zeroize();
    }
}

/// When to renew a token: a fifth of its life early, at least [`MIN_SKEW`],
/// but never in the first half of a short token's life, and never sooner than
/// [`MIN_REFRESH`].
fn refresh_after(lifetime: Duration) -> Duration {
    let skew = (lifetime / 5).max(MIN_SKEW).min(lifetime / 2);
    lifetime.saturating_sub(skew).max(MIN_REFRESH)
}

/// Equal jitter, half to all of an exponential ceiling, so many workloads failing
/// against one endpoint do not retry in step.
fn backoff(failures: u32) -> Duration {
    let ceiling = RETRY
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_BACKOFF);
    ceiling.mul_f64(0.5 + fastrand::f64() / 2.0)
}

fn numeric_date(value: &serde_json::Value, claim: &str) -> anyhow::Result<f64> {
    value
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| anyhow::anyhow!("the access token's {claim} is not a NumericDate"))
}

fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    serde_json::from_slice(&B64.decode(payload).ok()?).ok()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
