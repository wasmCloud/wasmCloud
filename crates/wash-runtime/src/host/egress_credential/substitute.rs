//! Request placeholder substitution and response secret redaction.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use zeroize::Zeroizing;

use super::{
    CarriesSecret, CredentialError, EgressSecret, MIN_RANDOM, PLACEHOLDER_MARKER, SecretForm,
};

/// A refused substitution and the placeholder it was for, when known.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    pub placeholder: Option<Arc<str>>,
    pub error: CredentialError,
}

impl From<CredentialError> for Refused {
    fn from(error: CredentialError) -> Self {
        Self {
            placeholder: None,
            error,
        }
    }
}

/// What a substitution wrote, kept until the response head is back.
#[derive(Default)]
pub(crate) struct Substituted {
    pub used: Vec<Arc<str>>,
    /// Each spelling of a secret that went out, and the placeholder spelling
    /// it replaced, longest first.
    sent: Vec<(Zeroizing<Vec<u8>>, Vec<u8>)>,
    /// Values a re-signed request carried, which a response body may echo.
    signed: Vec<(Zeroizing<Vec<u8>>, Vec<u8>)>,
    /// Successful Object Lambda responses may carry transformed object bytes.
    keep_success_body: bool,
}

impl std::fmt::Debug for Substituted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Substituted")
            .field("used", &self.used)
            .finish_non_exhaustive()
    }
}

impl Substituted {
    /// For a credential written in directly rather than by placeholder, so
    /// [`Self::revert`] swaps each spelling of one of `presented` for
    /// `redacted`, or drops the header.
    #[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
    pub(crate) fn note_presented(&mut self, presented: &[&[u8]], redacted: &[u8]) {
        for value in presented.iter().filter(|v| !v.is_empty()) {
            if !self.sent.iter().any(|(sent, _)| sent.as_slice() == *value) {
                self.sent
                    .push((Zeroizing::new(value.to_vec()), redacted.to_vec()));
            }
        }
        self.sent
            .sort_by_key(|(sent, _)| std::cmp::Reverse(sent.len()));
    }

    fn note_value(&mut self, secret: &EgressSecret, value: &[u8]) {
        self.note(secret, value, secret.placeholder.as_bytes());
    }

    /// Record `sent`, a value the host signed in for `placeholder`, so it is
    /// reverted in response headers and scrubbed from the response body.
    pub(crate) fn note_signed(&mut self, placeholder: &Arc<str>, sent: &[u8]) {
        if !self.used.contains(placeholder) {
            self.used.push(Arc::clone(placeholder));
        }
        if sent.is_empty() || self.signed.iter().any(|(s, _)| **s == *sent) {
            return;
        }
        let pair = (
            Zeroizing::new(sent.to_vec()),
            placeholder.as_bytes().to_vec(),
        );
        self.sent.push((pair.0.clone(), pair.1.clone()));
        self.sent
            .sort_by_key(|(sent, _)| std::cmp::Reverse(sent.len()));
        self.signed.push(pair);
    }

    /// What [`Self::note_signed`] recorded, and what each is replaced with.
    pub(crate) fn signed(&self) -> &[(Zeroizing<Vec<u8>>, Vec<u8>)] {
        &self.signed
    }

    /// Preserve successful responses for this signer.
    pub(crate) fn keep_success_body(&mut self) {
        self.keep_success_body = true;
    }

    /// Whether the response body is scrubbed of [`Self::signed`].
    pub(crate) fn scrubs_body(&self, status: http::StatusCode) -> bool {
        !self.signed.is_empty() && (!self.keep_success_body || !status.is_success())
    }

    fn note(&mut self, secret: &EgressSecret, sent: &[u8], placeholder: &[u8]) {
        if !self.used.contains(&secret.placeholder) {
            self.used.push(Arc::clone(&secret.placeholder));
        }
        if !sent.is_empty() && !self.sent.iter().any(|(s, _)| **s == *sent) {
            self.sent
                .push((Zeroizing::new(sent.to_vec()), placeholder.to_vec()));
        }
    }

