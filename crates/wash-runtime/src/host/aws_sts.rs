//! AWS credentials from a workload's JWT-SVID, through STS
//! `AssumeRoleWithWebIdentity`, so no AWS key exists anywhere.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use http_body_util::{BodyExt as _, Full, Limited};
use tracing::warn;
use zeroize::{Zeroize as _, Zeroizing};

#[cfg(test)]
use crate::host::egress_credential::CredentialRevocation;
use crate::host::egress_credential::{EgressCredentialSource, SecretString};
use crate::host::egress_sigv4::{AwsCredentials, LeasedAwsCredentials};
use crate::host::http_client::{Alpn, https_connector};

/// The global STS endpoint.
pub const DEFAULT_ENDPOINT: &str = "https://sts.amazonaws.com/";

/// Largest STS response read.
const MAX_RESPONSE: usize = 64 * 1024;

/// How long to wait before asking STS again after a failure.
const RETRY: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Longest one exchange, response included, may take.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Exchanges a web identity token for temporary credentials for one role.
#[derive(Clone)]
pub struct StsWebIdentity {
    endpoint: http::Uri,
    role_arn: String,
    session_name: String,
    duration: Duration,
    session_policy: Option<String>,
    tls: Arc<rustls::ClientConfig>,
}

impl StsWebIdentity {
    /// `session_name` appears in CloudTrail; AWS allows 2 to 64 of
    /// letters, digits and `+=,.@_-`.
    pub fn new(
        role_arn: &str,
        session_name: &str,
        tls: Arc<rustls::ClientConfig>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            role_arn.starts_with("arn:") && role_arn.contains(":role/"),
            "{role_arn:?} is not an IAM role ARN"
        );
        anyhow::ensure!(
            (2..=64).contains(&session_name.len())
                && session_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+=,.@_-".contains(&b)),
            "{session_name:?} is not a valid role session name"
        );
        Ok(Self {
            endpoint: http::Uri::from_static(DEFAULT_ENDPOINT),
            role_arn: role_arn.to_string(),
            session_name: session_name.to_string(),
            duration: Duration::from_secs(3600),
            session_policy: None,
            tls,
        })
    }

    /// A regional or private STS endpoint. Must be https.
    pub fn with_endpoint(mut self, endpoint: &str) -> anyhow::Result<Self> {
        let endpoint: http::Uri = endpoint.parse()?;
        anyhow::ensure!(
            endpoint.scheme() == Some(&http::uri::Scheme::HTTPS)
                && endpoint
                    .authority()
                    .is_some_and(|authority| !authority.as_str().contains('@'))
                && endpoint.host().is_some_and(|host| !host.is_empty()),
            "the STS endpoint must be https"
        );
        self.endpoint = endpoint;
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) fn with_test_endpoint(mut self, endpoint: http::Uri) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// How long the credentials asked for last, 15 minutes to 12 hours.
    pub fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = duration.clamp(Duration::from_secs(900), Duration::from_secs(43_200));
        self
    }

    /// An inline JSON session policy restricting the role's permissions.
    /// STS intersects it with the role policy; it cannot grant more access.
    /// Use this to bound S3 actions and resources, including copy sources.
    /// The document must be a JSON object of at most 2,048 characters in
    /// STS's allowed character range. STS validates the policy's semantics.
    pub fn with_session_policy(mut self, policy: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (1..=2048).contains(&policy.chars().count())
                && policy
                    .chars()
                    .all(|ch| matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{ff}')),
            "an STS session policy needs 1 to 2048 characters in the STS policy character range"
        );
        let document: serde_json::Value =
            serde_json::from_str(policy).context("invalid STS session policy JSON")?;
        anyhow::ensure!(
            document.is_object(),
            "an STS session policy must be a JSON object"
        );
        self.session_policy = Some(policy.to_string());
        Ok(self)
    }

    /// Exchange `token` for credentials.
    ///
    /// The copies of the token and of the response this holds are zeroized
    /// when dropped.
    pub async fn assume(&self, token: &[u8]) -> anyhow::Result<AwsCredentials> {
        let token = std::str::from_utf8(token)?;
        let duration = self.duration.as_secs().to_string();
        let mut parameters = vec![
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", &self.role_arn),
            ("RoleSessionName", &self.session_name),
            ("DurationSeconds", &duration),
            ("WebIdentityToken", token),
        ];
        if let Some(policy) = &self.session_policy {
            parameters.push(("Policy", policy));
        }
        let body = form(&parameters);
        let request = http::Request::post(self.endpoint.clone())
            .header(
                http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(http::header::ACCEPT, "application/xml")
            .body(Full::new(SecretBuf {
                bytes: body,
                read: 0,
            }))?;
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https_connector(&self.tls, Alpn::Http1));
        let exchange = async {
            let response = client.request(request).await?;
            let status = response.status();
            let body = Limited::new(response.into_body(), MAX_RESPONSE)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("failed to read the STS response: {e}"))?
                .to_bytes();
            anyhow::Ok((status, secret_text(body)))
        };
        let (status, body) = tokio::time::timeout(EXCHANGE_TIMEOUT, exchange)
            .await
            .map_err(|_| anyhow::anyhow!("STS did not answer in time"))??;
        if !status.is_success() {
            let code = element(&body, "Code");
            let reason = code
                .as_deref()
                .map(String::as_str)
                .filter(|code| {
                    matches!(
                        *code,
                        "AccessDenied"
                            | "ExpiredToken"
                            | "IDPCommunicationError"
                            | "IDPRejectedClaim"
                            | "InvalidIdentityToken"
                            | "MalformedPolicyDocument"
                            | "PackedPolicyTooLarge"
                            | "RegionDisabled"
                            | "Throttling"
                    )
                })
                .unwrap_or("unrecognized STS error");
            anyhow::bail!("STS refused the web identity ({status}, {reason})");
        }
        let field = |name| {
            element(&body, name).ok_or_else(|| anyhow::anyhow!("the STS response has no {name}"))
        };
        let expiration = field("Expiration")?;
        let expires_at: SystemTime = time::OffsetDateTime::parse(
            &expiration,
            &time::format_description::well_known::Rfc3339,
        )?
        .into();
        anyhow::ensure!(
            expires_at > SystemTime::now(),
            "STS returned credentials that have already expired"
        );
        Ok(AwsCredentials {
            access_key_id: field("AccessKeyId")?.to_string(),
            secret_access_key: SecretString::new(field("SecretAccessKey")?.as_str()),
            session_token: Some(SecretString::new(field("SessionToken")?.as_str())),
            expires_at: Some(expires_at),
        })
    }
}

