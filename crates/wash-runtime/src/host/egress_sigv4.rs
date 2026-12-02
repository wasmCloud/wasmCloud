//! AWS Signature Version 4 re-signing for placeholder access keys, for the S3
//! family of services only.
//!
//! The guest's SDK signs with a placeholder access key ID and any secret key.
//! When the host finds a placeholder it holds in the `Credential=` scope, it
//! replaces the access key ID, sets `x-amz-security-token` and `x-amz-date`
//! from its own credentials and clock, and recomputes the signature.
//!
//! The body is never read. The payload hash comes from `x-amz-content-sha256`
//! as the SDK sent it, so a request without one is refused, as are chunked
//! uploads, whose signature chains through every chunk, and query-string
//! (presigned) signing, which would let the host mint URLs anyone can use.
//! Only S3 SDKs send that header, which is why other services are refused:
//! signing them would mean buffering the body to hash it.
//!
//! Zeroizing temporary buffers is best effort: it does not erase copies left
//! by allocation growth or the security token retained in the request headers.

use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use hmac::{Hmac, Mac as _};
use http::{HeaderName, HeaderValue};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::host::egress_credential::{
    CarriesSecret, CredentialError, MAX_LEASE, MIN_RANDOM, MIN_SECRET_LEN, PLACEHOLDER_MARKER,
    Refused, SecretDestination, SecretRoute, SecretString, can_carry_secret, encoded_placeholder,
    has_method_override_param, has_placeholder, implicitly_allows_method, is_override,
    routes_allow,
};

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const CONTENT_SHA256: HeaderName = HeaderName::from_static("x-amz-content-sha256");
const AMZ_DATE: HeaderName = HeaderName::from_static("x-amz-date");
const SECURITY_TOKEN: HeaderName = HeaderName::from_static("x-amz-security-token");
const DECODED_LENGTH: HeaderName = HeaderName::from_static("x-amz-decoded-content-length");

/// Services that send `x-amz-content-sha256` and sign the path as sent.
/// S3 Express session management would return fresh AWS credentials to the guest.
pub const S3_SERVICES: [&str; 3] = ["s3", OBJECT_LAMBDA, "s3-outposts"];

/// Successful Object Lambda responses can contain transformed user data.
const OBJECT_LAMBDA: &str = "s3-object-lambda";

/// Header prefixes that make S3 act beyond the object a request names: read
/// another object into it, or change who may access it or how it is
/// protected. S3 also takes them as query parameters. Refused unless the
/// grant opts in with [`SigV4Secret::allowing_access_changes`].
pub const ACCESS_CHANGE_HEADERS: &[&str] = &[
    "x-amz-copy-source",
    "x-amz-rename-source",
    "x-amz-acl",
    "x-amz-grant-",
    "x-amz-website-redirect-location",
    "x-amz-tagging",
    "x-amz-bypass-governance-retention",
    "x-amz-object-lock-",
    "x-amz-bucket-object-lock-enabled",
    "x-amz-object-ownership",
];

/// Query subresources that read or change a bucket's or object's access,
/// protection or configuration rather than its data, or move data from
/// another key, or act on keys named in the body. Refused on the same terms.
pub const ACCESS_SUBRESOURCES: &[&str] = &[
    "renameObject",
    "abac",
    "requestPayment",
    "acl",
    "policy",
    "policyStatus",
    "tagging",
    "cors",
    "publicAccessBlock",
    "ownershipControls",
    "website",
    "replication",
    "lifecycle",
    "notification",
    "object-lock",
    "retention",
    "legal-hold",
    "versioning",
    "encryption",
    "logging",
    "inventory",
    "analytics",
    "metrics",
    "metadataConfiguration",
    "metadataTable",
    "intelligent-tiering",
    "accelerate",
    // DeleteObjects names its keys in the XML body, past any route prefix.
    "delete",
    // A SELECT restore writes its output to a location named in the body.
    "restore",
];

