//! Secrets the host writes into a workload's outgoing HTTP requests.
//!
//! The guest holds a placeholder, never the secret. It receives the
//! placeholder where it would have received the secret (an environment
//! variable or config value) and sends it with an unmodified HTTP client. After
//! the request clears `allowed_hosts`, the ingress swaps each placeholder for
//! its secret, but only in the one place its [`SecretForm`] names, for the
//! destinations, and on the routes that secret names. A placeholder anywhere
//! else refuses the request, and so does any placeholder the caller holds no
//! secret for.
//!
//! Implicit method permission allows only GET, HEAD, POST, PUT, PATCH, DELETE
//! and OPTIONS, with exact case. Operators can opt into another method with
//! [`SecretRoute::new`] and an explicit method. TRACE, CONNECT, TRACK and DEBUG
//! are always refused, regardless of case.
//!
//! The request must not set `Host` apart from its authority, which `wasi:http`
//! already forbids, nor any header that asks a server to treat it as another
//! method, path or host (see [`OVERRIDE_HEADERS`]). In the response head the
//! host swaps the secret back for the placeholder in headers and trailers, so
//! an upstream that echoes it (a redirect's `Location`, say) does not hand it
//! to the guest. Response bodies are not scanned, and neither are request
//! bodies, so a server that reads a method override from the body (a `_method`
//! form field) is not covered.

mod substitute;
#[cfg(test)]
pub(crate) mod tests;

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper::Method;
use hyper::header::{self, HeaderName};
use hyper::http::uri::Scheme;
use zeroize::Zeroizing;

pub(crate) use substitute::{
    Refused, Substituted, carries_placeholder, encoded_placeholder, has_placeholder, substitute,
};

/// Every placeholder ends in this marker and at least [`MIN_RANDOM`] random
/// alphanumerics, so the host can recognise one it holds no secret for.
pub const PLACEHOLDER_MARKER: &str = "wash_ph_";

/// Random characters after the marker: about 119 bits, so no two placeholders
/// and no real value ever collide.
pub const MIN_RANDOM: usize = 20;

/// The shortest secret the host substitutes. A shorter one is refused when it
/// is used: swapping it back out of a response would let the guest probe for
/// it a character at a time.
pub const MIN_SECRET_LEN: usize = 16;

/// The longest a [`LeasedSource`] lease runs, whatever it is renewed for.
pub const MAX_LEASE: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Headers a request carrying a secret may not set, because servers and
/// proxies commonly honor them as another method, path, host or scheme.
pub const OVERRIDE_HEADERS: &[&str] = &[
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
    "x-original-method",
    "x-original-url",
    "x-original-uri",
    "x-original-host",
    "x-rewrite-url",
    "x-envoy-original-path",
    "x-forwarded-host",
    "x-forwarded-prefix",
    "x-forwarded-path",
    "x-forwarded-uri",
    "x-forwarded-server",
    "x-forwarded-proto",
    "x-forwarded-port",
    "x-forwarded-scheme",
    "x-host",
    "forwarded",
];

/// A query parameter frameworks honor as the method, refused like
/// [`OVERRIDE_HEADERS`].
const METHOD_OVERRIDE_PARAM: &str = "_method";

/// Headers that describe the message or connection rather than the caller.
const RESERVED: [HeaderName; 7] = [
    header::HOST,
    header::CONTENT_LENGTH,
    header::TRANSFER_ENCODING,
    header::CONNECTION,
    header::TE,
    header::UPGRADE,
    header::CONTENT_TYPE,
];

const ALPHANUMERIC: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// A secret's raw bytes, redacted in [`Debug`] and zeroed on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(Zeroizing::new(bytes.into()))
    }

    /// The raw bytes of the secret. Never log them.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn into_zeroizing(self) -> Zeroizing<Vec<u8>> {
        self.0
    }
}

impl From<Vec<u8>> for SecretBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

impl From<String> for SecretBytes {
    fn from(text: String) -> Self {
        Self::new(text.into_bytes())
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretBytes(<redacted>)")
    }
}

/// Owned UTF-8 secret text, zeroized on drop and redacted in diagnostics.
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn new(text: impl Into<String>) -> Self {
        Self(Zeroizing::new(text.into()))
    }
}

impl std::ops::Deref for SecretString {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretString(<redacted>)")
    }
}