/// A request body that zeroizes itself when dropped.
struct SecretBuf {
    bytes: Zeroizing<String>,
    read: usize,
}

impl bytes::Buf for SecretBuf {
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.read)
    }

    fn chunk(&self) -> &[u8] {
        self.bytes.as_bytes().get(self.read..).unwrap_or_default()
    }

    fn advance(&mut self, count: usize) {
        self.read = self.read.saturating_add(count).min(self.bytes.len());
    }
}

/// `body` as text, zeroizing `body` itself when nothing else shares it.
fn secret_text(body: bytes::Bytes) -> Zeroizing<String> {
    let text = Zeroizing::new(String::from_utf8_lossy(&body).into_owned());
    if let Ok(mut unique) = body.try_into_mut() {
        unique.as_mut().zeroize();
    }
    text
}

/// Revoke the lease even if the executor drops the refresh before its first poll.
struct RefreshLease(Arc<LeasedAwsCredentials>);

impl Drop for RefreshLease {
    fn drop(&mut self) {
        self.0.revoke();
    }
}

impl RefreshLease {
    fn renew(
        &self,
        credentials: AwsCredentials,
        left: Duration,
        identity: &Arc<dyn EgressCredentialSource>,
    ) {
        self.0
            .renew_from(credentials, left, Some(Arc::clone(identity)));
    }
}

