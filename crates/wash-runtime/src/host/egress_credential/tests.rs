use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use hyper::header::{HeaderMap, HeaderValue};

use super::*;

pub(crate) const PLACEHOLDER: &str = "wash_ph_7Qm2xYk9Lr4Tz8Vb1Nc6Hd3F";
const OTHER: &str = "wash_ph_Zx81Qa4Ws7Ed2Rf5Tg9Yh3Uj";

pub(crate) struct Fixed(pub Option<&'static [u8]>);

impl EgressCredentialSource for Fixed {
    fn current(&self) -> Result<SecretBytes, CredentialError> {
        self.0
            .map(SecretBytes::new)
            .ok_or(CredentialError::Unavailable)
    }
}

pub(crate) fn secret_in(form: SecretForm, value: Option<&'static [u8]>) -> EgressSecret {
    EgressSecret::new(PLACEHOLDER, Arc::new(Fixed(value)), form)
        .unwrap()
        .for_destinations(["api.example.com".parse().unwrap()])
        .unwrap()
}

/// A bearer secret for `api.example.com:443`.
pub(crate) fn api_secret(value: Option<&'static [u8]>) -> EgressSecret {
    secret_in(SecretForm::Bearer, value)
}

fn request(uri: &str, headers: &[(&'static str, String)]) -> hyper::Request<()> {
    request_with(Method::GET, uri, headers)
}

fn request_with(
    method: Method,
    uri: &str,
    headers: &[(&'static str, String)],
) -> hyper::Request<()> {
    let mut builder = hyper::Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    builder.body(()).unwrap()
}

fn bearer() -> (&'static str, String) {
    ("authorization", format!("Bearer {PLACEHOLDER}"))
}

fn run(req: &mut hyper::Request<()>, secrets: &[EgressSecret]) -> Result<usize, CredentialError> {
    substitute(req, secrets)
        .map(|u| u.used.len())
        .map_err(|r| r.error)
}

#[test]
fn the_placeholder_becomes_the_secret_in_place() {
    let mut req = request(
        "https://api.example.com/v1",
        &[bearer(), ("x-trace", "keep".into())],
    );

    let done = substitute(&mut req, &[api_secret(Some(b"host-secret-0123456789"))]).unwrap();

    assert_eq!(done.used, [Arc::<str>::from(PLACEHOLDER)]);
    let value = &req.headers()[header::AUTHORIZATION];
    assert_eq!(value, "Bearer host-secret-0123456789");
    assert!(value.is_sensitive());
    assert_eq!(req.headers()["x-trace"], "keep");
    assert!(req.extensions().get::<CarriesSecret>().is_some());
}

#[test]
fn each_form_substitutes_only_its_whole_credential() {
    let basic = |user: &str, password: &str| {
        (
            "authorization",
            format!("Basic {}", STANDARD.encode(format!("{user}:{password}"))),
        )
    };
    let key = HeaderName::from_static("x-api-key");
    type Case = (
        &'static str,
        SecretForm,
        String,
        Vec<(&'static str, String)>,
        Result<usize, CredentialError>,
    );
    let cases: Vec<Case> = vec![
        (
            "bearer",
            SecretForm::Bearer,
            "/".into(),
            vec![bearer()],
            Ok(1),
        ),
        (
            "bearer, scheme in any case",
            SecretForm::Bearer,
            "/".into(),
            vec![("authorization", format!("bEaReR {PLACEHOLDER}"))],
            Ok(1),
        ),
        (
            "bearer inside other text",
            SecretForm::Bearer,
            "/".into(),
            vec![("authorization", format!("Bearer x{PLACEHOLDER}"))],
            Err(CredentialError::Misplaced),
        ),
        (
            "bearer secret sent as basic",
            SecretForm::Bearer,
            "/".into(),
            vec![basic("svc", PLACEHOLDER)],
            Err(CredentialError::Misplaced),
        ),
        (
            "basic password",
            SecretForm::BasicPassword,
            "/".into(),
            vec![basic("svc", PLACEHOLDER)],
            Ok(1),
        ),
        (
            "basic, placeholder as user",
            SecretForm::BasicPassword,
            "/".into(),
            vec![basic(PLACEHOLDER, "x")],
            Err(CredentialError::Misplaced),
        ),
        (
            "basic, part of the password",
            SecretForm::BasicPassword,
            "/".into(),
            vec![basic("svc", &format!("{PLACEHOLDER}x"))],
            Err(CredentialError::Misplaced),
        ),
        (
            "basic secret sent as bearer",
            SecretForm::BasicPassword,
            "/".into(),
            vec![bearer()],
            Err(CredentialError::Misplaced),
        ),
        (
            "header",
            SecretForm::Header(key.clone()),
            "/".into(),
            vec![("x-api-key", PLACEHOLDER.into())],
            Ok(1),
        ),
        (
            "header, another header",
            SecretForm::Header(key.clone()),
            "/".into(),
            vec![("x-echo", PLACEHOLDER.into())],
            Err(CredentialError::Misplaced),
        ),
        (
            "header, part of the value",
            SecretForm::Header(key.clone()),
            "/".into(),
            vec![("x-api-key", format!("key={PLACEHOLDER}"))],
            Err(CredentialError::Misplaced),
        ),
        (
            "header secret sent as bearer",
            SecretForm::Header(key.clone()),
            "/".into(),
            vec![bearer()],
            Err(CredentialError::Misplaced),
        ),
        (
            "query",
            SecretForm::Query("key".into()),
            format!("/?key={PLACEHOLDER}"),
            vec![],
            Ok(1),
        ),
        (
            "query, another parameter",
            SecretForm::Query("key".into()),
            format!("/?token={PLACEHOLDER}"),
            vec![],
            Err(CredentialError::Misplaced),
        ),
        (
            "query secret sent in a header",
            SecretForm::Query("key".into()),
            "/".into(),
            vec![("x-api-key", PLACEHOLDER.into())],
            Err(CredentialError::Misplaced),
        ),
        (
            "path",
            SecretForm::Bearer,
            format!("/{PLACEHOLDER}"),
            vec![],
            Err(CredentialError::Misplaced),
        ),
    ];
    for (case, form, path, headers, expected) in cases {
        let mut req = request(&format!("https://api.example.com{path}"), &headers);
        assert_eq!(
            run(
                &mut req,
                &[secret_in(form, Some(b"s3cret-0123456789abcdef"))]
            ),
            expected,
            "{case}"
        );
    }
}

#[test]
fn basic_credentials_are_decoded_and_encoded_again() {
    let encoded = STANDARD.encode(format!("svc:{PLACEHOLDER}"));
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", format!("Basic {encoded}"))],
    );

    let secret = secret_in(SecretForm::BasicPassword, Some(b"pa55-0123456789abcdef"));
    assert_eq!(run(&mut req, &[secret]), Ok(1));

    let expected = format!("Basic {}", STANDARD.encode("svc:pa55-0123456789abcdef"));
    assert_eq!(req.headers()[header::AUTHORIZATION], expected.as_str());
}

#[test]
fn basic_auth_with_whitespace_variants_is_recognised_and_substituted() {
    let encoded = STANDARD.encode(format!("svc:{PLACEHOLDER}"));
    for header_value in [
        format!("Basic\t{encoded}"),
        format!(" Basic {encoded}"),
        format!("\tBasic\t{encoded}"),
    ] {
        let header = ("authorization", header_value);
        let mut req = request("https://api.example.com/", std::slice::from_ref(&header));
        assert!(carries_placeholder(&req), "{header:?}");
        let secret = secret_in(SecretForm::BasicPassword, Some(b"pa55-0123456789abcdef"));
        assert_eq!(run(&mut req, &[secret]), Ok(1), "{header:?}");
        let expected = format!("Basic {}", STANDARD.encode("svc:pa55-0123456789abcdef"));
        assert_eq!(req.headers()[header::AUTHORIZATION], expected.as_str());

        let mut wrong_form = request("https://api.example.com/", &[header]);
        assert_eq!(
            run(&mut wrong_form, &[api_secret(Some(b"s-0123456789abcdef"))]),
            Err(CredentialError::Misplaced)
        );
    }
}

#[test]
fn a_request_without_a_placeholder_is_untouched() {
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", "Bearer own".into())],
    );
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Ok(0)
    );
    assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer own");
    assert!(req.extensions().get::<CarriesSecret>().is_none());
}

#[test]
fn a_placeholder_out_of_place_refuses() {
    let cases = [
        (
            "other destination",
            "https://paste.example.net/".to_string(),
            vec![bearer()],
            CredentialError::Destination,
        ),
        (
            "other port",
            "https://api.example.com:8443/".to_string(),
            vec![bearer()],
            CredentialError::Destination,
        ),
        (
            "plaintext",
            "http://api.example.com/".to_string(),
            vec![bearer()],
            CredentialError::NotTls,
        ),
        (
            "Host apart from the authority",
            "https://api.example.com/".to_string(),
            vec![bearer(), ("host", "paste.example.net".into())],
            CredentialError::Destination,
        ),
        (
            "userinfo in destination",
            "https://user@api.example.com/".to_string(),
            vec![bearer()],
            CredentialError::Destination,
        ),
        (
            "user and password in destination",
            "https://user:pass@api.example.com/".to_string(),
            vec![bearer()],
            CredentialError::Destination,
        ),
        (
            "host name",
            format!("https://{}.example.net/", PLACEHOLDER.to_lowercase()),
            vec![],
            CredentialError::Unknown,
        ),
    ];
    for (case, uri, headers, expected) in cases {
        let mut req = request(&uri, &headers);
        assert_eq!(
            run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
            Err(expected),
            "{case}"
        );
    }

    let mut req = request(
        "https://api.example.com/",
        &[bearer(), ("host", "API.example.com".into())],
    );
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Ok(1),
        "a Host equal to the authority is allowed"
    );
}

#[test]
fn override_headers_refuse_a_request_carrying_a_secret() {
    for name in OVERRIDE_HEADERS {
        let mut req = request(
            "https://api.example.com/",
            &[bearer(), (name, "/admin".into())],
        );
        assert_eq!(
            run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
            Err(CredentialError::Overridden),
            "{name}"
        );
    }

    let secret = api_secret(Some(b"s-0123456789abcdef"))
        .refusing_headers([HeaderName::from_static("x-tenant")]);
    let mut req = request(
        "https://api.example.com/",
        &[bearer(), ("x-tenant", "b".into())],
    );
    assert_eq!(run(&mut req, &[secret]), Err(CredentialError::Overridden));

    let mut req = request(
        "https://api.example.com/",
        &[("x-http-method-override", "DELETE".into())],
    );
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Ok(0),
        "a request with no secret is not this check's business"
    );
}

#[test]
fn a_placeholder_the_caller_does_not_hold_refuses() {
    let other = ("authorization", format!("Bearer {OTHER}"));
    for secrets in [vec![], vec![api_secret(Some(b"s-0123456789abcdef"))]] {
        let mut req = request("https://api.example.com/", std::slice::from_ref(&other));
        assert_eq!(run(&mut req, &secrets), Err(CredentialError::Unknown));
    }

    let mut req = request(
        "https://api.example.com/",
        &[bearer(), ("x-note", OTHER.into())],
    );
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Err(CredentialError::Unknown)
    );

    let mut req = request(
        "https://api.example.com/",
        &[("x-note", "wash_ph_short".into())],
    );
    assert_eq!(
        run(&mut req, &[]),
        Ok(0),
        "the marker alone is not a placeholder"
    );
}