fn is_access_change_header(name: &str) -> bool {
    ACCESS_CHANGE_HEADERS
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Whether `request` asks S3 to change access, by header or by query.
fn changes_access<B>(request: &hyper::Request<B>) -> bool {
    // Split on `;` as well as `&`, as the method-override check does, since
    // some S3-compatible servers accept either separator.
    let by_query = request.uri().query().is_some_and(|query| {
        query.split(['&', ';']).any(|piece| {
            url::form_urlencoded::parse(piece.as_bytes()).any(|(name, _)| {
                let name = name.to_ascii_lowercase();
                is_access_change_header(&name)
                    || ACCESS_SUBRESOURCES
                        .iter()
                        .any(|subresource| subresource.eq_ignore_ascii_case(&name))
            })
        })
    });
    by_query
        || request
            .headers()
            .keys()
            .any(|name| is_access_change_header(name.as_str()))
}

/// Credentials the host signs with.
#[non_exhaustive]
pub struct AwsCredentials {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: SecretString,
    pub(crate) session_token: Option<SecretString>,
    /// When the credentials stop working, for temporary ones.
    pub(crate) expires_at: Option<SystemTime>,
}

impl AwsCredentials {
    pub fn access_key_id(&self) -> &str {
        &self.access_key_id
    }
    pub fn secret_access_key(&self) -> &str {
        &self.secret_access_key
    }
    pub fn session_token(&self) -> Option<&str> {
        self.session_token.as_deref()
    }
    pub fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }
    pub fn with_session_token(mut self, token: SecretString) -> Self {
        self.session_token = Some(token);
        self
    }
    pub fn with_expiry(mut self, expires_at: SystemTime) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    pub fn new(access_key_id: String, secret_access_key: SecretString) -> Self {
        Self {
            access_key_id,
            secret_access_key,
            session_token: None,
            expires_at: None,
        }
    }
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Where signing credentials come from.
///
/// Called on the request path, so it must answer from what it already holds,
/// as [`EgressCredentialSource`](crate::host::egress_credential::EgressCredentialSource)
/// does.
pub trait AwsCredentialSource: Send + Sync + 'static {
    fn current(&self) -> Result<Arc<AwsCredentials>, CredentialError>;
}

/// Credentials served until their lease runs out, they expire, or they are
/// revoked.
#[derive(Default)]
pub struct LeasedAwsCredentials {
    held: Mutex<AwsLease>,
}

#[derive(Default)]
struct AwsLease {
    credentials: Option<(Arc<AwsCredentials>, Instant)>,
    closed: bool,
    source: Option<Arc<dyn super::egress_credential::EgressCredentialSource>>,
}

impl LeasedAwsCredentials {
    /// A no-op once revoked.
    pub fn renew(&self, credentials: AwsCredentials, valid_for: std::time::Duration) {
        self.renew_from(credentials, valid_for, None);
    }

    pub(super) fn renew_from(
        &self,
        credentials: AwsCredentials,
        valid_for: std::time::Duration,
        source: Option<Arc<dyn super::egress_credential::EgressCredentialSource>>,
    ) {
        let now = Instant::now();
        let until = now.checked_add(valid_for.min(MAX_LEASE)).unwrap_or(now);
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if !held.closed {
            held.source = source;
            held.credentials = Some((Arc::new(credentials), until));
        }
    }

    /// Stop serving for good: a later [`Self::renew`], such as one from a
    /// refresh that was mid-flight, serves nothing.
    pub fn revoke(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.credentials.take();
        held.closed = true;
    }
}

impl AwsCredentialSource for LeasedAwsCredentials {
    fn current(&self) -> Result<Arc<AwsCredentials>, CredentialError> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        match &held.credentials {
            Some((credentials, until))
                if !held
                    .source
                    .as_ref()
                    .is_some_and(|source| source.is_revoked())
                    && Instant::now() < *until
                    && credentials
                        .expires_at
                        .is_none_or(|at| at > SystemTime::now()) =>
            {
                // A lease lapse suspends access without retiring a valid STS
                // session. A verified renewal can authorize that session again.
                if held.source.as_ref().is_some_and(|source| {
                    source
                        .lease_expires_at()
                        .is_some_and(|expires| expires <= SystemTime::now())
                }) {
                    return Err(CredentialError::Unavailable);
                }
                Ok(Arc::clone(credentials))
            }
            _ => {
                held.credentials.take();
                Err(CredentialError::Unavailable)
            }
        }
    }
}

