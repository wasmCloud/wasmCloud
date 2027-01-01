use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::federation::{CALLER, bundle, ca, later, svid};
use super::*;
use crate::host::ingress_identity::{IngressConnection, PEER_ID_HEADER, accept, admit, unserved};
use crate::host::trust_bundle::{SpiffePeer, TrustDomain};

const PEER_CALLER: &str = "spiffe://peer.test/wi/caller";
const OTHER_CALLER: &str = "spiffe://other.test/wi/caller";

fn domains(names: &[&str]) -> Vec<TrustDomain> {
    names.iter().map(|n| TrustDomain::new(n).unwrap()).collect()
}

fn jwt_svid(key: &EcdsaKeyPair, sub: &str, aud: &str) -> String {
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let exp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 60;
    let signing = format!(
        "{}.{}",
        enc.encode(r#"{"alg":"ES256","kid":"k1"}"#),
        enc.encode(serde_json::json!({ "sub": sub, "aud": aud, "exp": exp }).to_string())
    );
    let signature = key
        .sign(&aws_lc_rs::rand::SystemRandom::new(), signing.as_bytes())
        .unwrap();
    format!("{signing}.{}", enc.encode(signature.as_ref()))
}

/// The peer `admit` passes to `workload_id`, if any.
fn peer(connection: &IngressConnection, workload_id: &str, bearer: Option<&str>) -> Option<String> {
    let mut headers = hyper::HeaderMap::new();
    if let Some(token) = bearer {
        headers.insert(
            hyper::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
    }
    admit(connection, workload_id, &mut headers).unwrap();
    headers
        .get(PEER_ID_HEADER)
        .map(|v| v.to_str().unwrap().to_string())
}

struct Listener {
    port: u16,
    connections: tokio::sync::mpsc::UnboundedReceiver<Option<Arc<IngressConnection>>>,
}

async fn listen(credentials: &WorkloadCredentials) -> Listener {
    let default = {
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["default.test".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap()
    };
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(default));
    let slot: crate::host::ingress_identity::IdentitySlot = Arc::default();
    let _ = slot.set(credentials.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted, connections) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let (acceptor, slot, accepted) = (acceptor.clone(), slot.clone(), accepted.clone());
            tokio::spawn(async move {
                match accept(&acceptor, false, &slot, tcp).await {
                    Ok((mut tls, connection)) => {
                        let _ = accepted.send(connection);
                        let mut byte = [0u8; 1];
                        let _ = tls.read(&mut byte).await;
                    }
                    Err(_) => {
                        let _ = accepted.send(None);
                    }
                }
            });
        }
    });
    Listener { port, connections }
}

impl Listener {
    /// Connect as `cert` to `svc.test`, and the server's side of the
    /// connection when the handshake succeeded on both ends.
    async fn dial(
        &mut self,
        credentials: &WorkloadCredentials,
        cert: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
    ) -> Option<Arc<IngressConnection>> {
        let builder = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(
                credentials
                    .trust_bundles()
                    .server_verifier(SpiffePeer::parse(SPIFFE_ID).unwrap()),
            );
        let config = Arc::new(match cert {
            Some((chain, key)) => builder.with_client_auth_cert(chain, key).unwrap(),
            None => builder.with_no_client_auth(),
        });
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .unwrap();
        let client = tokio_rustls::TlsConnector::from(config)
            .connect("svc.test".try_into().unwrap(), stream)
            .await;
        if let Ok(mut tls) = client {
            let _ = tls.write_all(b"x").await;
            tokio::spawn(async move {
                let mut byte = [0u8; 1];
                let _ = tls.read(&mut byte).await;
            });
        }
        self.connections.recv().await.unwrap()
    }
}