#[test]
fn a_query_value_is_substituted_whole() {
    let secret = secret_in(
        SecretForm::Query("key".into()),
        Some(b"k&y=1-0123456789abcdef"),
    );
    let mut req = request(
        &format!("https://api.example.com/maps?q=a%20b&key={PLACEHOLDER}"),
        &[],
    );

    assert_eq!(run(&mut req, std::slice::from_ref(&secret)), Ok(1));
    assert_eq!(
        req.uri().to_string(),
        "https://api.example.com/maps?q=a%20b&key=k%26y%3D1-0123456789abcdef"
    );

    let mut req = request(&format!("https://api.example.com/?key=x{PLACEHOLDER}"), &[]);
    assert_eq!(
        run(&mut req, &[secret]),
        Err(CredentialError::Misplaced),
        "only a whole value is substituted"
    );
}

#[test]
fn duplicate_secret_query_parameters_refuse() {
    let secret = secret_in(SecretForm::Query("key".into()), Some(b"s-0123456789abcdef"));
    for query in [
        format!("key={PLACEHOLDER}&key={PLACEHOLDER}"),
        format!("key=guest-prefix&key={PLACEHOLDER}"),
        format!("key={PLACEHOLDER}&key=guest-suffix"),
        format!("%6b%65%79=guest-prefix&key={PLACEHOLDER}"),
        format!("a=1;key=guest-prefix&key={PLACEHOLDER}"),
        format!("key={PLACEHOLDER}&KEY=guest-suffix"),
        format!("Key=guest-prefix&key={PLACEHOLDER}"),
        // KELVIN SIGN folds to `k` in Java-style case-insensitive lookups;
        // it is refused as a non-ASCII name.
        format!("key={PLACEHOLDER}&%E2%84%AAey=guest-suffix"),
        format!("key={PLACEHOLDER}&key%5B%5D=guest-suffix"),
        format!("key={PLACEHOLDER}&key%5B0%5D=guest-suffix"),
        format!("key={PLACEHOLDER}&key%20=guest-suffix"),
        format!("key={PLACEHOLDER}&+key=guest-suffix"),
    ] {
        let mut req = request(&format!("https://api.example.com/?{query}"), &[]);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            Err(CredentialError::Misplaced),
            "{query}"
        );
    }
}

