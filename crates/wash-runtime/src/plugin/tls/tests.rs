use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;

/// A private CA, a server certificate it issued for `cluster.internal`, and a
/// client certificate it issued, all written as PEM under one directory.
pub(crate) struct Pki {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) server_chain: Vec<CertificateDer<'static>>,
    pub(crate) server_key: PrivateKeyDer<'static>,
    pub(crate) ca_der: CertificateDer<'static>,
}

impl Pki {
    pub(crate) fn new() -> Self {
        crate::init_crypto();
        let dir = tempfile::tempdir().unwrap();

        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::from_params(&ca_params, &ca_key);

        let server_key = KeyPair::generate().unwrap();
        let server_cert = CertificateParams::new(vec!["cluster.internal".to_string()])
            .unwrap()
            .signed_by(&server_key, &issuer)
            .unwrap();
        let client_key = KeyPair::generate().unwrap();
        let client_cert = CertificateParams::new(vec!["plugin".to_string()])
            .unwrap()
            .signed_by(&client_key, &issuer)
            .unwrap();

        std::fs::write(dir.path().join("ca.crt"), ca_cert.pem()).unwrap();
        std::fs::write(dir.path().join("client.crt"), client_cert.pem()).unwrap();
        std::fs::write(dir.path().join("client.key"), client_key.serialize_pem()).unwrap();
        std::fs::write(dir.path().join("empty.crt"), "").unwrap();

        Self {
            server_chain: vec![server_cert.der().clone()],
            server_key: PrivateKeyDer::from_pem_slice(server_key.serialize_pem().as_bytes())
                .unwrap(),
            ca_der: ca_cert.der().clone(),
            dir,
        }
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A server for `cluster.internal` that requires a client certificate
    /// from this CA when `mtls` is set.
    pub(crate) fn server_config(&self, mtls: bool) -> Arc<rustls::ServerConfig> {
        let builder = rustls::ServerConfig::builder();
        let builder = if mtls {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(self.ca_der.clone()).unwrap();
            builder.with_client_cert_verifier(
                rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
                    .build()
                    .unwrap(),
            )
        } else {
            builder.with_no_client_auth()
        };
        Arc::new(
            builder
                .with_single_cert(self.server_chain.clone(), self.server_key.clone_key())
                .unwrap(),
        )
    }
}

impl Pki {
    /// Trust bundles `add` and `replace` over this CA, an `empty` one, and the
    /// identity `client`.
    fn catalog(&self) -> Arc<TlsCatalog> {
        TlsCatalog::load(&self.bundles(), &self.identities()).unwrap()
    }

    fn bundles(&self) -> BTreeMap<String, TrustBundle> {
        [("add", TlsRoots::Add), ("replace", TlsRoots::Replace)]
            .into_iter()
            .map(|(name, roots)| {
                (
                    name.to_string(),
                    TrustBundle {
                        ca: self.path("ca.crt"),
                        roots: Some(roots),
                    },
                )
            })
            .collect()
    }

    fn identities(&self) -> BTreeMap<String, IdentitySource> {
        BTreeMap::from([(
            "client".to_string(),
            IdentitySource {
                cert: self.path("client.crt"),
                key: self.path("client.key"),
                refresh: None,
            },
        )])
    }
}

fn select(trust: Option<&str>, identity: Option<&str>) -> TlsGrant {
    TlsGrant {
        trust: trust.map(str::to_string),
        identity: identity.map(str::to_string),
        ..Default::default()
    }
}

fn host(s: &str) -> AllowedHost {
    s.parse().unwrap()
}

fn policy(
    catalog: &Arc<TlsCatalog>,
    entries: &[(&str, Option<TlsGrant>)],
) -> anyhow::Result<Option<PluginTlsPolicy>> {
    let grants: Vec<PluginAllowedHost> = entries
        .iter()
        .map(|(h, tls)| PluginAllowedHost {
            host: host(h),
            tls: tls.clone(),
        })
        .collect();
    PluginTlsPolicy::from_grants(&grants, catalog)
}

fn config_for(catalog: &Arc<TlsCatalog>, grant: TlsGrant) -> Arc<rustls::ClientConfig> {
    policy(catalog, &[("cluster.internal", Some(grant))])
        .unwrap()
        .unwrap()
        .for_server_name("cluster.internal")
        .unwrap()
        .client_config()
}

/// Run one handshake through `client` against `server`, over an in-memory
/// pipe, and echo a line to prove the session carries data.
async fn handshake(
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
) -> std::io::Result<()> {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let mut tls = tokio_rustls::TlsAcceptor::from(server)
            .accept(server_io)
            .await?;
        let mut buf = [0u8; 5];
        tls.read_exact(&mut buf).await?;
        tls.write_all(&buf).await?;
        tls.shutdown().await?;
        std::io::Result::Ok(())
    });
    let name = rustls::pki_types::ServerName::try_from("cluster.internal").unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(client)
        .connect(name, client_io)
        .await?;
    tls.write_all(b"PING\n").await?;
    let mut buf = [0u8; 5];
    tls.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"PING\n");
    server_task.await.unwrap()
}