    /// Swap every secret in `headers` back for its placeholder.
    ///
    /// A value that still holds a secret in some other spelling after the
    /// swap (including a differently encoded Basic credential), or that no
    /// longer parses as a header, is dropped. Other encodings, such as JSON
    /// escaping or arbitrary base64, and response bodies are outside this check.
    pub(crate) fn revert(&self, headers: &mut HeaderMap) {
        if self.sent.is_empty() {
            return;
        }
        let mut dropped = Vec::new();
        let contains_secret =
            |bytes: &[u8]| self.sent.iter().any(|(sent, _)| contains(bytes, sent));
        let exposes_secret = |bytes: &[u8]| {
            let mut candidates = 0;
            any_spelling(bytes, |spelling| {
                contains_secret(spelling)
                    || contains_basic_credential(spelling, &mut candidates, contains_secret)
            })
        };
        // `http` lowercases field names, so a secret reflected into one has
        // lost its case. Each secret is lowercased once, so the scan stays a
        // linear `memmem`. A secret is at least `MIN_SECRET_LEN` bytes, so
        // it cannot match inside ordinary names such as `content-type`.
        let sent_lowercase: Vec<Zeroizing<Vec<u8>>> = if headers.is_empty() {
            Vec::new()
        } else {
            self.sent
                .iter()
                .map(|(sent, _)| Zeroizing::new(sent.to_ascii_lowercase()))
                .collect()
        };
        let name_exposes_secret = |bytes: &[u8]| {
            let mut candidates = 0;
            any_spelling(bytes, |spelling| {
                let lowercase = Zeroizing::new(spelling.to_ascii_lowercase());
                sent_lowercase.iter().any(|sent| contains(&lowercase, sent))
                    || contains_basic_credential(spelling, &mut candidates, contains_secret)
            })
        };
        for (name, value) in headers.iter_mut() {
            if name_exposes_secret(name.as_str().as_bytes()) {
                dropped.push(name.clone());
                continue;
            }
            let mut text = Zeroizing::new(value.as_bytes().to_vec());
            let mut changed = false;
            for (sent, placeholder) in &self.sent {
                if contains(&text, sent) {
                    text = Zeroizing::new(replace(&text, sent, placeholder));
                    changed = true;
                }
            }
            if exposes_secret(&text) {
                dropped.push(name.clone());
            } else if changed {
                match HeaderValue::from_bytes(&text) {
                    Ok(mut reverted) => {
                        reverted.set_sensitive(value.is_sensitive());
                        *value = reverted;
                    }
                    Err(_) => dropped.push(name.clone()),
                }
            }
        }
        for name in dropped {
            headers.remove(name);
        }
    }
}

/// Swap every placeholder in `request` for its secret.
pub(crate) fn substitute<B>(
    request: &mut hyper::Request<B>,
    secrets: &[EgressSecret],
) -> Result<Substituted, Refused> {
    let in_uri = placeholder_in_uri(request.uri());
    let mut done = Substituted::default();
    if !in_uri && !placeholder_in_headers(request.headers()) {
        return Ok(done);
    }

    let uri = if in_uri {
        substitute_uri(request, secrets, &mut done)?
    } else {
        None
    };
    let rewrites = substitute_headers(request, secrets, &mut done)?;

    if let Some(uri) = uri {
        *request.uri_mut() = uri;
    }
    let mut rewrites = rewrites.into_iter().peekable();
    for (index, (_, value)) in request.headers_mut().iter_mut().enumerate() {
        if let Some((_, rewritten)) = rewrites.next_if(|(i, _)| *i == index) {
            *value = rewritten;
        }
    }
    if !done.used.is_empty() {
        request.extensions_mut().insert(CarriesSecret);
    }
    done.sent
        .sort_by_key(|(sent, _)| std::cmp::Reverse(sent.len()));
    Ok(done)
}

/// Whether `request` holds anything shaped like a placeholder in its URI or
/// headers, in any spelling the host decodes. Outbound, the router is asked
/// for secrets only when this holds.
///
/// Inbound, ingress refuses such a request. A placeholder is worthless outside
/// its workload, but a workload that copies caller input into its own outgoing
/// requests would turn one sent in from outside into an authenticated call.
/// That check is best-effort: a body, or an encoding the host does not decode,
/// still carries one in.
pub(crate) fn carries_placeholder<B>(request: &hyper::Request<B>) -> bool {
    placeholder_in_uri(request.uri()) || placeholder_in_headers(request.headers())
}

fn placeholder_in_uri(uri: &hyper::Uri) -> bool {
    [
        uri.authority().map_or("", |a| a.as_str()),
        uri.path_and_query().map_or("", |p| p.as_str()),
    ]
    .iter()
    .any(|part| encoded_placeholder(part.as_bytes()))
}

