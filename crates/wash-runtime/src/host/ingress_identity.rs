//! Workload identity on HTTPS ingress.
//!
//! For a host name a workload's identity grant lists in `ingress_hosts`, the
//! ingress presents that workload's X.509-SVID, picked by SNI, and asks the
//! client for one of its own. A client certificate that is presented must be
//! an X.509-SVID that verifies against the host's trust bundles, or the
//! handshake fails; a client may present none. A request without one may
//! instead carry a JWT-SVID as a bearer token whose audience is the routed
//! workload's own SPIFFE ID. When the listener requires a client CA, every
//! connection must authenticate against that CA, including workload SNI.
//! The current trust bundle separately verifies a client’s SPIFFE identity.
//!
//! The verified caller reaches the guest in [`PEER_ID_HEADER`] and
//! [`PEER_SVID_HEADER`], which the ingress strips from every inbound request
//! first, and local dispatch from every co-located caller's. They
//! authenticate the caller and authorize nothing: what a peer may do is the
//! workload's decision.
//!
//! A client certificate is verified again for requests after its bundle
//! changes and at least every [`REVERIFY_EVERY`], so a connection outliving
//! its peer's bundle or certificate stops carrying the peer. A bearer
//! JWT-SVID is accepted for a workload that holds an X.509-SVID, since its
//! audience is that SVID's ID. Only request headers carry the peer; a guest
//! reading trailers must not trust them.
//!
//! A grant that lists peer trust domains narrows all of this to callers from
//! the host's own trust domain and those peers, even when the host holds
//! another domain's bundle for another workload. A caller from any other
//! domain reaches the guest with no peer. Its client certificate also fails
//! the handshake, unless the listener requires a client CA, which then alone
//! decides the handshake, or a replica of the same identity accepts it.

use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use hyper::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{DistinguishedName, ServerConfig};
use tokio::net::TcpStream;
use tokio_rustls::server::TlsStream;
use tracing::debug;

use crate::host::trust_bundle::{SpiffeId, SvidUsage, TrustBundle};
use crate::host::workload_identity::WorkloadCredentials;

/// The verified caller's SPIFFE ID.
pub const PEER_ID_HEADER: &str = "wasmcloud-peer-spiffe-id";
/// How the caller proved it: `x509` for a client certificate, `jwt` for a
/// bearer JWT-SVID, which anyone holding the token can replay to this
/// audience until it expires.
pub const PEER_SVID_HEADER: &str = "wasmcloud-peer-svid";

const PEER_ID_NAME: HeaderName = HeaderName::from_static(PEER_ID_HEADER);
const PEER_SVID_NAME: HeaderName = HeaderName::from_static(PEER_SVID_HEADER);

/// How long a client X.509-SVID's verification is reused while its bundle
/// is unchanged.
pub const REVERIFY_EVERY: Duration = Duration::from_secs(60);

/// Set once the host is built with workload credentials.
pub(crate) type IdentitySlot = Arc<OnceLock<WorkloadCredentials>>;

/// What one TLS connection established about identity.
pub(crate) struct IngressConnection {
    credentials: WorkloadCredentials,
    /// The X.509-SVID this connection was served with, if any.
    served: Option<Served>,
    /// The client's X.509-SVID chain, taken only from a handshake the
    /// listener or bundle verified. SPIFFE identity is checked against the
    /// current bundle before a request receives peer headers.
    peer: Option<Vec<CertificateDer<'static>>>,
    verified: Mutex<Option<Verified>>,
}

struct Served {
    server_name: String,
    spiffe_id: String,
}

struct Verified {
    id: SpiffeId,
    bundle: Arc<TrustBundle>,
    at: Instant,
    validity: Range<SystemTime>,
}

#[derive(Debug)]
struct FixedCert(Arc<CertifiedKey>);

impl ResolvesServerCert for FixedCert {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

/// Verifies a client SPIFFE ID against the trust bundles, from a trust domain
/// some workload serving this name under this SPIFFE ID accepts.
struct PeerScoped {
    inner: Arc<dyn ClientCertVerifier>,
    credentials: WorkloadCredentials,
    server_name: String,
    served_as: String,
}

impl std::fmt::Debug for PeerScoped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerScoped")
            .field("server_name", &self.server_name)
            .field("served_as", &self.served_as)
            .finish_non_exhaustive()
    }
}