/// A source's permanent revocation signal. Derived credentials stop serving
/// as soon as the source cancels it.
#[derive(Clone, Default)]
pub struct CredentialRevocation(pub(crate) tokio_util::sync::CancellationToken);

impl CredentialRevocation {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.cancel();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    pub async fn cancelled(&self) {
        self.0.cancelled().await;
    }
}

/// The guest that issued an outgoing request, as the host attests it.
#[derive(Clone, Copy, Debug)]
pub struct EgressCaller<'a> {
    workload_id: &'a str,
    namespace: &'a str,
    owner: Option<&'a crate::types::WorkloadOwner>,
    component_id: Option<&'a str>,
}

impl<'a> EgressCaller<'a> {
    pub fn new(
        workload_id: &'a str,
        namespace: &'a str,
        owner: Option<&'a crate::types::WorkloadOwner>,
        component_id: Option<&'a str>,
    ) -> Self {
        Self {
            workload_id,
            namespace,
            owner,
            component_id,
        }
    }

    /// The workload instance ID used to authorize secret grants. The host's
    /// control plane must bind grants to this ID when it starts the workload;
    /// callers of the start API must be trusted to choose workload IDs.
    pub fn workload_id(&self) -> &'a str {
        self.workload_id
    }

    /// The workload's namespace for auditing. Empty when the host was not
    /// told it, as for a host component plugin. This is start-request metadata,
    /// not an authorization identity.
    pub fn namespace(&self) -> &'a str {
        self.namespace
    }

    /// The controller the workload belongs to, as its control plane verified
    /// it: what grants name the workload by, with `namespace`. `None` when the
    /// host was not told one; such a caller matches no grant that names a
    /// workload. Annotations and the workload's own name never stand in for
    /// it, since any workload in the namespace can choose those.
    pub fn owner(&self) -> Option<&'a crate::types::WorkloadOwner> {
        self.owner
    }

    /// `None` when no single component can be attested: the request reached
    /// the host without a component behind it, or the store links multiple
    /// components (whose tasks share one active-component slot). Scope a
    /// secret to the workload to keep it usable then.
    pub fn component_id(&self) -> Option<&'a str> {
        self.component_id
    }
}

/// Why a placeholder was not substituted. Every variant refuses the request.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialError {
    Unavailable,
    NotTls,
    /// The destination host, port or `Host` header is not one the secret is
    /// for.
    Destination,
    /// The method or path is not one the secret is for.
    Route,
    /// The request sets a header or parameter that overrides its method, path
    /// or host.
    Overridden,
    /// The placeholder is somewhere its secret's form does not put it.
    Misplaced,
    /// A placeholder the caller holds no secret for.
    Unknown,
    /// Shorter than [`MIN_SECRET_LEN`], or not a valid value where it is
    /// placed.
    InvalidValue,
    /// The router could not say which secrets the caller holds.
    Undecided,
    /// The host's outgoing handler has not declared it can carry secrets.
    Unsupported,
    /// The caller's TLS policy refused this request.
    TlsRefused,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "secret is not available",
            Self::NotTls => "secret refused for a request that is not https",
            Self::Destination => "secret is not for this destination",
            Self::Route => "secret is not for this method or path",
            Self::Overridden => {
                "request sets a header or parameter that overrides its method, path or host"
            }
            Self::Misplaced => "placeholder is somewhere the host does not substitute",
            Self::Unknown => "placeholder is not one this workload holds",
            Self::InvalidValue => "secret is too short or not a valid value where it is placed",
            Self::Undecided => "no decision on which secrets this caller holds",
            Self::Unsupported => "the host's egress transport does not carry secrets",
            Self::TlsRefused => "the caller's TLS policy refused this request",
        })
    }
}

impl std::error::Error for CredentialError {}