fn placeholder_in_headers(headers: &HeaderMap) -> bool {
    headers.iter().any(|(name, value)| {
        encoded_placeholder(name.as_str().as_bytes()) || placeholder_in_header(name, value)
    })
}

fn placeholder_in_header(name: &HeaderName, value: &HeaderValue) -> bool {
    encoded_placeholder(value.as_bytes())
        || basic_credentials(name, value).is_some_and(|b| encoded_placeholder(&b))
}

/// The URI with the query value substituted, or `None` if there was nothing
/// to substitute.
fn substitute_uri<B>(
    request: &hyper::Request<B>,
    secrets: &[EgressSecret],
    done: &mut Substituted,
) -> Result<Option<hyper::Uri>, Refused> {
    let uri = request.uri();
    let authority = uri.authority().map_or("", |a| a.as_str());
    for part in [authority, uri.path()] {
        refuse_any_placeholder(part.as_bytes(), secrets)?;
    }
    let Some(query) = uri.query() else {
        return Ok(None);
    };

    let mut changed = false;
    let mut pieces = Vec::new();
    for piece in query.split('&') {
        if !encoded_placeholder(piece.as_bytes()) {
            pieces.push(Zeroizing::new(piece.to_string()));
            continue;
        }
        let (raw_name, raw_value) = piece.split_once('=').unwrap_or((piece, ""));
        let Some((name, value)) = url::form_urlencoded::parse(piece.as_bytes()).next() else {
            refuse_any_placeholder(piece.as_bytes(), secrets)?;
            return Err(CredentialError::Unknown.into());
        };
        refuse_any_placeholder(name.as_bytes(), secrets)?;
        let placed = secrets.iter().find(|s| {
            *s.placeholder == *value && matches!(&s.form, SecretForm::Query(q) if **q == *name)
        });
        let Some(secret) = placed else {
            refuse_any_placeholder(value.as_bytes(), secrets)?;
            refuse_any_placeholder(piece.as_bytes(), secrets)?;
            return Err(CredentialError::Unknown.into());
        };

        // Refuse duplicate query parameters with the same name (across both
        // `&` and `;` delimiters) so a guest cannot splice guest-chosen text
        // alongside the secret via HTTP parameter pollution. Names compare as
        // a lenient server might read them; see [`lenient_param_name`]. Any
        // other name that decodes to non-ASCII is refused outright, since
        // servers fold Unicode names (case, NFKC, best-fit mappings) in too
        // many ways to model one by one.
        let strip_suffix = !has_bracket_suffix(&name);
        let lenient_name = lenient_param_name(&name, strip_suffix);
        let mut param_occurrences = 0;
        for candidate in query.split(['&', ';']) {
            let Some((candidate_name, _)) =
                url::form_urlencoded::parse(candidate.as_bytes()).next()
            else {
                continue;
            };
            if !candidate_name.is_ascii() && candidate_name != name {
                return Err(secret.refuse(CredentialError::Misplaced));
            }
            if same_lenient_param(
                &lenient_param_name(&candidate_name, strip_suffix),
                &lenient_name,
            ) {
                param_occurrences += 1;
            }
        }
        if param_occurrences > 1 {
            return Err(secret.refuse(CredentialError::Misplaced));
        }

        secret.check(request).map_err(|e| secret.refuse(e))?;
        let value = secret.value()?;
        let value = std::str::from_utf8(&value)
            .map_err(|_| secret.refuse(CredentialError::InvalidValue))?;
        let encoded = Zeroizing::new(
            url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>(),
        );
        done.note_value(secret, value.as_bytes());
        done.note(secret, encoded.as_bytes(), raw_value.as_bytes());
        pieces.push(Zeroizing::new(format!("{raw_name}={}", encoded.as_str())));
        changed = true;
    }

    if !changed {
        return Ok(None);
    }
    let path_and_query = Zeroizing::new(format!("{}?{}", uri.path(), join(&pieces).as_str()));
    let mut builder = hyper::Uri::builder().path_and_query(path_and_query.as_str());
    if let Some(scheme) = uri.scheme() {
        builder = builder.scheme(scheme.clone());
    }
    if let Some(authority) = uri.authority() {
        builder = builder.authority(authority.clone());
    }
    builder
        .build()
        .map(Some)
        .map_err(|_| CredentialError::InvalidValue.into())
}

