//! Pooled outbound HTTP client shared by the P2 and P3 egress paths.
//!
//! This replaces wasmtime's `default_send_request` transport, which opens a
//! fresh TCP connection per outgoing request. Under load-test style traffic
//! those short-lived connections pile up in TIME_WAIT until the OS runs out of
//! ephemeral ports and `connect(2)` fails with `EADDRNOTAVAIL` — surfaced to
//! guests as the misleading `DNS error: rcode="address not available"`. A
//! keep-alive pool reuses connections instead, so concurrent and repeated
//! requests to the same authority do not exhaust ports.
//!
//! Pools are keyed per workload ([`WorkloadClients`]): components never reuse
//! each other's TCP connections, so connection-scoped server state (auth,
//! rate-limit attribution) cannot leak between them. TLS session resumption
//! is disabled so new connections consult the current client identity. A busy
//! workload reuses its pool, which prevents port exhaustion.
//!
//! Live connections are bounded by the workload's
//! [`GuestConnectionQuota`](crate::host::quota::GuestConnectionQuota): its
//! `http` surface caps how large this pool may grow, and every surface rolls
//! up into a host-wide ceiling, so no workload (or crowd of workloads) can
//! exhaust the host's file descriptors by fanning out to many authorities.
//! The same quota bounds the workload's raw sockets and its inbound published
//! ports, so one set of numbers governs everything it holds.
//!
//! It also owns the outbound TLS trust roots. wasmtime's default transport
//! trusts only the compiled-in webpki roots, with no way to reach
//! hosts behind a corporate or private CA. [`ClientTlsOptions`] builds a root
//! store from a [`TrustRoots`] base (webpki and/or the platform's native
//! store, which honours `SSL_CERT_FILE`/`SSL_CERT_DIR`) with any explicitly
//! configured PEM bundles layered on top.
//!
//! Every address a connection is made to passes the host's
//! [`EgressAddressGate`] first. The guest's `allowedHosts` judged the name it
//! asked for; the gate judges where that name resolved, inside the resolver
//! the connection uses, so the address checked is the address dialed. The
//! hostname stays in the URI, so SNI and `Host` are unchanged.
//!
//! The per-connection helpers ([`connect_http_tcp`], [`connect_http_tls`], the
//! connection-worker spawners) follow wasmtime's `default_send_request` error
//! mappings and serve the gRPC egress fast path in `host::http`, which manages
//! its own HTTP/2 connections rather than going through the pool.

mod grpc_pool;

use grpc_pool::{ActivePools, GrpcPool, StreamingBody};
use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::combinators::UnsyncBoxBody;
use hyper_util::client::legacy::connect::{
    CaptureConnection, Connected, Connection, HttpConnector, capture_connection,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::{debug, warn};
use wasmtime_wasi::runtime::AbortOnDropJoinHandle;
use wasmtime_wasi_http::{Error as HttpError, RequestOptions, WasiBody};

use crate::host::egress_policy::{EgressAddressGate, EgressRefused};
use crate::host::http::{BrokeredRequest, RequestIoFuture, SendResult};

/// Error type carried by the request body handed to the pooled client.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Request body the pooled client sends.
type ClientBody = UnsyncBoxBody<Bytes, BoxError>;

type PoolClient = hyper_util::client::legacy::Client<BoundedConnector, ClientBody>;

/// How long an idle pooled connection is kept before being closed. Kept at or
/// below common server/LB keep-alive windows (nginx 75s, many LBs 60s) so we
/// rarely try to reuse a connection the server has already closed.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Floor for the idle connections kept per authority in a workload's pool,
/// and the whole cap for a workload whose concurrency the host does not know.
///
/// The cap must sit above a workload's realistic burst concurrency: every
/// connection returned to a full pool is closed, so a cap below the burst
/// size churns exactly the sockets this pool exists to keep. Measured by
/// driving a component that fans each of 10 concurrent inbound requests out
/// to 3 concurrent outbound ones, against a backend counting accepted TCP
/// connections: over 3000 outbound requests, a cap of 4 opened 1625
/// connections while a cap of 32 opened 31. Idle connections above actual
/// demand still close after [`POOL_IDLE_TIMEOUT`], so the steady-state cost
/// tracks real usage, not this cap.
const MIN_IDLE_PER_AUTHORITY: usize = 32;

/// Outbound requests one guest call is assumed to have in flight at once,
/// used to turn a workload's declared call concurrency into an idle cap.
///
/// The host cannot see a guest's fan-out — how many outbound requests one
/// inbound call makes concurrently is entirely up to the guest — so this is
/// an assumption, chosen a little above the fan-out of 3 the measurement in
/// [`MIN_IDLE_PER_AUTHORITY`] used. Guessing high costs only idle sockets
/// that [`POOL_IDLE_TIMEOUT`] reclaims and that
/// [`ConnectionLimits::max_per_workload`] already bounds; guessing low costs
/// connection churn under exactly the load this pool exists for.
const ASSUMED_OUTBOUND_FANOUT: usize = 4;

/// Idle connections to keep per authority for a workload that declared it
/// may have `call_concurrency` guest calls in flight at once.
///
/// A workload's concurrent outbound requests scale with the calls it runs at
/// once — `pool_size` × `max_concurrency` for a component keeping instances
/// warm, one otherwise — times whatever each call fans out to. Sizing the
/// idle cap off a fixed number instead would leave a component that opted
/// into instance concurrency churning connections: its burst outgrows the
/// cap, and every connection returned to a full pool is closed.
///
/// The floor applies first and [`ConnectionLimits::max_per_workload`] last,
/// because the budget is the real bound on the workload's live connections —
/// permits, not this cap, are what stop it exhausting file descriptors, and a
/// workload can never hold more idle than its whole budget. This only decides
/// how much of that budget one authority may hold *idle*. A budget under the
/// floor is therefore honoured rather than raised to it.
fn idle_per_authority(call_concurrency: usize, max_http: usize) -> usize {
    call_concurrency
        .saturating_mul(ASSUMED_OUTBOUND_FANOUT)
        .max(MIN_IDLE_PER_AUTHORITY)
        // The workload's own allowance is the ceiling: keeping more idle than
        // it may ever hold open would reserve capacity it cannot use.
        .min(max_http)
        // hyper treats a cap of zero as "keep no idle connections", which
        // would defeat the pool; a budget of zero is rejected at startup, but
        // do not depend on that here.
        .max(1)
}

/// How long a workload's pooled client survives without that workload making a
/// request. Eviction drops the pool (closing its idle connections — in-flight
/// requests hold their own clone and are unaffected). Kept short and equal to
/// [`POOL_IDLE_TIMEOUT`]: workloads are typically fast-running functions, and
/// a client whose connections have all idled out anyway is just memory, so
/// there is nothing worth keeping past that window.
///
/// Eviction also prevents a reused workload ID from inheriting idle connections.
/// Workload stop invalidates eagerly via [`WorkloadClients::invalidate`].
const WORKLOAD_CLIENT_IDLE: Duration = Duration::from_secs(60);

/// Shortest gap between two [`warn_permits_exhausted`] lines for one workload.
const PERMIT_WARN_INTERVAL: Duration = Duration::from_secs(5);

/// Most bytes [`drain_unsent`] discards from a body hyper will never send
/// before closing it under the guest, as hyper itself would have.
const UNSENT_BODY_DRAIN_LIMIT: usize = 64 * 1024;

/// Built-in roots to start from before layering on
/// [`ClientTlsOptions::extra_ca_paths`].
///
/// The default is [`Webpki`](Self::Webpki), matching wasmtime's default
/// transport: an unconfigured host behaves exactly as before this option
/// existed. Trusting the platform store (and its
/// `SSL_CERT_FILE`/`SSL_CERT_DIR` overrides) is an explicit opt-in because it
/// widens the egress trust boundary to host-environment control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrustRoots {
    /// Compiled-in webpki roots plus the platform's native store.
    /// The native store honours `SSL_CERT_FILE`/`SSL_CERT_DIR`.
    WebpkiAndNative,
    /// Compiled-in webpki roots only — reproducible, ignores the host
    /// environment.
    #[default]
    Webpki,
    /// Platform native store only.
    Native,
    /// No built-in roots: trust exactly `extra_ca_paths` and nothing else.
    /// The common corporate-CA case of pinning a single private root.
    ExtraOnly,
}

/// PEM files holding a client certificate chain and its private key.
///
/// The other half of the egress trust store from
/// [`ClientTlsOptions::extra_ca_paths`]: the bundles there decide which
/// servers the host will talk to, this decides who it says it is when one
/// asks. A peer that only *requests* a certificate completes the handshake
/// either way, so a missing identity surfaces as the upstream rejecting
/// requests rather than as a TLS error.
///
/// `#[non_exhaustive]`: PEM files on disk are the only form today, but a
/// credential can arrive as a PKCS#12 bundle, as DER already in memory, or as
/// a handle to something that never leaves an HSM. Naming the shape now keeps
/// adding one from being a breaking change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientIdentity {
    /// A certificate chain and its private key, each PEM-encoded on disk.
    CertificatePem {
        /// Certificate chain, leaf first.
        cert_path: PathBuf,
        /// Private key for the leaf certificate.
        key_path: PathBuf,
    },
}

impl std::fmt::Display for ClientIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CertificatePem {
                cert_path,
                key_path,
            } => write!(
                f,
                "certificate {} with key {}",
                cert_path.display(),
                key_path.display()
            ),
        }
    }
}

impl ClientIdentity {
    /// Read the chain and key.
    pub(crate) fn load(
        &self,
    ) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
        let Self::CertificatePem {
            cert_path,
            key_path,
        } = self;
        let certs = CertificateDer::pem_file_iter(cert_path)
            .with_context(|| format!("failed to read client certificate {}", cert_path.display()))?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| {
                format!(
                    "failed to parse PEM in client certificate {}",
                    cert_path.display()
                )
            })?;
        anyhow::ensure!(
            !certs.is_empty(),
            "no certificate found in {}",
            cert_path.display()
        );

        let key = PrivateKeyDer::from_pem_file(key_path)
            .with_context(|| format!("failed to read client private key {}", key_path.display()))?;
        Ok((certs, key))
    }
}

/// Trust-root and client-identity options for outbound HTTPS from components.
///
/// `#[non_exhaustive]`: build one with [`Default`] and the `with_*` methods
/// rather than a struct literal, so that adding an option later is not a
/// breaking change for callers outside this crate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientTlsOptions {
    /// Built-in roots to start from.
    pub roots: TrustRoots,
    /// Additional PEM CA bundle files to trust (each file may contain one or
    /// more certificates), layered on top of `roots`. Use this to reach hosts
    /// behind a corporate or otherwise private CA.
    pub extra_ca_paths: Vec<PathBuf>,
    /// Client certificate the host presents when a peer requests one. `None`
    /// presents nothing, which is what an unconfigured host does.
    ///
    /// Loading this once at build time is deliberate: a credential that only
    /// fails at handshake time surfaces as a peer rejecting every request,
    /// which reads like a broken upstream.
    ///
    /// Validity is *not* tracked. The pair is checked for consistency when it
    /// is loaded and then presented for the life of the configuration, so a
    /// long-running host will keep offering it past `notAfter`. A host that
    /// needs either rotation or expiry handling should install its own
    /// [`rustls::client::ResolvesClientCert`] on the built configuration,
    /// which rustls consults once per handshake and which can decline.
    pub client_identity: Option<ClientIdentity>,
}

impl ClientTlsOptions {
    /// Options trusting `roots` and nothing else yet.
    #[must_use]
    pub fn new(roots: TrustRoots) -> Self {
        Self {
            roots,
            ..Default::default()
        }
    }

    /// Also trust the CA bundles at `paths`.
    #[must_use]
    pub fn with_ca_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.extra_ca_paths.extend(paths);
        self
    }

    /// Present `identity` when a peer requests a client certificate.
    #[must_use]
    pub fn with_client_identity(mut self, identity: ClientIdentity) -> Self {
        self.client_identity = Some(identity);
        self
    }

    /// Build a rustls client configuration from these options.
    ///
    /// Fails when an entry in `extra_ca_paths` cannot be read or contains no
    /// usable certificate, when the options yield an empty trust store
    /// (e.g. [`TrustRoots::ExtraOnly`] with no bundles), or when
    /// `client_identity` names an unreadable or mismatched pair; problems
    /// loading individual native-store certificates are logged and skipped.
    pub fn build(&self) -> anyhow::Result<Arc<rustls::ClientConfig>> {
        // Resolved first: `root_store` installs the crypto provider that
        // `ClientConfig::builder` panics without, and as the receiver the
        // builder would otherwise be evaluated before it.
        let roots = self.root_store()?;
        let builder = rustls::ClientConfig::builder().with_root_certificates(roots);
        let config = match &self.client_identity {
            Some(identity) => {
                let (certs, key) = identity.load()?;
                // Parses the key and compares it against the leaf's
                // SubjectPublicKeyInfo, so this rejects both a key the
                // provider cannot use and a crossed pair. Not a guarantee of
                // consistency: `CertifiedKey::from_der` tolerates
                // `InconsistentKeys(Unknown)`, so a key that cannot report its
                // public half is accepted unchecked.
                let config = builder
                    .with_client_auth_cert(certs, key)
                    .with_context(|| format!("{identity} is not a usable client identity"))?;
                debug!(
                    identity = %identity,
                    "presenting a client certificate for outbound TLS"
                );
                config
            }
            None => builder.with_no_client_auth(),
        };

        Ok(Arc::new(config))
    }

    /// Build a rustls client configuration whose client identity comes from
    /// `resolver` rather than from [`Self::client_identity`].
    ///
    /// Uses the same trust roots as [`Self::build`] and ignores
    /// [`Self::client_identity`]. Session resumption is disabled so each new
    /// connection consults the resolver.
    pub fn build_with_resolver(
        &self,
        resolver: Arc<dyn rustls::client::ResolvesClientCert>,
    ) -> anyhow::Result<Arc<rustls::ClientConfig>> {
        let roots = self.root_store()?;
        let mut config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_client_cert_resolver(resolver);
        config.resumption = rustls::client::Resumption::disabled();
        Ok(Arc::new(config))
    }

    /// The trust store these options describe, without deciding how the client
    /// authenticates itself.
    ///
    /// Split out for the OTLP exporters, which trust a collector the same way
    /// but may also present a client certificate to it.
    pub(crate) fn root_store(&self) -> anyhow::Result<rustls::RootCertStore> {
        crate::init_crypto();
        let mut roots = match self.roots {
            TrustRoots::WebpkiAndNative | TrustRoots::Webpki => rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.into(),
            },
            TrustRoots::Native | TrustRoots::ExtraOnly => rustls::RootCertStore::empty(),
        };

        if matches!(self.roots, TrustRoots::WebpkiAndNative | TrustRoots::Native) {
            let native = rustls_native_certs::load_native_certs();
            for err in &native.errors {
                warn!(err = %err, "failed to load a native root certificate; skipping it");
            }
            let (added, ignored) = roots.add_parsable_certificates(native.certs);
            debug!(
                added,
                ignored, "loaded native root certificates for outbound TLS"
            );
        }

        for path in &self.extra_ca_paths {
            let certs = CertificateDer::pem_file_iter(path)
                .with_context(|| format!("failed to read CA bundle {}", path.display()))?
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("failed to parse PEM in CA bundle {}", path.display()))?;
            let (added, ignored) = roots.add_parsable_certificates(certs);
            anyhow::ensure!(
                added > 0,
                "no usable CA certificate found in {}",
                path.display()
            );
            debug!(path = %path.display(), added, ignored, "added extra CA certificates for outbound TLS");
        }

        anyhow::ensure!(
            !roots.is_empty(),
            "outbound TLS trust store is empty: {:?} roots with {} extra CA bundle(s) yielded no certificates",
            self.roots,
            self.extra_ca_paths.len()
        );

        Ok(roots)
    }
}

/// Process-wide default outbound TLS configuration (webpki roots only,
/// matching wasmtime's default transport), built once on first use.
pub fn default_client_tls_config() -> Arc<rustls::ClientConfig> {
    static DEFAULT: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            // Default options (webpki roots, no extra bundles) cannot fail,
            // but fall back to webpki-only roots rather than panicking if
            // that ever changes.
            ClientTlsOptions::default().build().unwrap_or_else(|err| {
                warn!(err = %err, "failed to build default outbound TLS config; falling back to webpki roots only");
                Arc::new(
                    rustls::ClientConfig::builder()
                        .with_root_certificates(rustls::RootCertStore {
                            roots: webpki_roots::TLS_SERVER_ROOTS.into(),
                        })
                        .with_no_client_auth(),
                )
            })
        })
        .clone()
}

/// A name-resolution failure as wasmtime's `default_send_request` reports it.
///
/// `rcode="address not available"` is what it emits for every resolver
/// failure — misleading, but the error shape guests already match on, so both
/// transports here emit it too.
fn dns_error(rcode: &str) -> HttpError {
    HttpError::DnsError {
        rcode: Some(rcode.to_string()),
        info_code: Some(0),
    }
}

/// Whether an I/O error is a name-resolution failure.
///
/// Unix surfaces `getaddrinfo` failures with this fixed message prefix (the
/// same match wasmtime's default transport uses), or occasionally as
/// `AddrNotAvailable`. Windows surfaces them as WSA error codes — matched by
/// number, not message, because Windows error strings are localized. (The
/// Windows arm is an improvement over wasmtime's transport, which
/// misclassifies Windows resolver failures as connection-refused.)
fn is_resolver_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::AddrNotAvailable {
        return true;
    }
    if err
        .to_string()
        .starts_with("failed to lookup address information")
    {
        return true;
    }
    // WSAHOST_NOT_FOUND, WSATRY_AGAIN, WSANO_RECOVERY, WSANO_DATA.
    cfg!(windows) && matches!(err.raw_os_error(), Some(11001..=11004))
}

/// Open an HTTP TCP connection and return guest-visible connection errors.
///
/// Resolves `authority` once and dials only the addresses `gate` permits, so
/// the address checked is the address connected to.
/// The stream has `TCP_NODELAY` set, matching the pooled client's connector,
/// so a request head and its first body frame are not held back by Nagle.
pub(crate) async fn connect_http_tcp(
    authority: &str,
    connect_timeout: Duration,
    gate: Option<&EgressAddressGate>,
) -> Result<TcpStream, HttpError> {
    let io_error = |e: std::io::Error| {
        if is_resolver_error(&e) {
            dns_error("address not available")
        } else {
            HttpError::ConnectionRefused
        }
    };
    let connect = async {
        if let Ok(authority) = authority.parse::<hyper::http::uri::Authority>()
            && let Some(addrs) =
                http_loopback_addrs(authority.host(), authority.port_u16().unwrap_or(80))
        {
            if let Some(gate) = gate {
                for addr in &addrs {
                    gate.check_host_loopback(*addr).map_err(refused_error)?;
                }
            }
            return TcpStream::connect(&addrs[..]).await.map_err(io_error);
        }
        if let Ok(authority) = authority.parse::<hyper::http::uri::Authority>()
            && let Some(addr) =
                host_loopback_addr(authority.host(), authority.port_u16().unwrap_or(80))
        {
            if let Some(gate) = gate {
                gate.check_host_loopback(addr).map_err(refused_error)?;
            }
            return TcpStream::connect(addr).await.map_err(io_error);
        }
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host(authority)
            .await
            .map_err(io_error)?
            .collect();
        let permitted = match gate {
            Some(gate) => gate.filter(resolved).map_err(refused_error)?,
            None => resolved,
        };
        TcpStream::connect(&permitted[..]).await.map_err(io_error)
    };
    let stream = timeout(connect_timeout, connect)
        .await
        .map_err(|_| HttpError::ConnectionTimeout)??;
    if let Err(e) = stream.set_nodelay(true) {
        warn!(err = ?e, authority = %authority, "failed to set TCP_NODELAY on outbound connection");
    }
    Ok(stream)
}

/// The reserved host name is resolved locally, never through DNS. Its
/// component-level grant is checked by `CtxHttpHooks` before dispatch, on
/// every request, so sharing a workload's pool cannot share a component's
/// permission. The URI stays intact for HTTP Host and TLS SNI.
pub(crate) fn host_loopback_addr(host: &str, port: u16) -> Option<SocketAddr> {
    use crate::sockets::internal_names::{self, InternalName};

    match internal_names::resolve(host) {
        Some(Ok(InternalName::Host)) => {
            Some(SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port))
        }
        _ => None,
    }
}

/// HTTP loopback is resolved internally, preserving the URI for Host and SNI.
/// The store checks its exact URL grant on every request before pool reuse;
/// transports retain the operator gate and host-owned port checks.
pub(crate) fn http_loopback_addrs(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    if host
        .strip_suffix('.')
        .unwrap_or(host)
        .eq_ignore_ascii_case("localhost")
    {
        return Some(vec![
            SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), port),
            SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port),
        ]);
    }
    let ip = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .ok()?
        .to_canonical();
    ip.is_loopback().then(|| vec![SocketAddr::new(ip, port)])
}

/// The guest-visible error for an address the egress gate refused: distinct
/// from nothing listening and from a spent quota.
fn refused_error(refused: EgressRefused) -> HttpError {
    debug!(
        reason = refused.0.as_str(),
        "outbound HTTP connection refused by egress address policy"
    );
    HttpError::DestinationIpProhibited
}

/// Clone a TLS configuration without resumable session state.
///
/// Resumed sessions retain the original client identity and skip its resolver.
/// A resolver can gain, rotate, or lose a credential after this clone, so even
/// `has_certs() == false` cannot safely enable resumption.
pub(crate) fn without_resumption(tls: &rustls::ClientConfig) -> rustls::ClientConfig {
    let mut config = tls.clone();
    config.resumption = rustls::client::Resumption::disabled();
    config
}

/// Run a TLS client handshake over an established TCP stream, using
/// `authority`'s host portion as the SNI server name.
pub(crate) async fn connect_http_tls(
    tls: Arc<rustls::ClientConfig>,
    authority: &str,
    tcp_stream: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, HttpError> {
    let connector = tokio_rustls::TlsConnector::from(tls);
    let domain = tls_server_name(authority).ok_or_else(|| {
        warn!(authority = %authority, "invalid TLS server name");
        dns_error("invalid dns name")
    })?;
    connector.connect(domain, tcp_stream).await.map_err(|e| {
        warn!("tls protocol error: {e:?}");
        HttpError::TlsProtocolError
    })
}

/// Spawn the hyper connection driver for an egress connection.
///
/// The returned handle doubles as the request's [`RequestIoFuture`], so a
/// connection failure is propagated to the guest via [`connection_error`]
/// rather than dropped.
pub(crate) fn spawn_conn_worker<F>(conn: F) -> AbortOnDropJoinHandle<Result<(), HttpError>>
where
    F: Future<Output = Result<(), hyper::Error>> + Send + 'static,
{
    wasmtime_wasi::runtime::spawn(async move { conn.await.map_err(connection_error) })
}

/// Translate an error from a hyper connection or response body, as wasmtime's
/// `default_send_request` does: a timeout becomes `HttpResponseTimeout`, and
/// anything else is left for wasmtime to classify.
pub(crate) fn connection_error(err: hyper::Error) -> HttpError {
    if err.is_timeout() {
        HttpError::HttpResponseTimeout
    } else {
        HttpError::Hyper(err)
    }
}

/// The authority (`host:port`) for a request, defaulting the port from the
/// scheme like wasmtime's default transport does.
pub(crate) fn request_authority<B>(request: &hyper::Request<B>, use_tls: bool) -> Option<String> {
    let authority = request.uri().authority()?;
    Some(if authority.port().is_some() {
        authority.to_string()
    } else {
        let port = if use_tls { 443 } else { 80 };
        format!("{authority}:{port}")
    })
}

/// Rewrite the request URI to origin form (path + query only). The scheme and
/// authority belong on the wire only when addressing a proxy, and
/// `SendRequest::send_request` does not strip them for us.
pub(crate) fn to_origin_form<B>(request: &mut hyper::Request<B>) {
    if let Ok(uri) = hyper::Uri::builder()
        .path_and_query(
            request
                .uri()
                .path_and_query()
                .map(|p| p.as_str())
                .unwrap_or("/"),
        )
        .build()
    {
        *request.uri_mut() = uri;
    }
}

/// Parse the host portion of `authority` into a TLS server name for SNI.
fn tls_server_name(authority: &str) -> Option<rustls::pki_types::ServerName<'static>> {
    // `authority` always carries a port here (request_authority adds one), and
    // IPv6 hosts are bracketed; strip both for the server name.
    let host = authority
        .rsplit_once(':')
        .map(|(host, _port)| host)
        .unwrap_or(authority)
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    rustls::pki_types::ServerName::try_from(host)
        .ok()
        .map(|name| name.to_owned())
}