#[tokio::test]
async fn ingress_accepts_only_the_peer_trust_domains_the_grant_lists() {
    let issuer = FakeIssuer::new(Duration::from_secs(3600));
    let credentials = store(Arc::clone(&issuer));
    credentials
        .bind(
            "w1",
            grant(vec![], &[])
                .with_ingress_hosts(vec!["svc.test".into()])
                .with_peer_trust_domains(domains(&["peer.test"])),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.ingress_svid("svc.test").is_some()).await;

    let (peer_ca, peer_der) = ca();
    let (other_ca, other_der) = ca();
    let keys: Vec<_> = (0..3)
        .map(|_| EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap())
        .collect();
    credentials
        .trust_bundles()
        .replace(
            [
                bundle("acme.test", &issuer.ca_der, Some(&keys[0])),
                bundle("peer.test", &peer_der, Some(&keys[1])),
                bundle("other.test", &other_der, Some(&keys[2])),
            ],
            later(),
        )
        .unwrap();
    let mut listener = listen(&credentials).await;

    let local = listener
        .dial(&credentials, Some(svid(&issuer.ca, CALLER)))
        .await
        .expect("the host's own trust domain is always accepted");
    assert_eq!(peer(&local, "w1", None).as_deref(), Some(CALLER));
    let listed = listener
        .dial(&credentials, Some(svid(&peer_ca, PEER_CALLER)))
        .await
        .expect("a listed peer is accepted");
    assert_eq!(peer(&listed, "w1", None).as_deref(), Some(PEER_CALLER));
    assert!(
        listener
            .dial(&credentials, Some(svid(&other_ca, OTHER_CALLER)))
            .await
            .is_none(),
        "an unlisted peer's certificate fails the handshake despite its bundle"
    );

    let anonymous = listener.dial(&credentials, None).await.unwrap();
    let other_token = jwt_svid(&keys[2], OTHER_CALLER, SPIFFE_ID);
    assert_eq!(peer(&anonymous, "w1", Some(&other_token)), None);
    let peer_token = jwt_svid(&keys[1], PEER_CALLER, SPIFFE_ID);
    assert_eq!(
        peer(&anonymous, "w1", Some(&peer_token)).as_deref(),
        Some(PEER_CALLER)
    );

    let mut widened = grant(vec![], &[])
        .with_ingress_hosts(vec!["svc.test".into()])
        .with_peer_trust_domains(domains(&["peer.test", "other.test"]));
    widened.scheduling_lease = SchedulingLease::new(
        b"renewed".to_vec(),
        SystemTime::now() + Duration::from_secs(900),
    );
    credentials.renew_grant("w1", widened).unwrap();
    assert_eq!(
        peer(&anonymous, "w1", Some(&other_token)).as_deref(),
        Some(OTHER_CALLER),
        "a renewal that adds a peer accepts it at once"
    );
    let other = listener
        .dial(&credentials, Some(svid(&other_ca, OTHER_CALLER)))
        .await
        .expect("a newly listed peer completes the handshake");
    assert_eq!(peer(&other, "w1", None).as_deref(), Some(OTHER_CALLER));

    let mut narrowed = grant(vec![], &[])
        .with_ingress_hosts(vec!["svc.test".into()])
        .with_peer_trust_domains(domains(&["other.test"]));
    narrowed.scheduling_lease = SchedulingLease::new(
        b"narrowed".to_vec(),
        SystemTime::now() + Duration::from_secs(1000),
    );
    credentials.renew_grant("w1", narrowed).unwrap();
    assert_eq!(
        peer(&listed, "w1", None),
        None,
        "a dropped peer is not passed on even over a connection it already holds"
    );
    assert!(
        listener
            .dial(&credentials, Some(svid(&peer_ca, PEER_CALLER)))
            .await
            .is_none(),
        "a dropped peer fails its next handshake"
    );
    assert_eq!(peer(&other, "w1", None).as_deref(), Some(OTHER_CALLER));
    credentials.release_all();
}

#[tokio::test]
async fn a_grant_without_peer_trust_domains_accepts_every_held_bundle() {
    let issuer = FakeIssuer::new(Duration::from_secs(3600));
    let credentials = store(Arc::clone(&issuer));
    credentials
        .bind(
            "w1",
            grant(vec![], &[]).with_ingress_hosts(vec!["svc.test".into()]),
        )
        .unwrap();
    credentials.admit("w1", &app()).unwrap();
    eventually(|| credentials.ingress_svid("svc.test").is_some()).await;
    let (other_ca, other_der) = ca();
    credentials
        .trust_bundles()
        .replace(
            [
                bundle("acme.test", &issuer.ca_der, None),
                bundle("other.test", &other_der, None),
            ],
            later(),
        )
        .unwrap();
    let mut listener = listen(&credentials).await;
    let other = listener
        .dial(&credentials, Some(svid(&other_ca, OTHER_CALLER)))
        .await
        .unwrap();
    assert_eq!(peer(&other, "w1", None).as_deref(), Some(OTHER_CALLER));
    credentials.release_all();
}