/// A placeholder access key ID the host re-signs for.
///
/// The host signs whatever the guest asks of the granted destinations, so
/// what the credentials' own policy permits there is what the guest may do.
/// Narrow it with [`Self::for_routes`]: on a path-style endpoint the bucket
/// is the first path segment.
pub struct SigV4Secret {
    placeholder: Arc<str>,
    source: Arc<dyn AwsCredentialSource>,
    destinations: Vec<SecretDestination>,
    services: Vec<String>,
    regions: Vec<String>,
    routes: Arc<[SecretRoute]>,
    cross_object: bool,
}

impl SigV4Secret {
    /// `placeholder` is an optional prefix, [`PLACEHOLDER_MARKER`], then at
    /// least [`MIN_RANDOM`] alphanumerics: the shape the host looks for
    /// before it asks for secrets at all. Only letters, digits and '_', as an
    /// access key ID allows.
    pub fn new(placeholder: &str, source: Arc<dyn AwsCredentialSource>) -> anyhow::Result<Self> {
        let shaped = placeholder
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && placeholder
                .split_once(PLACEHOLDER_MARKER)
                .is_some_and(|(prefix, random)| {
                    !prefix.contains(PLACEHOLDER_MARKER)
                        && random.len() >= MIN_RANDOM
                        && random.bytes().all(|b| b.is_ascii_alphanumeric())
                });
        anyhow::ensure!(
            shaped,
            "a SigV4 placeholder is an optional [A-Za-z0-9_] prefix, `{PLACEHOLDER_MARKER}`, then at least {MIN_RANDOM} alphanumerics"
        );
        Ok(Self {
            placeholder: placeholder.into(),
            source,
            destinations: Vec::new(),
            services: Vec::new(),
            regions: Vec::new(),
            routes: Arc::from([]),
            cross_object: false,
        })
    }

    /// The exact https hosts and ports requests may be re-signed for. None
    /// declared refuses every request.
    pub fn for_destinations(
        mut self,
        destinations: impl IntoIterator<Item = SecretDestination>,
    ) -> Self {
        self.destinations.extend(destinations);
        self
    }

    /// Services (the scope's fourth field) requests may be signed for, each
    /// one of [`S3_SERVICES`]. None declared refuses every request.
    ///
    /// An `s3-object-lambda` response is the operator's Lambda's output, so
    /// its success body is passed through unscrubbed. AWS hands that Lambda
    /// a URL presigned with these credentials: one that echoes its event
    /// gives the guest the access key ID and a short-lived presigned URL.
    pub fn for_services<S: AsRef<str>>(
        mut self,
        services: impl IntoIterator<Item = S>,
    ) -> anyhow::Result<Self> {
        for service in services {
            let service = service.as_ref();
            anyhow::ensure!(
                S3_SERVICES.contains(&service),
                "SigV4 re-signing is for {S3_SERVICES:?} only, not {service:?}"
            );
            self.services.push(service.to_string());
        }
        Ok(self)
    }

    /// Regions requests may be signed for. None declared permits any.
    pub fn for_regions<S: Into<String>>(mut self, regions: impl IntoIterator<Item = S>) -> Self {
        self.regions.extend(regions.into_iter().map(Into::into));
        self
    }

    /// Methods and paths requests may be signed for. An empty list is
    /// refused, since it reads as "none"; without this call any route is.
    pub fn for_routes(
        mut self,
        routes: impl IntoIterator<Item = SecretRoute>,
    ) -> anyhow::Result<Self> {
        let routes: Arc<[SecretRoute]> = routes.into_iter().collect();
        anyhow::ensure!(!routes.is_empty(), "a SigV4 grant's routes cannot be empty");
        self.routes = routes;
        Ok(self)
    }