/// Why awaiting a response head failed.
///
/// A timeout is already the guest's error: `connect_timeout` bounds the wait
/// for a usable connection, `first_byte_timeout` the head itself. A transport
/// failure is not yet — it may be hyper's wrapper around the guest's own body
/// error, which only the caller of [`send_head`] can see.
enum HeadError {
    Timeout(HttpError),
    Transport(hyper_util::client::legacy::Error),
}

/// Resolve once `captured` has a connection, discarding the metadata.
async fn wait_connected(captured: &mut CaptureConnection) {
    let _ = captured.wait_for_connection_metadata().await;
}

/// Await a response head under wasmtime's two-phase timeout budget.
///
/// `connect_timeout` bounds only the wait for a usable connection — reusing an
/// idle pooled connection satisfies it immediately, while a fresh connect (and
/// any wait for a quota slot) must finish inside it — and
/// `first_byte_timeout` then bounds the head itself. Keeping the two phases
/// distinct preserves the guest-visible timings and error codes of wasmtime's
/// per-request transport; a single combined deadline would let a short
/// `connect_timeout` paired with a long `first_byte_timeout` wait out the sum.
///
/// hyper-util reports connection establishment through the request's
/// [`capture_connection`] extension, which it sets for reused and freshly
/// opened connections alike. That signal never arrives when connecting fails,
/// so the send future is raced alongside it to surface connect errors.
async fn send_head(
    client: &PoolClient,
    mut request: hyper::Request<ClientBody>,
    connect_timeout: Duration,
    first_byte_timeout: Duration,
) -> Result<hyper::Response<hyper::body::Incoming>, HeadError> {
    let mut captured = capture_connection(&mut request);
    let send = client.request(request);
    tokio::pin!(send);

    let settled = tokio::select! {
        biased;
        result = &mut send => Some(result),
        () = wait_connected(&mut captured) => None,
        () = tokio::time::sleep(connect_timeout) => {
            return Err(HeadError::Timeout(HttpError::ConnectionTimeout));
        }
    };
    let result = match settled {
        // The send resolved before a connection was ever observed — a connect
        // failure, or a response that beat the notification.
        Some(result) => result,
        None => timeout(first_byte_timeout, send)
            .await
            .map_err(|_| HeadError::Timeout(HttpError::ConnectionReadTimeout))?,
    };
    result.map_err(HeadError::Transport)
}

/// Which protocol a connector negotiates, over ALPN for HTTPS and by prior
/// knowledge for cleartext.
#[derive(Clone, Copy)]
pub(crate) enum Alpn {
    Http1,
    H2,
}

/// `tls` offering `alpn`, as [`https_connector`] configures it.
fn with_alpn(tls: &rustls::ClientConfig, alpn: Alpn) -> Arc<rustls::ClientConfig> {
    let mut tls = tls.clone();
    tls.alpn_protocols = match alpn {
        // HTTP/1.1 alone offers nothing, as hyper-rustls leaves it.
        Alpn::Http1 => Vec::new(),
        Alpn::H2 => vec![b"h2".to_vec()],
    };
    Arc::new(tls)
}

/// The HTTPS connector every outbound connection this host makes is built on.
/// A plain `HttpConnector` with `nodelay`, wrapped so it also speaks TLS.
pub(crate) fn https_connector(
    tls: &rustls::ClientConfig,
    alpn: Alpn,
) -> hyper_rustls::HttpsConnector<HttpConnector> {
    crate::init_crypto();
    let mut http = HttpConnector::new();
    // The inner connector sees https URIs too; scheme handling belongs
    // to the wrapping HttpsConnector.
    http.enforce_http(false);
    http.set_nodelay(true);
    let builder = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls.clone())
        .https_or_http();
    match alpn {
        Alpn::Http1 => builder.enable_http1().wrap_connector(http),
        Alpn::H2 => builder.enable_http2().wrap_connector(http),
    }
}

/// A pooled outbound HTTP client with configurable TLS trust roots.
///
/// Holds HTTP/1.1 and HTTP/2 transports drawing on one shared quota, so a
/// workload's total connection footprint is bounded across both protocols.
///
/// Cloning is cheap and shares the underlying connection pools.
#[derive(Clone)]
pub struct PooledClient {
    inner: Arc<PooledClientInner>,
}

struct PooledClientInner {
    tls: Arc<rustls::ClientConfig>,
    client: PoolClient,
    grpc: GrpcPool,
}

impl PooledClient {
    /// Create a standalone client using the given TLS configuration for HTTPS,
    /// bounded by a private quota of default size. Clients created through
    /// [`WorkloadClients`] instead draw on their workload's own quota and the
    /// host-wide ceiling.
    pub fn new(tls: Arc<rustls::ClientConfig>) -> Self {
        let quota = crate::host::quota::GuestConnectionQuota::new(
            crate::host::quota::QuotaLimits::default(),
            None,
        );
        Self::bounded(
            tls,
            ClientBounds {
                workload: None,
                quota,
                permit_wait: crate::host::quota::DEFAULT_HTTP_WAIT,
                idle_per_authority: MIN_IDLE_PER_AUTHORITY,
                policy: ConnectPolicy::default(),
            },
        )
    }

    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) fn delegated(
        tls: DestinationTls,
        gate: EgressAddressGate,
        quota: crate::host::quota::GuestConnectionQuota,
        ended: tokio_util::sync::CancellationToken,
        workload: Arc<str>,
    ) -> Self {
        use futures::FutureExt as _;
        struct ScopedTls {
            config: Arc<rustls::ClientConfig>,
            closes: futures::future::Shared<ConnectionCloses>,
        }
        impl ClientTlsConfigResolver for ScopedTls {
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.config)
            }
            fn config_for(&self, _: &str) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.config)
            }
            fn destination_tls(&self, _: &str, _: &str, _: u16) -> Option<DestinationTls> {
                Some(DestinationTls {
                    config: Arc::clone(&self.config),
                    closes: Some(Box::pin(self.closes.clone())),
                })
            }
        }
        let closes: ConnectionCloses = Box::pin(async move {
            let credential = async move {
                match tls.closes {
                    Some(closes) => closes.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! { () = credential => {}, () = ended.cancelled() => {} }
        });
        let resolver = Arc::new(ScopedTls {
            config: Arc::clone(&tls.config),
            closes: closes.shared(),
        });
        let gate = Arc::new(OnceLock::from(gate));
        Self::bounded(
            tls.config,
            ClientBounds {
                workload: Some(workload),
                quota,
                permit_wait: crate::host::quota::DEFAULT_HTTP_WAIT,
                idle_per_authority: 0,
                policy: ConnectPolicy {
                    gate,
                    destination_tls: Some(resolver),
                },
            },
        )
    }

    /// Charge both the workload's HTTP quota and the host-wide quota for
    /// each new connection's lifetime.
    fn bounded(tls: Arc<rustls::ClientConfig>, bounds: ClientBounds) -> Self {
        let ClientBounds {
            workload,
            quota,
            permit_wait,
            idle_per_authority,
            policy,
        } = bounds;
        crate::init_crypto();
        // Both protocols use the current identity on every new connection.
        let tls_config = without_resumption(&tls);
        let last_permit_warning = Arc::new(std::sync::Mutex::new(None));
        let connector = |alpn: Alpn| BoundedConnector {
            tls: with_alpn(&tls_config, alpn),
            alpn,
            policy: policy.clone(),
            workload: workload.clone(),
            quota: quota.clone(),
            permit_wait,
            last_permit_warning: Arc::clone(&last_permit_warning),
        };
        let pool = || {
            let mut builder = hyper_util::client::legacy::Client::builder(TokioExecutor::new());
            builder
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(POOL_IDLE_TIMEOUT)
                .pool_max_idle_per_host(idle_per_authority);
            builder
        };
        // Ordinary egress is HTTP/1.1 only, and deliberately so: an HTTP/1.1
        // pooled connection is checked out exclusively for one request at a
        // time, so a component never shares a socket even with itself. gRPC
        // has no such option — the protocol requires HTTP/2 — so its pool
        // multiplexes a workload's own concurrent streams onto one connection.
        // Both stay per-workload, which is what keeps connection-scoped server
        // state (auth, rate-limit attribution, sticky LB) from crossing
        // between components; widening either pool beyond one workload would
        // break that, whatever the protocol.
        let client = pool().build(connector(Alpn::Http1));
        let grpc = if idle_per_authority == 0 {
            // The same timer and idle timeout as the persistent pools.
            // `ActivePools` keeps one idle slot per origin pool, which lives
            // only as long as an RPC is using it.
            GrpcPool::Active(ActivePools::new(pool(), connector(Alpn::H2)))
        } else {
            GrpcPool::Persistent(Arc::new(pool().http2_only(true).build(connector(Alpn::H2))))
        };
        Self {
            inner: Arc::new(PooledClientInner { tls, client, grpc }),
        }
    }

    /// The TLS configuration this client verifies servers against.
    pub fn tls_config(&self) -> Arc<rustls::ClientConfig> {
        self.inner.tls.clone()
    }

    /// Send an outgoing request through the HTTP/1.1 pool.
    ///
    /// The returned future reports the request-body upload outcome to the
    /// guest: `Ok(())` once the body has been fully pulled, or the body's own
    /// error if producing it failed.
    pub(crate) async fn send_request(
        &self,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
    ) -> SendResult {
        let (request, upload_rx) = prepare_http1(request);
        self.send(&self.inner.client, request, upload_rx, options)
            .await
    }

    /// Send a gRPC request through the HTTP/2 pool.
    pub(crate) async fn send_grpc_request(
        &self,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
    ) -> SendResult {
        let (parts, body) = request.into_parts();
        let pool = match &self.inner.grpc {
            GrpcPool::Persistent(pool) => pool.clone(),
            GrpcPool::Active(pools) => pools.for_uri(&parts.uri)?,
        };
        let streaming = matches!(&self.inner.grpc, GrpcPool::Active(_));
        let body = if streaming {
            StreamingBody::hold(body, Arc::clone(&pool))
        } else {
            body
        };
        let (body, upload_rx) = UploadProbe::for_network(&parts, body, false);
        let request = hyper::Request::from_parts(parts, client_body(body));
        let (response, io) = self.send(&pool, request, upload_rx, options).await?;
        let response = if streaming {
            response.map(|body| StreamingBody::hold(body, pool))
        } else {
            response
        };
        Ok((response, io))
    }

    async fn send(
        &self,
        pool: &PoolClient,
        request: hyper::Request<ClientBody>,
        mut upload_rx: UploadOutcome,
        options: Option<RequestOptions>,
    ) -> SendResult {
        let connect_timeout = options
            .and_then(|o| o.connect_timeout)
            .unwrap_or(Duration::from_secs(600));
        let first_byte_timeout = options
            .and_then(|o| o.first_byte_timeout)
            .unwrap_or(Duration::from_secs(600));
        let between_bytes_timeout = options
            .and_then(|o| o.between_bytes_timeout)
            .unwrap_or(Duration::from_secs(600));

        let resp = send_head(pool, request, connect_timeout, first_byte_timeout)
            .await
            .map_err(|err| match err {
                HeadError::Timeout(err) => err,
                // The guest's own body error, when that is what failed, rather
                // than the transport error hyper wrapped the marker in.
                HeadError::Transport(e) => match upload_rx.try_recv() {
                    Ok(Err(body_err)) => body_err,
                    _ => classify_client_error(&e),
                },
            })?;

        let resp = resp.map(|body| {
            crate::host::http::TimedBody::new(body, between_bytes_timeout).boxed_unsync()
        });

        Ok((resp, upload_io(upload_rx)))
    }
}

/// Supplies the TLS configuration a workload's outbound connections use.
///
/// A host that gives each workload its own client identity implements this;
/// one that does not passes an `Arc<rustls::ClientConfig>`, which implements
/// it by handing the same configuration to everyone.
///
/// Consulted when a workload's [`PooledClient`] is built, not per request, so
/// a configuration handed out here is the one every connection in that pool
/// negotiates with.
///
/// Must be cheap and must not block. It is called synchronously on the
/// runtime worker serving the workload's first outbound request, while the
/// client cache holds its per-key initialization lock, so reading a file or
/// fetching a secret here stalls that worker and serializes every concurrent
/// first request for the workload. Resolve credentials ahead of time and let
/// this hand back what is already loaded. Replace a credential *without* rebuilding the pool by
/// keeping one configuration per workload whose
/// [`rustls::client::ResolvesClientCert`] reads swappable state: rustls
/// consults that on every handshake, so a rotated credential applies to new
/// connections while established ones keep what they negotiated with.
///
/// `workload_id` is the host-assigned identifier described on
/// [`WorkloadClients::client`], never guest-controlled, which is what makes
/// it safe to key an identity on.
///
/// When [`Self::config_for`] returns a different `Arc` than
/// [`Self::host_config`], [`WorkloadClients`] keeps separate transports for
/// ordinary and secret-carrying requests and disables idle connection pooling
/// on both so idle sockets in one transport cannot starve the other under
/// their shared connection quota.
pub trait ClientTlsConfigResolver: Send + Sync + 'static {
    /// The configuration `workload_id`'s connections use.
    fn config_for(&self, workload_id: &str) -> Arc<rustls::ClientConfig>;

    /// The configuration for egress that belongs to no single workload.
    ///
    /// Reached through [`OutgoingHandler::client_tls_config`] on the gRPC
    /// fallback path, which only handlers that do not pool per workload take:
    /// [`DefaultOutgoingHandler`] answers gRPC from the workload's own pooled
    /// client, so it keeps that workload's identity.
    ///
    /// [`OutgoingHandler::client_tls_config`]: crate::host::http::OutgoingHandler::client_tls_config
    /// [`DefaultOutgoingHandler`]: crate::host::http::DefaultOutgoingHandler
    fn host_config(&self) -> Arc<rustls::ClientConfig>;

    /// The configuration `workload_id`'s HTTPS connections to `host:port` use
    /// when it differs from [`Self::config_for`], with when a connection made
    /// with it must close. `None` uses [`Self::config_for`].
    ///
    /// Asked once per new connection, so it must be as cheap as
    /// [`Self::config_for`], and the configuration and its end always describe
    /// the same credential. Connections are pooled per destination, so every
    /// connection a workload holds to one destination was made with the same
    /// answer for as long as the answer stays the same.
    ///
    /// A resolver that wraps another must forward this, `closes` included, or
    /// the identity the inner one presents is either lost or kept open past
    /// its expiry and revocation. Default: `None`, no per-destination overrides.
    fn destination_tls(
        &self,
        _workload_id: &str,
        _host: &str,
        _port: u16,
    ) -> Option<DestinationTls> {
        None
    }

    /// Resolves once [`Self::destination_tls`] has an override for a
    /// destination that has none now, so a connection made without it closes
    /// and the next one uses it. `None` when overrides are never added.
    ///
    /// Asked when a new connection has no override. One added in between must
    /// still resolve it. A resolver that wraps another must forward this.
    fn destination_tls_added(
        &self,
        _workload_id: &str,
        _host: &str,
        _port: u16,
    ) -> Option<ConnectionCloses> {
        None
    }

    /// Whether every per-destination override uses trust roots approved for
    /// host credentials. A resolver with workload-selected roots must leave
    /// this false, even when its default configuration matches the host's.
    fn host_trusts_destination_overrides(&self) -> bool {
        false
    }

    /// Changes whenever a client certificate `workload_id`'s connections
    /// present is replaced, such as a renewed host identity or workload SVID;
    /// `0` when none is ever replaced.
    ///
    /// When it rises, [`WorkloadClients`] replaces the workload's pooled
    /// clients, so no later request reuses a connection that presented the
    /// replaced certificate. Dropping the replaced clients closes their idle
    /// connections; requests already sent complete first. That is every pooled
    /// connection the workload holds, including ones that presented no
    /// certificate, so a rotation costs a reconnect per idle connection.
    ///
    /// Asked on every request, so it must be as cheap as
    /// [`Self::config_for`] and must not block. Only a rise matters: a
    /// resolver that wraps another must add the inner one's rotation to its
    /// own, or the inner one's renewals stop closing connections.
    fn rotation(&self, _workload_id: &str) -> u64 {
        0
    }

    /// The configuration part of [`Self::destination_tls`].
    fn config_for_destination(
        &self,
        workload_id: &str,
        host: &str,
        port: u16,
    ) -> Option<Arc<rustls::ClientConfig>> {
        self.destination_tls(workload_id, host, port)
            .map(|tls| tls.config)
    }
}

/// Resolves when a connection must close.
pub type ConnectionCloses = std::pin::Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

/// A destination's own TLS configuration, and when connections made with
/// it must close.
#[non_exhaustive]
pub struct DestinationTls {
    pub(crate) config: Arc<rustls::ClientConfig>,
    /// Resolves when a connection made with `config` must close, for example
    /// when the credential it presents expires or is revoked. The pool closes
    /// the connection then, idle or not.
    pub(crate) closes: Option<ConnectionCloses>,
}

impl DestinationTls {
    pub fn config(&self) -> &Arc<rustls::ClientConfig> {
        &self.config
    }
    pub fn with_close(mut self, closes: impl Future<Output = ()> + Send + Sync + 'static) -> Self {
        self.closes = Some(Box::pin(closes));
        self
    }

    /// A configuration whose connections stay valid while the pool keeps them.
    pub fn new(config: Arc<rustls::ClientConfig>) -> Self {
        Self {
            config,
            closes: None,
        }
    }
}

/// One outbound request, as a TLS selection sees it.
///
/// Non-exhaustive so the host can describe more of the request, such as the
/// workload a plugin is acting for, without breaking existing policies.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub struct TlsRequest<'a> {
    /// The host-assigned id of the caller whose pools and quota the request
    /// uses: a workload, or a plugin's egress caller.
    pub caller: &'a str,
    /// The destination.
    pub uri: &'a http::Uri,
}

impl<'a> TlsRequest<'a> {
    pub fn new(caller: &'a str, uri: &'a http::Uri) -> Self {
        Self { caller, uri }
    }
}

/// What a caller's TLS policy selects for one outbound destination.
#[derive(Clone)]
pub enum TlsSelection {
    /// Nothing specific: the caller's usual configuration.
    Default,
    /// The caller's usual server verification, presenting no client
    /// certificate even when its usual configuration holds one. For a caller
    /// whose policy grants it no identity toward this destination.
    WithoutIdentity,
    /// Connect with `config`. Connections are pooled apart per caller, `key`
    /// and `rotation`, so two selections never share a connection or a
    /// session. A replaced policy carries new keys, so it never reuses a
    /// connection its predecessor authenticated.
    Selected {
        key: Arc<str>,
        /// The credential `config` presents now, such as
        /// [`RotatingClientIdentity::rotation`]; `0` for one that never
        /// rotates. When a caller's first request under a higher rotation of
        /// `key` builds its pool, the caller's pools for lower rotations of
        /// `key` are dropped: no later request reuses a connection that
        /// presented the replaced credential, idle ones close, and requests
        /// already sent on them complete first.
        ///
        /// [`RotatingClientIdentity::rotation`]: crate::host::client_identity::RotatingClientIdentity::rotation
        rotation: u64,
        config: Arc<rustls::ClientConfig>,
    },
    /// Refuse the request, for the reason given.
    Refused(Arc<str>),
}

/// A caller's per-destination TLS: which trust verifies each destination and
/// which identity is presented to it — one decision with the grant that
/// allows the destination at all.
pub trait CallerTlsPolicy: Send + Sync + 'static {
    /// The TLS for `request`. Must not block.
    ///
    /// A selection that depends on more than the destination, such as the
    /// caller, must say so in its key, since the key is what keeps pools apart.
    fn select(&self, request: &TlsRequest<'_>) -> TlsSelection;
}

/// One configuration for every workload, which is what a host without
/// per-workload identity wants.
impl ClientTlsConfigResolver for Arc<rustls::ClientConfig> {
    fn config_for(&self, _workload_id: &str) -> Arc<rustls::ClientConfig> {
        Arc::clone(self)
    }

    fn host_config(&self) -> Arc<rustls::ClientConfig> {
        Arc::clone(self)
    }

    fn host_trusts_destination_overrides(&self) -> bool {
        true
    }

    fn destination_tls(&self, _: &str, _: &str, _: u16) -> Option<DestinationTls> {
        None
    }
}

/// `config` with its client certificate resolver replaced by one that never
/// presents a certificate.
fn without_identity(config: &rustls::ClientConfig) -> Arc<rustls::ClientConfig> {
    #[derive(Debug)]
    struct NoIdentity;
    impl rustls::client::ResolvesClientCert for NoIdentity {
        fn resolve(
            &self,
            _root_hint_subjects: &[&[u8]],
            _sigschemes: &[rustls::SignatureScheme],
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            None
        }

        fn has_certs(&self) -> bool {
            false
        }
    }
    let mut config = config.clone();
    config.client_auth_cert_resolver = Arc::new(NoIdentity);
    Arc::new(config)
}

/// Wraps a base [`ClientTlsConfigResolver`] so per-destination trust overrides
/// (such as private CAs) still apply while stripping any client certificate.
struct WithoutIdentityResolver(Arc<dyn ClientTlsConfigResolver>);

impl ClientTlsConfigResolver for WithoutIdentityResolver {
    fn config_for(&self, workload_id: &str) -> Arc<rustls::ClientConfig> {
        without_identity(&self.0.config_for(workload_id))
    }

    fn rotation(&self, workload_id: &str) -> u64 {
        self.0.rotation(workload_id)
    }

    fn host_config(&self) -> Arc<rustls::ClientConfig> {
        without_identity(&self.0.host_config())
    }

    fn host_trusts_destination_overrides(&self) -> bool {
        self.0.host_trusts_destination_overrides()
    }

    fn destination_tls(&self, workload_id: &str, host: &str, port: u16) -> Option<DestinationTls> {
        let mut dest = self.0.destination_tls(workload_id, host, port)?;
        dest.config = without_identity(&dest.config);
        Some(dest)
    }