#[test]
fn a_string_entry_parses_as_a_bare_grant() {
    let entry: PluginAllowedHost = serde_json::from_str(r#""cluster.internal:8093""#).unwrap();
    assert_eq!(entry.host, host("cluster.internal:8093"));
    assert!(entry.tls.is_none());
    assert_eq!(
        serde_json::to_string(&entry).unwrap(),
        r#""cluster.internal:8093""#
    );
}

#[test]
fn a_record_entry_selects_by_name() {
    let entry: PluginAllowedHost = serde_json::from_str(
        r#"{"host": "cluster.internal:11207", "tls": {"trust": "corp", "identity": "db"}}"#,
    )
    .unwrap();
    assert_eq!(entry.tls, Some(select(Some("corp"), Some("db"))));
    let round_trip: PluginAllowedHost =
        serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
    assert_eq!(round_trip, entry);
}

#[test]
fn key_material_on_a_grant_is_refused() {
    // Material lives in the catalogs; a grant only names it.
    for tls in [
        r#"{"ca": "x"}"#,
        r#"{"clientCert": "x"}"#,
        r#"{"trsut": "x"}"#,
    ] {
        let json = format!(r#"{{"host": "cluster.internal", "tls": {tls}}}"#);
        assert!(
            serde_json::from_str::<PluginAllowedHost>(&json).is_err(),
            "{tls}"
        );
    }
    assert!(
        serde_json::from_str::<PluginAllowedHost>(r#"{"host": "a", "tsl": {}}"#).is_err(),
        "a misspelled `tls` key must not be dropped"
    );
}

#[test]
fn catalog_entries_parse_with_a_refresh_interval() {
    let identity: IdentitySource =
        serde_json::from_str(r#"{"cert": "c.crt", "key": "c.key", "refresh": "30s"}"#).unwrap();
    assert_eq!(identity.refresh, Some(Duration::from_secs(30)));
    let encoded = serde_json::to_string(&identity).unwrap();
    let round_trip: IdentitySource = serde_json::from_str(&encoded).unwrap();
    assert_eq!(round_trip.refresh, identity.refresh);
    let bundle: TrustBundle =
        serde_json::from_str(r#"{"ca": "ca.crt", "roots": "replace"}"#).unwrap();
    assert_eq!(bundle.roots, Some(TlsRoots::Replace));
    assert!(serde_json::from_str::<TrustBundle>(r#"{"roots": "add"}"#).is_err());
    assert!(serde_json::from_str::<IdentitySource>(r#"{"cert": "c.crt"}"#).is_err());
}

#[test]
fn relative_paths_resolve_against_the_base() {
    let mut identity = IdentitySource {
        cert: "tls/client.crt".into(),
        key: "/abs/client.key".into(),
        refresh: None,
    };
    identity.resolve_relative_to(Path::new("/project"));
    assert_eq!(identity.cert, Path::new("/project/tls/client.crt"));
    assert_eq!(identity.key, Path::new("/abs/client.key"));
}

#[test]
fn a_missing_or_empty_ca_fails_at_load() {
    let pki = Pki::new();
    std::fs::write(pki.path("empty.crt"), "").unwrap();
    for name in ["missing.crt", "empty.crt"] {
        let bundles = BTreeMap::from([(
            "bad".to_string(),
            TrustBundle {
                ca: pki.path(name),
                roots: None,
            },
        )]);
        let err = TlsCatalog::load(&bundles, &BTreeMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("'bad'"), "{name}: {err}");
    }
}

#[test]
fn an_identity_whose_key_does_not_match_fails_at_load() {
    let pki = Pki::new();
    let other = KeyPair::generate().unwrap();
    std::fs::write(pki.path("other.key"), other.serialize_pem()).unwrap();
    let identities = BTreeMap::from([(
        "crossed".to_string(),
        IdentitySource {
            cert: pki.path("client.crt"),
            key: pki.path("other.key"),
            refresh: None,
        },
    )]);
    assert!(TlsCatalog::load(&BTreeMap::new(), &identities).is_err());
}

#[test]
fn refresh_needs_an_async_runtime() {
    let pki = Pki::new();
    let mut identities = pki.identities();
    identities.get_mut("client").unwrap().refresh = Some(Duration::from_secs(30));
    let err = TlsCatalog::load(&BTreeMap::new(), &identities)
        .unwrap_err()
        .to_string();
    assert!(err.contains("runtime"), "{err}");
}

#[tokio::test]
async fn a_refreshing_identity_loads_inside_a_runtime() {
    let pki = Pki::new();
    let mut identities = pki.identities();
    identities.get_mut("client").unwrap().refresh = Some(Duration::from_secs(30));
    TlsCatalog::load(&BTreeMap::new(), &identities).unwrap();
}

#[test]
fn a_selection_naming_nothing_declared_is_refused() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    for grant in [select(Some("nope"), None), select(None, Some("nope"))] {
        let err = policy(&catalog, &[("cluster.internal", Some(grant))])
            .unwrap_err()
            .to_string();
        assert!(err.contains("'nope'"), "{err}");
    }
}

#[test]
fn tls_on_a_plaintext_scheme_is_refused() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    for entry in ["http://cluster.internal", "ws://*.internal"] {
        let err = policy(&catalog, &[(entry, Some(TlsGrant::default()))])
            .unwrap_err()
            .to_string();
        assert!(err.contains("never"), "{entry}: {err}");
    }
    policy(
        &catalog,
        &[("https://cluster.internal", Some(TlsGrant::default()))],
    )
    .unwrap();
}

/// A private CA on `*` could vouch for any hostname, and an identity there
/// would be presented to every server that asks for one.
#[test]
fn a_trust_bundle_or_identity_on_star_is_refused() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    for grant in [select(Some("add"), None), select(None, Some("client"))] {
        let err = policy(&catalog, &[("*", Some(grant))])
            .unwrap_err()
            .to_string();
        assert!(err.contains("every destination"), "{err}");
    }
    // The platform's own roots, and no identity, are what `*` would get anyway.
    policy(&catalog, &[("*", Some(TlsGrant::default()))]).unwrap();
    // A trust bundle may cover a suffix that names what it is for, unless it
    // is a whole top-level domain.
    policy(
        &catalog,
        &[("*.corp.internal", Some(select(Some("add"), None)))],
    )
    .unwrap();
    for broad in ["*.com", "https://*.internal"] {
        let err = policy(&catalog, &[(broad, Some(select(Some("add"), None)))])
            .unwrap_err()
            .to_string();
        assert!(err.contains("top-level domain"), "{broad}: {err}");
    }
    policy(&catalog, &[("*.com", Some(TlsGrant::default()))]).unwrap();
}

/// An identity is granted to exact hosts only: a suffix of any length, such as
/// the public suffix `*.co.uk`, covers servers nobody vouched for.
#[test]
fn an_identity_on_any_suffix_is_refused() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    for suffix in [
        "*.co.uk",
        "*.corp.internal",
        "https://*.api.corp.internal:443",
    ] {
        let err = policy(
            &catalog,
            &[(suffix, Some(select(Some("add"), Some("client"))))],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("exact host"), "{suffix}: {err}");
    }
    for exact in [
        "api.corp.internal",
        "https://api.corp.internal:8443",
        "10.0.0.5:4222",
    ] {
        policy(&catalog, &[(exact, Some(select(None, Some("client"))))]).unwrap();
    }
}

#[test]
fn duplicate_hosts_still_validate_each_scheme() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    for (a, b) in [
        ("https://cluster.internal", "http://cluster.internal"),
        ("wss://*.internal", "ws://*.internal"),
    ] {
        for entries in [[a, b], [b, a]] {
            let err = policy(&catalog, &entries.map(|h| (h, Some(TlsGrant::default()))))
                .unwrap_err()
                .to_string();
            assert!(err.contains("never"), "{entries:?}: {err}");
        }
    }
}

/// Two plugins selecting one pair share its material, so a rotation reaches
/// both, but never its session store.
#[test]
fn plugins_selecting_the_same_pair_share_material_not_sessions() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let a = config_for(&catalog, select(Some("add"), Some("client")));
    let b = config_for(&catalog, select(Some("add"), Some("client")));
    assert!(!Arc::ptr_eq(&a, &b));
    assert!(Arc::ptr_eq(
        &a.client_auth_cert_resolver,
        &b.client_auth_cert_resolver
    ));
}

/// A resumed session would skip the rotating resolver and keep whatever it
/// authenticated as, so configurations with and without an identity must
/// perform a full handshake.
#[tokio::test]
async fn an_identity_bearing_configuration_does_not_resume() {
    use rustls::HandshakeKind;
    let pki = Pki::new();
    let catalog = pki.catalog();
    let second_handshake = |config: Arc<rustls::ClientConfig>, mtls: bool| {
        let server = pki.server_config(mtls);
        async move {
            connect_once(Arc::clone(&config), Arc::clone(&server))
                .await
                .unwrap();
            connect_once(config, server).await.unwrap()
        }
    };
    let with_identity = config_for(&catalog, select(Some("add"), Some("client")));
    assert_eq!(
        second_handshake(with_identity, true).await,
        Some(HandshakeKind::Full)
    );
    let without = config_for(&catalog, select(Some("add"), None));
    assert_eq!(
        second_handshake(without, false).await,
        Some(HandshakeKind::Full)
    );
}

/// Connection configurations from a grant always perform full handshakes,
/// including repeated connections from the same configuration.
#[tokio::test]
async fn connection_configs_from_one_grant_share_no_sessions() {
    use rustls::HandshakeKind;
    let pki = Pki::new();
    let trust = policy(
        &pki.catalog(),
        &[("cluster.internal", Some(select(Some("add"), None)))],
    )
    .unwrap()
    .unwrap()
    .for_server_name("cluster.internal")
    .unwrap();
    let server = pki.server_config(false);
    let first = Arc::new(trust.connection_config());
    let second = Arc::new(trust.connection_config());
    let kinds = [
        connect_once(Arc::clone(&first), Arc::clone(&server))
            .await
            .unwrap(),
        connect_once(Arc::clone(&first), Arc::clone(&server))
            .await
            .unwrap(),
        connect_once(second, server).await.unwrap(),
    ];
    assert_eq!(
        kinds,
        [
            Some(HandshakeKind::Full),
            Some(HandshakeKind::Full),
            Some(HandshakeKind::Full)
        ]
    );
}

/// A configuration built while its identity had lapsed still never resumes:
/// once the credential is renewed and lapses again, a server requiring mTLS
/// must see a full handshake with no certificate, not a resumed session
/// carrying the old authentication.
#[tokio::test]
async fn a_lapse_while_building_does_not_turn_resumption_on() {
    use rustls::HandshakeKind;
    let pki = Pki::new();
    let identity = RotatingClientIdentity::load(&pki.identities()["client"].identity()).unwrap();
    identity.set_lapsed(true);
    let mut roots = rustls::RootCertStore::empty();
    roots.add(pki.ca_der.clone()).unwrap();
    let base = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_cert_resolver(Arc::clone(&identity) as _);
    let config = Arc::new(crate::host::http_client::without_resumption(&base));
    let server = pki.server_config(true);

    identity.set_lapsed(false);
    for _ in 0..2 {
        assert_eq!(
            connect_once(Arc::clone(&config), Arc::clone(&server))
                .await
                .unwrap(),
            Some(HandshakeKind::Full)
        );
    }
    identity.set_lapsed(true);
    assert!(connect_once(config, server).await.is_err());
}

/// A grant's identity that has lapsed refuses the connection outright, even to
/// a server that would accept one presenting nothing, and a renewed one
/// connects again without rebuilding anything.
#[tokio::test]
async fn a_lapsed_granted_identity_refuses_the_connection() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let config = config_for(&catalog, select(Some("add"), Some("client")));
    let identity = Arc::clone(&catalog.identities["client"]);
    let lenient = pki.server_config(false);

    identity.set_lapsed(true);
    let err = connect_once(Arc::clone(&config), Arc::clone(&lenient))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("identity 'client' has expired"), "{err}");

    identity.set_lapsed(false);
    connect_once(Arc::clone(&config), lenient).await.unwrap();
    connect_once(config, pki.server_config(true)).await.unwrap();
}

/// One connection through `client` to `server`, echoing a line and reading to
/// the end so any session ticket is received; returns how it was established.
async fn connect_once(
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
) -> std::io::Result<Option<rustls::HandshakeKind>> {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let mut tls = tokio_rustls::TlsAcceptor::from(server)
            .accept(server_io)
            .await?;
        let mut buf = [0u8; 5];
        tls.read_exact(&mut buf).await?;
        tls.write_all(&buf).await?;
        tls.shutdown().await
    });
    let name = rustls::pki_types::ServerName::try_from("cluster.internal").unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(client)
        .connect(name, client_io)
        .await?;
    tls.write_all(b"PING\n").await?;
    let mut buf = Vec::new();
    tls.read_to_end(&mut buf).await?;
    let kind = tls.get_ref().1.handshake_kind();
    server_task.await.unwrap()?;
    Ok(kind)
}

