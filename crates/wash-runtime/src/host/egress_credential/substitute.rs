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
}

impl std::fmt::Debug for Substituted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Substituted")
            .field("used", &self.used)
            .finish_non_exhaustive()
    }
}

impl Substituted {
    fn note_value(&mut self, secret: &EgressSecret, value: &[u8]) {
        self.note(secret, value, secret.placeholder.as_bytes());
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
            any_spelling(bytes, |spelling| {
                contains_secret(spelling) || contains_basic_credential(spelling, contains_secret)
            })
        };
        // `http` lowercases field names, so a secret reflected into one has
        // lost its case.
        let name_exposes_secret = |bytes: &[u8]| {
            any_spelling(bytes, |spelling| {
                self.sent
                    .iter()
                    .any(|(sent, _)| contains_ignoring_case(spelling, sent))
                    || contains_basic_credential(spelling, contains_secret)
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
                    Ok(reverted) => *value = reverted,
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
    .any(|part| any_spelling(part.as_bytes(), has_placeholder))
}

fn placeholder_in_headers(headers: &HeaderMap) -> bool {
    headers.iter().any(|(name, value)| {
        any_spelling(name.as_str().as_bytes(), has_placeholder)
            || placeholder_in_header(name, value)
    })
}

fn placeholder_in_header(name: &HeaderName, value: &HeaderValue) -> bool {
    any_spelling(value.as_bytes(), has_placeholder)
        || basic_credentials(name, value).is_some_and(|b| any_spelling(&b, has_placeholder))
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
        if !any_spelling(piece.as_bytes(), has_placeholder) {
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
        // alongside the secret via HTTP parameter pollution. Names compare
        // ignoring ASCII case: some servers read `KEY` as `key`.
        let param_occurrences = query
            .split(['&', ';'])
            .filter(|candidate| {
                url::form_urlencoded::parse(candidate.as_bytes())
                    .next()
                    .is_some_and(|(candidate_name, _)| candidate_name.eq_ignore_ascii_case(&name))
            })
            .count();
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

/// Whether `text` holds the marker followed by enough random characters to be
/// a placeholder.
fn has_placeholder(text: &[u8]) -> bool {
    let marker = PLACEHOLDER_MARKER.as_bytes();
    let mut rest = text;
    while let Some(at) = rest.windows(marker.len()).position(|w| w == marker) {
        rest = rest.get(at + marker.len()..).unwrap_or_default();
        let random = rest
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        if random >= MIN_RANDOM {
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
    if !text
        .iter()
        .any(|b| *b == b'%' || (plus_as_space && *b == b'+'))
    {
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

/// Response metadata can put a Basic credential inside a larger header value.
///
/// Every `basic` followed by whitespace or `+` starts a candidate payload that
/// runs to the end of its base64 run. `basic` and `+` are base64 themselves,
/// so `basic+basic+…` starts a candidate every few bytes inside one run;
/// decoding each to the run's end would take time quadratic in the value,
/// and response metadata comes from upstream. Within one run, a payload
/// starting at the same offset mod 4 as one already checked decodes to a
/// suffix of that one's bytes, or fails the same way, and a payload with `=`
/// before its trailing padding never decodes. So each run is decoded at most
/// once per alignment.
fn contains_basic_credential(value: &[u8], contains_secret: impl Fn(&[u8]) -> bool) -> bool {
    let is_base64 = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=');
    let mut run = 0..0;
    // The last `=` in `run` that some other base64 byte follows.
    let mut misplaced_padding = None;
    let mut checked = [false; 4];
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
        let Some(rest) = value.get(offset + prefix.len()..) else {
            continue;
        };
        let start = value.len() - rest.trim_ascii_start().len();
        // Candidates only move forward, so one that starts inside the last
        // run ends where it does.
        if !run.contains(&start) {
            let len = rest
                .trim_ascii_start()
                .iter()
                .position(|byte| !is_base64(byte))
                .unwrap_or(value.len() - start);
            run = start..start + len;
            let payload = value.get(run.clone()).unwrap_or_default();
            let unpadded = payload.len() - payload.iter().rev().take_while(|b| **b == b'=').count();
            misplaced_padding = payload
                .get(..unpadded)
                .and_then(|data| data.iter().rposition(|b| *b == b'='))
                .map(|at| start + at);
            checked = [false; 4];
        }
        if misplaced_padding.is_some_and(|at| start <= at) {
            continue;
        }
        let Some(seen) = checked.get_mut(start % 4) else {
            continue;
        };
        if std::mem::replace(seen, true) {
            continue;
        }
        if value
            .get(start..run.end)
            .and_then(decode_basic_payload)
            .is_some_and(|decoded| contains_secret(&decoded))
        {
            return true;
        }
    }
    false
}

/// [`contains`], ignoring ASCII case: header names reach the host lowercased.
fn contains_ignoring_case(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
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
mod tests {
    use super::*;

    const SECRET: &[u8] = b"s3cr3t-value";

    /// The scan as it was before it was made linear: decode from every
    /// candidate to the end of its run.
    fn decode_every_candidate(value: &[u8]) -> bool {
        value.windows(6).enumerate().any(|(offset, prefix)| {
            let [scheme @ .., separator] = prefix else {
                return false;
            };
            if !scheme.eq_ignore_ascii_case(b"basic")
                || (!separator.is_ascii_whitespace() && *separator != b'+')
            {
                return false;
            }
            let payload = value[offset + prefix.len()..].trim_ascii_start();
            let end = payload
                .iter()
                .position(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'+' | b'/' | b'='))
                .unwrap_or(payload.len());
            decode_basic_payload(&payload[..end]).is_some_and(|d| contains(&d, SECRET))
        })
    }

    #[test]
    fn basic_scan_matches_decoding_every_candidate() {
        let tokens: Vec<Vec<u8>> = [
            "basic", "Basic", "BASIC", " ", "  ", "\t", "+", "=", "==", "A", "AB", "/", ",", "x",
        ]
        .iter()
        .map(|t| t.as_bytes().to_vec())
        .chain(
            ["u:", "user:", "a-longer-user:", ":", "xy"]
                .iter()
                .map(|user| {
                    STANDARD
                        .encode([user.as_bytes(), SECRET].concat())
                        .into_bytes()
                }),
        )
        .collect();
        // xorshift, so failures reproduce.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).unwrap()
        };
        let (mut found, mut missed) = (0, 0);
        for _ in 0..50_000 {
            let value: Vec<u8> = (0..1 + next(16))
                .flat_map(|_| tokens[next(tokens.len())].clone())
                .collect();
            let expected = decode_every_candidate(&value);
            assert_eq!(
                contains_basic_credential(&value, |d| contains(d, SECRET)),
                expected,
                "{}",
                String::from_utf8_lossy(&value)
            );
            if expected { found += 1 } else { missed += 1 }
        }
        assert!(
            found > 1_000 && missed > 1_000,
            "{found} found, {missed} missed"
        );
    }

    #[test]
    fn basic_scan_is_linear_in_the_value() {
        for unit in ["basic+", "Basic+=", "basic+A"] {
            let value = unit.repeat(64 * 1024 / unit.len());
            let started = std::time::Instant::now();
            assert!(!contains_basic_credential(value.as_bytes(), |d| contains(
                d, SECRET
            )));
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "{unit}: {:?}",
                started.elapsed()
            );
        }
    }
}