/// How a header holds a placeholder when it holds one in a substitutable
/// place.
enum Placed {
    Bearer,
    Basic { user: Zeroizing<Vec<u8>> },
    Whole,
}

/// The secret whose placeholder is the whole credential in this header, and
/// how. `None` if no secret's form puts its placeholder here.
fn placed_in<'s>(
    name: &HeaderName,
    value: &HeaderValue,
    secrets: &'s [EgressSecret],
) -> Option<(&'s EgressSecret, Placed)> {
    let bytes = value.as_bytes();
    let find = |token: &[u8], form: &dyn Fn(&SecretForm) -> bool| {
        secrets
            .iter()
            .find(|s| s.placeholder.as_bytes() == token && form(&s.form))
    };
    if let Some(secret) = find(
        bytes,
        &|form| matches!(form, SecretForm::Header(h) if h == name),
    ) {
        return Some((secret, Placed::Whole));
    }
    if name != header::AUTHORIZATION {
        return None;
    }
    if let Some(token) = bearer_token(bytes) {
        return find(token, &|form| *form == SecretForm::Bearer).map(|s| (s, Placed::Bearer));
    }
    let decoded = basic_credentials(name, value)?;
    let colon = decoded.iter().position(|b| *b == b':')?;
    let (user, password) = decoded.split_at(colon);
    let password = password.get(1..).unwrap_or_default();
    let secret = find(password, &|form| *form == SecretForm::BasicPassword)?;
    Some((
        secret,
        Placed::Basic {
            user: Zeroizing::new(user.to_vec()),
        },
    ))
}

fn substitute_headers<B>(
    request: &hyper::Request<B>,
    secrets: &[EgressSecret],
    done: &mut Substituted,
) -> Result<Vec<(usize, HeaderValue)>, Refused> {
    let mut rewrites = Vec::new();
    for (index, (name, value)) in request.headers().iter().enumerate() {
        refuse_any_placeholder(name.as_str().as_bytes(), secrets)?;
        if !placeholder_in_header(name, value) {
            continue;
        }
        let Some((secret, placed)) = placed_in(name, value, secrets) else {
            refuse_any_placeholder(value.as_bytes(), secrets)?;
            if let Some(decoded) = &basic_credentials(name, value) {
                refuse_any_placeholder(decoded, secrets)?;
            }
            return Err(CredentialError::Unknown.into());
        };
        // Refuse duplicate occurrences of any header carrying a secret so
        // proxies or servers cannot join guest-chosen values with the secret.
        if request.headers().get_all(name).iter().count() > 1 {
            return Err(secret.refuse(CredentialError::Misplaced));
        }
        if let Placed::Basic { user } = &placed {
            refuse_any_placeholder(user, secrets)?;
        }
        secret.check(request).map_err(|e| secret.refuse(e))?;
        let current = secret.value()?;
        done.note_value(secret, &current);
        let bytes = match &placed {
            Placed::Whole => {
                if current.trim_ascii() != current.as_slice() {
                    return Err(secret.refuse(CredentialError::InvalidValue));
                }
                current
            }
            Placed::Bearer => {
                if !valid_bearer_token(&current) {
                    return Err(secret.refuse(CredentialError::InvalidValue));
                }
                let mut out = Zeroizing::new(b"Bearer ".to_vec());
                out.extend_from_slice(&current);
                out
            }
            Placed::Basic { user } => {
                let mut credential = Zeroizing::new(user.to_vec());
                credential.push(b':');
                credential.extend_from_slice(&current);
                let encoded = Zeroizing::new(STANDARD.encode(&*credential));
                let mut original = user.to_vec();
                original.push(b':');
                original.extend_from_slice(secret.placeholder.as_bytes());
                done.note(
                    secret,
                    encoded.as_bytes(),
                    STANDARD.encode(original).as_bytes(),
                );
                Zeroizing::new(format!("Basic {}", encoded.as_str()).into_bytes())
            }
        };
        let mut value = HeaderValue::from_bytes(&bytes)
            .map_err(|_| secret.refuse(CredentialError::InvalidValue))?;
        value.set_sensitive(true);
        rewrites.push((index, value));
    }
    Ok(rewrites)
}

/// The token of a `Bearer` credential.
fn bearer_token(value: &[u8]) -> Option<&[u8]> {
    let (scheme, token) = value.split_at_checked(7)?;
    if !scheme.eq_ignore_ascii_case(b"bearer ") {
        return None;
    }
    let start = token.iter().position(|&b| b != b' ')?;
    token.get(start..)
}