#[test]
fn query_names_a_lenient_server_merges_refuse() {
    let secret = secret_in(
        SecretForm::Query("api_key".into()),
        Some(b"s-0123456789abcdef"),
    );
    for query in [
        // PHP reads `.` and space in a name as `_`.
        format!("api_key={PLACEHOLDER}&api.key=guest-suffix"),
        format!("api_key={PLACEHOLDER}&api+key=guest-suffix"),
        format!("api_key={PLACEHOLDER}&API_%E2%84%AAEY=guest-suffix"),
        // PHP reads an unclosed `[` as `_`.
        format!("api_key={PLACEHOLDER}&api[key=guest-suffix"),
        format!("api_key={PLACEHOLDER}&api%5Bkey=guest-suffix"),
        format!("api[key=guest-prefix&api_key={PLACEHOLDER}"),
        // PHP reads a name only up to its first NUL.
        format!("api_key={PLACEHOLDER}&api_key%00junk=guest-suffix"),
        format!("api_key%00junk=guest-prefix&api_key={PLACEHOLDER}"),
        // Java's per-character `equalsIgnoreCase` reads U+0130 as `i`.
        format!("api_key={PLACEHOLDER}&AP%C4%B0_KEY=guest-suffix"),
        // NFKC and Windows best-fit mapping read fullwidth letters as ASCII.
        format!("api_key={PLACEHOLDER}&api_%EF%BD%8B%EF%BD%85%EF%BD%99=guest-suffix"),
        format!("api_key={PLACEHOLDER}&%EF%BD%81%EF%BD%90%EF%BD%89_key=guest-suffix"),
        // Any other non-ASCII name next to a secret is refused.
        format!("api_key={PLACEHOLDER}&caf%C3%A9=1"),
        format!("api_key={PLACEHOLDER};%FF=1"),
    ] {
        let mut req = request(&format!("https://api.example.com/?{query}"), &[]);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            Err(CredentialError::Misplaced),
            "{query}"
        );
    }
    let mut req = request(
        &format!("https://api.example.com/?api_key={PLACEHOLDER}&api_keys=1&key=2"),
        &[],
    );
    assert_eq!(
        run(&mut req, std::slice::from_ref(&secret)),
        Ok(1),
        "names that no server merges with the secret's still pass"
    );
}

#[test]
fn a_second_unclosed_bracket_still_folds_to_the_secret() {
    let secret = secret_in(
        SecretForm::Query("x_api_key".into()),
        Some(b"s-0123456789abcdef"),
    );
    for query in [
        format!("x_api_key={PLACEHOLDER}&x[api[key=guest-suffix"),
        format!("x[api%5Bkey=guest-prefix&x_api_key={PLACEHOLDER}"),
    ] {
        let mut req = request(&format!("https://api.example.com/?{query}"), &[]);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            Err(CredentialError::Misplaced),
            "{query}"
        );
    }
}

#[test]
fn a_non_ascii_name_passes_without_a_secret() {
    let secret = secret_in(
        SecretForm::Query("api_key".into()),
        Some(b"s-0123456789abcdef"),
    );
    let mut req = request(
        "https://api.example.com/?caf%C3%A9=1&%EF%BD%8B%EF%BD%85%EF%BD%99=2",
        &[],
    );
    assert_eq!(run(&mut req, std::slice::from_ref(&secret)), Ok(0));
    assert_eq!(
        req.uri().to_string(),
        "https://api.example.com/?caf%C3%A9=1&%EF%BD%8B%EF%BD%85%EF%BD%99=2"
    );
}

#[test]
fn a_bracketed_secret_name_compares_in_full() {
    let secret = secret_in(
        SecretForm::Query("filter[api_key]".into()),
        Some(b"s-0123456789abcdef"),
    );
    let mut req = request(
        &format!("https://api.example.com/?filter[api_key]={PLACEHOLDER}&filter[page]=2"),
        &[],
    );
    assert_eq!(
        run(&mut req, std::slice::from_ref(&secret)),
        Ok(1),
        "siblings under the same prefix still pass"
    );
    for query in [
        format!("filter[api_key]={PLACEHOLDER}&FILTER[API_KEY]=guest-suffix"),
        format!("filter[api_key]={PLACEHOLDER}&filter[api.key]=guest-suffix"),
        format!("filter[api_key]={PLACEHOLDER}&filter%5Bapi_key%5D=guest-suffix"),
        format!("filter[api_key]={PLACEHOLDER}&+filter[api_key]=guest-suffix"),
        // PHP ignores text after the last `]` and nests deeper indices.
        format!("filter[api_key]={PLACEHOLDER}&filter[api_key]x=guest-suffix"),
        format!("filter[api_key]={PLACEHOLDER}&filter[api_key][]=guest-suffix"),
        format!("filter[api_key][0]=guest-prefix&filter[api_key]={PLACEHOLDER}"),
    ] {
        let mut req = request(&format!("https://api.example.com/?{query}"), &[]);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            Err(CredentialError::Misplaced),
            "{query}"
        );
    }
}

#[test]
fn an_appending_secret_name_refuses_sibling_indices() {
    let secret = secret_in(
        SecretForm::Query("key[]".into()),
        Some(b"s-0123456789abcdef"),
    );
    for query in [
        format!("key[0]=guest-prefix&key[]={PLACEHOLDER}"),
        format!("key[]={PLACEHOLDER}&KEY[x]=guest-suffix"),
        format!("key[]={PLACEHOLDER}&key[]=guest-suffix"),
    ] {
        let mut req = request(&format!("https://api.example.com/?{query}"), &[]);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            Err(CredentialError::Misplaced),
            "{query}"
        );
    }
}