/// Where a secret's value comes from.
///
/// Called on the request path, so it must answer from what it already holds:
/// a source refreshes its value elsewhere and returns
/// [`CredentialError::Unavailable`] once what it holds has expired.
pub trait EgressCredentialSource: Send + Sync + 'static {
    fn current(&self) -> Result<SecretBytes, CredentialError>;

    /// The authority's lease deadline, if any, independent of this token's
    /// expiry. Derived sources must check and forward it on every use so a
    /// renewal moves their deadline too. `None` means no authority lease.
    fn lease_expires_at(&self) -> Option<std::time::SystemTime> {
        None
    }

    /// A token cancelled once this source is gone for good, so anything
    /// derived from it should be dropped too. `None`, the default, is never.
    ///
    /// A source that wraps another must forward this, or what is derived
    /// from the inner one outlives its revocation.
    fn revocation(&self) -> Option<CredentialRevocation> {
        None
    }

    /// Whether [`Self::revocation`] has been cancelled.
    fn is_revoked(&self) -> bool {
        self.revocation().is_some_and(|token| token.is_cancelled())
    }
}

/// A value served only until its lease runs out or it is revoked.
///
/// Whoever holds the authority renews it. If that authority becomes
/// unreachable, the value stops being served when the last lease ends, which
/// bounds how long a revoked secret can outlive its revocation.
#[derive(Default)]
pub struct LeasedSource {
    held: Mutex<Option<(SecretBytes, Instant)>>,
    closed: tokio_util::sync::CancellationToken,
}

impl LeasedSource {
    pub(super) fn with_revocation(parent: Option<CredentialRevocation>) -> Self {
        Self {
            closed: parent
                .map(|token| token.0.child_token())
                .unwrap_or_default(),
            held: Mutex::default(),
        }
    }

    pub(super) async fn closed(&self) {
        self.closed.cancelled().await;
    }

    /// `valid_for` is capped at [`MAX_LEASE`]. A no-op once closed.
    pub fn renew(&self, value: SecretBytes, valid_for: Duration) {
        let now = Instant::now();
        let until = now.checked_add(valid_for.min(MAX_LEASE)).unwrap_or(now);
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if !self.closed.is_cancelled() {
            *held = Some((value, until));
        }
    }

    pub fn revoke(&self) {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Revoke for good: a later [`Self::renew`], such as one from a refresh
    /// that was mid-flight, serves nothing.
    pub fn close(&self) {
        self.closed.cancel();
        self.revoke();
    }
}

impl EgressCredentialSource for LeasedSource {
    fn current(&self) -> Result<SecretBytes, CredentialError> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        match &*held {
            Some((value, until)) if !self.closed.is_cancelled() && Instant::now() < *until => {
                Ok(value.clone())
            }
            _ => {
                held.take();
                Err(CredentialError::Unavailable)
            }
        }
    }

    fn revocation(&self) -> Option<CredentialRevocation> {
        Some(CredentialRevocation(self.closed.child_token()))
    }

    fn is_revoked(&self) -> bool {
        self.closed.is_cancelled()
    }
}

/// The one place in a request a secret's placeholder may stand.
///
/// In every form the placeholder is the whole credential, never part of one,
/// so the host never splices a secret into text the guest chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretForm {
    /// `authorization: Bearer <placeholder>`.
    Bearer,
    /// `authorization: Basic`, with the placeholder as the whole password.
    BasicPassword,
    /// The whole value of this header.
    Header(HeaderName),
    /// The whole value of this query parameter.
    ///
    /// The request is refused if any other query parameter could be read as
    /// the same name by a lenient server: one that differs only in ASCII
    /// case, in `.`, space or an unclosed `[` for `_`, in surrounding
    /// whitespace, or by a `[...]` suffix. A `[...]` suffix is ignored only
    /// when this name has none, so `filter[api_key]` can sit next to
    /// `filter[page]`, but a longer name such as `filter[api_key][]` or
    /// `filter[api_key]x` is still refused, as is any other index next to a
    /// name with an empty `[]`. The request is also refused if any other query
    /// parameter name decodes to non-ASCII. An API that uses both `key` and
    /// `Key` as different parameters cannot carry a secret in either.
    Query(String),
}

impl SecretForm {
    /// Check whether this header or query parameter may carry a secret.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            SecretForm::Header(name) => {
                anyhow::ensure!(
                    !RESERVED.contains(name) && !is_override(name, &[]),
                    "`{name}` cannot carry a secret"
                );
            }
            SecretForm::Query(name) => {
                anyhow::ensure!(!name.is_empty(), "a query parameter needs a name");
                anyhow::ensure!(
                    !name.eq_ignore_ascii_case(METHOD_OVERRIDE_PARAM),
                    "`{name}` cannot carry a secret"
                );
            }
            SecretForm::Bearer | SecretForm::BasicPassword => {}
        }
        Ok(())
    }
}