#[tokio::test]
async fn add_trusts_the_private_ca_beside_public_roots() {
    let pki = Pki::new();
    let config = config_for(&pki.catalog(), select(Some("add"), None));
    handshake(config, pki.server_config(false)).await.unwrap();
}

#[tokio::test]
async fn replace_trusts_only_the_private_ca() {
    let pki = Pki::new();
    let config = config_for(&pki.catalog(), select(Some("replace"), None));
    handshake(config, pki.server_config(false)).await.unwrap();
}

#[tokio::test]
async fn the_default_roots_refuse_a_private_ca() {
    let pki = Pki::new();
    let config = config_for(&pki.catalog(), TlsGrant::default());
    let err = handshake(config, pki.server_config(false))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("UnknownIssuer"), "got: {err}");
}

#[tokio::test]
async fn a_selected_identity_satisfies_mtls() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let with_identity = config_for(&catalog, select(Some("add"), Some("client")));
    handshake(with_identity, pki.server_config(true))
        .await
        .unwrap();

    let without = config_for(&catalog, select(Some("add"), None));
    assert!(handshake(without, pki.server_config(true)).await.is_err());
}

#[test]
fn no_tls_block_declares_no_policy() {
    let pki = Pki::new();
    assert!(
        policy(&pki.catalog(), &[("*", None), ("a.example", None)])
            .unwrap()
            .is_none()
    );
}