/// Keep `into` holding credentials for `sts`'s role, exchanging the token
/// `identity` holds, until the returned task is aborted or `identity` is
/// revoked.
///
/// Credentials are exchanged again half way through their life. They are
/// leased only until they expire, so a failing exchange leaves `into` empty
/// once the last credentials run out rather than serving stale ones. Once
/// `identity` is revoked, even mid-exchange, `into` is closed for good and
/// the task ends, so give each refresh its own `into`.
pub fn spawn_web_identity_refresh(
    sts: StsWebIdentity,
    identity: Arc<dyn EgressCredentialSource>,
    into: Arc<LeasedAwsCredentials>,
) -> tokio::task::JoinHandle<()> {
    let lease = RefreshLease(into);
    let revocation = identity.revocation();
    if revocation.is_none() {
        warn!(
            "the web identity source cannot report revocation; STS credentials stay usable until they expire"
        );
    }
    tokio::spawn(async move {
        let revoked = revocation.unwrap_or_default();
        let mut backoff = RETRY;
        while !revoked.is_cancelled() {
            let wait = match identity.current() {
                Err(_) => retry_delay(&mut backoff),
                Ok(token) => {
                    let assumed = tokio::select! {
                        () = revoked.cancelled() => break,
                        assumed = sts.assume(token.as_bytes()) => assumed,
                    };
                    match assumed {
                        Ok(_) if revoked.is_cancelled() => break,
                        Ok(credentials) => {
                            let left = credentials
                                .expires_at
                                .and_then(|at| at.duration_since(SystemTime::now()).ok())
                                .unwrap_or_default();
                            lease.renew(credentials, left, &identity);
                            backoff = RETRY;
                            (left / 2).max(RETRY)
                        }
                        Err(err) => {
                            warn!(role_arn = sts.role_arn, %err, "failed to exchange a web identity for AWS credentials");
                            retry_delay(&mut backoff)
                        }
                    }
                }
            };
            tokio::select! {
                () = revoked.cancelled() => break,
                () = tokio::time::sleep(wait) => {}
            }
        }
    })
}

fn retry_delay(backoff: &mut Duration) -> Duration {
    let wait = backoff.mul_f64(0.5 + fastrand::f64() / 2.0);
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
    wait
}

/// `pairs` form-encoded straight into a zeroizing buffer.
pub(crate) fn form(pairs: &[(&str, &str)]) -> Zeroizing<String> {
    let capacity = pairs.iter().map(|(k, v)| (k.len() + v.len()) * 3 + 2).sum();
    let mut out = Zeroizing::new(String::with_capacity(capacity));
    for (i, (key, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        form_encode(&mut out, key);
        out.push('=');
        form_encode(&mut out, value);
    }
    out
}

fn form_encode(out: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte))
            }
            _ => {
                out.push('%');
                for nibble in [byte >> 4, byte & 0xf] {
                    out.push(char::from(
                        HEX.get(usize::from(nibble)).copied().unwrap_or(b'0'),
                    ));
                }
            }
        }
    }
}