#[test]
fn the_lenient_name_folds_what_lenient_servers_merge() {
    use super::substitute::lenient_param_name;
    assert_eq!(lenient_param_name(" Api.Key[] ", true), "api_key");
    assert_eq!(lenient_param_name("Api Key[0]", true), "api_key");
    assert_eq!(lenient_param_name("api [0]", true), "api");
    assert_eq!(lenient_param_name("api[key", true), "api_key");
    assert_eq!(lenient_param_name("api[key", false), "api_key");
    assert_eq!(lenient_param_name("x[api[key", true), "x_api_key");
    assert_eq!(lenient_param_name("x[api[key", false), "x_api_key");
    assert_eq!(lenient_param_name("api_key\0junk", true), "api_key");
    assert_eq!(lenient_param_name("Api.Key\0[x]", false), "api_key");
    assert_eq!(lenient_param_name("[key]", true), "[key]");
    assert_eq!(
        lenient_param_name("Filter[Api.Key]", false),
        "filter[api_key]"
    );
    assert_eq!(lenient_param_name("Filter[Api.Key]", true), "filter");
}

#[test]
fn a_word_like_secret_does_not_drop_ordinary_response_fields() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(b"Content-Type-Key"))]).unwrap();
    let mut fields = HeaderMap::new();
    fields.insert("content-type", HeaderValue::from_static("text/plain"));
    fields.insert("x-request-id", HeaderValue::from_static("abc"));
    done.revert(&mut fields);
    assert_eq!(fields.len(), 2);
}

#[test]
fn the_response_head_never_shows_the_secret() {
    let secret = secret_in(
        SecretForm::Query("key".into()),
        Some(b"k&y=1-0123456789abcdef"),
    );
    let mut req = request(
        &format!("https://api.example.com/maps?key={PLACEHOLDER}"),
        &[],
    );
    let done = substitute(&mut req, &[secret]).unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_static("https://api.example.com/maps/?key=k%26y%3D1-0123456789abcdef"),
    );
    headers.insert(
        "x-echo",
        HeaderValue::from_static("got k&y=1-0123456789abcdef"),
    );
    headers.get_mut("x-echo").unwrap().set_sensitive(true);
    headers.insert("x-other", HeaderValue::from_static("untouched"));
    done.revert(&mut headers);

    assert_eq!(
        headers[header::LOCATION],
        format!("https://api.example.com/maps/?key={PLACEHOLDER}").as_str()
    );
    assert_eq!(headers["x-echo"], format!("got {PLACEHOLDER}").as_str());
    assert!(headers["x-echo"].is_sensitive());
    assert!(!headers[header::LOCATION].is_sensitive());
    assert_eq!(headers["x-other"], "untouched");

    let basic = STANDARD.encode(format!("svc:{PLACEHOLDER}"));
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", format!("Basic {basic}"))],
    );
    let done = substitute(
        &mut req,
        &[secret_in(
            SecretForm::BasicPassword,
            Some(b"pa55-0123456789abcdef"),
        )],
    )
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-echo-auth", req.headers()[header::AUTHORIZATION].clone());
    done.revert(&mut headers);
    assert_eq!(headers["x-echo-auth"], format!("Basic {basic}").as_str());
}

#[test]
fn redaction_drops_a_basic_echo_with_a_different_encoding() {
    let template = STANDARD.encode(format!("svc:{PLACEHOLDER}"));
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", format!("Basic {template}"))],
    );
    let password = b"example-password-for-test";
    let secret = secret_in(SecretForm::BasicPassword, Some(password));
    let done = substitute(&mut req, &[secret]).unwrap();

    let mut headers = HeaderMap::new();
    let encoded = STANDARD_NO_PAD.encode([b"svc:", password.as_slice()].concat());
    let value = HeaderValue::from_str(&format!("Basic {encoded}")).unwrap();
    assert_ne!(value, req.headers()[header::AUTHORIZATION]);
    headers.insert("x-echo-auth", value);
    headers.insert(
        "x-echo-metadata",
        HeaderValue::from_str(&format!(
            "upstream=\"Basic YTpi\", credential=\"bAsIc {encoded}\""
        ))
        .unwrap(),
    );
    headers.insert(
        "x-echo-escaped",
        HeaderValue::from_str(&format!("credential=Basic%20{encoded}")).unwrap(),
    );
    headers.insert("x-other", HeaderValue::from_static("Basic YTpi"));
    done.revert(&mut headers);

    assert!(!headers.contains_key("x-echo-auth"));
    assert!(!headers.contains_key("x-echo-metadata"));
    assert!(!headers.contains_key("x-echo-escaped"));
    assert_eq!(headers["x-other"], "Basic YTpi");

    // A form-encoded `Basic+<base64>` echo where the base64 payload itself
    // contains `+` must still be recognised and dropped.
    let plus_password = b"pa55>0123456789abcdef";
    let plus_encoded = STANDARD_NO_PAD.encode([b"svc:", plus_password.as_slice()].concat());
    assert!(plus_encoded.contains('+'), "{plus_encoded}");
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", format!("Basic {template}"))],
    );
    let done = substitute(
        &mut req,
        &[secret_in(SecretForm::BasicPassword, Some(plus_password))],
    )
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(&format!(
            "https://api.example.com/err?auth=Basic+{plus_encoded}"
        ))
        .unwrap(),
    );
    done.revert(&mut headers);
    assert!(headers.get(header::LOCATION).is_none());
}

#[test]
fn routes_bound_where_the_secret_may_be_sent() {
    let secret = api_secret(Some(b"s-0123456789abcdef"))
        .for_routes([
            SecretRoute::new(Some(Method::GET), "/v1/repos").unwrap(),
            SecretRoute::new(None, "/v1/search/").unwrap(),
        ])
        .unwrap();
    let cases = [
        (Method::GET, "/v1/repos", Ok(1)),
        (Method::GET, "/v1/repos/x/issues", Ok(1)),
        (Method::POST, "/v1/search/code", Ok(1)),
        (Method::DELETE, "/v1/repos/x", Err(CredentialError::Route)),
        (Method::GET, "/v1/reposx", Err(CredentialError::Route)),
        (
            Method::GET,
            "/v1/repos/../admin",
            Err(CredentialError::Route),
        ),
        (
            Method::GET,
            "/v1/repos/%2e%2e/admin",
            Err(CredentialError::Route),
        ),
        (Method::GET, "/v1/repos//x", Err(CredentialError::Route)),
        (
            Method::GET,
            "/v1/repos;x/../admin",
            Err(CredentialError::Route),
        ),
        (
            Method::GET,
            "/v1/repos/x;jsessionid=1",
            Err(CredentialError::Route),
        ),
    ];
    for (method, path, expected) in cases {
        let mut req = request_with(
            method.clone(),
            &format!("https://api.example.com{path}"),
            &[bearer()],
        );
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            expected,
            "{method} {path}"
        );
    }
    for path in ["v1", "/v1?token=x", "/v1#anchor", "/v1\n"] {
        assert!(SecretRoute::new(None, path).is_err(), "{path:?}");
    }
    assert!(SecretRoute::new(None, "/v1/../x").is_err());
    assert!(api_secret(None).for_routes([]).is_err());

    let anywhere = secret.any_route();
    for method in [Method::TRACE, Method::CONNECT] {
        assert!(SecretRoute::new(Some(method.clone()), "/").is_err());
        let mut req = request_with(method, "https://api.example.com/", &[bearer()]);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&anywhere)),
            Err(CredentialError::Route)
        );
    }
    let mut req = request_with(
        Method::DELETE,
        "https://api.example.com/v1/repos/x",
        &[bearer()],
    );
    assert_eq!(run(&mut req, &[anywhere]), Ok(1));
}