/// An identity granted to one endpoint is not presented to another endpoint
/// of the same host that the plugin may also reach.
#[test]
fn a_tls_block_covers_only_the_endpoint_it_grants() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let private = select(Some("add"), Some("client"));
    let policy = policy(
        &catalog,
        &[
            ("tls://shared.internal:4222", Some(private.clone())),
            ("https://shared.internal:8443", None),
        ],
    )
    .unwrap()
    .unwrap();
    let at = |host, port, scheme| policy.for_endpoint(host, port, &[scheme]).unwrap();
    assert_eq!(
        at("shared.internal", 4222, "tls").unwrap().grant(),
        &private
    );
    assert!(at("SHARED.internal.", 4222, "TLS").is_some());
    assert!(at("shared.internal", 8443, "https").is_none());
    assert!(at("shared.internal", 4222, "https").is_none());
    assert!(policy.declares_tls_at("shared.internal", 4222));
    assert!(!policy.declares_tls_at("shared.internal", 8443));
    assert!(policy.for_server_name("shared.internal").is_none());
}

/// URL parsing drops a written default port, so a scheme-pinned entry means
/// that scheme's default port rather than every port.
#[test]
fn a_default_port_is_pinned_whether_written_or_not() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let private = select(Some("add"), None);
    for entry in [
        "https://cluster.internal:443",
        "https://cluster.internal",
        "https://*.corp.internal",
    ] {
        let policy = policy(&catalog, &[(entry, Some(private.clone()))])
            .unwrap()
            .unwrap();
        let host = if entry.contains('*') {
            "api.corp.internal"
        } else {
            "cluster.internal"
        };
        let at = |port| policy.for_endpoint(host, port, &["https"]).unwrap();
        assert!(at(443).is_some(), "{entry}");
        assert!(at(8443).is_none(), "{entry}");
    }
    // A scheme with no default port still grants every port.
    let any_port = policy(&catalog, &[("tls://cluster.internal", Some(private))])
        .unwrap()
        .unwrap();
    assert!(
        any_port
            .for_endpoint("cluster.internal", 4222, &["tls"])
            .unwrap()
            .is_some()
    );
}