#[tokio::test]
async fn an_open_connection_carries_no_more_requests_for_a_dropped_ingress_host() {
    let issuer = FakeIssuer::new(Duration::from_secs(3600));
    let credentials = store(Arc::clone(&issuer));
    let destination = || MtlsDestination::new("127.0.0.1", 8443).unwrap();
    credentials
        .trust_bundles()
        .replace([bundle("acme.test", &issuer.ca_der, None)], later())
        .unwrap();
    for id in ["w1", "w2"] {
        credentials
            .bind(
                id,
                grant(vec![destination()], &[])
                    .with_identity_ref("i1".into())
                    .with_ingress_hosts(vec!["svc.test".into()]),
            )
            .unwrap();
        credentials.admit(id, &app()).unwrap();
        eventually(|| credentials.spiffe_id(id).is_some()).await;
    }
    let mut listener = listen(&credentials).await;
    let open = listener.dial(&credentials, None).await.unwrap();
    let request = |id: &str| admit(&open, id, &mut hyper::HeaderMap::new());
    let mut closes = Box::pin(unserved(
        Arc::new(std::sync::OnceLock::from(credentials.clone())),
        Arc::new(std::sync::OnceLock::from(Arc::clone(&open))),
    ));
    let stays_open = Duration::from_millis(50);
    let renew = |id: &str, destinations| {
        let mut renewed = grant(destinations, &[]).with_identity_ref("i1".into());
        renewed.scheduling_lease = SchedulingLease::new(
            b"renewed".to_vec(),
            SystemTime::now() + Duration::from_secs(900),
        );
        credentials.renew_grant(id, renewed).unwrap();
    };
    assert_eq!(request("w1"), Ok(()));
    assert!(tokio::time::timeout(stays_open, &mut closes).await.is_err());

    renew("w1", vec![destination()]);
    assert_eq!(request("w1"), Ok(()), "a replica still serves the name");
    assert!(tokio::time::timeout(stays_open, &mut closes).await.is_err());
    renew("w2", vec![destination()]);
    assert!(credentials.spiffe_id("w1").is_some(), "kept for egress");
    assert_eq!(request("w1"), Err(421));
    // The connection closes too, rather than finish what it is carrying.
    tokio::time::timeout(Duration::from_secs(5), &mut closes)
        .await
        .unwrap();

    // Without any use for an SVID, none is on its way to wait for.
    renew("w1", vec![]);
    assert_eq!(request("w1"), Err(421));
    credentials.release_all();
}

#[test]
fn accepted_peers_follow_the_grant() {
    let issuer = FakeIssuer::new(Duration::from_secs(60));
    let credentials = store(issuer);
    credentials.bind("open", grant(vec![], &[])).unwrap();
    credentials
        .bind(
            "local",
            grant(vec![], &[]).with_peer_trust_domains(Vec::new()),
        )
        .unwrap();
    credentials
        .bind(
            "peer",
            grant(vec![], &[]).with_peer_trust_domains(domains(&["peer.test"])),
        )
        .unwrap();
    for (workload, domain, accepted) in [
        ("open", "other.test", true),
        ("local", "acme.test", true),
        ("local", "peer.test", false),
        ("peer", "acme.test", true),
        ("peer", "peer.test", true),
        ("peer", "other.test", false),
        ("unbound", "acme.test", false),
    ] {
        assert_eq!(
            credentials.accepts_peer(workload, domain),
            accepted,
            "{workload} from {domain}"
        );
    }
}

#[tokio::test]
async fn a_peer_one_replica_accepts_completes_the_handshake_but_is_passed_only_to_it() {
    let issuer = FakeIssuer::new(Duration::from_secs(3600));
    let (peer_ca, peer_der) = ca();
    let (other_ca, other_der) = ca();
    let local_key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
    let local_token = jwt_svid(&local_key, CALLER, SPIFFE_ID);
    // Which replica's SVID is served follows map order, so try several stores.
    for _ in 0..8 {
        let credentials = store(Arc::clone(&issuer));
        for (id, peers) in [("old", vec![]), ("new", domains(&["peer.test"]))] {
            credentials
                .bind(
                    id,
                    grant(vec![], &[])
                        .with_identity_ref("i1".into())
                        .with_ingress_hosts(vec!["svc.test".into()])
                        .with_peer_trust_domains(peers),
                )
                .unwrap();
            credentials.admit(id, &app()).unwrap();
        }
        eventually(|| {
            ["old", "new"]
                .iter()
                .all(|id| credentials.spiffe_id(id).is_some())
        })
        .await;
        credentials
            .trust_bundles()
            .replace(
                [
                    bundle("acme.test", &issuer.ca_der, Some(&local_key)),
                    bundle("peer.test", &peer_der, None),
                    bundle("other.test", &other_der, None),
                ],
                later(),
            )
            .unwrap();
        let mut listener = listen(&credentials).await;
        let accepted = listener
            .dial(&credentials, Some(svid(&peer_ca, PEER_CALLER)))
            .await
            .expect("a peer some replica accepts completes the handshake");
        assert_eq!(peer(&accepted, "new", None).as_deref(), Some(PEER_CALLER));
        assert_eq!(peer(&accepted, "old", None), None);
        assert_eq!(
            peer(&accepted, "old", Some(&local_token)),
            None,
            "a connection whose client certificate is rejected does not fall back to a bearer token"
        );
        assert!(
            listener
                .dial(&credentials, Some(svid(&other_ca, OTHER_CALLER)))
                .await
                .is_none(),
            "a peer no replica accepts fails the handshake"
        );

        credentials.release("new");
        assert!(
            listener
                .dial(&credentials, Some(svid(&peer_ca, PEER_CALLER)))
                .await
                .is_none(),
            "a released replica's grant no longer counts"
        );
        credentials.release_all();
    }
}