    /// Sign requests that copy or rename from another key, or change access,
    /// tagging, retention or bucket configuration: the headers in
    /// [`ACCESS_CHANGE_HEADERS`] (as headers or query parameters) and the
    /// subresources in [`ACCESS_SUBRESOURCES`], such as `?acl` or `?policy`.
    /// They are refused by default because they reach whatever the
    /// credentials can, beyond the routes granted.
    pub fn allowing_access_changes(mut self) -> Self {
        self.cross_object = true;
        self
    }

    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }
}

impl std::fmt::Debug for SigV4Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigV4Secret")
            .field("destinations", &self.destinations)
            .field("services", &self.services)
            .field("regions", &self.regions)
            .field("routes", &self.routes)
            .field("cross_object", &self.cross_object)
            .finish_non_exhaustive()
    }
}

/// The guest's `Authorization` header, parsed.
struct Signed<'a> {
    access_key_id: &'a str,
    region: &'a str,
    service: &'a str,
    signed_headers: Vec<&'a str>,
}

fn parse_authorization(value: &str) -> Option<Signed<'_>> {
    let rest = value.strip_prefix(ALGORITHM)?.strip_prefix(' ')?;
    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = false;
    for field in rest.split(',') {
        let (name, value) = field.trim().split_once('=')?;
        match name {
            "Credential" => credential = Some(value),
            "SignedHeaders" => signed_headers = Some(value),
            "Signature" => signature = true,
            _ => return None,
        }
    }
    let mut scope = credential?.split('/');
    let (Some(access_key_id), Some(_date), Some(region), Some(service), Some("aws4_request"), None) = (
        scope.next(),
        scope.next(),
        scope.next(),
        scope.next(),
        scope.next(),
        scope.next(),
    ) else {
        return None;
    };
    signature.then_some(Signed {
        access_key_id,
        region,
        service,
        signed_headers: signed_headers?.split(';').collect(),
    })
}

/// Whether `value` is a SigV4 `Authorization` naming a placeholder.
fn names_placeholder(value: &HeaderValue) -> bool {
    value.as_bytes().starts_with(ALGORITHM.as_bytes()) && has_placeholder(value.as_bytes())
}

/// Take `request`'s SigV4 `Authorization` if it names a placeholder, so
/// substitution leaves it to [`resign`].
fn take_authorization<B>(request: &mut hyper::Request<B>) -> Option<HeaderValue> {
    let mut values = request
        .headers()
        .get_all(http::header::AUTHORIZATION)
        .iter();
    match (values.next(), values.next()) {
        (Some(value), None) if names_placeholder(value) => {
            request.headers_mut().remove(http::header::AUTHORIZATION)
        }
        _ => None,
    }
}

/// Substitute `secrets` into `request`, then re-sign it for `signers`, so
/// the signature covers the values that go out. A SigV4 `Authorization`
/// naming a placeholder, and the guest's session token beside it, are held
/// back from substitution: the re-sign replaces both.
pub(crate) fn substitute_and_sign<B>(
    request: &mut hyper::Request<B>,
    secrets: &[crate::host::egress_credential::EgressSecret],
    signers: &[SigV4Secret],
    now: SystemTime,
) -> Result<crate::host::egress_credential::Substituted, Refused> {
    let signing = take_authorization(request);
    if signing.is_some() {
        request.headers_mut().remove(&SECURITY_TOKEN);
    }
    let mut done = crate::host::egress_credential::substitute(request, secrets)?;
    if let Some(authorization) = signing {
        request
            .headers_mut()
            .insert(http::header::AUTHORIZATION, authorization);
    }
    if let Some(signed) = resign(request, signers, now)? {
        for sent in &signed.sent {
            done.note_signed(&signed.placeholder, sent);
        }
        if signed.service == OBJECT_LAMBDA {
            done.keep_success_body();
        }
    }
    Ok(done)
}

/// What a re-sign put on a request: the placeholder it was for, and the
/// host's values it carries (the access key ID and any session token).
pub(crate) struct Resigned {
    pub placeholder: Arc<str>,
    pub service: String,
    sent: Vec<Zeroizing<Vec<u8>>>,
}

impl std::fmt::Debug for Resigned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resigned")
            .field("placeholder", &self.placeholder)
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