/// A lookup names its protocol's schemes: an entry for another protocol on the
/// same port never applies, and two of the protocol's own aliases that
/// disagree are refused rather than chosen by declaration order.
#[test]
fn a_lookup_applies_only_its_protocols_schemes() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let https_only = policy(
        &catalog,
        &[(
            "https://broker.internal:8443",
            Some(select(Some("add"), Some("client"))),
        )],
    )
    .unwrap()
    .unwrap();
    assert!(
        https_only
            .for_endpoint("broker.internal", 8443, &["nats", "tls"])
            .unwrap()
            .is_none()
    );

    let one = select(Some("add"), None);
    let aliases = policy(
        &catalog,
        &[
            ("nats://broker.internal:4222", Some(one.clone())),
            ("tls://broker.internal:4222", Some(one.clone())),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        aliases
            .for_endpoint("broker.internal", 4222, &["nats", "tls"])
            .unwrap()
            .unwrap()
            .grant(),
        &one
    );

    for order in [false, true] {
        let mut entries = vec![
            ("nats://broker.internal:4222", Some(one.clone())),
            (
                "tls://broker.internal:4222",
                Some(select(Some("replace"), Some("client"))),
            ),
        ];
        if order {
            entries.reverse();
        }
        let err = policy(&catalog, &entries)
            .unwrap()
            .unwrap()
            .for_endpoint("broker.internal", 4222, &["nats", "tls"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("both grant this endpoint"), "{err}");
    }
}

#[test]
fn two_services_behind_one_name_select_their_own_tls() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let db = select(Some("add"), Some("client"));
    let admin = select(Some("replace"), None);
    let policy = policy(
        &catalog,
        &[
            ("db.internal:5432", Some(db.clone())),
            ("db.internal:8443", Some(admin.clone())),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        policy
            .for_endpoint("db.internal", 5432, &["tcp"])
            .unwrap()
            .unwrap()
            .grant(),
        &db
    );
    assert_eq!(
        policy
            .for_endpoint("db.internal", 8443, &["https"])
            .unwrap()
            .unwrap()
            .grant(),
        &admin
    );
    assert!(
        policy
            .for_endpoint("db.internal", 9000, &["tcp"])
            .unwrap()
            .is_none()
    );
}

/// A client that knows only the server name gets an entry granting the whole
/// host, never one pinned to a port it cannot see.
#[test]
fn only_a_host_wide_entry_answers_by_server_name() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let host_wide = select(Some("add"), None);
    let pinned = select(Some("replace"), Some("client"));
    let policy = policy(
        &catalog,
        &[
            ("cluster.internal", Some(host_wide.clone())),
            ("cluster.internal:11207", Some(pinned.clone())),
            ("tls://cluster.internal", Some(pinned.clone())),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        policy.for_server_name("CLUSTER.internal.").unwrap().grant(),
        &host_wide
    );
    assert_eq!(
        policy
            .for_endpoint("cluster.internal", 11207, &["tcp"])
            .unwrap()
            .unwrap()
            .grant(),
        &pinned
    );
    assert_eq!(
        policy
            .for_endpoint("cluster.internal", 18091, &["tls"])
            .unwrap()
            .unwrap()
            .grant(),
        &pinned
    );
    assert_eq!(
        policy
            .for_endpoint("cluster.internal", 18091, &["https"])
            .unwrap()
            .unwrap()
            .grant(),
        &host_wide
    );
    assert!(policy.for_server_name("other.internal").is_none());
}

#[test]
fn the_most_specific_tls_entry_wins() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let public = TlsGrant::default();
    let private = select(Some("add"), Some("client"));
    let replace = select(Some("replace"), None);
    let policy = policy(
        &catalog,
        &[
            ("*", Some(public.clone())),
            ("*.corp.internal", Some(replace.clone())),
            ("cluster.internal", Some(private.clone())),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        policy.for_server_name("cluster.internal").unwrap().grant(),
        &private
    );
    assert_eq!(
        policy
            .for_server_name("other.corp.internal")
            .unwrap()
            .grant(),
        &replace
    );
    assert_eq!(
        policy.for_server_name("api.example.com").unwrap().grant(),
        &public
    );
}

#[test]
fn one_scope_with_different_tls_is_refused() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    for (a, b) in [
        ("cluster.internal", "CLUSTER.internal"),
        ("cluster.internal:11207", "cluster.internal:11207"),
        ("tls://cluster.internal:4222", "TLS://cluster.internal:4222"),
        ("10.0.0.5:4222", "[::ffff:10.0.0.5]:4222"),
        ("*.corp.internal.", "*.corp.internal"),
    ] {
        let err = policy(
            &catalog,
            &[
                (a, Some(TlsGrant::default())),
                (b, Some(select(Some("add"), None))),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("same host, port and scheme"),
            "{a} / {b}: {err}"
        );
    }
    for (a, b) in [
        ("cluster.internal:11207", "cluster.internal:18091"),
        ("tls://cluster.internal:4222", "cluster.internal"),
        ("*.corp.internal:1", "*.corp.internal:2"),
    ] {
        policy(
            &catalog,
            &[
                (a, Some(TlsGrant::default())),
                (b, Some(select(Some("add"), None))),
            ],
        )
        .unwrap()
        .unwrap();
    }
}

#[test]
fn wildcard_tls_names_ignore_the_trailing_dot() {
    let pki = Pki::new();
    let policy = policy(
        &pki.catalog(),
        &[("*.internal.", Some(TlsGrant::default()))],
    )
    .unwrap()
    .unwrap();
    for name in ["cluster.internal", "CLUSTER.internal."] {
        assert!(policy.for_server_name(name).is_some(), "{name}");
    }
    assert!(policy.for_server_name("internal").is_none());
    assert!(policy.for_server_name("notinternal").is_none());
}

#[test]
fn an_address_is_matched_as_an_address() {
    let pki = Pki::new();
    let policy = policy(
        &pki.catalog(),
        &[
            ("10.0.0.5:4222", Some(TlsGrant::default())),
            ("10.0.0.7", Some(TlsGrant::default())),
        ],
    )
    .unwrap()
    .unwrap();
    assert!(
        policy
            .for_endpoint("[::ffff:10.0.0.5]", 4222, &["tcp"])
            .unwrap()
            .is_some()
    );
    assert!(
        policy
            .for_endpoint("10.0.0.6", 4222, &["tcp"])
            .unwrap()
            .is_none()
    );
    assert!(policy.for_server_name("::ffff:10.0.0.7").is_some());
    assert!(policy.for_server_name("10.0.0.5").is_none());
}

#[test]
fn the_order_entries_are_written_in_does_not_change_the_declaration() {
    let pki = Pki::new();
    let catalog = pki.catalog();
    let entries = [
        ("cluster.internal", Some(select(Some("add"), None))),
        ("*.example", Some(TlsGrant::default())),
    ];
    let forward = policy(&catalog, &entries).unwrap().unwrap();
    let mut reversed = entries.clone();
    reversed.reverse();
    let backward = policy(&catalog, &reversed).unwrap().unwrap();
    assert!(forward.same_declaration(&backward));

    // Two ports of one host, written either way round, are one declaration.
    let ports = [
        ("cluster.internal:5432", Some(TlsGrant::default())),
        ("cluster.internal:8080", Some(TlsGrant::default())),
    ];
    let mut swapped = ports.clone();
    swapped.reverse();
    assert!(
        policy(&catalog, &ports)
            .unwrap()
            .unwrap()
            .same_declaration(&policy(&catalog, &swapped).unwrap().unwrap())
    );

    // The same names resolved against another catalog are other material.
    let elsewhere = policy(&pki.catalog(), &entries).unwrap().unwrap();
    assert!(!forward.same_declaration(&elsewhere));

    let changed = policy(
        &catalog,
        &[
            ("cluster.internal", Some(select(Some("replace"), None))),
            ("*.example", Some(TlsGrant::default())),
        ],
    )
    .unwrap()
    .unwrap();
    assert!(!forward.same_declaration(&changed));
}

#[tokio::test]
async fn failed_catalog_load_aborts_started_refresh_tasks() {
    let pki = Pki::new();
    let runtime = tokio::runtime::Handle::current();
    let baseline = runtime.metrics().num_alive_tasks();
    for missing_cert in [true, false] {
        let mut identities = pki.identities();
        let first = identities.get_mut("client").unwrap();
        first.refresh = Some(Duration::from_secs(30));
        let mut bad = first.clone();
        if missing_cert {
            bad.cert = pki.path("missing.crt");
        } else {
            bad.refresh = Some(Duration::ZERO);
        }
        identities.insert("z-bad".into(), bad);
        assert!(TlsCatalog::load(&BTreeMap::new(), &identities).is_err());
        tokio::task::yield_now().await;
        assert_eq!(runtime.metrics().num_alive_tasks(), baseline);
    }
}

#[tokio::test]
async fn dropping_catalog_aborts_refresh_tasks() {
    let pki = Pki::new();
    let runtime = tokio::runtime::Handle::current();
    let baseline = runtime.metrics().num_alive_tasks();
    let mut identities = pki.identities();
    identities.get_mut("client").unwrap().refresh = Some(Duration::from_secs(30));
    let catalog = TlsCatalog::load(&BTreeMap::new(), &identities).unwrap();
    assert_eq!(runtime.metrics().num_alive_tasks(), baseline + 1);
    drop(catalog);
    tokio::task::yield_now().await;
    assert_eq!(runtime.metrics().num_alive_tasks(), baseline);
}

#[test]
fn required_tls_is_explicit_and_survives_serialization() {
    let entry: PluginAllowedHost =
        serde_json::from_str(r#"{"host":"api.internal","tls":{"required":true}}"#).unwrap();
    let decoded: PluginAllowedHost =
        serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
    let catalog = TlsCatalog::empty().unwrap();
    let policy = PluginTlsPolicy::from_grants(&[decoded], &catalog)
        .unwrap()
        .unwrap();
    assert!(policy.requires_tls());
    assert!(
        !PluginTlsPolicy::from_grants(
            &[PluginAllowedHost {
                host: "*".parse().unwrap(),
                tls: Some(TlsGrant::default())
            }],
            &catalog
        )
        .unwrap()
        .unwrap()
        .requires_tls()
    );
}

/// Every spelling of one endpoint reaches the grant, trust and address checks
/// in one form, so no spelling can match a different entry than another.
#[cfg(all(feature = "host-component-plugins", feature = "oci"))]
#[test]
fn a_dial_target_is_canonical_however_it_is_spelled() {
    let target = |name| {
        let (_, host, uri) = super::dial_target(name, 8443).unwrap();
        (host, uri.to_string())
    };
    for spelling in ["127.0.0.1", "0x7f.1", "0177.0.0.1"] {
        assert_eq!(
            target(spelling),
            ("127.0.0.1".to_string(), "tls://127.0.0.1:8443/".to_string()),
            "{spelling}"
        );
    }
    for mapped in ["::ffff:10.0.0.5", "[::ffff:10.0.0.5]"] {
        assert_eq!(
            target(mapped),
            ("10.0.0.5".to_string(), "tls://10.0.0.5:8443/".to_string()),
            "{mapped}"
        );
    }
    assert_eq!(
        target("::1"),
        ("::1".to_string(), "tls://[::1]:8443/".to_string())
    );
    assert_eq!(
        target("BÜCHER.example"),
        (
            "xn--bcher-kva.example".to_string(),
            "tls://xn--bcher-kva.example:8443/".to_string()
        )
    );
    for bad in ["", "a/b", "host:1", "[::1]x", "tls://host"] {
        assert!(super::dial_target(bad, 8443).is_err(), "{bad:?}");
    }
    assert!(super::dial_target("host", 0).is_err());
}

#[cfg(all(feature = "host-component-plugins", feature = "oci"))]
#[test]
fn dialer_tls_checks_resolved_addresses_and_host_owned_ports() {
    use crate::host::{
        allowed_loopback::AllowedLoopbackPort,
        declared_port::Protocol,
        ports::{PortOwner, PortTable},
    };
    let table = PortTable::new();
    let _reservation = table
        .reserve(
            Protocol::Tcp,
            "127.0.0.1:443".parse().unwrap(),
            PortOwner::Host("test".into()),
        )
        .unwrap();
    let network = PluginNetwork {
        sockets: Arc::new(crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: Arc::from([
                AllowedLoopbackPort::tcp(443),
                AllowedLoopbackPort::tcp(8443),
            ]),
            host_owned_ports: Some(table),
            ..Default::default()
        }),
        names: Arc::from([]),
    };
    for addr in [
        "127.0.0.1:443",
        "[::ffff:127.0.0.1]:443",
        "127.0.0.1:444",
        "169.254.169.254:80",
    ] {
        assert!(
            network.check_address(addr.parse().unwrap()).is_err(),
            "{addr}"
        );
    }
    assert!(
        network
            .check_address("127.0.0.1:8443".parse().unwrap())
            .is_ok()
    );
    assert!(
        network
            .check_address("93.184.216.34:443".parse().unwrap())
            .is_ok()
    );

    // A refused address does not stop the dial: the permitted ones after it
    // are still tried, in the resolver's order.
    let addrs = |list: &[&str]| -> Vec<std::net::SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    };
    let (permitted, refused) = network.permitted_addresses(
        addrs(&[
            "[::1]:444",
            "127.0.0.1:8443",
            "169.254.169.254:8443",
            "93.184.216.34:8443",
        ]),
        true,
    );
    assert_eq!(permitted, addrs(&["127.0.0.1:8443", "93.184.216.34:8443"]));
    assert!(refused.is_some());
    // External hostnames must never rebind to host loopback even when loopback
    // ports are granted.
    let (permitted, refused) =
        network.permitted_addresses(addrs(&["127.0.0.1:8443", "93.184.216.34:8443"]), false);
    assert_eq!(permitted, addrs(&["93.184.216.34:8443"]));
    assert!(
        format!("{:#}", refused.unwrap()).contains("host loopback"),
        "expected loopback rebinding denial"
    );
    // With nothing permitted, the dial reports why the last one was refused.
    let (permitted, refused) =
        network.permitted_addresses(addrs(&["127.0.0.1:444", "169.254.169.254:443"]), true);
    assert!(permitted.is_empty());
    let refused = format!("{:#}", refused.unwrap());
    assert!(
        refused.contains("169.254.169.254:443") && refused.contains("denied address range"),
        "{refused}"
    );
}

