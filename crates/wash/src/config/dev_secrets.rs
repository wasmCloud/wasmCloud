//! Parse dev secret declarations without accessing credential values.

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use wash_runtime::host::egress_credential::{
    EgressCredentialSource, EgressSecret, SecretDestination, SecretForm, SecretRoute,
    mint_placeholder, validate_placeholder_prefix,
};

/// A secret `wash dev` substitutes into the component's outgoing requests.
///
/// Every component and service in the session may send every secret: `wash
/// dev` has one caller, so it scopes a secret by destination and route only.
/// Requests carrying one go over the host's own TLS configuration, which here
/// is the developer's `http_client_trust_roots` and `http_client_ca_paths`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevSecret {
    /// The component's environment variable that receives the placeholder.
    pub env: String,
    /// A variable in the `wash dev` process's environment holding the value,
    /// read once when the session starts. Exactly one of `fromEnv` and
    /// `fromFile`.
    #[serde(default, alias = "from_env", skip_serializing_if = "Option::is_none")]
    pub from_env: Option<String>,
    /// A file holding the value, relative to the project directory. Read when
    /// the session starts and again every second in the background, so it can
    /// rotate in place. Relative paths must stay inside the project. The file
    /// must be regular, at most 64 KiB, and mode 0600 or 0400 on Unix.
    /// Trailing whitespace is dropped. A dev volume cannot expose this path.
    /// A failed refresh revokes the value. If a refresh stalls, the last
    /// successful read expires after five seconds.
    #[serde(default, alias = "from_file", skip_serializing_if = "Option::is_none")]
    pub from_file: Option<PathBuf>,
    /// The https hosts the secret may be sent to, e.g. `https://api.github.com`,
    /// or `*.github.com` for any one label under `github.com`.
    pub destinations: Vec<String>,
    /// The header whose whole value is the placeholder. Without `header` or
    /// `query`, or with `header: authorization` in any case, the placeholder
    /// is a bearer token in `authorization`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The query parameter whose whole value is the placeholder. Exclusive
    /// with `header`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Routes it may be sent on, as `/path` or `METHOD /path`. Empty allows any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<String>,
    /// Prepended to the placeholder for SDKs that check a key's shape.
    #[serde(
        default,
        alias = "placeholder_prefix",
        skip_serializing_if = "Option::is_none"
    )]
    pub placeholder_prefix: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) enum Source<'a> {
    Env(&'a str),
    File(&'a Path),
}

pub(crate) struct ParsedSecret<'a> {
    pub env: &'a str,
    pub source: Source<'a>,
    prefix: &'a str,
    form: SecretForm,
    destinations: Vec<SecretDestination>,
    routes: Vec<SecretRoute>,
}

impl ParsedSecret<'_> {
    pub fn bind(self, source: Arc<dyn EgressCredentialSource>) -> anyhow::Result<EgressSecret> {
        let placeholder = mint_placeholder(self.prefix, 0)?;
        let secret = EgressSecret::new(placeholder, source, self.form)?
            .for_destinations(self.destinations)?;
        if self.routes.is_empty() {
            Ok(secret.any_route())
        } else {
            secret.for_routes(self.routes)
        }
    }
}

pub(crate) fn parse(entries: &[DevSecret]) -> anyhow::Result<Vec<ParsedSecret<'_>>> {
    let mut names = HashSet::new();
    entries
        .iter()
        .map(|entry| {
            ensure!(
                names.insert(&entry.env),
                "`dev.secrets` names `{}` twice",
                entry.env
            );
            entry
                .parse()
                .with_context(|| format!("invalid `dev.secrets` entry for `{}`", entry.env))
        })
        .collect()
}