/// An https host and port a secret may be sent to: an exact host, or
/// `*.<parent>`, any one DNS label in front of `parent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretDestination {
    host: Arc<str>,
    port: u16,
}

impl SecretDestination {
    /// `*.<parent>` on `port`: `a.<parent>`, never `<parent>` itself nor
    /// `a.b.<parent>`. `parent` is a DNS name of at least two labels whose
    /// last is not numeric, so no IP literal and no top-level domain is
    /// covered. Whoever grants it vouches that no name under `parent` is one
    /// the guest controls.
    pub fn any_subdomain_of(parent: &str, port: u16) -> anyhow::Result<Self> {
        anyhow::ensure!(
            valid_dns_host(parent)
                && parent.contains('.')
                && parent
                    .rsplit('.')
                    .next()
                    .is_some_and(|tld| !tld.bytes().all(|b| b.is_ascii_digit())),
            "a secret's wildcard destination is `*.` and a DNS name of at least two labels, not `*.{parent}`"
        );
        anyhow::ensure!(port != 0, "a secret's destination needs a port");
        Ok(Self {
            host: format!("*.{}", parent.to_ascii_lowercase()).into(),
            port,
        })
    }

    fn matches_host(&self, host: &str) -> bool {
        match self.host.strip_prefix("*.") {
            Some(parent) => host.split_once('.').is_some_and(|(label, rest)| {
                valid_dns_host(label) && rest.eq_ignore_ascii_case(parent)
            }),
            None => host.eq_ignore_ascii_case(&self.host),
        }
    }

    /// `host` is a DNS name or IP literal (IPv6 in brackets), with no wildcard
    /// and no trailing dot. A wildcard is granted only through
    /// [`Self::any_subdomain_of`], which says what it covers.
    pub fn new(host: &str, port: u16) -> anyhow::Result<Self> {
        let named = valid_dns_host(host);
        let ipv6 = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .is_some_and(|h| h.parse::<std::net::Ipv6Addr>().is_ok());
        anyhow::ensure!(
            named || ipv6,
            "a secret's destination is an exact host name or IP address, not `{host}`"
        );
        anyhow::ensure!(port != 0, "a secret's destination needs a port");
        Ok(Self {
            host: host.to_ascii_lowercase().into(),
            port,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn matches(&self, uri: &hyper::Uri) -> bool {
        uri.authority()
            .and_then(|authority| https_host_port(authority.as_str()))
            .is_some_and(|(host, port)| self.matches_host(host) && port == self.port)
    }
}

/// Only an omitted port defaults to 443. HTTP's Authority::port_u16 also
/// returns None for an explicit port that it cannot represent.
pub(crate) fn https_host_port(authority: &str) -> Option<(&str, u16)> {
    if !authority.ends_with(']')
        && let Some((host, port)) = authority.rsplit_once(':')
    {
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some((host, port.parse().ok()?));
    }
    Some((authority, 443))
}

/// `host`, `host:port` or `https://host[:port]`, where `host` may be
/// `*.<parent>`; the port defaults to 443.
impl FromStr for SecretDestination {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        let rest = match s.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => rest,
            Some(_) => anyhow::bail!("a secret's destination must be https"),
            None => s,
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = https_host_port(rest)
            .ok_or_else(|| anyhow::anyhow!("a secret's destination has an invalid port"))?;
        match host.strip_prefix("*.") {
            Some(parent) => Self::any_subdomain_of(parent, port),
            None => Self::new(host, port),
        }
    }
}

impl std::fmt::Display for SecretDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// A method and path prefix a secret may be sent on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretRoute {
    method: Option<Method>,
    path_prefix: Arc<str>,
}

impl SecretRoute {
    /// `method` of `None` allows only GET, HEAD, POST, PUT, PATCH, DELETE and
    /// OPTIONS, with exact case. `Some(method)` opts into that exact method,
    /// including extension methods such as PROPFIND. TRACE, CONNECT, TRACK and
    /// DEBUG are refused regardless of case, even when explicitly named.
    /// `path_prefix` matches whole segments: `/v1/repos` allows `/v1/repos/x`
    /// but not `/v1/reposx`.
    pub fn new(method: Option<Method>, path_prefix: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            method.as_ref().is_none_or(can_carry_secret),
            "TRACE, CONNECT, TRACK and DEBUG cannot carry an egress secret"
        );
        anyhow::ensure!(
            path_prefix.starts_with('/')
                && !path_prefix.contains(['?', '#'])
                && path_prefix
                    .parse::<hyper::http::uri::PathAndQuery>()
                    .is_ok()
                && !is_ambiguous(path_prefix),
            "a route needs an absolute path without a query, fragment, dot segments or escapes"
        );
        Ok(Self {
            method,
            path_prefix: path_prefix.into(),
        })
    }