#[test]
fn plugin_network_blocks_host_owned_ports_on_aliases_and_non_loopback() {
    use crate::host::allowed_loopback::AllowedLoopbackPort;
    use crate::host::declared_port::Protocol;
    use crate::host::egress_policy::EgressAddressPolicy;
    use crate::host::ports::{PortOwner, PortTable};
    use crate::sockets::policy::{GuestKind, SocketPolicy};

    let ports = PortTable::new();
    let _loopback_port = ports
        .reserve(
            Protocol::Tcp,
            "127.0.0.1:8443".parse().unwrap(),
            PortOwner::Host(Arc::from("host-loopback")),
        )
        .unwrap();
    let _lan_port = ports
        .reserve(
            Protocol::Tcp,
            "10.0.0.5:9443".parse().unwrap(),
            PortOwner::Host(Arc::from("host-lan")),
        )
        .unwrap();

    let mut sockets = SocketPolicy::for_kind(GuestKind::Component);
    sockets.host_loopback_enabled = true;
    sockets.host_loopback = Arc::from([AllowedLoopbackPort::tcp(8443)]);
    sockets.host_owned_ports = Some(ports);
    sockets.egress_addrs = EgressAddressPolicy {
        deny_special: false,
        allow_private: true,
    };
    let network = PluginNetwork {
        sockets: Arc::new(sockets),
        names: Arc::from([]),
    };

    for addr in [
        "127.0.0.1:8443",
        "127.0.0.2:8443",
        "[::1]:8443",
        "10.0.0.5:9443",
    ] {
        let err = network.check_address(addr.parse().unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("host-owned port"),
            "{addr}: {err:#}"
        );
    }
    assert!(
        network
            .check_address("10.0.0.5:9444".parse().unwrap())
            .is_ok()
    );
}