impl DevSecret {
    fn parse(&self) -> anyhow::Result<ParsedSecret<'_>> {
        let valid_env = |key: &str| !key.is_empty() && !key.contains(['=', '\0']);
        ensure!(
            valid_env(&self.env),
            "a `dev.secrets` entry needs a valid environment variable name"
        );
        let source = match (self.from_env.as_deref(), self.from_file.as_deref()) {
            (Some(key), None) => {
                ensure!(
                    valid_env(key),
                    "`fromEnv` needs a valid environment variable name"
                );
                Source::Env(key)
            }
            (None, Some(path)) => {
                ensure!(!path.as_os_str().is_empty(), "`fromFile` needs a file path");
                Source::File(path)
            }
            _ => bail!("set exactly one of `fromEnv` and `fromFile`"),
        };
        let prefix = self.placeholder_prefix.as_deref().unwrap_or("");
        validate_placeholder_prefix(prefix)?;
        let form = form(self)?;
        form.validate()?;
        ensure!(
            !self.destinations.is_empty(),
            "a secret needs a destination"
        );
        let destinations = self
            .destinations
            .iter()
            .map(|d| {
                d.parse()
                    .with_context(|| format!("`{d}` is not an https host"))
            })
            .collect::<anyhow::Result<_>>()?;
        let routes = self
            .routes
            .iter()
            .map(|r| route(r))
            .collect::<anyhow::Result<_>>()?;
        Ok(ParsedSecret {
            env: &self.env,
            source,
            prefix,
            form,
            destinations,
            routes,
        })
    }
}

/// The one place the placeholder goes: a query parameter, a header's whole
/// value, or by default a bearer token.
fn form(entry: &DevSecret) -> anyhow::Result<SecretForm> {
    match (&entry.header, &entry.query) {
        (Some(_), Some(_)) => bail!("a secret goes in one header or one query parameter"),
        (None, Some(name)) => Ok(SecretForm::Query(name.clone())),
        (None, None) => Ok(SecretForm::Bearer),
        (Some(name), None) if name.eq_ignore_ascii_case("authorization") => Ok(SecretForm::Bearer),
        (Some(name), None) => {
            Ok(SecretForm::Header(name.parse().with_context(|| {
                format!("`{name}` is not a header name")
            })?))
        }
    }
}

/// The standard methods a route may name, in any case.
const METHODS: [&str; 9] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "CONNECT",
];

/// `/path` or `METHOD /path`.
fn route(route: &str) -> anyhow::Result<SecretRoute> {
    let mut words = route.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some(path), None, None) => SecretRoute::new(None, path),
        (Some(method), Some(path), None) => {
            let method = METHODS
                .iter()
                .find(|m| m.eq_ignore_ascii_case(method))
                .with_context(|| format!("`{method}` is not a standard HTTP method"))?;
            SecretRoute::new(Some(method.parse()?), path)
        }
        _ => bail!("`{route}` is not `/path` or `METHOD /path`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_are_a_path_or_a_standard_method_and_path() {
        for refused in [
            "GET v1",
            "FETCH /v1",
            "GET /v1 extra",
            "GET",
            "",
            "/v1/../x",
        ] {
            assert!(route(refused).is_err(), "{refused:?}");
        }
        for allowed in ["/v1", "GET /v1", "get /v1", "  DELETE   /v1/x  "] {
            assert!(route(allowed).is_ok(), "{allowed:?}");
        }
    }

    #[test]
    fn the_form_follows_the_header_or_query_named() {
        let form_of = |header: Option<&str>, query: Option<&str>| {
            form(&DevSecret {
                header: header.map(Into::into),
                query: query.map(Into::into),
                ..Default::default()
            })
            .unwrap()
        };
        assert_eq!(form_of(None, None), SecretForm::Bearer);
        assert_eq!(form_of(Some("Authorization"), None), SecretForm::Bearer);
        assert_eq!(
            form_of(Some("x-api-key"), None),
            SecretForm::Header("x-api-key".parse().unwrap())
        );
        assert_eq!(form_of(None, Some("key")), SecretForm::Query("key".into()));
    }
}