/// Re-sign `request` if its SigV4 access key ID is a placeholder in
/// `secrets`. `None` when the request carries no SigV4 placeholder.
pub(crate) fn resign<B>(
    request: &mut hyper::Request<B>,
    secrets: &[SigV4Secret],
    now: SystemTime,
) -> Result<Option<Resigned>, Refused> {
    if request
        .uri()
        .query()
        .is_some_and(|q| q.contains("X-Amz-Credential") && q.contains(PLACEHOLDER_MARKER))
    {
        return Err(CredentialError::Misplaced.into());
    }
    let mut authorizations = request
        .headers()
        .get_all(http::header::AUTHORIZATION)
        .iter();
    let (Some(authorization), None) = (authorizations.next(), authorizations.next()) else {
        return Ok(None);
    };
    if !names_placeholder(authorization) {
        return Ok(None);
    }
    let value = authorization
        .to_str()
        .map_err(|_| Refused::from(CredentialError::Misplaced))?
        .to_string();
    let signed = parse_authorization(&value).ok_or(CredentialError::Misplaced)?;
    let secret = secrets
        .iter()
        .find(|s| *s.placeholder == *signed.access_key_id)
        .ok_or(CredentialError::Unknown)?;
    let refused = |error| Refused {
        placeholder: Some(Arc::clone(&secret.placeholder)),
        error,
    };

    if request.uri().scheme() != Some(&http::uri::Scheme::HTTPS) {
        return Err(refused(CredentialError::NotTls));
    }
    if request
        .uri()
        .authority()
        .is_none_or(|a| a.as_str().contains('@'))
        || !secret
            .destinations
            .iter()
            .any(|destination| destination.matches(request.uri()))
        || !secret.services.iter().any(|s| s == signed.service)
        || (!secret.regions.is_empty() && !secret.regions.iter().any(|r| r == signed.region))
    {
        return Err(refused(CredentialError::Destination));
    }

    if !can_carry_secret(request.method())
        || !implicitly_allows_method(request.method())
        || !routes_allow(&secret.routes, request.method(), request.uri().path())
        || (!secret.cross_object && changes_access(request))
    {
        return Err(refused(CredentialError::Route));
    }
    if has_method_override_param(request.uri())
        || request.headers().keys().any(|name| is_override(name, &[]))
    {
        return Err(refused(CredentialError::Overridden));
    }
    let authority = request
        .uri()
        .authority()
        .map_or("", |authority| authority.as_str());
    if request
        .headers()
        .get_all(http::header::HOST)
        .iter()
        .any(|host| !host.as_bytes().eq_ignore_ascii_case(authority.as_bytes()))
    {
        return Err(refused(CredentialError::Destination));
    }

    let payload_hash = payload_hash(request.headers()).map_err(refused)?;
    let credentials = secret.source.current().map_err(refused)?;
    if credentials.access_key_id.len() < MIN_SECRET_LEN
        || !credentials
            .access_key_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
        || credentials.secret_access_key.is_empty()
        || credentials
            .session_token
            .as_ref()
            .is_some_and(|token| token.len() < MIN_SECRET_LEN)
    {
        return Err(refused(CredentialError::InvalidValue));
    }

    let region = signed.region.to_string();
    let service = signed.service.to_string();
    let mut names: Vec<String> = signed
        .signed_headers
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .filter(|h| h != SECURITY_TOKEN.as_str())
        .collect();
    for required in ["host", AMZ_DATE.as_str(), CONTENT_SHA256.as_str()] {
        names.push(required.to_string());
    }
    if credentials.session_token.is_some() {
        names.push(SECURITY_TOKEN.to_string());
    }
    names.sort();
    names.dedup();
    // A placeholder still in what is signed would be sent, and echoed back in
    // any signature error, so only a fully substituted request is signed.
    let unsubstituted = |bytes: &[u8]| has_placeholder(bytes) || encoded_placeholder(bytes);
    let headers_left = names.iter().any(|name| {
        request
            .headers()
            .get_all(name.as_str())
            .iter()
            .any(|v| unsubstituted(v.as_bytes()))
    });
    if headers_left
        || request
            .uri()
            .path_and_query()
            .is_some_and(|p| unsubstituted(p.as_str().as_bytes()))
    {
        return Err(refused(CredentialError::Misplaced));
    }
    let host = sent_host(request.uri()).ok_or_else(|| refused(CredentialError::Destination))?;

    let stamp = time::OffsetDateTime::from(now);
    let date = format!(
        "{:04}{:02}{:02}",
        stamp.year(),
        u8::from(stamp.month()),
        stamp.day()
    );
    let amz_date = format!(
        "{date}T{:02}{:02}{:02}Z",
        stamp.hour(),
        stamp.minute(),
        stamp.second()
    );
    let headers = request.headers_mut();
    headers.insert(
        http::header::HOST,
        HeaderValue::from_str(&host).map_err(|_| refused(CredentialError::InvalidValue))?,
    );
    headers.remove(&SECURITY_TOKEN);
    headers.insert(
        AMZ_DATE,
        HeaderValue::from_str(&amz_date).map_err(|_| refused(CredentialError::InvalidValue))?,
    );
    if let Some(token) = &credentials.session_token {
        let mut value =
            HeaderValue::from_str(token).map_err(|_| refused(CredentialError::InvalidValue))?;
        value.set_sensitive(true);
        headers.insert(SECURITY_TOKEN, value);
    }

    let canonical = canonical_request(request, &names, &payload_hash).map_err(refused)?;
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "{ALGORITHM}\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let signature = signature(
        &credentials.secret_access_key,
        &date,
        &region,
        &service,
        &string_to_sign,
    );
    let authorization = format!(
        "{ALGORITHM} Credential={}/{scope}, SignedHeaders={}, Signature={signature}",
        credentials.access_key_id,
        names.join(";")
    );
    let mut value = HeaderValue::from_str(&authorization)
        .map_err(|_| refused(CredentialError::InvalidValue))?;
    value.set_sensitive(true);
    request
        .headers_mut()
        .insert(http::header::AUTHORIZATION, value);
    request.extensions_mut().insert(CarriesSecret);
    let mut sent = vec![Zeroizing::new(
        credentials.access_key_id.as_bytes().to_vec(),
    )];
    sent.extend(
        credentials
            .session_token
            .as_ref()
            .map(|token| Zeroizing::new(token.as_bytes().to_vec())),
    );
    Ok(Some(Resigned {
        placeholder: Arc::clone(&secret.placeholder),
        service,
        sent,
    }))
}