    fn destination_tls_added(
        &self,
        workload_id: &str,
        host: &str,
        port: u16,
    ) -> Option<ConnectionCloses> {
        self.0.destination_tls_added(workload_id, host, port)
    }
}

/// Format an internal egress caller id for logs, replacing the plugin
/// namespace sentinel (`\u{1f}plugin\u{1f}<id>`) with `plugin:<id>`.
pub(crate) fn display_caller_id(id: &str) -> std::borrow::Cow<'_, str> {
    match id.strip_prefix("\u{1f}plugin\u{1f}") {
        Some(plugin) => std::borrow::Cow::Owned(format!("plugin:{plugin}")),
        None => std::borrow::Cow::Borrowed(id),
    }
}

/// Maximum number of per-selection TLS pools retained in [`WorkloadClients`].
const MAX_SELECTED_CLIENTS: u64 = 1024;

#[derive(Clone, Eq, Hash, PartialEq)]
enum SelectedPoolKey {
    WithoutIdentity,
    WithoutIdentitySecret,
    Selected(Arc<str>, u64),
}

/// The latest rotation selected, by caller and then by selection key.
type SelectedRotations = BTreeMap<String, BTreeMap<Arc<str>, u64>>;

#[derive(Clone, Eq, Hash, PartialEq)]
struct SelectedCacheKey {
    caller: Arc<str>,
    generation: u64,
    selection: SelectedPoolKey,
}

/// Per-workload pooled clients sharing one host-wide ceiling.
///
/// Each workload gets its own [`PooledClient`] (created lazily on first
/// request, evicted after [`WORKLOAD_CLIENT_IDLE`] without use), so a
/// workload reuses its own keep-alive connections but components never share
/// a TCP connection with each other. Every client draws new connections from
/// its own per-workload quota and from the shared host-wide ceiling (see
/// its workload's quota).
///
/// Cloning is cheap and shares the underlying client cache.
#[derive(Clone)]
pub struct WorkloadClients {
    tls: Arc<dyn ClientTlsConfigResolver>,
    /// Where each workload's allowance comes from. Held apart from
    /// [`Self::clients`] so that a client rebuilt for a workload draws on the
    /// same quota its predecessor did: a replaced client's connections keep
    /// their slots until they close, and those slots have to keep counting
    /// against the workload that opened them — a quota minted alongside each
    /// client would let one workload hold its `http` ceiling twice over while
    /// the old connections drain.
    quotas: Arc<crate::host::quota::QuotaRegistry>,
    /// Guest calls each workload may run at once, as declared by its
    /// component (see [`Self::set_call_concurrency`]), sizing its pools'
    /// idle caps. A workload absent here has not declared any, and gets
    /// [`MIN_IDLE_PER_AUTHORITY`].
    ///
    /// Kept outside the caches above because it is workload configuration
    /// rather than per-client state: it arrives when the workload binds,
    /// before any request builds a client, and is dropped when it unbinds.
    call_concurrency: Arc<std::sync::RwLock<BTreeMap<String, usize>>>,
    clients: moka::sync::Cache<String, Arc<WorkloadClient>>,
    /// Per-caller active generation for `selected_clients`. Removed on
    /// `invalidate` and allocated monotonically from `next_selected_generation`,
    /// keeping the map bounded to live callers while preventing stale concurrent
    /// insertions from being hit after invalidation.
    selected_generations: Arc<std::sync::RwLock<BTreeMap<String, u64>>>,
    next_selected_generation: Arc<std::sync::atomic::AtomicU64>,
    selected_clients: moka::sync::Cache<SelectedCacheKey, PooledClient>,
    /// The latest [`TlsSelection::Selected`] rotation each caller has
    /// selected, by key. A request that read an earlier rotation uses the
    /// latest one's pool, so a retired pool is not rebuilt. Removed with the
    /// caller on `invalidate`.
    selected_rotations: Arc<std::sync::Mutex<SelectedRotations>>,
    /// The address check every client's new connections pass; see
    /// [`Self::install_egress_gate`].
    egress: Arc<OnceLock<EgressAddressGate>>,
    /// The host's workload identities; see [`Self::install_workload_credentials`].
    identity: Arc<OnceLock<crate::host::workload_identity::WorkloadCredentials>>,
    /// The dynamic resolver connections share, including before identity installation.
    identified: Arc<OnceLock<Arc<dyn ClientTlsConfigResolver>>>,
    /// Unbinds whose invalidated clients have not been dropped yet. Non-zero
    /// while a task is dropping them, so a burst of unbinds runs one task
    /// rather than one each.
    release_pending: Arc<std::sync::atomic::AtomicUsize>,
}

struct DeferredIdentityTls {
    inner: Arc<dyn ClientTlsConfigResolver>,
    identity: Arc<OnceLock<crate::host::workload_identity::WorkloadCredentials>>,
    identified: OnceLock<Arc<dyn ClientTlsConfigResolver>>,
}

impl ClientTlsConfigResolver for DeferredIdentityTls {
    fn config_for(&self, workload_id: &str) -> Arc<rustls::ClientConfig> {
        self.inner.config_for(workload_id)
    }
    fn rotation(&self, workload_id: &str) -> u64 {
        // Once credentials are installed, the identified resolver wraps
        // `inner` and adds its rotation, so it is not counted twice.
        match self.identity.get() {
            Some(credentials) => self
                .identified
                .get_or_init(|| credentials.tls_resolver(Arc::clone(&self.inner)))
                .rotation(workload_id),
            None => self.inner.rotation(workload_id),
        }
    }
    fn host_config(&self) -> Arc<rustls::ClientConfig> {
        self.inner.host_config()
    }
    fn host_trusts_destination_overrides(&self) -> bool {
        self.inner.host_trusts_destination_overrides()
    }
    fn destination_tls(&self, workload_id: &str, host: &str, port: u16) -> Option<DestinationTls> {
        match self.identity.get() {
            Some(credentials) => self
                .identified
                .get_or_init(|| credentials.tls_resolver(Arc::clone(&self.inner)))
                .destination_tls(workload_id, host, port),
            None => self.inner.destination_tls(workload_id, host, port),
        }
    }
    fn destination_tls_added(
        &self,
        workload_id: &str,
        host: &str,
        port: u16,
    ) -> Option<ConnectionCloses> {
        match self.identity.get() {
            Some(credentials) => self
                .identified
                .get_or_init(|| credentials.tls_resolver(Arc::clone(&self.inner)))
                .destination_tls_added(workload_id, host, port),
            None => self.inner.destination_tls_added(workload_id, host, port),
        }
    }
}

struct WorkloadClient {
    regular: PooledClient,
    secret: PooledClient,
    /// The resolver's [`ClientTlsConfigResolver::rotation`] when this was
    /// built.
    rotation: u64,
}

impl WorkloadClient {
    fn new(
        workload_tls: Arc<rustls::ClientConfig>,
        host_tls: Arc<rustls::ClientConfig>,
        mut bounds: ClientBounds,
        host_trusts_overrides: bool,
        identity: &Arc<OnceLock<crate::host::workload_identity::WorkloadCredentials>>,
        rotation: u64,
    ) -> Self {
        if host_trusts_overrides && Arc::ptr_eq(&workload_tls, &host_tls) {
            let regular = PooledClient::bounded(workload_tls, bounds);
            return Self {
                secret: regular.clone(),
                regular,
                rotation,
            };
        }

        // Connections authenticated under different TLS configurations
        // cannot be shared. With one quota for both clients, a retained idle
        // socket would deny capacity to the other client even if it had
        // no active request. Retain HTTP/2 pools only during active RPCs.
        bounds.idle_per_authority = 0;
        let regular = PooledClient::bounded(workload_tls, bounds.clone());
        if !host_trusts_overrides {
            bounds.policy.destination_tls = Some(Arc::new(DeferredIdentityTls {
                inner: Arc::new(Arc::clone(&host_tls)),
                identity: Arc::clone(identity),
                identified: OnceLock::new(),
            }));
        }
        Self {
            regular,
            secret: PooledClient::bounded(host_tls, bounds),
            rotation,
        }
    }
}

/// Owns maintenance before it is queued, including if the runtime cancels it
/// before the blocking closure starts. Cancellation still drains the pending
/// invalidations, so their clients do not wait for another cache access.
struct ReleaseOwner {
    clients: moka::sync::Cache<String, Arc<WorkloadClient>>,
    selected_clients: moka::sync::Cache<SelectedCacheKey, PooledClient>,
    pending: Arc<std::sync::atomic::AtomicUsize>,
    armed: bool,
}

impl ReleaseOwner {
    fn release(&mut self) {
        use std::sync::atomic::Ordering;
        if !self.armed {
            return;
        }
        while self.armed {
            let seen = self.pending.load(Ordering::Acquire);
            self.clients.run_pending_tasks();
            self.selected_clients.run_pending_tasks();
            // An unbind during this pass left its invalidation to us. Keep
            // ownership until a complete pass has caught up with every one.
            if self
                .pending
                .compare_exchange(seen, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // A new owner can start immediately after the exchange.
                self.armed = false;
            }
        }
        reclaim_removed_entries();
    }
}

/// Run the drops of entries the caches above have removed.
///
/// moka frees a removed entry through crossbeam-epoch, which defers the
/// value's drop until the global epoch has advanced twice. On a quiet host
/// only moka's own maintenance advances it, with no margin, so a removed pool,
/// and the idle connections that presented a replaced credential, could stay
/// open until they time out. Each flush hands this thread's deferred drops to
/// the global collector and tries one advance, so three run them once no
/// other thread holds the epoch back.
fn reclaim_removed_entries() {
    for _ in 0..3 {
        crossbeam_epoch::pin().flush();
    }
}

impl Drop for ReleaseOwner {
    fn drop(&mut self) {
        self.release();
    }
}

impl WorkloadClients {
    /// Create a per-workload client cache using the given TLS configuration
    /// for HTTPS and a private quota registry of default size.
    pub fn new(tls: Arc<rustls::ClientConfig>) -> Self {
        Self::with_quotas(
            tls,
            crate::host::quota::QuotaRegistry::new(
                Default::default(),
                Some(crate::host::quota::default_max_connections()),
            ),
        )
    }

    /// The registry these clients draw on.
    pub fn quotas(&self) -> &Arc<crate::host::quota::QuotaRegistry> {
        &self.quotas
    }

    /// Create a per-workload client cache drawing on `quotas`.
    ///
    /// Pass the host's one registry, the same one the socket policy and the
    /// published-port publisher use, so a workload's HTTP pool and its raw
    /// sockets are bounded by one configured allowance rather than two.
    pub fn with_quotas(
        tls: Arc<rustls::ClientConfig>,
        quotas: Arc<crate::host::quota::QuotaRegistry>,
    ) -> Self {
        Self::with_tls_config_resolver(Arc::new(tls), quotas)
    }

    /// Create a per-workload client cache that resolves a TLS configuration
    /// per workload, so each can present its own client identity.
    ///
    /// Otherwise identical to [`Self::with_quotas`], which is this with a
    /// resolver that answers every workload the same way. For any workload
    /// whose resolved configuration differs from
    /// [`ClientTlsConfigResolver::host_config`], idle connection pooling is
    /// disabled on both its regular and secret-carrying transports so neither
    /// can pin connection quota slots away from the other.
    pub fn with_tls_config_resolver(
        tls: Arc<dyn ClientTlsConfigResolver>,
        quotas: Arc<crate::host::quota::QuotaRegistry>,
    ) -> Self {
        Self {
            tls,
            quotas,
            call_concurrency: Arc::new(std::sync::RwLock::new(BTreeMap::new())),
            release_pending: Arc::default(),
            selected_generations: Arc::default(),
            next_selected_generation: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            selected_rotations: Arc::default(),
            selected_clients: moka::sync::Cache::builder()
                .max_capacity(MAX_SELECTED_CLIENTS)
                .time_to_idle(WORKLOAD_CLIENT_IDLE)
                .build(),
            clients: moka::sync::Cache::builder()
                .time_to_idle(WORKLOAD_CLIENT_IDLE)
                .build(),
            egress: Arc::default(),
            identity: Arc::default(),
            identified: Arc::default(),
        }
    }

    /// Check every address these clients connect to against `gate`.
    ///
    /// Applies to clients already built as well as later ones. The first gate
    /// installed stays: it is the host's, and one host builds one. Returns
    /// whether this call installed it.
    pub fn install_egress_gate(&self, gate: EgressAddressGate) -> bool {
        self.egress.set(gate).is_ok()
    }

    /// Share `cell` as this cache's gate, so a cache rebuilt from another
    /// keeps whatever gate the old one had or is later given.
    pub(crate) fn with_egress_gate_cell(mut self, cell: Arc<OnceLock<EgressAddressGate>>) -> Self {
        self.egress = cell;
        self
    }

    /// Present the X.509-SVIDs `credentials` holds to each workload's granted
    /// mTLS destinations, including for clients already built; the first
    /// installed stays. Returns whether this call installed it.
    pub fn install_workload_credentials(
        &self,
        credentials: crate::host::workload_identity::WorkloadCredentials,
    ) -> bool {
        self.identity.set(credentials).is_ok()
    }

    /// Share `cell` as this cache's identities, as [`Self::with_egress_gate_cell`].
    pub(crate) fn with_identity_cell(
        mut self,
        cell: Arc<OnceLock<crate::host::workload_identity::WorkloadCredentials>>,
    ) -> Self {
        self.identity = cell;
        self.identified = Arc::default();
        self
    }

    /// The resolver connections use: [`Self::tls_config_resolver`], wrapped
    /// to present workload identity once that is installed.
    pub(crate) fn resolver(&self) -> Arc<dyn ClientTlsConfigResolver> {
        Arc::clone(self.identified.get_or_init(|| {
            Arc::new(DeferredIdentityTls {
                inner: Arc::clone(&self.tls),
                identity: Arc::clone(&self.identity),
                identified: OnceLock::new(),
            })
        }))
    }

    /// Record how many guest calls `workload_id` may run at once — call when
    /// the workload binds, before it serves anything.
    ///
    /// This sizes the idle cap of the pools built for it (see
    /// [`idle_per_authority`]): a component that keeps `pool_size` instances
    /// warm, each taking `max_concurrency` calls, bursts that many concurrent
    /// guest calls, and each of those may have several outbound requests in
    /// flight. Sizing off a fixed number instead leaves such a component
    /// churning connections once its burst outgrows it.
    ///
    /// Takes effect when the workload's client is next built; a client
    /// already serving it keeps the cap it was built with, so this is worth
    /// calling before the first request rather than after.
    pub fn set_call_concurrency(&self, workload_id: &str, calls: usize) {
        let mut declared = self
            .call_concurrency
            .write()
            .unwrap_or_else(|e| e.into_inner());
        // A workload's components each declare their own concurrency and
        // share one pool, so the busiest is what the pool has to size for.
        let entry = declared.entry(workload_id.to_string()).or_insert(calls);
        *entry = (*entry).max(calls);
    }

    /// The pooled client for `workload_id`, created on first use.
    ///
    /// `workload_id` is a trust boundary: it must be the host-assigned,
    /// unique identifier of the workload instance — never empty, never
    /// derived from guest-controllable data. Two callers presenting the same
    /// ID share keep-alive connections (see [`crate::host::http::OutgoingHandler`]).
    pub fn client(&self, workload_id: &str) -> PooledClient {
        self.cached(workload_id).regular.clone()
    }

    /// The client for `workload_id`'s requests that carry a secret.
    ///
    /// Uses the host's roots and any host-approved destination identity. The
    /// two clients share the workload's quota, and share a pool only when
    /// both their base configuration and destination trust permit it.
    /// Separate pools retain no idle connections.
    pub fn client_carrying_secret(&self, workload_id: &str) -> PooledClient {
        self.cached(workload_id).secret.clone()
    }

    fn cached(&self, workload_id: &str) -> Arc<WorkloadClient> {
        // Read before the client is looked up, so a client built for an
        // earlier rotation is never mistaken for a current one.
        let rotation = self.resolver().rotation(workload_id);
        if let Some(client) = self.clients.get(workload_id)
            && client.rotation >= rotation
        {
            return client;
        }
        let build = || {
            let quota = self.quotas.for_guest(workload_id);
            let calls = self
                .call_concurrency
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(workload_id)
                .copied()
                .unwrap_or(1);
            Arc::new(WorkloadClient::new(
                self.tls.config_for(workload_id),
                self.tls.host_config(),
                ClientBounds {
                    workload: Some(Arc::from(workload_id)),
                    quota,
                    permit_wait: self.quotas.http_wait(),
                    idle_per_authority: idle_per_authority(
                        calls,
                        self.quotas.limits().outbound_http,
                    ),
                    policy: ConnectPolicy {
                        gate: Arc::clone(&self.egress),
                        destination_tls: Some(self.resolver()),
                    },
                },
                self.tls.host_trusts_destination_overrides(),
                &self.identity,
                rotation,
            ))
        };
        // A client built before a credential was replaced holds connections
        // that presented it: replace the client, which closes its idle
        // connections once dropped. Requests already sent hold their own.
        let replaced = std::cell::Cell::new(false);
        let result =
            self.clients
                .entry_by_ref(workload_id)
                .and_compute_with(|current| match current {
                    Some(current) if current.value().rotation >= rotation => {
                        moka::ops::compute::Op::Nop
                    }
                    current => {
                        replaced.set(current.is_some());
                        moka::ops::compute::Op::Put(build())
                    }
                });
        if replaced.get() {
            drop(self.release_invalidated());
        }
        match result {
            moka::ops::compute::CompResult::Inserted(entry)
            | moka::ops::compute::CompResult::ReplacedWith(entry)
            | moka::ops::compute::CompResult::Unchanged(entry) => entry.into_value(),
            moka::ops::compute::CompResult::StillNone(_)
            | moka::ops::compute::CompResult::Removed(_) => {
                unreachable!("the computation always leaves a client")
            }
        }
    }

    /// The pooled client for `workload_id`'s request to `uri`: [`Self::client`],
    /// unless the caller's `policy` selects other TLS
    /// for that destination. A selection gets a pool of its own, drawing on the
    /// same quota as the workload's other connections.
    ///
    /// # Errors
    ///
    /// The selection refused the request; the reason is returned.
    pub fn client_for(
        &self,
        workload_id: &str,
        uri: &http::Uri,
        policy: Option<&dyn CallerTlsPolicy>,
    ) -> Result<PooledClient, Arc<str>> {
        self.client_with(workload_id, self.selection(workload_id, uri, policy))
    }

    /// The caller policy's TLS decision for this request. Without a policy,
    /// the connector uses the resolver's current destination configuration
    /// and credential lifetime on each new connection.
    pub fn selection(
        &self,
        workload_id: &str,
        uri: &http::Uri,
        policy: Option<&dyn CallerTlsPolicy>,
    ) -> TlsSelection {
        let request = TlsRequest::new(workload_id, uri);
        match policy {
            Some(policy) => policy.select(&request),
            None => TlsSelection::Default,
        }
    }

    /// The pooled client for a decision [`Self::selection`] already made.
    ///
    /// # Errors
    ///
    /// The decision refused the request; the reason is returned.
    pub fn client_with(
        &self,
        workload_id: &str,
        selection: TlsSelection,
    ) -> Result<PooledClient, Arc<str>> {
        match selection {
            TlsSelection::Default => Ok(self.client(workload_id)),
            TlsSelection::WithoutIdentity => Ok(self.selected_pool(
                workload_id,
                SelectedPoolKey::WithoutIdentity,
                || without_identity(&self.tls.config_for(workload_id)),
            )),
            TlsSelection::Selected {
                key,
                rotation,
                config,
            } => Ok(self.selected_pool(
                workload_id,
                SelectedPoolKey::Selected(key, rotation),
                || config,
            )),
            TlsSelection::Refused(reason) => Err(reason),
        }
    }

    /// The secret-carrying pooled client under a caller TLS `selection`.
    ///
    /// Preserves the secret-carrying TLS invariants: `Default` uses
    /// [`Self::client_carrying_secret`], and `WithoutIdentity` uses the host's
    /// own root configuration (`host_config()`) without any client certificate
    /// and applies base per-destination overrides only when
    /// `host_trusts_destination_overrides()` is true.
    ///
    /// # Errors
    ///
    /// The decision refused the request; the reason is returned.
    pub fn client_carrying_secret_with(
        &self,
        workload_id: &str,
        selection: TlsSelection,
    ) -> Result<PooledClient, Arc<str>> {
        match selection {
            TlsSelection::Default => Ok(self.client_carrying_secret(workload_id)),
            TlsSelection::WithoutIdentity => Ok(self.selected_pool(
                workload_id,
                SelectedPoolKey::WithoutIdentitySecret,
                || without_identity(&self.tls.host_config()),
            )),
            TlsSelection::Selected {
                key,
                rotation,
                config,
            } => Ok(self.selected_pool(
                workload_id,
                SelectedPoolKey::Selected(key, rotation),
                || config,
            )),
            TlsSelection::Refused(reason) => Err(reason),
        }
    }

    fn selected_pool(
        &self,
        workload_id: &str,
        selection: SelectedPoolKey,
        config: impl FnOnce() -> Arc<rustls::ClientConfig>,
    ) -> PooledClient {
        let (selection, rotated) = self.latest_rotation(workload_id, selection);
        let existing_gen = self
            .selected_generations
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(workload_id)
            .copied();
        if let Some(generation) = existing_gen {
            let cache_key = SelectedCacheKey {
                caller: Arc::from(workload_id),
                generation,
                selection: selection.clone(),
            };
            if let Some(client) = self.selected_clients.get(&cache_key) {
                return client;
            }
        }
        let generation = {
            let mut generations = self
                .selected_generations
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *generations
                .entry(workload_id.to_string())
                .or_insert_with(|| {
                    self.next_selected_generation
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                })
        };
        let destination_tls = match &selection {
            SelectedPoolKey::WithoutIdentity => {
                Some(Arc::new(WithoutIdentityResolver(Arc::clone(&self.tls)))
                    as Arc<dyn ClientTlsConfigResolver>)
            }
            SelectedPoolKey::WithoutIdentitySecret
                if self.tls.host_trusts_destination_overrides() =>
            {
                Some(Arc::new(WithoutIdentityResolver(Arc::clone(&self.tls)))
                    as Arc<dyn ClientTlsConfigResolver>)
            }
            SelectedPoolKey::WithoutIdentitySecret | SelectedPoolKey::Selected(..) => None,
        };
        let cache_key = SelectedCacheKey {
            caller: Arc::from(workload_id),
            generation,
            selection,
        };
        let quota = self.quotas.for_guest(workload_id);
        let calls = self
            .call_concurrency
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(workload_id)
            .copied()
            .unwrap_or(1);
        let idle = idle_per_authority(calls, self.quotas.limits().outbound_http);
        let built = cache_key.clone();
        let entry = self.selected_clients.entry(cache_key).or_insert_with(|| {
            PooledClient::bounded(
                config(),
                ClientBounds {
                    workload: Some(Arc::from(workload_id)),
                    quota,
                    permit_wait: self.quotas.http_wait(),
                    idle_per_authority: idle,
                    policy: ConnectPolicy {
                        gate: Arc::clone(&self.egress),
                        destination_tls,
                    },
                },
            )
        });
        if let SelectedPoolKey::Selected(key, rotation) = &built.selection {
            // A higher rotation's first request retires the lower rotations'
            // pools, so connections that presented a replaced credential are
            // not kept idle until they time out. Dropping a pool closes its
            // idle connections; a request already sent holds its own and
            // completes.
            if rotated {
                self.retire_selected(|cached| {
                    cached.caller == built.caller
                        && matches!(
                            &cached.selection,
                            SelectedPoolKey::Selected(other, earlier)
                                if other == key && earlier < rotation
                        )
                });
            } else if entry.is_fresh() && self.latest_rotation_of(workload_id, key) > *rotation {
                // A higher rotation was recorded after this request read the
                // latest, and its retirement may have run before this pool
                // was cached. This request still uses it; no later one will.
                self.selected_clients.invalidate(&built);
                drop(self.release_invalidated());
            }
        }
        entry.into_value()
    }