    pub fn method(&self) -> Option<&Method> {
        self.method.as_ref()
    }

    pub fn path_prefix(&self) -> &str {
        &self.path_prefix
    }

    pub(crate) fn allows(&self, method: &Method, path: &str) -> bool {
        self.method.as_ref().map_or_else(
            || implicitly_allows_method(method),
            |allowed| allowed == method,
        ) && is_under(path, &self.path_prefix)
    }
}

/// A secret a workload may send by placeholder.
#[derive(Clone)]
pub struct EgressSecret {
    placeholder: Arc<str>,
    form: SecretForm,
    destinations: Arc<[SecretDestination]>,
    routes: Arc<[SecretRoute]>,
    refused_headers: Arc<[HeaderName]>,
    source: Arc<dyn EgressCredentialSource>,
}

/// Validate the SDK prefix before minting a placeholder.
pub fn validate_placeholder_prefix(prefix: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && !prefix.contains(PLACEHOLDER_MARKER),
        "a placeholder prefix uses only [A-Za-z0-9_-] and does not contain `{PLACEHOLDER_MARKER}`"
    );
    Ok(())
}

/// A new placeholder: `prefix`, the marker, then random alphanumerics, padded
/// to `len` characters when that is longer than the minimum.
///
/// The prefix lets a placeholder pass an SDK that checks a key's shape before
/// sending it, such as `sk-` or `ghp_`.
pub fn mint_placeholder(prefix: &str, len: usize) -> anyhow::Result<String> {
    validate_placeholder_prefix(prefix)?;
    let fixed = prefix.len() + PLACEHOLDER_MARKER.len();
    let target = fixed + len.saturating_sub(fixed).max(MIN_RANDOM);
    let mut placeholder = format!("{prefix}{PLACEHOLDER_MARKER}");
    while placeholder.len() < target {
        let random = rand::random::<[u8; 32]>();
        // Rejection sampling keeps every character equally likely.
        let chars = random
            .iter()
            .filter(|byte| **byte < 248)
            .filter_map(|byte| ALPHANUMERIC.get(usize::from(byte % 62)))
            .take(target - placeholder.len());
        placeholder.extend(chars.map(|c| char::from(*c)));
    }
    Ok(placeholder)
}

impl EgressSecret {
    /// Sent for no destination until [`Self::for_destinations`].
    ///
    /// The placeholder is `[prefix]wash_ph_` and at least [`MIN_RANDOM`]
    /// alphanumerics (see [`mint_placeholder`]).
    pub fn new(
        placeholder: impl Into<Arc<str>>,
        source: Arc<dyn EgressCredentialSource>,
        form: SecretForm,
    ) -> anyhow::Result<Self> {
        let placeholder = placeholder.into();
        let shaped = placeholder
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && placeholder
                .split_once(PLACEHOLDER_MARKER)
                .is_some_and(|(prefix, random)| {
                    !prefix.contains(PLACEHOLDER_MARKER)
                        && random.len() >= MIN_RANDOM
                        && random.bytes().all(|b| b.is_ascii_alphanumeric())
                });
        anyhow::ensure!(
            shaped,
            "a placeholder is an optional [A-Za-z0-9_-] prefix, `{PLACEHOLDER_MARKER}`, then at \
             least {MIN_RANDOM} alphanumerics"
        );
        form.validate()?;
        Ok(Self {
            placeholder,
            form,
            destinations: Arc::from([]),
            routes: Arc::from([]),
            refused_headers: Arc::from([]),
            source,
        })
    }

    pub fn for_destinations(
        mut self,
        destinations: impl IntoIterator<Item = SecretDestination>,
    ) -> anyhow::Result<Self> {
        let destinations: Arc<[SecretDestination]> = destinations.into_iter().collect();
        anyhow::ensure!(!destinations.is_empty(), "a secret needs a destination");
        self.destinations = destinations;
        Ok(self)
    }