/// The `Host` hyper sends for `uri`: its host, and its port unless it is
/// the scheme's default.
fn sent_host(uri: &hyper::Uri) -> Option<String> {
    let host = uri.host()?;
    Some(match uri.port_u16() {
        Some(port) if port != 443 => format!("{host}:{port}"),
        _ => host.to_string(),
    })
}

/// The payload hash as the guest sent it, if it is one the host can sign
/// without reading the body.
fn payload_hash(headers: &http::HeaderMap) -> Result<String, CredentialError> {
    let chunked = headers
        .get_all(http::header::CONTENT_ENCODING)
        .iter()
        .any(|v| v.to_str().is_ok_and(|v| v.contains("aws-chunked")));
    if chunked || headers.contains_key(&DECODED_LENGTH) {
        return Err(CredentialError::Misplaced);
    }
    let mut values = headers.get_all(&CONTENT_SHA256).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(CredentialError::Misplaced);
    };
    let value = value.to_str().map_err(|_| CredentialError::Misplaced)?;
    let is_hash = value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if is_hash || value == "UNSIGNED-PAYLOAD" {
        Ok(value.to_string())
    } else {
        Err(CredentialError::Misplaced)
    }
}

/// The canonical request as the S3 family signs it: the path exactly as
/// sent, never normalized or encoded again.
fn canonical_request<B>(
    request: &hyper::Request<B>,
    names: &[String],
    payload_hash: &str,
) -> Result<Zeroizing<String>, CredentialError> {
    let uri = request.uri();
    let path = match uri.path() {
        "" => "/",
        path => path,
    };
    let mut query: Vec<(Zeroizing<String>, Zeroizing<String>)> = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (
                encode(&query_decode(k.as_bytes())),
                encode(&query_decode(v.as_bytes())),
            )
        })
        .collect();
    query.sort_by(|left, right| {
        (left.0.as_str(), left.1.as_str()).cmp(&(right.0.as_str(), right.1.as_str()))
    });
    let query_len = query
        .iter()
        .map(|(key, value)| key.len() + value.len() + 2)
        .sum();
    let mut canonical_query = Zeroizing::new(String::with_capacity(query_len));
    for (key, value) in &query {
        if !canonical_query.is_empty() {
            canonical_query.push('&');
        }
        canonical_query.push_str(key);
        canonical_query.push('=');
        canonical_query.push_str(value);
    }

    let mut headers = Zeroizing::new(String::new());
    for name in names {
        let value = Zeroizing::new(if name == "host" {
            match request.headers().get(http::header::HOST) {
                Some(host) => host
                    .to_str()
                    .map_err(|_| CredentialError::InvalidValue)?
                    .to_string(),
                None => sent_host(uri).ok_or(CredentialError::Destination)?,
            }
        } else {
            let values: Vec<Zeroizing<String>> = request
                .headers()
                .get_all(name.as_str())
                .iter()
                .map(|v| v.to_str().map(|value| Zeroizing::new(collapse(value))))
                .collect::<Result<_, _>>()
                .map_err(|_| CredentialError::InvalidValue)?;
            if values.is_empty() {
                return Err(CredentialError::Misplaced);
            }
            values
                .iter()
                .map(|value| value.as_str())
                .collect::<Vec<_>>()
                .join(",")
        });
        headers.push_str(name);
        headers.push(':');
        headers.push_str(&value);
        headers.push('\n');
    }
    Ok(Zeroizing::new(format!(
        "{}\n{path}\n{}\n{}\n{}\n{payload_hash}",
        request.method().as_str(),
        canonical_query.as_str(),
        headers.as_str(),
        names.join(";")
    )))
}