/// RFC 6750 b64token permits padding only after the token characters.
fn valid_bearer_token(value: &[u8]) -> bool {
    let end = value.iter().position(|&b| b == b'=').unwrap_or(value.len());
    let (token, padding) = value.split_at(end);
    !token.is_empty()
        && token.iter().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
        && padding.iter().all(|&b| b == b'=')
}

/// Refuse if `text` holds any placeholder in any spelling: misplaced if the
/// caller holds it, unknown if not.
fn refuse_any_placeholder(text: &[u8], secrets: &[EgressSecret]) -> Result<(), Refused> {
    try_each_spelling(text, |text| {
        if let Some(secret) = secrets.iter().find(|s| s.found_in(text)) {
            return Err(secret.refuse(CredentialError::Misplaced));
        }
        if has_placeholder(text) {
            return Err(CredentialError::Unknown.into());
        }
        Ok(())
    })
}

/// Neither a plus nor a space can occur in a placeholder. Only percent
/// escapes can reveal a marker that was missing in the previous spelling.
pub(crate) fn encoded_placeholder(text: &[u8]) -> bool {
    let mut current = text;
    let mut decoded;
    for _ in 0..DECODE_ROUNDS {
        if has_placeholder(current) {
            return true;
        }
        let std::borrow::Cow::Owned(next) = percent_decode(current, false) else {
            return false;
        };
        let next = Zeroizing::new(next);
        if current == next.as_slice() {
            return false;
        }
        decoded = next;
        current = &decoded;
    }
    has_placeholder(current)
}

/// Whether `text` holds the marker followed by enough random characters to be
/// a placeholder.
pub(crate) fn has_placeholder(text: &[u8]) -> bool {
    if !text.contains(&b'_') {
        return false;
    }
    let marker = PLACEHOLDER_MARKER.as_bytes();
    let mut rest = text;
    while let Some(at) = rest.windows(marker.len()).position(|w| w == marker) {
        rest = rest.get(at + marker.len()..).unwrap_or_default();
        if rest
            .get(..MIN_RANDOM)
            .is_some_and(|random| random.iter().all(u8::is_ascii_alphanumeric))
        {
            return true;
        }
    }
    false
}

fn join(pieces: &[Zeroizing<String>]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::new());
    for (i, piece) in pieces.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(piece);
    }
    out
}

/// Decodes `Basic` payloads with or without padding, and with stray low bits,
/// so a placeholder cannot hide in a non-canonical encoding.
const LENIENT_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// How many times a value is percent-decoded when looking for a placeholder or
/// a secret, so one escaped two or three times over is still found.
const DECODE_ROUNDS: usize = 3;

/// Run `f` on `text` and on each reading a server might decode it to:
/// percent-decoded up to [`DECODE_ROUNDS`] times, with `+` read as a space and
/// as itself. Stops at the first error. Never used to rewrite a request.
fn try_each_spelling<E>(text: &[u8], mut f: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
    f(text)?;
    if !text.iter().any(|b| *b == b'%' || *b == b'+') {
        return Ok(());
    }
    let mut seen = vec![Zeroizing::new(text.to_vec())];
    let mut round = 0..seen.len();
    for _ in 0..DECODE_ROUNDS {
        let end = seen.len();
        for i in round {
            for plus_as_space in [true, false] {
                let Some(current) = seen.get(i) else {
                    continue;
                };
                let decoded = Zeroizing::new(percent_decode(current, plus_as_space).into_owned());
                if seen.iter().any(|s| **s == *decoded) {
                    continue;
                }
                f(&decoded)?;
                seen.push(decoded);
            }
        }
        round = end..seen.len();
    }
    Ok(())
}

fn any_spelling(text: &[u8], mut found: impl FnMut(&[u8]) -> bool) -> bool {
    try_each_spelling(text, |t| if found(t) { Err(()) } else { Ok(()) }).is_err()
}