/// Every request is decided at dispatch, so a request over a pooled connection
/// opened before its identity expired is refused all the same, and one after
/// renewal is not.
#[test]
fn a_request_is_refused_at_dispatch_while_its_identity_has_expired() {
    use crate::host::http_client::{CallerTlsPolicy as _, TlsRequest, TlsSelection};
    let pki = Pki::new();
    let catalog = pki.catalog();
    let policy = policy(
        &catalog,
        &[(
            "https://cluster.internal",
            Some(select(Some("add"), Some("client"))),
        )],
    )
    .unwrap()
    .unwrap();
    let uri: http::Uri = "https://cluster.internal/v1".parse().unwrap();
    let upper_uri: http::Uri = "HTTPS://cluster.internal/v1".parse().unwrap();
    let decide = || policy.select(&TlsRequest::new("plugin", &uri));
    let decide_upper = || policy.select(&TlsRequest::new("plugin", &upper_uri));
    let identity = Arc::clone(&catalog.identities["client"]);

    assert!(matches!(decide(), TlsSelection::Selected { .. }));
    assert!(matches!(decide_upper(), TlsSelection::Selected { .. }));
    identity.set_lapsed(true);
    for selection in [decide(), decide_upper()] {
        match selection {
            TlsSelection::Refused(reason) => {
                assert!(reason.contains("identity 'client' has expired"), "{reason}");
            }
            _ => panic!("a request whose identity has expired must be refused"),
        }
    }
    identity.set_lapsed(false);
    assert!(matches!(decide(), TlsSelection::Selected { .. }));
    assert!(matches!(decide_upper(), TlsSelection::Selected { .. }));
}