/// The text of the first `<name>` element, unescaped. STS responses are flat
/// and their values never contain markup, so this reads them without an XML
/// parser.
fn element(xml: &str, name: &str) -> Option<Zeroizing<String>> {
    const ENTITIES: [(&str, char); 5] = [
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&apos;", '\''),
        ("&amp;", '&'),
    ];
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml.get(start..)?.find(&close)?;
    let mut text = xml.get(start..end)?.trim();
    let mut out = Zeroizing::new(String::with_capacity(text.len()));
    while let Some(at) = text.find('&') {
        out.push_str(text.get(..at)?);
        let rest = text.get(at..)?;
        match ENTITIES.iter().find(|(entity, _)| rest.starts_with(entity)) {
            Some((entity, ch)) => {
                out.push(*ch);
                text = rest.get(entity.len()..)?;
            }
            None => {
                out.push('&');
                text = rest.get(1..)?;
            }
        }
    }
    out.push_str(text);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: Option<Zeroizing<String>>) -> Option<String> {
        value.map(|v| v.to_string())
    }

    #[test]
    fn reads_the_credentials_from_an_sts_response() {
        let xml = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult>\
            <Credentials><AccessKeyId>ASIAEXAMPLE</AccessKeyId>\
            <SecretAccessKey>s3cr3t/key+</SecretAccessKey>\
            <SessionToken>tok&amp;en&lt;&bogus;</SessionToken>\
            <Expiration>2026-11-17T12:00:00Z</Expiration></Credentials>\
            </AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";
        assert_eq!(
            text(element(xml, "AccessKeyId")).as_deref(),
            Some("ASIAEXAMPLE")
        );
        assert_eq!(
            text(element(xml, "SecretAccessKey")).as_deref(),
            Some("s3cr3t/key+")
        );
        assert_eq!(
            text(element(xml, "SessionToken")).as_deref(),
            Some("tok&en<&bogus;")
        );
        assert_eq!(text(element(xml, "Missing")), None);
    }

    #[test]
    fn the_form_is_encoded() {
        assert_eq!(
            form(&[("a", "x y"), ("Token", "h.p/s+=")]).as_str(),
            "a=x%20y&Token=h.p%2Fs%2B%3D"
        );
    }

    #[test]
    fn refuses_a_session_name_aws_would_refuse() {
        let tls = crate::host::http_client::default_client_tls_config();
        let arn = "arn:aws:iam::123456789012:role/reports";
        assert!(StsWebIdentity::new(arn, "wl-7f3c", Arc::clone(&tls)).is_ok());
        assert!(StsWebIdentity::new(arn, "has space", Arc::clone(&tls)).is_err());
        assert!(StsWebIdentity::new("not-an-arn", "wl", tls).is_err());
    }

    #[test]
    fn sts_endpoints_require_a_plain_https_authority() {
        let tls = crate::host::http_client::default_client_tls_config();
        let sts = StsWebIdentity::new("arn:aws:iam::123456789012:role/reports", "wl", tls).unwrap();
        for endpoint in [
            "https://",
            "https://user@sts.amazonaws.com/",
            "http://sts.amazonaws.com/",
        ] {
            assert!(sts.clone().with_endpoint(endpoint).is_err(), "{endpoint}");
        }
        assert!(
            sts.with_endpoint("https://sts.us-east-1.amazonaws.com/")
                .is_ok()
        );
    }

    /// Answer every request with `status` and `xml`, recording each body.
    async fn sts(status: u16, xml: String) -> (StsWebIdentity, Arc<std::sync::Mutex<Vec<String>>>) {
        sts_after(Duration::ZERO, status, xml).await
    }

    /// [`sts`], answering each request `delay` after recording its body.
    async fn sts_after(
        delay: Duration,
        status: u16,
        xml: String,
    ) -> (StsWebIdentity, Arc<std::sync::Mutex<Vec<String>>>) {
        use hyper::service::service_fn;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_seen = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let seen = Arc::clone(&server_seen);
                let xml = xml.clone();
                let service = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let seen = Arc::clone(&seen);
                    let xml = xml.clone();
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        seen.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        tokio::time::sleep(delay).await;
                        let mut response = http::Response::new(Full::new(bytes::Bytes::from(xml)));
                        *response.status_mut() = http::StatusCode::from_u16(status).unwrap();
                        Ok::<_, std::convert::Infallible>(response)
                    }
                });
                tokio::spawn(
                    hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service),
                );
            }
        });
        let sts = StsWebIdentity::new(
            "arn:aws:iam::123456789012:role/reports",
            "wl-7f3c",
            crate::host::http_client::default_client_tls_config(),
        )
        .unwrap()
        .with_test_endpoint(format!("http://{addr}/").parse().unwrap());
        (sts, seen)
    }

    /// The parameters of a form body, sorted by name.
    fn parameters(body: &str) -> Vec<(String, String)> {
        let mut parameters: Vec<_> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        parameters.sort();
        parameters
    }

    fn credentials_xml(expires: time::OffsetDateTime) -> String {
        format!(
            "<R><Credentials><AccessKeyId>ASIAX</AccessKeyId>\
             <SecretAccessKey>sk</SecretAccessKey><SessionToken>st</SessionToken>\
             <Expiration>{}</Expiration></Credentials></R>",
            expires
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        )
    }

    #[tokio::test]
    async fn exchanges_the_token_for_credentials() {
        let (sts, seen) = sts(
            200,
            credentials_xml(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
        )
        .await;
        let credentials = sts.assume(b"header.payload.sig").await.unwrap();
        assert_eq!(credentials.access_key_id, "ASIAX");
        assert_eq!(&*credentials.secret_access_key, "sk");
        assert_eq!(credentials.session_token.as_deref(), Some("st"));
        let sent = seen.lock().unwrap()[0].clone();
        assert_eq!(
            parameters(&sent),
            [
                ("Action", "AssumeRoleWithWebIdentity"),
                ("DurationSeconds", "3600"),
                ("RoleArn", "arn:aws:iam::123456789012:role/reports"),
                ("RoleSessionName", "wl-7f3c"),
                ("Version", "2011-06-15"),
                ("WebIdentityToken", "header.payload.sig"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string()))
        );
    }

    /// STS refuses a duration outside 15 minutes to 12 hours, so the request
    /// never carries one.
    #[tokio::test]
    async fn the_requested_duration_is_clamped_to_what_sts_accepts() {
        let (sts, seen) = sts(
            200,
            credentials_xml(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
        )
        .await;
        for (asked, sent) in [(1, "900"), (7200, "7200"), (86_400, "43200")] {
            sts.clone()
                .with_duration(Duration::from_secs(asked))
                .assume(b"header.payload.sig")
                .await
                .unwrap();
            let body = seen.lock().unwrap().pop().unwrap();
            assert!(
                parameters(&body).contains(&("DurationSeconds".into(), sent.into())),
                "{asked}s: {body}"
            );
        }
    }

    #[tokio::test]
    async fn sends_the_session_policy_on_each_exchange() {
        let (sts, seen) = sts(
            200,
            credentials_xml(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
        )
        .await;
        let policy = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"s3:GetObject","Resource":"arn:aws:s3:::reports/a+b&c/*"}]}"#;
        let sts = sts.with_session_policy(policy).unwrap();
        for _ in 0..2 {
            sts.assume(b"header.payload.sig").await.unwrap();
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        for sent in seen.iter() {
            let policies: Vec<_> = url::form_urlencoded::parse(sent.as_bytes())
                .filter(|(name, _)| name == "Policy")
                .map(|(_, value)| value.into_owned())
                .collect();
            assert_eq!(policies, [policy]);
        }
    }

    #[test]
    fn validates_the_session_policy_document_and_sts_limits() {
        let sts = StsWebIdentity::new(
            "arn:aws:iam::123456789012:role/reports",
            "wl",
            crate::host::http_client::default_client_tls_config(),
        )
        .unwrap();
        for invalid in [
            "",
            " ",
            "not json",
            "{",
            "[]",
            "null",
            "true",
            "\"policy\"",
            "{\"x\":\"\u{100}\"}",
            "{\"x\":\"\u{1f}\"}",
        ] {
            assert!(
                sts.clone().with_session_policy(invalid).is_err(),
                "{invalid:?}"
            );
        }
        let at_limit = format!("{{\"x\":\"{}\"}}", "a".repeat(2040));
        assert_eq!(at_limit.len(), 2048);
        assert!(sts.clone().with_session_policy(&at_limit).is_ok());
        assert!(sts.clone().with_session_policy(&(at_limit + " ")).is_err());
        let latin1 = format!("{{\"x\":\"{}\"}}", "é".repeat(2040));
        assert!(sts.clone().with_session_policy(&latin1).is_ok());
        assert!(
            sts.with_session_policy("{\n\t\"Statement\": []\r\n}")
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_refusal_names_the_sts_error_code() {
        let (sts, _) = sts(
            403,
            "<ErrorResponse><Error><Code>AccessDenied</Code><Message>no</Message></Error></ErrorResponse>"
                .into(),
        )
        .await;
        let err = sts.assume(b"h.p.s").await.unwrap_err().to_string();
        assert!(err.contains("403") && err.contains("AccessDenied"), "{err}");

        let (unknown, _) = self::sts(
            403,
            "<Error><Code>custom-response-text</Code></Error>".into(),
        )
        .await;
        let err = unknown.assume(b"h.p.s").await.unwrap_err().to_string();
        assert!(err.contains("unrecognized STS error"));
        assert!(!err.contains("custom-response-text"));
    }

    #[tokio::test]
    async fn expired_or_incomplete_credentials_are_refused() {
        let (expired, _) = sts(
            200,
            credentials_xml(time::OffsetDateTime::now_utc() - time::Duration::minutes(1)),
        )
        .await;
        let err = expired.assume(b"h.p.s").await.unwrap_err().to_string();
        assert!(err.contains("already expired"), "{err}");
        let (partial, _) = sts(
            200,
            "<R><Credentials><AccessKeyId>ASIAX</AccessKeyId></Credentials></R>".into(),
        )
        .await;
        assert!(partial.assume(b"h.p.s").await.is_err());
    }

    #[tokio::test]
    async fn aborting_refresh_closes_credentials_before_they_expire() {
        struct Token;
        impl EgressCredentialSource for Token {
            fn current(
                &self,
            ) -> Result<
                crate::host::egress_credential::SecretBytes,
                crate::host::egress_credential::CredentialError,
            > {
                Ok(b"h.p.s".to_vec().into())
            }
        }
        let (sts, seen) = sts(
            200,
            credentials_xml(time::OffsetDateTime::now_utc() + time::Duration::minutes(10)),
        )
        .await;
        let leased = Arc::new(LeasedAwsCredentials::default());
        let task = spawn_web_identity_refresh(sts, Arc::new(Token), Arc::clone(&leased));
        for _ in 0..200 {
            if leased.current().is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        use crate::host::egress_sigv4::AwsCredentialSource as _;
        assert_eq!(leased.current().unwrap().access_key_id, "ASIAX");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            leased.current().is_err(),
            "aborting refresh closes the lease"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[derive(Default)]
    struct RevocableToken(tokio_util::sync::CancellationToken);

    impl EgressCredentialSource for RevocableToken {
        fn current(
            &self,
        ) -> Result<
            crate::host::egress_credential::SecretBytes,
            crate::host::egress_credential::CredentialError,
        > {
            Ok(b"h.p.s".to_vec().into())
        }

        fn revocation(&self) -> Option<CredentialRevocation> {
            Some(CredentialRevocation(self.0.child_token()))
        }
    }

    #[tokio::test]
    async fn a_revoked_identity_ends_the_refresh_and_its_credentials() {
        use crate::host::egress_sigv4::AwsCredentialSource as _;
        let (sts, _seen) = sts(
            200,
            credentials_xml(time::OffsetDateTime::now_utc() + time::Duration::seconds(600)),
        )
        .await;
        let token = Arc::new(RevocableToken::default());
        let leased = Arc::new(LeasedAwsCredentials::default());
        let task = spawn_web_identity_refresh(sts, token.clone(), Arc::clone(&leased));
        for _ in 0..200 {
            if leased.current().is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(leased.current().is_ok());

        token.0.cancel();
        assert!(
            leased.current().is_err(),
            "revocation is visible before the task runs"
        );
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("the refresh ends at once")
            .unwrap();
        assert!(leased.current().is_err());
    }

    /// A revoke during an exchange ends it there: what STS answers later is
    /// never served, and the credentials stay closed.
    #[tokio::test]
    async fn a_revoke_mid_exchange_serves_nothing() {
        use crate::host::egress_sigv4::AwsCredentialSource as _;
        let (sts, seen) = sts_after(
            Duration::from_secs(2),
            200,
            credentials_xml(time::OffsetDateTime::now_utc() + time::Duration::seconds(600)),
        )
        .await;
        let token = Arc::new(RevocableToken::default());
        let leased = Arc::new(LeasedAwsCredentials::default());
        let task = spawn_web_identity_refresh(sts, token.clone(), Arc::clone(&leased));
        for _ in 0..200 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(seen.lock().unwrap().len(), 1, "the exchange is in flight");

        token.0.cancel();
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("the refresh ends without waiting for STS")
            .unwrap();
        assert!(leased.current().is_err());
        leased.renew(
            AwsCredentials {
                access_key_id: "ASIALATE".into(),
                secret_access_key: SecretString::new("sk"),
                session_token: None,
                expires_at: None,
            },
            Duration::from_secs(60),
        );
        assert!(leased.current().is_err(), "closed for good");
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    #[test]
    fn retry_waits_are_jittered_and_bounded() {
        let mut backoff = RETRY;
        for _ in 0..20 {
            let ceiling = backoff;
            let wait = retry_delay(&mut backoff);
            assert!(wait >= ceiling / 2 && wait <= ceiling);
            assert_eq!(backoff, (ceiling * 2).min(MAX_BACKOFF));
        }
        assert_eq!(backoff, MAX_BACKOFF);
    }
}