    /// Methods and paths the secret may be sent on. An empty list is refused,
    /// since it reads as "none"; use [`Self::any_route`] to allow every path.
    /// Routes without a method allow only GET, HEAD, POST, PUT, PATCH, DELETE
    /// and OPTIONS, with exact case. To opt into an extension method, name it
    /// explicitly in [`SecretRoute::new`]. TRACE, CONNECT, TRACK and DEBUG are
    /// always refused, regardless of case.
    pub fn for_routes(
        mut self,
        routes: impl IntoIterator<Item = SecretRoute>,
    ) -> anyhow::Result<Self> {
        let routes: Arc<[SecretRoute]> = routes.into_iter().collect();
        anyhow::ensure!(
            !routes.is_empty(),
            "a secret needs a route, or `any_route` to allow every one"
        );
        self.routes = routes;
        Ok(self)
    }

    /// Send the secret on any path of its destinations with GET, HEAD, POST,
    /// PUT, PATCH, DELETE or OPTIONS, with exact case. This is also the default.
    /// To opt into another method, use [`Self::for_routes`] with an explicit
    /// method in [`SecretRoute::new`]. TRACE, CONNECT, TRACK and DEBUG are always
    /// refused, regardless of case.
    pub fn any_route(mut self) -> Self {
        self.routes = Arc::from([]);
        self
    }

    /// Headers refused on a request carrying this secret, beyond
    /// [`OVERRIDE_HEADERS`], which are always refused.
    pub fn refusing_headers(mut self, headers: impl IntoIterator<Item = HeaderName>) -> Self {
        self.refused_headers = headers.into_iter().collect();
        self
    }

    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    pub fn form(&self) -> &SecretForm {
        &self.form
    }

    pub fn destinations(&self) -> &[SecretDestination] {
        &self.destinations
    }

    pub fn routes(&self) -> &[SecretRoute] {
        &self.routes
    }

    pub fn refused_headers(&self) -> &[HeaderName] {
        &self.refused_headers
    }

    pub(super) fn found_in(&self, haystack: &[u8]) -> bool {
        substitute::contains(haystack, self.placeholder.as_bytes())
    }

    pub(super) fn check<B>(&self, request: &hyper::Request<B>) -> Result<(), CredentialError> {
        let uri = request.uri();
        if uri.scheme() != Some(&Scheme::HTTPS) {
            return Err(CredentialError::NotTls);
        }
        if !can_carry_secret(request.method())
            || (self.routes.is_empty() && !implicitly_allows_method(request.method()))
        {
            return Err(CredentialError::Route);
        }
        if !self.destinations.iter().any(|d| d.matches(uri)) {
            return Err(CredentialError::Destination);
        }

        let authority = uri.authority().map_or("", |a| a.as_str());
        let host_header = request.headers().get_all(header::HOST);
        if host_header
            .iter()
            .any(|h| !h.as_bytes().eq_ignore_ascii_case(authority.as_bytes()))
        {
            return Err(CredentialError::Destination);
        }

        if has_method_override_param(uri)
            || request
                .headers()
                .keys()
                .any(|name| is_override(name, &self.refused_headers))
        {
            return Err(CredentialError::Overridden);
        }

        if !routes_allow(&self.routes, request.method(), uri.path()) {
            return Err(CredentialError::Route);
        }
        Ok(())
    }

    /// The secret's value, refused if it is too short to swap back safely.
    pub(super) fn value(&self) -> Result<Zeroizing<Vec<u8>>, Refused> {
        let value = self.source.current().map_err(|e| self.refuse(e))?;
        if value.len() < MIN_SECRET_LEN {
            return Err(self.refuse(CredentialError::InvalidValue));
        }
        Ok(value.into_zeroizing())
    }

    pub(super) fn refuse(&self, error: CredentialError) -> Refused {
        Refused {
            placeholder: Some(Arc::clone(&self.placeholder)),
            error,
        }
    }
}

impl std::fmt::Debug for EgressSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressSecret")
            .field("placeholder", &self.placeholder)
            .field("form", &self.form)
            .field("destinations", &self.destinations)
            .field("routes", &self.routes)
            .finish_non_exhaustive()
    }
}