#[test]
fn the_policy_selects_per_destination_and_enforces_required() {
    use crate::host::http_client::{CallerTlsPolicy as _, TlsRequest, TlsSelection};
    let pki = Pki::new();
    let catalog = pki.catalog();
    let pick = |policy: &PluginTlsPolicy, uri: &str| {
        policy.select(&TlsRequest::new("plugin", &uri.parse().unwrap()))
    };

    let optional = policy(
        &catalog,
        &[("cluster.internal", Some(select(Some("add"), None)))],
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        pick(&optional, "https://cluster.internal/"),
        TlsSelection::Selected { .. }
    ));
    for other in ["https://other.example/", "http://other.example/"] {
        assert!(
            matches!(pick(&optional, other), TlsSelection::WithoutIdentity),
            "{other}"
        );
    }
    // A mistyped scheme to a host the grant says is TLS is refused, not sent
    // in plaintext.
    assert!(matches!(
        pick(&optional, "http://cluster.internal/"),
        TlsSelection::Refused(_)
    ));

    // An identity granted to one endpoint reaches no other, and nothing falls
    // back to the host's own client identity.
    let pinned = policy(
        &catalog,
        &[
            (
                "https://api.internal:8443",
                Some(select(Some("add"), Some("client"))),
            ),
            ("https://api.internal:9443", None),
            ("https://other.internal", None),
        ],
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        pick(&pinned, "https://api.internal:8443/v1"),
        TlsSelection::Selected { .. }
    ));
    for ungranted in ["https://api.internal:9443/", "https://other.internal/"] {
        assert!(
            matches!(pick(&pinned, ungranted), TlsSelection::WithoutIdentity),
            "{ungranted}"
        );
    }
    // The plaintext check ignores the scheme the grant pins, not its port.
    assert!(matches!(
        pick(&pinned, "http://api.internal:8443/"),
        TlsSelection::Refused(_)
    ));
    assert!(matches!(
        pick(&pinned, "http://api.internal:9443/"),
        TlsSelection::WithoutIdentity
    ));

    // `https://x:443` parses as `https://x`, and both mean port 443 only.
    let default_port = policy(
        &catalog,
        &[(
            "https://api.internal:443",
            Some(select(Some("add"), Some("client"))),
        )],
    )
    .unwrap()
    .unwrap();
    for granted in ["https://api.internal/", "https://api.internal:443/"] {
        assert!(
            matches!(pick(&default_port, granted), TlsSelection::Selected { .. }),
            "{granted}"
        );
    }
    assert!(matches!(
        pick(&default_port, "https://api.internal:8443/"),
        TlsSelection::WithoutIdentity
    ));

    let required = TlsGrant {
        required: true,
        ..select(Some("add"), None)
    };
    let required = policy(&catalog, &[("cluster.internal", Some(required))])
        .unwrap()
        .unwrap();
    assert!(matches!(
        pick(&required, "https://cluster.internal/"),
        TlsSelection::Selected { .. }
    ));
    for refused in ["http://cluster.internal/", "https://other.example/"] {
        assert!(
            matches!(pick(&required, refused), TlsSelection::Refused(_)),
            "{refused}"
        );
    }
}

/// `required` on `*` names no material, so it is allowed: it requires TLS
/// everywhere with the platform's roots.
#[test]
fn required_on_star_is_allowed() {
    let pki = Pki::new();
    let grant = TlsGrant {
        required: true,
        ..Default::default()
    };
    assert!(
        policy(&pki.catalog(), &[("*", Some(grant))])
            .unwrap()
            .unwrap()
            .requires_tls()
    );
}

#[test]
fn caller_identity_requires_exact_host_and_rejects_static_material() {
    use crate::host::http_client::{CallerTlsPolicy as _, TlsRequest, TlsSelection};
    let pki = Pki::new();
    let catalog = pki.catalog();
    let caller = TlsGrant::default().with_caller_identity(true);

    for bad_host in ["*", "*.corp.internal"] {
        assert!(
            policy(&catalog, &[(bad_host, Some(caller.clone()))]).is_err(),
            "{bad_host}"
        );
    }
    assert!(
        policy(
            &catalog,
            &[(
                "https://api.internal:443",
                Some(caller.clone().with_identity("client")),
            )],
        )
        .is_err()
    );
    assert!(
        policy(
            &catalog,
            &[(
                "https://api.internal:443",
                Some(caller.clone().with_trust("add")),
            )],
        )
        .is_err()
    );

    let ok = policy(&catalog, &[("https://api.internal:443", Some(caller))])
        .unwrap()
        .unwrap();
    assert!(ok.has_caller_identity());
    let https_uri: http::Uri = "https://api.internal/v1".parse().unwrap();
    let http_uri: http::Uri = "http://api.internal/v1".parse().unwrap();
    assert!(ok.uses_caller_identity_for_http(&https_uri));
    assert!(!ok.uses_caller_identity_for_http(&http_uri));
    // Fallback CallerTlsPolicy::select fails closed so unattested HTTP paths
    // cannot reach a callerIdentity endpoint.
    assert!(matches!(
        ok.select(&TlsRequest::new("plugin", &https_uri)),
        TlsSelection::Refused(_)
    ));
}