    /// `selection` raised to the latest rotation `workload_id` has selected
    /// for its key, recording it, and whether it is a new latest.
    fn latest_rotation(
        &self,
        workload_id: &str,
        selection: SelectedPoolKey,
    ) -> (SelectedPoolKey, bool) {
        let SelectedPoolKey::Selected(key, rotation) = selection else {
            return (selection, false);
        };
        let mut rotations = self
            .selected_rotations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = match rotations.get_mut(workload_id) {
            Some(keys) => keys.get_mut(&*key),
            None => None,
        };
        match latest {
            Some(latest) if rotation > *latest => {
                *latest = rotation;
                (SelectedPoolKey::Selected(key, rotation), true)
            }
            Some(latest) => {
                let latest = *latest;
                (SelectedPoolKey::Selected(key, latest), false)
            }
            None => {
                rotations
                    .entry(workload_id.to_string())
                    .or_default()
                    .insert(Arc::clone(&key), rotation);
                (SelectedPoolKey::Selected(key, rotation), false)
            }
        }
    }

    fn latest_rotation_of(&self, workload_id: &str, key: &str) -> u64 {
        self.selected_rotations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(workload_id)
            .and_then(|keys| keys.get(key))
            .copied()
            .unwrap_or_default()
    }

    /// Drop `workload_id`'s pooled client — call when the workload stops.
    ///
    /// Closes the client's idle connections and releases their
    /// quota slots (in-flight requests hold their own clone
    /// of the client and complete unaffected; their connections close, and
    /// release their permits, when those requests finish). A subsequent
    /// [`Self::client`] call for the same ID builds a fresh client with a
    /// fresh connection pool.
    ///
    /// Draining connections keep the workload's quota alive until they close.
    pub fn invalidate(&self, workload_id: &str) {
        self.clients.invalidate(workload_id);
        // A scan of the whole cache, so only for a caller that has selected
        // pools; most workloads never do.
        let invalidated_gen = self
            .selected_generations
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(workload_id);
        if let Some(prev_gen) = invalidated_gen {
            self.retire_selected(|key| &*key.caller == workload_id && key.generation <= prev_gen);
        }
        self.call_concurrency
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(workload_id);
        self.selected_rotations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(workload_id);
        drop(self.release_invalidated());
    }

    /// Remove every selected pool `retired` matches.
    ///
    /// Removes them directly rather than through moka's
    /// `invalidate_entries_if`, whose maintenance scans the cache in batches
    /// and stops at the first batch that removes nothing, so a match further
    /// in could wait for another cache access.
    fn retire_selected(&self, retired: impl Fn(&SelectedCacheKey) -> bool) {
        for (key, _) in &self.selected_clients {
            if retired(&key) {
                self.selected_clients.invalidate(&*key);
            }
        }
        drop(self.release_invalidated());
    }

    /// Drop invalidated clients now rather than on the next cache access.
    ///
    /// moka may defer dropping an evicted value to a maintenance pass, and
    /// until then its pool keeps its idle connections, and the permits they
    /// pin. Running that pass inline put the whole cache's pending work on
    /// every unbind, so it runs off the caller's thread, on one task at a time
    /// that keeps passing until no unbind arrived during its last pass.
    fn release_invalidated(&self) -> Option<tokio::task::JoinHandle<()>> {
        use std::sync::atomic::Ordering;
        // Only the unbind that finds nothing pending starts a task: a burst
        // otherwise spawned one blocking task per unbind, each queueing on
        // moka's maintenance lock behind the last.
        if self.release_pending.fetch_add(1, Ordering::AcqRel) != 0 {
            return None;
        }
        let mut owner = ReleaseOwner {
            clients: self.clients.clone(),
            selected_clients: self.selected_clients.clone(),
            pending: Arc::clone(&self.release_pending),
            armed: true,
        };
        let release = move || owner.release();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => Some(runtime.spawn_blocking(release)),
            Err(_) => {
                let mut release = release;
                release();
                None
            }
        }
    }

    /// The TLS configuration for egress belonging to no single workload.
    ///
    /// Not necessarily what any given workload's connections use: a host with
    /// per-workload identities resolves those in [`Self::client`]. See
    /// [`ClientTlsConfigResolver::host_config`].
    pub fn tls_config(&self) -> Arc<rustls::ClientConfig> {
        self.tls.host_config()
    }

    /// The resolver these clients draw their configurations from.
    ///
    /// Rebuilding a cache (as [`DefaultOutgoingHandler::with_quotas`] does)
    /// has to carry this over: taking [`Self::tls_config`] instead would
    /// collapse every workload onto the host-wide configuration.
    ///
    /// [`DefaultOutgoingHandler::with_quotas`]: crate::host::http::DefaultOutgoingHandler::with_quotas
    pub fn tls_config_resolver(&self) -> Arc<dyn ClientTlsConfigResolver> {
        Arc::clone(&self.tls)
    }
}

/// What bounds a pooled client's new connections.
#[derive(Clone)]
struct ClientBounds {
    workload: Option<Arc<str>>,
    quota: crate::host::quota::GuestConnectionQuota,
    permit_wait: Duration,
    idle_per_authority: usize,
    policy: ConnectPolicy,
}

/// Connector that gates every *new* connection on the host's
/// [`EgressAddressGate`] and on a per-workload and a host-wide semaphore (see
/// [`crate::host::quota`]). Reusing an idle pooled connection bypasses the
/// connector entirely, so it needs no permit and no second address check: the
/// address was checked when the connection was made. When pooling is enabled,
/// Hyper races this connector against checkout from the same pool.
#[derive(Clone)]
struct BoundedConnector {
    /// Offers the pool's ALPN; see [`with_alpn`].
    tls: Arc<rustls::ClientConfig>,
    alpn: Alpn,
    policy: ConnectPolicy,
    /// The workload this connector belongs to, named in the exhaustion
    /// warning. `None` for a standalone [`PooledClient::new`] client.
    workload: Option<Arc<str>>,
    quota: crate::host::quota::GuestConnectionQuota,
    permit_wait: Duration,
    /// When this workload last logged permit exhaustion; see
    /// [`warn_permits_exhausted`].
    last_permit_warning: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
}

/// What every new connection a client makes is checked or configured by.
#[derive(Clone, Default)]
struct ConnectPolicy {
    /// Installed by the host once it is built; read on every connect, so a
    /// client built before that still applies it. Empty checks nothing.
    gate: Arc<OnceLock<EgressAddressGate>>,
    /// Asked on every HTTPS connect for a configuration of its own for the
    /// destination; see [`ClientTlsConfigResolver::destination_tls`].
    destination_tls: Option<Arc<dyn ClientTlsConfigResolver>>,
}

impl BoundedConnector {
    /// The TLS configuration for a new connection to `uri`, and when the
    /// connection must close.
    fn tls_for(
        &self,
        uri: &hyper::Uri,
        port: u16,
    ) -> (Arc<rustls::ClientConfig>, Option<ConnectionCloses>) {
        let (Some(resolver), Some(workload), Some(host)) = (
            &self.policy.destination_tls,
            self.workload.as_deref(),
            uri.host()
                .filter(|_| uri.scheme() == Some(&hyper::http::uri::Scheme::HTTPS)),
        ) else {
            return (Arc::clone(&self.tls), None);
        };
        match resolver.destination_tls(workload, host, port) {
            Some(tls) => (
                with_alpn(&without_resumption(&tls.config), self.alpn),
                tls.closes,
            ),
            None => (
                Arc::clone(&self.tls),
                resolver.destination_tls_added(workload, host, port),
            ),
        }
    }
}

impl tower_service::Service<hyper::Uri> for BoundedConnector {
    type Response = PermittedStream;
    type Error = BoxError;
    type Future = std::pin::Pin<Box<dyn Future<Output = Result<PermittedStream, BoxError>> + Send>>;

    /// Always ready: each connect builds its own inner connector.
    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: hyper::Uri) -> Self::Future {
        if uri
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Box::pin(async {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "userinfo is not allowed in an outgoing authority",
                )
                .into())
            });
        }
        let gate = self.policy.gate.get().cloned();
        let port = uri.port_u16().unwrap_or(
            match uri.scheme() == Some(&hyper::http::uri::Scheme::HTTPS) {
                true => 443,
                false => 80,
            },
        );
        // The resolver is per connect because it has to know the port, which
        // hyper-util does not pass it, to judge the host's own ports.
        let mut http = HttpConnector::new_with_resolver(GatedResolver {
            gate: gate.clone(),
            port,
            inner: hyper_util::client::legacy::connect::dns::GaiResolver::new(),
        });
        // The inner connector sees https URIs too; scheme handling belongs
        // to the wrapping HttpsConnector.
        http.enforce_http(false);
        http.set_nodelay(true);
        // Pin the identity to this attempt, including time spent waiting for quota.
        let (tls, mut closes) = self.tls_for(&uri, port);
        let mut inner = hyper_rustls::HttpsConnector::from((CanonicalHttpConnector(http), tls));
        let workload = self.workload.clone();
        let quota = self.quota.clone();
        let permit_wait = self.permit_wait;
        let last_permit_warning = self.last_permit_warning.clone();
        Box::pin(async move {
            // hyper-util connects to an address literal without resolving it,
            // so the resolver never sees one. Judged before a permit is taken,
            // so a refusal spends no quota.
            if let (Some(gate), Some(ip)) = (&gate, uri_ip(&uri)) {
                let addr = SocketAddr::new(ip.to_canonical(), port);
                if addr.ip().is_loopback() {
                    gate.check_host_loopback(addr)?;
                } else {
                    gate.filter([addr])?;
                }
            }
            let connect = async {
                let slot = quota
                    .acquire_outbound_http(permit_wait)
                    .await
                    .ok_or_else(|| {
                        warn_permits_exhausted(&last_permit_warning, workload.as_deref(), &quota);
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "outbound connection limit reached (per-workload or host-wide)",
                        )
                    })?;
                let stream = tower_service::Service::call(&mut inner, uri).await?;
                Ok::<_, BoxError>((stream, slot))
            };
            let (inner, slot) = match &mut closes {
                Some(deadline) => tokio::select! {
                    biased;
                    () = deadline => return Err(credential_expired().into()),
                    result = connect => result?,
                },
                None => connect.await?,
            };
            Ok(PermittedStream {
                inner,
                closes: closes.map(futures::FutureExt::fuse),
                _slot: slot,
            })
        })
    }
}

/// The host part of `uri` when it is an address literal.
fn uri_ip(uri: &hyper::Uri) -> Option<std::net::IpAddr> {
    uri.host()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()
}

/// Canonicalize the TCP destination below the TLS connector, so a mapped
/// IPv4 address uses an IPv4 socket even on IPv6-only Windows sockets. TLS
/// verification, the HTTP Host header, and the pool key keep the original URI.
#[derive(Clone)]
struct CanonicalHttpConnector(HttpConnector<GatedResolver>);

impl tower_service::Service<hyper::Uri> for CanonicalHttpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = std::pin::Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        tower_service::Service::poll_ready(&mut self.0, cx).map_err(Into::into)
    }

    fn call(&mut self, uri: hyper::Uri) -> Self::Future {
        let uri = match canonical_tcp_uri(uri) {
            Ok(uri) => uri,
            Err(error) => return Box::pin(async { Err(error) }),
        };
        let connecting = tower_service::Service::call(&mut self.0, uri);
        Box::pin(async move { connecting.await.map_err(Into::into) })
    }
}

fn canonical_tcp_uri(uri: hyper::Uri) -> Result<hyper::Uri, BoxError> {
    let Some(ip) = uri_ip(&uri) else {
        return Ok(uri);
    };
    let canonical = ip.to_canonical();
    if canonical == ip {
        return Ok(uri);
    }
    let authority = match uri.port_u16() {
        Some(port) => format!("{canonical}:{port}"),
        None => canonical.to_string(),
    };
    let mut parts = uri.into_parts();
    parts.authority = Some(authority.parse()?);
    Ok(hyper::Uri::from_parts(parts)?)
}

/// Name resolution that hands the connector only the addresses the host's
/// [`EgressAddressGate`] permits, so the connection lands on an address that
/// was checked rather than on one resolved separately.
#[derive(Clone)]
struct GatedResolver {
    gate: Option<EgressAddressGate>,
    /// The destination port, which the address check needs and a resolver is
    /// otherwise never told.
    port: u16,
    inner: hyper_util::client::legacy::connect::dns::GaiResolver,
}

impl tower_service::Service<hyper_util::client::legacy::connect::dns::Name> for GatedResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = BoxError;
    type Future = std::pin::Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, name: hyper_util::client::legacy::connect::dns::Name) -> Self::Future {
        if let Some(addrs) = http_loopback_addrs(name.as_str(), self.port) {
            let decision = self.gate.as_ref().map_or(Ok(()), |gate| {
                addrs
                    .iter()
                    .try_for_each(|addr| gate.check_host_loopback(*addr))
            });
            return Box::pin(async move {
                decision?;
                Ok(addrs.into_iter())
            });
        }
        if let Some(addr) = host_loopback_addr(name.as_str(), self.port) {
            let decision = self
                .gate
                .as_ref()
                .map_or(Ok(()), |gate| gate.check_host_loopback(addr));
            return Box::pin(async move {
                decision?;
                Ok(vec![addr].into_iter())
            });
        }
        let resolving = self.inner.call(name);
        let gate = self.gate.clone();
        let port = self.port;
        Box::pin(async move {
            let resolved = resolving
                .await?
                .map(|addr| SocketAddr::new(addr.ip(), port));
            // The refusal itself is the error, not an `io::Error` around it:
            // `io::Error::source` skips what it wraps, and the send path finds
            // this by walking sources.
            let permitted = match &gate {
                Some(gate) => gate.filter(resolved)?,
                None => resolved.collect(),
            };
            Ok(permitted.into_iter())
        })
    }
}

/// Log that a connect attempt gave up waiting for quota
/// permits. The guest only sees a generic connect timeout, so this is the
/// operator's signal that the connection quota — not the upstream server —
/// is what failed the request; whichever reported count is 0 is the
/// exhausted quota.
///
/// Rate-limited to one line per [`PERMIT_WARN_INTERVAL`] *per workload*: a
/// saturated quota times out every parked connect attempt in the same
/// instant (including attempts hyper abandoned after idle-connection reuse
/// won the checkout race), so an unthrottled log would flood. Throttling per
/// workload rather than host-wide keeps one workload that pins its own quota
/// from masking another workload's report of the host-wide cap.
fn warn_permits_exhausted(
    last_warning: &std::sync::Mutex<Option<std::time::Instant>>,
    workload: Option<&str>,
    quota: &crate::host::quota::GuestConnectionQuota,
) {
    let mut last = last_warning.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_none_or(|at| at.elapsed() >= PERMIT_WARN_INTERVAL) {
        *last = Some(std::time::Instant::now());
        drop(last);
        warn!(
            workload_id = %workload.map_or(std::borrow::Cow::Borrowed("<none>"), display_caller_id),
            workload_permits_available = quota.outbound_http_available(),
            // An unset host-wide ceiling reads as unbounded, keeping the
            // field numeric for log pipelines that alert on it.
            global_permits_available = quota
                .global_permits()
                .map_or(tokio::sync::Semaphore::MAX_PERMITS, |permits| {
                    permits.available_permits()
                }),
            "outbound connect timed out waiting for a connection permit; \
             a connection quota is exhausted (logged at most once per \
             {PERMIT_WARN_INTERVAL:?} per workload)"
        );
    }
}

/// A connection stream carrying its quota slots; dropping
/// the stream (connection close) releases them.
struct PermittedStream {
    inner: hyper_rustls::MaybeHttpsStream<TokioIo<TcpStream>>,
    /// When the credential the handshake presented stops being valid.
    /// Polling it from the I/O paths wakes an idle pooled connection so hyper
    /// drops it.
    closes: Option<futures::future::Fuse<ConnectionCloses>>,
    _slot: crate::host::quota::ConnectionSlot,
}

fn credential_expired() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "the credential for this connection is no longer valid",
    )
}

impl PermittedStream {
    fn expired(&mut self, cx: &mut std::task::Context<'_>) -> Option<std::io::Error> {
        use futures::future::FusedFuture as _;
        let closes = self.closes.as_mut()?;
        (closes.is_terminated() || std::pin::Pin::new(closes).poll(cx).is_ready())
            .then(credential_expired)
    }
}

impl hyper::rt::Read for PermittedStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        if let Some(err) = self.expired(cx) {
            return std::task::Poll::Ready(Err(err));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl hyper::rt::Write for PermittedStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        if let Some(err) = self.expired(cx) {
            return std::task::Poll::Ready(Err(err));
        }
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        if let Some(err) = self.expired(cx) {
            return std::task::Poll::Ready(Err(err));
        }
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        if let Some(err) = self.expired(cx) {
            return std::task::Poll::Ready(Err(err));
        }
        std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
}

impl Connection for PermittedStream {
    fn connected(&self) -> Connected {
        self.inner.connected()
    }
}

/// Request body wrapper that reports the upload outcome over a oneshot once
/// the body has been fully pulled (or fails).
///
/// A failure is *moved* into the oneshot, and hyper is handed a marker in its
/// place: [`HttpError`] is `#[non_exhaustive]` and not `Clone`, so copying one
/// would mean maintaining a hand-written clone of an upstream enum. The
/// oneshot is the only reader that matters — [`PooledClient::send`] takes the
/// error from it, whether the request failed before the head or after it.
pub(crate) struct UploadProbe {
    inner: WasiBody,
    require_complete: bool,
    // HTTP/1 can stop polling after exactly the framed Content-Length.
    remaining: Option<u64>,
    saw_trailers: bool,
    done: Option<tokio::sync::oneshot::Sender<Result<(), HttpError>>>,
}

/// The outcome channel of an [`UploadProbe`], which a sender both reads
/// directly — to prefer the guest's own body error over hyper's wrapper — and
/// hands to the guest as its request-error future.
pub(crate) type UploadOutcome = tokio::sync::oneshot::Receiver<Result<(), HttpError>>;

impl UploadProbe {
    /// Wrap `inner`, returning the channel its upload outcome arrives on.
    pub(crate) fn new(inner: WasiBody) -> (Self, UploadOutcome) {
        let (done, outcome) = tokio::sync::oneshot::channel();
        (
            Self {
                inner,
                require_complete: false,
                remaining: None,
                saw_trailers: false,
                done: Some(done),
            },
            outcome,
        )
    }
    fn for_network(
        parts: &http::request::Parts,
        body: WasiBody,
        http1: bool,
    ) -> (Self, UploadOutcome) {
        use hyper::body::Body as _;
        let (mut probe, outcome) = Self::new(body);
        probe.require_complete = parts.extensions.get::<BrokeredRequest>().is_some();
        if probe.require_complete
            && http1
            && !parts.headers.contains_key(http::header::TRANSFER_ENCODING)
        {
            probe.remaining = match parts.headers.get(http::header::CONTENT_LENGTH) {
                Some(length) => length.to_str().ok().and_then(|n| n.parse().ok()),
                None => probe.inner.size_hint().exact(),
            };
        }
        (probe, outcome)
    }
}

impl Drop for UploadProbe {
    fn drop(&mut self) {
        use hyper::body::Body as _;
        if (!self.require_complete
            || self.inner.is_end_stream()
            || self.saw_trailers
            || self.remaining == Some(0))
            && let Some(done) = self.done.take()
        {
            let _ = done.send(Ok(()));
        }
        // An unfinished broker upload closes the channel. Only a received
        // response head turns that into an indeterminate upload; a connect
        // failure still reports the transport's original reason.
    }
}

/// The guest's request-error future for a body wrapped by [`UploadProbe`]. A
/// brokered body dropped before completing makes the send indeterminate.
pub(crate) fn upload_io(outcome: UploadOutcome) -> RequestIoFuture {
    Box::new(async move {
        outcome.await.unwrap_or_else(|_| {
            Err(HttpError::InternalError(Some(
                "the request body was not fully sent".into(),
            )))
        })
    })
}

impl hyper::body::Body for UploadProbe {
    type Data = Bytes;
    type Error = HttpError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        use std::task::Poll;
        match std::pin::Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(None) => {
                if let Some(done) = self.done.take() {
                    let _ = done.send(Ok(()));
                }
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(err))) => {
                match self.done.take() {
                    // Sent before hyper can observe the failure, so `send` finds
                    // it waiting.
                    Some(done) => {
                        let _ = done.send(Err(err));
                        Poll::Ready(Some(Err(HttpError::InternalError(Some(
                            "request body failed".to_string(),
                        )))))
                    }
                    None => Poll::Ready(Some(Err(err))),
                }
            }
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(remaining), Some(data)) = (&mut self.remaining, frame.data_ref()) {
                    *remaining = remaining.saturating_sub(data.len() as u64);
                }
                self.saw_trailers = frame.is_trailers();
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Both pooled and virtual HTTP/1.1 connections must keep the guest's
/// writer open even when Hyper sends no body on the wire.
pub(super) fn prepare_http1(
    request: hyper::Request<WasiBody>,
) -> (hyper::Request<ClientBody>, UploadOutcome) {
    let (parts, body) = request.into_parts();
    let (body, upload) = UploadProbe::for_network(&parts, body, true);
    let body = if http1_sends_no_body(&parts, &body) {
        drain_unsent(body);
        http_body_util::Empty::new()
            .map_err(|never| match never {})
            .boxed_unsync()
    } else {
        client_body(body)
    };
    (hyper::Request::from_parts(parts, body), upload)
}

/// Whether hyper's HTTP/1.1 client would frame `parts` with no body, though
/// the body it is handed is still open: a zero `content-length`, or a GET,
/// HEAD or CONNECT of unknown length (hyper's `Client::set_length`). When
/// upgrading hyper, `unsent_body_predicate_matches_hyper` pins the two.
fn http1_sends_no_body(parts: &http::request::Parts, body: &impl hyper::body::Body) -> bool {
    if body.is_end_stream() || parts.headers.contains_key(hyper::header::TRANSFER_ENCODING) {
        return false;
    }
    let mut declared = parts
        .headers
        .get_all(hyper::header::CONTENT_LENGTH)
        .iter()
        .peekable();
    if declared.peek().is_some() {
        return declared.all(|value| {
            value
                .to_str()
                .is_ok_and(|v| v.split(',').all(|len| len.trim().parse::<u64>() == Ok(0)))
        });
    }
    match body.size_hint().exact() {
        Some(len) => len == 0,
        None => matches!(
            parts.method,
            hyper::Method::GET | hyper::Method::HEAD | hyper::Method::CONNECT
        ),
    }
}