#[test]
fn implicit_routes_allow_only_standard_methods() -> anyhow::Result<()> {
    let default = api_secret(Some(b"s-0123456789abcdef"));
    let anywhere = default.clone().any_route();
    let scoped = default
        .clone()
        .for_routes([SecretRoute::new(None, "/dav")?])?;
    for secret in [default, anywhere, scoped] {
        for name in [
            "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE", "trace",
            "CONNECT", "connect", "TRACK", "track", "DEBUG", "debug", "PROPFIND", "FOO", "get",
        ] {
            let mut req = request_with(
                Method::from_bytes(name.as_bytes())?,
                "https://api.example.com/dav/x",
                &[bearer()],
            );
            let expected = match name {
                "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" => Ok(1),
                _ => Err(CredentialError::Route),
            };
            assert_eq!(
                run(&mut req, std::slice::from_ref(&secret)),
                expected,
                "{name}"
            );
        }
    }
    Ok(())
}

#[test]
fn extension_methods_need_an_exact_operator_route() -> anyhow::Result<()> {
    for name in ["PROPFIND", "FOO", "get"] {
        let method = Method::from_bytes(name.as_bytes())?;
        let secret = api_secret(Some(b"s-0123456789abcdef"))
            .for_routes([SecretRoute::new(Some(method.clone()), "/dav")?])?;
        for (requested, path, expected) in [
            (method.clone(), "/dav/x", Ok(1)),
            (method, "/other", Err(CredentialError::Route)),
            (Method::GET, "/dav/x", Err(CredentialError::Route)),
            (
                Method::from_bytes(b"propfind")?,
                "/dav/x",
                Err(CredentialError::Route),
            ),
        ] {
            let mut req = request_with(
                requested.clone(),
                &format!("https://api.example.com{path}"),
                &[bearer()],
            );
            assert_eq!(
                run(&mut req, std::slice::from_ref(&secret)),
                expected,
                "{requested} {path}"
            );
        }
    }
    Ok(())
}

#[test]
fn an_explicit_method_does_not_widen_other_routes_or_bypass_overrides() -> anyhow::Result<()> {
    let method = Method::from_bytes(b"PROPFIND")?;
    let secret = api_secret(Some(b"s-0123456789abcdef")).for_routes([
        SecretRoute::new(Some(method.clone()), "/dav")?,
        SecretRoute::new(None, "/public")?,
    ])?;
    for (path, expected) in [
        ("/dav/x", Ok(1)),
        ("/public/x", Err(CredentialError::Route)),
        ("/davx", Err(CredentialError::Route)),
        ("/dav/../other", Err(CredentialError::Route)),
        ("/dav/x?_method=GET", Err(CredentialError::Overridden)),
    ] {
        let mut req = request_with(
            method.clone(),
            &format!("https://api.example.com{path}"),
            &[bearer()],
        );
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            expected,
            "{path}"
        );
    }
    for name in OVERRIDE_HEADERS {
        let mut req = request_with(method.clone(), "https://api.example.com/dav/x", &[bearer()]);
        req.headers_mut().insert(
            HeaderName::from_static(name),
            HeaderValue::from_static("GET"),
        );
        assert_eq!(
            run(&mut req, std::slice::from_ref(&secret)),
            Err(CredentialError::Overridden),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn reflecting_debugging_and_tunneling_methods_cannot_be_enabled() -> anyhow::Result<()> {
    for name in [
        "TRACE", "trace", "TrAcE", "CONNECT", "connect", "CoNnEcT", "TRACK", "track", "TrAcK",
        "DEBUG", "debug", "DeBuG",
    ] {
        let method = Method::from_bytes(name.as_bytes())?;
        assert!(
            SecretRoute::new(Some(method.clone()), "/").is_err(),
            "{name}"
        );
        // Even an invalid route cannot bypass the request's hard refusal.
        let secret = api_secret(Some(b"s-0123456789abcdef")).for_routes([SecretRoute {
            method: Some(method.clone()),
            path_prefix: "/".into(),
        }])?;
        let mut req = request_with(method, "https://api.example.com/", &[bearer()]);
        assert_eq!(
            run(&mut req, &[secret]),
            Err(CredentialError::Route),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn method_restrictions_do_not_apply_without_a_placeholder() -> anyhow::Result<()> {
    for name in [
        "PROPFIND", "FOO", "get", "TRACE", "trace", "CONNECT", "TRACK", "DEBUG",
    ] {
        let mut req = request_with(
            Method::from_bytes(name.as_bytes())?,
            "https://api.example.com/",
            &[],
        );
        assert_eq!(run(&mut req, &[api_secret(None)]), Ok(0), "{name}");
        assert!(req.extensions().get::<CarriesSecret>().is_none());
    }
    Ok(())
}

#[test]
fn duplicate_secret_headers_refuse() {
    let bearer_secret = api_secret(Some(b"s-0123456789abcdef"));
    for headers in [
        vec![bearer(), bearer()],
        vec![("authorization", "Bearer fake".into()), bearer()],
        vec![bearer(), ("authorization", "Bearer fake".into())],
    ] {
        let mut req = request("https://api.example.com/", &headers);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&bearer_secret)),
            Err(CredentialError::Misplaced),
            "{headers:?}"
        );
    }

    let header_secret = secret_in(
        SecretForm::Header(HeaderName::from_static("x-api-key")),
        Some(b"s-0123456789abcdef"),
    );
    for headers in [
        vec![
            ("x-api-key", "guest-prefix".into()),
            ("x-api-key", PLACEHOLDER.into()),
        ],
        vec![
            ("x-api-key", PLACEHOLDER.into()),
            ("x-api-key", "guest-suffix".into()),
        ],
    ] {
        let mut req = request("https://api.example.com/", &headers);
        assert_eq!(
            run(&mut req, std::slice::from_ref(&header_secret)),
            Err(CredentialError::Misplaced),
            "{headers:?}"
        );
    }
}

#[test]
fn a_host_spelled_differently_never_gets_the_secret_elsewhere() {
    let mut req = request("https://api.example.com./", &[bearer()]);
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Err(CredentialError::Destination),
        "a trailing dot is refused, not normalized"
    );
    let mut req = request("https://API.example.com/", &[bearer()]);
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Ok(1),
        "host names compare without case"
    );
    let mut req = request("https://api.example.com:443/", &[bearer()]);
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Ok(1)
    );
}