/// Whether `host` is a valid DNS hostname or IPv4 literal (non-empty labels of
/// ASCII alphanumerics and internal hyphens, with no trailing dot).
pub(crate) fn valid_dns_host(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Check both `&`- and `;`-delimited query parameters for `_method`, since
/// some frameworks split queries on semicolons.
pub(crate) fn has_method_override_param(uri: &hyper::Uri) -> bool {
    uri.query().is_some_and(|query| {
        query.split(['&', ';']).any(|piece| {
            url::form_urlencoded::parse(piece.as_bytes())
                .any(|(name, _)| name.eq_ignore_ascii_case(METHOD_OVERRIDE_PARAM))
        })
    })
}

pub(crate) fn is_override(name: &HeaderName, extra: &[HeaderName]) -> bool {
    OVERRIDE_HEADERS.contains(&name.as_str()) || extra.contains(name)
}

/// Whether one of `routes` allows `method` and `path`. No routes allows all.
pub(crate) fn routes_allow(routes: &[SecretRoute], method: &Method, path: &str) -> bool {
    routes.is_empty()
        || (!is_ambiguous(path) && routes.iter().any(|route| route.allows(method, path)))
}

/// Whether `path` has a form a server might resolve differently than a prefix
/// match reads it.
pub(crate) fn is_ambiguous(path: &str) -> bool {
    path.contains('%')
        || path.contains(';')
        || path.contains('\\')
        || path.contains("//")
        || path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
}

/// Methods allowed without an explicit operator route. Method tokens are
/// case-sensitive, so lowercase spellings are extension methods.
pub(crate) fn implicitly_allows_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET
            | Method::HEAD
            | Method::POST
            | Method::PUT
            | Method::PATCH
            | Method::DELETE
            | Method::OPTIONS
    )
}

/// TRACE and TRACK reflect request headers in the body. DEBUG enables server
/// diagnostics. CONNECT opens a tunnel beyond the authorized HTTP route.
pub(crate) fn can_carry_secret(method: &Method) -> bool {
    !method.as_str().eq_ignore_ascii_case("TRACE")
        && !method.as_str().eq_ignore_ascii_case("CONNECT")
        && !method.as_str().eq_ignore_ascii_case("TRACK")
        && !method.as_str().eq_ignore_ascii_case("DEBUG")
}

fn is_under(path: &str, prefix: &str) -> bool {
    prefix == "/"
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| prefix.ends_with('/') || rest.starts_with('/'))
}

/// Set on a request once the host has written a secret into it.
///
/// An [`crate::host::http::OutgoingHandler`] must send such a request only
/// over TLS verified against the host's own trust roots, or over the TLS the
/// workload's identity grant configures for that destination, ignoring any
/// other per-workload TLS configuration.
#[derive(Clone, Copy, Debug)]
pub struct CarriesSecret;

/// One use or refusal of a placeholder, for audit.
#[derive(Debug)]
pub struct SecretUse<'a> {
    caller: EgressCaller<'a>,
    placeholder: Option<&'a str>,
    method: &'a Method,
    authority: &'a str,
    path: &'a str,
    outcome: Result<(), &'a CredentialError>,
}

/// A rejected request may still carry userinfo in its authority.
pub(crate) fn audit_authority(uri: &http::Uri) -> &str {
    let authority = uri.authority().map_or("", |a| a.as_str());
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port)
}

impl<'a> SecretUse<'a> {
    pub(crate) fn new(
        caller: EgressCaller<'a>,
        placeholder: Option<&'a str>,
        method: &'a Method,
        authority: &'a str,
        path: &'a str,
        outcome: Result<(), &'a CredentialError>,
    ) -> Self {
        Self {
            caller,
            placeholder,
            method,
            authority,
            path,
            outcome,
        }
    }

    pub fn caller(&self) -> EgressCaller<'a> {
        self.caller
    }

    /// `None` when the refused placeholder is not one the caller holds.
    pub fn placeholder(&self) -> Option<&'a str> {
        self.placeholder
    }

    pub fn method(&self) -> &'a Method {
        self.method
    }

    pub fn authority(&self) -> &'a str {
        self.authority
    }

    /// Without the query, which may hold the secret.
    pub fn path(&self) -> &'a str {
        self.path
    }

    pub fn outcome(&self) -> Result<(), &'a CredentialError> {
        self.outcome
    }
}