impl ClientCertVerifier for PeerScoped {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let accepted = crate::host::trust_bundle::svid_id(end_entity).is_ok_and(|id| {
            self.credentials.ingress_accepts_peer(
                &self.server_name,
                &self.served_as,
                id.trust_domain(),
            )
        });
        if !accepted {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        self.inner
            .verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// The configuration for a workload's SVID: its certificate, SPIFFE client
/// authentication, and no session resumption, so every connection is
/// verified against the bundles as they are now.
fn served_config(
    default: &ServerConfig,
    require_listener_ca: bool,
    credentials: &WorkloadCredentials,
    server_name: String,
    served_as: String,
    key: Arc<CertifiedKey>,
) -> Arc<ServerConfig> {
    let resolver = Arc::new(FixedCert(key));
    // A workload can select its serving identity. The listener still owns
    // the client CA policy for every connection accepted on its socket.
    let mut config = if require_listener_ca {
        let mut config = default.clone();
        config.cert_resolver = resolver;
        config
    } else {
        let verifier = PeerScoped {
            inner: credentials.trust_bundles().client_verifier(),
            credentials: credentials.clone(),
            server_name,
            served_as,
        };
        ServerConfig::builder()
            .with_client_cert_verifier(Arc::new(verifier))
            .with_cert_resolver(resolver)
    };
    config.alpn_protocols = default.alpn_protocols.clone();
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Arc::new(config)
}

/// Complete a TLS handshake, serving a workload's SVID when the client's SNI
/// names one of its ingress hosts and `default` otherwise.
pub(crate) async fn accept(
    default: &tokio_rustls::TlsAcceptor,
    require_listener_ca: bool,
    identity: &IdentitySlot,
    stream: TcpStream,
) -> std::io::Result<(TlsStream<TcpStream>, Option<Arc<IngressConnection>>)> {
    let Some(credentials) = identity.get() else {
        return default.accept(stream).await.map(|tls| (tls, None));
    };
    let start =
        tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream).await?;
    let served = start
        .client_hello()
        .server_name()
        .and_then(|name| Some((name.to_string(), credentials.ingress_svid(name)?)));
    let (config, served) = match served {
        Some((server_name, (id, key))) => (
            served_config(
                default.config(),
                require_listener_ca,
                credentials,
                server_name.clone(),
                id.clone(),
                key,
            ),
            Some(Served {
                server_name,
                spiffe_id: id,
            }),
        ),
        None => (Arc::clone(default.config()), None),
    };
    let tls = start.into_stream(config).await?;
    let peer = served
        .is_some()
        .then(|| tls.get_ref().1.peer_certificates())
        .flatten()
        .filter(|chain| !chain.is_empty())
        .map(|chain| chain.iter().map(|c| c.clone().into_owned()).collect());
    let connection = IngressConnection {
        credentials: credentials.clone(),
        served,
        peer,
        verified: Mutex::default(),
    };
    Ok((tls, Some(Arc::new(connection))))
}

impl IngressConnection {
    /// Whether a renewed grant still has this connection's SVID served under
    /// its name, to callers from its peer's trust domain.
    fn still_served(&self) -> bool {
        let Some(served) = &self.served else {
            return true;
        };
        let (name, id) = (&served.server_name, &served.spiffe_id);
        if !self.credentials.serves_name(name, id) {
            return false;
        }
        let verified = self.verified.lock().unwrap_or_else(|e| e.into_inner());
        verified.as_ref().is_none_or(|peer| {
            self.credentials
                .ingress_accepts_peer(name, id, peer.id.trust_domain())
        })
    }
}

/// Resolves once renewed grants leave no replica serving `connection`'s SVID
/// under its name, or none accepting the trust domain of the X.509 peer it
/// passed to a workload, so the connection closes with its requests in flight
/// rather than finishing them under a grant that is gone. Never resolves for
/// a connection served without a workload's SVID.
///
/// [`admit`] refuses what this cannot see: a renewal that lands during the
/// handshake, and a caller known only by a bearer JWT-SVID, which is checked
/// on each request.
pub(crate) async fn unserved(
    identity: IdentitySlot,
    connection: Arc<OnceLock<Arc<IngressConnection>>>,
) {
    let Some(changed) = identity.get().map(WorkloadCredentials::ingress_changed) else {
        return std::future::pending().await;
    };
    loop {
        let renewed = changed.notified();
        tokio::pin!(renewed);
        renewed.as_mut().enable();
        if connection.get().is_some_and(|c| !c.still_served()) {
            return;
        }
        renewed.await;
    }
}

/// Remove the peer headers a client sent, so only the host ever sets them.
pub(crate) fn strip(headers: &mut HeaderMap) {
    headers.remove(&PEER_ID_NAME);
    headers.remove(&PEER_SVID_NAME);
}

/// Pass the verified caller to `workload_id`. Refuses, with 421, a request
/// that routes to a workload with another SPIFFE ID than the one served on
/// the connection, since the client authenticated that one, and any request
/// once a renewed grant no longer has that ID served under the connection's
/// name.
pub(crate) fn admit(
    connection: &IngressConnection,
    workload_id: &str,
    headers: &mut HeaderMap,
) -> Result<(), u16> {
    if let Some(served) = &connection.served {
        let credentials = &connection.credentials;
        if !credentials.serves_as(workload_id, &served.spiffe_id) {
            return Err(
                if credentials.awaiting_issuance(workload_id, &served.spiffe_id) {
                    503
                } else {
                    421
                },
            );
        }
        if !credentials.serves_name(&served.server_name, &served.spiffe_id) {
            return Err(421);
        }
    }
    let verified = match verified_x509_peer(connection, workload_id, SystemTime::now()) {
        Some(id) => accept_x509_peer(connection, workload_id, id).map(|id| (id, "x509")),
        None => jwt_peer(connection, workload_id, headers).map(|id| (id, "jwt")),
    };
    if let Some((id, svid)) = verified
        && let Ok(value) = HeaderValue::from_str(id.as_str())
    {
        headers.insert(PEER_ID_NAME, value);
        headers.insert(PEER_SVID_NAME, HeaderValue::from_static(svid));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn x509_peer(
    connection: &IngressConnection,
    workload_id: &str,
    now: SystemTime,
) -> Option<SpiffeId> {
    verified_x509_peer(connection, workload_id, now)
        .and_then(|id| accept_x509_peer(connection, workload_id, id))
}

fn accept_x509_peer(
    connection: &IngressConnection,
    workload_id: &str,
    id: SpiffeId,
) -> Option<SpiffeId> {
    // Checked per request: the handshake accepts what any replica accepts,
    // and the routed one's grant may accept fewer trust domains.
    if !connection
        .credentials
        .accepts_peer(workload_id, id.trust_domain())
    {
        debug!(workload_id, peer = %id, "the workload does not accept callers from this trust domain");
        return None;
    }
    Some(id)
}

fn verified_x509_peer(
    connection: &IngressConnection,
    workload_id: &str,
    now: SystemTime,
) -> Option<SpiffeId> {
    let chain = connection.peer.as_ref()?;
    let bundles = connection.credentials.trust_bundles();
    let mut verified = connection
        .verified
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(v) = verified.as_ref()
        && v.validity.contains(&now)
        && v.at.elapsed() < REVERIFY_EVERY
        && bundles
            .get(v.id.trust_domain())
            .is_some_and(|now| Arc::ptr_eq(&now, &v.bundle))
    {
        return Some(v.id.clone());
    }
    *verified = None;
    let at = UnixTime::since_unix_epoch(now.duration_since(SystemTime::UNIX_EPOCH).ok()?);
    match bundles.verify_x509_svid_with_bundle(chain, SvidUsage::Client, at) {
        Ok((id, bundle)) => {
            if let Ok((start, end)) = crate::host::client_identity::chain_validity(chain) {
                *verified = Some(Verified {
                    id: id.clone(),
                    bundle,
                    at: Instant::now(),
                    validity: start..end,
                });
            }
            Some(id)
        }
        Err(err) => {
            debug!(workload_id, %err, "a client X.509-SVID no longer verifies");
            None
        }
    }
}

fn jwt_peer(
    connection: &IngressConnection,
    workload_id: &str,
    headers: &HeaderMap,
) -> Option<SpiffeId> {
    let token = headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))?
        .1
        .trim();
    if token.bytes().filter(|b| *b == b'.').count() != 2 {
        return None;
    }
    let audience = connection.credentials.spiffe_id(workload_id)?;
    match connection
        .credentials
        .trust_bundles()
        .verify_jwt_svid(token, &audience)
    {
        Ok(claims)
            if !connection
                .credentials
                .accepts_peer(workload_id, claims.spiffe_id.trust_domain()) =>
        {
            debug!(workload_id, peer = %claims.spiffe_id, "the workload does not accept callers from this trust domain");
            None
        }
        Ok(claims) => Some(claims.spiffe_id),
        Err(err) => {
            debug!(workload_id, %err, "a bearer token did not verify as a JWT-SVID");
            None
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn strip_removes_all_peer_values_and_preserves_other_headers() -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        for name in [
            "WasmCloud-Peer-Spiffe-Id",
            PEER_ID_HEADER,
            "WasmCloud-Peer-Svid",
            PEER_SVID_HEADER,
        ] {
            headers.append(
                name.parse::<HeaderName>()?,
                HeaderValue::from_static("forged"),
            );
        }
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer token"));
        headers.insert("x-custom", HeaderValue::from_static("keep"));

        strip(&mut headers);
        strip(&mut headers);

        assert!(!headers.contains_key(PEER_ID_HEADER));
        assert!(!headers.contains_key(PEER_SVID_HEADER));
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[AUTHORIZATION], "Bearer token");
        assert_eq!(headers["x-custom"], "keep");
        Ok(())
    }
}