/// Read a body hyper will never send to its end, so a guest still writing it
/// is not closed out mid-write. Past [`UNSENT_BODY_DRAIN_LIMIT`] the body is
/// dropped, closing it under the guest. Detached: aborting it early would
/// close the body too, and the guest's store dropping its writer ends it.
fn drain_unsent(mut body: UploadProbe) {
    tokio::spawn(async move {
        let mut discarded = 0;
        while let Some(Ok(frame)) = body.frame().await {
            discarded += frame.data_ref().map_or(0, Bytes::len);
            if body.require_complete && (discarded > 0 || frame.is_trailers()) {
                body.done.take();
            }
            if discarded > UNSENT_BODY_DRAIN_LIMIT {
                return;
            }
        }
    });
}

/// The form hyper's pools take a guest body in.
fn client_body(body: UploadProbe) -> ClientBody {
    body.map_err(|e| Box::new(e) as BoxError).boxed_unsync()
}

/// What the nested layers of an `io::Error` say about a failed connect.
struct IoErrorFacts {
    /// The most specific error kind found, ignoring `Other` placeholders.
    kind: std::io::ErrorKind,
    /// A rustls error is wrapped inside, so the TLS handshake is what failed.
    tls: bool,
    /// Some layer reports a name-resolution failure (see [`is_resolver_error`]).
    resolver: bool,
}

/// Drill into an `io::Error`, gathering what its nested layers say.
///
/// Every layer is inspected for all three facts, since which one carries the
/// signal varies: the resolver's message and the most specific error kind can
/// sit at different depths.
///
/// `io::Error::source()` skips the wrapped error itself (it returns the
/// *wrapped error's* source), so nested `io::Error` layers — hyper-rustls
/// wraps tokio-rustls' error, which wraps the rustls error — are only
/// reachable via `get_ref()`.
fn unwrap_io_error(io: &std::io::Error) -> IoErrorFacts {
    fn as_dyn<'a>(
        e: &'a (dyn std::error::Error + Send + Sync + 'static),
    ) -> &'a (dyn std::error::Error + Send + Sync + 'static) {
        e
    }
    let mut facts = IoErrorFacts {
        kind: io.kind(),
        tls: false,
        resolver: is_resolver_error(io),
    };
    let mut cur = io.get_ref().map(as_dyn);
    while let Some(e) = cur {
        if e.downcast_ref::<rustls::Error>().is_some() {
            facts.tls = true;
            return facts;
        }
        match e.downcast_ref::<std::io::Error>() {
            Some(inner) => {
                if inner.kind() != std::io::ErrorKind::Other {
                    facts.kind = inner.kind();
                }
                facts.resolver |= is_resolver_error(inner);
                cur = inner.get_ref().map(as_dyn);
            }
            None => break,
        }
    }
    facts
}

/// Walk an error's source chain looking for a `T`.
fn find_in_chain<'a, T: std::error::Error + 'static>(
    err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a T> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(found) = e.downcast_ref::<T>() {
            return Some(found);
        }
        cur = e.source();
    }
    None
}