/// `text` with `%XX` escapes decoded, and `+` read as a space if
/// `plus_as_space`.
fn percent_decode(text: &[u8], plus_as_space: bool) -> std::borrow::Cow<'_, [u8]> {
    if !(text.contains(&b'%') || plus_as_space && text.contains(&b'+')) {
        return std::borrow::Cow::Borrowed(text);
    }
    let hex = |b: u8| {
        char::from(b)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while let Some(&b) = text.get(i) {
        let escaped = (b == b'%')
            .then(|| Some(hex(*text.get(i + 1)?)? << 4 | hex(*text.get(i + 2)?)?))
            .flatten();
        match (b, escaped) {
            (_, Some(decoded)) => {
                out.push(decoded);
                i += 3;
            }
            (b'+', None) if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            (b, None) => {
                out.push(b);
                i += 1;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// The scheme-stripped, decoded payload of a `Basic` credential.
fn basic_credentials(name: &HeaderName, value: &HeaderValue) -> Option<Zeroizing<Vec<u8>>> {
    if name != header::AUTHORIZATION && name != header::PROXY_AUTHORIZATION {
        return None;
    }
    decode_basic(value.as_bytes())
}

fn decode_basic(value: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let value = value.trim_ascii();
    let [scheme @ .., separator] = value.get(..6)? else {
        return None;
    };
    if !scheme.eq_ignore_ascii_case(b"basic") || !separator.is_ascii_whitespace() {
        return None;
    }
    decode_basic_payload(value.get(6..)?.trim_ascii())
}

fn decode_basic_payload(encoded: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    LENIENT_BASE64.decode(encoded).ok().map(Zeroizing::new)
}

/// Maximum Basic candidates across all decoded spellings of one metadata value.
const MAX_BASIC_CANDIDATES: usize = 8;
/// Maximum encoded bytes in a response Basic credential, including its user part.
const MAX_BASIC_PAYLOAD: usize = 4 * 1024;

/// Response metadata can put a Basic credential inside a larger header value.
fn contains_basic_credential(
    value: &[u8],
    candidates: &mut usize,
    contains_secret: impl Fn(&[u8]) -> bool,
) -> bool {
    let mut run_end = 0;
    for (offset, prefix) in value.windows(6).enumerate() {
        let [scheme @ .., separator] = prefix else {
            continue;
        };
        // Accept `+` as a separator too so form-encoded `Basic+<base64>`
        // still decodes when `<base64>` itself contains `+`.
        if !scheme.eq_ignore_ascii_case(b"basic")
            || (!separator.is_ascii_whitespace() && *separator != b'+')
        {
            continue;
        }
        // Skipping candidates or truncating payloads could hide a secret past
        // the cap, for example after a long user part in `user:secret`.
        // Reporting exposure instead drops the entire header safely.
        if *candidates == MAX_BASIC_CANDIDATES {
            return true;
        }
        *candidates += 1;

        let Some(payload) = value.get(offset + prefix.len()..) else {
            return true;
        };
        let payload = payload.trim_ascii_start();
        let start = value.len() - payload.len();
        // Candidate starts advance monotonically. Cache each maximal base64
        // run's end so overlapping `basic+` candidates never rescan its suffix.
        // Whitespace skipped above cannot contain another candidate. Reading
        // one byte past the payload cap is enough to fail closed on long runs.
        if start >= run_end {
            run_end = start
                + payload
                    .iter()
                    .take(MAX_BASIC_PAYLOAD + 1)
                    .take_while(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
                    })
                    .count();
        }
        if run_end - start > MAX_BASIC_PAYLOAD {
            return true;
        }
        let Some(encoded) = value.get(start..run_end) else {
            return true;
        };
        if decode_basic_payload(encoded).is_some_and(|decoded| contains_secret(&decoded)) {
            return true;
        }
    }
    false
}

/// Whether a lenient server may file `candidate` under the same parameter as
/// `secret`, both already passed through [`lenient_param_name`].
///
/// When the secret's name keeps its `[...]` suffix, PHP also reads a longer
/// name into it: text after the last `]` is ignored (`filter[api_key]x`), and
/// a deeper index (`filter[api_key][]`) replaces the secret with an array. An
/// empty `[]` in the secret's name appends, so any other index at that level
/// (`key[0]` next to `key[]`) lands in the same array.
fn same_lenient_param(candidate: &str, secret: &str) -> bool {
    if candidate == secret {
        return true;
    }
    if secret.ends_with(']') && candidate.starts_with(secret) {
        return true;
    }
    match secret.find("[]") {
        Some(at) => candidate
            .get(..=at)
            .is_some_and(|prefix| secret.get(..=at) == Some(prefix)),
        None => false,
    }
}

/// Whether `name` has a closed `[...]` suffix after a non-empty base, as in
/// `filter[api_key]`.
fn has_bracket_suffix(name: &str) -> bool {
    matches!(split_bracket(trim_param_name(name)), Some((_, rest)) if rest.contains(']'))
}

fn trim_param_name(name: &str) -> &str {
    name.trim_matches(|c: char| c.is_whitespace() || c.is_control())
}

/// Split `name` at its first `[`, when that is not the first character.
/// The second part keeps the text after the `[`.
fn split_bracket(name: &str) -> Option<(&str, &str)> {
    let (base, rest) = name.split_once('[')?;
    (!base.is_empty()).then_some((base, rest))
}

/// The name a lenient server may file a query parameter under.
///
/// Servers disagree about which names are the same. Java-style lookups fold
/// case, PHP turns `.` and space into `_`, reads `key[]` as `key`, an
/// unclosed `key[x` as `key_x` and a name with a NUL in it only up to the
/// NUL, and some frameworks trim whitespace. After an unclosed `[`, every
/// later `[` folds to `_` as well, so `x[api[key` matches `x_api_key`. Folding
/// all of these together may refuse a request a strict server would accept,
/// which is the safe way to be wrong. Only ASCII case is folded: the caller
/// refuses non-ASCII names next to a secret.
///
/// With `strip_suffix`, a closed `[...]` suffix is cut off. The caller turns
/// it off when the secret's own name has such a suffix, so that
/// `filter[api_key]` and `filter[page]` stay distinct and both names are
/// compared in full.
pub(super) fn lenient_param_name(name: &str, strip_suffix: bool) -> String {
    let fold = |c: char| match c {
        '.' | ' ' => '_',
        c => c.to_ascii_lowercase(),
    };
    // PHP reads a name only up to its first NUL.
    let name = name.split('\0').next().unwrap_or_default();
    let name = trim_param_name(name);
    match split_bracket(name) {
        // PHP turns an unclosed first `[` into `_`. Folding any later `[`
        // too merges more names than PHP does, which only refuses more.
        Some((base, rest)) if !rest.contains(']') => base
            .chars()
            .chain(std::iter::once('_'))
            .chain(rest.chars().map(|c| if c == '[' { '_' } else { c }))
            .map(fold)
            .collect(),
        Some((base, _)) if strip_suffix => base.trim_end().chars().map(fold).collect(),
        _ => name.chars().map(fold).collect(),
    }
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && memchr::memmem::find(haystack, needle).is_some()
}

fn replace(haystack: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len() + with.len());
    let mut rest = haystack;
    while let Some(at) = rest.windows(needle.len()).position(|w| w == needle) {
        let Some((before, after)) = rest.split_at_checked(at) else {
            break;
        };
        out.extend_from_slice(before);
        out.extend_from_slice(with);
        rest = after.get(needle.len()..).unwrap_or_default();
    }
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod basic_scan_tests {
    use std::cell::Cell;

    use super::{MAX_BASIC_CANDIDATES, MAX_BASIC_PAYLOAD, contains_basic_credential};

    #[test]
    fn basic_decoding_obeys_candidate_and_payload_budgets() {
        let calls = Cell::new(0);
        let contains_secret = |_: &[u8]| {
            calls.set(calls.get() + 1);
            false
        };
        let mut candidates = 0;
        let allowed = "Basic YTpi;".repeat(MAX_BASIC_CANDIDATES);
        assert!(!contains_basic_credential(
            allowed.as_bytes(),
            &mut candidates,
            contains_secret,
        ));
        assert_eq!(calls.get(), MAX_BASIC_CANDIDATES);
        // The budget is shared with subsequent decoded spellings.
        assert!(contains_basic_credential(
            b"Basic YTpi",
            &mut candidates,
            contains_secret,
        ));
        assert_eq!(calls.get(), MAX_BASIC_CANDIDATES);

        let mut candidates = 0;
        let allowed = format!("Basic {}", "A".repeat(MAX_BASIC_PAYLOAD));
        assert!(!contains_basic_credential(
            allowed.as_bytes(),
            &mut candidates,
            contains_secret,
        ));
        let before = calls.get();
        let oversized = format!("{allowed}AAAA");
        assert!(contains_basic_credential(
            oversized.as_bytes(),
            &mut candidates,
            contains_secret,
        ));
        assert_eq!(calls.get(), before);
    }
}