#[test]
fn an_unavailable_source_refuses() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    let refused = substitute(&mut req, &[api_secret(None)]).unwrap_err();
    assert_eq!(refused.error, CredentialError::Unavailable);
    assert_eq!(refused.placeholder.as_deref(), Some(PLACEHOLDER));
}

#[test]
fn a_lease_stops_serving_when_it_ends_or_is_revoked() {
    let source = LeasedSource::default();
    assert_eq!(source.current(), Err(CredentialError::Unavailable));

    source.renew(SecretBytes::new(b"v1"), Duration::from_secs(60));
    assert_eq!(source.current().unwrap().as_bytes(), b"v1");
    source.revoke();
    assert_eq!(source.current(), Err(CredentialError::Unavailable));

    source.renew(SecretBytes::new(b"v2"), Duration::ZERO);
    assert_eq!(source.current(), Err(CredentialError::Unavailable));
}

#[test]
fn a_value_that_is_not_a_header_refuses() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"bad\r\nx-injected: 1"))]),
        Err(CredentialError::InvalidValue)
    );
}

#[test]
fn placeholders_are_shaped_and_headers_unreserved() {
    let source = || Arc::new(Fixed(Some(b"s-0123456789abcdef"))) as Arc<dyn EgressCredentialSource>;
    let new = |placeholder: String, form| EgressSecret::new(placeholder, source(), form);
    assert!(new("short".into(), SecretForm::Bearer).is_err());
    assert!(new("x".repeat(40), SecretForm::Bearer).is_err());
    assert!(new(format!("{PLACEHOLDER}=="), SecretForm::Bearer).is_err());
    assert!(new(format!("sk-ant-{PLACEHOLDER}"), SecretForm::Bearer).is_ok());
    for name in RESERVED {
        assert!(new(PLACEHOLDER.into(), SecretForm::Header(name)).is_err());
    }
    for name in OVERRIDE_HEADERS {
        let name = HeaderName::from_static(name);
        assert!(new(PLACEHOLDER.into(), SecretForm::Header(name)).is_err());
    }
    assert!(new(PLACEHOLDER.into(), SecretForm::Query(String::new())).is_err());
    assert!(new(PLACEHOLDER.into(), SecretForm::Query("_method".into())).is_err());
    assert!(new(PLACEHOLDER.into(), SecretForm::Query("_METHOD".into())).is_err());

    let minted = mint_placeholder("ghp_", 40).unwrap();
    assert_eq!(minted.len(), 40);
    assert!(minted.starts_with("ghp_wash_ph_"));
    assert!(new(minted.clone(), SecretForm::Bearer).is_ok());
    assert_ne!(minted, mint_placeholder("ghp_", 40).unwrap());
    assert!(mint_placeholder("", 0).unwrap().len() >= PLACEHOLDER_MARKER.len() + MIN_RANDOM);
    assert!(mint_placeholder("a wash_ph_", 40).is_err());
}

#[test]
fn destinations_are_exact_https_hosts_and_ports() {
    for refused in [
        "*",
        "*.com",
        "*.*.example.com",
        "a*.example.com",
        "*example.com",
        "*.0.0.1",
        "*.example.com.",
        "http://*.example.com",
        "*.example.com:0",
        "http://api.example.com",
        "api.example.com.",
        "api..example.com",
        "api.-example.com",
        "api-.example.com",
        "user@api.example.com",
        "api.example.com/path",
        "api.example.com:0",
        "api.example.com:x",
        "",
    ] {
        assert!(refused.parse::<SecretDestination>().is_err(), "{refused}");
    }
    for (allowed, host, port) in [
        ("api.example.com", "api.example.com", 443),
        ("API.example.com:8443", "api.example.com", 8443),
        ("https://api.example.com:8443/", "api.example.com", 8443),
        ("HTTPS://API.example.com/", "api.example.com", 443),
        ("10.0.0.1", "10.0.0.1", 443),
        ("[::1]:8443", "[::1]", 8443),
    ] {
        let parsed: SecretDestination = allowed.parse().unwrap();
        assert_eq!((parsed.host(), parsed.port()), (host, port), "{allowed}");
    }
    for host in ["api.example.com", "[::1]"] {
        let destination = SecretDestination::new(host, 443).unwrap();
        for port in ["", "invalid", "+443", "65536"] {
            let authority = format!("{host}:{port}");
            assert!(authority.parse::<SecretDestination>().is_err());
            let uri = format!("https://{authority}/").parse().unwrap();
            assert!(!destination.matches(&uri), "{authority}");
        }
        assert!(destination.matches(&format!("https://{host}/").parse().unwrap()));
    }
    let secret = EgressSecret::new(
        PLACEHOLDER,
        Arc::new(Fixed(Some(b"s-0123456789abcdef"))),
        SecretForm::Bearer,
    )
    .unwrap();
    assert!(secret.for_destinations([]).is_err());
}

#[test]
fn a_wildcard_destination_is_any_one_label_under_its_parent() {
    for (allowed, port) in [
        ("*.example.com", 443),
        ("https://*.Example.com:8443/", 8443),
    ] {
        let destination: SecretDestination = allowed.parse().unwrap();
        assert_eq!(
            (destination.host(), destination.port()),
            ("*.example.com", port),
            "{allowed}"
        );
        for host in ["api.example.com", "UPLOADS.example.com", "a-1.example.com"] {
            let uri = format!("https://{host}:{port}/repos").parse().unwrap();
            assert!(destination.matches(&uri), "{allowed} {host}");
        }
        for host in [
            "example.com",
            "a.b.example.com",
            "api.example.com.evil.net",
            "apiexample.com",
            "-a.example.com",
        ] {
            let uri = format!("https://{host}:{port}/").parse().unwrap();
            assert!(!destination.matches(&uri), "{allowed} {host}");
        }
        let other_port = format!("https://api.example.com:{}/", port + 1)
            .parse()
            .unwrap();
        assert!(!destination.matches(&other_port), "{allowed}");
    }
    assert_eq!(
        SecretDestination::any_subdomain_of("Example.com", 443)
            .unwrap()
            .to_string(),
        "*.example.com:443"
    );
    let secret = EgressSecret::new(
        PLACEHOLDER,
        Arc::new(Fixed(Some(b"s-0123456789abcdef"))),
        SecretForm::Bearer,
    )
    .unwrap()
    .for_destinations(["*.example.com".parse().unwrap()])
    .unwrap();
    let mut sent = request("https://uploads.example.com/assets", &[bearer()]);
    assert_eq!(run(&mut sent, std::slice::from_ref(&secret)), Ok(1));
    assert_eq!(
        sent.headers()[header::AUTHORIZATION],
        "Bearer s-0123456789abcdef"
    );
    let mut refused = request("https://a.b.example.com/", &[bearer()]);
    assert_eq!(
        run(&mut refused, &[secret]),
        Err(CredentialError::Destination)
    );
}