/// Classify a pooled-client send error into the guest-visible categories.
///
/// This walks hyper-util/hyper/rustls error chains via downcasts and matches
/// resolver failures per platform (see [`is_resolver_error`]) — a mirror of
/// wasmtime's `default_send_request` mappings that will not fail loudly if
/// those crates restructure their errors. When upgrading hyper-util, hyper,
/// or wasmtime,
/// re-diff this against `wasmtime_wasi_http`'s mapping; the
/// `connect_failures_classify_to_dns_and_refused` test pins the two
/// classifications guests most commonly match on.
fn classify_client_error(err: &hyper_util::client::legacy::Error) -> HttpError {
    if err.is_connect() {
        if let Some(refused) = find_in_chain::<EgressRefused>(err) {
            return refused_error(*refused);
        }
        if find_in_chain::<rustls::pki_types::InvalidDnsNameError>(err).is_some() {
            warn!(err = %format!("{err:?}"), "outbound TLS protocol error");
            return HttpError::TlsProtocolError;
        }
        if let Some(io) = find_in_chain::<std::io::Error>(err) {
            let facts = unwrap_io_error(io);
            if facts.tls {
                warn!(err = %format!("{err:?}"), "outbound TLS protocol error");
                return HttpError::TlsProtocolError;
            }
            return match facts.kind {
                std::io::ErrorKind::AddrNotAvailable => dns_error("address not available"),
                std::io::ErrorKind::TimedOut => HttpError::ConnectionTimeout,
                _ if facts.resolver => dns_error("address not available"),
                _ => HttpError::ConnectionRefused,
            };
        }
        return HttpError::ConnectionRefused;
    }

    if let Some(hyper_err) = find_in_chain::<hyper::Error>(err)
        && hyper_err.is_timeout()
    {
        // A timeout on an established connection can follow a successful write.
        return HttpError::HttpResponseTimeout;
    }
    warn!(err = %format!("{err:?}"), "outbound HTTP protocol error");
    HttpError::HttpProtocolError
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn cancelled_release_drains_clients_and_allows_another_runtime() {
        use std::sync::atomic::Ordering;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (started, ready) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let busy = runtime.spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = blocked.recv();
        });
        ready.recv().unwrap();

        let clients = WorkloadClients::new(default_client_tls_config());
        clients.client("workload");
        clients.client("another-workload");
        clients.clients.run_pending_tasks();
        assert_eq!(clients.clients.entry_count(), 2);
        clients.clients.invalidate("workload");
        let queued = {
            let _entered = runtime.enter();
            let queued = clients.release_invalidated().unwrap();
            // Coalesced unbinds must also be drained on cancellation.
            clients.invalidate("another-workload");
            queued
        };
        assert_eq!(clients.release_pending.load(Ordering::Acquire), 2);

        // Rebinding the ID must survive the old task's cleanup.
        let new_tls = Arc::new((*default_client_tls_config()).clone());
        let regular = PooledClient::new(Arc::clone(&new_tls));
        clients.clients.insert(
            "workload".into(),
            Arc::new(WorkloadClient {
                secret: regular.clone(),
                regular,
                rotation: 0,
            }),
        );
        queued.abort();
        release.send(()).unwrap();
        runtime.block_on(async {
            busy.await.unwrap();
            assert!(queued.await.unwrap_err().is_cancelled());
        });
        assert_eq!(clients.release_pending.load(Ordering::Acquire), 0);
        assert_eq!(
            clients.clients.entry_count(),
            1,
            "cancelled maintenance must drain"
        );
        assert!(
            Arc::ptr_eq(&clients.client("workload").tls_config(), &new_tls),
            "the rebound client must survive"
        );
        drop(runtime);

        let next_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let next = {
            let _entered = next_runtime.enter();
            clients.clients.invalidate("workload");
            clients.release_invalidated().unwrap()
        };
        next_runtime.block_on(next).unwrap();
        assert_eq!(clients.release_pending.load(Ordering::Acquire), 0);
        assert_eq!(clients.clients.entry_count(), 0);
    }

    /// Shorter than the production [`PERMIT_WAIT`]: the connection-bound tests
    /// deliberately wait out abandoned connect attempts parked on the
    /// semaphore, and the properties they assert hold at any value, so the
    /// production 5s would only slow CI and invite timing flake on loaded
    /// runners.
    const TEST_PERMIT_WAIT: Duration = Duration::from_secs(1);

    /// A quota registry with the given HTTP ceiling and host-wide cap, and the
    /// shortened [`TEST_PERMIT_WAIT`].
    fn test_quotas(http: usize, max_total: usize) -> Arc<crate::host::quota::QuotaRegistry> {
        Arc::new(
            crate::host::quota::QuotaRegistry::new(
                crate::host::quota::QuotaLimits {
                    outbound_http: http,
                    ..Default::default()
                },
                Some(max_total),
            )
            .as_ref()
            .clone()
            .with_http_wait(TEST_PERMIT_WAIT),
        )
    }

    #[test]
    fn default_tls_config_builds() {
        let config = default_client_tls_config();
        assert!(!config.crypto_provider().cipher_suites.is_empty());
    }

    /// The default must stay webpki-only: it matches wasmtime's default
    /// transport, so an unconfigured host behaves exactly as it did before
    /// trust roots became configurable. Trusting the platform store (and its
    /// `SSL_CERT_FILE`/`SSL_CERT_DIR` overrides) must remain an explicit
    /// opt-in — widening this default silently changes the egress trust
    /// boundary of every deployment.
    /// The idle cap tracks declared concurrency, but never past the allowance
    /// that actually bounds the workload's connections — and an allowance
    /// below the floor must win rather than blow up the range.
    #[test]
    fn idle_cap_tracks_concurrency_within_the_quota() {
        let http = crate::host::quota::QuotaLimits::default().outbound_http;
        assert_eq!(
            idle_per_authority(1, http),
            MIN_IDLE_PER_AUTHORITY,
            "a component running one call at a time keeps the floor"
        );
        assert_eq!(
            idle_per_authority(8, http),
            8 * ASSUMED_OUTBOUND_FANOUT,
            "declared concurrency above the floor sizes the cap"
        );
        assert_eq!(
            idle_per_authority(usize::MAX, http),
            http,
            "the workload's quota is the ceiling, and the fan-out must not overflow"
        );
        assert_eq!(
            idle_per_authority(1, 4),
            4,
            "an allowance under the floor is the cap, not a panic"
        );
        assert_eq!(
            idle_per_authority(1, 1),
            1,
            "the smallest usable allowance still leaves room for one idle connection"
        );
    }

    #[test]
    fn default_trust_roots_is_webpki_only() {
        assert_eq!(TrustRoots::default(), TrustRoots::Webpki);
    }

    /// Writes a self-signed certificate and its key, as an operator mounts a
    /// client credential.
    fn write_identity(dir: &std::path::Path, stem: &str) -> ClientIdentity {
        let issued = rcgen::generate_simple_self_signed(vec!["client".to_string()])
            .expect("failed to generate test certificate");
        let cert_path = dir.join(format!("{stem}.crt"));
        let key_path = dir.join(format!("{stem}.key"));
        std::fs::write(&cert_path, issued.cert.pem()).unwrap();
        std::fs::write(&key_path, issued.signing_key.serialize_pem()).unwrap();
        ClientIdentity::CertificatePem {
            cert_path,
            key_path,
        }
    }

    #[test]
    fn no_client_identity_presents_nothing() {
        let config = ClientTlsOptions::default()
            .build()
            .expect("default options build");
        assert!(!config.client_auth_cert_resolver.has_certs());
    }

    #[test]
    fn a_client_identity_is_presented() {
        let dir = tempfile::tempdir().unwrap();
        let opts = ClientTlsOptions {
            client_identity: Some(write_identity(dir.path(), "id")),
            ..Default::default()
        };
        let config = opts.build().expect("a matching pair builds");
        assert!(config.client_auth_cert_resolver.has_certs());
    }

    /// A caller whose policy grants it no identity never presents the host's,
    /// and is pooled apart from the caller's usual client.
    #[tokio::test]
    async fn without_identity_withholds_the_hosts_client_certificate() {
        struct NoGrant;
        impl CallerTlsPolicy for NoGrant {
            fn select(&self, _request: &TlsRequest<'_>) -> TlsSelection {
                TlsSelection::WithoutIdentity
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let host = ClientTlsOptions {
            client_identity: Some(write_identity(dir.path(), "id")),
            ..Default::default()
        }
        .build()
        .unwrap();
        let clients = WorkloadClients::new(host);
        let uri: http::Uri = "https://api.internal/".parse().unwrap();
        assert!(
            clients
                .client("plugin")
                .tls_config()
                .client_auth_cert_resolver
                .has_certs()
        );
        let withheld = clients.client_for("plugin", &uri, Some(&NoGrant)).unwrap();
        let config = withheld.tls_config();
        let resolver = &config.client_auth_cert_resolver;
        assert!(!resolver.has_certs());
        assert!(
            resolver
                .resolve(&[], &[rustls::SignatureScheme::ED25519])
                .is_none()
        );
    }

    /// A crossed pair fails at build time rather than on every handshake,
    /// where it would look like the peer rejecting the host.
    #[test]
    fn a_mismatched_client_identity_fails_to_build() {
        let dir = tempfile::tempdir().unwrap();
        // Cross the pair: the certificate from one, the key from another.
        let (
            ClientIdentity::CertificatePem { cert_path, .. },
            ClientIdentity::CertificatePem { key_path, .. },
        ) = (
            write_identity(dir.path(), "first"),
            write_identity(dir.path(), "second"),
        );
        let opts = ClientTlsOptions {
            client_identity: Some(ClientIdentity::CertificatePem {
                cert_path,
                key_path,
            }),
            ..Default::default()
        };
        assert!(opts.build().is_err());
    }

    #[test]
    fn a_missing_client_identity_fails_to_build() {
        let opts = ClientTlsOptions {
            client_identity: Some(ClientIdentity::CertificatePem {
                cert_path: PathBuf::from("/definitely/not/a/real/client.crt"),
                key_path: PathBuf::from("/definitely/not/a/real/client.key"),
            }),
            ..Default::default()
        };
        assert!(opts.build().is_err());
    }

    /// A resolver keyed on the workload, which is what per-workload identity
    /// needs: two workloads must not collapse onto one configuration.
    #[derive(Debug)]
    struct PerWorkload {
        a: Arc<rustls::ClientConfig>,
        b: Arc<rustls::ClientConfig>,
        host: Arc<rustls::ClientConfig>,
    }

    impl ClientTlsConfigResolver for PerWorkload {
        fn config_for(&self, workload_id: &str) -> Arc<rustls::ClientConfig> {
            match workload_id {
                "a" => Arc::clone(&self.a),
                "b" => Arc::clone(&self.b),
                _ => Arc::clone(&self.host),
            }
        }

        fn host_config(&self) -> Arc<rustls::ClientConfig> {
            Arc::clone(&self.host)
        }

        fn host_trusts_destination_overrides(&self) -> bool {
            true
        }

        fn destination_tls(&self, _: &str, _: &str, _: u16) -> Option<DestinationTls> {
            None
        }
    }

    fn per_workload_resolver() -> Arc<PerWorkload> {
        let dir = tempfile::tempdir().unwrap();
        let build = |stem: &str| {
            ClientTlsOptions {
                client_identity: Some(write_identity(dir.path(), stem)),
                ..Default::default()
            }
            .build()
            .unwrap()
        };
        Arc::new(PerWorkload {
            a: build("a"),
            b: build("b"),
            host: default_client_tls_config(),
        })
    }

    #[test]
    fn an_arc_config_answers_every_workload_the_same_way() {
        let config = default_client_tls_config();
        let resolver: Arc<dyn ClientTlsConfigResolver> = Arc::new(Arc::clone(&config));
        assert!(Arc::ptr_eq(&resolver.config_for("a"), &config));
        assert!(Arc::ptr_eq(&resolver.config_for("b"), &config));
        assert!(Arc::ptr_eq(&resolver.host_config(), &config));
    }

    #[test]
    fn each_workloads_client_gets_its_own_configuration() {
        let resolver = per_workload_resolver();
        let clients = WorkloadClients::with_tls_config_resolver(
            Arc::clone(&resolver) as _,
            test_quotas(4, 16),
        );

        let a = clients.client("a").tls_config();
        let b = clients.client("b").tls_config();
        assert!(Arc::ptr_eq(&a, &resolver.a));
        assert!(Arc::ptr_eq(&b, &resolver.b));
        assert!(!Arc::ptr_eq(&a, &b));
    }

    /// `tls_config` is host-wide by contract: a caller reaching for it must
    /// not silently receive one workload's identity.
    #[test]
    fn the_host_configuration_is_not_a_workloads() {
        let resolver = per_workload_resolver();
        let clients = WorkloadClients::with_tls_config_resolver(
            Arc::clone(&resolver) as _,
            test_quotas(4, 16),
        );
        let host = clients.tls_config();
        assert!(Arc::ptr_eq(&host, &resolver.host));
        assert!(!Arc::ptr_eq(&host, &resolver.a));
    }

    /// Rebuilding a cache for new quotas must not flatten per-workload
    /// identities onto the host-wide configuration.
    #[test]
    fn a_rebuilt_cache_keeps_its_resolver() {
        let resolver = per_workload_resolver();
        let clients = WorkloadClients::with_tls_config_resolver(
            Arc::clone(&resolver) as _,
            test_quotas(4, 16),
        );
        let rebuilt = WorkloadClients::with_tls_config_resolver(
            clients.tls_config_resolver(),
            test_quotas(8, 32),
        );
        assert!(Arc::ptr_eq(&rebuilt.client("a").tls_config(), &resolver.a));
    }

    #[test]
    fn extra_ca_path_must_exist() {
        let opts = ClientTlsOptions {
            extra_ca_paths: vec![PathBuf::from("/definitely/not/a/real/ca.pem")],
            ..Default::default()
        };
        assert!(opts.build().is_err());
    }

    #[test]
    fn extra_ca_path_loads_pem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        let certified_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("failed to generate test certificate");
        std::fs::write(&path, certified_key.cert.pem()).unwrap();
        let opts = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![path],
            ..Default::default()
        };
        opts.build().expect("PEM CA bundle should load");
    }

    #[test]
    fn ca_bundle_without_certificates_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pem");
        std::fs::write(&path, "not a certificate\n").unwrap();
        let opts = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![path],
            ..Default::default()
        };
        assert!(opts.build().is_err());
    }

    #[test]
    fn extra_only_without_bundles_is_rejected() {
        let opts = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![],
            ..Default::default()
        };
        let err = opts.build().expect_err("an empty trust store must fail");
        assert!(err.to_string().contains("trust store is empty"), "{err}");
    }

    #[test]
    fn webpki_only_builds() {
        let opts = ClientTlsOptions {
            roots: TrustRoots::Webpki,
            extra_ca_paths: vec![],
            ..Default::default()
        };
        opts.build().expect("webpki-only roots should build");
    }

    #[test]
    fn tls_server_name_handles_hosts_and_ipv6() {
        assert!(tls_server_name("example.com:443").is_some());
        assert!(tls_server_name("127.0.0.1:8443").is_some());
        assert!(tls_server_name("[::1]:8443").is_some());
        assert!(tls_server_name(":443").is_none());
    }

    /// Plain-HTTP keep-alive server that counts accepted connections and
    /// answers every request with `200 ok` after `delay`.
    async fn spawn_counting_server_with_delay(
        delay: Duration,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        spawn_counting_server_on("127.0.0.1:0", delay).await
    }

    async fn spawn_counting_server_on(
        bind: &str,
        delay: Duration,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conns_clone = conns.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => return,
                };
                conns_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut pending = Vec::new();
                    loop {
                        let n = match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        pending.extend_from_slice(&buf[..n]);
                        // One response per request head; GETs carry no body.
                        while let Some(pos) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                            pending.drain(..pos + 4);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            if stream
                                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (addr, conns)
    }

    async fn spawn_counting_server() -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>)
    {
        spawn_counting_server_with_delay(Duration::ZERO).await
    }

    /// Cleartext HTTP/2 (h2c, prior knowledge) server that counts accepted
    /// connections and answers every request with `200 ok` — the shape a gRPC
    /// backend presents.
    async fn spawn_counting_h2c_server()
    -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conns_clone = conns.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => return,
                };
                conns_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        |_req: hyper::Request<hyper::body::Incoming>| async {
                            Ok::<_, std::convert::Infallible>(hyper::Response::new(
                                http_body_util::Full::new(Bytes::from_static(b"ok")),
                            ))
                        },
                    );
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (addr, conns)
    }

    fn grpc_request(uri: &str) -> hyper::Request<WasiBody> {
        hyper::Request::builder()
            .uri(uri)
            .method(hyper::Method::POST)
            .header(hyper::header::CONTENT_TYPE, "application/grpc")
            .body(WasiBody::default())
            .unwrap()
    }

    fn test_options() -> Option<RequestOptions> {
        Some(RequestOptions {
            connect_timeout: Some(Duration::from_secs(5)),
            first_byte_timeout: Some(Duration::from_secs(5)),
            between_bytes_timeout: Some(Duration::from_secs(5)),
        })
    }

    fn request(uri: &str) -> hyper::Request<WasiBody> {
        hyper::Request::builder()
            .uri(uri)
            .body(WasiBody::default())
            .unwrap()
    }

    /// Unpooled egress (the gRPC HTTP/2 path) connects through
    /// `connect_http_tcp`, so it must hand back a stream with Nagle disabled.
    #[tokio::test]
    async fn connect_http_tcp_disables_nagle() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = connect_http_tcp(&addr.to_string(), Duration::from_secs(5), None)
            .await
            .expect("connect should succeed");
        let _accepted = listener.accept().await.unwrap();
        assert!(
            stream.nodelay().unwrap(),
            "connect_http_tcp must set TCP_NODELAY on outbound connections"
        );
    }

    /// Sequential requests to the same authority must reuse one pooled
    /// connection instead of opening one per request (the per-request
    /// connections are what exhaust ephemeral ports under load and surface as
    /// `DNS error: rcode="address not available"`).
    #[tokio::test]
    async fn sequential_requests_reuse_the_pooled_connection() {
        let (addr, conns) = spawn_counting_server().await;
        let client = PooledClient::new(default_client_tls_config());

        for _ in 0..20 {
            let (response, _io) = client
                .send_request(request(&format!("http://{addr}/")), test_options())
                .await
                .expect("request should succeed");
            assert_eq!(response.status(), 200);
            // Drain the body so the connection is returned to the pool.
            let _ = response.into_body().collect().await;
        }

        let opened = conns.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            opened <= 2,
            "expected connection reuse across 20 sequential requests, but the server saw {opened} connections"
        );
    }

    /// Each workload gets its own pool: requests from the same workload reuse
    /// a connection, while a different workload must open its own instead of
    /// picking up the first workload's idle connection.
    #[tokio::test]
    async fn workloads_reuse_own_pool_but_never_share_connections() {
        let (addr, conns) = spawn_counting_server().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        let uri = format!("http://{addr}/");

        for workload_id in ["workload-a", "workload-b"] {
            let client = clients.client(workload_id);
            for _ in 0..10 {
                let (response, _io) = client
                    .send_request(request(&uri), test_options())
                    .await
                    .expect("request should succeed");
                assert_eq!(response.status(), 200);
                // Drain the body so the connection is returned to the pool.
                let _ = response.into_body().collect().await;
            }
        }

        let opened = conns.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            opened >= 2,
            "workload-b must not reuse workload-a's idle connection, but the server saw only {opened} connection(s)"
        );
        assert!(
            opened <= 4,
            "expected connection reuse within each workload's pool, but the server saw {opened} connections"
        );
    }

    /// A guest may set any `between-bytes-timeout`, including zero, and
    /// `tokio::time::interval` panics on a zero period — so the response-body
    /// wrapper must clamp it rather than take the host down.
    #[tokio::test]
    async fn zero_between_bytes_timeout_is_not_a_panic() {
        let (addr, _conns) = spawn_counting_server().await;
        let client = PooledClient::new(default_client_tls_config());
        let options = RequestOptions {
            connect_timeout: None,
            first_byte_timeout: None,
            between_bytes_timeout: Some(Duration::ZERO),
        };

        let (response, _io) = client
            .send_request(request(&format!("http://{addr}/")), Some(options))
            .await
            .expect("a zero between-bytes timeout must not fail the request head");
        assert_eq!(response.status(), 200);
        // Whether the body reads or times out depends on frame arrival; the
        // point is that it resolves instead of panicking.
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            BodyExt::collect(response.into_body()),
        )
        .await
        .expect("body read should resolve");
    }

    /// `connect_timeout` must bound only the wait for a connection, not the
    /// response head: a server that is quick to accept but slow to answer must
    /// still get the full `first_byte_timeout`.
    #[tokio::test]
    async fn connect_timeout_does_not_bound_the_response_head() {
        let (addr, _conns) = spawn_counting_server_with_delay(Duration::from_millis(400)).await;
        let client = PooledClient::new(default_client_tls_config());

        let (response, _io) = client
            .send_request(
                request(&format!("http://{addr}/")),
                Some(RequestOptions {
                    connect_timeout: Some(Duration::from_millis(150)),
                    first_byte_timeout: Some(Duration::from_secs(5)),
                    between_bytes_timeout: Some(Duration::from_secs(5)),
                }),
            )
            .await
            .expect("a slow head must not be charged against the connect deadline");
        assert_eq!(response.status(), 200);
    }

    /// When no connection can be had, it is the guest's `connect_timeout`
    /// that must end the request — with `ConnectionTimeout`, and at its own
    /// deadline rather than at whatever the transport happens to give up on.
    /// Starvation is forced with a host-wide cap of one connection held by a
    /// slow in-flight request.
    ///
    /// The elapsed-time bound is what makes this test meaningful: a request
    /// blocked on a permit also ends at the quota's http wait, so
    /// only a failure that lands well inside that window shows the guest's
    /// deadline was the one being honoured.
    #[tokio::test]
    async fn connect_timeout_fires_before_the_first_byte_deadline() {
        let connect_timeout = TEST_PERMIT_WAIT / 5;
        let (addr, _conns) = spawn_counting_server_with_delay(TEST_PERMIT_WAIT * 2).await;
        let clients = WorkloadClients::with_quotas(default_client_tls_config(), test_quotas(1, 1));
        let uri = format!("http://{addr}/");

        // Occupy the only permit for the duration of the slow request.
        let busy = clients.client("workload-a");
        let busy_uri = uri.clone();
        let busy = tokio::spawn(async move {
            let (response, _io) = busy
                .send_request(request(&busy_uri), test_options())
                .await
                .expect("the first request should get the only connection");
            let _ = response.into_body().collect().await;
        });
        tokio::time::sleep(Duration::from_millis(150)).await;

        let started = tokio::time::Instant::now();
        let err = clients
            .client("workload-b")
            .send_request(
                request(&uri),
                Some(RequestOptions {
                    connect_timeout: Some(connect_timeout),
                    first_byte_timeout: Some(Duration::from_secs(30)),
                    between_bytes_timeout: Some(Duration::from_secs(30)),
                }),
            )
            .await
            .err()
            .expect("no slot is available, so the connect deadline must expire");
        let elapsed = started.elapsed();

        assert!(
            matches!(err, HttpError::ConnectionTimeout),
            "expected ConnectionTimeout, got {err:?}"
        );
        assert!(
            elapsed < TEST_PERMIT_WAIT,
            "the guest's {connect_timeout:?} connect deadline must end the request, \
             but it took {elapsed:?} — at or past the {TEST_PERMIT_WAIT:?} permit deadline, \
             so the guest's deadline was not what bounded it"
        );
        let _ = busy.await;
    }

    /// Stopping a workload must drop its pooled client: the next client for
    /// the same ID gets a fresh pool without the previous holder's connections.
    #[tokio::test]
    async fn invalidate_drops_pooled_connections() {
        let (addr, conns) = spawn_counting_server().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        let uri = format!("http://{addr}/");

        let client = clients.client("workload-a");
        let (response, _io) = client
            .send_request(request(&uri), test_options())
            .await
            .expect("request should succeed");
        let _ = response.into_body().collect().await;
        drop(client);
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 1);

        clients.invalidate("workload-a");

        let client = clients.client("workload-a");
        let (response, _io) = client
            .send_request(request(&uri), test_options())
            .await
            .expect("request should succeed");
        let _ = response.into_body().collect().await;
        assert_eq!(
            conns.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "invalidate must drop the old pool so the rebuilt client cannot reuse its connections"
        );
    }

    /// gRPC egress must reuse pooled HTTP/2 connections rather than opening
    /// one per request — the same ephemeral-port exhaustion this module
    /// exists to prevent applies to a component talking gRPC.
    #[tokio::test]
    async fn grpc_requests_reuse_the_pooled_h2_connection() {
        let (addr, conns) = spawn_counting_h2c_server().await;
        let client = PooledClient::new(default_client_tls_config());
        let uri = format!("http://{addr}/svc.Test/Call");

        for _ in 0..20 {
            let (response, _io) = client
                .send_grpc_request(grpc_request(&uri), test_options())
                .await
                .expect("gRPC request should succeed");
            assert_eq!(response.status(), 200);
            let _ = response.into_body().collect().await;
        }

        let opened = conns.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            opened <= 2,
            "expected connection reuse across 20 sequential gRPC requests, \
             but the server saw {opened} connections"
        );
    }

    /// gRPC and ordinary egress draw on one quota surface, so a workload
    /// cannot evade its cap by switching protocols.
    #[tokio::test]
    async fn grpc_and_http_egress_share_the_workload_quota() {
        let (grpc_addr, _grpc_conns) = spawn_counting_h2c_server().await;
        let (http_addr, http_conns) = spawn_counting_server().await;
        let clients =
            WorkloadClients::with_quotas(default_client_tls_config(), test_quotas(1, 100));
        let client = clients.client("workload-a");

        // One gRPC connection, left idle in the h2 pool still holding the
        // workload's only permit.
        let (response, _io) = client
            .send_grpc_request(
                grpc_request(&format!("http://{grpc_addr}/svc.Test/Call")),
                test_options(),
            )
            .await
            .expect("gRPC request should succeed");
        let _ = response.into_body().collect().await;

        let err = client
            .send_request(
                request(&format!("http://{http_addr}/")),
                Some(RequestOptions {
                    connect_timeout: Some(TEST_PERMIT_WAIT / 5),
                    first_byte_timeout: Some(Duration::from_secs(30)),
                    between_bytes_timeout: Some(Duration::from_secs(30)),
                }),
            )
            .await
            .err()
            .expect("the gRPC connection holds the workload's only permit");
        assert!(
            matches!(err, HttpError::ConnectionTimeout),
            "expected ConnectionTimeout, got {err:?}"
        );
        assert_eq!(
            http_conns.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no HTTP/1.1 connection should have been opened over the ceiling"
        );
    }

    /// Replacing a workload's client must not hand it a second connection
    /// quota: the outgoing client's connections keep their slots until they
    /// close, so a fresh quota would let one workload hold
    /// `max_per_workload` twice over while the old connections drain.
    #[tokio::test]
    async fn rebuilt_client_shares_the_workload_quota() {
        let (addr, _conns) = spawn_counting_server_with_delay(TEST_PERMIT_WAIT * 2).await;
        let clients =
            WorkloadClients::with_quotas(default_client_tls_config(), test_quotas(1, 100));
        let uri = format!("http://{addr}/");

        // A request slow enough to still hold the workload's only connection
        // when it is invalidated below.
        let busy_client = clients.client("workload-a");
        let busy_uri = uri.clone();
        let busy = tokio::spawn(async move {
            if let Ok((response, _io)) = busy_client
                .send_request(request(&busy_uri), test_options())
                .await
            {
                let _ = response.into_body().collect().await;
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        let quota = clients.quotas().for_guest("workload-a");
        assert_eq!(
            quota.outbound_http_available(),
            0,
            "the in-flight connection should hold the workload's only slot"
        );

        clients.invalidate("workload-a");
        let _rebuilt = clients.client("workload-a");
        let rebuilt_quota = clients.quotas().for_guest("workload-a");
        assert_eq!(
            rebuilt_quota.outbound_http_available(),
            0,
            "the draining connection must still be charged to the workload"
        );

        busy.abort();
        let _ = busy.await;
    }

    /// Resolver failures and refused connects must keep classifying to the
    /// error codes wasmtime's default transport produces — guests match on
    /// these, and `classify_client_error`'s chain-walking would rot silently
    /// on a hyper-util upgrade otherwise. Runs on every platform: Windows
    /// resolver failures are matched by WSA error code (see
    /// [`is_resolver_error`]), where wasmtime's own transport misclassifies
    /// them as connection-refused.
    #[tokio::test]
    async fn connect_failures_classify_to_dns_and_refused() {
        let client = PooledClient::new(default_client_tls_config());

        // RFC 6761 reserves `.invalid`: resolution always fails.
        //
        // The generous `connect_timeout` is load-bearing. [`send_head`] races
        // the send against that deadline, so a resolver slow to answer — a
        // GitHub macOS runner walking its search domains has needed more than
        // the 5s [`test_options`] hands out — lets the timeout arm win and the
        // assertion below reads `ConnectionTimeout`. What is pinned here is how
        // a resolver failure classifies, not how fast the ambient resolver
        // reports one.
        let err = client
            .send_request(
                request("http://definitely-not-a-real-host.invalid/"),
                Some(RequestOptions {
                    connect_timeout: Some(Duration::from_secs(60)),
                    // The rest stay short: a head that hangs should fail this
                    // test by name rather than park until the suite times out.
                    ..test_options().unwrap_or_default()
                }),
            )
            .await
            .err()
            .expect("resolution must fail");
        assert!(
            matches!(err, HttpError::DnsError { .. }),
            "expected DnsError, got {err:?}"
        );

        // A loopback port nothing listens on: TCP connect is refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = client
            .send_request(
                request(&format!("http://127.0.0.1:{port}/")),
                test_options(),
            )
            .await
            .err()
            .expect("connect must be refused");
        assert!(
            matches!(err, HttpError::ConnectionRefused),
            "expected ConnectionRefused, got {err:?}"
        );
    }

    /// Serve one HTTP/1.1 request on an ephemeral port, sending the head and
    /// then the body `body_delay` later. Returns the port.
    async fn delayed_body_server(body_delay: Duration) -> u16 {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n")
                .await;
            let _ = sock.flush().await;
            tokio::time::sleep(body_delay).await;
            let _ = sock.write_all(b"hello").await;
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        port
    }

    /// The response body must keep streaming after the head on the pooled
    /// path, including when the request-error future has already been driven
    /// to completion — connection lifetime belongs to the pool, not to that
    /// future.
    #[tokio::test]
    async fn body_streams_after_head_on_pooled_connection() {
        let port = delayed_body_server(Duration::from_millis(300)).await;
        let client = PooledClient::new(default_client_tls_config());
        let (response, io) = client
            .send_request(request(&format!("http://127.0.0.1:{port}/")), None)
            .await
            .expect("request should succeed");

        // Drive the request-error future the way wasmtime does.
        let io = wasmtime_wasi::runtime::spawn(async move { Box::into_pin(io).await });
        let body = tokio::time::timeout(
            Duration::from_secs(3),
            BodyExt::collect(response.into_body()),
        )
        .await
        .expect("body read timed out")
        .expect("body read failed");
        assert_eq!(body.to_bytes().as_ref(), b"hello");
        drop(io);
    }

    /// The request-error future carries a failed upload to the guest, and a
    /// body dropped unread resolves as success.
    #[tokio::test]
    async fn upload_probe_reports_the_body_outcome() {
        struct FailingBody;
        impl hyper::body::Body for FailingBody {
            type Data = Bytes;
            type Error = HttpError;
            fn poll_frame(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, HttpError>>> {
                std::task::Poll::Ready(Some(Err(HttpError::HttpProtocolError)))
            }
        }

        // The error is moved, so the guest's own future gets it and whoever is
        // reading the body — hyper, or a co-located callee on the local path —
        // gets told only that it failed, as a network peer would be.
        let (probe, outcome) = UploadProbe::new(FailingBody.boxed_unsync());
        let seen_by_reader = BodyExt::collect(probe).await.err();
        assert!(
            matches!(seen_by_reader, Some(HttpError::InternalError(Some(ref m))) if m == "request body failed"),
            "the body's reader must see the failure marker, got {seen_by_reader:?}"
        );
        assert!(matches!(
            Box::into_pin(upload_io(outcome)).await,
            Err(HttpError::HttpProtocolError)
        ));

        let empty = http_body_util::Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .boxed_unsync();
        let (probe, outcome) = UploadProbe::new(empty);
        drop(probe);
        assert!(Box::into_pin(upload_io(outcome)).await.is_ok());
    }

    #[tokio::test]
    async fn broker_uploads_distinguish_abandonment_from_http_framing_completion() {
        for (http1, length, complete) in [(true, 5, false), (true, 2, true), (false, 2, false)] {
            let (mut parts, ()) = http::Request::post("https://example.test/")
                .header(http::header::CONTENT_LENGTH, length)
                .body(())
                .unwrap()
                .into_parts();
            parts.extensions.insert(BrokeredRequest::new());
            let (writer, body) = tokio::sync::mpsc::channel(1);
            writer.send(Bytes::from_static(b"hi")).await.unwrap();
            let (mut probe, outcome) =
                UploadProbe::for_network(&parts, ChannelBody(body).boxed_unsync(), http1);
            assert!(probe.frame().await.unwrap().unwrap().is_data());
            drop(probe); // The server responded while the guest still held the writer.
            assert_eq!(Box::into_pin(upload_io(outcome)).await.is_ok(), complete);
        }
    }

    #[tokio::test]
    async fn broker_reports_a_discarded_get_body_as_incomplete() {
        let (mut parts, ()) = http::Request::get("https://example.test/")
            .body(())
            .unwrap()
            .into_parts();
        parts.extensions.insert(BrokeredRequest::new());
        let (writer, body) = tokio::sync::mpsc::channel(1);
        let (probe, outcome) =
            UploadProbe::for_network(&parts, ChannelBody(body).boxed_unsync(), true);
        assert!(http1_sends_no_body(&parts, &probe));
        drain_unsent(probe);
        writer.send(Bytes::from_static(b"unsent")).await.unwrap();
        drop(writer);
        assert!(Box::into_pin(upload_io(outcome)).await.is_err());
    }

    /// The shape of wasmtime's p2 outgoing body: a channel the guest writes,
    /// of unknown length until the guest drops its end.
    struct ChannelBody(tokio::sync::mpsc::Receiver<Bytes>);

    impl hyper::body::Body for ChannelBody {
        type Data = Bytes;
        type Error = HttpError;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, HttpError>>> {
            self.0
                .poll_recv(cx)
                .map(|chunk| chunk.map(|b| Ok(hyper::body::Frame::data(b))))
        }
    }

    /// A GET whose body the guest has yet to write, sent through `client`.
    async fn send_unwritten_get(
        client: &PooledClient,
        addr: std::net::SocketAddr,
    ) -> (tokio::sync::mpsc::Sender<Bytes>, RequestIoFuture) {
        let (guest, body) = tokio::sync::mpsc::channel(1);
        let request = hyper::Request::get(format!("http://{addr}/"))
            .body(ChannelBody(body).boxed_unsync())
            .unwrap();
        let (response, io) = timeout(Duration::from_secs(5), client.send_request(request, None))
            .await
            .expect("response head timed out")
            .expect("request failed");
        assert_eq!(response.status(), 200);
        (guest, io)
    }

    /// A guest writes its request body after `handle` returns. hyper sends no
    /// body for a GET of unknown length and drops the one it was handed, so
    /// the body has to stay writable past the response; otherwise the guest's
    /// write fails as a closed stream, which wstd reports as "connection reset".
    #[tokio::test]
    async fn an_unsent_body_stays_writable_for_the_guest() {
        let (addr, _) = spawn_counting_server().await;
        let client = PooledClient::new(default_client_tls_config());
        let (guest, io) = send_unwritten_get(&client, addr).await;

        guest
            .send(Bytes::new())
            .await
            .expect("the guest's body was closed under it");
        drop(guest);
        assert!(Box::into_pin(io).await.is_ok());
    }

    /// Draining a body hyper never sends is bounded: a guest that keeps
    /// writing past the limit has the body closed under it.
    #[tokio::test]
    async fn an_unsent_body_is_closed_past_the_drain_limit() {
        let (addr, _) = spawn_counting_server().await;
        let client = PooledClient::new(default_client_tls_config());
        let (guest, _io) = send_unwritten_get(&client, addr).await;

        let chunk = Bytes::from(vec![0u8; 1024]);
        let chunks = 2 * UNSENT_BODY_DRAIN_LIMIT / chunk.len();
        let mut sent = 0;
        while sent < chunks && guest.send(chunk.clone()).await.is_ok() {
            sent += 1;
        }
        assert!(
            sent < chunks,
            "the drain read {sent} KiB of a body that is never sent"
        );
    }

    /// [`http1_sends_no_body`] mirrors hyper's own framing rule. hyper drops
    /// a body it will not send before writing the head, so whether the
    /// guest's end is closed once the response arrives is what hyper decided.
    #[tokio::test]
    async fn unsent_body_predicate_matches_hyper() {
        use hyper::Method;
        let (addr, _) = spawn_counting_server().await;
        let cases: &[(Method, &[(&str, &str)])] = &[
            (Method::GET, &[]),
            (Method::HEAD, &[]),
            (Method::POST, &[]),
            (Method::PUT, &[]),
            (Method::GET, &[("content-length", "0")]),
            (Method::POST, &[("content-length", "0")]),
            (Method::POST, &[("content-length", "00")]),
            (Method::POST, &[("content-length", "5")]),
            (Method::GET, &[("transfer-encoding", "chunked")]),
        ];
        for (method, headers) in cases {
            // A bare hyper pool: no `PooledClient`, so nothing replaces the body.
            let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
                .build::<_, ChannelBody>(HttpConnector::new());
            let (guest, body) = tokio::sync::mpsc::channel(1);
            let mut request = hyper::Request::builder()
                .method(method.clone())
                .uri(format!("http://{addr}/"));
            for (name, value) in *headers {
                request = request.header(*name, *value);
            }
            let (parts, body) = request.body(ChannelBody(body)).unwrap().into_parts();
            let predicted = http1_sends_no_body(&parts, &body);

            let response = timeout(
                Duration::from_secs(5),
                client.request(hyper::Request::from_parts(parts, body)),
            )
            .await
            .expect("response head timed out")
            .expect("request failed");
            assert_eq!(response.status(), 200);
            assert_eq!(
                guest.is_closed(),
                predicted,
                "{method} with {headers:?}: hyper and `http1_sends_no_body` disagree \
                 on whether the body is sent"
            );
        }
    }

    /// A POST of unknown length is not caught by the GET rule: its body still
    /// reaches the server, chunked, though the guest writes it late.
    #[tokio::test]
    async fn an_unknown_length_post_still_uploads_its_body() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (received_tx, received) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.ends_with(b"\r\n0\r\n\r\n") {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await;
            let _ = received_tx.send(buf);
        });

        let client = PooledClient::new(default_client_tls_config());
        let (guest, body) = tokio::sync::mpsc::channel(1);
        let request = hyper::Request::post(format!("http://{addr}/"))
            .body(ChannelBody(body).boxed_unsync())
            .unwrap();
        let send = tokio::spawn(async move { client.send_request(request, None).await });
        guest.send(Bytes::from_static(b"hello")).await.unwrap();
        drop(guest);

        let (response, _io) = timeout(Duration::from_secs(5), send)
            .await
            .expect("response head timed out")
            .unwrap()
            .expect("request failed");
        assert_eq!(response.status(), 200);
        let received = String::from_utf8(received.await.unwrap()).unwrap();
        assert!(
            received
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
                && received.contains("hello"),
            "the POST body never reached the server: {received:?}"
        );
    }

    /// A server that hangs up mid-body must surface as an error on the
    /// response body, not as a silently truncated success. On the pooled path
    /// this guarantee is enforced by hyper's content-length check surfacing
    /// through `TimedBody`'s error mapping — pin it here (ported from the
    /// per-request transport's test suite).
    #[tokio::test]
    async fn truncated_body_surfaces_as_body_error() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            // Promise five bytes, then hang up without sending them.
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n")
                .await;
            let _ = sock.flush().await;
            drop(sock);
        });

        let client = PooledClient::new(default_client_tls_config());
        let (response, io) = client
            .send_request(request(&format!("http://127.0.0.1:{port}/")), None)
            .await
            .expect("response head should arrive");
        let io = wasmtime_wasi::runtime::spawn(async move { Box::into_pin(io).await });

        let err = tokio::time::timeout(
            Duration::from_secs(3),
            BodyExt::collect(response.into_body()),
        )
        .await
        .expect("body read should not hang")
        .expect_err("a truncated body must not read as success");
        // The truncation itself, not merely "some hyper error": a body that ends
        // early carries an `UnexpectedEof`. wasmtime turns this into
        // `HttpProtocolError` for the guest.
        let HttpError::Hyper(hyper_err) = &err else {
            panic!("expected a hyper error, got {err:?}");
        };
        let truncated = std::error::Error::source(hyper_err)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .map(std::io::Error::kind);
        assert_eq!(
            truncated,
            Some(std::io::ErrorKind::UnexpectedEof),
            "expected a truncated body, got {err:?}"
        );
        drop(io);
    }

    /// The per-workload connection bound must hold under a concurrent burst:
    /// with a cap of 2, eight concurrent requests to a slow server must be
    /// funnelled through at most two connections (waiters pick up pooled
    /// connections as they free instead of opening new ones).
    #[tokio::test]
    async fn per_workload_connection_bound_holds_under_burst() {
        let (addr, conns) = spawn_counting_server_with_delay(Duration::from_millis(50)).await;
        let clients =
            WorkloadClients::with_quotas(default_client_tls_config(), test_quotas(2, 100));
        let uri = format!("http://{addr}/");

        let requests = (0..8).map(|_| {
            let client = clients.client("workload-a");
            let uri = uri.clone();
            async move {
                let (response, _io) = client
                    .send_request(request(&uri), test_options())
                    .await
                    .expect("request should succeed despite waiting for a connection");
                assert_eq!(response.status(), 200);
                // Drain the body so the connection is returned to the pool.
                let _ = response.into_body().collect().await;
            }
        });
        futures::future::join_all(requests).await;

        let opened = conns.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            opened <= 2,
            "per-workload cap of 2 must bound connections, but the server saw {opened}"
        );
    }

    /// The host-wide bound must hold across workloads, and dropping a
    /// workload's client must release its connections' permits so other
    /// workloads can connect again.
    #[tokio::test]
    async fn global_connection_bound_holds_across_workloads() {
        let (addr, conns) = spawn_counting_server_with_delay(Duration::from_millis(50)).await;
        let clients = WorkloadClients::with_quotas(default_client_tls_config(), test_quotas(4, 2));
        let uri = format!("http://{addr}/");

        // Workload A bursts 4 concurrent requests; the global cap of 2 must
        // funnel them through at most two connections.
        let requests = (0..4).map(|_| {
            let client = clients.client("workload-a");
            let uri = uri.clone();
            async move {
                let (response, _io) = client
                    .send_request(request(&uri), test_options())
                    .await
                    .expect("request should succeed despite waiting for a connection");
                assert_eq!(response.status(), 200);
                let _ = response.into_body().collect().await;
            }
        });
        futures::future::join_all(requests).await;
        let opened = conns.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            opened <= 2,
            "global cap of 2 must bound connections, but the server saw {opened}"
        );

        // Drop workload A's client (cache eviction). Its pool stays alive
        // until the burst's abandoned connect attempts — spawned to
        // completion by hyper and parked on the exhausted global semaphore —
        // give up at [`TEST_PERMIT_WAIT`]; the pool then drops, closing A's
        // idle connections and releasing their permits.
        clients.invalidate("workload-a");
        let deadline = tokio::time::Instant::now() + TEST_PERMIT_WAIT + Duration::from_secs(3);
        let host_wide = clients
            .quotas()
            .for_guest("probe")
            .global_permits()
            .expect("the test registry configures a host-wide ceiling");
        while host_wide.available_permits() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "global permits were never released after dropping workload A's client"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Workload B can now connect instead of starving on permits pinned by
        // A's idle pool.
        let client_b = clients.client("workload-b");
        let (response, _io) = client_b
            .send_request(request(&uri), test_options())
            .await
            .expect("workload B should connect once A's permits are released");
        assert_eq!(response.status(), 200);
    }

    /// Spawn an HTTP/1.1-over-TLS server whose certificate chains to a private
    /// CA, answering every request with `200 ok`. Returns the bound port and
    /// the CA certificate PEM.
    pub(crate) async fn private_ca_tls_server() -> (u16, String) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        crate::init_crypto();
        // An IP SAN, so tests can dial 127.0.0.1 directly rather than relying
        // on `localhost` resolving to the address the listener bound.
        let certified_key =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_pem = certified_key.cert.pem();
        let cert_der = certified_key.cert.der().clone();
        let key_der =
            rustls::pki_types::PrivateKeyDer::try_from(certified_key.signing_key.serialize_der())
                .unwrap();

        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => return,
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // Failed handshakes (the untrusted-CA case) just drop.
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let mut seen = Vec::new();
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match tls.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => seen.extend_from_slice(&buf[..n]),
                        }
                    }
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                });
            }
        });
        (port, ca_pem)
    }

    #[derive(Debug, Default)]
    struct SwappableIdentity(std::sync::RwLock<Option<Arc<rustls::sign::CertifiedKey>>>);

    impl rustls::client::ResolvesClientCert for SwappableIdentity {
        fn resolve(
            &self,
            _roots: &[&[u8]],
            _schemes: &[rustls::SignatureScheme],
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            self.0.read().unwrap().clone()
        }

        fn has_certs(&self) -> bool {
            self.0.read().unwrap().is_some()
        }
    }

    /// Every new pooled connection must run a full handshake and present the
    /// identity the resolver holds now, across TLS 1.2 and 1.3 and whether or
    /// not a certificate exists when the pool is built.
    #[tokio::test]
    async fn pooled_tls_connections_refresh_client_identity() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        crate::init_crypto();
        let dir = tempfile::tempdir().unwrap();
        let load = |stem| {
            let (certs, key) = write_identity(dir.path(), stem).load().unwrap();
            Arc::new(
                rustls::sign::CertifiedKey::from_der(
                    certs,
                    key,
                    rustls::crypto::CryptoProvider::get_default().unwrap(),
                )
                .unwrap(),
            )
        };
        let first = load("first");
        let second = load("second");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(first.cert[0].clone()).unwrap();
        roots.add(second.cert[0].clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .allow_unauthenticated()
            .build()
            .unwrap();
        let server = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let ca_path = dir.path().join("server.pem");
        std::fs::write(&ca_path, server.cert.pem()).unwrap();

        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for initially_available in [false, true] {
                let key =
                    rustls::pki_types::PrivateKeyDer::try_from(server.signing_key.serialize_der())
                        .unwrap();
                let mut config = rustls::ServerConfig::builder_with_protocol_versions(&[version])
                    .with_client_cert_verifier(Arc::clone(&verifier))
                    .with_single_cert(vec![server.cert.der().clone()], key)
                    .unwrap();
                config.ticketer = rustls::crypto::aws_lc_rs::Ticketer::new().unwrap();
                let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let (observed, mut observations) = tokio::sync::mpsc::channel(4);
                let worker = tokio::spawn(async move {
                    for _ in 0..4 {
                        let (tcp, _) = listener.accept().await.unwrap();
                        let mut tls = acceptor.accept(tcp).await.unwrap();
                        let kind = tls.get_ref().1.handshake_kind();
                        let peer = tls
                            .get_ref()
                            .1
                            .peer_certificates()
                            .and_then(|certs| certs.first())
                            .cloned();
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            request.push(tls.read_u8().await.unwrap());
                        }
                        tls.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await
                        .unwrap();
                        tls.shutdown().await.unwrap();
                        observed.send((kind, peer)).await.unwrap();
                    }
                });
                let resolver = Arc::new(SwappableIdentity::default());
                if initially_available {
                    *resolver.0.write().unwrap() = Some(Arc::clone(&first));
                }
                let tls = ClientTlsOptions {
                    roots: TrustRoots::ExtraOnly,
                    extra_ca_paths: vec![ca_path.clone()],
                    ..Default::default()
                }
                .build_with_resolver(Arc::clone(&resolver) as _)
                .unwrap();
                let client = PooledClient::new(tls);
                let initial = initially_available.then(|| Arc::clone(&first));
                for identity in [
                    initial,
                    Some(Arc::clone(&first)),
                    Some(Arc::clone(&second)),
                    None,
                ] {
                    *resolver.0.write().unwrap() = identity.clone();
                    timeout(Duration::from_secs(5), async {
                        let (response, _io) = client
                            .send_request(request(&format!("https://{addr}/")), test_options())
                            .await
                            .unwrap();
                        response.into_body().collect().await.unwrap();
                        let (kind, peer) = observations.recv().await.unwrap();
                        assert_eq!(kind, Some(rustls::HandshakeKind::Full));
                        assert_eq!(peer, identity.map(|key| key.cert[0].clone()));
                    })
                    .await
                    .expect("TLS identity request timed out");
                }
                worker.await.unwrap();
            }
        }
    }

    /// A resolver's per-destination configuration is what connections to
    /// that destination negotiate with, and no other destination's.
    #[tokio::test]
    async fn a_destination_configuration_applies_to_its_destination_only() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        crate::init_crypto();
        let dir = tempfile::tempdir().unwrap();
        let (certs, key) = write_identity(dir.path(), "svid").load().unwrap();
        let identity = Arc::new(
            rustls::sign::CertifiedKey::from_der(
                certs,
                key,
                rustls::crypto::CryptoProvider::get_default().unwrap(),
            )
            .unwrap(),
        );
        let mut roots = rustls::RootCertStore::empty();
        roots.add(identity.cert[0].clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .allow_unauthenticated()
            .build()
            .unwrap();
        let server = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let ca_path = dir.path().join("server.pem");
        std::fs::write(&ca_path, server.cert.pem()).unwrap();
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(server.signing_key.serialize_der()).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![server.cert.der().clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

        let mut ports = Vec::new();
        let (observed, mut observations) = tokio::sync::mpsc::channel(4);
        for destination in 0..2 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            ports.push(port);
            let acceptor = acceptor.clone();
            let observed = observed.clone();
            tokio::spawn(async move {
                for _ in 0..if destination == 0 { 3 } else { 1 } {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut tls = acceptor.accept(tcp).await.unwrap();
                    let peer = tls
                        .get_ref()
                        .1
                        .peer_certificates()
                        .and_then(|certs| certs.first())
                        .cloned();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(tls.read_u8().await.unwrap());
                    }
                    tls.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await
                    .unwrap();
                    tls.shutdown().await.unwrap();
                    observed.send((port, peer)).await.unwrap();
                }
            });
        }

        let options = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![ca_path],
            ..Default::default()
        };
        let plain = options.build().unwrap();
        let presenting = Arc::new(SwappableIdentity::default());
        *presenting.0.write().unwrap() = Some(Arc::clone(&identity));
        let with_identity = options.build_with_resolver(presenting as _).unwrap();

        struct OneDestination {
            plain: Arc<rustls::ClientConfig>,
            with_identity: Arc<rustls::ClientConfig>,
            port: u16,
        }
        impl ClientTlsConfigResolver for OneDestination {
            fn config_for(&self, _: &str) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.plain)
            }
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.plain)
            }
            fn destination_tls(
                &self,
                workload_id: &str,
                host: &str,
                port: u16,
            ) -> Option<DestinationTls> {
                (workload_id == "w1" && host == "127.0.0.1" && port == self.port)
                    .then(|| DestinationTls::new(Arc::clone(&self.with_identity)))
            }
        }
        let clients = WorkloadClients::with_tls_config_resolver(
            Arc::new(OneDestination {
                plain: Arc::clone(&plain),
                with_identity,
                port: ports[0],
            }),
            crate::host::quota::QuotaRegistry::new(Default::default(), None),
        );
        for port in &ports {
            let (response, _io) = timeout(
                Duration::from_secs(5),
                clients.client("w1").send_request(
                    request(&format!("https://127.0.0.1:{port}/")),
                    test_options(),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            response.into_body().collect().await.unwrap();
            let (seen, peer) = observations.recv().await.unwrap();
            assert_eq!(seen, *port);
            let expected = (*port == ports[0]).then(|| identity.cert[0].clone());
            assert_eq!(peer, expected, "port {port}");
        }

        struct Select(TlsSelection);
        impl CallerTlsPolicy for Select {
            fn select(&self, _: &TlsRequest<'_>) -> TlsSelection {
                self.0.clone()
            }
        }
        let uri: http::Uri = format!("https://127.0.0.1:{}/", ports[0]).parse().unwrap();
        for selection in [
            TlsSelection::WithoutIdentity,
            TlsSelection::Selected {
                key: "plugin-grant".into(),
                rotation: 0,
                config: plain,
            },
        ] {
            // The workload resolver would present an identity here. An explicit
            // plugin selection must authenticate with only its own grant.
            let client = clients
                .client_for("w1", &uri, Some(&Select(selection)))
                .unwrap();
            let (response, _io) = timeout(
                Duration::from_secs(5),
                client.send_request(request(&uri.to_string()), test_options()),
            )
            .await
            .unwrap()
            .unwrap();
            response.into_body().collect().await.unwrap();
            let (seen, peer) = observations.recv().await.unwrap();
            assert_eq!(seen, ports[0]);
            assert!(
                peer.is_none(),
                "plugin selection inherited the resolver's identity"
            );
        }
    }

    /// HTTPS to a server behind a private CA must work once that CA is added
    /// via `extra_ca_paths`, and must keep failing with a TLS error without it.
    #[tokio::test]
    async fn extra_ca_enables_https_to_private_ca_server() {
        let (port, ca_pem) = private_ca_tls_server().await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();

        // Without the CA: the handshake must fail with a TLS error.
        let default_client = PooledClient::new(default_client_tls_config());
        let err = default_client
            .send_request(
                request(&format!("https://127.0.0.1:{port}/")),
                test_options(),
            )
            .await
            .err()
            .expect("untrusted CA must fail");
        assert!(
            matches!(err, HttpError::TlsProtocolError),
            "expected TlsProtocolError, got {err:?}"
        );

        // With the CA: the same request must succeed.
        let tls = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![ca_path],
            ..Default::default()
        }
        .build()
        .unwrap();
        let client = PooledClient::new(tls);
        let (response, _io) = client
            .send_request(
                request(&format!("https://127.0.0.1:{port}/")),
                test_options(),
            )
            .await
            .expect("request with the private CA trusted should succeed");
        assert_eq!(response.status(), 200);
    }

    /// A workload client built before the resolver began answering with the
    /// host's configuration still trusts the workload's CA, so a secret gets a
    /// client of its own.
    #[tokio::test]
    async fn a_secret_never_rides_a_client_built_from_an_older_config() {
        struct Switching {
            workload: Arc<rustls::ClientConfig>,
            host: Arc<rustls::ClientConfig>,
            switched: std::sync::atomic::AtomicBool,
        }
        impl ClientTlsConfigResolver for Switching {
            fn config_for(&self, _workload_id: &str) -> Arc<rustls::ClientConfig> {
                if self.switched.load(std::sync::atomic::Ordering::SeqCst) {
                    Arc::clone(&self.host)
                } else {
                    Arc::clone(&self.workload)
                }
            }
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.host)
            }
            fn destination_tls(&self, _: &str, _: &str, _: u16) -> Option<DestinationTls> {
                None
            }
        }

        let (port, ca_pem) = private_ca_tls_server().await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();
        let workload = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![ca_path],
            ..Default::default()
        }
        .build()
        .unwrap();
        let resolver = Arc::new(Switching {
            workload,
            host: default_client_tls_config(),
            switched: false.into(),
        });
        let clients =
            WorkloadClients::with_tls_config_resolver(resolver.clone(), test_quotas(4, 16));
        let uri = format!("https://127.0.0.1:{port}/");

        let (response, _io) = clients
            .client("wl")
            .send_request(request(&uri), test_options())
            .await
            .expect("the workload's own trust root serves its own requests");
        assert_eq!(response.status(), 200);
        resolver
            .switched
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let secret = clients.client_carrying_secret("wl");
        assert!(Arc::ptr_eq(&secret.tls_config(), &resolver.host));
        let err = secret
            .send_request(request(&uri), test_options())
            .await
            .err()
            .expect("a secret must not trust the workload's CA");
        assert!(matches!(err, HttpError::TlsProtocolError), "{err:?}");
    }

    /// A workload trusting a private CA reaches its server, but a request
    /// carrying a secret goes over the host's own roots and cannot.
    #[tokio::test]
    async fn a_secret_never_rides_a_workload_trust_root() {
        struct PerWorkload {
            workload: Arc<rustls::ClientConfig>,
            host: Arc<rustls::ClientConfig>,
        }
        impl ClientTlsConfigResolver for PerWorkload {
            fn config_for(&self, _workload_id: &str) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.host)
            }
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.host)
            }
            fn destination_tls(&self, _: &str, _: &str, _: u16) -> Option<DestinationTls> {
                Some(DestinationTls::new(Arc::clone(&self.workload)))
            }
        }

        let (port, ca_pem) = private_ca_tls_server().await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();
        let workload = ClientTlsOptions {
            roots: TrustRoots::ExtraOnly,
            extra_ca_paths: vec![ca_path],
            ..Default::default()
        }
        .build()
        .unwrap();
        let clients = WorkloadClients::with_tls_config_resolver(
            Arc::new(PerWorkload {
                workload,
                host: default_client_tls_config(),
            }),
            test_quotas(4, 16),
        );
        let uri = format!("https://127.0.0.1:{port}/");

        let (response, _io) = clients
            .client("wl")
            .send_request(request(&uri), test_options())
            .await
            .expect("the workload's own trust root serves its own requests");
        assert_eq!(response.status(), 200);
        let err = clients
            .client_carrying_secret("wl")
            .send_request(request(&uri), test_options())
            .await
            .err()
            .expect("a secret must not trust the workload's CA");
        assert!(matches!(err, HttpError::TlsProtocolError), "{err:?}");
    }

    #[test]
    fn workload_clients_share_transports_only_with_the_same_tls_configuration() {
        let resolver = per_workload_resolver();
        let clients =
            WorkloadClients::with_tls_config_resolver(resolver.clone(), test_quotas(1, 1));
        let regular = clients.client("a");
        let secret = clients.client_carrying_secret("a");
        assert!(Arc::ptr_eq(&regular.tls_config(), &resolver.a));
        assert!(Arc::ptr_eq(&secret.tls_config(), &resolver.host));
        assert!(!Arc::ptr_eq(&regular.inner, &secret.inner));
        assert!(Arc::ptr_eq(
            &clients.client("shared").inner,
            &clients.client_carrying_secret("shared").inner,
        ));
    }

    #[tokio::test]
    async fn overlapping_rpcs_share_one_slot_within_each_tls_identity() {
        use std::sync::atomic::Ordering;

        let (addr, connections) = spawn_counting_h2c_server().await;
        let uri = format!("http://{addr}/svc.Test/Call");
        let clients =
            WorkloadClients::with_tls_config_resolver(per_workload_resolver(), test_quotas(1, 1));
        for (expected, client) in [
            (1, clients.client("a")),
            (2, clients.client_carrying_secret("a")),
        ] {
            let (first, _) = client
                .send_grpc_request(grpc_request(&uri), test_options())
                .await
                .unwrap();
            // Keep the first response body open while a second stream uses the only slot.
            let (second, _) = client
                .send_grpc_request(grpc_request(&uri), test_options())
                .await
                .unwrap();
            assert_eq!(second.into_body().collect().await.unwrap().to_bytes(), "ok");
            assert_eq!(first.into_body().collect().await.unwrap().to_bytes(), "ok");
            assert_eq!(connections.load(Ordering::SeqCst), expected);
        }
    }

    #[tokio::test]
    async fn a_split_tls_origin_pool_shares_one_connection_and_closes_it_after_the_last_rpc() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let opened = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let (server_opened, server_closed) = (Arc::clone(&opened), Arc::clone(&closed));
        // Each response body stays open until the test releases it, so both
        // RPCs are in flight when the second one starts. A body that had
        // already ended would release the origin pool early and let the
        // second RPC open a new connection.
        let (release, released) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                server_opened.fetch_add(1, Ordering::SeqCst);
                let closed = Arc::clone(&server_closed);
                let released = released.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        move |_req: hyper::Request<hyper::body::Incoming>| {
                            let released = released.clone();
                            async move {
                                let frames = futures::stream::unfold(
                                    (false, released),
                                    |(sent, mut released)| async move {
                                        if sent {
                                            let _ = released.wait_for(|&r| r).await;
                                            return None;
                                        }
                                        let frame =
                                            hyper::body::Frame::data(Bytes::from_static(b"ok"));
                                        Some((
                                            Ok::<_, std::convert::Infallible>(frame),
                                            (true, released),
                                        ))
                                    },
                                );
                                Ok::<_, std::convert::Infallible>(hyper::Response::new(
                                    http_body_util::StreamBody::new(frames),
                                ))
                            }
                        },
                    );
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                    closed.fetch_add(1, Ordering::SeqCst);
                });
            }
        });

        let uri = format!("http://{addr}/svc.Test/Call");
        // A quota of two would let a second connection open if the origin
        // pool stopped multiplexing.
        let clients =
            WorkloadClients::with_tls_config_resolver(per_workload_resolver(), test_quotas(2, 2));
        let client = clients.client_carrying_secret("a");
        let (first, _) = client
            .send_grpc_request(grpc_request(&uri), test_options())
            .await
            .unwrap();
        let (second, _) = client
            .send_grpc_request(grpc_request(&uri), test_options())
            .await
            .unwrap();
        assert_eq!(
            opened.load(Ordering::SeqCst),
            1,
            "concurrent RPCs share one connection"
        );
        assert_eq!(closed.load(Ordering::SeqCst), 0);

        release.send(true).unwrap();
        assert_eq!(first.into_body().collect().await.unwrap().to_bytes(), "ok");
        assert_eq!(second.into_body().collect().await.unwrap().to_bytes(), "ok");
        tokio::time::timeout(Duration::from_secs(5), async {
            while closed.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the origin's connection closes once its last RPC finishes");
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn separate_tls_clients_can_take_turns_using_one_connection_slot() {
        let (http_addr, http_connections) = spawn_counting_server().await;
        let (grpc_addr, grpc_connections) = spawn_counting_h2c_server().await;
        let http_uri = format!("http://{http_addr}/");
        let grpc_uri = format!("http://{grpc_addr}/svc.Test/Call");
        let resolver = per_workload_resolver();
        let clients = WorkloadClients::with_tls_config_resolver(resolver, test_quotas(1, 1));
        let regular = clients.client("a");
        let secret = clients.client_carrying_secret("a");

        for client in [&regular, &secret, &regular, &secret] {
            let (http, _) = client
                .send_request(request(&http_uri), test_options())
                .await
                .unwrap();
            assert_eq!(http.status(), 200);
            assert_eq!(http.into_body().collect().await.unwrap().to_bytes(), "ok");

            let (grpc, _) = client
                .send_grpc_request(grpc_request(&grpc_uri), test_options())
                .await
                .unwrap();
            assert_eq!(grpc.status(), 200);
            assert_eq!(grpc.into_body().collect().await.unwrap().to_bytes(), "ok");
        }
        use std::sync::atomic::Ordering;
        assert_eq!(http_connections.load(Ordering::SeqCst), 4);
        assert_eq!(grpc_connections.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn an_active_request_does_not_pin_an_idle_connection_for_the_other_tls_client() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        let (fast, _) = spawn_counting_server().await;
        let fast_uri = format!("http://{fast}/");
        let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_uri = format!("http://{}/", slow.local_addr().unwrap());
        let (started, request_arrived) = oneshot::channel();
        let (resume, release_response) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = slow.accept().await.unwrap();
            assert!(stream.read(&mut [0; 4096]).await.unwrap() > 0);
            started.send(()).unwrap();
            release_response.await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let clients =
            WorkloadClients::with_tls_config_resolver(per_workload_resolver(), test_quotas(2, 2));
        let regular = clients.client("a");
        let (response, _) = regular
            .send_request(request(&fast_uri), test_options())
            .await
            .unwrap();
        response.into_body().collect().await.unwrap();

        let active = tokio::spawn(async move {
            let (response, _) = regular
                .send_request(request(&slow_uri), test_options())
                .await
                .unwrap();
            response.into_body().collect().await.unwrap().to_bytes()
        });
        timeout(Duration::from_secs(5), request_arrived)
            .await
            .unwrap()
            .unwrap();
        let (response, _) = clients
            .client_carrying_secret("a")
            .send_request(request(&fast_uri), test_options())
            .await
            .expect("the completed ordinary request must relinquish its connection slot");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "ok"
        );
        assert!(!active.is_finished());
        resume.send(()).unwrap();
        assert_eq!(active.await.unwrap(), "ok");
        server.await.unwrap();
    }

    fn egress_gate(
        mode: crate::sockets::policy::EgressMode,
        egress_addrs: crate::host::egress_policy::EgressAddressPolicy,
    ) -> (EgressAddressGate, Arc<crate::host::quota::PolicyMeters>) {
        let meters = Arc::new(crate::host::quota::PolicyMeters::default());
        let gate = EgressAddressGate::from_socket_policy(&crate::sockets::policy::SocketPolicy {
            egress_mode: mode,
            egress_addrs,
            meters: Some(Arc::clone(&meters)),
            ..Default::default()
        });
        (gate, meters)
    }

    /// A workload's pooled client behind the host's default range policy.
    fn gated_client(
        mode: crate::sockets::policy::EgressMode,
        tls: Arc<rustls::ClientConfig>,
    ) -> (PooledClient, Arc<crate::host::quota::PolicyMeters>) {
        let (gate, meters) = egress_gate(mode, Default::default());
        let clients = WorkloadClients::new(tls);
        assert!(clients.install_egress_gate(gate));
        (clients.client("workload"), meters)
    }

    fn host_loopback_gate() -> EgressAddressGate {
        EgressAddressGate::from_socket_policy(&crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn the_reserved_host_name_reaches_loopback_for_http_and_grpc() -> anyhow::Result<()> {
        let (http_addr, _) = spawn_counting_server().await;
        let (grpc_addr, _) = spawn_counting_h2c_server().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        let client = clients.client("workload");
        let (response, _io) = client
            .send_request(
                request(&format!(
                    "http://host.wasmcloud.internal:{}/",
                    http_addr.port()
                )),
                test_options(),
            )
            .await?;
        assert_eq!(response.status(), 200);
        let (response, _io) = client
            .send_grpc_request(
                grpc_request(&format!(
                    "http://host.wasmcloud.internal:{}/svc.Test/Call",
                    grpc_addr.port()
                )),
                test_options(),
            )
            .await?;
        assert_eq!(response.status(), 200);
        let stream = connect_http_tcp(
            &format!("HOST.WASMCLOUD.INTERNAL.:{}", http_addr.port()),
            Duration::from_secs(5),
            Some(&host_loopback_gate()),
        )
        .await?;
        assert_eq!(stream.peer_addr()?, http_addr);
        for uri in ["http://169.254.169.254/", "http://[64:ff9b::7f00:1]/"] {
            let result = client.send_request(request(uri), test_options()).await;
            assert!(
                matches!(result, Err(HttpError::DestinationIpProhibited)),
                "{uri} must still pass the ordinary address gate"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_reserved_host_name_keeps_the_host_gate_and_port_reservations() -> anyhow::Result<()>
    {
        use crate::host::declared_port::Protocol;
        use crate::host::ports::{PortOwner, PortTable};
        use crate::sockets::policy::SocketPolicy;

        let (addr, connections) = spawn_counting_server().await;
        let table = PortTable::new();
        let _owned = table.reserve(Protocol::Tcp, addr, PortOwner::Host("ingress".into()))?;
        for policy in [
            SocketPolicy::default(),
            SocketPolicy {
                host_loopback_enabled: true,
                host_owned_ports: Some(table),
                ..Default::default()
            },
        ] {
            let gate = EgressAddressGate::from_socket_policy(&policy);
            let clients = WorkloadClients::new(default_client_tls_config());
            clients.install_egress_gate(gate.clone());
            let result = clients
                .client("workload")
                .send_request(
                    request(&format!("http://host.wasmcloud.internal:{}/", addr.port())),
                    test_options(),
                )
                .await;
            assert!(matches!(result, Err(HttpError::DestinationIpProhibited)));
            let result = connect_http_tcp(
                &format!("host.wasmcloud.internal:{}", addr.port()),
                Duration::from_secs(5),
                Some(&gate),
            )
            .await;
            assert!(matches!(result, Err(HttpError::DestinationIpProhibited)));
        }
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
        Ok(())
    }

    /// The DNS-rebinding shape: `allowedHosts` let the guest name `localhost`,
    /// and the name resolves to the machine itself. Nothing is dialed.
    #[tokio::test]
    async fn a_name_resolving_to_loopback_is_refused_when_enforcing() {
        let (addr, conns) = spawn_counting_server().await;
        let (client, meters) = gated_client(
            crate::sockets::policy::EgressMode::Enforce,
            default_client_tls_config(),
        );
        for uri in [
            format!("http://localhost:{}/", addr.port()),
            format!("http://{addr}/"),
        ] {
            let err = client
                .send_request(request(&uri), test_options())
                .await
                .err()
                .expect("loopback must be refused");
            assert!(
                matches!(err, HttpError::DestinationIpProhibited),
                "{uri}: expected DestinationIpProhibited, got {err:?}"
            );
        }
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(meters.denied(crate::sockets::DenyReason::HostLoopbackNotPermitted) >= 2);
    }

    /// The metadata address in its IPv4-mapped spelling, as a literal: judged
    /// before any connect or permit, since hyper-util never resolves one.
    #[tokio::test]
    async fn the_metadata_address_is_refused_in_every_spelling() {
        let (client, _) = gated_client(
            crate::sockets::policy::EgressMode::Enforce,
            default_client_tls_config(),
        );
        for uri in [
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
        ] {
            let err = client
                .send_request(request(uri), test_options())
                .await
                .err()
                .expect("the metadata address must be refused");
            assert!(
                matches!(err, HttpError::DestinationIpProhibited),
                "{uri}: expected DestinationIpProhibited, got {err:?}"
            );
        }
    }

    /// Explicit host-loopback access remains closed in count mode.
    #[tokio::test]
    async fn count_mode_does_not_open_http_loopback() {
        let (addr, conns) = spawn_counting_server().await;
        let (client, meters) = gated_client(
            crate::sockets::policy::EgressMode::Count,
            default_client_tls_config(),
        );
        let result = client
            .send_request(
                request(&format!("http://localhost:{}/", addr.port())),
                test_options(),
            )
            .await;
        assert!(matches!(result, Err(HttpError::DestinationIpProhibited)));
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(meters.denied(crate::sockets::DenyReason::HostLoopbackNotPermitted) >= 1);
    }

    /// A caller whose policy selects its own TLS, or withholds an identity,
    /// gets a pool of its own; that pool is behind the host's gate too.
    #[tokio::test]
    async fn a_callers_selected_pools_are_gated_too() {
        struct Select(TlsSelection);
        impl CallerTlsPolicy for Select {
            fn select(&self, _request: &TlsRequest<'_>) -> TlsSelection {
                self.0.clone()
            }
        }
        let (addr, conns) = spawn_counting_server().await;
        let (gate, _) = egress_gate(
            crate::sockets::policy::EgressMode::Enforce,
            Default::default(),
        );
        let clients = WorkloadClients::new(default_client_tls_config());
        assert!(clients.install_egress_gate(gate));
        let uri: http::Uri = format!("http://localhost:{}/", addr.port())
            .parse()
            .unwrap();
        for selection in [
            TlsSelection::WithoutIdentity,
            TlsSelection::Selected {
                key: "grant".into(),
                rotation: 0,
                config: default_client_tls_config(),
            },
        ] {
            let client = clients
                .client_for("plugin", &uri, Some(&Select(selection)))
                .unwrap();
            let err = client
                .send_request(request(&uri.to_string()), test_options())
                .await
                .err()
                .expect("loopback must be refused");
            assert!(
                matches!(err, HttpError::DestinationIpProhibited),
                "expected DestinationIpProhibited, got {err:?}"
            );
        }
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pooled_grpc_egress_is_gated_too() {
        let (addr, conns) = spawn_counting_h2c_server().await;
        let (client, _) = gated_client(
            crate::sockets::policy::EgressMode::Enforce,
            default_client_tls_config(),
        );
        let err = client
            .send_grpc_request(
                grpc_request(&format!("http://localhost:{}/svc.Test/Call", addr.port())),
                test_options(),
            )
            .await
            .err()
            .expect("loopback must be refused");
        assert!(
            matches!(err, HttpError::DestinationIpProhibited),
            "expected DestinationIpProhibited, got {err:?}"
        );
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The per-request gRPC connection a non-pooling handler falls back to.
    #[tokio::test]
    async fn the_unpooled_connect_dials_only_what_the_gate_permits() {
        let (addr, conns) = spawn_counting_server().await;
        let authority = format!("localhost:{}", addr.port());
        let (enforcing, _) = egress_gate(
            crate::sockets::policy::EgressMode::Enforce,
            Default::default(),
        );
        let err = connect_http_tcp(&authority, Duration::from_secs(5), Some(&enforcing))
            .await
            .expect_err("loopback must be refused");
        assert!(
            matches!(err, HttpError::DestinationIpProhibited),
            "expected DestinationIpProhibited, got {err:?}"
        );
        let (counting, _) = egress_gate(
            crate::sockets::policy::EgressMode::Count,
            Default::default(),
        );
        connect_http_tcp(&authority, Duration::from_secs(5), Some(&counting))
            .await
            .expect_err("count mode must retain the host loopback gate");
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn http_loopback_exception_never_applies_to_ordinary_dns_answers() {
        let gate = host_loopback_gate();
        assert!(http_loopback_addrs("backend.example", 3000).is_none());
        for target in [
            "127.0.0.1:3000",
            "[::1]:3000",
            "[::ffff:127.0.0.1]:3000",
            "169.254.169.254:80",
            "[fd00:ec2::254]:80",
            "[64:ff9b::7f00:1]:3000",
            "[2002:7f00:1::]:3000",
            "[::127.0.0.1]:3000",
        ] {
            assert!(gate.filter([target.parse().unwrap()]).is_err(), "{target}");
        }
    }

    #[tokio::test]
    async fn explicit_http_grants_are_checked_before_reusing_a_workloads_pool() -> anyhow::Result<()>
    {
        use crate::host::declared_port::Protocol;
        use crate::host::http::{DevRouter, HostEgress, Ingress};
        use crate::host::ports::{PortOwner, PortTable};
        use crate::sockets::policy::SocketPolicy;

        let http_backend = spawn_counting_server().await;
        let grpc_backend = spawn_counting_h2c_server().await;
        for ((addr, connections), grpc) in [(http_backend, false), (grpc_backend, true)] {
            let server = Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?;
            let table = PortTable::new();
            server.install_egress_gate(EgressAddressGate::from_socket_policy(&SocketPolicy {
                host_loopback_enabled: true,
                host_owned_ports: Some(Arc::clone(&table)),
                ..Default::default()
            }));
            let uri = format!("http://localhost:{}/", addr.port());
            let grant = [uri.parse::<crate::host::allowed_hosts::AllowedHost>()?];
            let build_request = || {
                if grpc {
                    grpc_request(&uri)
                } else {
                    request(&uri)
                }
            };
            for allowed in [
                &grant[..],
                &[crate::host::allowed_hosts::AllowedHost::Any][..],
                &[][..],
                &grant[..],
            ] {
                let result = Box::into_pin(server.outgoing_request(
                    "shared-workload",
                    build_request(),
                    test_options(),
                    Box::new(async { Ok(()) }),
                    allowed,
                ))
                .await;
                if allowed == grant {
                    let (response, _io) = result?;
                    assert_eq!(response.status(), 200);
                    response.into_body().collect().await?;
                } else {
                    assert!(matches!(result, Err(HttpError::HttpRequestDenied)));
                }
            }
            assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
            let _owned = table.reserve(Protocol::Tcp, addr, PortOwner::Host("ingress".into()))?;
            let result = Box::into_pin(server.outgoing_request(
                "shared-workload",
                build_request(),
                test_options(),
                Box::new(async { Ok(()) }),
                &grant,
            ))
            .await;
            assert!(
                matches!(result, Err(HttpError::HttpRequestDenied)),
                "a pooled connection cannot bypass a new host port reservation"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn http_loopback_transport_supports_pooled_http_grpc_and_fallback() -> anyhow::Result<()>
    {
        let (http_addr, _) = spawn_counting_server().await;
        let (grpc_addr, _) = spawn_counting_h2c_server().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        let client = clients.client("workload");
        for uri in [
            format!("http://localhost:{}/", http_addr.port()),
            format!("http://{http_addr}/"),
        ] {
            let (response, _io) = client.send_request(request(&uri), test_options()).await?;
            assert_eq!(response.status(), 200);
            response.into_body().collect().await?;
        }
        let (response, _io) = client
            .send_grpc_request(
                grpc_request(&format!(
                    "http://localhost:{}/svc.Test/Call",
                    grpc_addr.port()
                )),
                test_options(),
            )
            .await?;
        assert_eq!(response.status(), 200);
        let stream = connect_http_tcp(
            &format!("localhost:{}", http_addr.port()),
            Duration::from_secs(5),
            Some(&host_loopback_gate()),
        )
        .await?;
        assert_eq!(stream.peer_addr()?, http_addr);
        Ok(())
    }

    #[tokio::test]
    async fn http_loopback_transport_supports_ipv6_and_mapped_literals() -> anyhow::Result<()> {
        let (v4, _) = spawn_counting_server().await;
        let (v6, _) = spawn_counting_server_on("[::1]:0", Duration::ZERO).await;
        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        let client = clients.client("workload");
        for authority in [
            format!("[::ffff:127.0.0.1]:{}", v4.port()),
            v6.to_string(),
            format!("localhost:{}", v6.port()),
        ] {
            let (response, _io) = client
                .send_request(request(&format!("http://{authority}/")), test_options())
                .await
                .with_context(|| format!("pooled HTTP to {authority} failed"))?;
            assert_eq!(response.status(), 200);
            response.into_body().collect().await?;
            let stream = connect_http_tcp(
                &authority,
                Duration::from_secs(5),
                Some(&host_loopback_gate()),
            )
            .await?;
            assert!(stream.peer_addr()?.ip().is_loopback());
        }
        Ok(())
    }

    #[test]
    fn tcp_dialing_canonicalizes_only_ipv4_mapped_literals() -> anyhow::Result<()> {
        for (original, expected) in [
            (
                "http://[::ffff:127.0.0.1]/path?query=1",
                "http://127.0.0.1/path?query=1",
            ),
            (
                "https://[::ffff:7f00:1]:443/path",
                "https://127.0.0.1:443/path",
            ),
            ("http://[::1]:3000/path", "http://[::1]:3000/path"),
            ("https://localhost:3000/path", "https://localhost:3000/path"),
            (
                "https://host.wasmcloud.internal:3000/path",
                "https://host.wasmcloud.internal:3000/path",
            ),
        ] {
            assert_eq!(
                canonical_tcp_uri(original.parse()?).unwrap(),
                expected.parse::<hyper::Uri>()?
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn mapped_tcp_dialing_preserves_tls_identity_and_http_host() -> anyhow::Result<()> {
        let (port, ca_pem, names) = sni_recording_tls_server("::ffff:127.0.0.1").await;
        let dir = tempfile::tempdir()?;
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem)?;
        let clients = WorkloadClients::new(
            ClientTlsOptions {
                roots: TrustRoots::ExtraOnly,
                extra_ca_paths: vec![ca_path],
                ..Default::default()
            }
            .build()?,
        );
        clients.install_egress_gate(host_loopback_gate());
        let authority = format!("[::ffff:127.0.0.1]:{port}");
        let (response, _io) = clients
            .client("workload")
            .send_request(request(&format!("https://{authority}/")), test_options())
            .await?;
        assert_eq!(response.status(), 200);
        response.into_body().collect().await?;
        assert_eq!(
            *names.lock().unwrap(),
            [authority],
            "IP TLS uses no SNI; the HTTP Host must retain its original mapped spelling"
        );
        Ok(())
    }

    /// A TLS server behind a private CA that records TLS SNI followed by the
    /// HTTP Host header each client sent.
    async fn sni_recording_tls_server(
        name: &str,
    ) -> (u16, String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        crate::init_crypto();
        let certified_key = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        let ca_pem = certified_key.cert.pem();
        let key_der =
            rustls::pki_types::PrivateKeyDer::try_from(certified_key.signing_key.serialize_der())
                .unwrap();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certified_key.cert.der().clone()], key_der)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let names = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_names = Arc::clone(&names);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let seen_names = Arc::clone(&seen_names);
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    if let Some(name) = tls.get_ref().1.server_name() {
                        seen_names.lock().unwrap().push(name.to_string());
                    }
                    let mut buf = [0u8; 4096];
                    let mut seen = Vec::new();
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match tls.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => seen.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&seen);
                    let host = head.lines().find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("host")
                            .then(|| value.trim().to_string())
                    });
                    seen_names.lock().unwrap().push(host.unwrap_or_default());
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                });
            }
        });
        (port, ca_pem, names)
    }

    /// The gate filters addresses, never the URI, so TLS to a permitted host
    /// still names the host: SNI carries it and the certificate is verified
    /// against it.
    #[tokio::test]
    async fn tls_through_the_gate_keeps_the_hostname() {
        for hostname in ["localhost", "host.wasmcloud.internal"] {
            let (port, ca_pem, names) = sni_recording_tls_server(hostname).await;
            let dir = tempfile::tempdir().unwrap();
            let ca_path = dir.path().join("ca.pem");
            std::fs::write(&ca_path, ca_pem).unwrap();
            let tls = ClientTlsOptions {
                roots: TrustRoots::ExtraOnly,
                extra_ca_paths: vec![ca_path],
                ..Default::default()
            }
            .build()
            .unwrap();
            let clients = WorkloadClients::new(tls);
            clients.install_egress_gate(host_loopback_gate());
            let (response, _io) = clients
                .client("workload")
                .send_request(
                    request(&format!("https://{hostname}:{port}/")),
                    test_options(),
                )
                .await
                .expect("a permitted host must be reachable over TLS");
            assert_eq!(response.status(), 200);
            assert_eq!(
                *names.lock().unwrap(),
                [hostname.to_string(), format!("{hostname}:{port}")]
            );
        }
    }

    #[tokio::test]
    async fn selected_pool_reuses_idle_http1_connections() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_server = Arc::clone(&accepts);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts_server.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        for _ in 0..2 {
            let (response, _io) = clients
                .client_with("plugin", TlsSelection::WithoutIdentity)
                .unwrap()
                .send_request(request(&format!("http://{addr}/")), test_options())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let _ = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap();
        }
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "sequential HTTP/1.1 requests through selected_pool should reuse the idle connection"
        );
        server.abort();
    }

    /// An HTTP/1.1 server that answers every request on a kept-alive
    /// connection, counting the connections it accepts and reporting each
    /// one's index when the client closes it.
    struct ClosingServer {
        addr: std::net::SocketAddr,
        accepts: Arc<std::sync::atomic::AtomicUsize>,
        closed: tokio::sync::mpsc::UnboundedReceiver<usize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl ClosingServer {
        async fn start() -> Self {
            use std::sync::atomic::Ordering;
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let accepts_server = Arc::clone(&accepts);
            let (closed_tx, closed) = tokio::sync::mpsc::unbounded_channel::<usize>();
            let task = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let id = accepts_server.fetch_add(1, Ordering::SeqCst);
                    let closed_tx = closed_tx.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = stream.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if stream
                                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        let _ = closed_tx.send(id);
                    });
                }
            });
            Self {
                addr,
                accepts,
                closed,
                task,
            }
        }

        fn accepts(&self) -> usize {
            self.accepts.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Send one request through `client` and read the whole response,
        /// leaving the connection idle in its pool.
        async fn send(&self, client: PooledClient) {
            let (response, _io) = client
                .send_request(request(&format!("http://{}/", self.addr)), test_options())
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let _ = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap();
        }

        /// The index of the next connection the client closes.
        async fn next_closed(&mut self, what: &str) -> usize {
            tokio::time::timeout(Duration::from_secs(5), self.closed.recv())
                .await
                .unwrap_or_else(|_| panic!("{what}"))
                .unwrap()
        }
    }

    impl Drop for ClosingServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn selected_tls(rotation: u64) -> TlsSelection {
        TlsSelection::Selected {
            key: "tls-0".into(),
            rotation,
            config: default_client_tls_config(),
        }
    }

    /// Give `count` other callers a selected pool each, all cached before
    /// any the test makes next.
    fn crowd_selected_pools(clients: &WorkloadClients, count: usize) {
        for index in 0..count {
            clients
                .client_with(&format!("other-{index}"), selected_tls(0))
                .unwrap();
        }
    }

    // The tests below check that a retired pool's idle connection closes
    // without waiting on other activity. A test running alongside them in the
    // same process can close it on their behalf, so they catch a regression
    // reliably only in a process of their own, which is how nextest runs them.

    /// A rotated credential's first request pools apart from the replaced
    /// one's connections and closes those left idle, rather than leaving them
    /// open, still authenticated by the earlier certificate, until they time out.
    #[tokio::test]
    async fn a_new_rotation_closes_idle_connections_of_the_previous_one() {
        let mut server = ClosingServer::start().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        let client = |rotation| {
            clients
                .client_with("plugin", selected_tls(rotation))
                .unwrap()
        };

        server.send(client(0)).await;
        server.send(client(0)).await;
        assert_eq!(
            server.accepts(),
            1,
            "one rotation reuses its idle connection"
        );

        server.send(client(1)).await;
        assert_eq!(
            server.accepts(),
            2,
            "a new rotation never reuses a connection the previous one opened"
        );
        let first_closed = server
            .next_closed("the previous rotation's idle connection closes")
            .await;
        assert_eq!(first_closed, 0);

        server.send(client(1)).await;
        // Read before the rotation, dispatched after it: served by the latest
        // rotation's pool rather than rebuilding the retired one.
        server.send(client(0)).await;
        assert_eq!(
            server.accepts(),
            2,
            "the current rotation keeps its pool, and an earlier one is not rebuilt"
        );
    }

    /// Retirement finds the previous rotation's pool however many other
    /// callers' selected pools were cached before it.
    #[tokio::test]
    async fn a_new_rotation_closes_the_previous_pool_behind_many_others() {
        let mut server = ClosingServer::start().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        crowd_selected_pools(&clients, 500);

        server
            .send(clients.client_with("plugin", selected_tls(0)).unwrap())
            .await;
        server
            .send(clients.client_with("plugin", selected_tls(1)).unwrap())
            .await;
        let closed = server
            .next_closed("the previous rotation's idle connection closes")
            .await;
        assert_eq!(closed, 0);
    }

    /// Unbinding a caller closes its selected pools' idle connections,
    /// however many other callers' selected pools were cached before them.
    #[tokio::test]
    async fn unbinding_closes_idle_connections_of_selected_pools() {
        let mut server = ClosingServer::start().await;
        let clients = WorkloadClients::new(default_client_tls_config());
        clients.install_egress_gate(host_loopback_gate());
        crowd_selected_pools(&clients, 500);

        server
            .send(clients.client_with("plugin", selected_tls(0)).unwrap())
            .await;
        clients.invalidate("plugin");
        let closed = server
            .next_closed("the unbound caller's idle connection closes")
            .await;
        assert_eq!(closed, 0);
    }

    /// A renewed credential in the workload's own TLS replaces its pooled
    /// clients: the next request opens a new connection, and the idle one
    /// that presented the replaced certificate closes.
    #[tokio::test]
    async fn a_rotated_resolver_closes_the_workloads_idle_connections() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        struct Renewing {
            config: Arc<rustls::ClientConfig>,
            rotation: Arc<AtomicU64>,
        }
        impl ClientTlsConfigResolver for Renewing {
            fn config_for(&self, _: &str) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.config)
            }
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.config)
            }
            fn host_trusts_destination_overrides(&self) -> bool {
                true
            }
            fn rotation(&self, _: &str) -> u64 {
                self.rotation.load(Ordering::SeqCst)
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_server = Arc::clone(&accepts);
        let (closed_tx, mut closed) = tokio::sync::mpsc::unbounded_channel::<usize>();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let id = accepts_server.fetch_add(1, Ordering::SeqCst);
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if stream
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    let _ = closed_tx.send(id);
                });
            }
        });

        let rotation = Arc::new(AtomicU64::new(0));
        let clients = WorkloadClients::with_tls_config_resolver(
            Arc::new(Renewing {
                config: default_client_tls_config(),
                rotation: Arc::clone(&rotation),
            }),
            crate::host::quota::QuotaRegistry::new(Default::default(), None),
        );
        clients.install_egress_gate(host_loopback_gate());
        let send = || {
            let client = clients.client("workload");
            async move {
                let (response, _io) = client
                    .send_request(request(&format!("http://{addr}/")), test_options())
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let _ = http_body_util::BodyExt::collect(response.into_body())
                    .await
                    .unwrap();
            }
        };

        send().await;
        send().await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "the idle connection is reused"
        );

        rotation.fetch_add(1, Ordering::SeqCst);
        send().await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "a renewal never reuses a connection opened before it"
        );
        let first_closed = tokio::time::timeout(Duration::from_secs(5), closed.recv())
            .await
            .expect("the replaced client's idle connection closes");
        assert_eq!(first_closed, Some(0));

        send().await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "the renewed client keeps its pool"
        );
        server.abort();
    }
}