/// Trim and collapse runs of spaces (0x20 only, as S3 does), as canonical
/// header values are.
fn collapse(value: &str) -> String {
    value
        .split(' ')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// URI-encode as SigV4 does a query component: everything but unreserved
/// characters.
fn encode(value: &[u8]) -> Zeroizing<String> {
    use std::fmt::Write as _;

    let mut out = Zeroizing::new(String::with_capacity(value.len().saturating_mul(3)));
    for &byte in value {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte))
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// A query component's bytes, decoded as a form is: `+` is a space.
fn query_decode(bytes: &[u8]) -> Zeroizing<Vec<u8>> {
    let spaced = Zeroizing::new(
        bytes
            .iter()
            .map(|&b| if b == b'+' { b' ' } else { b })
            .collect::<Vec<_>>(),
    );
    percent_decode(&spaced)
}

/// The bytes `bytes` percent-decodes to, which need not be UTF-8.
fn percent_decode(bytes: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        let hex = |b: u8| char::from(b).to_digit(16);
        match (byte, bytes.get(i + 1).copied(), bytes.get(i + 2).copied()) {
            (b'%', Some(h), Some(l)) if hex(h).is_some() && hex(l).is_some() => {
                let value = hex(h).unwrap_or_default() * 16 + hex(l).unwrap_or_default();
                out.push(u8::try_from(value).unwrap_or_default());
                i += 3;
            }
            _ => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

fn hmac(key: &[u8], data: &[u8]) -> Zeroizing<Vec<u8>> {
    // HMAC accepts keys of every length, so this never fails.
    let Ok(mut mac) = <Hmac<Sha256>>::new_from_slice(key) else {
        return Zeroizing::new(Vec::new());
    };
    mac.update(data);
    Zeroizing::new(mac.finalize().into_bytes().to_vec())
}

fn signature(
    secret: &str,
    date: &str,
    region: &str,
    service: &str,
    string_to_sign: &str,
) -> String {
    let key = Zeroizing::new(format!("AWS4{secret}"));
    let k_date = hmac(key.as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    hex(&hmac(&k_signing, string_to_sign.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

mod scrub;
pub(crate) use scrub::scrub_signed_response;

#[cfg(test)]
mod tests;