#[test]
fn inbound_placeholders_are_recognised() {
    let basic = STANDARD.encode(format!("u:{PLACEHOLDER}"));
    for (uri, headers) in [
        (format!("https://h/?k={PLACEHOLDER}"), vec![]),
        (format!("https://h/{PLACEHOLDER}"), vec![]),
        (
            "https://h/".to_string(),
            vec![("x-k", PLACEHOLDER.to_string())],
        ),
        (
            "https://h/".to_string(),
            vec![("authorization", format!("Basic {basic}"))],
        ),
        (
            "https://h/".to_string(),
            vec![("authorization", format!("Basic\t{basic}"))],
        ),
    ] {
        assert!(
            carries_placeholder(&request(&uri, &headers)),
            "{uri} {headers:?}"
        );
    }
    assert!(!carries_placeholder(&request(
        "https://h/?k=wash_ph_short",
        &[("x-k", "plain".into())]
    )));
}

#[test]
fn a_secret_too_short_to_swap_back_is_refused() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"0123456789abcde"))]),
        Err(CredentialError::InvalidValue)
    );
    let mut req = request("https://api.example.com/", &[bearer()]);
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"0123456789abcdef"))]),
        Ok(1)
    );
}

#[test]
fn a_method_override_in_the_query_refuses() {
    for query in [
        "_method=DELETE",
        "_METHOD=delete",
        "a=1&_method=PUT",
        "a=1;_method=DELETE",
        "a=1;_METHOD=PUT",
    ] {
        let mut req = request(&format!("https://api.example.com/?{query}"), &[bearer()]);
        assert_eq!(
            run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
            Err(CredentialError::Overridden),
            "{query}"
        );
    }
}

#[test]
fn a_placeholder_spelled_another_way_is_still_found() {
    let encoded: String = PLACEHOLDER.bytes().map(|b| format!("%{b:02X}")).collect();
    let unpadded = STANDARD
        .encode(format!("{PLACEHOLDER}:x"))
        .trim_end_matches('=')
        .to_string();
    let cases = [
        (format!("https://api.example.com/{encoded}"), vec![]),
        (format!("https://api.example.com/?k={encoded}"), vec![]),
        (
            "https://api.example.com/".to_string(),
            vec![("x-note", encoded.clone())],
        ),
        (
            "https://api.example.com/".to_string(),
            vec![("authorization", format!("Basic {unpadded}"))],
        ),
    ];
    let twice: String = encoded.bytes().map(|b| format!("%{b:02X}")).collect();
    let cases = cases.into_iter().chain([
        (format!("https://api.example.com/?k={twice}"), vec![]),
        (
            "https://api.example.com/".to_string(),
            vec![("x-note", twice.replace("%25", "%2525"))],
        ),
    ]);
    for (uri, headers) in cases {
        let mut req = request(&uri, &headers);
        assert!(carries_placeholder(&req), "{uri} {headers:?}");
        assert_eq!(
            run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
            Err(CredentialError::Misplaced),
            "{uri} {headers:?}"
        );
    }
}

#[test]
fn a_secret_echoed_in_another_encoding_is_dropped() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_static("https://x/?t=s%2D0123456789abcdef"),
    );
    headers.insert("x-plus", HeaderValue::from_static("s-0123456789+abcdef"));
    headers.insert("x-other", HeaderValue::from_static("untouched"));
    done.revert(&mut headers);
    assert!(headers.get(header::LOCATION).is_none());
    assert_eq!(headers["x-plus"], "s-0123456789+abcdef", "not the secret");
    assert_eq!(headers["x-other"], "untouched");
}

#[test]
fn a_bare_marker_is_not_a_placeholder() {
    let mut req = request(
        "https://api.example.com/?k=wash_ph_short",
        &[("x-k", "a wash_ph_ note".into())],
    );
    assert!(!carries_placeholder(&req));
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"s-0123456789abcdef"))]),
        Ok(0)
    );
}

#[test]
fn a_secret_echoed_in_any_reading_is_dropped() {
    const VALUE: &str = "ab+cd/ef=gh-0123456789";
    let escape = |s: &str| -> String { s.bytes().map(|b| format!("%{b:02X}")).collect() };
    let secret = secret_in(
        SecretForm::Header(HeaderName::from_static("x-key")),
        Some(VALUE.as_bytes()),
    );
    let mut req = request(
        "https://api.example.com/",
        &[("x-key", PLACEHOLDER.to_string())],
    );
    let done = substitute(&mut req, &[secret]).unwrap();
    let echoes = [
        "ab+cd%2Fef%3Dgh-0123456789".to_string(),
        "ab%2Bcd%2Fef%3Dgh-0123456789".to_string(),
        escape(VALUE),
        escape(&escape(VALUE)),
        escape(&escape(&escape(VALUE))),
    ];
    let mut headers = HeaderMap::new();
    for (i, echo) in echoes.iter().enumerate() {
        headers.insert(
            HeaderName::try_from(format!("x-echo-{i}")).unwrap(),
            HeaderValue::try_from(echo.as_str()).unwrap(),
        );
    }
    headers.insert("x-raw", HeaderValue::from_static(VALUE));
    headers.insert(
        "x-space",
        HeaderValue::from_static("ab cd/ef=gh-0123456789"),
    );
    done.revert(&mut headers);
    for (i, echo) in echoes.iter().enumerate() {
        assert!(headers.get(format!("x-echo-{i}")).is_none(), "{echo}");
    }
    assert_eq!(headers["x-raw"], PLACEHOLDER);
    assert_eq!(
        headers["x-space"], "ab cd/ef=gh-0123456789",
        "not the secret"
    );

    let mut req = request(&format!("https://api.example.com/?key={PLACEHOLDER}"), &[]);
    let secret = secret_in(SecretForm::Query("key".into()), Some(VALUE.as_bytes()));
    let done = substitute(&mut req, &[secret]).unwrap();
    let sent = req.uri().query().unwrap().to_string();
    assert_eq!(sent, format!("key={}", "ab%2Bcd%2Fef%3Dgh-0123456789"));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::try_from(format!("https://api.example.com/next?{sent}")).unwrap(),
    );
    done.revert(&mut headers);
    assert_eq!(
        headers[header::LOCATION],
        format!("https://api.example.com/next?key={PLACEHOLDER}")
    );
}

#[test]
fn a_lease_never_overflows() {
    let source = LeasedSource::default();
    source.renew(SecretBytes::new(b"v"), Duration::MAX);
    assert_eq!(source.current().unwrap().as_bytes(), b"v");
}

#[test]
fn debug_never_shows_the_value() {
    let shown = format!("{:?}", api_secret(Some(b"host-secret-0123456789")));
    assert!(
        !shown.contains("host-secret"),
        "EgressSecret debug output exposed the credential"
    );

    let raw = format!("{:?}", SecretBytes::new(b"host-secret-0123456789"));
    assert!(
        raw == "SecretBytes(<redacted>)",
        "SecretBytes debug output did not match the redacted form"
    );
}

#[test]
fn credential_header_syntax() {
    let form = SecretForm::Header(HeaderName::from_static("x-key"));
    for value in [b" fixture-credential".as_slice(), b"fixture-credential\t"] {
        let mut req = request("https://api.example.com/", &[("x-key", PLACEHOLDER.into())]);
        assert_eq!(
            run(&mut req, &[secret_in(form.clone(), Some(value))]),
            Err(CredentialError::InvalidValue)
        );
    }
    for value in [
        b"fixture credential".as_slice(),
        b"fixture=credential",
        b"================",
    ] {
        let mut req = request("https://api.example.com/", &[bearer()]);
        assert_eq!(
            run(&mut req, &[api_secret(Some(value))]),
            Err(CredentialError::InvalidValue)
        );
    }
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", format!("Bearer   {PLACEHOLDER}"))],
    );
    assert_eq!(
        run(&mut req, &[api_secret(Some(b"fixture-._~+/token=="))]),
        Ok(1)
    );
    assert_eq!(
        req.headers()[header::AUTHORIZATION],
        "Bearer fixture-._~+/token=="
    );
}

#[test]
fn credential_checks_cover_field_names() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    req.headers_mut().insert(
        HeaderName::try_from(PLACEHOLDER).unwrap(),
        HeaderValue::from_static("metadata"),
    );
    assert!(carries_placeholder(&req));
    let secret = api_secret(Some(b"fixture-credential"));
    assert!(substitute(&mut req, std::slice::from_ref(&secret)).is_err());
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[secret]).unwrap();
    let mut fields = HeaderMap::new();
    fields.insert("x-fixture-credential", HeaderValue::from_static("metadata"));
    done.revert(&mut fields);
    assert!(fields.is_empty());
}

#[test]
fn decoded_response_metadata_is_checked_against_the_sent_basic_token() {
    let basic = STANDARD.encode(format!("user:{PLACEHOLDER}"));
    let mut req = request(
        "https://api.example.com/",
        &[("authorization", format!("Basic {basic}"))],
    );
    let done = substitute(
        &mut req,
        &[secret_in(
            SecretForm::BasicPassword,
            Some(b"fixture-credential"),
        )],
    )
    .unwrap();
    let sent = req.headers()[header::AUTHORIZATION]
        .to_str()
        .unwrap()
        .strip_prefix("Basic ")
        .unwrap();
    let encoded: String = sent.bytes().map(|b| format!("%{b:02X}")).collect();
    let mut fields = HeaderMap::new();
    fields.insert(
        header::LOCATION,
        HeaderValue::try_from(format!("/next?credential={encoded}")).unwrap(),
    );
    done.revert(&mut fields);
    assert!(fields.is_empty());
}

#[test]
fn response_redaction_drops_pathological_basic_values() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(b"host-secret-0123456789"))]).unwrap();
    for token in ["basic+", "Basic ", "%62asic%2b"] {
        let value = token.repeat((64_usize * 1024).div_ceil(token.len()));
        let mut headers = HeaderMap::new();
        headers.insert("x-echo", HeaderValue::from_str(&value).unwrap());
        headers.insert("x-other", HeaderValue::from_static("untouched"));
        let start = std::time::Instant::now();
        done.revert(&mut headers);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert!(!headers.contains_key("x-echo"));
        assert_eq!(headers["x-other"], "untouched");
    }
}

#[test]
fn response_redaction_fails_closed_past_basic_scan_caps() {
    let password = b"host-secret-0123456789";
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(password))]).unwrap();
    let encoded = STANDARD.encode([b"different-user:", password.as_slice()].concat());
    let long_user = format!(
        "{}:{}",
        "u".repeat(4096),
        std::str::from_utf8(password).unwrap()
    );
    for value in [
        format!("{} Basic {encoded}", "basic+".repeat(16)),
        format!("{} Basic {encoded}", "Basic YTpi; ".repeat(16)),
        format!("Basic {}", STANDARD.encode(long_user)),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("x-echo", HeaderValue::from_str(&value).unwrap());
        done.revert(&mut headers);
        assert!(headers.is_empty());
    }
}

#[test]
fn response_redaction_shares_the_basic_budget_across_spellings() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(b"host-secret-0123456789"))]).unwrap();
    // Percent decoding visits these candidates a second time. Eight total
    // candidates are allowed; the ninth must drop the whole field.
    for (count, kept) in [(4, true), (5, false)] {
        let value = format!("{}%20", "Basic YTpi;".repeat(count));
        let mut headers = HeaderMap::new();
        headers.insert("x-echo", HeaderValue::from_str(&value).unwrap());
        done.revert(&mut headers);
        assert_eq!(headers.contains_key("x-echo"), kept);
        if kept {
            assert_eq!(headers["x-echo"], value);
        }
    }
}

#[test]
fn response_redaction_checks_overlapping_basic_candidates() {
    let password = b"host-secret-0123456789";
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(password))]).unwrap();
    let encoded = STANDARD.encode([b"different-user:", password.as_slice()].concat());
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-echo",
        HeaderValue::from_str(&format!("Basic+basic+{encoded}")).unwrap(),
    );
    done.revert(&mut headers);
    assert!(headers.is_empty());
}

#[test]
fn a_secret_reflected_into_a_field_name_is_dropped_whatever_its_case() {
    let mut req = request("https://api.example.com/", &[bearer()]);
    let done = substitute(&mut req, &[api_secret(Some(b"Fixture-Credential"))]).unwrap();
    let mut fields = HeaderMap::new();
    fields.insert(
        HeaderName::try_from("x-Fixture-Credential").unwrap(),
        HeaderValue::from_static("metadata"),
    );
    fields.insert("x-kept", HeaderValue::from_static("metadata"));
    done.revert(&mut fields);
    assert_eq!(fields.keys().collect::<Vec<_>>(), ["x-kept"]);
}
