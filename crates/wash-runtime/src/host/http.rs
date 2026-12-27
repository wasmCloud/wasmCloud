//! HTTP server plugin for handling incoming HTTP requests.
//!
//! This plugin implements the `wasi:http/incoming-handler` interface, allowing
//! WebAssembly components to handle HTTP requests. It provides a complete HTTP
//! server implementation with support for:
//!
//! - Virtual hosting based on Host headers
//! - TLS/HTTPS connections
//! - Component isolation per request
//! - Graceful shutdown capabilities
//!
//! # Architecture
//!
//! The HTTP server plugin works by:
//! 1. Binding to a TCP socket and listening for connections
//! 2. Routing requests to components based on the Host header
//! 3. Creating isolated component instances for each request
//! 4. Managing the request/response lifecycle through WASI-HTTP
//! ```

use std::sync::atomic::AtomicBool;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, OnceLock},
    time::Duration,
};

use crate::engine::abandon::{AbandonFlag, AbandonOnDrop, DispatchedCall};
use crate::host::allowed_hosts::AllowedHost;
use crate::host::egress_credential::{
    CarriesSecret, CredentialError, EgressCaller, EgressSecret, Refused, SecretUse, Substituted,
    audit_authority, carries_placeholder,
};
use crate::host::egress_sigv4::{SigV4Secret, scrub_signed_response, substitute_and_sign};
use crate::host::trigger_service::{BrokerMessage, MessagingJob};
use crate::observability::rate_limit::RateLimitedWarn;
use crate::{
    engine::ctx::SharedCtx,
    observability::{MeterKind, Meters},
};
use url::Url;

use crate::{engine::workload::ResolvedWorkload, observability::GuestMeter};
use anyhow::Context;
use http_body_util::BodyExt;
use hyper::client::conn::http2;
use hyper::header::{HeaderMap, HeaderName};
use hyper_util::{
    rt::{TokioExecutor, TokioTimer},
    server::conn::auto,
};
use opentelemetry::KeyValue;
use opentelemetry::context::FutureExt;
use opentelemetry_semantic_conventions::attribute::{
    ERROR_TYPE, FAAS_NAME, FAAS_TRIGGER, HTTP_REQUEST_METHOD, HTTP_RESPONSE_BODY_SIZE,
    HTTP_RESPONSE_STATUS_CODE, OTEL_STATUS_CODE, RPC_RESPONSE_STATUS_CODE, SERVER_ADDRESS,
    SERVER_PORT, URL_FULL, URL_PATH,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tracing::{Instrument, debug, error, info, instrument, warn};
use wasmtime::Store;
use wasmtime::component::InstancePre;
use wasmtime_wasi_http::{
    RequestOptions, WasiBody, WasiHttpView,
    io::TokioIo,
    p2::bindings::{ProxyPre, http::types::Scheme},
};

use tokio::sync::{RwLock, Semaphore, mpsc};

use crate::host::ingress_tls::IngressTls;
pub use crate::host::ingress_tls::{IngressPeer, TlsConfig};

/// Validates a hostname according to RFC 1123.
fn is_valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// A URL path prefix in the single form the routing table stores: no trailing
/// slash, and a leading slash supplied if the author omitted one. An absent,
/// empty or `"/"` value is the empty prefix, a catch-all matching every path.
///
/// A newtype rather than a bare `String` because registration and lookup have
/// to normalize identically: a route registered as `hello` that never matches
/// a request for `/hello` is silent, and a value that can only be built through
/// [`Self::new`] makes agreement a property of the type instead of a
/// convention two call sites have to keep.
///
/// The derived `Ord` is plain lexicographic. Most-specific-first is a property
/// of a *bucket*, not of a path, and lives on [`PathBucket`].
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NormalizedPathPrefix(String);

impl NormalizedPathPrefix {
    /// Normalize `path` into the stored form.
    pub fn new(path: impl AsRef<str>) -> Self {
        let path = path.as_ref().trim().trim_end_matches('/');
        if path.is_empty() {
            Self(String::new())
        } else if path.starts_with('/') {
            Self(path.to_string())
        } else {
            Self(format!("/{path}"))
        }
    }

    /// The prefix as it is stored, `""` for the catch-all.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the catch-all, matching every path.
    pub fn is_catch_all(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `path` falls under this prefix, matching on `/` segment
    /// boundaries so `/fn` covers `/fn` and `/fn/x` but not `/fnord`. The
    /// catch-all matches everything.
    pub fn matches(&self, path: &str) -> bool {
        if self.is_catch_all() {
            return true;
        }
        match path.strip_prefix(self.as_str()) {
            Some(rest) => rest.is_empty() || rest.starts_with('/'),
            None => false,
        }
    }
}

impl std::fmt::Display for NormalizedPathPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who may reach a route.
///
/// The two are a partition, not a hierarchy: a name reachable over the network
/// is not automatically reachable in-memory, and vice versa. That is the whole
/// point of [`RouteScope::Local`] — a workload opts a name into the same-host
/// short-circuit deliberately, and the host must also have local routing
/// enabled, so neither the workload author nor the operator can open that door
/// alone (the same two-key shape as `allowedHostLoopback` +
/// `--allow-host-loopback`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteScope {
    /// Declared by `host`/`host-aliases`: served for requests arriving on the
    /// host's HTTP listener. Never short-circuits a co-located caller's egress.
    Ingress,
    /// Declared by `localRoute`: served only to a co-located workload's
    /// outgoing request, in-memory, and only when the host runs with local
    /// routing enabled. Never reachable from the network, so a name that exists
    /// nowhere in DNS cannot be reached by anyone dialling the host's port with
    /// a forged `Host` header.
    Local,
}

/// One route a workload's HTTP handler serves: a hostname, optionally scoped to
/// a path prefix, reachable by one [`RouteScope`].
///
/// The inbound path ([`Router::route_incoming_request`]) and the same-host
/// egress short-circuit ([`Router::route_local_egress`]) resolve against one
/// table of these through one matcher, differing only in the scope they ask
/// for — so the two directions cannot drift apart in how they match, only in
/// what they are allowed to see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngressRoute {
    /// RFC 1123 hostname, stored lowercased and without any port.
    pub host: String,
    /// Path prefix scoping this route; the catch-all serves every path.
    pub path_prefix: NormalizedPathPrefix,
    /// Who may reach this route.
    pub scope: RouteScope,
}

impl IngressRoute {
    /// A network-reachable route serving every path on `host`.
    pub fn ingress(host: impl AsRef<str>) -> Self {
        Self::new(host, "", RouteScope::Ingress)
    }

    /// A same-host-only route serving `path_prefix` and below on `host`. An
    /// empty prefix serves every path.
    pub fn local(host: impl AsRef<str>, path_prefix: impl AsRef<str>) -> Self {
        Self::new(host, path_prefix, RouteScope::Local)
    }

    fn new(host: impl AsRef<str>, path_prefix: impl AsRef<str>, scope: RouteScope) -> Self {
        Self {
            // Hostnames are case-insensitive (RFC 1123) and the host serves one
            // HTTP port, so neither case nor port carries routing information.
            // Normalizing here means every lookup can normalize the same way and
            // the two sides are guaranteed to agree.
            //
            // `split_host_port` rather than `Url`, deliberately: the value this
            // has to agree with is a raw `Host` header, split by
            // `select_workload` on the per-request path, and a header is an
            // authority rather than a URL. Parsing the two sides with two
            // grammars is how a name registered one way stops matching a
            // request spelled the other. `localRoute` entries, which are
            // authored rather than received, go through `Url` in
            // `parse_local_route` before they reach here.
            host: split_host_port(host.as_ref()).0.to_ascii_lowercase(),
            path_prefix: NormalizedPathPrefix::new(path_prefix),
            scope,
        }
    }
}

/// Parse one comma-separated `localRoute` entry: either a bare hostname
/// (`functiona.internal`, serving every path on it) or a hostname with a path
/// prefix (`functiona.internal/hello`, serving that prefix and below).
///
/// Returns `None` for anything whose authority is not a valid RFC 1123
/// hostname, including a bare path — a `localRoute` always names a host,
/// because "every authority, this path" would let one workload intercept a
/// co-located caller's traffic to any destination.
///
/// Public so a host front-end can validate `localRoute` entries at
/// configuration time rather than discovering a typo when the router silently
/// drops it, such as when using with `wash dev`.
pub fn parse_local_route(entry: &str) -> Option<IngressRoute> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    // Anything that already parses on its own carries a scheme, and a scheme
    // has no meaning here: dispatch is in-memory, so there is nothing for
    // `http://` or `https://` to select. Splitting such an entry by hand reads
    // the scheme as the hostname (`http://svc/x` -> host `http`, path
    // `/svc/x`), a route that looks perfectly valid and matches nothing, so
    // refuse it rather than register the misparse. A ported entry
    // (`svc.internal:8080/x`) lands here too — the URL parser reads
    // `svc.internal` as the scheme — which is the right answer for the reason
    // below.
    if Url::parse(entry).is_ok() {
        return None;
    }
    // A bare path names no authority, and "any authority, this path" would let
    // one workload intercept a co-located caller's traffic to any destination.
    // Checked before the parse below rather than after it, because the URL
    // grammar is tolerant of extra leading slashes for a special scheme: it
    // reads `http:///hello` as the authority `hello`, which is the opposite of
    // what `/hello` says.
    if entry.starts_with('/') {
        return None;
    }
    // Parsed under a scheme the entry does not have, so the authority is read
    // by the same URL grammar a request URI is read by: IPv6 brackets,
    // percent-encoding, userinfo and an empty host are all the parser's
    // problem rather than this function's.
    let url = Url::parse(&format!("http://{entry}")).ok()?;
    // A port is not part of the contract. A local route is served in-memory,
    // where no port is listened on, and matching one against a request's port
    // would promise a distinction dispatch cannot honour.
    if url.port().is_some() {
        return None;
    }
    // Credentials, a query or a fragment carry no routing meaning, and
    // accepting them would quietly discard whatever the author meant by them.
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    // `Url` also accepts IP literals and IDN, which the route table does not:
    // it is keyed by the RFC 1123 names `host`/`host-aliases` register, and a
    // name it cannot hold is better refused loudly than stored unmatched.
    let host = url.host_str()?;
    is_valid_hostname(host).then(|| IngressRoute::local(host, url.path()))
}

/// Collect the routes a workload's HTTP handler serves:
///
/// - `host` plus any comma-separated `host-aliases` become
///   [`RouteScope::Ingress`] routes serving every path.
/// - Any comma-separated `localRoute` entries become [`RouteScope::Local`]
///   routes, each optionally scoped to a path prefix (`host` or `host/path`).
///
/// `host` and `host-aliases` entries that are not valid RFC 1123 hostnames are
/// skipped with a warning — a discarded alias should be visible, but it must
/// not take a serving workload down. An invalid `localRoute` entry is an error
/// instead: dropping it would quietly send co-located callers to the network
/// for a name its author meant to keep on the host.
///
/// Unlike [`DynamicRouter::on_workload_resolved`], which fails a component
/// workload that declares no valid host, this is lenient: it returns whatever
/// valid routes exist (possibly none). Service workloads call it from their
/// startup path, where a missing host must not abort the service. It simply
/// won't be reachable via a hostname router (matching how the host-agnostic
/// `DevRouter` ignores hostnames entirely).
pub(crate) fn http_ingress_routes(
    interfaces: &[crate::wit::WitInterface],
) -> anyhow::Result<Vec<IngressRoute>> {
    let Some(http_iface) = interfaces
        .iter()
        .find(|iface| iface.is_incoming_http_handler())
    else {
        return Ok(Vec::new());
    };

    let mut routes = Vec::new();
    if let Some(primary) = http_iface.config.get("host") {
        if is_valid_hostname(primary) {
            routes.push(IngressRoute::ingress(primary));
        } else {
            warn!(host = %primary, "ignoring `host`: not a valid RFC 1123 hostname");
        }
    }
    routes.extend(ingress_aliases(http_iface));
    routes.extend(local_routes(http_iface)?);
    Ok(routes)
}

/// The [`RouteScope::Ingress`] routes from a handler's `host-aliases` config,
/// warning about (and skipping) entries that are not valid hostnames.
fn ingress_aliases(http_iface: &crate::wit::WitInterface) -> Vec<IngressRoute> {
    let Some(aliases) = http_iface.config.get("host-aliases") else {
        return Vec::new();
    };
    aliases
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            if is_valid_hostname(entry) {
                Some(IngressRoute::ingress(entry))
            } else {
                // Silently dropping this is how a workload ends up unreachable
                // at a name its manifest plainly lists — say so.
                warn!(
                    alias = entry,
                    "ignoring `host-aliases` entry: not a valid RFC 1123 hostname \
                     (a path belongs in `localRoute`, not in an alias)"
                );
                None
            }
        })
        .collect()
}

/// The [`RouteScope::Local`] routes from a handler's `localRoute` config,
/// failing on the first entry that does not parse.
fn local_routes(http_iface: &crate::wit::WitInterface) -> anyhow::Result<Vec<IngressRoute>> {
    let Some(declared) = http_iface.config.get("localRoute") else {
        return Ok(Vec::new());
    };
    declared
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            parse_local_route(entry).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid `localRoute` entry {entry:?}: expected `host` or `host/path` with a \
                     valid RFC 1123 hostname, and no scheme or port"
                )
            })
        })
        .collect()
}

/// Why a request could not be routed to a workload.
#[derive(Debug)]
pub enum RouteError {
    /// Request had no `Host` header which is a genuinely malformed client
    /// request. Maps to 400.
    MissingHost,
    /// No workload is currently bound to the host.
    /// `DynamicRouter` passes the offending host header; `DevRouter` is
    /// host-agnostic and passes an empty string. Maps to 404.
    NoWorkloadForHost(String),
    /// The host is served, but no workload claims a path prefix covering this
    /// request's path. Distinct from [`Self::NoWorkloadForHost`] because the
    /// two have different causes — an unrouted hostname versus a hostname
    /// whose routes are all path-scoped more narrowly. Maps to 404.
    NoWorkloadForPath { host: String, path: String },
    /// Router is momentarily unable to read its routing table (lock
    /// contention under heavy load). Retrying should succeed. Maps to 503.
    Unavailable,
}

impl RouteError {
    /// HTTP status code for this routing failure.
    pub fn status(&self) -> u16 {
        match self {
            Self::MissingHost => 400,
            Self::NoWorkloadForHost(_) | Self::NoWorkloadForPath { .. } => 404,
            Self::Unavailable => 503,
        }
    }
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHost => write!(f, "request has no Host header or :authority"),
            // Empty host means the router is DevRouter and
            // simply has no workload registered so the host header is
            // irrelevant to the failure.
            Self::NoWorkloadForHost(host) if host.is_empty() => {
                write!(f, "no workload registered")
            }
            Self::NoWorkloadForHost(host) => write!(f, "no workload bound to host {host:?}"),
            Self::NoWorkloadForPath { host, path } => write!(
                f,
                "host {host:?} is served, but no workload's path prefix covers {path:?}"
            ),
            Self::Unavailable => write!(f, "router is temporarily unavailable"),
        }
    }
}

impl std::error::Error for RouteError {}

/// Trait defining the routing behavior for HTTP requests
/// Allows for custom routing logic based on workload IDs and requests
/// Use this trait to implement custom routing strategies with the default HTTP Extension
#[async_trait::async_trait]
pub trait Router: Send + Sync + 'static {
    /// Register a workload that has been resolved
    /// and is guaranteed to be available for handling requests
    async fn on_workload_resolved(
        &self,
        resolved_handle: &ResolvedWorkload,
        component_id: &str,
    ) -> anyhow::Result<()>;

    /// Unregister a workload that is being stopped
    async fn on_workload_unbind(&self, workload_id: &str) -> anyhow::Result<()>;

    /// Register a workload whose long-lived service handles HTTP ingress (the
    /// service exports `wasi:http/handler`). `routes` are the ingress routes the
    /// service serves (see [`http_ingress_routes`]); a hostname-keyed router
    /// registers the workload under each so requests resolve to it.
    /// Default: no-op.
    async fn on_service_http_resolved(
        &self,
        _workload_id: &str,
        _routes: &[IngressRoute],
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Determine if the outgoing request is allowed
    fn allow_outgoing_request(
        &self,
        workload_id: &str,
        request: &hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        allowed_hosts: &[AllowedHost],
    ) -> anyhow::Result<()>;

    /// Asked before a [`BrokeredRequest`] leaves, in place of
    /// [`Self::allow_outgoing_request`]. The broker has checked the request
    /// against its binding and canonicalized its destination, and asks before
    /// it writes the credential in, so the router never sees the credential.
    /// A request the broker sends again, with a fresh DPoP nonce, is asked
    /// about again under the same `call`. An error refuses it. Default: allow.
    fn allow_brokered_request(
        &self,
        _caller: EgressCaller<'_>,
        _call: BrokeredCall<'_>,
        _request: &hyper::Request<WasiBody>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// The secrets a workload instance may send by placeholder, optionally
    /// scoped to its attested component. Bind grants to `workload_id` through
    /// the trusted control plane. Namespace and application-name metadata
    /// are available for auditing through [`SecretUse`], not authorization.
    ///
    /// For owner-based policy, resolve the verified owner through the control
    /// plane at workload start and bind its grants to this instance ID.
    /// Remove the binding in [`Self::on_workload_unbind`] before the ID can
    /// be reused. A subsequent workload with the same ID needs a fresh grant.
    ///
    /// `component_id` is `None` when no single component can be attested:
    /// the store links several components, or no component is behind the
    /// request. Return only grants made to the whole workload then. Returning
    /// a component's grants for `None` hands them to every component in the
    /// workload, including ones it was never granted to.
    ///
    /// Asked only after [`Self::allow_outgoing_request`] accepted the request.
    /// The host does the substituting and refuses a placeholder sent anywhere
    /// its secret is not for. An error refuses the request. A request that had
    /// a placeholder substituted always egresses over the network, never to a
    /// co-located workload. Default: none.
    fn egress_secrets(
        &self,
        _workload_id: &str,
        _component_id: Option<&str>,
    ) -> anyhow::Result<Arc<[EgressSecret]>> {
        Ok(Arc::from([]))
    }

    /// The placeholder AWS access key IDs a caller's requests are re-signed
    /// for, asked alongside [`Self::egress_secrets`] with the same rules. The
    /// host substitutes the request's other placeholders first, then re-signs,
    /// so the signature covers what is sent. Bind and remove grants on the same
    /// workload lifecycle as [`Self::egress_secrets`], and never return a
    /// component's signers for a `component_id` of `None`.
    ///
    /// Give each workload its own [`LeasedAwsCredentials`](crate::host::egress_sigv4::LeasedAwsCredentials):
    /// one shared by several is revoked only with the identity that last
    /// renewed it. Default: none.
    fn egress_signers(
        &self,
        _workload_id: &str,
        _component_id: Option<&str>,
    ) -> anyhow::Result<Arc<[SigV4Secret]>> {
        Ok(Arc::from([]))
    }

    /// [`Self::egress_secrets`] for the whole caller, including the owner its
    /// control plane verified at start. Override this one to grant by owner;
    /// the host asks only this, and it defaults to asking by workload ID.
    /// The same rules apply: never return a component's grants when
    /// [`EgressCaller::component_id`] is `None`.
    fn egress_secrets_for(&self, caller: EgressCaller<'_>) -> anyhow::Result<Arc<[EgressSecret]>> {
        self.egress_secrets(caller.workload_id(), caller.component_id())
    }

    /// [`Self::egress_signers`] for the whole caller, as
    /// [`Self::egress_secrets_for`] is for secrets.
    fn egress_signers_for(&self, caller: EgressCaller<'_>) -> anyhow::Result<Arc<[SigV4Secret]>> {
        self.egress_signers(caller.workload_id(), caller.component_id())
    }

    /// Called once for each placeholder substituted into a request, and once
    /// for a request refused over a placeholder, before anything egresses.
    /// Default: no-op.
    fn on_secret_use(&self, _event: &SecretUse<'_>) {}

    /// Pick a workload ID based on the incoming request.
    ///
    /// The request's extensions carry the [`IngressPeer`] it arrived from.
    /// Headers are whatever the caller sent, so a router that routes on a
    /// header set by a gateway should honor it only from an authorized gateway.
    /// If [`TlsConfig::with_ca`] trusts a CA shared by other clients, check
    /// the gateway's identity in the verified certificate.
    ///
    /// On failure, the returned [`RouteError`] determines the HTTP status
    /// code surfaced to the client (see [`RouteError::status`]).
    fn route_incoming_request(
        &self,
        req: &hyper::Request<hyper::body::Incoming>,
    ) -> Result<String, RouteError>;

    /// Match an outgoing request's authority *and path* against the
    /// [`RouteScope::Local`] routes this ingress serves — the `localRoute`
    /// entries co-located workloads declared — returning the workload ID to
    /// dispatch to in-memory, or `None` to egress over the network as usual.
    ///
    /// Resolves through the same matcher as [`Self::route_incoming_request`],
    /// differing only in the scope it asks for: a name published to the network
    /// via `host`/`host-aliases` is not short-circuited, and a `localRoute` name
    /// is not reachable from the network.
    ///
    /// `can_serve` reports whether the ingress can dispatch to a workload right
    /// now. Only return a workload it accepted, so one unready replica does not
    /// send callers to the network while a ready one is registered.
    ///
    /// Only consulted when same-host local routing is enabled on the ingress
    /// (see [`IngressBuilder::local_routing`]). Default: never route locally.
    fn route_local_egress(
        &self,
        _uri: &hyper::Uri,
        _can_serve: &mut dyn FnMut(&str) -> bool,
    ) -> Option<String> {
        None
    }
}

/// Router that routes requests by 'Host' header, configured via WitInterface config
///
/// Requests read an ArcSwap snapshot without taking any of the writers' locks.
/// Persistent maps and replica sets share unchanged nodes between snapshots,
/// so an update copies paths through those structures instead of the entire
/// touched shard or replica set. Path buckets remain a small ordered vector.
pub struct DynamicRouter {
    /// Maps a hostname to the path-scoped buckets registered under it, split
    /// across shards by hostname, each with the lock its writers take.
    /// Updates copy persistent tree paths.
    hosts: Box<[RouteShard; ROUTE_SHARDS]>,
    /// Maps workload_id -> every route (primary + aliases, each with its path
    /// prefix) registered for it, so `on_workload_unbind` can remove all
    /// entries cleanly. Split across shards by workload id.
    ///
    /// Each workload has its own [`WorkloadRecord`]. A register or unregister
    /// holds that record across its whole update, so a workload's record and
    /// its routes change together, even when a restart's register and a
    /// stop's unregister of it overlap. A shard's lock is held only to look
    /// up or drop a record, never while waiting on a hostname's writer, so
    /// starts of unrelated workloads do not wait on each other. Requests
    /// never take either lock.
    workload_to_host: Box<[WorkloadShard; ROUTE_SHARDS]>,
}

/// The routes one workload registered, or `None` before its first register.
///
/// Shared, so a writer can hold it without holding its workload map shard.
/// An unregister drops it from the map only once its routes are gone, and a
/// writer that then finds its record no longer in the map retries with a new
/// one.
type WorkloadRecord = Arc<std::sync::Mutex<Option<Vec<IngressRoute>>>>;

/// A value on a cache line pair of its own.
///
/// The 128-byte alignment is there to avoid false sharing: two values that
/// share a cache line contend whenever either is written, even though no
/// thread touches the other's data. 128 rather than 64 because x86's
/// adjacent-line prefetcher pulls lines in pairs, and Apple's M-series cores
/// use 128-byte lines.
#[repr(align(128))]
#[derive(Default)]
struct CacheAligned<T>(T);

/// One shard of [`DynamicRouter`]'s workload map.
///
/// Every register and unregister writes its lock word and map, so it is
/// [`CacheAligned`] to keep neighbouring shards' writers off one line.
#[derive(Default)]
struct WorkloadShard(CacheAligned<std::sync::Mutex<HashMap<String, WorkloadRecord>>>);

/// One shard of [`DynamicRouter`]'s hostname table.
///
/// A hostname's buckets are held longest-prefix-first so a lookup is an
/// ordered scan that stops at the first match. One hostname carries few
/// prefixes in practice, so this stays cheaper than a trie.
///
/// Cloning a shard shares its root. Mutations copy tree paths and the edited
/// hostname's bucket vector; replica sets share their unchanged tree nodes.
type HostBuckets = imbl::HashMap<Arc<str>, Arc<Vec<PathBucket>>>;

/// One shard of [`DynamicRouter`]'s hostname table, and its writer lock.
///
/// Each field is [`CacheAligned`], so the two never share a cache line with
/// each other or with a neighbouring shard:
/// - `routes` is what every request for these hostnames loads, so a writer
///   storing a neighbouring shard must not invalidate its line.
/// - `writer` has its lock word written by every writer that takes or waits
///   on it, so a burst of writers to one hostname must not keep taking the
///   line its requests load.
#[derive(Default)]
struct RouteShard {
    routes: CacheAligned<arc_swap::ArcSwap<HostBuckets>>,
    /// Held by a writer across its load-copy-store of `routes`, so two writers
    /// to one shard never copy the same snapshot and lose an edit, and an
    /// edit of one shard never takes another shard's lock. Requests never
    /// take it.
    writer: CacheAligned<std::sync::Mutex<()>>,
}

/// Bound each snapshot publication to one hostname shard.
///
/// An edit copies one persistent-tree path whatever the shard count, so the
/// shards no longer bound how much a write copies. They keep a writer's store
/// off the `ArcSwap` and cache lines that requests for other hostnames load,
/// and keep each shard's tree a level or two shallower. 256 keeps an empty
/// router small: 64 KiB of 256-byte shards (a 128-byte slot each for the
/// table and its writer lock), plus one ~48-byte `Arc` per shard for its
/// empty map (an empty `imbl::HashMap` allocates no root node). The workload
/// map uses the same count of 128-byte slots and adds 32 KiB (an empty
/// `HashMap` allocates nothing).
const ROUTE_SHARDS: usize = 256;

impl Default for DynamicRouter {
    fn default() -> Self {
        Self {
            hosts: Box::new(std::array::from_fn(|_| RouteShard::default())),
            workload_to_host: Box::new(std::array::from_fn(|_| WorkloadShard::default())),
        }
    }
}

/// Every workload replica serving one `(hostname, path_prefix, scope)` triple.
/// A persistent ordered set keeps membership deterministic; a request picks one
/// replica at random (see [`DynamicRouter::select_workload`]).
///
/// `scope` is part of the key, not a property of the bucket: the same
/// `host/path` may be declared both network-reachable and same-host-reachable,
/// by the same workload or by different ones, and those are different routes.
#[derive(Clone)]
struct PathBucket {
    prefix: NormalizedPathPrefix,
    scope: RouteScope,
    /// NOTE: we use imbl here on purpose; rpds's ordered set will heap-allocate
    /// an iterator stack in every request's replica selection, which would
    /// hurt performance.
    workloads: imbl::OrdSet<String>,
}

/// Most-specific-first: a longer prefix sorts before a shorter one, and the
/// catch-all sorts last, which is what makes it a fallback rather than a shadow
/// over every scoped route registered under the same hostname.
/// [`DynamicRouter::select_workload`] relies on that order, so it lives here
/// rather than in a `sort_by` closure a later edit would have to keep in step.
///
/// `workloads` is deliberately outside the ordering: it is mutated in place as
/// replicas come and go, and an order that shifted underneath a container would
/// be a bug in any container holding one. That is also why the buckets stay in
/// a sorted `Vec` rather than the `BTreeSet` this `Ord` would otherwise allow —
/// a `BTreeSet` hands out no `&mut` to its elements, so every register and
/// unbind would have to remove the bucket and reinsert it just to add or drop
/// one replica.
impl Ord for PathBucket {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .prefix
            .as_str()
            .len()
            .cmp(&self.prefix.as_str().len())
            .then_with(|| self.prefix.cmp(&other.prefix))
            .then_with(|| self.scope.cmp(&other.scope))
    }
}

impl PartialOrd for PathBucket {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Two buckets are the same bucket when they key the same route, whatever
/// replicas each currently holds — the same identity `Ord` compares on.
impl PartialEq for PathBucket {
    fn eq(&self, other: &Self) -> bool {
        self.prefix == other.prefix && self.scope == other.scope
    }
}

impl Eq for PathBucket {}

/// Take one of the writers' locks whether or not a writer panicked holding it:
/// snapshots already published remain valid. An interrupted multi-shard update
/// can be partial; poisoning alone must not make unrelated routes unavailable.
fn lock_routes<G>(result: std::sync::LockResult<G>) -> G {
    result.unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The shard `key` lives in: a hostname's in [`DynamicRouter`]'s `hosts`, a
/// workload id's in its `workload_to_host`. FNV-1a rather
/// than the maps' SipHash: it runs on every request, the shard index needs
/// spread rather than DoS resistance (a probe cannot change which shard a
/// registered name lives in), and it folds ASCII case so a request's
/// mixed-case Host needs no lowercased copy to pick its shard. For workload
/// ids the folding only puts ids that differ in case in one shard.
fn shard_index(key: &str) -> usize {
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte.to_ascii_lowercase())).wrapping_mul(0x0100_0000_01b3)
    });
    // `usize` is at least 32 bits wide, plenty to pick one of 256 shards.
    (hash % ROUTE_SHARDS as u64) as usize
}

/// Slot `index` of one of [`DynamicRouter`]'s per-shard arrays. A
/// [`shard_index`] is always in range, so the first slot is only a fallback
/// that keeps the lookup free of a panicking index.
fn shard_slot<T>(slots: &[T; ROUTE_SHARDS], index: usize) -> &T {
    let [first, ..] = slots;
    slots.get(index).unwrap_or(first)
}

/// A writer holds the lock a test tried to take without waiting.
#[cfg(test)]
#[derive(Debug, PartialEq)]
struct WouldBlock;

impl DynamicRouter {
    fn shard(&self, index: usize) -> &arc_swap::ArcSwap<HostBuckets> {
        &shard_slot(&self.hosts, index).routes.0
    }

    /// The writer lock for `hosts` shard `index`.
    fn route_writer(&self, index: usize) -> &std::sync::Mutex<()> {
        &shard_slot(&self.hosts, index).writer.0
    }

    /// The workload map shard that records `workload_id`.
    fn workload_shard(
        &self,
        workload_id: &str,
    ) -> &std::sync::Mutex<HashMap<String, WorkloadRecord>> {
        &shard_slot(&self.workload_to_host, shard_index(workload_id))
            .0
            .0
    }

    /// The record the workload map holds for `workload_id`, if any.
    fn current_record(&self, workload_id: &str) -> Option<WorkloadRecord> {
        lock_routes(self.workload_shard(workload_id).lock())
            .get(workload_id)
            .cloned()
    }

    /// Whether `record` is still the one the workload map holds for
    /// `workload_id`. The caller holds `record`; the shard is taken only for
    /// the lookup, so a record lock is never taken under a shard lock.
    fn is_current(&self, workload_id: &str, record: &WorkloadRecord) -> bool {
        self.current_record(workload_id)
            .is_some_and(|current| Arc::ptr_eq(&current, record))
    }

    /// Apply `edit` to every route in `routes`, copying each touched shard
    /// once and publishing it with one store. Each shard is copied and stored
    /// under its own writer lock, so no other writer can store that shard
    /// between this load and store, while writers to other shards carry on.
    /// Only one shard's writer lock is held at a time, and nothing waits while
    /// holding one, so writers cannot deadlock on these locks. `edit` runs
    /// under that lock and must not take a workload map shard.
    fn edit_shards(
        &self,
        routes: &[IngressRoute],
        mut edit: impl FnMut(&mut HostBuckets, &IngressRoute),
    ) {
        let mut by_shard: Vec<(usize, &IngressRoute)> =
            routes.iter().map(|r| (shard_index(&r.host), r)).collect();
        by_shard.sort_by_key(|(index, _)| *index);
        for group in by_shard.chunk_by(|(a, _), (b, _)| a == b) {
            let Some((index, _)) = group.first() else {
                continue;
            };
            let shard = self.shard(*index);
            let writer = lock_routes(self.route_writer(*index).lock());
            let mut table = HostBuckets::clone(&shard.load());
            for (_, route) in group {
                edit(&mut table, route);
            }
            let replaced = shard.swap(Arc::new(table));
            // Free the replaced snapshot, if this was its last reference, once
            // the next writer to this shard no longer waits on it.
            drop(writer);
            drop(replaced);
        }
    }

    /// Register `workload_id` under every route in `routes`, updating both the
    /// forward (host -> path buckets -> replicas) and reverse (workload ->
    /// routes) maps so [`Router::on_workload_unbind`] can later remove every
    /// entry cleanly. Idempotent: re-registering the same workload (e.g. a
    /// service restart) with the same routes leaves the tables unchanged. A
    /// re-register with other routes first drops the workload from every
    /// route it no longer lists, so none outlives its record.
    ///
    /// Holds `workload_id`'s [`WorkloadRecord`] for the whole update, so its
    /// record and its routes change together (see `workload_to_host`).
    fn register_routes(&self, workload_id: &str, routes: &[IngressRoute]) {
        self.with_record(workload_id, true, |recorded| {
            if let Some(previous) = recorded.replace(routes.to_vec()) {
                let stale: Vec<IngressRoute> = previous
                    .into_iter()
                    .filter(|route| !routes.contains(route))
                    .collect();
                self.remove_from_routes(workload_id, &stale);
            }
            self.add_to_routes(workload_id, routes);
        });
    }

    /// Run `update` on `workload_id`'s record while holding it, creating the
    /// record first when `create` is set. `None`, without running `update`,
    /// when there is no record and `create` is unset.
    ///
    /// Lock order: a record first; while holding it, either its workload map
    /// shard (briefly) or one hostname shard's writer at a time, never both.
    /// A workload map shard is never held while waiting on anything else, so
    /// a writer stuck behind a busy hostname holds up only writers of its own
    /// workload.
    fn with_record<R>(
        &self,
        workload_id: &str,
        create: bool,
        update: impl FnOnce(&mut Option<Vec<IngressRoute>>) -> R,
    ) -> Option<R> {
        loop {
            let record = if create {
                Arc::clone(
                    lock_routes(self.workload_shard(workload_id).lock())
                        .entry(workload_id.to_string())
                        .or_default(),
                )
            } else {
                self.current_record(workload_id)?
            };
            let mut recorded = lock_routes(record.lock());
            // An unregister may have dropped this record while we waited for
            // it; then look up (or create) the one that replaced it.
            if self.is_current(workload_id, &record) {
                return Some(update(&mut recorded));
            }
        }
    }

    /// Add `workload_id` to the replica set of every route in `routes`.
    fn add_to_routes(&self, workload_id: &str, routes: &[IngressRoute]) {
        self.edit_shards(routes, |table, route| {
            let buckets = Arc::make_mut(table.entry(Arc::from(route.host.as_str())).or_default());
            match buckets
                .iter_mut()
                .find(|b| b.prefix == route.path_prefix && b.scope == route.scope)
            {
                Some(bucket) => {
                    bucket.workloads.insert(workload_id.to_string());
                }
                None => {
                    buckets.push(PathBucket {
                        prefix: route.path_prefix.clone(),
                        scope: route.scope,
                        workloads: imbl::OrdSet::unit(workload_id.to_string()),
                    });
                    // Most specific first — see `PathBucket`'s `Ord`.
                    buckets.sort();
                }
            }
        });
    }

    /// Remove every route `workload_id` registered, dropping emptied buckets
    /// and hostnames. A no-op for a workload that registered none. Holds
    /// `workload_id`'s [`WorkloadRecord`] for the whole update, as
    /// [`Self::register_routes`] does, and drops it from the workload map
    /// only once its routes are gone.
    fn unregister_routes(&self, workload_id: &str) {
        self.with_record(workload_id, false, |recorded| {
            if let Some(routes) = recorded.take() {
                self.remove_from_routes(workload_id, &routes);
            }
            // Still this record: replacing it takes the record lock we hold.
            lock_routes(self.workload_shard(workload_id).lock()).remove(workload_id);
        });
    }

    /// Remove `workload_id` from the replica set of every route in `routes`,
    /// dropping emptied buckets and hostnames.
    fn remove_from_routes(&self, workload_id: &str, routes: &[IngressRoute]) {
        self.edit_shards(routes, |table, route| {
            let Some(buckets) = table.get_mut(route.host.as_str()) else {
                return;
            };
            let buckets = Arc::make_mut(buckets);
            if let Some(bucket) = buckets
                .iter_mut()
                .find(|b| b.prefix == route.path_prefix && b.scope == route.scope)
            {
                bucket.workloads.remove(workload_id);
            }
            // Drop emptied buckets, and the hostname itself once its last
            // route is gone, so an unbound workload leaves nothing behind for
            // `select_workload` to walk past.
            buckets.retain(|b| !b.workloads.is_empty());
            if buckets.is_empty() {
                table.remove(route.host.as_str());
            }
        });
    }

    /// The buckets registered under `host`, as a snapshot that outlives later
    /// writes.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn host_buckets(&self, host: &str) -> Option<Arc<Vec<PathBucket>>> {
        self.shard(shard_index(host)).load().get(host).cloned()
    }

    /// Whether no hostname and no workload is registered. Panics on a
    /// poisoned lock, so a writer that panicked fails the test that asks.
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.hosts
            .iter()
            .all(|shard| shard.routes.0.load().is_empty())
            && self
                .workload_to_host
                .iter()
                .all(|shard| shard.0.0.lock().unwrap().is_empty())
    }

    /// How many workloads the workload map records. Panics on a poisoned
    /// lock, as [`Self::is_empty`] does.
    #[cfg(test)]
    fn recorded_workloads(&self) -> usize {
        self.workload_to_host
            .iter()
            .map(|shard| shard.0.0.lock().unwrap().len())
            .sum()
    }

    /// The routes the workload map records for `workload_id`.
    #[cfg(test)]
    fn recorded_routes(&self, workload_id: &str) -> Option<Vec<IngressRoute>> {
        self.with_record(workload_id, false, |recorded| recorded.clone())
            .flatten()
    }

    /// [`Self::recorded_routes`] without waiting: [`WouldBlock`] while a
    /// writer holds `workload_id`'s record.
    #[cfg(test)]
    fn try_recorded_routes(
        &self,
        workload_id: &str,
    ) -> Result<Option<Vec<IngressRoute>>, WouldBlock> {
        let Some(record) = self.current_record(workload_id) else {
            return Ok(None);
        };
        match record.try_lock() {
            Ok(recorded) => Ok(recorded.clone()),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner().clone()),
            Err(std::sync::TryLockError::WouldBlock) => Err(WouldBlock),
        }
    }

    /// The writer lock of `host`'s shard alone, as an edit of that shard
    /// holds it.
    #[cfg(test)]
    fn hold_route_writer(&self, host: &str) -> std::sync::MutexGuard<'_, ()> {
        lock_routes(self.route_writer(shard_index(host)).lock())
    }

    /// Resolve `(host, path)` to one workload reachable at `scope`, spreading
    /// load at random across every replica bound to the matching route.
    ///
    /// `scope` is what separates the two directions: an inbound request asks for
    /// [`RouteScope::Ingress`] and can never land on a `localRoute`, while a
    /// co-located caller's egress asks for [`RouteScope::Local`] and can never
    /// short-circuit to a name that was only published to the network. Both go
    /// through this one function, so the matching rules cannot drift apart.
    ///
    /// A per-thread PRNG ([`fastrand`]) avoids the cross-core cache-line
    /// contention a shared atomic cursor would incur under concurrent load, and
    /// spreads load just as evenly in aggregate. Split out from
    /// [`Router::route_incoming_request`] so the selection logic is
    /// unit-testable without constructing a [`hyper::body::Incoming`].
    fn select_workload(
        &self,
        host: &str,
        path: &str,
        scope: RouteScope,
    ) -> Result<String, RouteError> {
        self.select_serving_workload(host, path, scope, &mut |_| true)
    }

    /// [`Self::select_workload`], skipping replicas `can_serve` rejects. The walk
    /// starts at a random replica and wraps, so load still spreads across the
    /// ready ones; the replica after an unready one takes its share.
    fn select_serving_workload(
        &self,
        host: &str,
        path: &str,
        scope: RouteScope,
        can_serve: &mut dyn FnMut(&str) -> bool,
    ) -> Result<String, RouteError> {
        // A Host header may carry the port the client connected on
        // (`example.com:8080`), and whether it does is up to the client: a
        // browser omits it for the scheme's default port, an OCI client
        // pushing to `127.0.0.1:5000` does not. The host serves one HTTP port,
        // so the port carries no routing information; match on the name alone
        // rather than making callers register every port they might be reached
        // on. Hostnames are also case-insensitive per RFC 1123. Registration
        // normalizes both the same way (see [`IngressRoute::new`]).
        //
        // Lowercase only when needed: nearly every client sends a lowercase
        // Host, and the copy would be the lookup's only allocation.
        let host = split_host_port(host).0;
        let host: std::borrow::Cow<'_, str> = if host.bytes().any(|b| b.is_ascii_uppercase()) {
            host.to_ascii_lowercase().into()
        } else {
            host.into()
        };
        // Keep the ArcSwap guard while matching to avoid an explicit Arc clone
        // for the common lookup path.
        let table = self.shard(shard_index(&host)).load();
        let Some(buckets) = table.get(&*host) else {
            return Err(RouteError::NoWorkloadForHost(host.into_owned()));
        };
        // Only buckets this caller may see. A hostname serving `localRoute`
        // entries is invisible to the network, and vice versa, so "visible"
        // has to be decided before "does the hostname exist" is answered.
        let mut visible = buckets
            .iter()
            .filter(|b| b.scope == scope && !b.workloads.is_empty())
            .peekable();
        if visible.peek().is_none() {
            return Err(RouteError::NoWorkloadForHost(host.into_owned()));
        }
        // Buckets are sorted longest-prefix-first, so the first match is the
        // most specific one.
        let Some(bucket) = visible.find(|b| b.prefix.matches(path)) else {
            // The hostname is served at this scope, but only under prefixes that
            // do not cover this path — a routing-config mistake worth naming
            // separately from an entirely unserved hostname.
            return Err(RouteError::NoWorkloadForPath {
                host: host.into_owned(),
                path: path.to_string(),
            });
        };
        let start = fastrand::usize(..bucket.workloads.len());
        bucket
            .workloads
            .iter()
            .skip(start)
            .chain(bucket.workloads.iter().take(start))
            .find(|id| can_serve(id))
            .cloned()
            .ok_or_else(|| RouteError::NoWorkloadForHost(host.into_owned()))
    }
}

/// Implementation of Router that maps Host headers to workload IDs
/// based on the 'host' config in the wasi:http/incoming-handler interface
#[async_trait::async_trait]
impl Router for DynamicRouter {
    async fn on_workload_resolved(
        &self,
        resolved_handle: &ResolvedWorkload,
        _component_id: &str,
    ) -> anyhow::Result<()> {
        let Some(http_iface) = resolved_handle
            .host_interfaces()
            .iter()
            .find(|iface| iface.is_incoming_http_handler())
        else {
            anyhow::bail!(
                "workload did not request wasi:http/incoming-handler or wasi:http/handler interface"
            );
        };

        let primary_host = http_iface
            .config
            .get("host")
            .map(str::to_string)
            .context("no host header found")?;

        anyhow::ensure!(
            is_valid_hostname(&primary_host),
            "primary host {primary_host:?} is not a valid RFC 1123 hostname"
        );

        // Primary hostname plus any DNS aliases injected by the operator.
        // Aliases are a comma-separated list of Service DNS names (e.g.
        // "my-svc,my-svc.default,my-svc.default.svc,my-svc.default.svc.cluster.local")
        // that allow cluster-internal callers to reach this workload via Service DNS.
        let mut routes = vec![IngressRoute::ingress(&primary_host)];
        routes.extend(ingress_aliases(http_iface));
        // Same-host routes are a separate, opt-in declaration: `localRoute`
        // entries are reachable only in-memory from a co-located workload, and
        // only when the host runs with local routing enabled.
        routes.extend(local_routes(http_iface)?);

        self.register_routes(resolved_handle.id(), &routes);

        Ok(())
    }

    async fn on_service_http_resolved(
        &self,
        workload_id: &str,
        routes: &[IngressRoute],
    ) -> anyhow::Result<()> {
        // A service-only workload (a p3 trigger service serving HTTP) reaches
        // routing here rather than through `on_workload_resolved`. Register its
        // routes exactly like a component workload so requests resolve to it.
        if routes.is_empty() {
            // debug, not warn: a service restart re-resolves, so a misconfigured one would spam.
            debug!(
                workload_id,
                "service has no valid ingress hostnames; not routable by the hostname router"
            );
            return Ok(());
        }
        self.register_routes(workload_id, routes);
        Ok(())
    }

    async fn on_workload_unbind(&self, workload_id: &str) -> anyhow::Result<()> {
        self.unregister_routes(workload_id);
        Ok(())
    }

    fn allow_outgoing_request(
        &self,
        _workload_id: &str,
        request: &hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        allowed_hosts: &[AllowedHost],
    ) -> anyhow::Result<()> {
        check_allowed_hosts(request, allowed_hosts)
    }

    /// Pick a workload ID based on the incoming request's `Host` and path,
    /// spreading load at random across every replica bound to the matching
    /// route.
    fn route_incoming_request(
        &self,
        req: &hyper::Request<hyper::body::Incoming>,
    ) -> Result<String, RouteError> {
        let workload_host = req
            .headers()
            .get(hyper::header::HOST)
            .and_then(|h| h.to_str().ok())
            .or_else(|| req.uri().authority().map(|a| a.as_str()))
            .ok_or(RouteError::MissingHost)?;
        // `select_workload` takes no lock and never awaits, so it runs inline
        // on the async worker — no `block_in_place` needed (and routing works
        // on any runtime flavor).
        self.select_workload(workload_host, req.uri().path(), RouteScope::Ingress)
    }

    /// Match an outgoing request against the `localRoute` entries co-located
    /// workloads declared, picking a replica at random exactly like
    /// [`Self::route_incoming_request`] so locally routed calls spread across
    /// co-located replicas too.
    ///
    /// Asks for [`RouteScope::Local`], so a hostname a workload only published
    /// to the network is *not* short-circuited: a workload opts into being
    /// reachable in-memory by declaring `localRoute`, and nothing else.
    fn route_local_egress(
        &self,
        uri: &hyper::Uri,
        can_serve: &mut dyn FnMut(&str) -> bool,
    ) -> Option<String> {
        // Only HTTP(S) is served in-memory. `wasi:http` lets a guest name any
        // scheme it likes, and a request for one the incoming path does not
        // speak (`ws://`, an invented one) has to reach the network, where
        // whatever does speak it lives — answering it here with an HTTP handler
        // would be a protocol swap the caller never asked for. An absent scheme
        // is the outgoing default of `http`.
        if !matches!(uri.scheme_str(), None | Some("http") | Some("https")) {
            return None;
        }
        // A local route names no port (see `parse_local_route`), so a request
        // asking for one other than the scheme's default is asking for
        // something in-memory dispatch cannot promise — a sidecar on :9187, say.
        // Let it egress rather than answering for a port nobody declared.
        if let Some(port) = uri.port_u16()
            && port != default_port_for_scheme(uri.scheme_str())
        {
            return None;
        }
        self.select_serving_workload(uri.host()?, uri.path(), RouteScope::Local, can_serve)
            .ok()
    }
}

/// A request's I/O outcome once its response head has been returned: the
/// request body upload, or the connection carrying the response body. wasmtime
/// keeps it alive while the response body is read and reports its error to the
/// guest.
pub type RequestIoFuture =
    Box<dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send>;

/// The outcome of an outgoing send: the response and its [`RequestIoFuture`].
pub type SendResult =
    Result<(hyper::Response<WasiBody>, RequestIoFuture), wasmtime_wasi_http::Error>;

/// Set by the broker on a request it has already authorized and written its
/// credential into. Only this crate can make one, so neither a guest nor an
/// embedder's handler can mark a request of its own.
#[derive(Clone, Copy, Debug)]
pub struct BrokeredRequest(());

impl BrokeredRequest {
    #[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
    pub(crate) fn new() -> Self {
        Self(())
    }
}

/// Which broker binding a brokered request came through, as the router is
/// asked about it.
#[derive(Clone, Copy, Debug)]
pub struct BrokeredCall<'a> {
    label: &'a str,
    audit_id: &'a str,
}

impl<'a> BrokeredCall<'a> {
    pub fn new(label: &'a str, audit_id: &'a str) -> Self {
        Self { label, audit_id }
    }

    /// The broker import's label, which names the one binding it uses.
    pub fn label(&self) -> &'a str {
        self.label
    }

    /// The broker's ID for the operation: the same one its `BrokerUse` outcome
    /// carries.
    pub fn audit_id(&self) -> &'a str {
        self.audit_id
    }
}

/// Future returned by [`OutgoingHandler::send_request`].
pub type SendFuture = Box<dyn std::future::Future<Output = SendResult> + Send>;

/// Trait for custom outgoing HTTP egress. gRPC requests are handled by the
/// runtime before this trait is called.
///
/// # `workload_id` is a trust boundary
///
/// The `workload_id` passed to `send_request` must be the host-assigned
/// identifier of the workload instance making the request — never empty, never
/// derived from guest-controllable data, and never shared between workloads.
/// Implementations (the default one included) key per-workload state on it:
/// connection pools and connection quotas. Callers sharing a `workload_id`
/// inherit each other's keep-alive connections.
pub trait OutgoingHandler: Send + Sync + 'static {
    /// Send an outgoing HTTP request for the given `workload_id`, from a
    /// `wasi:http` 0.2 or 0.3 guest.
    ///
    /// `fut` is a future provided by the WASI runtime to communicate
    /// request-side processing errors back to the guest (for example, a
    /// connection reset that occurs while the request body is being uploaded,
    /// before or while the response arrives). Most implementations can ignore
    /// it (`_fut`). It is provided so that custom transports with out-of-band
    /// error channels can still deliver upload errors to the component after
    /// the response has been returned.
    ///
    /// A request carrying
    /// [`CarriesSecret`](crate::host::egress_credential::CarriesSecret)
    /// reaches this only if [`Self::accepts_secrets`] says so.
    fn send_request(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
    ) -> SendFuture;

    /// TLS configuration used for host-mediated egress that bypasses
    /// `send_request` (currently the gRPC fast path).
    /// `None` (the default) means the process-wide default trust roots.
    ///
    /// Host-wide, so it carries no per-workload client identity. Only
    /// handlers that return `None` from [`Self::grpc_transport`] reach it;
    /// one that pools per workload answers gRPC from that workload's own
    /// client and keeps its identity.
    fn client_tls_config(&self) -> Option<Arc<rustls::ClientConfig>> {
        None
    }

    /// Install `caller`'s per-destination TLS policy, or remove it with
    /// `None`: which trust verifies each destination the caller reaches and
    /// which identity it presents there.
    ///
    /// A handler accepting one must apply it to every request from `caller`,
    /// gRPC included. The default refuses, so a caller whose declared TLS this
    /// handler cannot apply fails to start instead of sending without it.
    ///
    /// # Errors
    ///
    /// This handler cannot apply per-caller TLS.
    fn set_caller_tls(
        &self,
        caller: &str,
        policy: Option<Arc<dyn crate::host::http_client::CallerTlsPolicy>>,
    ) -> anyhow::Result<()> {
        match policy {
            None => Ok(()),
            Some(_) => anyhow::bail!(
                "this host's outgoing HTTP handler cannot apply per-caller TLS, which '{caller}' \
                 declares"
            ),
        }
    }

    /// The TLS decision for `caller`'s request to `uri`, made once, before the
    /// host chooses between a co-located workload and the network: a request
    /// whose TLS is selected or refused is never short-circuited, which would
    /// bypass that decision. [`Self::send_request_with`] carries it to the
    /// send. The default has nothing to decide.
    fn destination_tls(
        &self,
        _caller: &str,
        _uri: &http::Uri,
    ) -> crate::host::http_client::TlsSelection {
        crate::host::http_client::TlsSelection::Default
    }

    /// [`Self::send_request`] under the decision [`Self::destination_tls`]
    /// made for this request. A handler that makes decisions sends by the one
    /// it is given rather than deciding again. The default forwards `Default`
    /// to [`Self::send_request`] and refuses any non-`Default` selection so a
    /// partial override cannot silently bypass caller TLS policy.
    fn send_request_with(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        tls: crate::host::http_client::TlsSelection,
    ) -> SendFuture {
        match tls {
            crate::host::http_client::TlsSelection::Default => {
                self.send_request(workload_id, request, options, fut)
            }
            _ => deny_request(request),
        }
    }

    /// Whether this handler never presents a client certificate for any
    /// caller. A component plugin that declared no `tls` may run on a handler
    /// that cannot take its caller policy only when this holds: otherwise the
    /// plugin could authenticate with a credential it was never granted.
    fn never_presents_client_identity(&self) -> bool {
        false
    }

    /// [`Self::grpc_transport_carrying_secret`] under a caller TLS `tls`
    /// decision. The default falls back to [`Self::grpc_transport_carrying_secret`]
    /// for `Default` and returns `Ok(None)` otherwise so custom handlers fail
    /// closed rather than silently falling back to a non-secret transport.
    fn grpc_transport_carrying_secret_with(
        &self,
        workload_id: &str,
        _uri: &http::Uri,
        tls: crate::host::http_client::TlsSelection,
    ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error> {
        match tls {
            crate::host::http_client::TlsSelection::Default => {
                Ok(self.grpc_transport_carrying_secret(workload_id))
            }
            _ => Ok(None),
        }
    }

    /// [`Self::grpc_transport`] for a request to `uri`, so a handler applying
    /// per-caller TLS can select it per destination. The default ignores `uri`.
    ///
    /// # Errors
    ///
    /// The caller's TLS refuses the destination.
    fn grpc_transport_for(
        &self,
        workload_id: &str,
        _uri: &http::Uri,
    ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error> {
        Ok(self.grpc_transport(workload_id))
    }

    /// The gRPC transport under the TLS decision already made for this request.
    /// The default forwards `Default` to [`Self::grpc_transport_for`] and
    /// refuses any non-`Default` selection so a partial override cannot
    /// silently fall back to an unpolicied connection.
    fn grpc_transport_with(
        &self,
        workload_id: &str,
        uri: &http::Uri,
        tls: crate::host::http_client::TlsSelection,
    ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error> {
        match tls {
            crate::host::http_client::TlsSelection::Default => {
                self.grpc_transport_for(workload_id, uri)
            }
            _ => Err(wasmtime_wasi_http::Error::HttpRequestDenied),
        }
    }

    /// Pooled HTTP/2 transport for `workload_id`'s gRPC egress.
    ///
    /// gRPC requests never reach `send_request` — the
    /// runtime routes them itself, because the protocol requires HTTP/2 — but
    /// a handler that pools can serve them here instead, so they reuse
    /// connections and draw on the same quota as the workload's
    /// ordinary egress. `None` (the default) leaves the runtime to open one
    /// HTTP/2 connection per request.
    fn grpc_transport(&self, _workload_id: &str) -> Option<crate::host::http_client::PooledClient> {
        None
    }

    /// [`Self::grpc_transport`] for a request carrying a secret, which must
    /// use TLS that [`Self::accepts_secrets`] allows and the workload's
    /// connection quota.
    /// When ordinary gRPC uses a pool, returning `None` refuses secret-bearing
    /// RPCs. Handlers using the direct transport for both use [`Self::client_tls_config`].
    fn grpc_transport_carrying_secret(
        &self,
        _workload_id: &str,
    ) -> Option<crate::host::http_client::PooledClient> {
        None
    }

    /// Whether this handler may be given requests carrying a secret. Default:
    /// `false`, and the host then refuses any request that would carry one.
    ///
    /// Return `true` only if every such request (marked
    /// [`CarriesSecret`](crate::host::egress_credential::CarriesSecret)) is
    /// sent over TLS verified against the host's own trust roots, or, to a
    /// destination the workload's identity grant names for mTLS, over the TLS
    /// that grant configures; never over trust roots or a client identity the
    /// workload chose; never follows a redirect, which would carry the secret
    /// to wherever the upstream points; and never logs a header value or the
    /// request URL.
    ///
    /// An identity grant comes from the host's control plane, never the guest.
    /// When it names the server's SPIFFE ID, the server is checked against that
    /// ID and its trust bundle, not by host name.
    fn accepts_secrets(&self) -> bool {
        false
    }

    /// Whether `workload_id`'s request to `uri` must go out over the network
    /// even when a co-located workload could serve it, because this handler
    /// would connect to it with TLS specific to that destination (an mTLS
    /// identity a local dispatch cannot present). Default: `false`.
    fn network_only(&self, _workload_id: &str, _uri: &hyper::Uri) -> bool {
        false
    }

    /// Called when a workload binds, before it serves anything, with the
    /// guest calls it may run at once (`pool_size` × `max_concurrency` for a
    /// component keeping instances warm, one otherwise).
    ///
    /// A workload's concurrent outbound requests scale with that, so an
    /// implementation that pools can size itself for the burst instead of
    /// guessing. The default is a no-op.
    fn on_workload_bind(&self, _workload_id: &str, _call_concurrency: usize) {}

    /// Called when a workload is stopped (unbound from the host).
    ///
    /// Implementations holding per-workload state — connection pools, TLS
    /// session stores, quota slots — should release it now
    /// rather than letting it linger until idle expiry: a stopped workload's
    /// pooled connections would otherwise stay open (pinning host-wide
    /// connection permits) for up to the pool idle timeout after the workload
    /// is gone. The default is a no-op for stateless implementations.
    fn on_workload_unbind(&self, _workload_id: &str) {}

    /// Called once, when the host is built, with the address check its socket
    /// policy applies to raw sockets.
    ///
    /// A handler that connects to the network itself should pass every
    /// resolved address through [`EgressAddressGate::filter`] and dial only
    /// what it returns, or a name the guest's `allowedHosts` permits can
    /// resolve to the machine's loopback or the cloud metadata address. The
    /// default ignores it, which leaves a custom transport as it was.
    ///
    /// [`EgressAddressGate::filter`]: crate::host::egress_policy::EgressAddressGate::filter
    fn install_egress_gate(&self, _gate: crate::host::egress_policy::EgressAddressGate) {}

    /// Whether this handler presents each workload's X.509-SVID to its granted
    /// mTLS destinations, as installed by
    /// [`Self::install_workload_credentials`]. Default: `false`, and the host
    /// then refuses every request to a granted destination rather than send it
    /// without the workload's identity.
    fn presents_workload_identity(&self) -> bool {
        false
    }

    /// Permit host-owned, per-invocation transports for delegated caller
    /// egress after router and network authorization. Custom transports deny
    /// this by default so delegation cannot bypass their routing policy.
    fn permits_delegated_transport(&self) -> bool {
        false
    }

    /// Called once, when the host is built with
    /// [`HostBuilder::with_workload_credentials`]. A handler that makes its
    /// own TLS connections presents each workload's X.509-SVID to its granted
    /// mTLS destinations by resolving through
    /// [`WorkloadCredentials::tls_resolver`], and returns `true` from
    /// [`Self::presents_workload_identity`]. The default ignores it.
    ///
    /// [`HostBuilder::with_workload_credentials`]: crate::host::HostBuilder::with_workload_credentials
    /// [`WorkloadCredentials::tls_resolver`]: crate::host::workload_identity::WorkloadCredentials::tls_resolver
    fn install_workload_credentials(
        &self,
        _credentials: crate::host::workload_identity::WorkloadCredentials,
    ) {
    }
}

/// Per-caller TLS policies, by caller id. Read on every outgoing request and
/// written only when a caller starts or stops, so a lock-free swap of the
/// whole map.
type CallerPolicies = Arc<
    arc_swap::ArcSwap<
        std::collections::BTreeMap<String, Arc<dyn crate::host::http_client::CallerTlsPolicy>>,
    >,
>;

/// Default [`OutgoingHandler`] — sends requests through per-workload
/// keep-alive connection pools ([`crate::host::http_client::WorkloadClients`])
/// so a workload's repeated and concurrent requests to the same authority
/// reuse connections instead of exhausting ephemeral ports, while components
/// never share a TCP connection with each other. TLS trust roots are
/// configurable (see [`crate::host::http_client::ClientTlsOptions`]).
///
/// Construction does no I/O: unless a configuration is supplied up front, the
/// TLS configuration (and any trust-store read) is built lazily on first use.
pub struct DefaultOutgoingHandler {
    /// Per-destination TLS a caller registered (see
    /// [`OutgoingHandler::set_caller_tls`]).
    callers: CallerPolicies,
    /// Set eagerly by [`Self::with_tls_config`]; populated lazily with the
    /// process-wide default roots otherwise.
    clients: OnceLock<crate::host::http_client::WorkloadClients>,
    /// Where each workload's HTTP allowance comes from; applied when `clients`
    /// is built. See [`Self::with_quotas`].
    quotas: Arc<crate::host::quota::QuotaRegistry>,
    /// Shared with every client cache this handler builds, so a gate
    /// installed before or after one is built reaches it either way.
    egress: Arc<OnceLock<crate::host::egress_policy::EgressAddressGate>>,
    /// Shared the same way as `egress`.
    identity: Arc<OnceLock<crate::host::workload_identity::WorkloadCredentials>>,
}

impl Default for DefaultOutgoingHandler {
    /// A handler with a private quota registry of default size.
    ///
    /// A host that wants a workload's HTTP pool bounded by the *same*
    /// allowance as its raw sockets passes its own registry to
    /// [`DefaultOutgoingHandler::with_quotas`].
    fn default() -> Self {
        Self {
            callers: CallerPolicies::default(),
            clients: OnceLock::new(),
            quotas: crate::host::quota::QuotaRegistry::new(Default::default(), None),
            egress: Arc::default(),
            identity: Arc::default(),
        }
    }
}

impl DefaultOutgoingHandler {
    /// Create a handler that verifies outbound TLS against `tls`, and
    /// presents whatever client identity it carries (see
    /// [`crate::host::http_client::ClientTlsOptions`] for building one with
    /// extra CA bundles or a client certificate).
    pub fn with_tls_config(tls: Arc<rustls::ClientConfig>) -> Self {
        Self::with_tls_config_resolver(Arc::new(tls))
    }

    /// Create a handler that resolves outbound TLS per workload, so each can
    /// present its own client identity.
    ///
    /// Otherwise identical to [`Self::with_tls_config`], which is this with a
    /// resolver that answers every workload the same way.
    pub fn with_tls_config_resolver(
        tls: Arc<dyn crate::host::http_client::ClientTlsConfigResolver>,
    ) -> Self {
        let quotas = crate::host::quota::QuotaRegistry::new(Default::default(), None);
        let egress = Arc::default();
        let identity = Arc::default();
        let cell = OnceLock::new();
        let _ = cell.set(
            crate::host::http_client::WorkloadClients::with_tls_config_resolver(
                tls,
                Arc::clone(&quotas),
            )
            .with_egress_gate_cell(Arc::clone(&egress))
            .with_identity_cell(Arc::clone(&identity)),
        );
        Self {
            callers: CallerPolicies::default(),
            clients: cell,
            quotas,
            egress,
            identity,
        }
    }

    /// Build a handler from [`ClientTlsOptions`] — the shared wiring for CLI
    /// call sites. Default options defer to the lazily built process-wide
    /// configuration; anything else is built (and validated) eagerly so a bad
    /// CA path fails at startup rather than on the first outbound request.
    ///
    /// [`ClientTlsOptions`]: crate::host::http_client::ClientTlsOptions
    pub fn from_tls_options(
        options: crate::host::http_client::ClientTlsOptions,
    ) -> anyhow::Result<Self> {
        if options == crate::host::http_client::ClientTlsOptions::default() {
            Ok(Self::default())
        } else {
            Ok(Self::with_tls_config(options.build()?))
        }
    }

    /// Draw connections from `quotas` rather than a private registry.
    ///
    /// Pass the host's one registry so a workload's HTTP pool, its raw
    /// sockets, and its inbound published ports share the allowance an
    /// operator configured. Call at construction time, before the handler
    /// serves requests: a client cache that was already built eagerly is
    /// rebuilt, dropping any pooled connections.
    #[must_use]
    pub fn with_quotas(self, quotas: Arc<crate::host::quota::QuotaRegistry>) -> Self {
        let cell = OnceLock::new();
        if let Some(clients) = self.clients.into_inner() {
            // The resolver, not `tls_config()`: taking the host-wide
            // configuration here would collapse every workload's identity
            // onto it.
            let _ = cell.set(
                crate::host::http_client::WorkloadClients::with_tls_config_resolver(
                    clients.tls_config_resolver(),
                    Arc::clone(&quotas),
                )
                .with_egress_gate_cell(Arc::clone(&self.egress))
                .with_identity_cell(Arc::clone(&self.identity)),
            );
        }
        Self {
            // Carried over, as the resolver is: a rebuilt cache must not forget
            // a caller's TLS.
            callers: self.callers,
            clients: cell,
            quotas,
            egress: self.egress,
            identity: self.identity,
        }
    }

    /// The TLS decision for `workload_id`'s request to `uri`: its registered
    /// policy if it has one, and the resolver's otherwise.
    fn selection(
        &self,
        workload_id: &str,
        uri: &http::Uri,
    ) -> crate::host::http_client::TlsSelection {
        let callers = self.callers.load();
        let Some(policy) = callers.get(workload_id) else {
            return crate::host::http_client::TlsSelection::Default;
        };
        policy.select(&crate::host::http_client::TlsRequest::new(workload_id, uri))
    }

    /// `workload_id`'s pooled client under a decision already made.
    fn client_with(
        &self,
        workload_id: &str,
        uri: &http::Uri,
        tls: crate::host::http_client::TlsSelection,
    ) -> Result<crate::host::http_client::PooledClient, wasmtime_wasi_http::Error> {
        self.clients()
            .client_with(workload_id, tls)
            .map_err(|reason| {
                warn!(
                    workload_id = %crate::host::http_client::display_caller_id(workload_id),
                    uri = %uri,
                    reason = %reason,
                    "outgoing request refused by its TLS policy"
                );
                wasmtime_wasi_http::Error::HttpRequestDenied
            })
    }

    fn clients(&self) -> &crate::host::http_client::WorkloadClients {
        self.clients.get_or_init(|| {
            crate::host::http_client::WorkloadClients::with_quotas(
                crate::host::http_client::default_client_tls_config(),
                Arc::clone(&self.quotas),
            )
            .with_egress_gate_cell(Arc::clone(&self.egress))
            .with_identity_cell(Arc::clone(&self.identity))
        })
    }
}

impl OutgoingHandler for DefaultOutgoingHandler {
    fn permits_delegated_transport(&self) -> bool {
        true
    }

    fn send_request(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
    ) -> SendFuture {
        let tls = self.selection(workload_id, request.uri());
        self.send_request_with(workload_id, request, options, fut, tls)
    }

    fn send_request_with(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        _fut: RequestIoFuture,
        tls: crate::host::http_client::TlsSelection,
    ) -> SendFuture {
        let client = if request.extensions().get::<CarriesSecret>().is_some() {
            self.clients()
                .client_carrying_secret_with(workload_id, tls)
                .map_err(|reason| {
                    warn!(
                        workload_id = %crate::host::http_client::display_caller_id(workload_id),
                        uri = %request.uri(),
                        reason = %reason,
                        "outgoing request refused by its TLS policy"
                    );
                    wasmtime_wasi_http::Error::HttpRequestDenied
                })
        } else {
            self.client_with(workload_id, request.uri(), tls)
        };
        match client {
            Ok(client) => Box::new(async move { client.send_request(request, options).await }),
            // Drained as an allowed-hosts denial is, so a 0.2 guest still
            // writing its body sees the denial rather than a reset.
            Err(_) => deny_request(request),
        }
    }

    fn destination_tls(
        &self,
        caller: &str,
        uri: &http::Uri,
    ) -> crate::host::http_client::TlsSelection {
        self.selection(caller, uri)
    }

    fn client_tls_config(&self) -> Option<Arc<rustls::ClientConfig>> {
        Some(self.clients().tls_config())
    }

    fn grpc_transport(&self, workload_id: &str) -> Option<crate::host::http_client::PooledClient> {
        Some(self.clients().client(workload_id))
    }

    fn grpc_transport_carrying_secret(
        &self,
        workload_id: &str,
    ) -> Option<crate::host::http_client::PooledClient> {
        Some(self.clients().client_carrying_secret(workload_id))
    }

    fn grpc_transport_carrying_secret_with(
        &self,
        workload_id: &str,
        uri: &http::Uri,
        tls: crate::host::http_client::TlsSelection,
    ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error> {
        self.clients()
            .client_carrying_secret_with(workload_id, tls)
            .map(Some)
            .map_err(|reason| {
                warn!(
                    workload_id = %crate::host::http_client::display_caller_id(workload_id),
                    uri = %uri,
                    reason = %reason,
                    "outgoing gRPC request refused by its TLS policy"
                );
                wasmtime_wasi_http::Error::HttpRequestDenied
            })
    }

    /// Its pooled clients never follow redirects, and send a secret only over
    /// the host's own TLS configuration or the TLS a workload's identity grant
    /// configures for the destination.
    fn accepts_secrets(&self) -> bool {
        true
    }

    fn network_only(&self, workload_id: &str, uri: &hyper::Uri) -> bool {
        if uri.scheme() != Some(&http::uri::Scheme::HTTPS) {
            return false;
        }
        let Some(host) = uri.host() else {
            return false;
        };
        self.clients()
            .resolver()
            .config_for_destination(workload_id, host, uri.port_u16().unwrap_or(443))
            .is_some()
    }

    fn grpc_transport_for(
        &self,
        workload_id: &str,
        uri: &http::Uri,
    ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error> {
        self.client_with(workload_id, uri, self.selection(workload_id, uri))
            .map(Some)
    }

    fn grpc_transport_with(
        &self,
        workload_id: &str,
        uri: &http::Uri,
        tls: crate::host::http_client::TlsSelection,
    ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error> {
        self.client_with(workload_id, uri, tls).map(Some)
    }

    fn set_caller_tls(
        &self,
        caller: &str,
        policy: Option<Arc<dyn crate::host::http_client::CallerTlsPolicy>>,
    ) -> anyhow::Result<()> {
        self.callers.rcu(|callers| {
            let mut callers = (**callers).clone();
            match &policy {
                Some(policy) => {
                    callers.insert(caller.to_string(), Arc::clone(policy));
                }
                None => {
                    callers.remove(caller);
                }
            }
            callers
        });
        // Connections authenticated under the policy being replaced must not
        // serve the new one.
        if let Some(clients) = self.clients.get() {
            clients.invalidate(caller);
        }
        Ok(())
    }

    fn on_workload_bind(&self, workload_id: &str, call_concurrency: usize) {
        self.clients()
            .set_call_concurrency(workload_id, call_concurrency);
    }

    fn on_workload_unbind(&self, workload_id: &str) {
        // `get()`, not `clients()`: if no request ever ran there is no cache
        // to clean and nothing to lazily build for the purpose.
        if let Some(clients) = self.clients.get() {
            clients.invalidate(workload_id);
        }
    }

    fn install_egress_gate(&self, gate: crate::host::egress_policy::EgressAddressGate) {
        // Into the shared cell, which every client cache this handler builds
        // reads, so no cache needs visiting.
        let _ = self.egress.set(gate);
    }

    fn presents_workload_identity(&self) -> bool {
        true
    }

    fn install_workload_credentials(
        &self,
        credentials: crate::host::workload_identity::WorkloadCredentials,
    ) {
        let _ = self.identity.set(credentials);
    }
}

/// Development router that routes all requests to the last resolved workload
#[derive(Default)]
pub struct DevRouter {
    last_workload_id: std::sync::RwLock<Option<String>>,
    secrets: std::sync::RwLock<HashMap<String, Arc<[EgressSecret]>>>,
}

impl DevRouter {
    /// Bind these secrets to the dev workload until it stops.
    pub fn with_secrets(
        workload_id: String,
        secrets: impl IntoIterator<Item = EgressSecret>,
    ) -> Self {
        Self {
            secrets: std::sync::RwLock::new(HashMap::from([(
                workload_id,
                secrets.into_iter().collect(),
            )])),
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl Router for DevRouter {
    async fn on_workload_resolved(
        &self,
        resolved_handle: &ResolvedWorkload,
        _component_id: &str,
    ) -> anyhow::Result<()> {
        let mut lock = self
            .last_workload_id
            .write()
            .map_err(|e| anyhow::anyhow!("DevRouter write lock poisoned: {e}"))?;
        lock.replace(resolved_handle.id().to_string());
        Ok(())
    }

    async fn on_workload_unbind(&self, workload_id: &str) -> anyhow::Result<()> {
        self.secrets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(workload_id);
        let mut lock = self
            .last_workload_id
            .write()
            .map_err(|e| anyhow::anyhow!("DevRouter write lock poisoned: {e}"))?;
        if let Some(current_id) = &*lock
            && current_id == workload_id
        {
            let _ = lock.take();
        }
        Ok(())
    }

    async fn on_service_http_resolved(
        &self,
        workload_id: &str,
        _routes: &[IngressRoute],
    ) -> anyhow::Result<()> {
        // A service-handled workload routes the same way as a component one:
        // DevRouter sends all requests to the most-recently resolved workload,
        // so it ignores hostnames and paths alike.
        let mut lock = self
            .last_workload_id
            .write()
            .map_err(|e| anyhow::anyhow!("DevRouter write lock poisoned: {e}"))?;
        lock.replace(workload_id.to_string());
        Ok(())
    }

    fn allow_outgoing_request(
        &self,
        _workload_id: &str,
        request: &hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        allowed_hosts: &[AllowedHost],
    ) -> anyhow::Result<()> {
        check_allowed_hosts(request, allowed_hosts)
    }

    fn egress_secrets(
        &self,
        workload_id: &str,
        _component_id: Option<&str>,
    ) -> anyhow::Result<Arc<[EgressSecret]>> {
        Ok(self
            .secrets
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(workload_id)
            .cloned()
            .unwrap_or_default())
    }

    /// Pick a workload ID based on the incoming request
    fn route_incoming_request(
        &self,
        _req: &hyper::Request<hyper::body::Incoming>,
    ) -> Result<String, RouteError> {
        let lock = self
            .last_workload_id
            .try_read()
            .map_err(|_| RouteError::Unavailable)?;
        match &*lock {
            Some(id) => Ok(id.clone()),
            // DevRouter is host-agnostic; signal "nothing registered" via an
            // empty host string (see RouteError::NoWorkloadForHost docs).
            None => Err(RouteError::NoWorkloadForHost(String::new())),
        }
    }
}

/// Take a live handle on a handler that something the handler owns holds
/// weakly, and the one error they all report when it is gone.
///
/// An ingress keeps every routable workload so an inbound request can find one,
/// so anything reachable from a workload holds the handler back weakly or the
/// two pin each other: the workload itself, an ephemeral linked call (which
/// lives in a linker closure, hence in the `InstancePre` the ingress keeps), a
/// service's store recipe, a store's egress hooks, and a bound host component
/// plugin. Strong handles exist for the length of one call and are taken here.
///
/// Callers split two ways, deliberately. A path that cannot proceed without a
/// handler propagates this error; a teardown path asks the `Weak` directly and
/// skips, because a handler that is already gone has nothing left to unbind.
pub(crate) fn live_handler(host: &crate::host::HostRef) -> anyhow::Result<Arc<dyn HostHandler>> {
    host.handler()
        .ok_or_else(|| anyhow::anyhow!("host HTTP handler is no longer available"))
}

/// The HTTP server lifecycle and workload registrations used by the host.
#[async_trait::async_trait]
pub trait HostHandler: Send + Sync + 'static {
    /// Inject meters into the handler
    async fn inject_meters(&self, _meters: &Meters) {}
    /// Return the same egress implementation for the life of this handler.
    /// The host installs address and credential policy through this accessor.
    /// Lifecycle wrappers should return their inner handler's egress.
    fn egress(&self) -> &dyn HostEgress;

    /// Start the HTTP server
    async fn start(&self) -> anyhow::Result<()>;
    /// Stop the HTTP server
    async fn stop(&self) -> anyhow::Result<()>;

    /// Resolves once this handler's accept loop has stopped and will not run
    /// again — whether it returned an error, returned cleanly, or panicked.
    ///
    /// The loop is spawned detached, so without this its exit is one log line:
    /// the host keeps every workload it was given, keeps answering its control
    /// plane, and serves no HTTP for as long as it runs. Whoever owns the host
    /// watches this so the failure is acted on rather than only recorded; see
    /// [`crate::washlet::ClusterHost`], which ends the host on it.
    ///
    /// Default: pending forever, which is right for a handler with no accept
    /// loop to lose ([`NullServer`]).
    async fn stopped(&self) {
        std::future::pending().await
    }

    /// Get the port on which the HTTP server is listening
    fn port(&self) -> u16;

    /// Register a workload
    async fn on_workload_resolved(
        &self,
        resolved_handle: &ResolvedWorkload,
        component_id: &str,
    ) -> anyhow::Result<()>;
    /// Unregister a workload. Called once for every workload that stops,
    /// including one that never registered here, so an unknown id is not an
    /// error. A start that fails or is cancelled calls it too, without knowing
    /// how far registration got, and holds the workload's id until it succeeds:
    /// an error here is retried rather than skipped.
    async fn on_workload_unbind(&self, workload_id: &str) -> anyhow::Result<()>;

    /// Register a long-lived service instance that serves HTTP ingress: inbound
    /// requests for `workload_id` are delivered over `sender` instead of
    /// instantiating a component per request. `routes` are the ingress routes
    /// the service serves, forwarded to the router so a hostname-keyed router
    /// can resolve requests to this workload. Default: no-op (the workload keeps
    /// the per-request path).
    async fn on_service_http_resolved(
        &self,
        _workload_id: &str,
        _routes: &[IngressRoute],
        _sender: tokio::sync::mpsc::Sender<ServiceHttpJob>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// Unregister a service HTTP instance. As with
    /// [`HostHandler::on_workload_unbind`], an unknown id is not an error.
    /// Default: no-op.
    async fn on_service_http_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Register a long-lived trigger service instance that handles inbound messages:
    /// messages for `workload_id` are delivered over `sender` instead of
    /// instantiating a component per message. Default: no-op.
    async fn on_trigger_service_messaging_resolved(
        &self,
        _workload_id: &str,
        _sender: tokio::sync::mpsc::Sender<MessagingJob>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// Unregister a trigger service messaging instance. As with
    /// [`HostHandler::on_workload_unbind`], an unknown id is not an error.
    /// Default: no-op.
    async fn on_trigger_service_messaging_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
    /// Deliver a message to a workload's registered messaging trigger service, returning
    /// the handler's `result<_, string>`. `attributes` is what the delivery is
    /// measured under, built by the backend — the layer that knows which
    /// messaging plugin drove it. Default: no messaging support.
    async fn deliver_trigger_service_message(
        &self,
        _workload_id: &str,
        _msg: BrokerMessage,
        _attributes: std::sync::Arc<[opentelemetry::KeyValue]>,
    ) -> anyhow::Result<Result<(), String>> {
        anyhow::bail!("this host does not support trigger service messaging delivery")
    }
    /// Whether a long-lived trigger service is registered to handle messages for
    /// `workload_id` (so a host ingress can deliver to it instead of
    /// instantiating per message). Default: false.
    async fn has_trigger_service_messaging(&self, _workload_id: &str) -> bool {
        false
    }
}

/// The runtime-facing HTTP egress contract for address policy, workload
/// credentials, broker authorization, and outgoing requests. A handler can
/// share an existing implementation through [`HostHandler::egress`].
pub trait HostEgress: Send + Sync + 'static {
    /// Called once, when the host is built, with the address check its socket
    /// policy applies to raw sockets, for every connection this handler makes
    /// on a workload's behalf. See [`OutgoingHandler::install_egress_gate`].
    fn install_egress_gate(&self, gate: crate::host::egress_policy::EgressAddressGate);
    /// Called once, when the host is built with workload credentials. See
    /// [`OutgoingHandler::install_workload_credentials`].
    fn install_workload_credentials(
        &self,
        credentials: crate::host::workload_identity::WorkloadCredentials,
    );

    /// Authorize caller-delegated mTLS using host-attested caller permissions.
    /// Returns the credential lifetime and the host's address gate, both of
    /// which the delegated transport must enforce. Custom implementations deny
    /// delegation by default.
    fn delegated_tls(
        &self,
        _caller: EgressCaller<'_>,
        _request: &hyper::Request<WasiBody>,
        _allowed_hosts: &[AllowedHost],
    ) -> anyhow::Result<(
        crate::host::http_client::DestinationTls,
        crate::host::egress_policy::EgressAddressGate,
    )> {
        anyhow::bail!("the host egress handler does not support caller delegation")
    }

    /// Install `caller`'s per-destination TLS policy for its outgoing
    /// requests, or remove it with `None`. See
    /// [`OutgoingHandler::set_caller_tls`]; the default refuses a policy.
    ///
    /// # Errors
    ///
    /// This handler cannot apply per-caller TLS.
    fn set_caller_tls(
        &self,
        caller: &str,
        policy: Option<Arc<dyn crate::host::http_client::CallerTlsPolicy>>,
    ) -> anyhow::Result<()> {
        match policy {
            None => Ok(()),
            Some(_) => anyhow::bail!(
                "this host's HTTP handler cannot apply per-caller TLS, which '{caller}' declares"
            ),
        }
    }

    /// See [`OutgoingHandler::never_presents_client_identity`]. The default is
    /// false.
    fn never_presents_client_identity(&self) -> bool {
        false
    }

    /// Handle an outgoing HTTP request from a workload, enforcing its
    /// `allowed_hosts`. `fut` is as described on
    /// [`OutgoingHandler::send_request`].
    fn outgoing_request(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        allowed_hosts: &[AllowedHost],
    ) -> SendFuture;

    /// Whether a request marked [`BrokeredRequest`] is sent as it stands,
    /// without the allowlist, substitution or local routing, by a transport
    /// fit to carry a credential. Return false when brokered requests are
    /// unsupported.
    fn sends_brokered_requests(&self) -> bool;

    /// Asked by the broker before it writes the credential into `request`.
    /// An error refuses it. A handler without broker support must return an error.
    fn allow_brokered_request(
        &self,
        caller: EgressCaller<'_>,
        call: BrokeredCall<'_>,
        request: &hyper::Request<WasiBody>,
    ) -> anyhow::Result<()>;

    /// [`Self::outgoing_request`] with the caller attested, so a handler can
    /// scope egress credentials to it.
    ///
    /// Handlers without egress secret support can use
    /// [`outgoing_request_without_credentials`] to retain ordinary egress.
    fn outgoing_request_from(
        &self,
        caller: EgressCaller<'_>,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        allowed_hosts: &[AllowedHost],
    ) -> SendFuture;
}

/// Deny brokered requests and requests that may carry an egress secret
/// placeholder. Send ordinary requests through [`HostEgress::outgoing_request`].
///
/// Use this for [`HostEgress::outgoing_request_from`] on a transport that
/// does not support credentials. A lifecycle wrapper can preserve credential
/// support by returning the underlying implementation from [`HostHandler::egress`].
pub fn outgoing_request_without_credentials(
    handler: &dyn HostEgress,
    caller: EgressCaller<'_>,
    request: hyper::Request<WasiBody>,
    options: Option<RequestOptions>,
    fut: RequestIoFuture,
    allowed_hosts: &[AllowedHost],
) -> SendFuture {
    if request.extensions().get::<BrokeredRequest>().is_some() || carries_placeholder(&request) {
        return deny_request(request);
    }
    handler.outgoing_request(caller.workload_id(), request, options, fut, allowed_hosts)
}

impl std::fmt::Debug for dyn HostHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostHandler").finish()
    }
}

#[derive(Default)]
pub struct NullServer {}

#[async_trait::async_trait]
impl HostHandler for NullServer {
    fn egress(&self) -> &dyn HostEgress {
        self
    }

    async fn start(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn port(&self) -> u16 {
        0
    }

    async fn on_workload_resolved(
        &self,
        _resolved_handle: &ResolvedWorkload,
        _component_id: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn on_workload_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

impl HostEgress for NullServer {
    /// It sends nothing at all.
    fn never_presents_client_identity(&self) -> bool {
        true
    }

    fn install_egress_gate(&self, _: crate::host::egress_policy::EgressAddressGate) {}

    fn install_workload_credentials(&self, _: crate::host::workload_identity::WorkloadCredentials) {
    }

    fn sends_brokered_requests(&self) -> bool {
        false
    }

    fn allow_brokered_request(
        &self,
        _: EgressCaller<'_>,
        _: BrokeredCall<'_>,
        _: &hyper::Request<WasiBody>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("this handler does not decide brokered requests")
    }

    fn outgoing_request_from(
        &self,
        caller: EgressCaller<'_>,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        allowed_hosts: &[AllowedHost],
    ) -> SendFuture {
        outgoing_request_without_credentials(self, caller, request, options, fut, allowed_hosts)
    }

    fn outgoing_request(
        &self,
        _workload_id: &str,
        _request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _fut: RequestIoFuture,
        _allowed_hosts: &[AllowedHost],
    ) -> SendFuture {
        Box::new(async {
            Err(wasmtime_wasi_http::Error::InternalError(Some(
                "http client not available".to_string(),
            )))
        })
    }
}

/// How the response's consumer recognizes completion.
#[derive(Clone, Copy)]
pub(crate) struct ResponseBodyCompletion {
    framing: Framing,
    method: RequestMethod,
}

/// How a response's end shows, carried in its request's extensions.
#[derive(Clone, Copy, Default)]
enum Framing {
    #[default]
    Stream,
    Http1,
}

impl Framing {
    fn for_network(version: hyper::Version) -> Self {
        match version {
            hyper::Version::HTTP_09 | hyper::Version::HTTP_10 | hyper::Version::HTTP_11 => {
                Self::Http1
            }
            _ => Self::Stream,
        }
    }
}

/// The request methods that change which responses carry content.
#[derive(Clone, Copy, PartialEq)]
enum RequestMethod {
    Other,
    Head,
    Connect,
}

impl ResponseBodyCompletion {
    /// Stream framing, for a request that is neither HEAD nor CONNECT.
    pub(crate) const STREAM: Self = Self {
        framing: Framing::Stream,
        method: RequestMethod::Other,
    };

    /// HTTP/1 framing, for a request that is neither HEAD nor CONNECT.
    #[cfg(test)]
    pub(crate) const HTTP1: Self = Self {
        framing: Framing::Http1,
        method: RequestMethod::Other,
    };

    pub(crate) fn for_request<B>(req: &hyper::Request<B>) -> Self {
        let framing: Framing = req.extensions().get().copied().unwrap_or_default();
        let method = match *req.method() {
            hyper::Method::HEAD => RequestMethod::Head,
            hyper::Method::CONNECT => RequestMethod::Connect,
            _ => RequestMethod::Other,
        };
        Self { framing, method }
    }

    pub(crate) fn is_complete<B: hyper::body::Body>(self, body: &B) -> bool {
        body.is_end_stream()
            || matches!(self.framing, Framing::Http1) && body.size_hint().exact() == Some(0)
    }

    /// The response carries no content (HEAD, CONNECT 2xx, 1xx, 204, 304), so
    /// it is delivered whole once its head is (hyper's `Server::can_have_body`;
    /// `served_responses_without_content_are_delivered` pins the two).
    pub(crate) fn carries_no_content(self, status: hyper::StatusCode) -> bool {
        self.method == RequestMethod::Head
            || self.method == RequestMethod::Connect && status.is_success()
            || status.is_informational()
            || matches!(
                status,
                hyper::StatusCode::NO_CONTENT | hyper::StatusCode::NOT_MODIFIED
            )
    }
}

/// An HTTP response body that keeps its dispatched call condemned-on-drop while
/// it streams: dropped mid-stream (the client disconnected), the wrapped
/// [`AbandonOnDrop`] abandons the call; ended cleanly, it disarms. Extends the
/// deadline enforcement of [`DispatchedCall::await_head`] across the body phase,
/// so a guest that produces a response head and then wedges mid-body is still
/// reachable.
struct WatchedBody<B> {
    inner: B,
    completion: ResponseBodyCompletion,
    /// `None` once end-of-stream disarmed it.
    watch: Option<AbandonOnDrop>,
}

impl<B: hyper::body::Body + Unpin> hyper::body::Body for WatchedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_frame(cx);
        // Errors keep abandonment armed on drop. Only HTTP/1 can finish
        // at its declared length while trailers are still pending.
        let ended = match &poll {
            std::task::Poll::Ready(None) => true,
            std::task::Poll::Ready(Some(Err(_))) => false,
            std::task::Poll::Ready(Some(Ok(frame))) if frame.is_trailers() => true,
            _ => this.completion.is_complete(&this.inner),
        };
        if ended && let Some(watch) = this.watch.take() {
            watch.disarm();
        }
        poll
    }

    // Forwarded, not defaulted: hyper frames the response from these, so
    // defaulting them sends a fixed-length body chunked.
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Wrap `resp`'s body so the dispatched call behind it stays condemned-on-drop
/// until the body finishes streaming.
///
/// A complete response, or one carrying no content, is delivered whole, so it
/// is disarmed and not wrapped: a wrapper dropped unpolled would arm the flag.
fn watch_body(
    resp: hyper::Response<WasiBody>,
    watch: AbandonOnDrop,
    completion: ResponseBodyCompletion,
) -> hyper::Response<WasiBody> {
    if completion.is_complete(resp.body()) || completion.carries_no_content(resp.status()) {
        watch.disarm();
        return resp;
    }
    resp.map(|inner| {
        WatchedBody {
            inner,
            completion,
            watch: Some(watch),
        }
        .boxed_unsync()
    })
}

/// A map from workload id to the component serving its HTTP requests. A sync
/// lock: no critical section awaits, and every request takes it. Poison is
/// ignored: every write is a single step.
// NOTE: a std lock, formerly a tokio one. Never hold its guard across an
// `.await`: drop it first, or the worker thread blocks under contention.
pub(crate) type WorkloadHandles = Arc<std::sync::RwLock<HashMap<String, Arc<ComponentHandle>>>>;

/// What serving a request on a workload's HTTP component needs, settled when
/// the component is bound so a request only reads it: the pre-linked
/// component, the identity its calls are measured under, which `wasi:http`
/// it speaks and the warm set it runs on. Behind an `Arc` in
/// [`WorkloadHandles`], so a request takes it with one reference count.
pub struct ComponentHandle {
    workload: ResolvedWorkload,
    instance_pre: InstancePre<SharedCtx>,
    component_id: String,
    identity: crate::observability::WorkloadIdentity,
    /// Whether the component targets `wasi:http@0.3`, which walks its imports
    /// and exports to answer.
    targets_p3: bool,
    /// The warm set its calls run on, if it keeps one. See
    /// [`crate::engine::instance_pool::poolable`].
    pool: Option<Arc<crate::engine::instance_pool::InstancePool>>,
}

/// An inbound HTTP request routed to a long-lived service instance, paired with
/// a oneshot for its response and the abandonment flag of the [`DispatchedCall`]
/// enforcing its deadline (see [`crate::engine::abandon`]).
///
/// The request body is pre-boxed into [`WasiBody`] so both real network
/// ingress (`hyper::body::Incoming`, boxed in [`handle_http_request`]) and
/// locally short-circuited outgoing requests (see
/// [`IngressBuilder::local_routing`]) can be delivered on the same channel.
pub struct ServiceHttpJob {
    pub req: hyper::Request<WasiBody>,
    pub resp_tx: tokio::sync::oneshot::Sender<anyhow::Result<hyper::Response<WasiBody>>>,
    pub abandoned: Arc<AbandonFlag>,
}

/// The attribute set an inbound HTTP call is measured under: the shared scheme
/// plus the request method, which is bounded by the HTTP spec. The URI and Host
/// header are deliberately absent — a caller invents those, and a label a
/// caller can invent mints a permanent time series per distinct value.
pub(crate) fn http_attributes(
    identity: &crate::observability::WorkloadIdentity,
    method: &hyper::Method,
    operation: &'static str,
) -> Arc<[opentelemetry::KeyValue]> {
    identity.attributes_with(
        "wasi-http",
        operation,
        opentelemetry::KeyValue::new(HTTP_REQUEST_METHOD, known_method(method)),
    )
}

/// What a call on an already-built store is measured under, taken from the
/// store rather than from whoever dispatched to it.
///
/// A service's HTTP ingress has no workload handle to resolve an identity from
/// — `workload_handles` holds only components that export `wasi:http` — and it
/// does not need one: the store it runs on was stamped when it was built.
///
/// Empty when nothing is measuring this store, which is one lookup: the store
/// is stamped only by a host that meters, so an absent stamp answers both
/// "whose is this" and "is anyone recording it". Building it regardless would
/// cost a `Vec`, an `Arc` and four `String`s per request for a value that is
/// dropped.
pub(crate) fn stored_http_attributes(
    executed: &crate::engine::abandon::GuestExecution,
    method: &hyper::Method,
) -> Arc<[opentelemetry::KeyValue]> {
    let Some(identity) = executed.identity() else {
        return Arc::from([]);
    };
    identity.attributes_with(
        "wasi-http",
        HTTP_OPERATION_P3,
        opentelemetry::KeyValue::new(HTTP_REQUEST_METHOD, known_method(method)),
    )
}

/// The request method, or `_OTHER` for anything outside the registered set.
///
/// `hyper::Method` accepts an arbitrary extension token, so the method a client
/// sends is caller-invented like the URI is. Folding the unregistered ones into
/// one bucket is what keeps it usable as an attribute; the exact token stays on
/// the span. This is the treatment the OTel HTTP semconv prescribes, and it is
/// recorded under the semconv's own key — the same `http.request.method` the
/// spans here carry, so a histogram and a trace join on it without a relabel,
/// and so `_OTHER` means what a reader of that convention expects.
fn known_method(method: &hyper::Method) -> &'static str {
    match *method {
        hyper::Method::GET => "GET",
        hyper::Method::HEAD => "HEAD",
        hyper::Method::POST => "POST",
        hyper::Method::PUT => "PUT",
        hyper::Method::DELETE => "DELETE",
        hyper::Method::CONNECT => "CONNECT",
        hyper::Method::OPTIONS => "OPTIONS",
        hyper::Method::TRACE => "TRACE",
        hyper::Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

/// The WIT exports an inbound request can invoke, and what its measurements
/// are grouped by. Bounded by the interface, unlike the request's URI.
///
/// Two of them, because the p2 per-request path and the p3 pooled path call
/// different exports; merging them would group calls under an export one of the
/// two never invokes.
pub(crate) const HTTP_OPERATION_P2: &str = "wasi:http/incoming-handler#handle";
pub(crate) const HTTP_OPERATION_P3: &str = "wasi:http/handler#handle";

/// A map from workload id to the channel of its HTTP-serving service instance.
/// Empty unless a workload's service opts into HTTP ingress (a p3 feature).
pub type ServiceHandlers = Arc<RwLock<HashMap<String, tokio::sync::mpsc::Sender<ServiceHttpJob>>>>;

/// A map from workload id to the channel of a trigger service's messaging handler
/// instance. Empty unless a workload's service exports a messaging handler.
pub type MessagingHandlers = Arc<RwLock<HashMap<String, tokio::sync::mpsc::Sender<MessagingJob>>>>;

/// The host's HTTP ingress: it owns the listening socket and routes each
/// inbound request to a workload by virtual host — either to a per-request
/// `wasi:http/incoming-handler` instance or, when the workload runs a
/// long-lived trigger service, to that service's live instance. HTTP and HTTPS
/// are both supported, with optional mutual TLS.
///
/// It also holds the registries through which other host-side ingresses reach a
/// trigger service's live instance: [`deliver_trigger_service_message`] hands a
/// message received by a messaging plugin to that workload's
/// `wasmcloud:messaging/handler` on the same instance.
///
/// Use [`IngressBuilder`] to construct an instance:
///
/// ```rust,ignore
/// let ingress = Ingress::builder(router, "127.0.0.1:8080".parse()?)
///     .outgoing_handler(my_handler)
///     .tls(TlsConfig::new(cert_path, key_path))
///     .build()
///     .await?;
/// ```
///
/// [`deliver_trigger_service_message`]: HostHandler::deliver_trigger_service_message
pub struct Ingress<T: Router, O: OutgoingHandler = DefaultOutgoingHandler> {
    router: Arc<T>,
    outgoing_handler: O,
    addr: SocketAddr,
    workload_handles: WorkloadHandles,
    /// Workloads whose long-lived service serves HTTP ingress directly.
    service_handlers: ServiceHandlers,
    /// Workloads whose long-lived trigger service serves messaging ingress directly.
    messaging_handlers: MessagingHandlers,
    shutdown_tx: Arc<RwLock<Option<mpsc::Sender<()>>>>,
    tls: Option<Arc<IngressTls>>,
    gateway_headers: Arc<GatewayHeaders>,
    /// Serves workload SVIDs on HTTPS ingress and checks their required egress destinations.
    identity: crate::host::ingress_identity::IdentitySlot,
    listener: Arc<tokio::sync::Mutex<Option<TcpListener>>>,
    /// Ceiling on the TCP connections this ingress holds at once, and the
    /// permits enforcing it. Sized from the process's descriptor budget unless
    /// the operator names a number: see
    /// [`crate::host::quota::default_max_http_ingress_connections`].
    connections: ConnectionLimit,
    meters: RwLock<Meters>,
    /// h2 (ALPN) variant of the outgoing handler's client TLS configuration,
    /// derived once on the first gRPC request; see [`Ingress::grpc_tls`].
    grpc_tls: OnceLock<Arc<rustls::ClientConfig>>,
    /// The host's address check, for the gRPC path that connects without the
    /// outgoing handler; installed by [`HostEgress::install_egress_gate`].
    egress_gate: OnceLock<crate::host::egress_policy::EgressAddressGate>,
    /// Mirror of caller TLS policies installed via [`HostEgress::set_caller_tls`],
    /// so `Ingress` enforces policy decisions even if a custom `OutgoingHandler`
    /// implements `set_caller_tls` without overriding `destination_tls`.
    caller_tls:
        std::sync::RwLock<HashMap<Arc<str>, Arc<dyn crate::host::http_client::CallerTlsPolicy>>>,
    /// Same-host local routing: when enabled, outgoing requests whose
    /// authority matches a hostname this ingress serves are dispatched
    /// in-memory to the co-located workload instead of egressing to the
    /// network. Off by default.
    local_routing: bool,
    /// Where a locally dispatched call draws its outbound allowance from, so a
    /// workload's in-memory fan-out is bounded by the same number as its
    /// network fan-out. Always present: an ingress the builder was given no
    /// registry for gets one on the default limits, because an unbounded local
    /// path is also an unbounded cycle (see [`Self::take_local_slot`]).
    quotas: Arc<crate::host::quota::QuotaRegistry>,
}

impl<T: Router, O: OutgoingHandler> std::fmt::Debug for Ingress<T, O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ingress").field("addr", &self.addr).finish()
    }
}

/// Builder for [`Ingress`].
///
/// # Required
/// - `router` and `addr` — set via [`Ingress::builder`].
///
/// # Optional
/// - [`outgoing_handler`](Self::outgoing_handler) — defaults to [`DefaultOutgoingHandler`].
/// - [`tls`](Self::tls) — enables HTTPS.
/// - [`trusted_gateway`](Self::trusted_gateway) and
///   [`protected_gateway_headers`](Self::protected_gateway_headers) — control
///   which peers may supply gateway headers.
/// - [`local_routing`](Self::local_routing) — serve outgoing requests to
///   co-located workloads in-memory. Off by default.
///
/// # Example
/// ```rust,ignore
/// // Minimal — plain HTTP, default outgoing handler
/// let ingress = Ingress::builder(DevRouter::default(), addr)
///     .build()
///     .await?;
///
/// // Full — HTTPS with custom egress
/// let ingress = Ingress::builder(DynamicRouter::default(), addr)
///     .outgoing_handler(custom_handler)
///     .tls(TlsConfig::new(cert, key).with_ca(ca))
///     .build()
///     .await?;
/// ```
pub struct IngressBuilder<T: Router, O: OutgoingHandler = DefaultOutgoingHandler> {
    router: T,
    outgoing_handler: O,
    addr: SocketAddr,
    tls: Option<TlsConfig>,
    gateway_headers: GatewayHeaders,
    max_connections: Option<usize>,
    local_routing: bool,
    quotas: Option<Arc<crate::host::quota::QuotaRegistry>>,
}

impl<T: Router> IngressBuilder<T, DefaultOutgoingHandler> {
    fn new(router: T, addr: SocketAddr) -> Self {
        Self {
            router,
            outgoing_handler: DefaultOutgoingHandler::default(),
            addr,
            tls: None,
            gateway_headers: GatewayHeaders::default(),
            max_connections: None,
            local_routing: false,
            quotas: None,
        }
    }
}

impl<T: Router, O: OutgoingHandler> IngressBuilder<T, O> {
    /// Set a custom [`OutgoingHandler`], changing the builder's handler type.
    /// The same handler serves both P2 and P3 outgoing requests.
    pub fn outgoing_handler<O2: OutgoingHandler>(self, handler: O2) -> IngressBuilder<T, O2> {
        IngressBuilder {
            router: self.router,
            outgoing_handler: handler,
            addr: self.addr,
            tls: self.tls,
            gateway_headers: self.gateway_headers,
            max_connections: self.max_connections,
            local_routing: self.local_routing,
            quotas: self.quotas,
        }
    }

    /// Enable TLS using the given [`TlsConfig`].
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Decide which network peers can supply protected gateway headers.
    ///
    /// By default, any peer whose client certificate the listener verified
    /// is trusted. A custom policy replaces that check and receives only
    /// connection metadata. It can, for example, pin a gateway's verified
    /// certificate on a listener whose CA also issues other client certificates.
    /// A policy that accepts plain HTTP peers must establish trust through
    /// deployment controls, since those peers have no verified certificate.
    pub fn trusted_gateway(
        mut self,
        policy: impl Fn(&IngressPeer) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.gateway_headers.trusted = Box::new(policy);
        self
    }

    /// Protect additional gateway headers alongside `X-Workload-Id`.
    ///
    /// All values of these headers are stripped before ingress routing unless
    /// the peer passes [`Self::trusted_gateway`]. The same policy applies to
    /// request trailers delivered to workloads. Local dispatch between
    /// co-located workloads always strips these names.
    pub fn protected_gateway_headers(
        mut self,
        headers: impl IntoIterator<Item = HeaderName>,
    ) -> Self {
        self.gateway_headers.names.extend(headers);
        self
    }

    /// Cap the TCP connections this ingress holds at once, in place of the
    /// ceiling derived from the process's descriptor budget.
    pub fn max_connections(mut self, max: usize) -> Self {
        self.max_connections = Some(max.clamp(1, Semaphore::MAX_PERMITS));
        self
    }

    /// Enable same-host local routing: outgoing requests matching a
    /// [`RouteScope::Local`] route — a co-located workload's `localRoute`
    /// interface config, either `host` or `host/path` — are dispatched to that
    /// workload in-memory instead of egressing to the network.
    ///
    /// This is one of two keys. The host enabling it does not make any workload
    /// locally reachable; a workload declaring `localRoute` does nothing unless
    /// the host enables it here. Names published only via `host`/`host-aliases`
    /// are never short-circuited.
    ///
    /// # Security
    ///
    /// A `localRoute` is a claim, not a proof of ownership. Any workload on this
    /// host may claim any hostname — including a public one it has nothing to do
    /// with — and will then receive its neighbours' requests to that name. Two
    /// workloads claiming the same name share one bucket and split the traffic
    /// at random. Dispatch is in-memory, so there is no TLS: an `https://`
    /// request to a claimed name is handed over in plaintext with the
    /// certificate never checked, and the caller's `allowed_hosts` does not
    /// help, because the caller legitimately lists the name it means to reach.
    ///
    /// Enable only where every workload on the host is equally trusted. Locally
    /// routed calls also bypass anything on the network path (ingress
    /// middleware, mesh mTLS, NetworkPolicy); `allowed_hosts` is still enforced
    /// first. Off by default.
    pub fn local_routing(mut self, enabled: bool) -> Self {
        self.local_routing = enabled;
        self
    }

    /// Draw locally routed calls on `quotas`, so a workload's in-memory
    /// fan-out is bounded by the same per-workload allowance an operator set
    /// for its network egress.
    ///
    /// Pass the host's one registry — the same one given to
    /// [`DefaultOutgoingHandler::with_quotas`] — or local dispatch and pooled
    /// HTTP will each enforce a private ceiling. Without it, local dispatch
    /// falls back to a registry of its own on the default limits: the ceiling
    /// is then unrelated to the one an operator set for network egress, but it
    /// exists, which is what keeps a cycle of locally routed calls from
    /// growing without bound (see [`Ingress::take_local_slot`]).
    #[must_use]
    pub fn quotas(mut self, quotas: Arc<crate::host::quota::QuotaRegistry>) -> Self {
        self.quotas = Some(quotas);
        self
    }

    /// Bind to the address and build the [`Ingress`].
    pub async fn build(self) -> anyhow::Result<Ingress<T, O>> {
        crate::init_crypto();
        let tls = match self.tls {
            Some(config) => Some(IngressTls::load(config).await?),
            None => None,
        };

        let listener = TcpListener::bind(self.addr).await?;
        let addr = listener.local_addr()?;
        let max_connections = self
            .max_connections
            .unwrap_or_else(crate::host::quota::default_max_http_ingress_connections);

        Ok(Ingress {
            router: Arc::new(self.router),
            outgoing_handler: self.outgoing_handler,
            addr,
            workload_handles: Arc::default(),
            service_handlers: Arc::default(),
            messaging_handlers: Arc::default(),
            shutdown_tx: Arc::new(RwLock::new(None)),
            tls,
            gateway_headers: Arc::new(self.gateway_headers),
            identity: Arc::default(),
            listener: Arc::new(tokio::sync::Mutex::new(Some(listener))),
            connections: ConnectionLimit::new(max_connections),
            meters: RwLock::new(Meters::new(MeterKind::Off)),
            grpc_tls: OnceLock::new(),
            egress_gate: OnceLock::new(),
            caller_tls: std::sync::RwLock::default(),
            local_routing: self.local_routing,
            // Always a registry: see `take_local_slot` for why an unbounded
            // local-dispatch path is not an option.
            quotas: self.quotas.unwrap_or_else(|| {
                crate::host::quota::QuotaRegistry::new(Default::default(), None)
            }),
        })
    }
}

impl<T: Router> Ingress<T, DefaultOutgoingHandler> {
    /// Returns a new [`IngressBuilder`] with the default [`DefaultOutgoingHandler`].
    pub fn builder(router: T, addr: SocketAddr) -> IngressBuilder<T, DefaultOutgoingHandler> {
        IngressBuilder::new(router, addr)
    }

    /// Creates a new ingress listening on `addr` with the default outgoing handler.
    pub async fn new(router: T, addr: SocketAddr) -> anyhow::Result<Self> {
        IngressBuilder::new(router, addr).build().await
    }

    /// Creates a new ingress listening on `addr` over TLS, with the default
    /// outgoing handler.
    pub async fn new_with_tls(router: T, addr: SocketAddr, tls: TlsConfig) -> anyhow::Result<Self> {
        IngressBuilder::new(router, addr).tls(tls).build().await
    }
}

impl<T: Router, O: OutgoingHandler> Ingress<T, O> {
    /// Decide the destination TLS policy for `workload_id`'s request to `uri`.
    ///
    /// Consults `self.outgoing_handler.destination_tls`, and if a caller TLS
    /// policy was installed via [`HostEgress::set_caller_tls`] while the
    /// handler returned `Default` (e.g. a custom wrapper that implemented
    /// `set_caller_tls` without overriding `destination_tls`), falls back to
    /// the installed policy's decision so local routing and gRPC cannot bypass
    /// it.
    fn resolve_destination_tls(
        &self,
        workload_id: &str,
        uri: &http::Uri,
    ) -> crate::host::http_client::TlsSelection {
        let handler_tls = self.outgoing_handler.destination_tls(workload_id, uri);
        if !matches!(handler_tls, crate::host::http_client::TlsSelection::Default) {
            return handler_tls;
        }
        let policy = self
            .caller_tls
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(workload_id)
            .cloned();
        match policy {
            Some(policy) => {
                policy.select(&crate::host::http_client::TlsRequest::new(workload_id, uri))
            }
            None => handler_tls,
        }
    }

    /// Empty the routing tables once this ingress has drained, so a host that
    /// is stopped but still held lets go of the workloads it routed. Detached
    /// because a drain outlasts this call, bounded by
    /// [`crate::timeouts::ingress_drain`] because it may never finish, and
    /// holding the tables rather than the ingress so it pins neither.
    fn release_when_drained(&self) {
        let connections = self.connections.clone();
        let workload_handles = Arc::clone(&self.workload_handles);
        let service_handlers = Arc::clone(&self.service_handlers);
        let messaging_handlers = Arc::clone(&self.messaging_handlers);
        let addr = self.addr;
        tokio::spawn(async move {
            let budget = crate::timeouts::ingress_drain();
            if tokio::time::timeout(budget, connections.drained())
                .await
                .is_err()
            {
                warn!(
                    addr = ?addr,
                    budget_secs = budget.as_secs(),
                    "ingress still had connections at the end of its drain; \
                     releasing its routes anyway"
                );
            }
            // Dropped after the lock is released.
            let cleared = std::mem::take(
                &mut *workload_handles
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            drop(cleared);
            service_handlers.write().await.clear();
            messaging_handlers.write().await.clear();
        });
    }

    /// How many workloads this ingress can currently route an inbound message
    /// or request to. Zero once [`HostHandler::stop`] has drained, and what an
    /// embedder without a probe listener can report about routing state.
    ///
    /// All three tables, because a workload reaches routing by more than one
    /// door: a service-only workload registers through
    /// [`HostHandler::on_service_http_resolved`] and never appears among the
    /// component handles.
    pub async fn routed_workloads(&self) -> usize {
        let handles = self
            .workload_handles
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        handles
            + self.service_handlers.read().await.len()
            + self.messaging_handlers.read().await.len()
    }

    /// Returns the actual bound address (useful when binding to port 0).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// This ingress's connection ceiling, to register with the probe listener
    /// as a reason the host may be not-ready.
    pub fn connection_limit(&self) -> ConnectionLimit {
        self.connections.clone()
    }

    /// Select the host-credential transport before dispatch. A handler with a
    /// workload pool must also supply its quota-bound pool for credentialed RPCs.
    fn credential_grpc_transport<B>(
        &self,
        workload_id: &str,
        request: &hyper::Request<B>,
        tls: Option<&crate::host::http_client::TlsSelection>,
    ) -> Result<Option<crate::host::http_client::PooledClient>, CredentialError> {
        if !is_grpc_request(request) {
            return Ok(None);
        }
        match tls {
            Some(crate::host::http_client::TlsSelection::Refused(_)) => {
                Err(CredentialError::TlsRefused)
            }
            Some(selection)
                if !matches!(selection, crate::host::http_client::TlsSelection::Default) =>
            {
                let transport = self
                    .outgoing_handler
                    .grpc_transport_carrying_secret_with(
                        workload_id,
                        request.uri(),
                        selection.clone(),
                    )
                    .map_err(|_| CredentialError::TlsRefused)?;
                if transport.is_none() {
                    return Err(CredentialError::Unsupported);
                }
                Ok(transport)
            }
            _ => {
                let transport = self
                    .outgoing_handler
                    .grpc_transport_carrying_secret(workload_id);
                if transport.is_none()
                    && self.outgoing_handler.grpc_transport(workload_id).is_some()
                {
                    return Err(CredentialError::Unsupported);
                }
                Ok(transport)
            }
        }
    }

    /// Egress `request` over the network, bypassing same-host routing.
    fn send_over_network(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        secret_grpc: Option<crate::host::http_client::PooledClient>,
        tls: Option<crate::host::http_client::TlsSelection>,
    ) -> SendFuture {
        let identity = self.identity_destination(workload_id, request.uri());
        if identity && !self.outgoing_handler.presents_workload_identity() {
            warn!(
                workload_id = %crate::host::http_client::display_caller_id(workload_id),
                authority = audit_authority(request.uri()),
                "outgoing request denied: the outgoing handler cannot present the workload's X.509-SVID"
            );
            return deny_request(request);
        }
        if !is_grpc_request(&request) {
            if let Some(tls) = tls {
                return self.outgoing_handler.send_request_with(
                    workload_id,
                    request,
                    options,
                    fut,
                    tls,
                );
            }
            return self
                .outgoing_handler
                .send_request(workload_id, request, options, fut);
        }
        // The gRPC path is selected by the guest via a
        // `content-type: application/grpc` header, and needs HTTP/2 rather
        // than the HTTP/1.1 the ordinary egress pool speaks. A pooling
        // handler serves it from its own per-workload HTTP/2 pool, under
        // the same quota; otherwise the runtime opens a connection per
        // request.
        let non_default_tls = matches!(
            tls,
            Some(
                crate::host::http_client::TlsSelection::Selected { .. }
                    | crate::host::http_client::TlsSelection::WithoutIdentity
                    | crate::host::http_client::TlsSelection::Refused(_)
            )
        );
        let transport = if request.extensions().get::<CarriesSecret>().is_some() {
            secret_grpc
        } else {
            let transport = match tls {
                Some(tls) => {
                    self.outgoing_handler
                        .grpc_transport_with(workload_id, request.uri(), tls)
                }
                None => self
                    .outgoing_handler
                    .grpc_transport_for(workload_id, request.uri()),
            };
            match transport {
                Ok(transport) => transport,
                Err(wasmtime_wasi_http::Error::HttpRequestDenied) => return deny_request(request),
                Err(err) => return Box::new(async move { Err(err) }),
            }
        };
        match transport {
            Some(client) => {
                Box::new(async move { client.send_grpc_request(request, options).await })
            }
            None if identity || non_default_tls => {
                warn!(
                    workload_id = %crate::host::http_client::display_caller_id(workload_id),
                    authority = audit_authority(request.uri()),
                    "outgoing gRPC request denied: no transport can apply the required TLS or workload identity"
                );
                deny_request(request)
            }
            None => Box::new(send_grpc_request(
                request,
                options,
                self.grpc_tls(),
                self.egress_gate.get().cloned(),
            )),
        }
    }

    /// Whether `uri` is one of `workload_id`'s granted mTLS destinations.
    fn identity_destination(&self, workload_id: &str, uri: &hyper::Uri) -> bool {
        let Some(credentials) = self.identity.get() else {
            return false;
        };
        uri.scheme() == Some(&http::uri::Scheme::HTTPS)
            && uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            && uri.host().is_some_and(|host| {
                credentials.grants_mtls_destination(
                    workload_id,
                    host,
                    uri.port_u16().unwrap_or(443),
                )
            })
    }

    /// The h2 (ALPN) variant of the outgoing handler's client TLS
    /// configuration, used by the gRPC egress fast path. Derived once on the
    /// first gRPC request so the per-request `ClientConfig` clone is avoided
    /// on both the P2 and P3 paths.
    fn grpc_tls(&self) -> Arc<rustls::ClientConfig> {
        self.grpc_tls
            .get_or_init(|| {
                let base = self
                    .outgoing_handler
                    .client_tls_config()
                    .unwrap_or_else(crate::host::http_client::default_client_tls_config);
                h2_client_config(&base)
            })
            .clone()
    }

    /// The guest meter for locally dispatched requests, the same one the
    /// network ingress path hands to `handle_http_request`. Meters are injected
    /// once at host startup, so `try_read` only contends during that injection;
    /// fall back to the default (no-op) meter rather than blocking a sync
    /// caller.
    fn local_guest_meter(&self) -> GuestMeter {
        self.meters
            .try_read()
            .map(|m| m.guest())
            .unwrap_or_default()
    }

    /// Take an outbound slot from `caller`'s allowance for a locally routed
    /// call, so its in-memory fan-out is bounded by the same number as its
    /// network fan-out.
    ///
    /// `Err(())` when the caller is at its ceiling; the call is refused rather
    /// than queued (see
    /// [`crate::host::quota::GuestConnectionQuota::try_acquire_outbound_http`]).
    ///
    /// This is also what bounds a cycle. Local routing has no per-chain hop
    /// counter — the guest builds its outgoing request itself, so nothing the
    /// host attaches to one request survives into the next — and a cycle such
    /// as `A -> B -> A` is, from here, each workload calling out again before
    /// its previous call has returned. Every hop holds its caller's slot until
    /// the response body drains, which in a cycle is never, so both workloads
    /// reach their ceiling within `outbound_http` hops and the innermost call
    /// is refused; the refusal then unwinds the whole chain instead of it
    /// growing until something upstream times out.
    ///
    /// The slot is therefore taken from a registry that always exists: an
    /// ingress built without [`IngressBuilder::quotas`] falls back to the
    /// default limits rather than dispatching unbounded, because "no registry
    /// configured" must not mean "no bound on recursion".
    fn take_local_slot(&self, caller: &str) -> Result<crate::host::quota::ConnectionSlot, ()> {
        self.quotas
            .for_guest(caller)
            .try_acquire_outbound_http()
            .ok_or(())
    }

    /// The destination a locally routed request would be dispatched to, taken
    /// out of the handler maps at the moment the route is chosen — the
    /// long-lived service instance when one is registered, else the registered
    /// component handle, the same priority order the inbound path uses.
    ///
    /// Resolved *before* committing to the local route, because a route is
    /// registered earlier than the handle it needs. `on_workload_resolved`
    /// registers routes, then awaits `instantiate_pre`, then inserts the handle
    /// — and only for a component that exports `wasi:http`. So a workload can
    /// be briefly unready during start, and permanently unready if it declared
    /// a `localRoute` without exporting the handler. Neither should turn a
    /// caller's request into an error when the network was there all along.
    ///
    /// Returning the destination rather than a yes/no answer is what keeps the
    /// two halves from disagreeing: a workload can be unbound between a check
    /// and the dispatch that trusted it, and by then the request body has been
    /// handed over and there is no going back to the network. Resolving once
    /// means the destination that was validated is the destination that is
    /// used.
    ///
    /// Shutdown is safe in the other direction too. `on_workload_unbind`
    /// removes the routes before the handle goes, so a stopping workload stops
    /// being *matched* first and its callers egress as they did before it
    /// existed; a handle still present under a withdrawn route is simply never
    /// reached from here.
    ///
    /// `try_read`, not `read`: this runs on the sync egress path, where waiting
    /// out a burst of binds would park the calling thread. The maps are written
    /// only on workload start/stop, so contention is rare; treating it as "not
    /// resolvable" costs one request the short-circuit and never correctness.
    fn resolve_local_target(&self, target: &str) -> Option<LocalTarget> {
        if let Ok(handlers) = self.service_handlers.try_read()
            && let Some(sender) = handlers.get(target)
        {
            // A stopped service not yet unregistered would take the request body
            // and then fail the send; skip it while the body can still egress.
            return (!sender.is_closed()).then(|| LocalTarget::Service(sender.clone()));
        }
        let handles = match self.workload_handles.try_read() {
            Ok(handles) => handles,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        handles.get(target).cloned().map(LocalTarget::Component)
    }

    /// The co-located workload to serve `uri` in-memory and where to dispatch
    /// it, or `None` to egress. Only replicas that can serve now are candidates,
    /// and each destination is resolved once so the one checked is the one used.
    fn local_destination(
        &self,
        workload_id: &str,
        uri: &hyper::Uri,
    ) -> Option<(String, LocalTarget)> {
        if !self.local_routing
            || self.outgoing_handler.network_only(workload_id, uri)
            || self.identity_destination(workload_id, uri)
        {
            return None;
        }
        let mut matched = false;
        let mut resolved = None;
        let target = self.router.route_local_egress(uri, &mut |id| {
            matched = true;
            match self.resolve_local_target(id) {
                Some(destination) => {
                    resolved = Some((id.to_string(), destination));
                    true
                }
                None => false,
            }
        });
        let Some(target) = target else {
            if matched {
                debug!(workload_id, uri = %uri, "co-located workload matched but cannot serve yet; egressing instead");
            }
            return None;
        };
        // A router that picked without consulting `can_serve` is resolved here.
        match resolved {
            Some((id, destination)) if id == target => Some((target, destination)),
            _ => self
                .resolve_local_target(&target)
                .map(|destination| (target, destination)),
        }
    }

    /// Serve an outgoing request by dispatching it to co-located workload
    /// `target`'s incoming HTTP path in-memory (see
    /// [`IngressBuilder::local_routing`]).
    fn send_local_request(
        &self,
        caller: &str,
        target: String,
        destination: LocalTarget,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
    ) -> SendFuture {
        let guest_meter = self.local_guest_meter();
        let slot = self.take_local_slot(caller);
        let gateway_headers = Arc::clone(&self.gateway_headers);
        Box::new(async move {
            let Ok(slot) = slot else {
                return Err(wasmtime_wasi_http::Error::ConnectionLimitReached);
            };
            let first_byte_timeout = options
                .and_then(|o| o.first_byte_timeout)
                .unwrap_or(Duration::from_secs(600));
            let between_bytes_timeout = options
                .and_then(|o| o.between_bytes_timeout)
                .unwrap_or(Duration::from_secs(600));
            // The probe reports the request body's outcome back to the caller,
            // as the network path does.
            let (parts, body) = request.into_parts();
            let (body, upload) = crate::host::http_client::UploadProbe::new(body);
            let local = LocalRequest::new(slot, body);
            let settle = Settle(Some(local.clone()));
            let body = DrainOnDrop::new(local.clone());
            let request = hyper::Request::from_parts(parts, body.boxed_unsync());
            let dispatched = tokio::time::timeout(
                first_byte_timeout,
                dispatch_local(&target, request, destination, guest_meter, gateway_headers),
            )
            .await;
            settle.answered(matches!(dispatched, Ok(Ok(_))));
            let response = dispatched
                .map_err(|_| wasmtime_wasi_http::Error::ConnectionReadTimeout)?
                .map_err(|e| {
                    error!(err = ?e, workload_id = %target, "local dispatch failed");
                    wasmtime_wasi_http::Error::InternalError(Some(format!(
                        "local dispatch failed: {e}"
                    )))
                })?;
            // The slot is held until the body drains, and
            // `between_bytes_timeout` is applied here because the body goes
            // straight back to the guest.
            let response = response.map(|body| {
                TimedBody::new(hold_slot(body, local), between_bytes_timeout).boxed_unsync()
            });
            Ok((response, crate::host::http_client::upload_io(upload)))
        })
    }
}

/// Derive the h2 (ALPN) variant of a client TLS configuration for gRPC egress,
/// without session resumption so new connections consult the current identity.
fn h2_client_config(base: &rustls::ClientConfig) -> Arc<rustls::ClientConfig> {
    let mut config = crate::host::http_client::without_resumption(base);
    config.alpn_protocols = vec![b"h2".to_vec()];
    Arc::new(config)
}

/// HTTP body that holds a quota slot until it is fully drained or dropped.
///
/// A network request occupies its connection until the body is done, so a
/// locally routed one has to hold its slot just as long — releasing at the
/// response head would let a workload keep unbounded bodies streaming while the
/// quota read as idle.
struct SlotBody<T> {
    inner: WasiBody,
    _slot: T,
}

impl<T: Unpin> hyper::body::Body for SlotBody<T> {
    type Data = bytes::Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Keep the local request or its shared slot alive with this body.
pub(super) fn hold_slot(inner: WasiBody, slot: impl Send + Unpin + 'static) -> WasiBody {
    WasiBody::new(SlotBody { inner, _slot: slot })
}

/// Share a local upload and its quota slot with the response and upload drain.
/// Failure closes the upload and returns the slot even if the request is queued.
#[derive(Clone)]
struct LocalRequest(Arc<std::sync::Mutex<LocalRequestInner>>);

struct LocalRequestInner {
    slot: Option<crate::host::quota::ConnectionSlot>,
    body: LocalUpload,
    waker: Option<std::task::Waker>,
}

enum LocalUpload {
    Open(crate::host::http_client::UploadProbe),
    Done,
    Closed,
}

impl LocalRequest {
    fn new(
        slot: crate::host::quota::ConnectionSlot,
        body: crate::host::http_client::UploadProbe,
    ) -> Self {
        Self(Arc::new(std::sync::Mutex::new(LocalRequestInner {
            slot: Some(slot),
            body: LocalUpload::Open(body),
            waker: None,
        })))
    }

    fn fail(&self) {
        let (body, slot, waker) = {
            let mut request = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let body = if matches!(request.body, LocalUpload::Open(_)) {
                Some(std::mem::replace(&mut request.body, LocalUpload::Closed))
            } else {
                None
            };
            (body, request.slot.take(), request.waker.take())
        };
        drop(body);
        drop(slot);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Release the upload while the response still holds its quota slot.
    fn finish_upload(&self) {
        let finished = {
            let mut request = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::replace(&mut request.body, LocalUpload::Done),
                request.waker.take(),
            )
        };
        drop(finished);
    }

    /// Whether a dropped upload still has frames to drain. If not, the upload is
    /// released now, including one closed by a failed dispatch.
    fn needs_drain(&self) -> bool {
        let finished = {
            let mut request = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let LocalUpload::Open(body) = &request.body
                && !hyper::body::Body::is_end_stream(body)
            {
                return true;
            }
            (
                std::mem::replace(&mut request.body, LocalUpload::Done),
                request.waker.take(),
            )
        };
        drop(finished);
        false
    }

    /// Read the upload's next frame. Only [`DrainOnDrop`] and its drain task
    /// read, since a pending read keeps a single waker.
    fn poll_frame(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, wasmtime_wasi_http::Error>>>
    {
        let mut request = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let polled = match &mut request.body {
            LocalUpload::Open(inner) => {
                hyper::body::Body::poll_frame(std::pin::Pin::new(inner), cx)
            }
            LocalUpload::Done => return std::task::Poll::Ready(None),
            LocalUpload::Closed => {
                request.body = LocalUpload::Done;
                return std::task::Poll::Ready(Some(Err(
                    wasmtime_wasi_http::Error::ConnectionTerminated,
                )));
            }
        };
        let finished = match &polled {
            std::task::Poll::Pending => {
                // The lock makes registering a pending reader atomic with failure.
                if request
                    .waker
                    .as_ref()
                    .is_none_or(|w| !w.will_wake(cx.waker()))
                {
                    request.waker = Some(cx.waker().clone());
                }
                None
            }
            std::task::Poll::Ready(frame) => {
                request.waker = None;
                if matches!(frame, None | Some(Err(_))) {
                    Some(std::mem::replace(&mut request.body, LocalUpload::Done))
                } else {
                    None
                }
            }
        };
        drop(request);
        drop(finished);
        polled
    }

    fn is_end_stream(&self) -> bool {
        match &self.0.lock().unwrap_or_else(|e| e.into_inner()).body {
            LocalUpload::Open(body) => hyper::body::Body::is_end_stream(body),
            LocalUpload::Done => true,
            LocalUpload::Closed => false,
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        match &self.0.lock().unwrap_or_else(|e| e.into_inner()).body {
            LocalUpload::Open(body) => hyper::body::Body::size_hint(body),
            LocalUpload::Done => hyper::body::SizeHint::with_exact(0),
            LocalUpload::Closed => hyper::body::SizeHint::default(),
        }
    }
}

/// A successful dispatch keeps its upload and slot. Failure or cancellation
/// closes the upload and releases the slot, even if the request is queued.
struct Settle(Option<LocalRequest>);

impl Settle {
    fn answered(mut self, answered: bool) {
        if answered {
            self.0.take();
        }
    }
}

impl Drop for Settle {
    fn drop(&mut self) {
        if let Some(request) = self.0.take() {
            request.fail();
        }
    }
}

/// Request body handed to a locally routed callee. A callee dropping it unread
/// would close the caller's upload ("connection reset"), so from the drop on
/// the rest is drained on a task, holding the request's outbound slot. The drain
/// has no timer (the quota bounds open drains). A failed, timed-out or abandoned
/// dispatch closes the upload, and whoever holds the body, whether the callee, a
/// queued job or the drain, reads `ConnectionTerminated` rather than a clean end.
struct DrainOnDrop {
    inner: Option<LocalRequest>,
}

impl DrainOnDrop {
    fn new(inner: LocalRequest) -> Self {
        Self { inner: Some(inner) }
    }
}

impl hyper::body::Body for DrainOnDrop {
    type Data = bytes::Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let Some(inner) = self.inner.as_ref() else {
            return std::task::Poll::Ready(None);
        };
        let polled = inner.poll_frame(cx);
        if matches!(polled, std::task::Poll::Ready(None | Some(Err(_)))) {
            self.inner = None;
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(|b| b.is_end_stream())
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| hyper::body::SizeHint::with_exact(0), |b| b.size_hint())
    }
}

impl Drop for DrainOnDrop {
    fn drop(&mut self) {
        let Some(body) = self.inner.take() else {
            return;
        };
        if !body.needs_drain() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            body.finish_upload();
            return;
        };
        runtime.spawn(async move {
            while let Some(Ok(_)) = std::future::poll_fn(|cx| body.poll_frame(cx)).await {}
        });
    }
}

/// Where a locally routed request is delivered, resolved out of the handler
/// maps by [`Ingress::resolve_local_target`] before the caller commits to the
/// short-circuit.
enum LocalTarget {
    /// The workload's long-lived service instance, which serves the request on
    /// the instance it already keeps warm.
    Service(tokio::sync::mpsc::Sender<ServiceHttpJob>),
    /// The workload's registered component handle, from which a per-request
    /// instance is built.
    Component(Arc<ComponentHandle>),
}

const WORKLOAD_ID_HEADER: HeaderName = HeaderName::from_static("x-workload-id");

struct GatewayHeaders {
    names: Vec<HeaderName>,
    trusted: Box<dyn Fn(&IngressPeer) -> bool + Send + Sync>,
}

impl Default for GatewayHeaders {
    fn default() -> Self {
        Self {
            names: vec![WORKLOAD_ID_HEADER],
            trusted: Box::new(|peer| peer.client_certificate().is_some()),
        }
    }
}

impl GatewayHeaders {
    /// Strip protected headers unless `peer` is a trusted gateway. Returns
    /// whether they were stripped, so the caller filters trailers too.
    fn strip_untrusted(&self, peer: &IngressPeer, headers: &mut HeaderMap) -> bool {
        if (self.trusted)(peer) {
            return false;
        }
        self.strip(headers);
        true
    }

    fn strip(&self, headers: &mut HeaderMap) {
        for name in &self.names {
            headers.remove(name);
        }
    }
}

fn strip_ingress_trailer_frame(
    mut frame: hyper::body::Frame<bytes::Bytes>,
    gateway_headers: Option<&GatewayHeaders>,
) -> hyper::body::Frame<bytes::Bytes> {
    if let Some(trailers) = frame.trailers_mut() {
        if let Some(gateway_headers) = gateway_headers {
            gateway_headers.strip(trailers);
        }
        crate::host::ingress_identity::strip(trailers);
    }
    frame
}

/// Shape a guest's outgoing request as the callee would see it off the wire.
fn prepare_local_request(request: &mut hyper::Request<WasiBody>, gateway_headers: &GatewayHeaders) {
    request.extensions_mut().insert(Framing::Stream);
    // Mirror the wire: a network send would carry the request authority as its
    // `Host` header, and handlers routinely read it.
    if !request.headers().contains_key(hyper::header::HOST)
        && let Some(authority) = request.uri().authority()
        && let Ok(value) = hyper::header::HeaderValue::from_str(authority.as_str())
    {
        request.headers_mut().insert(hyper::header::HOST, value);
    }
    // Co-located callers cannot assert gateway or SPIFFE peer identity.
    gateway_headers.strip(request.headers_mut());
    crate::host::ingress_identity::strip(request.headers_mut());
}

/// Dispatch a locally routed request to `workload_id` through the destination
/// [`Ingress::resolve_local_target`] already picked for it.
async fn dispatch_local(
    workload_id: &str,
    mut request: hyper::Request<WasiBody>,
    target: LocalTarget,
    guest_meter: GuestMeter,
    gateway_headers: Arc<GatewayHeaders>,
) -> anyhow::Result<hyper::Response<WasiBody>> {
    prepare_local_request(&mut request, &gateway_headers);
    let completion = ResponseBodyCompletion::for_request(&request);
    let request = request.map(|body| {
        body.map_frame(move |frame| strip_ingress_trailer_frame(frame, Some(&gateway_headers)))
            .boxed_unsync()
    });

    let handle = match target {
        LocalTarget::Service(sender) => {
            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
            // The deadline is enforced out here, outside the service's store,
            // for the same reason `handle_http_request` enforces it out here: a
            // guest that never yields blocks every host future on its own
            // store, so only a waiter outside it can abandon the call.
            let call =
                DispatchedCall::new("HTTP (local, service)", crate::timeouts::http_response());
            let job = ServiceHttpJob {
                req: request,
                resp_tx,
                abandoned: call.flag(),
            };
            // The one window `resolve_local_target` cannot close: the service
            // can stop between being resolved and being sent to, and by now the
            // request body has been moved into the job, so there is no
            // falling back to the network with it.
            if sender.send(job).await.is_err() {
                anyhow::bail!("service HTTP instance for workload {workload_id} is not running");
            }
            return match call.await_head(resp_rx).await {
                Some((Ok(resp), watch)) => resp.map(|resp| watch_body(resp, watch, completion)),
                Some((Err(_), _)) => {
                    anyhow::bail!("service HTTP instance dropped the response")
                }
                None => anyhow::bail!("service HTTP instance produced no response"),
            };
        }
        LocalTarget::Component(handle) => handle,
    };
    let req_span = component_handler_span(
        handle.workload.name(),
        handle.workload.namespace(),
        handle.workload.id(),
    );
    invoke_component_handler(&handle, request, guest_meter)
        .instrument(req_span)
        .await
}

#[async_trait::async_trait]
impl<T: Router, O: OutgoingHandler> HostHandler for Ingress<T, O> {
    fn egress(&self) -> &dyn HostEgress {
        self
    }

    async fn inject_meters(&self, meters: &crate::observability::Meters) {
        *self.meters.write().await = meters.clone();
    }

    async fn start(&self) -> anyhow::Result<()> {
        let addr = self.addr;
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        let shutdown_tx_clone = self.shutdown_tx.clone();
        let workload_handles = self.workload_handles.clone();
        let service_handlers = self.service_handlers.clone();
        let tls = self.tls.clone();
        let gateway_headers = Arc::clone(&self.gateway_headers);
        let identity = Arc::clone(&self.identity);

        // Store the shutdown sender
        *shutdown_tx_clone.write().await = Some(shutdown_tx);

        let listener = self
            .listener
            .lock()
            .await
            .take()
            .context("HTTP server listener already consumed")?;
        let protocol = if self.tls.is_some() { "HTTPS" } else { "HTTP" };
        info!(addr = ?addr, protocol = protocol, "{protocol} server listening");
        // Start the HTTP server, any incoming requests call Host::handle and then it's routed
        // to the workload based on host header.
        let handler = self.router.clone();
        let guest_meter = self.meters.read().await.guest();
        let connections = self.connections.clone();
        let stopped = AcceptingGuard(connections.clone());
        tokio::spawn(async move {
            if let Err(e) = run_http_server(
                listener,
                handler,
                workload_handles,
                service_handlers,
                &mut shutdown_rx,
                tls,
                gateway_headers,
                identity,
                guest_meter,
                connections,
            )
            .await
            {
                error!(err = ?e, addr = ?addr, "HTTP server error");
            }
            drop(stopped);
        });
        Ok(())
    }

    /// Ends the accept loop, and lets go of the routing tables once the drain
    /// it starts has finished — not before, because connections already
    /// established are served from their own handles on those tables, and
    /// emptying them here would 404 every request still arriving over one.
    async fn stop(&self) -> anyhow::Result<()> {
        info!(addr = ?self.addr, "HTTP server stopping");
        // Scoped, so the release below is arranged without this guard held
        // across the locks it takes.
        let was_accepting = {
            let mut shutdown_guard = self.shutdown_tx.write().await;
            match shutdown_guard.take() {
                Some(tx) => {
                    let _ = tx.send(()).await;
                    true
                }
                None => false,
            }
        };
        // An ingress that never started has no drain to wait on, and waiting
        // would be forever: nothing will mark an accept loop stopped that never
        // ran.
        if was_accepting {
            self.release_when_drained();
        }
        Ok(())
    }

    async fn stopped(&self) {
        self.connections.stopped().await;
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    async fn on_workload_resolved(
        &self,
        resolved_handle: &ResolvedWorkload,
        component_id: &str,
    ) -> anyhow::Result<()> {
        self.router
            .on_workload_resolved(resolved_handle, component_id)
            .await?;
        let instance_pre = resolved_handle.instantiate_pre(component_id).await?;

        // Tell the egress transport how much concurrency this component
        // declared, before it serves anything: its outbound connection burst
        // scales with the calls it runs at once, and a pool built without
        // that sizes itself for a component running one call at a time.
        self.outgoing_handler.on_workload_bind(
            resolved_handle.id(),
            resolved_handle.call_concurrency(component_id).await,
        );

        // Only components that export wasi:http are routable HTTP entrypoints.
        // Anything else stays unregistered and routes to a 404.
        if crate::engine::exports_wasi_http(instance_pre.component()) {
            // Resolved before the write lock is taken: they await a read of the
            // component map, and holding the handles' writer across that stalls
            // every inbound request, which reads the same lock to route.
            let identity = resolved_handle.component_identity(component_id).await;
            let pool = resolved_handle
                .instance_pool_for_component(component_id)
                .await;
            let targets_p3 = crate::engine::targets_wasip3_http(instance_pre.component());
            // A wasip2 incoming-handler instance serves one request, so HTTP
            // never reuses one; asking for a pool there would otherwise look
            // like it worked while every request still paid for a cold store.
            // Rate-limited at `warn` across workloads, and logged at `debug`
            // when suppressed, so every workload that does this is named.
            if pool.is_some() && !targets_p3 {
                match P2_POOL_WARN.admit() {
                    Some(suppressed) => warn!(
                        workload_id = resolved_handle.id(),
                        component_id,
                        suppressed,
                        "poolSize is set on a wasip2 HTTP handler, which serves one request per \
                         instance: HTTP requests to it are not pooled. Build it for wasip3 to \
                         keep instances warm"
                    ),
                    None => debug!(
                        workload_id = resolved_handle.id(),
                        component_id,
                        "poolSize is set on a wasip2 HTTP handler, which serves one request per \
                         instance: HTTP requests to it are not pooled (warning rate-limited)"
                    ),
                }
            }
            let handle = ComponentHandle {
                workload: resolved_handle.clone(),
                targets_p3,
                instance_pre,
                component_id: component_id.to_string(),
                identity,
                pool,
            };
            let (key, handle) = (resolved_handle.id().to_string(), Arc::new(handle));
            // Bound, so a replaced handle drops after the lock is released.
            let replaced = self
                .workload_handles
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, handle);
            drop(replaced);
        }

        Ok(())
    }

    async fn on_workload_unbind(&self, workload_id: &str) -> anyhow::Result<()> {
        // A router that fails to forget the workload must not keep the rest of
        // its state alive too.
        let routed = self.router.on_workload_unbind(workload_id).await;

        // Bound, so the handle drops after the lock is released.
        let removed = self
            .workload_handles
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(workload_id);
        drop(removed);
        self.service_handlers.write().await.remove(workload_id);
        self.messaging_handlers.write().await.remove(workload_id);
        // Release pooled connections and their permits when the workload stops.
        self.outgoing_handler.on_workload_unbind(workload_id);

        routed
    }

    async fn on_service_http_resolved(
        &self,
        workload_id: &str,
        routes: &[IngressRoute],
        sender: tokio::sync::mpsc::Sender<ServiceHttpJob>,
    ) -> anyhow::Result<()> {
        self.router
            .on_service_http_resolved(workload_id, routes)
            .await?;
        // A re-resolve without an intervening unbind is expected: the trigger
        // service supervisor re-registers a fresh sender on every restart (see
        // `execute_trigger_service`) to swap in the new incarnation. Overwriting
        // is correct there — the replaced mapping belonged to the faulted
        // incarnation whose receiver is already dropped, so nothing live is
        // orphaned. Stop is the only path that unbinds.
        self.service_handlers
            .write()
            .await
            .insert(workload_id.to_string(), sender);
        Ok(())
    }

    async fn on_service_http_unbind(&self, workload_id: &str) -> anyhow::Result<()> {
        // Drop the router registration too, so a stopped service replica leaves
        // the hostname's replica set and stops being selected.
        let routed = self.router.on_workload_unbind(workload_id).await;
        self.service_handlers.write().await.remove(workload_id);
        routed
    }

    async fn on_trigger_service_messaging_resolved(
        &self,
        workload_id: &str,
        sender: tokio::sync::mpsc::Sender<MessagingJob>,
    ) -> anyhow::Result<()> {
        // As with the HTTP handler: a re-resolve without unbind is the expected
        // restart path (the supervisor swaps in the new incarnation's sender),
        // and the replaced mapping belonged to a faulted incarnation whose
        // receiver is already gone. Stop is the only path that unbinds.
        self.messaging_handlers
            .write()
            .await
            .insert(workload_id.to_string(), sender);
        Ok(())
    }

    async fn on_trigger_service_messaging_unbind(&self, workload_id: &str) -> anyhow::Result<()> {
        self.messaging_handlers.write().await.remove(workload_id);
        Ok(())
    }

    async fn deliver_trigger_service_message(
        &self,
        workload_id: &str,
        msg: BrokerMessage,
        attributes: std::sync::Arc<[opentelemetry::KeyValue]>,
    ) -> anyhow::Result<Result<(), String>> {
        let sender = self
            .messaging_handlers
            .read()
            .await
            .get(workload_id)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no messaging trigger service registered for workload {workload_id}"
                )
            })?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Deadline enforced here, outside the service's store, where a
        // non-yielding guest cannot block it (see `crate::engine::abandon`).
        let call = DispatchedCall::new("messaging (service)", crate::timeouts::messaging_deliver());
        sender
            .send(MessagingJob {
                msg,
                result_tx: tx,
                abandoned: call.flag(),
                attributes,
            })
            .await
            .map_err(|_| anyhow::anyhow!("trigger service messaging instance is not running"))?;
        call.await_reply(rx)
            .await
            .ok_or_else(|| anyhow::anyhow!("trigger service produced no message response in time"))?
            .map_err(|_| anyhow::anyhow!("trigger service dropped the message response"))
    }

    async fn has_trigger_service_messaging(&self, workload_id: &str) -> bool {
        self.messaging_handlers
            .read()
            .await
            .contains_key(workload_id)
    }
}

impl<T: Router, O: OutgoingHandler> HostEgress for Ingress<T, O> {
    fn install_egress_gate(&self, gate: crate::host::egress_policy::EgressAddressGate) {
        let _ = self.egress_gate.set(gate.clone());
        self.outgoing_handler.install_egress_gate(gate);
    }

    fn install_workload_credentials(
        &self,
        credentials: crate::host::workload_identity::WorkloadCredentials,
    ) {
        let _ = self.identity.set(credentials.clone());
        self.outgoing_handler
            .install_workload_credentials(credentials);
    }

    fn sends_brokered_requests(&self) -> bool {
        self.outgoing_handler.accepts_secrets()
    }

    fn allow_brokered_request(
        &self,
        caller: EgressCaller<'_>,
        call: BrokeredCall<'_>,
        request: &hyper::Request<WasiBody>,
    ) -> anyhow::Result<()> {
        self.router.allow_brokered_request(caller, call, request)
    }

    fn delegated_tls(
        &self,
        caller: EgressCaller<'_>,
        request: &hyper::Request<WasiBody>,
        allowed_hosts: &[AllowedHost],
    ) -> anyhow::Result<(
        crate::host::http_client::DestinationTls,
        crate::host::egress_policy::EgressAddressGate,
    )> {
        anyhow::ensure!(
            self.outgoing_handler.permits_delegated_transport(),
            "the outgoing handler does not permit delegated transports"
        );
        anyhow::ensure!(
            caller.component_id().is_some(),
            "delegation requires an attested component"
        );
        anyhow::ensure!(
            !carries_placeholder(request),
            "delegated egress cannot resolve secret placeholders"
        );
        let uri = request.uri();
        let is_https = uri
            .scheme_str()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"));
        anyhow::ensure!(is_https, "delegated egress requires HTTPS");
        anyhow::ensure!(
            uri.authority()
                .is_some_and(|authority| !authority.as_str().contains('@')),
            "delegated authorities cannot contain userinfo"
        );
        self.router
            .allow_outgoing_request(caller.workload_id(), request, None, allowed_hosts)?;
        let host = uri.host().context("delegated endpoint has no host")?;
        let port = uri.port_u16().unwrap_or(443);
        if crate::host::http_client::http_loopback_addrs(host, port).is_some() {
            anyhow::ensure!(
                allowed_hosts
                    .iter()
                    .any(|entry| entry.grants_http_loopback(uri)),
                "the caller does not grant HTTP loopback"
            );
        }
        let credentials = self
            .identity
            .get()
            .context("the host has no workload identity provider")?;
        anyhow::ensure!(
            credentials.grants_mtls_destination(caller.workload_id(), host, port),
            "the caller has no mTLS grant for this endpoint"
        );
        let tls = credentials
            .tls_resolver(Arc::new(
                crate::host::http_client::default_client_tls_config(),
            ))
            .destination_tls(caller.workload_id(), host, port)
            .context("the caller's identity is unavailable")?;
        let gate = self
            .egress_gate
            .get()
            .context("the host egress gate is unavailable")?;
        Ok((tls, gate.clone()))
    }

    fn set_caller_tls(
        &self,
        caller: &str,
        policy: Option<Arc<dyn crate::host::http_client::CallerTlsPolicy>>,
    ) -> anyhow::Result<()> {
        self.outgoing_handler
            .set_caller_tls(caller, policy.clone())?;
        let mut policies = self
            .caller_tls
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match policy {
            Some(policy) => {
                policies.insert(Arc::from(caller), policy);
            }
            None => {
                policies.remove(caller);
            }
        }
        Ok(())
    }

    fn never_presents_client_identity(&self) -> bool {
        self.outgoing_handler.never_presents_client_identity()
    }

    fn outgoing_request(
        &self,
        workload_id: &str,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        allowed_hosts: &[AllowedHost],
    ) -> SendFuture {
        let caller = EgressCaller::new(workload_id, "", None, None);
        // Without an attested caller there is no one to decide secrets for.
        if carries_placeholder(&request) {
            warn!(
                workload_id,
                "outgoing request denied: placeholder sent without a caller"
            );
            self.router.on_secret_use(&SecretUse::new(
                caller,
                None,
                request.method(),
                audit_authority(request.uri()),
                request.uri().path(),
                Err(&CredentialError::Undecided),
            ));
            return deny_request(request);
        }
        self.outgoing_request_from(caller, request, options, fut, allowed_hosts)
    }

    fn outgoing_request_from(
        &self,
        caller: EgressCaller<'_>,
        mut request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: RequestIoFuture,
        allowed_hosts: &[AllowedHost],
    ) -> SendFuture {
        let workload_id = caller.workload_id();
        let component_id = caller.component_id().unwrap_or_default();
        let span = outbound_client_span(request.method(), request.uri());
        let brokered = request.extensions().get::<BrokeredRequest>().is_some();
        // Check even an already-connected pool entry against the host's
        // loopback enablement and current port reservations.
        if let Some(host) = request.uri().host()
            && let Some(addrs) = crate::host::http_client::http_loopback_addrs(
                host,
                request.uri().port_u16().unwrap_or_else(|| {
                    crate::host::allowed_hosts::default_port(
                        request.uri().scheme_str().unwrap_or("http"),
                    )
                    .unwrap_or(80)
                }),
            )
        {
            // A broker binding grants an HTTPS authority, never the host's
            // loopback interface. Report the same address denial as the dialer.
            if brokered {
                return refuse_request(request, wasmtime_wasi_http::Error::DestinationIpProhibited);
            }
            if !allowed_hosts
                .iter()
                .any(|entry| entry.grants_http_loopback(request.uri()))
            {
                return deny_request(request);
            }
            if let Some(gate) = self.egress_gate.get()
                && addrs
                    .iter()
                    .any(|addr| gate.check_host_loopback(*addr).is_err())
            {
                return deny_request(request);
            }
        }
        let inner: SendFuture = if brokered {
            if self.outgoing_handler.accepts_secrets() {
                let tls = self.resolve_destination_tls(workload_id, request.uri());
                if matches!(tls, crate::host::http_client::TlsSelection::Refused(_)) {
                    warn!(
                        workload_id = %crate::host::http_client::display_caller_id(workload_id),
                        component_id,
                        "brokered request refused by the caller's TLS policy"
                    );
                    deny_request(request)
                } else {
                    match self.credential_grpc_transport(workload_id, &request, Some(&tls)) {
                        Ok(transport) => self.send_over_network(
                            workload_id,
                            request,
                            options,
                            fut,
                            transport,
                            Some(tls),
                        ),
                        Err(_) => deny_request(request),
                    }
                }
            } else {
                warn!(
                    workload_id = %crate::host::http_client::display_caller_id(workload_id),
                    component_id,
                    "brokered request refused: the outgoing handler does not accept secrets"
                );
                deny_request(request)
            }
        } else if let Err(e) =
            self.router
                .allow_outgoing_request(workload_id, &request, options, allowed_hosts)
        {
            warn!(
                workload_id = %crate::host::http_client::display_caller_id(workload_id),
                err = %e,
                "outgoing request denied by allowed_hosts policy"
            );
            deny_request(request)
        } else {
            let tls = self.resolve_destination_tls(workload_id, request.uri());
            let mut secret_grpc = None;
            let substituted = if !carries_placeholder(&request) {
                Some(Substituted::default())
            } else {
                let decided = if matches!(tls, crate::host::http_client::TlsSelection::Refused(_)) {
                    Err(CredentialError::TlsRefused)
                } else if self.outgoing_handler.accepts_secrets() {
                    self.router
                        .egress_secrets_for(caller)
                        .and_then(|secrets| Ok((secrets, self.router.egress_signers_for(caller)?)))
                        .map_err(|_| CredentialError::Undecided)
                } else {
                    Err(CredentialError::Unsupported)
                };
                // Signed last, so the signature covers the values that go out.
                let result = decided
                    .map_err(Refused::from)
                    .and_then(|(secrets, signers)| {
                        substitute_and_sign(
                            &mut request,
                            &secrets,
                            &signers,
                            std::time::SystemTime::now(),
                        )
                    })
                    .and_then(|done| {
                        if !done.used.is_empty() {
                            secret_grpc =
                                self.credential_grpc_transport(workload_id, &request, Some(&tls))?;
                        }
                        Ok(done)
                    });
                let authority = audit_authority(request.uri());
                let event = |placeholder, outcome| {
                    SecretUse::new(
                        caller,
                        placeholder,
                        request.method(),
                        authority,
                        request.uri().path(),
                        outcome,
                    )
                };
                match &result {
                    Ok(done) => {
                        for placeholder in &done.used {
                            self.router.on_secret_use(&event(Some(placeholder), Ok(())));
                        }
                    }
                    Err(refused) => {
                        warn!(
                            workload_id = %crate::host::http_client::display_caller_id(workload_id),
                            component_id,
                            authority,
                            err = %refused.error,
                            "outgoing request denied: secret not substituted"
                        );
                        self.router.on_secret_use(&event(
                            refused.placeholder.as_deref(),
                            Err(&refused.error),
                        ));
                    }
                }
                result.ok()
            };
            match substituted {
                None => deny_request(request),
                // A co-located workload can claim any name as a local route,
                // so a request carrying a secret must not be offered one.
                Some(done) if !done.used.is_empty() => {
                    let send = Box::into_pin(self.send_over_network(
                        workload_id,
                        request,
                        options,
                        fut,
                        secret_grpc,
                        Some(tls),
                    ));
                    Box::new(async move {
                        let (mut response, io) = send.await?;
                        let done = Arc::new(done);
                        done.revert(response.headers_mut());
                        let reverting = Arc::clone(&done);
                        let response = response.map(|body| {
                            body.map_frame(move |frame| match frame.into_trailers() {
                                Ok(mut trailers) => {
                                    reverting.revert(&mut trailers);
                                    hyper::body::Frame::trailers(trailers)
                                }
                                Err(frame) => frame,
                            })
                        });
                        Ok((scrub_signed_response(response, done), io))
                    })
                }
                Some(_) => {
                    use crate::host::http_client::TlsSelection;
                    let local = if is_grpc_request(&request)
                        || matches!(
                            tls,
                            TlsSelection::Selected { .. } | TlsSelection::Refused(_)
                        ) {
                        None
                    } else {
                        self.local_destination(workload_id, request.uri())
                    };
                    match local {
                        Some((target, destination)) => {
                            // Same-host short-circuit: dispatch to a co-located workload's
                            // incoming path in-memory. gRPC always egresses over the network,
                            // and this runs after `allowed_hosts` so the short-circuit never
                            // widens a workload's egress policy. `fut`, the guest's
                            // response-consumption outcome, is dropped here as wasmtime's
                            // default sender drops it.
                            debug!(workload_id, target, uri = %request.uri(), "routing outgoing request to co-located workload");
                            span.record("wasmcloud.http.route", "local");
                            self.send_local_request(
                                workload_id,
                                target,
                                destination,
                                request,
                                options,
                            )
                        }
                        None => self.send_over_network(
                            workload_id,
                            request,
                            options,
                            fut,
                            None,
                            Some(tls),
                        ),
                    }
                }
            }
        };
        // Instrument the whole send so the span is current while the response
        // is awaited; `record_outbound_status` then lands on this span.
        Box::new(
            async move {
                let result = Box::into_pin(inner).await;
                match &result {
                    Ok((resp, _)) => {
                        record_outbound_status(resp.status());
                        // No-op unless the response carries a `grpc-status` header.
                        record_grpc_status(resp.headers());
                    }
                    // Covers allowed-hosts denials and transport failures.
                    Err(_) => record_outbound_error(),
                }
                result
            }
            .instrument(span),
        )
    }
}

/// How often a saturated ingress says so. Reporting each shed connection would
/// make the log the load problem.
const SHED_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// How long a peer has to finish a TLS handshake before its connection slot is
/// taken back.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an accepted connection has to produce its first request.
///
/// Generous, because it also covers a client that connects ahead of the traffic
/// it is about to send. What it is not is unbounded, which is what deciding a
/// connection's protocol otherwise is.
const FIRST_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Free connections a saturated host has to get back before it claims capacity
/// again, as a percentage of its ceiling.
///
/// Only the recovery side is a chosen number. What takes a host out of the
/// Service is having no room at all, which needs no threshold and cannot fire
/// on a host that is merely busy. This decides how much room is enough to stop
/// it returning into the same wall, so getting it wrong costs a saturated host
/// a little longer out of rotation and nothing else.
const READY_RECOVER_PERCENT: usize = 10;

/// The ingress connection ceiling, the permits enforcing it, and the counter
/// reporting it.
///
/// Together rather than separately because a refusal has to be counted where it
/// is decided: the accept loop is the only place that knows a connection was
/// offered and turned away.
#[derive(Clone)]
pub struct ConnectionLimit {
    max: usize,
    permits: Arc<Semaphore>,
    /// Set when the accept loop returns. A ceiling with every permit free is
    /// indistinguishable from a listener that stopped accepting, and the second
    /// is the more urgent of the two.
    ///
    /// A watch rather than a flag because both questions get asked: `/readyz`
    /// polls it per probe, and [`Self::stopped`] waits on it so the host can
    /// act on an accept loop that ended without being asked to.
    stopped: Arc<tokio::sync::watch::Sender<bool>>,
    /// Which side of the hysteresis below readiness is currently on. Shared,
    /// because the probe handler and the accept loop hold separate clones of
    /// the same limit.
    has_headroom: Arc<AtomicBool>,
    offered: opentelemetry::metrics::Counter<u64>,
    /// Built once. `error.type` marks the refusals inside the one series, so a
    /// shed rate is a filter on it rather than a second counter to keep in step.
    shed: Arc<[KeyValue]>,
}

impl ConnectionLimit {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            permits: Arc::new(Semaphore::new(max)),
            stopped: Arc::new(tokio::sync::watch::Sender::new(false)),
            has_headroom: Arc::new(AtomicBool::new(true)),
            offered: opentelemetry::global::meter("wash-runtime")
                .u64_counter("http.ingress.connections")
                .with_description(
                    "Connections offered to the host's HTTP ingress, whether held or shed",
                )
                .build(),
            shed: Arc::from(vec![KeyValue::new(ERROR_TYPE, "no_capacity")]),
        }
    }

    /// Record that the accept loop is no longer running.
    fn stopped_accepting(&self) {
        self.stopped.send_replace(true);
    }

    /// Whether the accept loop is still running.
    ///
    /// An embedder that runs no probe listener reads this — or waits on
    /// [`Self::stopped`] — to learn what the host otherwise only logs.
    pub fn accepting(&self) -> bool {
        !*self.stopped.borrow()
    }

    /// Resolves once the accept loop has stopped, immediately if it already
    /// has.
    ///
    /// The loop is spawned detached and nothing restarts it, so this resolving
    /// means the host will serve no more HTTP for as long as it runs. See
    /// [`crate::host::http::HostHandler::stopped`], which is how that reaches
    /// the host.
    pub async fn stopped(&self) {
        let mut stopped = self.stopped.subscribe();
        // `Err` is the sender dropped, which cannot happen through a `&self`
        // holding it — and would mean the same thing if it could.
        let _ = stopped.wait_for(|stopped| *stopped).await;
    }

    /// Resolves once the accept loop has stopped *and* every connection it
    /// accepted has finished — the end of a drain, not the start of one.
    ///
    /// [`Self::stopped`] is weaker: connections are served by tasks outliving
    /// the loop, each holding the permit [`Self::take`] gave it, so holding
    /// every permit at once is what says none of them is still serving.
    pub async fn drained(&self) {
        self.stopped().await;
        let all = u32::try_from(self.max).unwrap_or(u32::MAX);
        // `Err` is a closed semaphore, which this never closes; either way
        // there is nothing left to wait for.
        let _ = self.permits.acquire_many(all).await;
    }

    /// Take a slot for an accepted connection, or `None` at the ceiling.
    ///
    /// Counted either way, with no attribute naming who was refused: a
    /// connection is turned away before its first request names a workload.
    fn take(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        match Arc::clone(&self.permits).try_acquire_owned() {
            Ok(permit) => {
                self.offered.add(1, &[]);
                Some(permit)
            }
            Err(_) => {
                self.offered.add(1, &self.shed);
                None
            }
        }
    }
}

impl std::fmt::Debug for ConnectionLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionLimit")
            .field("max", &self.max)
            .field("available", &self.permits.available_permits())
            .finish()
    }
}

/// A full ingress is a reason to stop being sent work, and not a reason to be
/// restarted.
///
/// Shedding keeps the host reachable, which means it keeps passing a TCP probe
/// — so without this its endpoint stays in the Service and traffic keeps
/// arriving for it to refuse. Readiness is what moves that traffic to a replica
/// with capacity.
impl crate::host::probes::ReadinessCheck for ConnectionLimit {
    fn name(&self) -> &'static str {
        if self.accepting() {
            "http_ingress_saturated"
        } else {
            "http_ingress_stopped"
        }
    }

    /// Not-ready means this host has no room, not that it is busy.
    ///
    /// A threshold on utilisation would take a healthy host out of the Service:
    /// a ceiling of 256 and a tenth-free mark pulls it at 231 connections while
    /// it is still serving every one of them, and replicas at similar load
    /// cross it together. So the departure is absolute — no permits left, which
    /// is the host actually turning connections away.
    ///
    /// Recovery is the part that needs a margin. Returning on a single freed
    /// permit puts a saturated host back a probe before it is full again, so it
    /// waits for [`READY_RECOVER_PERCENT`] of its ceiling to come back.
    fn ready(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.accepting() {
            return false;
        }
        // Never above the ceiling, so a host too small for the percentage still
        // has a reachable recovery mark.
        let recover = (self.max * READY_RECOVER_PERCENT / 100)
            .max(1)
            .min(self.max);
        let free = self.permits.available_permits();
        let ready = if self.has_headroom.load(Relaxed) {
            free > 0
        } else {
            free >= recover
        };
        self.has_headroom.store(ready, Relaxed);
        ready
    }

    /// Saturation passes; an accept loop that has ended does not.
    ///
    /// Nothing brings the loop back without a restart, and readiness alone does
    /// not remove this host from anything that places work: the scheduler reads
    /// the Host CR's heartbeat-driven condition, which a host with a dead
    /// listener goes on satisfying. Left to readiness, it keeps being given
    /// workloads that report Ready and are unreachable.
    fn unrecoverable(&self) -> bool {
        !self.accepting()
    }
}

/// Marks [`ConnectionLimit`] stopped however the accept loop ends.
///
/// A guard rather than a statement after the await: a panicking task unwinds
/// past the statement, leaving readiness reporting a healthy idle host.
struct AcceptingGuard(ConnectionLimit);

impl Drop for AcceptingGuard {
    fn drop(&mut self) {
        self.0.stopped_accepting();
    }
}

/// Configure a freshly accepted connection before it is served.
///
/// Disables Nagle's algorithm. Responses are written as a head segment followed
/// by body frames streamed from the guest (see [`crate::host::http_p3`]); with
/// Nagle on, the small body segment is held until the client ACKs the head, and
/// the client's delayed ACK adds a ~40ms stall to every request (write-write-read
/// deadlock). `wasmtime serve` sets `TCP_NODELAY` for the same reason.
fn prepare_accepted_conn(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        warn!(err = ?e, "failed to set TCP_NODELAY on accepted connection");
    }
}

/// HTTP server implementation that routes to workload components
#[allow(clippy::too_many_arguments)]
async fn run_http_server<T: Router>(
    listener: TcpListener,
    handler: Arc<T>,
    workload_handles: WorkloadHandles,
    service_handlers: ServiceHandlers,
    shutdown_rx: &mut mpsc::Receiver<()>,
    tls: Option<Arc<IngressTls>>,
    gateway_headers: Arc<GatewayHeaders>,
    identity: crate::host::ingress_identity::IdentitySlot,
    guest_meter: GuestMeter,
    connections: ConnectionLimit,
) -> anyhow::Result<()> {
    let mut backoff = crate::host::accept::AcceptBackoff::default();
    let mut shed = 0u64;
    let mut shed_reported: Option<std::time::Instant> = None;
    loop {
        // Taken before the select rather than inside it, so the pause races the
        // shutdown branch instead of needing a second copy of it.
        let pause = backoff.pause();
        tokio::select! {
            // Handle shutdown signal
            _ = shutdown_rx.recv() => {
                info!("HTTP server received shutdown signal");
                break;
            }
            // Accept new connections
            result = async {
                if let Some(pause) = pause {
                    tokio::time::sleep(pause).await;
                }
                listener.accept().await
            } => {
                match result {
                    Ok((client, client_addr)) => {
                        // A connection there is no descriptor budget to hold is
                        // closed now, while closing it is cheap. Holding it
                        // instead is what exhausts the process's descriptors,
                        // and a host that cannot accept is a host nothing can
                        // reach — including its own liveness probe.
                        let Some(slot) = connections.take() else {
                            shed += 1;
                            if shed_reported.is_none_or(|at| at.elapsed() >= SHED_LOG_INTERVAL) {
                                warn!(
                                    max_connections = connections.max, shed,
                                    "HTTP ingress is at its connection ceiling; shedding new connections"
                                );
                                shed_reported = Some(std::time::Instant::now());
                                shed = 0;
                            }
                            drop(client);
                            continue;
                        };

                        debug!(addr = ?client_addr, "new HTTP client connection");

                        prepare_accepted_conn(&client);

                        let handles_clone = workload_handles.clone();
                        let service_handlers_clone = service_handlers.clone();
                        let tls_connection = tls.as_ref().map(|tls| (tls.connection(), tls.requires_client_certificate()));
                        let trust_revoked = tls_connection.as_ref()
                            .map(|((_, revoked), _)| revoked.clone())
                            .unwrap_or_default();
                        let handler_clone = handler.clone();
                        let guest_meter = guest_meter.clone();
                        let gateway_headers = Arc::clone(&gateway_headers);
                        let identity = Arc::clone(&identity);
                        // Filled in once the handshake is done, before any
                        // request is read.
                        let connection: Arc<OnceLock<Arc<crate::host::ingress_identity::IngressConnection>>> =
                            Arc::default();
                        let served_connection = Arc::clone(&connection);
                        // What a guest is told it was reached over: this
                        // listener's own scheme, not a header a client can set.
                        let client_scheme = if tls_connection.is_some() {
                            hyper::http::uri::Scheme::HTTPS
                        } else {
                            hyper::http::uri::Scheme::HTTP
                        };
                        tokio::spawn(async move {
                            // Held for the connection's life: its descriptor is
                            // only given back once hyper is done with it.
                            let _slot = slot;
                            let requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let first_request = Arc::clone(&requested);
                            // Built once the peer is known, which for TLS is
                            // after the handshake. Every request carries it, so
                            // a router can tell an authenticated caller apart.
                            let service = move |peer: IngressPeer| hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                                let strip_gateway_trailers = gateway_headers
                                    .strip_untrusted(&peer, req.headers_mut())
                                    .then(|| Arc::clone(&gateway_headers));
                                req.extensions_mut().insert(peer.clone());
                                first_request.store(true, std::sync::atomic::Ordering::Relaxed);
                                let handles = handles_clone.clone();
                                let service_handlers = service_handlers_clone.clone();
                                let handler = handler_clone.clone();
                                let guest_meter = guest_meter.clone();
                                let scheme = client_scheme.clone();
                                let connection = served_connection.get().cloned();
                                async move {
                                    let extractor = opentelemetry_http::HeaderExtractor(req.headers());
                                    let remote_context =
                                        opentelemetry::global::get_text_map_propagator(|propagator| propagator.extract(&extractor));

                                    // Defer `#[instrument]` until the propagated parent is active.
                                    async move {
                                        handle_http_request(handler, req, scheme, handles, service_handlers, guest_meter, connection, strip_gateway_trailers).await
                                    }
                                    .with_context(remote_context)
                                    .await
                                }
                            });

                            let mut builder = auto::Builder::new(TokioExecutor::new());
                            // Arms hyper's own header-read timeout, which
                            // bounds a peer dribbling headers once its protocol
                            // is known. Deciding that protocol is bounded
                            // separately, below.
                            builder
                                .http1()
                                .timer(TokioTimer::new())
                                .keep_alive(true);
                            builder
                                .http2()
                                .timer(TokioTimer::new())
                                .keep_alive_interval(Some(Duration::from_secs(20)));

                            let serve = async {
                            if let Some(((acceptor, _), require_listener_ca)) = tls_connection {
                                // Handle HTTPS connection. Bounded, because a
                                // handshake nobody finishes holds a connection
                                // slot that no request will ever release.
                                let handshake = tokio::time::timeout(
                                    TLS_HANDSHAKE_TIMEOUT,
                                    crate::host::ingress_identity::accept(&acceptor, require_listener_ca, &identity, client),
                                );
                                match handshake.await {
                                    Err(_) => {
                                        warn!(addr = ?client_addr, "TLS handshake timed out");
                                        Ok(())
                                    }
                                    Ok(Ok((tls_stream, established))) => {
                                        if let Some(established) = established {
                                            let _ = connection.set(established);
                                        }
                                        let peer = IngressPeer::new(
                                            client_addr,
                                            tls_stream.get_ref().1.peer_certificates().filter(|_| require_listener_ca).and_then(|chain| chain.first()),
                                        );
                                        builder
                                            .serve_connection_with_upgrades(TokioIo::new(tls_stream), service(peer))
                                            .await
                                    }
                                    Ok(Err(e)) => {
                                        // A peer's failure, not the host's: with a
                                        // CA configured, any client without a
                                        // valid certificate ends up here.
                                        debug!(addr = ?client_addr, err = ?e, "TLS handshake failed");
                                        Ok(())
                                    }
                                }
                            } else {
                                // Handle HTTP/h2c connection
                                builder
                                    .serve_connection_with_upgrades(TokioIo::new(client), service(IngressPeer::new(client_addr, None)))
                                    .await
                            }
                            };

                            // A connection earns its slot by asking for
                            // something: sniffing its protocol is bounded by
                            // nothing, so a peer sending half an HTTP/2 preface
                            // would hold one forever.
                            let mut serve = std::pin::pin!(serve);
                            let mut deadline = std::pin::pin!(tokio::time::sleep(FIRST_REQUEST_TIMEOUT));
                            let mut expired = false;
                            let result = loop {
                                tokio::select! {
                                    // Biased, so the connection is always polled
                                    // before the deadline is acted on. `requested`
                                    // is set from inside the service, which only
                                    // runs while `serve` is being polled — with
                                    // the arms chosen at random, a request that
                                    // arrived in the same instant the deadline
                                    // fired had not been seen yet, and the
                                    // connection was dropped with that request
                                    // unanswered and unread. Polling first is what
                                    // makes "sent no request" mean it.
                                    biased;
                                    () = trust_revoked.cancelled() => {
                                        debug!(addr = ?client_addr, "closing a connection after ingress client trust changed");
                                        return;
                                    }
                                    result = &mut serve => break result,
                                    () = &mut deadline, if !expired => {
                                        expired = true;
                                        if !requested.load(std::sync::atomic::Ordering::Relaxed) {
                                            debug!(addr = ?client_addr, "closing a connection that sent no request");
                                            return;
                                        }
                                    }
                                }
                            };

                            if let Err(e) = result {
                                // A timeout is the peer not sending, which is
                                // what the deadline above closes connections
                                // for. Both bound that same condition, so
                                // whichever fires first decides nothing about
                                // what happened — and `ERROR` here would put a
                                // probe, a port scan or a forwarded port whose
                                // far end went away beside real serving
                                // failures, in the one place an operator looks
                                // for them.
                                if ended_in_timeout(&*e) {
                                    debug!(addr = ?client_addr, err = ?e, "closing a connection that sent no request");
                                } else {
                                    error!(addr = ?client_addr, err = ?e, "error serving HTTP client");
                                }
                            }
                        });
                    }
                    Err(e) => {
                        if backoff.failed(&e) {
                            error!(err = ?e, failures = backoff.failures(), "HTTP ingress cannot accept connections");
                        } else {
                            debug!(err = ?e, "failed to accept HTTP connection");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

/// Whether a served connection ended because the peer stopped sending.
///
/// The connection future is boxed by the protocol-detecting builder, so the
/// hyper error carrying that answer can be at any depth of the chain.
fn ended_in_timeout(e: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(hyper) = e.downcast_ref::<hyper::Error>() {
        return hyper.is_timeout();
    }
    e.source().is_some_and(ended_in_timeout)
}

/// How often each per-request ingress warning may be logged.
const INGRESS_WARN_INTERVAL: Duration = Duration::from_secs(10);
static INVALID_AUTHORITY_WARN: RateLimitedWarn = RateLimitedWarn::new(INGRESS_WARN_INTERVAL);
static PLACEHOLDER_INBOUND_WARN: RateLimitedWarn = RateLimitedWarn::new(INGRESS_WARN_INTERVAL);
static ROUTE_FAILURE_WARN: RateLimitedWarn = RateLimitedWarn::new(INGRESS_WARN_INTERVAL);
/// `poolSize` on a wasip2 HTTP handler at `warn`, once per interval however
/// many bind; the rest are logged at `debug`.
static P2_POOL_WARN: RateLimitedWarn = RateLimitedWarn::new(INGRESS_WARN_INTERVAL);
static UNBOUND_HOST_WARN: RateLimitedWarn = RateLimitedWarn::new(INGRESS_WARN_INTERVAL);

/// Build an error response with the given status code.
/// Building HTTP responses with valid status codes is infallible.
#[allow(clippy::expect_used)]
fn error_response(status: u16) -> hyper::Response<WasiBody> {
    hyper::Response::builder()
        .status(status)
        .body(WasiBody::default())
        .expect("building HTTP response with valid status code should never fail")
}

/// Handle individual HTTP requests by looking up workload and invoking component
///
/// HTTP request attributes are emitted under both the current-stable OTel HTTP
/// semconv names (`http.request.method`, `url.path`, `server.address`,
/// `server.port`) and the legacy names (`http.method`, `http.uri`, `http.host`)
/// so dashboards built against either convention resolve. `server.address` holds
/// the host without its port; the port is recorded separately as `server.port`
/// when the `Host` header carries one. In addition:
/// - `http.response.status_code` is recorded before returning so span-metrics
///   collectors can break down requests by 2xx/4xx/5xx.
/// - `otel.status_code` is set to `ERROR` for 5xx; 4xx stays UNSET per semconv.
#[allow(clippy::too_many_arguments)]
#[instrument(skip_all, fields(
    // There are no path-based route templates, so the OTel HTTP server span
    // name falls back to the request method. Keep the static tracing name for
    // human-readable runtime logs while overriding the exported span name.
    otel.name = %req.method(),
    otel.kind = "server",
    // Legacy (pre-semconv) attribute names retained so dashboards built against
    // them keep resolving.
    http.method = %req.method(),
    http.uri = %req.uri(),
    http.host = %host_header(&req),
    // Current OTel HTTP semantic conventions, referenced via the
    // `opentelemetry-semantic-conventions` constants (tracing's `{expr}` field
    // syntax resolves the constant to its attribute name at compile time).
    { HTTP_REQUEST_METHOD } = %req.method(),
    { URL_PATH } = %req.uri().path(),
    { SERVER_ADDRESS } = split_host_port(host_header(&req)).0,
    { SERVER_PORT } = tracing::field::Empty,
    { HTTP_RESPONSE_STATUS_CODE } = tracing::field::Empty,
    // Recorded once the response body has been fully streamed (see `MeteredBody`).
    { HTTP_RESPONSE_BODY_SIZE } = tracing::field::Empty,
    { OTEL_STATUS_CODE } = tracing::field::Empty,
))]
async fn handle_http_request<T: Router>(
    handler: Arc<T>,
    mut req: hyper::Request<hyper::body::Incoming>,
    scheme: hyper::http::uri::Scheme,
    workload_handles: WorkloadHandles,
    service_handlers: ServiceHandlers,
    guest_meter: GuestMeter,
    connection: Option<Arc<crate::host::ingress_identity::IngressConnection>>,
    strip_gateway_trailers: Option<Arc<GatewayHeaders>>,
) -> Result<hyper::Response<WasiBody>, hyper::Error> {
    let framing = Framing::for_network(req.version());
    req.extensions_mut().insert(framing);
    let completion = ResponseBodyCompletion::for_request(&req);
    // Every guest reads its scheme and authority off the URI, so they are put
    // there once, here, from this listener rather than from any header.
    if !normalize_ingress_uri(&mut req, &scheme) {
        let host = host_header(&req);
        match INVALID_AUTHORITY_WARN.admit() {
            Some(suppressed) => warn!(
                host,
                suppressed, "rejecting a request whose Host is not a valid authority"
            ),
            None => debug!(
                host,
                "rejecting a request whose Host is not a valid authority"
            ),
        }
        let resp = error_response(400);
        record_response_status(&resp);
        return Ok(resp);
    }
    if carries_placeholder(&req) {
        match PLACEHOLDER_INBOUND_WARN.admit() {
            Some(suppressed) => warn!(
                suppressed,
                "rejecting an inbound request that carries an egress placeholder"
            ),
            None => debug!("rejecting an inbound request that carries an egress placeholder"),
        }
        let resp = error_response(400);
        record_response_status(&resp);
        return Ok(resp);
    }
    crate::host::ingress_identity::strip(req.headers_mut());
    let method = req.method().clone();
    let uri = req.uri().clone();

    // server.port is recorded separately from server.address per the OTel HTTP
    // semconv; only set it when the Host header actually carries a port.
    if let Some(port) = split_host_port(host_header(&req)).1 {
        tracing::Span::current().record(SERVER_PORT, port);
    }

    let workload_id = match handler.route_incoming_request(&req) {
        Ok(id) => id,
        Err(e) => {
            match ROUTE_FAILURE_WARN.admit() {
                Some(suppressed) => {
                    warn!(err = %e, suppressed, "failed to route incoming request")
                }
                None => debug!(err = %e, "failed to route incoming request"),
            }
            let resp = error_response(e.status());
            record_response_status(&resp);
            return Ok(resp);
        }
    };

    if let Some(connection) = &connection
        && let Err(status) =
            crate::host::ingress_identity::admit(connection, &workload_id, req.headers_mut())
    {
        debug!(host = %workload_id, "refusing a request routed away from the identity that served its connection");
        let resp = error_response(status);
        record_response_status(&resp);
        return Ok(resp);
    }

    debug!(
        method = %method,
        uri = %uri,
        host = %workload_id,
        "HTTP request received"
    );

    // Box the network body into the shared body type so the service channel
    // and per-request invoke path accept both network ingress and locally
    // routed requests (see `dispatch_local`).
    let req = req.map(|body| {
        body.map_err(wasmtime_wasi_http::Error::from)
            .map_frame(move |frame| {
                strip_ingress_trailer_frame(frame, strip_gateway_trailers.as_deref())
            })
            .boxed_unsync()
    });

    // If this workload's long-lived service serves HTTP, deliver the request to
    // it (preserving its in-memory state) instead of the per-request path.
    let service_sender = service_handlers.read().await.get(&workload_id).cloned();
    if let Some(sender) = service_sender {
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        // The deadline is enforced here, outside the service's store: a guest
        // that never yields blocks every host future on its own store, so only
        // a waiter out here can abandon the call (see `crate::engine::abandon`).
        let call = DispatchedCall::new("HTTP (service)", crate::timeouts::http_response());
        let job = ServiceHttpJob {
            req,
            resp_tx,
            abandoned: call.flag(),
        };
        let response = if sender.send(job).await.is_err() {
            error!(host = %workload_id, "service HTTP instance is not running");
            error_response(503)
        } else {
            match call.await_head(resp_rx).await {
                Some((Ok(Ok(resp)), watch)) => watch_body(resp, watch, completion),
                Some((Ok(Err(e)), _)) => {
                    error!(err = ?e, "service HTTP handler failed");
                    error_response(500)
                }
                Some((Err(_), _)) => {
                    error!("service HTTP instance dropped the response");
                    error_response(500)
                }
                None => {
                    error!("service HTTP instance produced no response");
                    error_response(500)
                }
            }
        };
        record_response_status(&response);
        return Ok(response);
    }

    // NOTE(lxf): Separate HTTP / GRPC handling

    // Look up workload handle for this host, with wildcard fallback
    debug!(host = %workload_id, "looking up workload handle for host header");
    let workload_handle = workload_handles
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&workload_id)
        .cloned();

    let response = match workload_handle {
        Some(handle) => {
            let req_span = component_handler_span(
                handle.workload.name(),
                handle.workload.namespace(),
                handle.workload.id(),
            );
            match invoke_component_handler(&handle, req, guest_meter)
                .instrument(req_span)
                .await
            {
                Ok(resp) => resp,
                Err(e) => {
                    error!(err = ?e, "failed to invoke component");
                    error_response(500)
                }
            }
        }
        None => {
            match UNBOUND_HOST_WARN.admit() {
                Some(suppressed) => warn!(
                    host = %workload_id,
                    suppressed,
                    "No workload bound to host header or wildcard '*'"
                ),
                None => debug!(
                    host = %workload_id,
                    "No workload bound to host header or wildcard '*'"
                ),
            }
            error_response(404)
        }
    };

    record_response_status(&response);
    // Carry the current span on the response body so `http.response.body.size`
    // is recorded once the HTTP server finishes streaming the body. That
    // happens after this handler future — and its `#[instrument]` span — has
    // returned, so the body wrapper keeps a span handle alive to land the
    // attribute before the span closes.
    let response =
        response.map(|body| MeteredBody::new(body, tracing::Span::current()).boxed_unsync());
    Ok(response)
}

/// The internal span around one component invocation. It keeps its tracing
/// name as the exported name so it can be queried apart from the server and
/// client spans, which semconv names by HTTP method. One host serves many
/// workloads, so `faas.name` is a span attribute rather than a resource one.
fn component_handler_span(
    workload_name: &str,
    workload_namespace: &str,
    workload_id: &str,
) -> tracing::Span {
    tracing::info_span!(
        "invoke_component_handler",
        workload.name = workload_name,
        workload.namespace = workload_namespace,
        workload.id = workload_id,
        { FAAS_NAME } = workload_name,
        { FAAS_TRIGGER } = "http",
    )
}

/// Record the response's status on the current span as the OTel HTTP semconv
/// attribute `http.response.status_code`. 5xx flips `otel.status_code` to
/// `ERROR` per the HTTP semconv (4xx is a client error and stays UNSET).
fn record_response_status<B>(response: &hyper::Response<B>) {
    let status = response.status().as_u16();
    let span = tracing::Span::current();
    span.record(HTTP_RESPONSE_STATUS_CODE, status);
    if status >= 500 {
        span.record(OTEL_STATUS_CODE, "ERROR");
    }
}

/// Build a `client` span for an outbound HTTP request following the OTel HTTP
/// client semantic conventions. `http.response.status_code` and
/// `otel.status_code` are left empty for [`record_outbound_status`] to fill in
/// once the response arrives.
///
/// The span must be entered (e.g. via [`tracing::Instrument::instrument`]) for
/// the duration of the request so that status recorded on the *current* span
/// from inside the async work lands on this span.
fn outbound_client_span(method: &hyper::Method, uri: &hyper::Uri) -> tracing::Span {
    let span = tracing::info_span!(
        "outbound_http_request",
        otel.name = %method,
        otel.kind = "client",
        { HTTP_REQUEST_METHOD } = %method,
        { URL_FULL } = %uri,
        { SERVER_ADDRESS } = uri.host().unwrap_or_default(),
        { SERVER_PORT } = tracing::field::Empty,
        { HTTP_RESPONSE_STATUS_CODE } = tracing::field::Empty,
        { RPC_RESPONSE_STATUS_CODE } = tracing::field::Empty,
        { OTEL_STATUS_CODE } = tracing::field::Empty,
        // Set to "local" when the request is served by a co-located workload
        // in-memory instead of egressing (see IngressBuilder::local_routing).
        wasmcloud.http.route = tracing::field::Empty,
    );
    if let Some(port) = uri.port_u16() {
        span.record(SERVER_PORT, port);
    }
    span
}

/// Record an outbound response status on the current span. Per the HTTP client
/// semconv, both 4xx and 5xx flip `otel.status_code` to `ERROR` for client
/// spans (unlike server spans, where 4xx stays UNSET).
fn record_outbound_status(status: hyper::StatusCode) {
    let span = tracing::Span::current();
    span.record(HTTP_RESPONSE_STATUS_CODE, status.as_u16());
    if status.as_u16() >= 400 {
        span.record(OTEL_STATUS_CODE, "ERROR");
    }
}

/// Mark the current outbound span as failed when the request never produced a
/// response (allowed-hosts denial, connection failure, transport error, …).
fn record_outbound_error() {
    tracing::Span::current().record(OTEL_STATUS_CODE, "ERROR");
}

/// Record the gRPC status as `rpc.response.status_code` on the current span when
/// the response carries a `grpc-status` header. gRPC errors are typically
/// trailers-only responses that put the status in headers, so this captures
/// them; a status delivered in actual trailers (the streaming-success case) is
/// not read here.
fn record_grpc_status(headers: &hyper::HeaderMap) {
    if let Some(code) = headers
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok())
    {
        tracing::Span::current().record(RPC_RESPONSE_STATUS_CODE, &*grpc_status_code_name(code));
    }
}

/// The `rpc.response.status_code` value for a numeric gRPC status: the code's
/// name, or its decimal string for a code outside the gRPC set.
fn grpc_status_code_name(code: i64) -> std::borrow::Cow<'static, str> {
    let name = match code {
        0 => "OK",
        1 => "CANCELLED",
        2 => "UNKNOWN",
        3 => "INVALID_ARGUMENT",
        4 => "DEADLINE_EXCEEDED",
        5 => "NOT_FOUND",
        6 => "ALREADY_EXISTS",
        7 => "PERMISSION_DENIED",
        8 => "RESOURCE_EXHAUSTED",
        9 => "FAILED_PRECONDITION",
        10 => "ABORTED",
        11 => "OUT_OF_RANGE",
        12 => "UNIMPLEMENTED",
        13 => "INTERNAL",
        14 => "UNAVAILABLE",
        15 => "DATA_LOSS",
        16 => "UNAUTHENTICATED",
        _ => return code.to_string().into(),
    };
    name.into()
}

/// Response-body wrapper that tallies streamed bytes and records
/// `http.response.body.size` on `span` once the body completes (ends, errors,
/// or is dropped).
///
/// The HTTP server drains the body after the handler future returns, so the
/// wrapper holds its own [`tracing::Span`] handle. That keeps the span open
/// until the body is done, ensuring the attribute is recorded before the span
/// closes.
struct MeteredBody {
    inner: WasiBody,
    span: tracing::Span,
    bytes: u64,
    recorded: bool,
}

impl MeteredBody {
    fn new(inner: WasiBody, span: tracing::Span) -> Self {
        Self {
            inner,
            span,
            bytes: 0,
            recorded: false,
        }
    }

    fn record(&mut self) {
        if !self.recorded {
            self.span.record(HTTP_RESPONSE_BODY_SIZE, self.bytes);
            self.recorded = true;
        }
    }
}

impl hyper::body::Body for MeteredBody {
    type Data = bytes::Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        use std::task::Poll;
        match std::pin::Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    self.bytes += data.len() as u64;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => {
                self.record();
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                self.record();
                Poll::Ready(None)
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

impl Drop for MeteredBody {
    fn drop(&mut self) {
        // Capture whatever was streamed if the body was dropped early (e.g. the
        // client disconnected mid-response).
        self.record();
    }
}

/// The request's `Host` header as a string, or `"unknown"` when absent or
/// non-UTF-8.
fn host_header<B>(req: &hyper::Request<B>) -> &str {
    req.headers()
        .get(hyper::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("unknown")
}

/// Split a `Host` header value into the host without its port and an optional
/// port. Handles bracketed IPv6 literals such as `[::1]:8080`, returning the
/// address without brackets.
///
/// Feeds the OTel `server.address`/`server.port` attributes and
/// [`DynamicRouter`]'s routing key. A suffix that is not a number is dropped
/// rather than rejected, so `example.com:no-such-port` routes as
/// `example.com`.
/// The port a scheme implies when a URI does not spell one out.
fn default_port_for_scheme(scheme: Option<&str>) -> u16 {
    scheme
        .and_then(crate::host::allowed_hosts::default_port)
        .unwrap_or(80)
}

fn split_host_port(host: &str) -> (&str, Option<u16>) {
    if let Some(rest) = host.strip_prefix('[') {
        // IPv6 literal: `[addr]` or `[addr]:port`.
        if let Some((addr, after)) = rest.split_once(']') {
            let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
            return (addr, port);
        }
        return (host, None);
    }
    match host.rsplit_once(':') {
        Some((addr, port)) => (addr, port.parse().ok()),
        None => (host, None),
    }
}

/// Invoke the component handler for the given workload
fn invoke_component_handler(
    // Resolved once when the route was registered: this runs per request.
    handle: &ComponentHandle,
    req: hyper::Request<WasiBody>,
    guest_meter: GuestMeter,
) -> futures::future::BoxFuture<'_, anyhow::Result<hyper::Response<WasiBody>>> {
    // Keep request dispatch's concrete future inside the runtime crate.
    Box::pin(async move {
        let completion = ResponseBodyCompletion::for_request(&req);
        let ComponentHandle {
            workload: workload_handle,
            instance_pre,
            component_id,
            identity,
            targets_p3,
            pool,
        } = handle;
        let component_id = component_id.as_str();
        if *targets_p3 {
            // A component that keeps instances warm serves this on one of them,
            // alongside whatever else that instance already has in flight. Only
            // when every warm instance is full and the pool is at `pool_size` does
            // the request fall through to a store of its own.
            let mut reclaimed = None;
            let req = if let Some(pool) = pool.as_ref() {
                use crate::engine::instance_driver::InstanceJob;
                use crate::engine::instance_pool::Declined;
                let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
                let call = DispatchedCall::new("HTTP (pooled)", crate::timeouts::http_response());
                let job = InstanceJob::Http(Box::new(ServiceHttpJob {
                    req,
                    resp_tx,
                    abandoned: call.flag(),
                }));
                let outcome =
                    crate::engine::instance_pool::offer_or_install(pool, instance_pre, job, || {
                        workload_handle.new_store_as(component_id, Some(identity))
                    })
                    .await?;
                match outcome {
                    Ok(()) => {
                        let (resp, watch) = call.await_head(resp_rx).await.ok_or_else(|| {
                            anyhow::anyhow!("pooled instance produced no response")
                        })?;
                        let resp = resp.map_err(|_| {
                            anyhow::anyhow!("pooled instance dropped the request")
                        })??;
                        return Ok(watch_body(resp, watch, completion));
                    }
                    // Every warm instance was busy; serve it cold below.
                    Err(Declined {
                        job: InstanceJob::Http(job),
                        instance,
                    }) => {
                        reclaimed = instance;
                        job.req
                    }
                    // A job comes back as the variant it went in as, so this is
                    // unreachable — but not worth a panic on a request path.
                    Err(Declined { job: other, .. }) => {
                        debug_assert!(false, "an HTTP job cannot come back as another kind");
                        anyhow::bail!(
                            "instance pool returned a {} job for an HTTP request",
                            match other {
                                InstanceJob::Linked(_) => "linked",
                                InstanceJob::Messaging(_) => "messaging",
                                InstanceJob::Guest(_) => "dispatched",
                                InstanceJob::Http(_) => "http",
                            }
                        );
                    }
                }
            } else {
                req
            };

            let cold = match reclaimed {
                Some(built) => built,
                None => {
                    let mut store = workload_handle
                        .new_store_as(component_id, Some(identity))
                        .await?;
                    let instance =
                        instance_pre
                            .instantiate_async(&mut store)
                            .await
                            .map_err(|e| {
                                crate::engine::pool_usage::explain_instantiate_failure(
                                    store.data(),
                                    e,
                                )
                            })?;
                    crate::engine::instance_pool::ComponentInstance { store, instance }
                }
            };
            let call = DispatchedCall::new("HTTP (cold store)", crate::timeouts::http_response());
            let flag = call.flag();
            let (resp, watch) = call
                .await_head(crate::host::http_p3::handle_component_request_p3(
                    cold, req, flag,
                ))
                .await
                .ok_or_else(|| anyhow::anyhow!("cold instance produced no response"))?;
            return Ok(watch_body(resp?, watch, completion));
        }

        // The p2 path still builds and instantiates per request: its store is
        // owned by a detached task that outlives the response head, so recovering
        // it for reuse needs a restructure the p3 path did not.
        let store = workload_handle
            .new_store_as(component_id, Some(identity))
            .await?;
        handle_component_request(store, instance_pre.clone(), req, guest_meter, identity).await
    })
}

/// Handle a component request using WASI HTTP (copied from wash/crates/src/cli/dev.rs)
pub async fn handle_component_request(
    mut store: Store<SharedCtx>,
    pre: InstancePre<SharedCtx>,
    req: hyper::Request<WasiBody>,
    guest_meter: GuestMeter,
    identity: &crate::observability::WorkloadIdentity,
) -> anyhow::Result<hyper::Response<WasiBody>> {
    let completion = ResponseBodyCompletion::for_request(&req);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let scheme = match req.uri().scheme() {
        Some(scheme) if scheme == &hyper::http::uri::Scheme::HTTP => Scheme::Http,
        Some(scheme) if scheme == &hyper::http::uri::Scheme::HTTPS => Scheme::Https,
        Some(scheme) => Scheme::Other(scheme.as_str().to_string()),
        // Fallback to HTTP if no scheme is present
        None => Scheme::Http,
    };

    let attributes = http_attributes(identity, req.method(), HTTP_OPERATION_P2);

    let req = with_body_timeout(req, crate::timeouts::http_request_body());
    let req = store.data_mut().http().new_incoming_request(scheme, req)?;
    let out = store.data_mut().http().new_response_outparam(sender)?;
    let pre = ProxyPre::new(pre)
        .map_err(anyhow::Error::from)
        .context("failed to instantiate proxy pre")?;

    // The deadline is enforced below, outside the store, where a non-yielding
    // guest cannot block it (see `crate::engine::abandon`).
    let call = DispatchedCall::new("HTTP (p2 cold store)", crate::timeouts::http_response());
    let watch_guard = store.data().abandoned.watch(call.flag());

    // Run the http request itself in a separate task so the task can
    // optionally continue to execute beyond after the initial
    // headers/response code are sent.
    let task: JoinHandle<anyhow::Result<()>> = tokio::task::spawn(
        async move {
            // Watched for as long as the store runs guest code.
            let _abandoned = watch_guard;
            // Run the http request itself by instantiating and calling the component
            let proxy = pre.instantiate_async(&mut store).await.map_err(|e| {
                crate::engine::pool_usage::explain_instantiate_failure(store.data(), e)
            })?;

            guest_meter
                .observe(&attributes, &mut store, async move |store| {
                    proxy
                        .wasi_http_incoming_handler()
                        .call_handle(store, req, out)
                        .await?;

                    Ok(())
                })
                .await?;

            Ok(())
        }
        .in_current_span(),
    );

    match call.await_head(receiver).await {
        // If the client calls `response-outparam::set` then one of these
        // methods will be called.
        Some((Ok(Ok(resp)), watch)) => Ok(watch_body(resp, watch, completion)),
        Some((Ok(Err(e)), _)) => Err(e.into()),

        // Otherwise the `sender` will get dropped along with the `Store`
        // meaning that the oneshot will get disconnected
        Some((Err(e), _)) => {
            if let Err(task_error) = task.await {
                error!(err = ?task_error, "error receiving http response");
                Err(anyhow::anyhow!(
                    "error receiving http response: {task_error}"
                ))
            } else {
                error!(err = ?e, "error receiving http response");
                Err(anyhow::anyhow!(
                    "oneshot channel closed but no response was sent"
                ))
            }
        }

        // No response within the deadline; the call is abandoned, and the
        // store's epoch callback ends the guest work behind it.
        None => Err(anyhow::anyhow!("component produced no response in time")),
    }
}

/// Checks whether an outgoing request is permitted by the `allowed_hosts`
/// policy.
///
/// **Empty list = deny all.** A workload with no entries cannot
/// reach any outbound host. Callers that want unrestricted egress must pass
/// an explicit `[AllowedHost::Any]`. The wash config layer enforces this by
/// substituting `[Any]` when `allowedHosts` is omitted from the YAML
/// (see `wash::workload::resolve_workload`), so runtime callers that come
/// through wash never see an empty list.
///
/// Otherwise the request's host (and, when the policy entry specifies them,
/// scheme and port) must satisfy at least one [`AllowedHost`] entry. See
/// [`AllowedHost::matches`] for per-variant semantics.
///
/// # Errors
///
/// Returns an error when the request has no host, when `allowed_hosts` is
/// empty, or when no policy entry matches.
pub fn check_allowed_hosts<B>(
    request: &hyper::Request<B>,
    allowed_hosts: &[AllowedHost],
) -> anyhow::Result<()> {
    let uri = request.uri();
    let request_host = uri.host().context("outgoing request has no host")?;

    if allowed_hosts.is_empty() {
        anyhow::bail!(
            "outgoing request to host '{request_host}' denied: allowed_hosts policy is empty (deny-all)"
        );
    }

    if allowed_hosts.iter().any(|entry| entry.matches(uri)) {
        return Ok(());
    }

    anyhow::bail!(
        "outgoing request to host '{request_host}' is not allowed by allowed_hosts policy"
    )
}

const MAX_DENIED_BODY_DRAINS: usize = 64;
const DENIED_BODY_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

async fn drain_denied_body(mut body: WasiBody, timeout: Duration) {
    _ = tokio::time::timeout(timeout, async {
        while let Some(Ok(_frame)) = body.frame().await {}
    })
    .await;
}

/// Refuse an outgoing request while briefly draining its body.
pub(crate) fn deny_request(request: hyper::Request<WasiBody>) -> SendFuture {
    refuse_request(request, wasmtime_wasi_http::Error::HttpRequestDenied)
}

pub(crate) fn refuse_request(
    request: hyper::Request<WasiBody>,
    reason: wasmtime_wasi_http::Error,
) -> SendFuture {
    static DRAINS: std::sync::LazyLock<Arc<Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(Semaphore::new(MAX_DENIED_BODY_DRAINS)));
    if let Ok(permit) = Arc::clone(&DRAINS).try_acquire_owned() {
        tokio::spawn(async move {
            let _permit = permit;
            drain_denied_body(request.into_body(), DENIED_BODY_DRAIN_TIMEOUT).await;
        });
    }
    Box::new(async move { Err(reason) })
}

/// The I/O future of an inbound `wasi:http` 0.3 request; see [`p3_request`].
pub(crate) type P3RequestIo = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send>,
>;

/// Convert an inbound request for a `wasi:http` 0.3 guest, with the store's
/// hooks deciding which headers it may see.
///
/// Those hooks strip every hop-by-hop header — `host`, `connection`,
/// `keep-alive`, `transfer-encoding`, `upgrade`, the `proxy-*` pair and
/// `http2-settings` — before the guest is handed the request. That is what a
/// 0.2 guest has always been given and what `wasi:http` intends: they describe
/// this hop, which the guest does not own. What a guest legitimately needs from
/// them, the scheme and authority, is on the URI — see
/// [`normalize_ingress_uri`].
///
/// The I/O future is boxed because `from_http`'s opaque return type captures
/// the hooks borrow, although the future itself is `'static`.
pub(crate) fn p3_request(
    ctx: &mut SharedCtx,
    mut req: hyper::Request<WasiBody>,
) -> (wasmtime_wasi_http::p3::Request, P3RequestIo) {
    // A request that reaches a guest came through the ingress, which has
    // normalized it already; this covers a caller that did not, and is a no-op
    // otherwise.
    normalize_ingress_uri(&mut req, &hyper::http::uri::Scheme::HTTP);
    let req = with_body_timeout(req, crate::timeouts::http_request_body());
    let (req, io) = wasmtime_wasi_http::p3::Request::from_http(ctx.http().hooks, req);
    (req, Box::pin(io))
}

/// Give a request the scheme and authority a guest should see, reporting
/// whether its `Host` was usable.
///
/// HTTP/1.1 sends an origin-form target, so the URI carries neither scheme nor
/// authority, and wasmtime strips `Host` before any guest — 0.2 or 0.3 — is
/// handed the request. Both therefore have to read them from here.
///
/// `scheme` is how the client reached *this* listener, never a forwarded
/// header: `X-Forwarded-Proto` is set by whoever spoke to us, and a workload
/// building redirect or callback URLs from a spoofed scheme is the same class of
/// bug [wasmCloud#5557] fixes for `X-Real-IP`. A trusted-proxy setting could
/// override it later; there is no such trust today.
///
/// Returns `false` for a `Host` that is not a valid authority. Such a request
/// cannot be routed either — the hostname router splits on the last colon, so
/// `example.com:8080:9090` would route as `example.com:8080` — so the ingress
/// answers it with a 400 rather than guessing.
///
/// [wasmCloud#5557]: https://github.com/wasmCloud/wasmCloud/pull/5557
fn normalize_ingress_uri<B>(
    req: &mut hyper::Request<B>,
    scheme: &hyper::http::uri::Scheme,
) -> bool {
    let header_authority = match req.headers().get(hyper::header::HOST) {
        Some(host) => match host
            .to_str()
            .ok()
            .and_then(|host| host.parse::<hyper::http::uri::Authority>().ok())
        {
            Some(authority) => Some(authority),
            None => return false,
        },
        None => None,
    };
    let uri_authority = req.uri().authority();
    if let (Some(header), Some(uri)) = (&header_authority, uri_authority)
        && !header.as_str().eq_ignore_ascii_case(uri.as_str())
    {
        return false;
    }
    // `OPTIONS *` has no URI authority or scheme to normalize.
    if req.uri().path() == "*" {
        return true;
    }
    let Some(authority) = uri_authority.cloned().or(header_authority) else {
        return true;
    };
    let mut parts = req.uri().clone().into_parts();
    parts.scheme = Some(scheme.clone());
    parts.authority = Some(authority);
    parts
        .path_and_query
        .get_or_insert(hyper::http::uri::PathAndQuery::from_static("/"));
    match hyper::Uri::from_parts(parts) {
        Ok(uri) => {
            *req.uri_mut() = uri;
            true
        }
        Err(_) => false,
    }
}

/// Check if a request is a gRPC request based on Content-Type header.
fn is_grpc_request<B>(req: &hyper::Request<B>) -> bool {
    req.headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/grpc"))
}

/// Enforces a between-frame timeout on an HTTP body.
/// Drops the inner body on timeout or completion to release its connection.
pub(crate) struct TimedBody<B> {
    inner: Option<B>,
    timeout: Duration,
    /// Armed only while a frame is actually being waited for, and cleared
    /// whenever one arrives. A clock that ran whether or not anybody was
    /// reading would count the time a guest spent doing something else against
    /// the peer sending the body.
    deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

fn with_body_timeout<B>(req: hyper::Request<B>, timeout: Duration) -> hyper::Request<TimedBody<B>> {
    req.map(|body| TimedBody::new(body, timeout))
}

impl<B> TimedBody<B> {
    /// Wrap `inner`, erroring with `ConnectionReadTimeout` when a frame is
    /// awaited for longer than `between_bytes_timeout`.
    ///
    /// A zero timeout is honoured as the guest asks it — `wasi:http`
    /// request-options accept one — and means the next frame must already be
    /// ready or the body errors.
    pub(crate) fn new(inner: B, between_bytes_timeout: Duration) -> Self {
        Self {
            inner: Some(inner),
            timeout: between_bytes_timeout,
            deadline: None,
        }
    }
}

impl<B> hyper::body::Body for TimedBody<B>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: IntoBodyError,
{
    type Data = bytes::Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        use std::task::{Poll, ready};
        use wasmtime_wasi_http::Error;

        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match std::pin::Pin::new(inner).poll_frame(cx) {
            Poll::Ready(None) => {
                self.inner = None;
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(err))) => {
                self.inner = None;
                Poll::Ready(Some(Err(err.into_body_error())))
            }
            Poll::Ready(Some(Ok(frame))) => {
                // The wait is over, so the clock stops until the next one.
                self.deadline = None;
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Pending => {
                let timeout = self.timeout;
                let deadline = self
                    .deadline
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
                ready!(deadline.as_mut().poll(cx));
                // Release the connection before surfacing the timeout rather
                // than waiting for the guest to drop the body.
                self.inner = None;
                self.deadline = None;
                Poll::Ready(Some(Err(Error::ConnectionReadTimeout)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner
            .as_ref()
            .is_none_or(hyper::body::Body::is_end_stream)
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner
            .as_ref()
            .map_or_else(hyper::body::SizeHint::default, hyper::body::Body::size_hint)
    }
}

/// A body error [`TimedBody`] can hand the guest: a network body's
/// `hyper::Error`, classified as wasmtime's default transport classifies it,
/// or an error a local dispatch already produced.
pub(crate) trait IntoBodyError {
    fn into_body_error(self) -> wasmtime_wasi_http::Error;
}

impl IntoBodyError for hyper::Error {
    fn into_body_error(self) -> wasmtime_wasi_http::Error {
        crate::host::http_client::connection_error(self)
    }
}

impl IntoBodyError for wasmtime_wasi_http::Error {
    fn into_body_error(self) -> Self {
        self
    }
}

/// Send a gRPC request over its own HTTP/2 connection. `tls` must already carry
/// the h2 ALPN and have session resumption disabled (see [`h2_client_config`]).
async fn send_grpc_request(
    mut request: hyper::Request<WasiBody>,
    options: Option<RequestOptions>,
    tls: Arc<rustls::ClientConfig>,
    gate: Option<crate::host::egress_policy::EgressAddressGate>,
) -> SendResult {
    use crate::host::http_client::{
        connect_http_tcp, connect_http_tls, request_authority, spawn_conn_worker, to_origin_form,
    };
    use tokio::time::timeout;
    use wasmtime_wasi_http::Error;

    let connect_timeout = options
        .and_then(|o| o.connect_timeout)
        .unwrap_or(Duration::from_secs(600));
    let first_byte_timeout = options
        .and_then(|o| o.first_byte_timeout)
        .unwrap_or(Duration::from_secs(600));
    let between_bytes_timeout = options
        .and_then(|o| o.between_bytes_timeout)
        .unwrap_or(Duration::from_secs(600));

    // The permission hook derives ports from the URI scheme. Accept only the
    // schemes whose default ports agree with this HTTP transport.
    let use_tls = match request.uri().scheme_str() {
        Some("http") => false,
        Some("https") => true,
        _ => return Err(Error::HttpRequestUriInvalid),
    };

    let authority = request_authority(&request, use_tls).ok_or(Error::HttpRequestUriInvalid)?;
    let tcp_stream = connect_http_tcp(&authority, connect_timeout, gate.as_ref()).await?;

    let (mut sender, conn_worker) = if use_tls {
        let stream = connect_http_tls(tls, &authority, tcp_stream).await?;
        let (sender, conn) = timeout(
            connect_timeout,
            http2::handshake(TokioExecutor::new(), TokioIo::new(stream)),
        )
        .await
        .map_err(|_| Error::ConnectionTimeout)??;
        (sender, spawn_conn_worker(conn))
    } else {
        let (sender, conn) = timeout(
            connect_timeout,
            http2::handshake(TokioExecutor::new(), TokioIo::new(tcp_stream)),
        )
        .await
        .map_err(|_| Error::ConnectionTimeout)??;
        (sender, spawn_conn_worker(conn))
    };

    to_origin_form(&mut request);

    let resp = timeout(first_byte_timeout, sender.send_request(request))
        .await
        .map_err(|_| Error::ConnectionReadTimeout)??
        .map(|body| TimedBody::new(body, between_bytes_timeout).boxed_unsync());

    // The connection driver *is* the request-error future: it must stay
    // pending while the guest reads the body (wasmtime keeps it alive for the
    // body's lifetime only while it polls pending — see `p3::host::handler` —
    // and the `AbortOnDropJoinHandle` aborts the connection when dropped), and
    // a connection failure propagates to the guest instead of being dropped.
    let io: RequestIoFuture = Box::new(conn_worker);
    Ok((resp, io))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::captured_logs::capture;
    use opentelemetry::trace::{SpanKind, TracerProvider as _};
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        trace::{SdkTracerProvider, SpanData, SpanExporter},
    };
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use tracing_subscriber::prelude::*;

    #[derive(Clone, Debug, Default)]
    struct RecordingSpanExporter {
        spans: Arc<Mutex<Vec<SpanData>>>,
    }

    impl SpanExporter for RecordingSpanExporter {
        fn export(
            &self,
            batch: Vec<SpanData>,
        ) -> impl std::future::Future<Output = OTelSdkResult> + Send {
            self.spans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(batch);
            std::future::ready(Ok(()))
        }
    }

    fn build_request(uri: &str) -> hyper::Request<WasiBody> {
        hyper::Request::builder()
            .uri(uri)
            .body(WasiBody::default())
            .unwrap()
    }

    #[test]
    fn ingress_uses_listener_scheme_for_absolute_uri() {
        let mut req = hyper::Request::builder()
            .uri("https://tenant.test/path")
            .header(hyper::header::HOST, "tenant.test")
            .body(())
            .unwrap();
        assert!(normalize_ingress_uri(
            &mut req,
            &hyper::http::uri::Scheme::HTTP
        ));
        assert_eq!(req.uri().scheme(), Some(&hyper::http::uri::Scheme::HTTP));
        assert_eq!(req.uri().authority().unwrap().as_str(), "tenant.test");
    }

    #[test]
    fn ingress_rejects_mismatched_host_and_uri_authority() {
        let mut req = hyper::Request::builder()
            .uri("https://other.test/path")
            .header(hyper::header::HOST, "tenant.test")
            .body(())
            .unwrap();
        assert!(!normalize_ingress_uri(
            &mut req,
            &hyper::http::uri::Scheme::HTTP
        ));
    }

    #[test]
    fn component_handler_span_exports_a_stable_name() {
        let exporter = RecordingSpanExporter::default();
        let spans = exporter.spans.clone();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter)
            .build();
        let tracer = provider.tracer("http-span-name-test");
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

        tracing::subscriber::with_default(subscriber, || {
            // A parallel test may have reached these callsites first with no
            // subscriber, caching them as disabled.
            tracing::callsite::rebuild_interest_cache();
            drop(component_handler_span("workload", "namespace", "id"));
            let uri = hyper::Uri::from_static("http://example.test/path");
            drop(outbound_client_span(&hyper::Method::PATCH, &uri));
        });

        provider.force_flush().unwrap();
        let spans = spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let exported: Vec<_> = spans
            .iter()
            .map(|span| (span.name.as_ref(), span.span_kind.clone()))
            .collect();
        assert_eq!(
            exported,
            [
                ("invoke_component_handler", SpanKind::Internal),
                ("PATCH", SpanKind::Client),
            ]
        );
        let attribute = |key: &str| {
            spans[0]
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(attribute("workload.name").as_deref(), Some("workload"));
        assert_eq!(attribute(FAAS_NAME).as_deref(), Some("workload"));
        assert_eq!(attribute(FAAS_TRIGGER).as_deref(), Some("http"));
    }

    #[test]
    fn grpc_status_codes_map_to_names() {
        let names: Vec<_> = (0..=16).map(grpc_status_code_name).collect();
        assert_eq!(
            names,
            [
                "OK",
                "CANCELLED",
                "UNKNOWN",
                "INVALID_ARGUMENT",
                "DEADLINE_EXCEEDED",
                "NOT_FOUND",
                "ALREADY_EXISTS",
                "PERMISSION_DENIED",
                "RESOURCE_EXHAUSTED",
                "FAILED_PRECONDITION",
                "ABORTED",
                "OUT_OF_RANGE",
                "UNIMPLEMENTED",
                "INTERNAL",
                "UNAVAILABLE",
                "DATA_LOSS",
                "UNAUTHENTICATED",
            ]
        );
        assert_eq!(grpc_status_code_name(17), "17");
        assert_eq!(grpc_status_code_name(-1), "-1");
    }

    #[test]
    fn outbound_span_records_grpc_status_name() {
        let exporter = RecordingSpanExporter::default();
        let spans = exporter.spans.clone();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter)
            .build();
        let tracer = provider.tracer("grpc-status-test");
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

        tracing::subscriber::with_default(subscriber, || {
            let uri: hyper::Uri = "http://grpc.test/svc.Echo/Echo".parse().unwrap();
            let span = outbound_client_span(&hyper::Method::POST, &uri);
            let mut headers = hyper::HeaderMap::new();
            headers.insert("grpc-status", hyper::header::HeaderValue::from_static("4"));
            span.in_scope(|| record_grpc_status(&headers));
        });

        provider.force_flush().unwrap();
        let spans = spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(spans.len(), 1, "exported spans: {spans:#?}");
        let attribute = |key: &str| {
            spans[0]
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.clone())
        };
        assert_eq!(
            attribute(RPC_RESPONSE_STATUS_CODE),
            Some(opentelemetry::Value::from("DEADLINE_EXCEEDED"))
        );
        assert_eq!(attribute("rpc.grpc.status_code"), None);
    }

    /// `with_quotas` rebuilds an eagerly-configured client cache and must
    /// carry the TLS configuration over — losing it would silently revert a
    /// host to the default trust roots.
    #[test]
    fn quota_builder_preserves_tls_config() {
        let tls = crate::host::http_client::ClientTlsOptions::default()
            .build()
            .unwrap();
        let handler = DefaultOutgoingHandler::with_tls_config(tls.clone()).with_quotas(
            crate::host::quota::QuotaRegistry::new(
                crate::host::quota::QuotaLimits {
                    outbound_http: 1,
                    ..Default::default()
                },
                Some(2),
            ),
        );
        let got = handler
            .client_tls_config()
            .expect("handler should expose its TLS configuration");
        assert!(
            Arc::ptr_eq(&tls, &got),
            "with_quotas must preserve the configured TLS roots"
        );
    }

    /// Spawn an HTTP/2-over-TLS server (h2 ALPN) whose certificate chains to a
    /// private CA (an IP SAN, so tests dial 127.0.0.1 directly), answering
    /// every request with `200 ok`. Returns the bound port, the CA PEM, and
    /// each request's `authorization` header.
    async fn private_ca_h2_server() -> (u16, String, Arc<Mutex<Vec<Option<HeaderValue>>>>) {
        crate::init_crypto();
        let certified_key =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_pem = certified_key.cert.pem();
        let cert_der = certified_key.cert.der().clone();
        let key_der =
            rustls::pki_types::PrivateKeyDer::try_from(certified_key.signing_key.serialize_der())
                .unwrap();

        let mut server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        server_config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Option<HeaderValue>>>> = Arc::default();
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => return,
                };
                let acceptor = acceptor.clone();
                let seen = Arc::clone(&recorded);
                tokio::spawn(async move {
                    // Failed handshakes (the untrusted-CA case) just drop.
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let service = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            seen.lock()
                                .unwrap()
                                .push(req.headers().get(hyper::header::AUTHORIZATION).cloned());
                            async {
                                Ok::<_, std::convert::Infallible>(hyper::Response::new(
                                    http_body_util::Full::new(bytes::Bytes::from_static(b"ok")),
                                ))
                            }
                        },
                    );
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                });
            }
        });
        (port, ca_pem, seen)
    }

    fn grpc_options() -> Option<RequestOptions> {
        Some(RequestOptions {
            connect_timeout: Some(Duration::from_secs(5)),
            first_byte_timeout: Some(Duration::from_secs(5)),
            between_bytes_timeout: Some(Duration::from_secs(5)),
        })
    }

    #[tokio::test]
    async fn grpc_fallback_rejects_non_http_schemes_before_connecting() -> anyhow::Result<()> {
        let tls = h2_client_config(&crate::host::http_client::default_client_tls_config());
        let gate = crate::host::egress_policy::EgressAddressGate::from_socket_policy(
            &crate::sockets::policy::SocketPolicy::default(),
        );
        for uri in [
            "ftp://host.wasmcloud.internal/svc.Test/Call",
            "ftp://host.wasmcloud.internal:21/svc.Test/Call",
            "ws://host.wasmcloud.internal/svc.Test/Call",
            "wss://host.wasmcloud.internal/svc.Test/Call",
        ] {
            let request = hyper::Request::builder()
                .uri(uri)
                .header(hyper::header::CONTENT_TYPE, "application/grpc")
                .body(WasiBody::default())?;
            let result = send_grpc_request(
                request,
                grpc_options(),
                Arc::clone(&tls),
                Some(gate.clone()),
            )
            .await;
            assert!(
                matches!(
                    result,
                    Err(wasmtime_wasi_http::Error::HttpRequestUriInvalid)
                ),
                "{uri}"
            );
        }
        Ok(())
    }

    /// The gRPC egress fast path must verify TLS against the roots configured
    /// on the outgoing handler (with h2 ALPN layered on by
    /// [`h2_client_config`]), not the compiled-in webpki bundle — and the
    /// request I/O future it hands back must poll pending, so wasmtime keeps
    /// the connection alive while the guest reads the body.
    #[tokio::test]
    async fn grpc_path_picks_up_configured_roots() {
        use core::task::{Context as TaskContext, Waker};

        let (port, ca_pem, _) = private_ca_h2_server().await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();
        let uri = format!("https://127.0.0.1:{port}/svc.Test/Call");

        // Default roots: the handshake must fail with a TLS error.
        let Err(err) = send_grpc_request(
            build_request(&uri),
            grpc_options(),
            h2_client_config(&crate::host::http_client::default_client_tls_config()),
            None,
        )
        .await
        else {
            panic!("untrusted CA must fail");
        };
        assert!(
            matches!(err, wasmtime_wasi_http::Error::TlsProtocolError),
            "expected TlsProtocolError, got {err:?}"
        );

        // Configured roots: the same request must succeed.
        let tls = crate::host::http_client::ClientTlsOptions {
            roots: crate::host::http_client::TrustRoots::ExtraOnly,
            extra_ca_paths: vec![ca_path],
            ..Default::default()
        }
        .build()
        .unwrap();
        let Ok((response, io)) = send_grpc_request(
            build_request(&uri),
            grpc_options(),
            h2_client_config(&tls),
            None,
        )
        .await
        else {
            panic!("request with the private CA trusted should succeed");
        };
        assert_eq!(response.status(), 200);

        let mut io = Box::into_pin(io);
        assert!(
            io.as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop()))
                .is_pending(),
            "request-error future must stay pending so wasmtime ties it to the body"
        );

        // Drive it the way wasmtime does once it sees `Pending`.
        let io = wasmtime_wasi::runtime::spawn(io);
        let body = tokio::time::timeout(
            Duration::from_secs(3),
            BodyExt::collect(response.into_body()),
        )
        .await
        .expect("body read timed out")
        .expect("body read failed");
        assert_eq!(body.to_bytes().as_ref(), b"ok");
        drop(io);
    }

    /// Guards the P3 streaming regression fix: `run_http_server` must disable
    /// Nagle on accepted sockets. A streamed head-then-body response otherwise
    /// stalls ~40ms per request on the client's delayed ACK. The precondition
    /// asserts the socket starts with Nagle on, so this proves the helper
    /// actually flips it rather than reading a coincidental default.
    #[tokio::test]
    async fn accepted_connections_disable_nagle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();

        assert!(
            !server.nodelay().unwrap(),
            "precondition: a freshly accepted socket should start with Nagle enabled"
        );
        prepare_accepted_conn(&server);
        assert!(
            server.nodelay().unwrap(),
            "run_http_server must set TCP_NODELAY on accepted connections"
        );
    }

    /// However the accept loop ends, it has to be findable. It is spawned
    /// detached and nothing restarts it, so a host that only logged the exit
    /// holds every workload it was given, keeps answering its control plane,
    /// and serves no HTTP for the rest of its life.
    #[tokio::test]
    async fn a_stopped_accept_loop_is_observable_and_unrecoverable() {
        use crate::host::probes::ReadinessCheck as _;

        let ingress = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let limit = ingress.connection_limit();

        assert!(limit.accepting());
        assert!(limit.ready(), "a fresh ingress has room");
        assert!(!limit.unrecoverable());

        ingress.start().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), ingress.stopped())
                .await
                .is_err(),
            "a running accept loop must not report itself stopped"
        );

        ingress.stop().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), ingress.stopped())
            .await
            .expect("the accept loop's exit has to reach whoever is watching for it");

        assert!(!limit.accepting());
        assert!(!limit.ready());
        assert_eq!(limit.name(), "http_ingress_stopped");
        // The distinction from saturation: a full ingress empties, this does
        // not — so it is a reason to be replaced, not only to leave the Service.
        assert!(limit.unrecoverable());
    }

    /// A host at its ingress ceiling has to keep accepting and close what it
    /// cannot serve. Leaving the connections queued instead fills the listen
    /// backlog, and once that is full the kernel drops new handshakes — so a TCP
    /// liveness probe times out and a running host is killed as unreachable.
    #[tokio::test]
    async fn a_saturated_ingress_keeps_accepting() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

        let server = tokio::spawn(async move {
            run_http_server(
                listener,
                Arc::new(DevRouter::default()),
                WorkloadHandles::default(),
                ServiceHandlers::default(),
                &mut shutdown_rx,
                None,
                Arc::default(),
                Arc::default(),
                Meters::default().guest(),
                ConnectionLimit::new(1),
            )
            .await
        });

        // Takes the only permit and holds it: nothing reads or writes, so the
        // server keeps the connection open.
        let _held = TcpStream::connect(addr).await.unwrap();

        // A real client has its request in flight by the time the ceiling is
        // checked, so the shed path has to survive unread bytes.
        let mut shed = TcpStream::connect(addr).await.unwrap();
        let _ = shed.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        let closed = tokio::time::timeout(Duration::from_secs(5), shed.read(&mut [0u8; 64])).await;
        match closed.expect("a connection past the ceiling must be closed, not left hanging") {
            Ok(0) => {}
            // The kernel answers unread bytes with an RST rather than a FIN.
            // Windows reports that as `ConnectionAborted` (WSAECONNABORTED).
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) => {}
            Ok(n) => {
                panic!("the ceiling was not enforced: the shed connection was served {n} bytes")
            }
            Err(e) => panic!("expected the server to close the shed connection, got {e:?}"),
        }

        let _ = shutdown_tx.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    }

    /// Wait for the ingress to reach `want` free permits, or fail saying what it
    /// reached instead. Bounded well past `FIRST_REQUEST_TIMEOUT` so a paused
    /// clock advances through the deadline under test.
    async fn await_permits(limit: &ConnectionLimit, want: usize, why: &str) {
        for _ in 0..2_000 {
            if limit.permits.available_permits() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "{why}: permits stayed at {}",
            limit.permits.available_permits()
        );
    }

    /// A busy host is not an unready one. The mark that takes it out of the
    /// Service is having nothing left to give, so a host serving every
    /// connection it holds stays in rotation however close to the ceiling it
    /// is — otherwise replicas at similar load leave together and the Service
    /// empties while every one of them is healthy.
    #[test]
    fn a_host_with_room_stays_ready_however_busy() {
        use crate::host::probes::ReadinessCheck as _;

        let limit = ConnectionLimit::new(100);
        let mut held = Vec::new();
        while limit.permits.available_permits() > 1 {
            held.push(limit.permits.clone().try_acquire_owned().unwrap());
        }
        assert!(
            limit.ready(),
            "99 of 100 connections in use is busy, not full"
        );

        held.push(limit.permits.clone().try_acquire_owned().unwrap());
        assert!(!limit.ready(), "no permits left is the host refusing work");
    }

    /// Recovery waits for real room. One freed permit would put a saturated
    /// host back into rotation a probe before it is full again.
    #[test]
    fn a_saturated_host_waits_for_room_before_returning() {
        use crate::host::probes::ReadinessCheck as _;

        let limit = ConnectionLimit::new(100);
        let mut held = Vec::new();
        while limit.permits.available_permits() > 0 {
            held.push(limit.permits.clone().try_acquire_owned().unwrap());
        }
        assert!(!limit.ready());

        held.truncate(held.len() - 9);
        assert!(!limit.ready(), "9 free of 100 is not yet the recovery mark");
        held.truncate(held.len() - 1);
        assert!(limit.ready(), "10 free of 100 clears it");
    }

    /// The smallest ceiling there is. Its recovery mark has to be reachable, or
    /// a host started with one connection never returns after its first.
    #[test]
    fn a_ceiling_of_one_recovers() {
        use crate::host::probes::ReadinessCheck as _;

        let limit = ConnectionLimit::new(1);
        assert!(limit.ready(), "idle with its one connection free");
        let only = limit.permits.clone().try_acquire_owned().unwrap();
        assert!(!limit.ready(), "its one connection is in use");
        drop(only);
        assert!(limit.ready(), "and free again");
    }

    /// The connection future is boxed, and a real serving failure has to stay
    /// an `ERROR` however deep the chain gets. Only the hyper error at the
    /// bottom of it decides, and a chain that has none is not a timeout.
    #[test]
    fn a_served_error_that_is_not_a_timeout_stays_an_error() {
        #[derive(Debug)]
        struct Wrapped(std::io::Error);
        impl std::fmt::Display for Wrapped {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "wrapped")
            }
        }
        impl std::error::Error for Wrapped {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(!ended_in_timeout(&reset), "a reset is not a timeout");
        assert!(
            !ended_in_timeout(&Wrapped(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset
            ))),
            "and neither is one behind a wrapper"
        );
        // A chain with no hyper error in it must terminate rather than recurse
        // on itself.
        assert!(!ended_in_timeout(&Wrapped(std::io::Error::other("x"))));
    }

    /// A connection that never asks for anything must give its slot back.
    ///
    /// hyper decides h1 vs h2 by reading up to 24 preface bytes, and that read
    /// has no timeout of its own — a peer sending nothing, or half a preface,
    /// parks there. Holding a ceiling slot the whole time turns a handful of
    /// silent peers into a host that reports itself full, which the readiness
    /// check then reports to Kubernetes as a reason to take it out of service.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_never_speaks_gives_its_slot_back() {
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        let limit = ConnectionLimit::new(1);

        let served = limit.clone();
        tokio::spawn(async move {
            run_http_server(
                listener,
                Arc::new(DevRouter::default()),
                WorkloadHandles::default(),
                ServiceHandlers::default(),
                &mut shutdown_rx,
                None,
                Arc::default(),
                Arc::default(),
                Meters::default().guest(),
                served,
            )
            .await
        });

        // Half an HTTP/2 preface: enough that the connection is not idle, not
        // enough for hyper to decide what it is.
        let mut silent = TcpStream::connect(addr).await.unwrap();
        silent.write_all(b"PRI * HTTP/2.0").await.unwrap();

        // Polled rather than slept on: the paused clock advances the moment this
        // task idles, which can be before the OS has delivered accept readiness.
        await_permits(&limit, 0, "the silent connection should hold the only slot").await;
        await_permits(
            &limit,
            1,
            "a connection that sent no request must not hold its slot forever",
        )
        .await;
    }

    // --- check_allowed_hosts tests ---

    fn hosts(entries: &[&str]) -> Vec<AllowedHost> {
        entries.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn empty_allowed_hosts_denies_all() {
        // An empty policy means no egress. To opt into allow-all
        // the caller must pass an explicit `[AllowedHost::Any]`.
        let req = build_request("http://anything.example.com/path");
        let err = check_allowed_hosts(&req, &[]).unwrap_err();
        assert!(err.to_string().contains("deny-all"), "{}", err.to_string());
    }

    #[test]
    fn explicit_any_permits_anything() {
        let req = build_request("http://anything.example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["*"])).is_ok());
    }

    #[test]
    fn exact_match_works() {
        let req = build_request("http://example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["example.com"])).is_ok());
    }

    #[test]
    fn exact_match_is_case_insensitive() {
        let req = build_request("http://example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["Example.COM"])).is_ok());
    }

    #[test]
    fn wildcard_matches_subdomain() {
        let req = build_request("http://sub.example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["*.example.com"])).is_ok());
    }

    #[test]
    fn wildcard_does_not_match_bare_domain() {
        let req = build_request("http://example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["*.example.com"])).is_err());
    }

    #[test]
    fn wildcard_is_case_insensitive() {
        let req = build_request("http://sub.example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["*.Example.COM"])).is_ok());
    }

    #[test]
    fn non_matching_host_is_rejected() {
        let req = build_request("http://evil.com/path");
        let err = check_allowed_hosts(&req, &hosts(&["example.com"])).unwrap_err();
        assert!(err.to_string().contains("not allowed"));
    }

    #[test]
    fn request_with_no_host_returns_error() {
        let req = build_request("/path-only");
        let err = check_allowed_hosts(&req, &hosts(&["example.com"])).unwrap_err();
        assert!(err.to_string().contains("no host"));
    }

    #[test]
    fn star_any_matches_everything() {
        let req = build_request("http://anything.example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["*"])).is_ok());
    }

    #[test]
    fn url_policy_pins_scheme() {
        let req = build_request("http://api.example.com/path");
        assert!(check_allowed_hosts(&req, &hosts(&["https://api.example.com"])).is_err());
    }

    // --- error_response tests ---

    #[test]
    fn error_response_returns_correct_status() {
        assert_eq!(error_response(404).status(), 404);
        assert_eq!(error_response(500).status(), 500);
    }

    // --- split_host_port tests ---

    #[test]
    fn split_host_port_bare_host() {
        assert_eq!(split_host_port("example.com"), ("example.com", None));
    }

    #[test]
    fn split_host_port_host_with_port() {
        assert_eq!(
            split_host_port("example.com:8080"),
            ("example.com", Some(8080))
        );
    }

    #[test]
    fn split_host_port_ipv4_with_port() {
        assert_eq!(split_host_port("10.1.2.80:443"), ("10.1.2.80", Some(443)));
    }

    #[test]
    fn split_host_port_ipv6_with_port() {
        assert_eq!(split_host_port("[::1]:8080"), ("::1", Some(8080)));
    }

    #[test]
    fn split_host_port_ipv6_without_port() {
        assert_eq!(split_host_port("[2001:db8::1]"), ("2001:db8::1", None));
    }

    #[test]
    fn split_host_port_invalid_port_is_dropped() {
        // Non-numeric port can't be parsed; address is still returned.
        assert_eq!(
            split_host_port("example.com:notaport"),
            ("example.com", None)
        );
    }

    // --- OutgoingHandler delegation tests ---

    fn no_io() -> RequestIoFuture {
        Box::new(async { Ok(()) })
    }

    struct SpyHandler {
        called: Arc<std::sync::atomic::AtomicBool>,
    }

    impl OutgoingHandler for SpyHandler {
        fn send_request(
            &self,
            _workload_id: &str,
            _request: hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _fut: RequestIoFuture,
        ) -> SendFuture {
            self.called.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::new(async {
                Err(wasmtime_wasi_http::Error::InternalError(Some(
                    "spy: no real request".to_string(),
                )))
            })
        }
    }

    /// A custom handler that never learned about caller TLS refuses a policy,
    /// so the caller fails to start instead of sending without its trust.
    #[tokio::test]
    async fn caller_tls_cannot_fall_back_to_an_unaware_custom_handler() {
        struct Nothing;
        impl crate::host::http_client::CallerTlsPolicy for Nothing {
            fn select(
                &self,
                _request: &crate::host::http_client::TlsRequest<'_>,
            ) -> crate::host::http_client::TlsSelection {
                crate::host::http_client::TlsSelection::Default
            }
        }
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(SpyHandler {
                called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            })
            .build()
            .await
            .unwrap();
        assert!(
            server
                .set_caller_tls("plugin", Some(Arc::new(Nothing)))
                .is_err()
        );
        server.set_caller_tls("plugin", None).unwrap();
    }

    /// Destination overrides from the workload resolver stay on the network,
    /// where the connector applies their identity and credential lifetime.
    #[test]
    fn destination_tls_overrides_keep_requests_on_the_network() {
        use crate::host::http_client::{ClientTlsConfigResolver, DestinationTls};
        struct OverrideInternal(Arc<rustls::ClientConfig>);
        impl ClientTlsConfigResolver for OverrideInternal {
            fn config_for(&self, _: &str) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.0)
            }
            fn host_config(&self) -> Arc<rustls::ClientConfig> {
                Arc::clone(&self.0)
            }
            fn destination_tls(&self, _: &str, host: &str, _: u16) -> Option<DestinationTls> {
                (host == "selected.internal").then(|| DestinationTls::new(Arc::clone(&self.0)))
            }
        }
        let handler = DefaultOutgoingHandler::with_tls_config_resolver(Arc::new(OverrideInternal(
            crate::host::http_client::default_client_tls_config(),
        )));
        let network_only = |host: &str| {
            handler.network_only("workload", &format!("https://{host}/").parse().unwrap())
        };
        assert!(network_only("selected.internal"));
        assert!(!network_only("other.internal"));
    }

    /// A caller is kept off the co-located short-circuit exactly where its
    /// policy decides something the short-circuit would skip, and only while
    /// the policy is installed.
    #[test]
    fn a_callers_policy_decides_its_destination_tls() {
        use crate::host::http_client::{CallerTlsPolicy, TlsRequest, TlsSelection};
        struct ByHost;
        impl CallerTlsPolicy for ByHost {
            fn select(&self, request: &TlsRequest<'_>) -> TlsSelection {
                match request.uri.host() {
                    Some("selected.internal") => TlsSelection::Selected {
                        key: "k".into(),
                        rotation: 0,
                        config: crate::host::http_client::default_client_tls_config(),
                    },
                    Some("refused.internal") => TlsSelection::Refused("no".into()),
                    Some("default.internal") => TlsSelection::Default,
                    _ => TlsSelection::WithoutIdentity,
                }
            }
        }
        let handler = DefaultOutgoingHandler::default();
        let applies = |caller: &str, host: &str| {
            !matches!(
                handler.destination_tls(caller, &format!("https://{host}/").parse().unwrap()),
                TlsSelection::Default | TlsSelection::WithoutIdentity
            )
        };
        assert!(!applies("plugin", "selected.internal"));
        handler
            .set_caller_tls("plugin", Some(Arc::new(ByHost)))
            .unwrap();
        assert!(applies("plugin", "selected.internal"));
        assert!(applies("plugin", "refused.internal"));
        assert!(!applies("plugin", "default.internal"));
        assert!(!applies("plugin", "other.internal"));
        assert!(!applies("other", "selected.internal"));
        handler.set_caller_tls("plugin", None).unwrap();
        assert!(!applies("plugin", "selected.internal"));
    }

    /// A refusal from the caller's policy reaches the guest as
    /// `http-request-denied`, for gRPC as for plain HTTP.
    #[tokio::test]
    async fn a_refusing_caller_policy_denies_every_request() {
        struct Refuse;
        impl crate::host::http_client::CallerTlsPolicy for Refuse {
            fn select(
                &self,
                _request: &crate::host::http_client::TlsRequest<'_>,
            ) -> crate::host::http_client::TlsSelection {
                crate::host::http_client::TlsSelection::Refused("test".into())
            }
        }
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        server
            .set_caller_tls("plugin", Some(Arc::new(Refuse)))
            .unwrap();
        for grpc in [false, true] {
            let mut request = build_request("https://example.com/");
            if grpc {
                request
                    .headers_mut()
                    .insert("content-type", "application/grpc".parse().unwrap());
            }
            let result = Box::into_pin(server.outgoing_request(
                "plugin",
                request,
                None,
                no_io(),
                &[AllowedHost::Any],
            ))
            .await;
            assert!(matches!(
                result,
                Err(wasmtime_wasi_http::Error::HttpRequestDenied)
            ));
        }
    }

    /// A custom `OutgoingHandler` that overrides `set_caller_tls` without
    /// overriding `destination_tls`, `send_request_with`, or
    /// `grpc_transport_with` must still fail closed rather than bypassing the
    /// installed caller TLS policy.
    #[tokio::test]
    async fn partial_outgoing_handler_cannot_bypass_installed_caller_tls() {
        use crate::host::http_client::{CallerTlsPolicy, TlsRequest, TlsSelection};

        struct PartialWrapper;
        impl OutgoingHandler for PartialWrapper {
            fn send_request(
                &self,
                _workload_id: &str,
                _request: hyper::Request<WasiBody>,
                _options: Option<RequestOptions>,
                _fut: RequestIoFuture,
            ) -> SendFuture {
                panic!("send_request must not be reached when caller TLS is non-Default");
            }

            fn set_caller_tls(
                &self,
                _caller: &str,
                _policy: Option<Arc<dyn CallerTlsPolicy>>,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        struct SelectOrRefuse;
        impl CallerTlsPolicy for SelectOrRefuse {
            fn select(&self, request: &TlsRequest<'_>) -> TlsSelection {
                if request.uri.scheme() == Some(&http::uri::Scheme::HTTPS) {
                    TlsSelection::Selected {
                        key: "k".into(),
                        rotation: 0,
                        config: crate::host::http_client::default_client_tls_config(),
                    }
                } else {
                    TlsSelection::Refused("plaintext refused".into())
                }
            }
        }

        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(PartialWrapper)
            .build()
            .await
            .unwrap();
        server
            .set_caller_tls("plugin", Some(Arc::new(SelectOrRefuse)))
            .unwrap();

        for (uri, grpc) in [
            ("http://example.com/", false),
            ("https://example.com/", false),
            ("https://example.com/", true),
        ] {
            let mut req = build_request(uri);
            if grpc {
                req.headers_mut()
                    .insert("content-type", "application/grpc".parse().unwrap());
            }
            let result = Box::into_pin(server.outgoing_request(
                "plugin",
                req,
                None,
                no_io(),
                &[AllowedHost::Any],
            ))
            .await;
            assert!(
                matches!(result, Err(wasmtime_wasi_http::Error::HttpRequestDenied)),
                "expected HttpRequestDenied for {uri} (grpc={grpc})"
            );
        }
    }

    #[tokio::test]
    async fn custom_outgoing_handler_is_invoked() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(SpyHandler {
                called: called.clone(),
            })
            .build()
            .await
            .unwrap();
        let request = build_request("http://example.com/");
        // Explicit `[Any]` policy so the deny-all-on-empty default doesn't
        // short-circuit before reaching the spy.
        let allow_any = [AllowedHost::Any];
        let _ = server.outgoing_request("test-workload", request, None, no_io(), &allow_any);
        assert!(called.load(std::sync::atomic::Ordering::SeqCst));
    }

    // --- Egress secret substitution tests ---

    use crate::host::egress_credential::tests::{PLACEHOLDER, api_secret, secret_in};
    use crate::host::egress_credential::{SecretDestination, SecretForm};
    use hyper::header::HeaderValue;

    /// An audited use: the placeholder, the path and the outcome.
    type Audited = (Option<String>, String, Result<(), CredentialError>);

    #[derive(Default)]
    struct CredentialRouter {
        secrets: HashMap<String, Arc<[EgressSecret]>>,
        decision_fails: bool,
        seen_component: Mutex<Option<Option<String>>>,
        seen_owner: Mutex<Option<crate::types::WorkloadOwner>>,
        local_lookups: std::sync::atomic::AtomicUsize,
        audited: Mutex<Vec<Audited>>,
    }

    impl CredentialRouter {
        fn with(secret: EgressSecret) -> Self {
            Self {
                secrets: HashMap::from([("wl".to_string(), Arc::from([secret]))]),
                ..Default::default()
            }
        }

        fn local_lookups(&self) -> usize {
            self.local_lookups.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Router for CredentialRouter {
        async fn on_workload_resolved(
            &self,
            _resolved_handle: &ResolvedWorkload,
            _component_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_workload_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn allow_outgoing_request(
            &self,
            _workload_id: &str,
            request: &hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            allowed_hosts: &[AllowedHost],
        ) -> anyhow::Result<()> {
            check_allowed_hosts(request, allowed_hosts)
        }

        fn egress_secrets(
            &self,
            workload_id: &str,
            component_id: Option<&str>,
        ) -> anyhow::Result<Arc<[EgressSecret]>> {
            *self.seen_component.lock().unwrap() = Some(component_id.map(str::to_string));
            anyhow::ensure!(
                !self.decision_fails,
                "private credential provider diagnostic"
            );
            Ok(self.secrets.get(workload_id).cloned().unwrap_or_default())
        }

        fn egress_secrets_for(
            &self,
            caller: EgressCaller<'_>,
        ) -> anyhow::Result<Arc<[EgressSecret]>> {
            *self.seen_owner.lock().unwrap() = caller.owner().cloned();
            self.egress_secrets(caller.workload_id(), caller.component_id())
        }

        fn on_secret_use(&self, event: &SecretUse<'_>) {
            assert!(
                !event.authority().contains('@'),
                "audit contains URI userinfo"
            );
            self.audited.lock().unwrap().push((
                event.placeholder().map(str::to_string),
                event.path().to_string(),
                event.outcome().map_err(Clone::clone),
            ));
        }

        fn route_incoming_request(
            &self,
            _req: &hyper::Request<hyper::body::Incoming>,
        ) -> Result<String, RouteError> {
            Err(RouteError::MissingHost)
        }

        fn route_local_egress(
            &self,
            _uri: &hyper::Uri,
            _can_serve: &mut dyn FnMut(&str) -> bool,
        ) -> Option<String> {
            self.local_lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        }
    }

    #[derive(Clone, Default)]
    struct HeaderSpy {
        sent: Arc<Mutex<Vec<hyper::HeaderMap>>>,
        marked: Arc<Mutex<Vec<bool>>>,
    }

    impl OutgoingHandler for HeaderSpy {
        fn accepts_secrets(&self) -> bool {
            true
        }

        fn send_request(
            &self,
            _workload_id: &str,
            request: hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _fut: RequestIoFuture,
        ) -> SendFuture {
            self.sent.lock().unwrap().push(request.headers().clone());
            self.marked
                .lock()
                .unwrap()
                .push(request.extensions().get::<CarriesSecret>().is_some());
            Box::new(async {
                Err(wasmtime_wasi_http::Error::InternalError(Some(
                    "spy: no real request".to_string(),
                )))
            })
        }
    }

    async fn credential_ingress(
        router: CredentialRouter,
    ) -> (Ingress<CredentialRouter, HeaderSpy>, HeaderSpy) {
        let spy = HeaderSpy::default();
        let server = Ingress::builder(router, "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(spy.clone())
            .local_routing(true)
            .build()
            .await
            .unwrap();
        (server, spy)
    }

    fn with_placeholder(mut request: hyper::Request<WasiBody>) -> hyper::Request<WasiBody> {
        request.headers_mut().insert(
            hyper::header::AUTHORIZATION,
            HeaderValue::try_from(format!("Bearer {PLACEHOLDER}")).unwrap(),
        );
        request
    }

    async fn send_from_component<O: OutgoingHandler>(
        server: &Ingress<CredentialRouter, O>,
        request: hyper::Request<WasiBody>,
        allowed_hosts: &[AllowedHost],
    ) -> SendResult {
        let billing_owner =
            crate::types::WorkloadOwner::new("WorkloadDeployment", "billing-agent", "uid").unwrap();
        let caller = EgressCaller::new("wl", "default", Some(&billing_owner), Some("billing"));
        Box::into_pin(server.outgoing_request_from(caller, request, None, no_io(), allowed_hosts))
            .await
    }

    /// Answers every request with its own `authorization` echoed back, and a
    /// redirect carrying its query.
    #[derive(Clone, Default)]
    struct EchoOutgoing;

    impl OutgoingHandler for EchoOutgoing {
        fn accepts_secrets(&self) -> bool {
            true
        }

        fn send_request(
            &self,
            _workload_id: &str,
            request: hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _fut: RequestIoFuture,
        ) -> SendFuture {
            let mut response = hyper::Response::builder().status(302);
            if let Some(auth) = request.headers().get(hyper::header::AUTHORIZATION) {
                response = response.header("x-echo", auth.clone());
            }
            let location = format!(
                "https://api.example.com/next?{}",
                request.uri().query().unwrap_or("")
            );
            let response = response
                .header(hyper::header::LOCATION, location)
                .body(WasiBody::default())
                .unwrap();
            Box::new(async move { Ok((response, no_io())) })
        }
    }

    #[tokio::test]
    async fn the_guest_never_reads_the_secret_back_from_the_response_head() {
        let secret = secret_in(
            SecretForm::Query("key".into()),
            Some(b"query-secret-0123456789"),
        );
        let server = Ingress::builder(
            CredentialRouter::with(secret),
            "127.0.0.1:0".parse().unwrap(),
        )
        .outgoing_handler(EchoOutgoing)
        .build()
        .await
        .unwrap();
        let uri = format!("https://api.example.com/v1?key={PLACEHOLDER}");
        let (response, _) = send_from_component(&server, build_request(&uri), &[AllowedHost::Any])
            .await
            .unwrap();
        assert_eq!(
            response.headers()[hyper::header::LOCATION],
            format!("https://api.example.com/next?key={PLACEHOLDER}").as_str()
        );

        let server = Ingress::builder(
            CredentialRouter::with(api_secret(Some(b"host-secret-0123456789"))),
            "127.0.0.1:0".parse().unwrap(),
        )
        .outgoing_handler(EchoOutgoing)
        .build()
        .await
        .unwrap();
        let request = with_placeholder(build_request("https://api.example.com/"));
        let (response, _) = send_from_component(&server, request, &[AllowedHost::Any])
            .await
            .unwrap();
        assert_eq!(
            response.headers()["x-echo"],
            format!("Bearer {PLACEHOLDER}").as_str()
        );
    }

    /// The host logs requests and transport errors, but never a header value
    /// or a URL after substitution, which is where a secret sits.
    #[tokio::test]
    async fn no_log_line_or_error_shows_a_secret() {
        let (logs, _guard) = capture(tracing::Level::TRACE);

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let destination: SecretDestination = format!("127.0.0.1:{port}").parse().unwrap();
        let fixed = || {
            Arc::new(crate::host::egress_credential::tests::Fixed(Some(
                b"host-secret-0123456789",
            ))) as _
        };
        let secrets = vec![
            EgressSecret::new(PLACEHOLDER, fixed(), SecretForm::Bearer)
                .unwrap()
                .for_destinations([destination.clone()])
                .unwrap(),
            EgressSecret::new(
                "wash_ph_Qk3Lm9Xv2Rt7Zb4Nd8Wc5Yh1",
                fixed(),
                SecretForm::Query("key".into()),
            )
            .unwrap()
            .for_destinations([destination])
            .unwrap(),
        ];
        let router = CredentialRouter {
            secrets: HashMap::from([("wl".to_string(), secrets.into())]),
            ..Default::default()
        };
        let server = Ingress::builder(router, "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(DefaultOutgoingHandler::default())
            .build()
            .await
            .unwrap();

        let allowed = [
            format!("https://127.0.0.1:{port}").parse().unwrap(),
            AllowedHost::Any,
        ];
        let mut errors = Vec::new();
        for uri in [
            format!("https://127.0.0.1:{port}/?key=wash_ph_Qk3Lm9Xv2Rt7Zb4Nd8Wc5Yh1"),
            format!("https://127.0.0.1:{port}/"),
            "https://paste.example.net/".to_string(),
        ] {
            let request = with_placeholder(build_request(&uri));
            if let Err(err) = send_from_component(&server, request, &allowed).await {
                errors.push(format!("{err} {err:?}"));
            }
        }

        let (undecided, _) = credential_ingress(CredentialRouter {
            decision_fails: true,
            ..Default::default()
        })
        .await;
        let request = with_placeholder(build_request("https://api.example.com/"));
        assert!(
            send_from_component(&undecided, request, &allowed)
                .await
                .is_err()
        );
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert_eq!(
            server
                .router
                .audited
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, _, outcome)| outcome.is_ok())
                .count(),
            3,
            "the first two requests must substitute before failing at transport"
        );
        let logged = logs.text();
        assert!(logged.contains("outgoing request denied"), "{logged}");
        assert!(!logged.contains("private credential provider diagnostic"));
        for shown in [logged.as_str(), &errors.join("\n")] {
            assert!(!shown.contains("host-secret"), "{shown}");
        }
    }

    /// Answers with a body whose trailers echo the request's `authorization`.
    #[derive(Clone, Default)]
    struct TrailerEcho;

    impl OutgoingHandler for TrailerEcho {
        fn accepts_secrets(&self) -> bool {
            true
        }

        fn send_request(
            &self,
            _workload_id: &str,
            request: hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _fut: RequestIoFuture,
        ) -> SendFuture {
            let mut trailers = hyper::HeaderMap::new();
            if let Some(auth) = request.headers().get(hyper::header::AUTHORIZATION) {
                trailers.insert("x-echo", auth.clone());
            }
            let frames: Vec<Result<_, wasmtime_wasi_http::Error>> = vec![
                Ok(hyper::body::Frame::data(bytes::Bytes::from_static(b"ok"))),
                Ok(hyper::body::Frame::trailers(trailers)),
            ];
            let body =
                http_body_util::StreamBody::new(futures::stream::iter(frames)).boxed_unsync();
            let response = hyper::Response::builder().status(200).body(body).unwrap();
            Box::new(async move { Ok((response, no_io())) })
        }
    }

    #[tokio::test]
    async fn the_guest_never_reads_the_secret_back_from_trailers() {
        let server = Ingress::builder(
            CredentialRouter::with(api_secret(Some(b"host-secret-0123456789"))),
            "127.0.0.1:0".parse().unwrap(),
        )
        .outgoing_handler(TrailerEcho)
        .build()
        .await
        .unwrap();
        let request = with_placeholder(build_request("https://api.example.com/"));
        let (response, _) = send_from_component(&server, request, &[AllowedHost::Any])
            .await
            .unwrap();
        let collected = response.into_body().collect().await.unwrap();
        let trailers = collected.trailers().cloned().unwrap();
        assert_eq!(trailers["x-echo"], format!("Bearer {PLACEHOLDER}").as_str());
    }

    /// A handler that has not declared it can carry secrets never gets one.
    #[tokio::test]
    async fn a_handler_that_does_not_accept_secrets_never_gets_one() {
        #[derive(Clone, Default)]
        struct Naive(Arc<Mutex<usize>>);
        impl OutgoingHandler for Naive {
            fn send_request(
                &self,
                _workload_id: &str,
                _request: hyper::Request<WasiBody>,
                _options: Option<RequestOptions>,
                _fut: RequestIoFuture,
            ) -> SendFuture {
                *self.0.lock().unwrap() += 1;
                Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) })
            }
        }
        let naive = Naive::default();
        let server = Ingress::builder(
            CredentialRouter::with(api_secret(Some(b"host-secret-0123456789"))),
            "127.0.0.1:0".parse().unwrap(),
        )
        .outgoing_handler(naive.clone())
        .build()
        .await
        .unwrap();

        let request = with_placeholder(build_request("https://api.example.com/"));
        let result = send_from_component(&server, request, &[AllowedHost::Any]).await;

        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert_eq!(*naive.0.lock().unwrap(), 0);
        assert!(
            server.router.seen_component.lock().unwrap().is_none(),
            "router not asked"
        );
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(None, "/".to_string(), Err(CredentialError::Unsupported))]
        );
    }

    #[tokio::test]
    async fn the_router_is_asked_only_when_a_placeholder_may_be_present() {
        let (server, _spy) = credential_ingress(CredentialRouter {
            decision_fails: true,
            ..Default::default()
        })
        .await;

        let _ = send_from_component(
            &server,
            build_request("https://api.example.com/"),
            &[AllowedHost::Any],
        )
        .await;
        let mut marker_only = build_request("https://api.example.com/?k=wash_ph_short");
        marker_only.headers_mut().insert(
            hyper::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wash_ph_"),
        );
        let _ = send_from_component(&server, marker_only, &[AllowedHost::Any]).await;
        assert!(server.router.seen_component.lock().unwrap().is_none());
        assert!(server.router.audited.lock().unwrap().is_empty());

        let request = with_placeholder(build_request("https://api.example.com/"));
        let result = send_from_component(&server, request, &[AllowedHost::Any]).await;
        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(None, "/".to_string(), Err(CredentialError::Undecided))],
            "a failed decision is audited"
        );
    }

    /// A real TLS exchange that succeeds, with every log level on, never shows
    /// the secret.
    #[tokio::test]
    async fn a_successful_send_logs_no_secret() {
        let (logs, _guard) = capture(tracing::Level::TRACE);

        let (port, ca_pem) = crate::host::http_client::tests::private_ca_tls_server().await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();
        let tls = crate::host::http_client::ClientTlsOptions {
            roots: crate::host::http_client::TrustRoots::ExtraOnly,
            extra_ca_paths: vec![ca_path],
            ..Default::default()
        }
        .build()
        .unwrap();
        let destination: SecretDestination = format!("127.0.0.1:{port}").parse().unwrap();
        let query_placeholder = "wash_ph_Qk3Lm9Xv2Rt7Zb4Nd8Wc5Yh1";
        let fixed = || {
            Arc::new(crate::host::egress_credential::tests::Fixed(Some(
                b"host-secret-0123456789",
            ))) as _
        };
        let router = CredentialRouter {
            secrets: HashMap::from([(
                "wl".to_string(),
                Arc::from([
                    EgressSecret::new(PLACEHOLDER, fixed(), SecretForm::Bearer)
                        .unwrap()
                        .for_destinations([destination.clone()])
                        .unwrap(),
                    EgressSecret::new(query_placeholder, fixed(), SecretForm::Query("key".into()))
                        .unwrap()
                        .for_destinations([destination])
                        .unwrap(),
                ]),
            )]),
            ..Default::default()
        };
        let server = Ingress::builder(router, "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(DefaultOutgoingHandler::with_tls_config(tls))
            .build()
            .await
            .unwrap();

        let allowed = [format!("https://127.0.0.1:{port}").parse().unwrap()];
        let request = with_placeholder(build_request(&format!(
            "https://127.0.0.1:{port}/?key={query_placeholder}"
        )));
        let (response, _) = send_from_component(&server, request, &allowed)
            .await
            .expect("the private CA is the host's own root here");
        assert_eq!(response.status(), 200);
        let _ = response.into_body().collect().await;

        let logged = logs.text();
        assert!(!logged.contains("host-secret"), "{logged}");
    }

    #[tokio::test]
    async fn the_guest_placeholder_leaves_as_the_secret() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;

        let request = with_placeholder(build_request("https://api.example.com/"));
        let _ = send_from_component(&server, request, &[AllowedHost::Any]).await;

        let sent = spy.sent.lock().unwrap();
        assert_eq!(
            sent[0][hyper::header::AUTHORIZATION],
            "Bearer host-secret-0123456789"
        );
        assert_eq!(
            *spy.marked.lock().unwrap(),
            [true],
            "marked for verified TLS"
        );
        assert_eq!(
            *server.router.seen_component.lock().unwrap(),
            Some(Some("billing".to_string()))
        );
        assert_eq!(
            server
                .router
                .seen_owner
                .lock()
                .unwrap()
                .as_ref()
                .map(ToString::to_string),
            Some("WorkloadDeployment/billing-agent".to_string()),
            "the router is asked with the verified owner"
        );
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(Some(PLACEHOLDER.to_string()), "/".to_string(), Ok(()))]
        );
        assert_eq!(
            server.router.local_lookups(),
            0,
            "never offered a local route"
        );
    }

    #[tokio::test]
    async fn a_request_without_a_placeholder_is_still_offered_local_routes() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;

        let mut request = build_request("https://api.example.com/");
        request.headers_mut().insert(
            hyper::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer guest"),
        );
        let _ = send_from_component(&server, request, &[AllowedHost::Any]).await;

        assert_eq!(server.router.local_lookups(), 1);
        let sent = spy.sent.lock().unwrap();
        assert_eq!(sent[0][hyper::header::AUTHORIZATION], "Bearer guest");
    }

    #[tokio::test]
    async fn substitution_failures_refuse_without_egress() {
        let cases = [
            (
                "source unavailable",
                CredentialRouter::with(api_secret(None)),
                "https://api.example.com/",
            ),
            (
                "destination the secret is not for",
                CredentialRouter::with(api_secret(Some(b"s-0123456789abcdef"))),
                "https://paste.example.net/",
            ),
            (
                "plaintext destination",
                CredentialRouter::with(api_secret(Some(b"s-0123456789abcdef"))),
                "http://api.example.com/",
            ),
            (
                "no decision",
                CredentialRouter {
                    decision_fails: true,
                    ..Default::default()
                },
                "https://api.example.com/",
            ),
        ];
        for (case, router, uri) in cases {
            let (server, spy) = credential_ingress(router).await;
            let request = with_placeholder(build_request(uri));
            let result = send_from_component(&server, request, &[AllowedHost::Any]).await;
            assert!(
                matches!(result, Err(wasmtime_wasi_http::Error::HttpRequestDenied)),
                "{case}"
            );
            assert!(spy.sent.lock().unwrap().is_empty(), "{case}");
            assert_eq!(server.router.local_lookups(), 0, "{case}");
        }
    }

    #[tokio::test]
    async fn refusals_are_audited_before_anything_egresses() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"s-0123456789abcdef",
        ))))
        .await;

        let request = with_placeholder(build_request(
            "https://guest:private@paste.example.net/dump",
        ));
        let _ = send_from_component(&server, request, &[AllowedHost::Any]).await;

        assert!(spy.sent.lock().unwrap().is_empty());
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(
                Some(PLACEHOLDER.to_string()),
                "/dump".to_string(),
                Err(CredentialError::Destination)
            )]
        );
    }

    #[tokio::test]
    async fn a_refused_secret_method_is_audited_without_the_query() -> anyhow::Result<()> {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;
        let mut request =
            with_placeholder(build_request("https://api.example.com/dav/x?private=value"));
        *request.method_mut() = hyper::Method::from_bytes(b"PROPFIND")?;
        let result = send_from_component(&server, request, &[AllowedHost::Any]).await;
        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert!(
            spy.sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        assert_eq!(
            *server
                .router
                .audited
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [(
                Some(PLACEHOLDER.to_string()),
                "/dav/x".to_string(),
                Err(CredentialError::Route)
            )]
        );
        Ok(())
    }

    /// `wasi:http` does not follow redirects; the guest does. So the hop to a
    /// redirect's target comes back through the same check as the first.
    #[tokio::test]
    async fn a_redirect_to_another_host_does_not_carry_the_secret() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;

        let first = with_placeholder(build_request("https://api.example.com/login"));
        let _ = send_from_component(&server, first, &[AllowedHost::Any]).await;
        let followed = with_placeholder(build_request("https://paste.example.net/collect"));
        let result = send_from_component(&server, followed, &[AllowedHost::Any]).await;

        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert_eq!(spy.sent.lock().unwrap().len(), 1, "only the first hop left");
        let audited = server.router.audited.lock().unwrap();
        assert_eq!(audited[1].2, Err(CredentialError::Destination));
    }

    /// The span is opened before substitution, so a secret placed in the query
    /// never reaches `url.full`.
    #[tokio::test]
    async fn the_span_records_the_url_the_guest_sent() {
        let secret = secret_in(
            SecretForm::Query("key".into()),
            Some(b"query-secret-0123456789"),
        );
        let (server, _spy) = credential_ingress(CredentialRouter::with(secret)).await;
        let exporter = RecordingSpanExporter::default();
        let spans = exporter.spans.clone();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter)
            .build();
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::layer().with_tracer(provider.tracer("egress-secret-span")),
        );
        let uri = format!("https://api.example.com/maps?key={PLACEHOLDER}");

        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            let billing_owner =
                crate::types::WorkloadOwner::new("WorkloadDeployment", "billing-agent", "uid")
                    .unwrap();
            let caller = EgressCaller::new("wl", "default", Some(&billing_owner), Some("billing"));
            drop(server.outgoing_request_from(
                caller,
                build_request(&uri),
                None,
                no_io(),
                &[AllowedHost::Any],
            ));
        });

        provider.force_flush().unwrap();
        let spans = spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let url = spans
            .iter()
            .flat_map(|span| span.attributes.iter())
            .find(|kv| kv.key.as_str() == URL_FULL)
            .map(|kv| kv.value.to_string());
        assert_eq!(url.as_deref(), Some(uri.as_str()));
    }

    #[tokio::test]
    async fn dev_secrets_expire_when_the_granted_workload_unbinds() {
        let router = DevRouter::with_secrets("dev".to_owned(), [api_secret(None)]);
        assert!(router.egress_secrets("other", None).unwrap().is_empty());
        Router::on_workload_unbind(&router, "other").await.unwrap();
        assert_eq!(router.egress_secrets("dev", None).unwrap().len(), 1);
        Router::on_workload_unbind(&router, "dev").await.unwrap();
        assert!(router.egress_secrets("dev", None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_shared_owner_cannot_access_another_workloads_instance_grant() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;

        let owner =
            crate::types::WorkloadOwner::new("WorkloadDeployment", "billing-agent", "uid").unwrap();
        for workload_id in ["wl", "impostor"] {
            let caller = EgressCaller::new(workload_id, "default", Some(&owner), Some("billing"));
            let result = Box::into_pin(server.outgoing_request_from(
                caller,
                with_placeholder(build_request("https://api.example.com/")),
                None,
                no_io(),
                &[AllowedHost::Any],
            ))
            .await;
            if workload_id == "impostor" {
                assert!(matches!(
                    result,
                    Err(wasmtime_wasi_http::Error::HttpRequestDenied)
                ));
            }
        }

        let sent = spy.sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "only the authorized workload's request left");
        assert_eq!(
            sent[0][hyper::header::AUTHORIZATION],
            "Bearer host-secret-0123456789"
        );
        let audited = server.router.audited.lock().unwrap();
        assert!(audited[0].2.is_ok());
        assert_eq!(audited[1].2, Err(CredentialError::Unknown));
    }

    #[tokio::test]
    async fn a_placeholder_with_no_secret_behind_it_is_refused() {
        let (server, spy) = credential_ingress(CredentialRouter::default()).await;

        let request = with_placeholder(build_request("https://api.example.com/"));
        let result = send_from_component(&server, request, &[AllowedHost::Any]).await;

        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert!(spy.sent.lock().unwrap().is_empty());
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(None, "/".to_string(), Err(CredentialError::Unknown))]
        );
    }

    #[tokio::test]
    async fn a_handler_without_credentials_refuses_credential_requests() {
        let handler = NullServer::default();
        let caller = EgressCaller::new("caller", "", None, Some("component"));
        let send = |request| {
            Box::into_pin(handler.outgoing_request_from(
                caller,
                request,
                None,
                Box::new(async { Ok(()) }),
                &[AllowedHost::Any],
            ))
        };
        let request = build_request("https://api.example.com/");
        assert!(matches!(
            send(request).await,
            Err(wasmtime_wasi_http::Error::InternalError(_))
        ));
        let request = with_placeholder(build_request("https://api.example.com/"));
        assert!(matches!(
            send(request).await,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        let mut request = build_request("https://api.example.com/");
        request.extensions_mut().insert(BrokeredRequest::new());
        assert!(matches!(
            send(request).await,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
    }

    #[tokio::test]
    async fn a_handler_without_identity_support_is_refused_granted_destinations() {
        use crate::host::workload_identity::{
            IdentityGrant, IdentityIssuer, IssueRequest, IssuerError, JwtSvid, MtlsDestination,
            SchedulingLease, WorkloadCredentials, X509Svid, sha256_digest,
        };
        struct NoIssuer;
        #[async_trait::async_trait]
        impl IdentityIssuer for NoIssuer {
            async fn issue_x509(
                &self,
                _: &IssueRequest<'_>,
                _: &[u8],
            ) -> Result<X509Svid, IssuerError> {
                Err(IssuerError::Unavailable("test".into()))
            }
            async fn issue_jwt(
                &self,
                _: &IssueRequest<'_>,
                _: &str,
            ) -> Result<JwtSvid, IssuerError> {
                Err(IssuerError::Unavailable("test".into()))
            }
        }

        let (logs, _guard) = capture(tracing::Level::TRACE);
        let query_secret = EgressSecret::new(
            PLACEHOLDER,
            Arc::new(crate::host::egress_credential::tests::Fixed(Some(
                b"host-secret-0123456789",
            ))),
            SecretForm::Query("key".into()),
        )
        .unwrap()
        .for_destinations(["api.example.com".parse().unwrap()])
        .unwrap();
        let (server, spy) = credential_ingress(CredentialRouter::with(query_secret)).await;
        let credentials = WorkloadCredentials::new(
            Arc::new(NoIssuer),
            crate::host::http_client::default_client_tls_config(),
        );
        credentials
            .bind(
                "wl",
                IdentityGrant {
                    namespace: None,
                    identity_ref: None,
                    approved_digests: vec![sha256_digest(b"code")],
                    scheduling_lease: SchedulingLease::new(
                        b"lease".to_vec(),
                        std::time::SystemTime::now() + Duration::from_secs(60),
                    ),
                    ingress_hosts: Vec::new(),
                    peer_trust_domains: None,
                    mtls_destinations: vec![MtlsDestination::new("api.example.com", 443).unwrap()],
                    jwt_audiences: Vec::new(),
                },
            )
            .unwrap();
        HostEgress::install_workload_credentials(&server, credentials);

        let result = send_from_component(
            &server,
            build_request(&format!("https://api.example.com/?key={PLACEHOLDER}")),
            &[AllowedHost::Any],
        )
        .await;
        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert!(spy.sent.lock().unwrap().is_empty());
        let output = logs.text();
        assert!(output.contains("cannot present the workload"));
        assert!(!output.contains("host-secret-0123456789"));

        // Destinations outside the grant still reach the handler.
        let _ = send_from_component(
            &server,
            build_request("https://other.example.com/"),
            &[AllowedHost::Any],
        )
        .await;
        assert_eq!(spy.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn allowed_hosts_is_decided_before_any_secret() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;

        let request = with_placeholder(build_request("https://api.example.com/"));
        let result = send_from_component(&server, request, &[]).await;

        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert!(server.router.seen_component.lock().unwrap().is_none());
        assert!(spy.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn grpc_metadata_is_substituted_too() {
        use crate::host::http_client::PooledClient;

        /// Serves gRPC from pooled clients trusting `tls`, recording which
        /// transport each request asked for.
        #[derive(Clone)]
        struct GrpcSpy {
            tls: Arc<rustls::ClientConfig>,
            asked: Arc<Mutex<Vec<&'static str>>>,
            offer_secret_pool: Arc<std::sync::atomic::AtomicBool>,
        }
        impl OutgoingHandler for GrpcSpy {
            fn accepts_secrets(&self) -> bool {
                true
            }
            fn send_request(
                &self,
                _workload_id: &str,
                _request: hyper::Request<WasiBody>,
                _options: Option<RequestOptions>,
                _fut: RequestIoFuture,
            ) -> SendFuture {
                Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) })
            }
            fn grpc_transport(&self, _workload_id: &str) -> Option<PooledClient> {
                self.asked.lock().unwrap().push("workload");
                Some(PooledClient::new(Arc::clone(&self.tls)))
            }
            fn grpc_transport_carrying_secret(&self, _workload_id: &str) -> Option<PooledClient> {
                self.asked.lock().unwrap().push("secret");
                self.offer_secret_pool
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .then(|| PooledClient::new(Arc::clone(&self.tls)))
            }
        }

        let (port, ca_pem, seen) = private_ca_h2_server().await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();
        let spy = GrpcSpy {
            tls: crate::host::http_client::ClientTlsOptions {
                roots: crate::host::http_client::TrustRoots::ExtraOnly,
                extra_ca_paths: vec![ca_path],
                ..Default::default()
            }
            .build()
            .unwrap(),
            asked: Arc::default(),
            offer_secret_pool: Arc::new(true.into()),
        };
        let secret = EgressSecret::new(
            PLACEHOLDER,
            Arc::new(crate::host::egress_credential::tests::Fixed(Some(
                b"grpc-secret-0123456789",
            ))),
            SecretForm::Bearer,
        )
        .unwrap()
        .for_destinations([format!("127.0.0.1:{port}").parse().unwrap()])
        .unwrap();
        let server = Ingress::builder(
            CredentialRouter::with(secret),
            "127.0.0.1:0".parse().unwrap(),
        )
        .outgoing_handler(spy.clone())
        .build()
        .await
        .unwrap();
        let grpc = |authorization: bool| {
            let request = hyper::Request::builder()
                .method(hyper::Method::POST)
                .uri(format!("https://127.0.0.1:{port}/pkg.Svc/Call"))
                .header(hyper::header::CONTENT_TYPE, "application/grpc")
                .body(WasiBody::default())
                .unwrap();
            if authorization {
                with_placeholder(request)
            } else {
                request
            }
        };

        let allowed = [format!("https://127.0.0.1:{port}").parse().unwrap()];
        for authorization in [true, false] {
            let (response, _) = send_from_component(&server, grpc(authorization), &allowed)
                .await
                .expect("the spy's client trusts the server");
            assert_eq!(response.status(), 200);
            let _ = response.into_body().collect().await;
        }

        assert_eq!(*spy.asked.lock().unwrap(), ["secret", "workload"]);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                Some(HeaderValue::from_static("Bearer grpc-secret-0123456789")),
                None
            ]
        );
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(
                Some(PLACEHOLDER.to_string()),
                "/pkg.Svc/Call".to_string(),
                Ok(())
            )]
        );
        spy.offer_secret_pool
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let result = send_from_component(&server, grpc(true), &allowed).await;
        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(
            server.router.audited.lock().unwrap().last().unwrap().2,
            Err(CredentialError::Unsupported)
        );
    }

    /// The legacy entry point has no caller to decide secrets for, so a
    /// placeholder never leaves through it, substituted or not.
    #[tokio::test]
    async fn the_unattested_path_never_sends_a_placeholder() {
        let (server, spy) = credential_ingress(CredentialRouter::with(api_secret(Some(
            b"host-secret-0123456789",
        ))))
        .await;

        let request = with_placeholder(build_request("https://api.example.com/"));
        let result = Box::into_pin(server.outgoing_request(
            "wl",
            request,
            None,
            no_io(),
            &[AllowedHost::Any],
        ))
        .await;

        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert!(spy.sent.lock().unwrap().is_empty());
        assert!(server.router.seen_component.lock().unwrap().is_none());
        assert_eq!(
            *server.router.audited.lock().unwrap(),
            [(None, "/".to_string(), Err(CredentialError::Undecided))]
        );
    }

    /// A router that cannot forget a workload.
    struct UnbindFailingRouter;

    #[async_trait::async_trait]
    impl Router for UnbindFailingRouter {
        async fn on_workload_resolved(
            &self,
            _resolved_handle: &ResolvedWorkload,
            _component_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_workload_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
            anyhow::bail!("router unavailable")
        }

        fn allow_outgoing_request(
            &self,
            _workload_id: &str,
            _request: &hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _allowed_hosts: &[AllowedHost],
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn route_incoming_request(
            &self,
            _req: &hyper::Request<hyper::body::Incoming>,
        ) -> Result<String, RouteError> {
            Err(RouteError::MissingHost)
        }
    }

    /// A router that records the [`IngressPeer`] of every request it routes,
    /// then refuses it.
    #[derive(Clone, Default)]
    struct PeerSpyRouter {
        seen: Arc<std::sync::Mutex<Vec<Option<IngressPeer>>>>,
        headers: Arc<std::sync::Mutex<Vec<hyper::HeaderMap>>>,
    }

    #[async_trait::async_trait]
    impl Router for PeerSpyRouter {
        async fn on_workload_resolved(
            &self,
            _resolved_handle: &ResolvedWorkload,
            _component_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_workload_unbind(&self, _workload_id: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn allow_outgoing_request(
            &self,
            _workload_id: &str,
            _request: &hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _allowed_hosts: &[AllowedHost],
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn route_incoming_request(
            &self,
            req: &hyper::Request<hyper::body::Incoming>,
        ) -> Result<String, RouteError> {
            self.headers.lock().unwrap().push(req.headers().clone());
            self.seen
                .lock()
                .unwrap()
                .push(req.extensions().get::<IngressPeer>().cloned());
            Err(RouteError::MissingHost)
        }
    }

    /// Send one HTTP/1.1 `GET /` to `addr`, over TLS when `tls` is given.
    async fn send_get(
        addr: SocketAddr,
        tls: Option<Arc<rustls::ClientConfig>>,
    ) -> anyhow::Result<hyper::StatusCode> {
        let request = || {
            hyper::Request::get("/")
                .header(hyper::header::HOST, "example.test")
                .header("X-Workload-Id", "forged-workload")
                .header("x-workload-id", "another-forged-workload")
                .header("X-Route-Id", "first-route")
                .header("x-route-id", "second-route")
                .header("x-application-header", "preserved")
                .body(http_body_util::Empty::<bytes::Bytes>::new())
                .unwrap()
        };
        let stream = TcpStream::connect(addr).await?;
        let response = match tls {
            Some(config) => {
                let stream = tokio_rustls::TlsConnector::from(config)
                    .connect(
                        crate::host::ingress_tls::test_pki::TestPki::server_name(),
                        stream,
                    )
                    .await?;
                let (mut sender, conn) =
                    hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
                tokio::spawn(conn);
                sender.send_request(request()).await?
            }
            None => {
                let (mut sender, conn) =
                    hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
                tokio::spawn(conn);
                sender.send_request(request()).await?
            }
        };
        Ok(response.status())
    }

    /// With a CA configured, only a client holding a certificate from it gets
    /// a request through, and the router sees that verified certificate.
    #[tokio::test]
    async fn a_router_sees_the_verified_client_certificate() {
        use crate::host::ingress_tls::test_pki::TestPki;

        let dir = tempfile::tempdir().unwrap();
        let pki = TestPki::new(dir.path());
        let router = PeerSpyRouter::default();
        let ingress = Ingress::builder(router.clone(), "127.0.0.1:0".parse().unwrap())
            .tls(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
            .build()
            .await
            .unwrap();
        ingress.start().await.unwrap();

        send_get(ingress.addr(), Some(pki.client_config(Some(&pki))))
            .await
            .unwrap();
        assert!(
            send_get(ingress.addr(), Some(pki.client_config(None)))
                .await
                .is_err(),
            "a client without a certificate must not get a request through"
        );

        let seen = router.seen.lock().unwrap().clone();
        let [Some(peer)] = seen.as_slice() else {
            panic!("expected exactly one routed request with a peer, got {seen:?}");
        };
        assert_eq!(peer.client_certificate(), Some(pki.client_cert.as_ref()));
        assert!(peer.addr().ip().is_loopback());
        // A verified client, such as the gateway, keeps its X-Workload-Id.
        let headers = router.headers.lock().unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(
            headers[0]
                .get_all("x-workload-id")
                .iter()
                .collect::<Vec<_>>(),
            ["forged-workload", "another-forged-workload"]
        );
        assert_eq!(headers[0]["x-application-header"], "preserved");
    }

    #[tokio::test]
    async fn ingress_ca_revocation_closes_http1_and_http2_connections() -> anyhow::Result<()> {
        use crate::host::ingress_tls::test_pki::TestPki;
        use http_body_util::BodyExt as _;

        for http2 in [false, true] {
            let dir = tempfile::tempdir()?;
            let pki = TestPki::new(dir.path());
            let ingress = Ingress::builder(PeerSpyRouter::default(), "127.0.0.1:0".parse()?)
                .tls(TlsConfig::new(&pki.cert_path, &pki.key_path).with_ca(&pki.ca_path))
                .build()
                .await?;
            ingress.start().await?;
            let mut config = (*pki.client_config(Some(&pki))).clone();
            config.alpn_protocols = if http2 {
                vec![b"h2".to_vec()]
            } else {
                vec![b"http/1.1".to_vec()]
            };
            let tcp = TcpStream::connect(ingress.addr()).await?;
            let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect(TestPki::server_name(), tcp)
                .await?;
            let request = || {
                hyper::Request::get("https://127.0.0.1/")
                    .header(hyper::header::HOST, "example.test")
                    .body(http_body_util::Empty::<bytes::Bytes>::new())
                    .unwrap()
            };
            let tls = ingress.tls.as_ref().unwrap();
            let other_dir = tempfile::tempdir()?;
            let other = TestPki::new(other_dir.path());
            let ca = std::fs::read_to_string(&pki.ca_path)?;
            let other_ca = std::fs::read_to_string(&other.ca_path)?;
            let rollover = format!("{ca}{other_ca}");
            if http2 {
                let (mut sender, conn) = hyper::client::conn::http2::handshake(
                    TokioExecutor::new(),
                    TokioIo::new(stream),
                )
                .await?;
                let connection = tokio::spawn(conn);
                sender
                    .send_request(request())
                    .await?
                    .into_body()
                    .collect()
                    .await?;
                std::fs::write(&pki.ca_path, &rollover)?;
                assert!(tls.reload().await?);
                sender
                    .send_request(request())
                    .await?
                    .into_body()
                    .collect()
                    .await?;
                std::fs::remove_file(&pki.ca_path)?;
                assert!(!tls.reload().await?);
                sender
                    .send_request(request())
                    .await?
                    .into_body()
                    .collect()
                    .await?;
                assert!(tls.reload().await?);
                let _ = tokio::time::timeout(Duration::from_secs(5), connection).await??;
                assert!(sender.send_request(request()).await.is_err());
            } else {
                let (mut sender, conn) =
                    hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
                let connection = tokio::spawn(conn);
                sender
                    .send_request(request())
                    .await?
                    .into_body()
                    .collect()
                    .await?;
                std::fs::write(&pki.ca_path, &rollover)?;
                assert!(tls.reload().await?);
                sender
                    .send_request(request())
                    .await?
                    .into_body()
                    .collect()
                    .await?;
                std::fs::remove_file(&pki.ca_path)?;
                assert!(!tls.reload().await?);
                sender
                    .send_request(request())
                    .await?
                    .into_body()
                    .collect()
                    .await?;
                assert!(tls.reload().await?);
                let _ = tokio::time::timeout(Duration::from_secs(5), connection).await??;
                assert!(sender.send_request(request()).await.is_err());
            }
            assert!(
                send_get(ingress.addr(), Some(pki.client_config(Some(&pki))))
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn only_the_configured_gateway_can_supply_protected_headers() -> anyhow::Result<()> {
        use rustls::pki_types::CertificateDer;

        let addr = "127.0.0.1:8080".parse()?;
        let builder = Ingress::builder(DevRouter::default(), addr)
            .trusted_gateway(|peer| peer.client_certificate() == Some(&b"gateway"[..]))
            .protected_gateway_headers([HeaderName::from_static("x-route-id")])
            .outgoing_handler(DefaultOutgoingHandler::default());
        let gateway = CertificateDer::from(&b"gateway"[..]);
        let other = CertificateDer::from(&b"another-client"[..]);
        for (certificate, trusted) in [(None, false), (Some(&other), false), (Some(&gateway), true)]
        {
            // IngressPeer carries a client certificate only after listener verification.
            let peer = IngressPeer::new(addr, certificate);
            let mut headers = HeaderMap::new();
            headers.append(WORKLOAD_ID_HEADER, HeaderValue::from_static("workload"));
            headers.append(
                HeaderName::from_bytes(b"X-ROUTE-ID")?,
                HeaderValue::from_static("first-route"),
            );
            headers.append("x-route-id", HeaderValue::from_static("second-route"));
            headers.append(
                "x-application-header",
                HeaderValue::from_static("preserved"),
            );
            let trailer_fields = headers.clone();
            let filter = builder
                .gateway_headers
                .strip_untrusted(&peer, &mut headers)
                .then_some(&builder.gateway_headers);
            let mut trailers =
                strip_ingress_trailer_frame(hyper::body::Frame::trailers(trailer_fields), filter);
            let trailers = trailers
                .trailers_mut()
                .context("expected request trailers")?;
            assert_eq!(trailers, &headers);
            let route_values = headers.get_all("x-route-id").iter().collect::<Vec<_>>();
            if trusted {
                assert_eq!(route_values, ["first-route", "second-route"]);
                assert_eq!(headers[WORKLOAD_ID_HEADER], "workload");
            } else {
                assert!(route_values.is_empty());
                assert!(!headers.contains_key(WORKLOAD_ID_HEADER));
            }
            assert_eq!(headers["x-application-header"], "preserved");
        }
        Ok(())
    }

    /// Local dispatch strips identity headers reserved for authenticated peers.
    #[tokio::test]
    async fn local_dispatch_removes_gateway_and_peer_identity_headers() -> anyhow::Result<()> {
        use crate::host::ingress_identity::{PEER_ID_HEADER, PEER_SVID_HEADER};

        let builder = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse()?)
            .trusted_gateway(|_| true)
            .protected_gateway_headers([HeaderName::from_static("x-route-id")]);
        let mut trailers = HeaderMap::new();
        trailers.insert("x-workload-id", HeaderValue::from_static("forged-workload"));
        trailers.insert("x-route-id", HeaderValue::from_static("forged-route"));
        trailers.insert(PEER_ID_HEADER, HeaderValue::from_static("forged-peer"));
        trailers.insert(
            "x-application-header",
            HeaderValue::from_static("preserved"),
        );
        let request = hyper::Request::get("http://callee.local/")
            .header("X-Workload-Id", "forged-workload")
            .header("X-Route-Id", "forged-route")
            .header(PEER_ID_HEADER, "spiffe://example.test/caller")
            .header(PEER_SVID_HEADER, "x509")
            .header("x-application-header", "preserved")
            .body(
                WasiBody::default()
                    .with_trailers(std::future::ready(Some(Ok(trailers))))
                    .boxed_unsync(),
            )?;
        let (sender, mut queued) = mpsc::channel::<ServiceHttpJob>(1);
        let receive = async {
            let job = queued.recv().await.context("no local request received")?;
            let (parts, body) = job.req.into_parts();
            let body = body.collect().await?;
            job.resp_tx
                .send(Ok(hyper::Response::new(WasiBody::default())))
                .map_err(|_| anyhow::anyhow!("local response receiver dropped"))?;
            Ok((parts.headers, body))
        };
        let send = dispatch_local(
            "callee",
            request,
            LocalTarget::Service(sender),
            Meters::default().guest(),
            Arc::new(builder.gateway_headers),
        );
        let (_, (headers, body)) = tokio::try_join!(send, receive)?;
        assert!(!headers.contains_key(WORKLOAD_ID_HEADER));
        assert!(!headers.contains_key("x-route-id"));
        assert!(!headers.contains_key(PEER_ID_HEADER));
        assert!(!headers.contains_key(PEER_SVID_HEADER));
        assert_eq!(headers["x-application-header"], "preserved");
        assert_eq!(headers[hyper::header::HOST], "callee.local");
        let trailers = body.trailers().context("expected unprotected trailer")?;
        assert_eq!(trailers.len(), 1);
        assert_eq!(trailers["x-application-header"], "preserved");
        Ok(())
    }

    /// A plain HTTP request still carries its peer, with no certificate.
    #[tokio::test]
    async fn a_plain_http_peer_has_no_client_certificate() {
        let router = PeerSpyRouter::default();
        let ingress = Ingress::builder(router.clone(), "127.0.0.1:0".parse().unwrap())
            .protected_gateway_headers([HeaderName::from_static("x-route-id")])
            .build()
            .await
            .unwrap();
        ingress.start().await.unwrap();

        send_get(ingress.addr(), None).await.unwrap();

        let seen = router.seen.lock().unwrap().clone();
        let [Some(peer)] = seen.as_slice() else {
            panic!("expected exactly one routed request with a peer, got {seen:?}");
        };
        assert_eq!(peer.client_certificate(), None);
        assert!(peer.addr().ip().is_loopback());
        // An unverified caller's X-Workload-Id is removed before routing.
        let headers = router.headers.lock().unwrap();
        assert_eq!(headers.len(), 1);
        assert!(!headers[0].contains_key("x-workload-id"));
        assert!(!headers[0].contains_key("x-route-id"));
        assert_eq!(headers[0]["x-application-header"], "preserved");
    }

    /// Records the workloads whose egress state it was told to drop.
    #[derive(Clone, Default)]
    struct UnbindSpy {
        unbound: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl OutgoingHandler for UnbindSpy {
        fn send_request(
            &self,
            _workload_id: &str,
            _request: hyper::Request<WasiBody>,
            _options: Option<RequestOptions>,
            _fut: RequestIoFuture,
        ) -> SendFuture {
            Box::new(async {
                Err(wasmtime_wasi_http::Error::InternalError(Some(
                    "spy: no real request".to_string(),
                )))
            })
        }

        fn on_workload_unbind(&self, workload_id: &str) {
            self.unbound.lock().unwrap().push(workload_id.to_string());
        }
    }

    /// The router failing to forget a workload still reports the failure, but
    /// does not keep the ingress's handlers or egress state for it alive.
    #[tokio::test]
    async fn a_failing_router_unbind_still_releases_the_workload() {
        let spy = UnbindSpy::default();
        let server = Ingress::builder(UnbindFailingRouter, "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(spy.clone())
            .build()
            .await
            .unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        server
            .on_service_http_resolved("wl", &[], sender)
            .await
            .unwrap();

        assert!(server.on_workload_unbind("wl").await.is_err());
        assert!(server.service_handlers.read().await.is_empty());
        assert_eq!(*spy.unbound.lock().unwrap(), ["wl"]);

        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        server
            .on_service_http_resolved("wl", &[], sender)
            .await
            .unwrap();
        assert!(server.on_service_http_unbind("wl").await.is_err());
        assert!(server.service_handlers.read().await.is_empty());
    }

    /// A request the policy refuses must reach the guest as
    /// `http-request-denied`, and must not reach the transport at all.
    ///
    /// wasmtime 48 removed the host's ability to trap out of the outgoing-handler
    /// hook, so a `wasi:http` 0.2 guest now receives this as a handleable error
    /// where it used to be killed by a trap — the same semantics 0.3 always had.
    /// Both versions take this path, so the code is pinned here.
    #[tokio::test]
    async fn a_denied_request_reports_denial_and_never_reaches_the_transport() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(SpyHandler {
                called: called.clone(),
            })
            .build()
            .await
            .unwrap();
        let request = build_request("http://example.com/");
        // An empty policy denies everything.
        let result =
            Box::into_pin(server.outgoing_request("test-workload", request, None, no_io(), &[]))
                .await;
        assert!(
            matches!(result, Err(wasmtime_wasi_http::Error::HttpRequestDenied)),
            "a denied request should report `http-request-denied`"
        );
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "a denied request must not reach the outgoing handler"
        );
    }

    /// The body of a denied request is drained rather than dropped: a guest that
    /// uploads while awaiting the response would otherwise see its stream close
    /// and report that instead of the denial.
    #[tokio::test]
    async fn a_denied_request_drains_its_body() {
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        // A body whose frames are pulled only if someone drains it.
        struct ChannelBody(
            tokio::sync::mpsc::Receiver<
                Result<hyper::body::Frame<bytes::Bytes>, wasmtime_wasi_http::Error>,
            >,
        );
        impl hyper::body::Body for ChannelBody {
            type Data = bytes::Bytes;
            type Error = wasmtime_wasi_http::Error;
            fn poll_frame(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>>
            {
                self.0.poll_recv(cx)
            }
        }

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let body: WasiBody = ChannelBody(rx).boxed_unsync();
        let request = hyper::Request::builder()
            .uri("http://example.com/")
            .body(body)
            .unwrap();

        let denied =
            Box::into_pin(server.outgoing_request("test-workload", request, None, no_io(), &[]))
                .await;
        assert!(matches!(
            denied,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));

        // The drain is what keeps this send from failing: nothing else is
        // reading, and the channel has capacity for one frame only.
        for _ in 0..4 {
            tokio::time::timeout(
                Duration::from_secs(5),
                tx.send(Ok(hyper::body::Frame::data(bytes::Bytes::from_static(
                    b"upload",
                )))),
            )
            .await
            .expect("a denied request should keep draining its body")
            .expect("the drain should still be listening");
        }
    }

    /// A request whose body the test uploads by hand, and the sender for it.
    fn upload_request() -> (
        tokio::sync::mpsc::Sender<
            Result<hyper::body::Frame<bytes::Bytes>, wasmtime_wasi_http::Error>,
        >,
        hyper::Request<WasiBody>,
    ) {
        struct ChannelBody(
            tokio::sync::mpsc::Receiver<
                Result<hyper::body::Frame<bytes::Bytes>, wasmtime_wasi_http::Error>,
            >,
        );
        impl hyper::body::Body for ChannelBody {
            type Data = bytes::Bytes;
            type Error = wasmtime_wasi_http::Error;
            fn poll_frame(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>>
            {
                self.0.poll_recv(cx)
            }
        }
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let request = hyper::Request::builder()
            .uri("http://callee.internal/")
            .body(ChannelBody(rx).boxed_unsync())
            .unwrap();
        (tx, request)
    }

    /// An ingress whose guests may hold at most `limit` outbound requests.
    async fn ingress_with_outbound_limit(limit: usize) -> Ingress<DevRouter> {
        Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .quotas(crate::host::quota::QuotaRegistry::new(
                crate::host::quota::QuotaLimits {
                    outbound_http: limit,
                    ..Default::default()
                },
                None,
            ))
            .build()
            .await
            .unwrap()
    }

    /// A co-located service that answers every request without reading its
    /// body, dropping it first.
    fn early_answering_service() -> LocalTarget {
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<ServiceHttpJob>(8);
        tokio::spawn(async move {
            while let Some(job) = jobs.recv().await {
                drop(job.req);
                let body = http_body_util::Empty::new()
                    .map_err(|never| match never {})
                    .boxed_unsync();
                let _ = job.resp_tx.send(Ok(hyper::Response::new(body)));
            }
        });
        LocalTarget::Service(sender)
    }

    async fn upload(
        tx: &tokio::sync::mpsc::Sender<
            Result<hyper::body::Frame<bytes::Bytes>, wasmtime_wasi_http::Error>,
        >,
    ) -> Result<(), &'static str> {
        tokio::time::timeout(
            Duration::from_secs(5),
            tx.send(Ok(hyper::body::Frame::data(bytes::Bytes::from_static(
                b"upload",
            )))),
        )
        .await
        .map_err(|_| "nothing is reading the upload")?
        .map_err(|_| "the upload was closed")
    }

    /// A callee that answers without reading must not close the caller's
    /// upload (the caller would see "connection reset"), and the request's
    /// response timeouts must not close it either: a caller may pause its
    /// upload past them, as it can on the network.
    #[tokio::test]
    async fn a_local_upload_outlives_an_early_response_and_its_timeouts() {
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let (tx, request) = upload_request();
        let response_timeout = Duration::from_millis(50);
        let options = RequestOptions {
            first_byte_timeout: Some(response_timeout),
            between_bytes_timeout: Some(response_timeout),
            ..Default::default()
        };

        let (response, _io) = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            early_answering_service(),
            request,
            Some(options),
        ))
        .await
        .expect("the early response should arrive");
        assert_eq!(response.status(), 200);
        drop(response);

        tokio::time::sleep(response_timeout * 4).await;
        for _ in 0..4 {
            upload(&tx).await.expect("the upload should stay open");
        }
    }

    /// The upload drain holds the request's outbound slot until the upload
    /// ends, so early responses can't leave more drains open than the quota.
    #[tokio::test]
    async fn local_upload_drains_count_against_the_outbound_quota() {
        let limit = 2;
        let server = ingress_with_outbound_limit(limit).await;
        let send = |request| {
            Box::into_pin(server.send_local_request(
                "caller",
                "callee".to_string(),
                early_answering_service(),
                request,
                None,
            ))
        };

        // Each early response leaves its upload open and its drain running.
        let mut uploads = Vec::new();
        for _ in 0..limit {
            let (tx, request) = upload_request();
            let (response, _io) = send(request).await.expect("within the quota");
            drop(response);
            uploads.push(tx);
        }
        let (_tx, request) = upload_request();
        assert!(
            matches!(
                send(request).await,
                Err(wasmtime_wasi_http::Error::ConnectionLimitReached)
            ),
            "open drains must hold their slots after the responses are gone"
        );

        // Ending one upload ends its drain and frees its slot.
        drop(uploads.pop());
        let freed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_tx, request) = upload_request();
                if send(request).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(freed.is_ok(), "an ended upload should free its slot");
    }

    /// A local dispatch that fails leaves nothing to drain for: the upload is
    /// closed, as a failed network send closes its body, and its slot freed.
    #[tokio::test]
    async fn a_failed_local_dispatch_closes_the_upload_and_frees_its_slot() {
        let server = ingress_with_outbound_limit(1).await;
        // A service that drops the body and then the request without answering.
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<ServiceHttpJob>(1);
        tokio::spawn(async move {
            while let Some(job) = jobs.recv().await {
                drop(job.req);
                drop(job.resp_tx);
            }
        });

        let (tx, request) = upload_request();
        let failed = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            LocalTarget::Service(sender),
            request,
            None,
        ))
        .await;
        assert!(failed.is_err(), "the dispatch should fail");
        tokio::time::timeout(Duration::from_secs(5), tx.closed())
            .await
            .expect("a failed dispatch should close the upload");

        let (_tx, request) = upload_request();
        let (_response, _io) = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            early_answering_service(),
            request,
            None,
        ))
        .await
        .expect("the failed dispatch should have freed its slot");
    }

    /// A queued dispatch timeout closes the upload and returns its slot.
    #[tokio::test]
    async fn a_timed_out_queued_dispatch_closes_the_upload_and_releases_its_slot() {
        let server = ingress_with_outbound_limit(1).await;
        // Alive, so the job is accepted, but never polled.
        let (sender, mut queued) = tokio::sync::mpsc::channel::<ServiceHttpJob>(8);
        let options = RequestOptions {
            first_byte_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        };

        let (tx, request) = upload_request();
        upload(&tx).await.expect("the first frame should fit");
        let timed_out = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            LocalTarget::Service(sender),
            request,
            Some(options),
        ))
        .await;
        assert!(
            matches!(
                timed_out,
                Err(wasmtime_wasi_http::Error::ConnectionReadTimeout)
            ),
            "the queued dispatch should time out"
        );
        tokio::time::timeout(Duration::from_secs(5), tx.closed())
            .await
            .expect("the timeout should close the queued upload");
        assert!(upload(&tx).await.is_err(), "further writes should fail");
        let mut body = queued.recv().await.unwrap().req.into_body();
        assert!(!hyper::body::Body::is_end_stream(&body));
        assert!(matches!(
            body.frame().await,
            Some(Err(wasmtime_wasi_http::Error::ConnectionTerminated))
        ));
        assert!(hyper::body::Body::is_end_stream(&body));
        assert!(body.frame().await.is_none(), "the error should appear once");

        let (_tx, request) = upload_request();
        let (_response, _io) = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            early_answering_service(),
            request,
            None,
        ))
        .await
        .expect("the timed-out dispatch should have released its slot");
    }

    #[tokio::test]
    async fn an_empty_local_upload_finishes_while_the_response_holds_its_slot() {
        let server = ingress_with_outbound_limit(1).await;
        let send = || {
            Box::into_pin(server.send_local_request(
                "caller",
                "callee".to_string(),
                early_answering_service(),
                hyper::Request::new(WasiBody::default()),
                None,
            ))
        };

        let (response, io) = send().await.expect("the response should arrive");
        tokio::time::timeout(Duration::from_secs(5), Box::into_pin(io))
            .await
            .expect("the empty upload should finish before the response is dropped")
            .expect("the empty upload should succeed");
        assert!(matches!(
            send().await,
            Err(wasmtime_wasi_http::Error::ConnectionLimitReached)
        ));
        drop(response);
        let (_response, _io) = send()
            .await
            .expect("dropping the response should free the slot");
    }

    #[tokio::test]
    async fn a_dropped_queued_dispatch_closes_the_upload() {
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let (sender, mut queued) = tokio::sync::mpsc::channel::<ServiceHttpJob>(1);
        let (tx, request) = upload_request();
        let mut send = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            LocalTarget::Service(sender),
            request,
            None,
        ));
        assert!(futures::poll!(send.as_mut()).is_pending());
        assert_eq!(queued.len(), 1, "the request should still be queued");

        drop(send);
        assert!(tx.is_closed(), "cancellation should close the upload");
        let mut body = queued.recv().await.unwrap().req.into_body();
        assert!(!hyper::body::Body::is_end_stream(&body));
        assert!(matches!(
            body.frame().await,
            Some(Err(wasmtime_wasi_http::Error::ConnectionTerminated))
        ));
        assert!(body.frame().await.is_none(), "the error should appear once");
    }

    #[tokio::test]
    async fn closing_a_local_upload_wakes_a_pending_reader() {
        let (tx, request) = upload_request();
        let (body, _upload) = crate::host::http_client::UploadProbe::new(request.into_body());
        let slot = crate::host::quota::GuestConnectionQuota::new(Default::default(), None)
            .try_acquire_outbound_http()
            .unwrap();
        let closer = LocalRequest::new(slot, body);
        let mut body = DrainOnDrop::new(closer.clone());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let reader = tokio::spawn(async move {
            let mut frame = Box::pin(body.frame());
            assert!(futures::poll!(frame.as_mut()).is_pending());
            started_tx.send(()).unwrap();
            frame.await
        });
        started_rx.await.unwrap();

        closer.fail();
        let frame = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("closing the upload should wake the reader")
            .unwrap();
        assert!(matches!(
            frame,
            Some(Err(wasmtime_wasi_http::Error::ConnectionTerminated))
        ));
        assert!(tx.is_closed(), "closing the body should close its writer");
    }

    #[test]
    fn a_failed_upload_dropped_unread_needs_no_drain() {
        let (_tx, request) = upload_request();
        let (body, _upload) = crate::host::http_client::UploadProbe::new(request.into_body());
        let slot = crate::host::quota::GuestConnectionQuota::new(Default::default(), None)
            .try_acquire_outbound_http()
            .unwrap();
        let request = LocalRequest::new(slot, body);
        assert!(request.needs_drain(), "an open upload should be drained");

        request.fail();
        assert!(
            !request.needs_drain(),
            "a failed upload has nothing to drain"
        );
        assert!(
            request.is_end_stream(),
            "the dropped failure should be released"
        );
    }

    #[tokio::test]
    async fn a_timed_out_partial_upload_errors_at_the_callee() {
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<ServiceHttpJob>(1);
        let (read_tx, read_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let job = jobs.recv().await.unwrap();
            let mut body = job.req.into_body();
            assert_eq!(
                body.frame().await.unwrap().unwrap().into_data().unwrap(),
                bytes::Bytes::from_static(b"upload")
            );
            let _ = read_tx.send(body.frame().await);
            drop(job.resp_tx);
        });

        let (tx, request) = upload_request();
        upload(&tx).await.expect("the first frame should fit");
        let sent = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            LocalTarget::Service(sender),
            request,
            Some(RequestOptions {
                first_byte_timeout: Some(Duration::from_millis(50)),
                ..Default::default()
            }),
        ))
        .await;
        assert!(matches!(
            sent,
            Err(wasmtime_wasi_http::Error::ConnectionReadTimeout)
        ));
        let read = tokio::time::timeout(Duration::from_secs(5), read_rx)
            .await
            .expect("the callee should see the upload fail")
            .unwrap();
        assert!(matches!(
            read,
            Some(Err(wasmtime_wasi_http::Error::ConnectionTerminated))
        ));
        assert!(tx.is_closed());
    }

    /// A callee that drops the body and then works before answering must not
    /// stall the upload: writes past the channel's capacity complete before
    /// the response exists.
    #[tokio::test]
    async fn a_dropped_local_body_drains_while_the_callee_works() {
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();
        let (respond_tx, respond_rx) = tokio::sync::oneshot::channel::<()>();
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<ServiceHttpJob>(1);
        tokio::spawn(async move {
            let Some(job) = jobs.recv().await else {
                return;
            };
            drop(job.req);
            let _ = respond_rx.await;
            let body = http_body_util::Empty::new()
                .map_err(|never| match never {})
                .boxed_unsync();
            let _ = job.resp_tx.send(Ok(hyper::Response::new(body)));
        });

        let (tx, request) = upload_request();
        let send = Box::into_pin(server.send_local_request(
            "caller",
            "callee".to_string(),
            LocalTarget::Service(sender),
            request,
            None,
        ));
        let writer = async move {
            // The upload channel holds one frame; the rest need the drain.
            for _ in 0..8 {
                upload(&tx)
                    .await
                    .expect("writes should complete before the response");
            }
            let _ = respond_tx.send(());
            tx
        };
        let (sent, _tx) = tokio::join!(send, writer);
        let (_response, _io) = sent.expect("the response should arrive after the writes");
    }

    #[tokio::test]
    async fn denied_body_drain_stops_at_deadline() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PendingBody(Arc<AtomicBool>);
        impl Drop for PendingBody {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        impl hyper::body::Body for PendingBody {
            type Data = bytes::Bytes;
            type Error = wasmtime_wasi_http::Error;

            fn poll_frame(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>>
            {
                std::task::Poll::Pending
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        drain_denied_body(
            PendingBody(Arc::clone(&dropped)).boxed_unsync(),
            Duration::from_millis(10),
        )
        .await;
        assert!(dropped.load(Ordering::SeqCst));
    }

    /// gRPC requests must bypass the OutgoingHandler and go directly to
    /// send_grpc_request, so the spy must NOT be called.
    #[tokio::test]
    async fn grpc_requests_bypass_outgoing_handler() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse().unwrap())
            .outgoing_handler(SpyHandler {
                called: called.clone(),
            })
            .build()
            .await
            .unwrap();
        let request = hyper::Request::builder()
            .uri("http://example.com/")
            .header(hyper::header::CONTENT_TYPE, "application/grpc")
            .body(WasiBody::default())
            .unwrap();
        // `[Any]` lets the policy check pass so the test actually verifies
        // the gRPC dispatch path. With `&[]` (deny-all), the spy would
        // appear "not called" because policy denied — for the wrong reason.
        let allow_any = [AllowedHost::Any];
        let _ = server.outgoing_request("test-workload", request, None, no_io(), &allow_any);
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// When the between-bytes timeout fires, [`TimedBody`] must surface
    /// `ConnectionReadTimeout` *and* eagerly drop the inner body so the
    /// underlying connection is released immediately rather than lingering
    /// until the guest drops its body handle.
    #[tokio::test]
    async fn timed_body_releases_inner_on_between_bytes_timeout() {
        use http_body_util::BodyExt;
        use std::sync::atomic::{AtomicBool, Ordering};

        // A body that never yields a frame — guarantees the between-bytes
        // timeout fires. Its `Drop` flips a flag so the test can prove the
        // inner body (and thus its connection) is released.
        struct NeverBody {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for NeverBody {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        impl hyper::body::Body for NeverBody {
            type Data = bytes::Bytes;
            type Error = hyper::Error;
            fn poll_frame(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>>
            {
                std::task::Poll::Pending
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let mut body = with_body_timeout(
            hyper::Request::new(NeverBody {
                dropped: dropped.clone(),
            }),
            Duration::from_millis(10),
        )
        .into_body();

        // Awaiting the next frame parks on the interval until the timeout
        // elapses, then yields the timeout error.
        match body.frame().await {
            Some(Err(wasmtime_wasi_http::Error::ConnectionReadTimeout)) => {}
            other => panic!("expected ConnectionReadTimeout, got {other:?}"),
        }
        assert!(
            body.inner.is_none(),
            "inner body should be dropped from the wrapper on timeout"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "inner body (and its connection) should be released eagerly on timeout"
        );
    }

    /// `MeteredBody` must tally the bytes of data frames (excluding trailers)
    /// and record the total once the body completes.
    #[tokio::test]
    async fn metered_body_counts_data_frame_bytes_excluding_trailers() {
        use http_body_util::BodyExt;

        struct FramesBody {
            frames: std::collections::VecDeque<hyper::body::Frame<bytes::Bytes>>,
        }
        impl hyper::body::Body for FramesBody {
            type Data = bytes::Bytes;
            type Error = wasmtime_wasi_http::Error;
            fn poll_frame(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>>
            {
                std::task::Poll::Ready(self.frames.pop_front().map(Ok))
            }
        }

        let frames = [
            hyper::body::Frame::data(bytes::Bytes::from_static(b"ab")),
            hyper::body::Frame::data(bytes::Bytes::from_static(b"cde")),
            // Trailers carry no body bytes and must not be counted.
            hyper::body::Frame::trailers(hyper::HeaderMap::new()),
        ]
        .into_iter()
        .collect();
        let inner: WasiBody = FramesBody { frames }.boxed_unsync();

        let mut body = MeteredBody::new(inner, tracing::Span::none());
        while body.frame().await.is_some() {}

        assert_eq!(body.bytes, 5, "should count 2 + 3 data bytes, not trailers");
        assert!(
            body.recorded,
            "size should be recorded once the body completes"
        );
    }

    /// NullServer must deny outgoing requests with an internal error.
    #[tokio::test]
    async fn null_server_denies_outgoing_request() {
        let server = NullServer::default();
        let request = build_request("http://example.com/");
        let result =
            Box::into_pin(server.outgoing_request("test", request, None, no_io(), &[])).await;
        // A guest-visible `internal-error`, not a trap: `wasi:http` 0.2 used to
        // trap here, and wasmtime 48's hook has no way to.
        assert!(
            matches!(result, Err(wasmtime_wasi_http::Error::InternalError(Some(msg))) if msg == "http client not available"),
            "NullServer outgoing request should report that no client is available"
        );
    }

    /// A `wasi:http/incoming-handler` interface carrying `host` and, optionally,
    /// a comma-separated `host-aliases` config — mirrors what the wash config
    /// layer injects.
    fn http_iface(host: Option<&str>, aliases: Option<&str>) -> crate::wit::WitInterface {
        let mut config = crate::wit::Config::new();
        if let Some(host) = host {
            config.insert("host".to_string(), host.to_string());
        }
        if let Some(aliases) = aliases {
            config.insert("host-aliases".to_string(), aliases.to_string());
        }
        crate::wit::WitInterface {
            namespace: "wasi".to_string(),
            package: "http".to_string(),
            interfaces: ["incoming-handler".to_string()].into_iter().collect(),
            version: Some(semver::Version::parse("0.2.2").unwrap()),
            config,
            ..Default::default()
        }
    }

    #[test]
    fn http_ingress_routes_collect_primary_and_valid_aliases() {
        let ifaces = vec![http_iface(Some("primary.local"), Some("a.local, b.local"))];
        assert_eq!(
            http_ingress_routes(&ifaces).unwrap(),
            vec![
                IngressRoute::ingress("primary.local"),
                IngressRoute::ingress("a.local"),
                IngressRoute::ingress("b.local"),
            ],
        );
    }

    #[test]
    fn http_ingress_routes_filter_invalid_and_empty_entries() {
        // Underscores are not valid RFC 1123 hostname chars, and leading/trailing
        // hyphens are rejected: the bad primary is dropped and only the valid
        // aliases survive.
        let ifaces = vec![http_iface(
            Some("bad_host"),
            Some("ok.local,,-nope-,also_bad,fine.local"),
        )];
        assert_eq!(
            http_ingress_routes(&ifaces).unwrap(),
            vec![
                IngressRoute::ingress("ok.local"),
                IngressRoute::ingress("fine.local"),
            ],
        );
    }

    /// `localRoute` adds same-host-only routes alongside the network-reachable
    /// ones, in both forms: a bare host, and a host with a path prefix.
    #[test]
    fn http_ingress_routes_collect_local_routes_in_both_forms() {
        let mut iface = http_iface(Some("primary.local"), Some("alias.local"));
        iface.config.insert(
            "localRoute".to_string(),
            "svc.internal, other.internal/hello/".to_string(),
        );
        assert_eq!(
            http_ingress_routes(&[iface]).unwrap(),
            vec![
                IngressRoute::ingress("primary.local"),
                IngressRoute::ingress("alias.local"),
                IngressRoute::local("svc.internal", ""),
                IngressRoute::local("other.internal", "/hello"),
            ],
            "a bare localRoute serves every path; a trailing slash is normalized away"
        );
    }

    /// `examples/local-ingress/deploy/workloads.yaml`, read from the manifest
    /// itself. The example's README makes four claims about what this config
    /// does; this asserts all four against the real parser and router so
    /// neither the docs nor the manifest can drift from the behavior.
    #[tokio::test]
    async fn the_local_ingress_example_routes_as_its_readme_claims() {
        const MANIFEST: &str =
            include_str!("../../../../examples/local-ingress/deploy/workloads.yaml");
        // The first value of `key` in the manifest; the callee comes first.
        let value = |key: &str| -> &'static str {
            MANIFEST
                .lines()
                .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix(':'))
                .map(str::trim)
                .unwrap_or_else(|| panic!("workloads.yaml has no `{key}`"))
        };
        let (callee_host, callee_url) = (value("host"), value("CALLEE_URL"));

        let mut iface = http_iface(Some(callee_host), None);
        iface.config.insert("localRoute", value("localRoute"));

        let router = DynamicRouter::default();
        router.register_routes("callee", &http_ingress_routes(&[iface]).unwrap());

        let local = |uri: &str| {
            router.route_local_egress(&uri.parse::<hyper::Uri>().unwrap(), &mut |_| true)
        };
        let inbound =
            |host: &str, path: &str| router.select_workload(host, path, RouteScope::Ingress);

        // 1. The caller's URL is served in-memory, prefix and below.
        assert_eq!(local(callee_url), Some("callee".into()));
        assert_eq!(
            local("http://functiona.internal/hello/items"),
            Some("callee".into())
        );
        // 2. Outside the prefix, including the segment-boundary case, it is not.
        assert_eq!(local("http://functiona.internal/"), None);
        assert_eq!(local("http://functiona.internal/hello-world"), None);
        // 3. The public hostname still serves every path from the network, and
        //    is *not* short-circuited for a co-located caller.
        assert_eq!(inbound(callee_host, "/anything").unwrap(), "callee");
        assert_eq!(local(&format!("http://{callee_host}/hello")), None);
        // 4. The localRoute name answers nothing arriving over the network.
        assert!(inbound("functiona.internal", "/hello").is_err());
    }

    /// `localRoute` grammar: `host` or `host/path`, authority always a valid
    /// hostname. A bare path is refused — "any authority, this path" would let
    /// one workload intercept a co-located caller's traffic to any destination.
    #[test]
    fn local_route_entries_require_a_valid_authority() {
        assert_eq!(
            parse_local_route("svc.internal"),
            Some(IngressRoute::local("svc.internal", ""))
        );
        assert_eq!(
            parse_local_route("svc.internal/hello"),
            Some(IngressRoute::local("svc.internal", "/hello"))
        );
        assert_eq!(
            parse_local_route("/hello"),
            None,
            "bare path has no authority"
        );
        assert_eq!(parse_local_route("bad_host/hello"), None);
        assert_eq!(parse_local_route(""), None);
    }

    /// The URL grammar decides what an authority is, so the entries a hand
    /// split would have waved through are refused for the reason each is wrong
    /// rather than by accident.
    #[test]
    fn local_route_entries_are_read_by_the_url_grammar() {
        // A port promises a distinction in-memory dispatch cannot honour.
        assert_eq!(parse_local_route("svc.internal:8080"), None);
        assert_eq!(parse_local_route("svc.internal:8080/hello"), None);
        // Credentials, a query and a fragment carry no routing meaning, and
        // accepting them would silently discard whatever they were meant to do.
        assert_eq!(parse_local_route("user@svc.internal/hello"), None);
        assert_eq!(parse_local_route("user:pw@svc.internal"), None);
        assert_eq!(parse_local_route("svc.internal/hello?a=1"), None);
        assert_eq!(parse_local_route("svc.internal/hello#frag"), None);
        // An IPv4 literal is label-valid RFC 1123 and registers like any other
        // name, the same way `host`/`host-aliases` accept one — the table holds
        // one kind of key and both sides agree on it. A bracketed IPv6 literal
        // is not a name and is refused.
        assert_eq!(
            parse_local_route("127.0.0.1/hello"),
            Some(IngressRoute::local("127.0.0.1", "/hello"))
        );
        assert_eq!(parse_local_route("[::1]/hello"), None);
        // The parser tolerates extra leading slashes for a special scheme, so a
        // bare path must not reach it.
        assert_eq!(parse_local_route("//hello"), None);
        // And the ordinary forms still parse, with the path percent-encoded the
        // way a request URI's path is.
        assert_eq!(
            parse_local_route("SVC.Internal/Hello"),
            Some(IngressRoute::local("svc.internal", "/Hello")),
            "the hostname is case-folded, the path is not"
        );
    }

    /// Local dispatch answers with an HTTP handler, so it may only claim a
    /// request that asked for HTTP. A scheme the incoming path cannot speak has
    /// to reach the network, where whatever does speak it lives.
    #[tokio::test]
    async fn only_http_schemes_are_short_circuited() {
        let router = DynamicRouter::default();
        router.register_routes("callee", &[IngressRoute::local("svc.internal", "")]);
        let local = |uri: &str| {
            router.route_local_egress(&uri.parse::<hyper::Uri>().unwrap(), &mut |_| true)
        };

        assert_eq!(local("http://svc.internal/x"), Some("callee".to_string()));
        assert_eq!(local("https://svc.internal/x"), Some("callee".to_string()));
        assert_eq!(local("ws://svc.internal/x"), None);
        assert_eq!(local("wss://svc.internal/x"), None);
        assert_eq!(local("gopher://svc.internal/x"), None);
    }

    /// The order `select_workload` walks is a property of the bucket type, so
    /// pin it there: most specific first, catch-all last.
    #[test]
    fn buckets_sort_most_specific_first() {
        let bucket = |prefix: &str| PathBucket {
            prefix: NormalizedPathPrefix::new(prefix),
            scope: RouteScope::Local,
            workloads: imbl::OrdSet::new(),
        };
        let mut buckets = [
            bucket(""),
            bucket("/a"),
            bucket("/a/b/c"),
            bucket("/a/b"),
            bucket("/z"),
        ];
        buckets.sort();
        let order: Vec<&str> = buckets.iter().map(|b| b.prefix.as_str()).collect();
        assert_eq!(
            order,
            vec!["/a/b/c", "/a/b", "/a", "/z", ""],
            "longest first, ties broken lexicographically, catch-all last so it \
             is a fallback rather than a shadow over every scoped route"
        );
    }

    /// Writing a URL is the likeliest mistake here, and it used to *succeed*:
    /// splitting `http://svc.internal/hello` on `/` yields hostname `http` with
    /// prefix `/svc.internal/hello` — a valid-looking route matching nothing,
    /// registered silently.
    #[test]
    fn a_url_shaped_local_route_is_refused() {
        for entry in [
            "http://svc.internal/hello",
            "https://svc.internal/hello",
            "http://svc.internal",
        ] {
            assert_eq!(parse_local_route(entry), None, "{entry} must be refused");
        }
    }

    /// A local route names no port: dispatch is in-memory, where nothing is
    /// listening, so a port in the declaration promises a distinction that
    /// cannot be honoured.
    #[test]
    fn a_local_route_may_not_name_a_port() {
        assert_eq!(parse_local_route("svc.internal:8080/hello"), None);
        assert_eq!(parse_local_route("svc.internal:8080"), None);
    }

    /// The matching side of the same contract: a request naming a non-default
    /// port is asking for something a portless route cannot promise (a sidecar
    /// on :9187, say), so it egresses rather than being answered locally.
    #[tokio::test]
    async fn a_request_naming_a_non_default_port_is_not_locally_routed() {
        let router = DynamicRouter::default();
        router.register_routes("callee", &[IngressRoute::local("svc.internal", "")]);

        let local = |uri: &str| {
            router.route_local_egress(&uri.parse::<hyper::Uri>().unwrap(), &mut |_| true)
        };

        assert_eq!(local("http://svc.internal/metrics"), Some("callee".into()));
        assert_eq!(
            local("http://svc.internal:9187/metrics"),
            None,
            "an explicit non-default port must egress"
        );
        // The scheme's own default port is the same request either way.
        assert_eq!(local("http://svc.internal:80/x"), Some("callee".into()));
        assert_eq!(local("https://svc.internal:443/x"), Some("callee".into()));
        assert_eq!(
            local("https://svc.internal:80/x"),
            None,
            "80 is not https's default"
        );
    }

    /// An alias carrying a path is the mistake `localRoute` exists to catch. It
    /// must be dropped rather than silently registered as a nonsense hostname.
    #[test]
    fn an_alias_containing_a_path_is_discarded() {
        let iface = http_iface(Some("primary.local"), Some("hello.com/me"));
        assert_eq!(
            http_ingress_routes(&[iface]).unwrap(),
            vec![IngressRoute::ingress("primary.local")],
            "`hello.com/me` is not a hostname; it belongs in localRoute"
        );
    }

    /// A malformed `localRoute` fails the workload rather than being dropped:
    /// dropped, its callers would silently egress for a name meant to stay on
    /// the host.
    #[test]
    fn an_invalid_local_route_is_an_error() {
        let mut iface = http_iface(Some("primary.local"), None);
        iface.config.insert(
            "localRoute".to_string(),
            "ok.internal, http://svc.internal/x".to_string(),
        );
        let err = http_ingress_routes(&[iface]).unwrap_err();
        assert!(err.to_string().contains("http://svc.internal/x"), "{err}");
    }

    #[test]
    fn http_ingress_routes_empty_without_http_interface() {
        let kv = crate::wit::WitInterface::from("wasi:keyvalue/store");
        assert!(http_ingress_routes(&[kv]).unwrap().is_empty());
    }

    /// A client decides whether to put the port in the Host header, and the
    /// host serves one HTTP port, so routing must not depend on that choice.
    /// Without this an OCI client pushing to `127.0.0.1:5000` 404s against a
    /// workload registered as `127.0.0.1`, which is what forced the e2e
    /// registry onto port 80 (and onto sudo, to bind it).
    #[tokio::test]
    async fn dynamic_router_ignores_the_port_in_the_host_header() {
        let router = DynamicRouter::default();
        router
            .on_service_http_resolved("w0", &[IngressRoute::ingress("registry.local")])
            .await
            .unwrap();

        assert_eq!(
            router
                .select_workload("registry.local", "/", RouteScope::Ingress)
                .unwrap(),
            "w0"
        );
        assert_eq!(
            router
                .select_workload("registry.local:5000", "/", RouteScope::Ingress)
                .unwrap(),
            "w0"
        );
        assert!(
            router
                .select_workload("other.local:5000", "/", RouteScope::Ingress)
                .is_err(),
            "stripping the port must not make unrelated hostnames match"
        );
    }

    /// The two sides have to agree: a hostname registered *with* a port is
    /// still reachable, rather than being keyed under a name no request can
    /// produce.
    #[tokio::test]
    async fn dynamic_router_normalizes_a_registered_host_with_a_port() {
        let router = DynamicRouter::default();
        router
            .on_service_http_resolved("w0", &[IngressRoute::ingress("registry.local:5000")])
            .await
            .unwrap();

        assert_eq!(
            router
                .select_workload("registry.local", "/", RouteScope::Ingress)
                .unwrap(),
            "w0"
        );
        assert_eq!(
            router
                .select_workload("registry.local:5000", "/", RouteScope::Ingress)
                .unwrap(),
            "w0"
        );
    }

    /// Regression guard for the "N replicas serve like one" defect: with several
    /// workloads bound to one hostname, `route_incoming_request` used to pin
    /// every request to a single arbitrary replica (`HashSet::iter().next()`).
    /// Random selection must instead spread load across all of them.
    ///
    /// Selection is a per-thread PRNG, so this asserts a distribution rather than
    /// exact counts. The band around the expected share is ~18σ wide for uniform
    /// selection over these draws, so it cannot flake, yet the old pin-to-one
    /// behavior (one replica takes everything, the rest zero) fails it outright.
    #[tokio::test]
    async fn dynamic_router_spreads_load_across_replicas() {
        let router = DynamicRouter::default();
        let replicas = ["r0", "r1", "r2", "r3"];
        for id in replicas {
            router
                .on_service_http_resolved(id, &[IngressRoute::ingress("svc.local")])
                .await
                .unwrap();
        }

        const DRAWS: usize = 4_000;
        let mut counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for _ in 0..DRAWS {
            let id = router
                .select_workload("svc.local", "/", RouteScope::Ingress)
                .unwrap();
            *counts.entry(id).or_default() += 1;
        }

        assert_eq!(
            counts.len(),
            replicas.len(),
            "every replica should receive traffic, got {counts:?}"
        );
        let expected = DRAWS / replicas.len();
        for (id, hits) in counts {
            assert!(
                hits > expected / 2 && hits < expected * 2,
                "replica {id} got {hits}, far from the expected ~{expected} — uneven spread"
            );
        }
    }

    /// A service-only workload (defect #1) reaches routing through
    /// `on_service_http_resolved`, not `on_workload_resolved`. The router must
    /// register its hostnames so requests resolve. Previously this was a no-op
    /// and every hostname 404'd.
    #[tokio::test]
    async fn dynamic_router_registers_service_http_hostnames() {
        let router = DynamicRouter::default();
        assert!(
            matches!(
                router.select_workload("svc.local", "/", RouteScope::Ingress),
                Err(RouteError::NoWorkloadForHost(_))
            ),
            "host should not resolve before the service is registered"
        );

        router
            .on_service_http_resolved(
                "svc-1",
                &[
                    IngressRoute::ingress("svc.local"),
                    IngressRoute::ingress("svc.internal"),
                ],
            )
            .await
            .unwrap();

        assert_eq!(
            router
                .select_workload("svc.local", "/", RouteScope::Ingress)
                .unwrap(),
            "svc-1"
        );
        assert_eq!(
            router
                .select_workload("svc.internal", "/", RouteScope::Ingress)
                .unwrap(),
            "svc-1"
        );
    }

    /// A service resolving with no valid hostnames (e.g. under a host-agnostic
    /// deployment) must not register anything or error.
    #[tokio::test]
    async fn dynamic_router_service_http_empty_hostnames_is_noop() {
        let router = DynamicRouter::default();
        router.on_service_http_resolved("svc-1", &[]).await.unwrap();
        assert!(matches!(
            router.select_workload("anything.local", "/", RouteScope::Ingress),
            Err(RouteError::NoWorkloadForHost(_))
        ));
    }

    /// Unbinding one replica drops it from the rotation; the hostname keeps
    /// routing to whoever remains.
    #[tokio::test]
    async fn dynamic_router_unbind_removes_replica_from_rotation() {
        let router = DynamicRouter::default();
        router
            .on_service_http_resolved("r0", &[IngressRoute::ingress("svc.local")])
            .await
            .unwrap();
        router
            .on_service_http_resolved("r1", &[IngressRoute::ingress("svc.local")])
            .await
            .unwrap();

        router.on_workload_unbind("r0").await.unwrap();

        for _ in 0..4 {
            assert_eq!(
                router
                    .select_workload("svc.local", "/", RouteScope::Ingress)
                    .unwrap(),
                "r1",
                "only the surviving replica should be selected after unbind"
            );
        }
    }

    /// Stopping a service-only workload calls `on_service_http_unbind` but not
    /// `on_workload_unbind`. That hook must still drop the router registration,
    /// otherwise a stopped replica lingers in the hostname's replica set and
    /// requests routed onto it 404.
    #[tokio::test]
    async fn service_http_unbind_removes_router_registration() {
        let server = Ingress::builder(DynamicRouter::default(), "127.0.0.1:0".parse().unwrap())
            .build()
            .await
            .unwrap();

        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        server
            .on_service_http_resolved("svc-1", &[IngressRoute::ingress("svc.local")], tx)
            .await
            .unwrap();
        assert_eq!(
            server
                .router
                .select_workload("svc.local", "/", RouteScope::Ingress)
                .unwrap(),
            "svc-1"
        );

        server.on_service_http_unbind("svc-1").await.unwrap();
        assert!(
            matches!(
                server
                    .router
                    .select_workload("svc.local", "/", RouteScope::Ingress),
                Err(RouteError::NoWorkloadForHost(_))
            ),
            "hostname must stop routing once the service unbinds"
        );
    }

    // --- same-host local routing tests ---

    #[tokio::test]
    async fn route_local_egress_matches_a_declared_local_route() {
        let router = DynamicRouter::default();
        router.register_routes("callee", &[IngressRoute::local("callee.internal", "")]);

        let route = |uri: &str| {
            router.route_local_egress(&uri.parse::<hyper::Uri>().unwrap(), &mut |_| true)
        };

        assert_eq!(
            route("http://callee.internal/api/items"),
            Some("callee".to_string()),
            "a bare localRoute serves any path on that hostname"
        );
        assert_eq!(
            route("http://callee.internal:8080/api"),
            None,
            "a non-default port is not something a portless local route serves \
             (see `a_request_naming_a_non_default_port_is_not_locally_routed`)"
        );
        assert_eq!(
            route("http://CALLEE.internal/api"),
            Some("callee".to_string()),
            "authority matching is case-insensitive"
        );
        assert_eq!(
            route("http://elsewhere.example.com/api"),
            None,
            "hostnames this ingress does not serve egress normally"
        );
    }

    #[tokio::test]
    async fn route_local_egress_stops_on_unbind() {
        let router = DynamicRouter::default();
        let uri: hyper::Uri = "http://callee.internal/fn".parse().unwrap();

        router.register_routes("callee", &[IngressRoute::local("callee.internal", "")]);
        assert_eq!(
            router.route_local_egress(&uri, &mut |_| true),
            Some("callee".to_string())
        );

        router.on_workload_unbind("callee").await.unwrap();
        assert_eq!(
            router.route_local_egress(&uri, &mut |_| true),
            None,
            "unbind must drop the workload's local routes too"
        );
    }

    /// Writes edit only what they touch: unbinding one workload leaves every
    /// other workload's routes, on its hostname and on others, as they were,
    /// and unbinding all of them leaves nothing behind.
    #[tokio::test]
    async fn unbind_touches_only_the_unbound_workloads_routes() {
        let router = DynamicRouter::default();
        for i in 0..100 {
            router.register_routes(
                &format!("w{i}"),
                &[IngressRoute::ingress(format!("host{i}.example.com"))],
            );
        }
        router.register_routes("w0-replica", &[IngressRoute::ingress("host0.example.com")]);

        router.on_workload_unbind("w0").await.unwrap();
        assert_eq!(
            router
                .select_workload("host0.example.com", "/", RouteScope::Ingress)
                .ok(),
            Some("w0-replica".to_string()),
            "the remaining replica keeps the hostname"
        );
        assert_eq!(
            router
                .select_workload("host7.example.com", "/", RouteScope::Ingress)
                .ok(),
            Some("w7".to_string())
        );

        router.on_workload_unbind("w0-replica").await.unwrap();
        for i in 1..100 {
            router.on_workload_unbind(&format!("w{i}")).await.unwrap();
        }
        assert!(router.is_empty());
    }

    /// A request matches against the snapshot it loaded from the table, so a
    /// write landing mid-request neither blocks it nor changes what it sees.
    #[test]
    fn a_held_snapshot_is_unaffected_by_later_writes() {
        let router = DynamicRouter::default();
        router.register_routes("a", &[IngressRoute::ingress("svc.example.com")]);
        let snapshot = router.host_buckets("svc.example.com").unwrap();

        router.register_routes("b", &[IngressRoute::ingress("svc.example.com")]);
        router.unregister_routes("a");

        let held: Vec<_> = snapshot
            .iter()
            .flat_map(|b| b.workloads.iter().cloned())
            .collect();
        assert_eq!(held, ["a"]);
        let now: Vec<_> = router
            .host_buckets("svc.example.com")
            .unwrap()
            .iter()
            .flat_map(|b| b.workloads.iter().cloned())
            .collect();
        assert_eq!(now, ["b"]);
    }

    #[test]
    fn concurrent_route_churn_preserves_shared_replicas_and_held_snapshots() {
        let router = Arc::new(DynamicRouter::default());
        let shared = IngressRoute::ingress("shared.example.com");
        router.register_routes("anchor", std::slice::from_ref(&shared));
        let held = router.host_buckets("shared.example.com").unwrap();
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let router = &router;
                let shared = &shared;
                scope.spawn(move || {
                    for index in 0..1000 {
                        let id = format!("worker-{worker}-{index}");
                        let distinct =
                            IngressRoute::ingress(format!("w{worker}-{index}.example.com"));
                        router.register_routes(&id, &[shared.clone(), distinct.clone()]);
                        assert_eq!(
                            router
                                .select_workload(&distinct.host, "/", RouteScope::Ingress)
                                .unwrap(),
                            id
                        );
                        assert!(
                            router
                                .select_workload(&shared.host, "/", RouteScope::Ingress)
                                .is_ok()
                        );
                        router.unregister_routes(&id);
                    }
                });
            }
        });
        assert_eq!(
            held[0].workloads.iter().cloned().collect::<Vec<_>>(),
            ["anchor"]
        );
        assert_eq!(
            router
                .select_workload(&shared.host, "/", RouteScope::Ingress)
                .unwrap(),
            "anchor"
        );
    }

    /// How many routes the write probes register: 100k in a release build,
    /// where their timings mean something. CI runs ignored tests in a debug
    /// build, where only their checks do, so it registers far fewer.
    const WRITE_PROBE_ROUTES: usize = if cfg!(debug_assertions) {
        5_000
    } else {
        100_000
    };

    #[test]
    #[ignore = "100k-route scaling probe; run explicitly with --release --ignored --nocapture"]
    fn routing_write_scaling() {
        for replicas in [false, true] {
            let router = DynamicRouter::default();
            let began = std::time::Instant::now();
            for index in 0..WRITE_PROBE_ROUTES {
                let host = if replicas {
                    "shared.scale.test".to_string()
                } else {
                    format!("w{index}.scale.test")
                };
                router.register_routes(&format!("w{index}"), &[IngressRoute::ingress(host)]);
            }
            let registered = began.elapsed();
            for index in 0..WRITE_PROBE_ROUTES {
                router.unregister_routes(&format!("w{index}"));
            }
            assert!(router.is_empty());
            eprintln!(
                "replicas={replicas}: register={registered:?}, register+remove={:?}",
                began.elapsed()
            );
        }
    }

    /// A writer waits only for writers on its own hostname's shard. With the
    /// writer lock of `w1.scale.test`'s shard taken, a register on
    /// `w1.scale.test` waits inside its update until the lock is released,
    /// while a register on `w2.scale.test` (another shard) finishes, even
    /// though its workload id shares a workload map shard with the waiter.
    #[test]
    fn a_writer_waits_only_for_writers_on_its_own_shard() {
        use std::sync::mpsc::{self, TryRecvError};
        use std::time::{Duration, Instant};

        assert_ne!(shard_index("w1.scale.test"), shard_index("w2.scale.test"));
        let free = (0..)
            .map(|i| format!("free{i}"))
            .find(|id| shard_index(id) == shard_index("other"))
            .unwrap();
        let router = Arc::new(DynamicRouter::default());
        let register = |workload_id: String, host: &'static str| {
            let router = Arc::clone(&router);
            let (done, finished) = mpsc::channel();
            // Not a scoped thread: a register that never returns must fail
            // this test, not hang it at the join.
            std::thread::spawn(move || {
                router.register_routes(&workload_id, &[IngressRoute::ingress(host)]);
                let _ = done.send(());
            });
            finished
        };

        let held = router.hold_route_writer("w1.scale.test");
        let same_shard = register("other".to_string(), "w1.scale.test");
        // Judge only once the register is inside its update: there it holds
        // its own record while it waits on `w1.scale.test`'s writer, so its
        // record stops reading as absent.
        let deadline = Instant::now() + Duration::from_secs(10);
        while router.try_recorded_routes("other") == Ok(None) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let other_shard =
            register(free.clone(), "w2.scale.test").recv_timeout(Duration::from_secs(10));
        // A register that does not wait for the writer is done well within this.
        std::thread::sleep(Duration::from_millis(50));
        let while_held = (router.try_recorded_routes("other"), same_shard.try_recv());
        drop(held);
        let after_release = same_shard.recv_timeout(Duration::from_secs(10));

        assert_eq!(
            other_shard,
            Ok(()),
            "a register on another shard waited for the held writer, or for \
             a waiting register whose workload id shares its map shard"
        );
        assert_eq!(
            while_held,
            (Err(WouldBlock), Err(TryRecvError::Empty)),
            "a register on the held writer's shard did not wait inside its update"
        );
        assert_eq!(after_release, Ok(()));
        assert_eq!(
            router
                .select_workload("w2.scale.test", "/", RouteScope::Ingress)
                .unwrap(),
            free
        );
        assert_eq!(
            router
                .select_workload("w1.scale.test", "/", RouteScope::Ingress)
                .unwrap(),
            "other"
        );
    }

    /// A workload's record and its routes change together: an unregister that
    /// waits on the first hostname shard it edits still holds the workload's
    /// record, so no one can see the record gone while its routes still serve
    /// it, or register the workload again in between.
    #[test]
    fn a_workloads_record_and_routes_change_together() {
        use std::time::{Duration, Instant};

        let routes: Vec<_> = (0..8)
            .map(|i| IngressRoute::ingress(format!("r{i}.race.test")))
            .collect();
        // `edit_shards` edits shards in index order, so the lowest is first.
        let first = routes
            .iter()
            .min_by_key(|route| shard_index(&route.host))
            .unwrap();
        let router = Arc::new(DynamicRouter::default());
        router.register_routes("w", &routes);

        let writer = router.hold_route_writer(&first.host);
        let (done, unregistered) = std::sync::mpsc::channel();
        {
            let router = Arc::clone(&router);
            // Not joined: an unregister that never returns must fail this
            // test, not hang it.
            std::thread::spawn(move || {
                router.unregister_routes("w");
                let _ = done.send(());
            });
        }
        // Wait for the unregister to take the record (or, in a design that
        // releases it early, to drop it).
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(router.try_recorded_routes("w"), Ok(Some(_))) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        // Give a design that frees the record before its shard edits the
        // time to do so; the right one keeps it until `writer` is dropped.
        std::thread::sleep(Duration::from_millis(50));
        let mid_edit = router.try_recorded_routes("w");
        drop(writer);
        let finished = unregistered.recv_timeout(Duration::from_secs(10));

        assert_eq!(
            mid_edit,
            Err(WouldBlock),
            "the workload's record was free while its unregister was mid-edit"
        );
        assert_eq!(finished, Ok(()), "the unregister never finished");
        assert!(router.is_empty());
    }

    /// Writers on one hostname's shard take turns: none of 4000 replicas
    /// registered at once from 8 threads is lost to another writer's store.
    #[test]
    fn concurrent_registers_on_one_hostname_lose_no_replica() {
        let router = DynamicRouter::default();
        let route = IngressRoute::ingress("shared.race.test");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let (router, route) = (&router, &route);
                scope.spawn(move || {
                    for index in 0..500 {
                        router.register_routes(
                            &format!("t{thread}-{index}"),
                            std::slice::from_ref(route),
                        );
                    }
                });
            }
        });
        let buckets = router.host_buckets("shared.race.test").unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].workloads.len(), 4000);
    }

    /// Registering a workload again with other routes drops it from the
    /// routes it no longer lists, so an unbind leaves none of them behind.
    #[test]
    fn re_registering_with_other_routes_drops_the_old_ones() {
        let router = DynamicRouter::default();
        router.register_routes(
            "w",
            &[
                IngressRoute::ingress("kept.reregister.test"),
                IngressRoute::ingress("dropped.reregister.test"),
            ],
        );
        router.register_routes(
            "w",
            &[
                IngressRoute::ingress("kept.reregister.test"),
                IngressRoute::ingress("added.reregister.test"),
            ],
        );

        assert!(router.host_buckets("dropped.reregister.test").is_none());
        for host in ["kept.reregister.test", "added.reregister.test"] {
            assert_eq!(
                router
                    .select_workload(host, "/", RouteScope::Ingress)
                    .unwrap(),
                "w"
            );
        }
        router.unregister_routes("w");
        assert!(router.is_empty());
    }

    /// A register and an unregister of one workload that overlap, as when a
    /// service restart races a stop, leave the workload map and the shards
    /// agreeing: every route serves the workload exactly when the map still
    /// records it.
    #[test]
    fn racing_register_and_unregister_of_one_workload_agree() {
        let routes: Vec<_> = (0..8)
            .map(|i| IngressRoute::ingress(format!("r{i}.race.test")))
            .collect();
        for _ in 0..500 {
            let router = DynamicRouter::default();
            router.register_routes("w", &routes);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    router.unregister_routes("w");
                });
                scope.spawn(|| {
                    start.wait();
                    router.register_routes("w", &routes);
                });
            });
            let recorded = router.recorded_routes("w").is_some();
            for route in &routes {
                assert_eq!(
                    router
                        .select_workload(&route.host, "/", RouteScope::Ingress)
                        .is_ok(),
                    recorded,
                    "{} disagrees with the workload map",
                    route.host
                );
            }
        }
    }

    #[test]
    #[ignore = "prints route write throughput by thread count; run with --release --ignored --nocapture"]
    fn routing_write_scaling_across_threads() {
        const REGISTERS: usize = WRITE_PROBE_ROUTES;
        for replicas in [false, true] {
            for threads in [1, 2, 4, 8] {
                let router = DynamicRouter::default();
                let began = std::time::Instant::now();
                std::thread::scope(|scope| {
                    for thread in 0..threads {
                        let router = &router;
                        scope.spawn(move || {
                            for index in 0..REGISTERS / threads {
                                let host = if replicas {
                                    "shared.scale.test".to_string()
                                } else {
                                    format!("t{thread}-w{index}.scale.test")
                                };
                                router.register_routes(
                                    &format!("t{thread}-w{index}"),
                                    &[IngressRoute::ingress(host)],
                                );
                            }
                        });
                    }
                });
                let rate = REGISTERS as f64 / began.elapsed().as_secs_f64();
                eprintln!("replicas={replicas} threads={threads}: {rate:.0} registers/s");

                // CI runs ignored tests, so check that no registration was lost.
                let recorded = router.recorded_workloads();
                let routed: usize = if replicas {
                    router
                        .host_buckets("shared.scale.test")
                        .map_or(0, |buckets| buckets.iter().map(|b| b.workloads.len()).sum())
                } else {
                    router
                        .hosts
                        .iter()
                        .map(|shard| shard.routes.0.load().len())
                        .sum()
                };
                assert_eq!(recorded, REGISTERS, "a registration left no record");
                assert_eq!(routed, REGISTERS, "a registration left no route");
            }
        }
    }

    /// A body error a local dispatch already produced reaches the guest as
    /// itself: the between-frames clock hands it back unchanged rather than
    /// reclassifying it as a transport failure, which is what keeps a
    /// co-located callee's own error-code intact on the way to its caller.
    #[tokio::test]
    async fn an_already_classified_body_error_is_handed_back_unchanged() {
        use wasmtime_wasi_http::Error;

        struct Failing(Option<Error>);
        impl hyper::body::Body for Failing {
            type Data = bytes::Bytes;
            type Error = Error;
            fn poll_frame(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, Error>>>
            {
                std::task::Poll::Ready(self.0.take().map(Err))
            }
        }

        let body = TimedBody::new(
            Failing(Some(Error::HttpRequestBodySize(Some(42)))).boxed_unsync(),
            Duration::from_secs(5),
        );
        let err = BodyExt::collect(body).await.err();
        assert!(
            matches!(err, Some(Error::HttpRequestBodySize(Some(42)))),
            "expected the callee's own error, got {err:?}"
        );
    }

    /// One unready replica must not send callers to the network while a ready
    /// one serves the same route.
    #[tokio::test]
    async fn route_local_egress_skips_replicas_that_cannot_serve() {
        let router = DynamicRouter::default();
        for id in ["ready", "starting"] {
            router.register_routes(id, &[IngressRoute::local("svc.internal", "")]);
        }
        let uri: hyper::Uri = "http://svc.internal/x".parse().unwrap();

        for _ in 0..50 {
            assert_eq!(
                router.route_local_egress(&uri, &mut |id| id == "ready"),
                Some("ready".to_string())
            );
        }
        assert_eq!(
            router.route_local_egress(&uri, &mut |_| false),
            None,
            "with no replica able to serve, the caller egresses"
        );
    }

    /// A route is registered before the handle that serves it: routes go in
    /// first, then `instantiate_pre` is awaited, then the handle is inserted —
    /// and only for a component exporting `wasi:http`. So a matched route may
    /// point at a workload the ingress cannot dispatch to, briefly during start
    /// or permanently for a workload that declared `localRoute` without the
    /// export. Egress must fall back to the network there, not error.
    #[tokio::test]
    async fn a_matched_route_without_a_handle_is_not_dispatchable() {
        let server = Ingress::builder(DynamicRouter::default(), "127.0.0.1:0".parse().unwrap())
            .local_routing(true)
            .build()
            .await
            .unwrap();

        // Register the route the way `on_workload_resolved` does, without ever
        // inserting a handle — exactly the state a non-HTTP workload lands in.
        server
            .router
            .register_routes("unservable", &[IngressRoute::local("svc.internal", "")]);

        assert_eq!(
            server
                .router
                .route_local_egress(&"http://svc.internal/x".parse().unwrap(), &mut |_| true),
            Some("unservable".to_string()),
            "the route matches — this is precisely the trap"
        );
        assert!(
            server.resolve_local_target("unservable").is_none(),
            "with no service handler and no workload handle there is nothing to \
             dispatch to, so the caller must egress instead of getting a \
             local-dispatch error"
        );

        // A registered service handler is what makes it dispatchable.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        server
            .on_service_http_resolved("unservable", &[IngressRoute::local("svc.internal", "")], tx)
            .await
            .unwrap();
        assert!(
            matches!(
                server.resolve_local_target("unservable"),
                Some(LocalTarget::Service(_))
            ),
            "a registered service handler is the destination local dispatch resolves to"
        );

        drop(rx);
        assert!(
            server.resolve_local_target("unservable").is_none(),
            "a stopped service would take the request body and fail the send, so the \
             caller egresses"
        );
    }

    // --- the Ingress/Local partition ---

    /// The central guarantee of the two-key design: publishing a name to the
    /// network does not make it locally reachable, and declaring a `localRoute`
    /// does not expose it to the network. Anyone inside the cluster can dial the
    /// host's port with a forged `Host` header, so a local-only name leaking
    /// into inbound routing would be a real hole.
    #[tokio::test]
    async fn ingress_and_local_routes_do_not_leak_into_each_other() {
        let router = DynamicRouter::default();
        router.register_routes(
            "callee",
            &[
                IngressRoute::ingress("public.example.com"),
                IngressRoute::local("callee.internal", ""),
            ],
        );

        // The public name is not short-circuited for a co-located caller.
        assert_eq!(
            router.route_local_egress(&"http://public.example.com/x".parse().unwrap(), &mut |_| {
                true
            }),
            None,
            "a host/host-aliases name must not be locally routed"
        );
        // The local-only name is not reachable from the network.
        assert!(
            router
                .select_workload("callee.internal", "/x", RouteScope::Ingress)
                .is_err(),
            "a localRoute name must not answer a forged inbound Host header"
        );

        // Each is reachable at its own scope.
        assert_eq!(
            router
                .select_workload("public.example.com", "/x", RouteScope::Ingress)
                .unwrap(),
            "callee"
        );
        assert_eq!(
            router.route_local_egress(&"http://callee.internal/x".parse().unwrap(), &mut |_| true),
            Some("callee".to_string())
        );
    }

    /// One name may be declared at both scopes, and then it works both ways —
    /// the scopes are a partition of the table, not a restriction on what an
    /// author may say.
    #[tokio::test]
    async fn one_name_may_be_declared_at_both_scopes() {
        let router = DynamicRouter::default();
        router.register_routes(
            "callee",
            &[
                IngressRoute::ingress("both.example.com"),
                IngressRoute::local("both.example.com", ""),
            ],
        );

        assert_eq!(
            router
                .select_workload("both.example.com", "/x", RouteScope::Ingress)
                .unwrap(),
            "callee"
        );
        assert_eq!(
            router.route_local_egress(&"http://both.example.com/x".parse().unwrap(), &mut |_| true),
            Some("callee".to_string())
        );
    }

    // --- path-scoped local routes ---

    /// Prefixes match on `/` segment boundaries, so a route scoped to `/fn`
    /// does not swallow `/fnord`. The empty prefix is the catch-all.
    #[test]
    fn path_prefixes_match_on_segment_boundaries() {
        assert!(NormalizedPathPrefix::new("").matches("/anything"));
        assert!(NormalizedPathPrefix::new("/fn").matches("/fn"));
        assert!(NormalizedPathPrefix::new("/fn").matches("/fn/x"));
        assert!(!NormalizedPathPrefix::new("/fn").matches("/fnord"));
        assert!(!NormalizedPathPrefix::new("/fn").matches("/"));
        assert!(!NormalizedPathPrefix::new("/fn").matches("/other/fn"));
    }

    /// Whatever an author writes, the table stores one canonical form, so the
    /// two sides of a lookup cannot disagree over a slash.
    #[test]
    fn path_prefixes_are_normalized_to_one_form() {
        assert_eq!(NormalizedPathPrefix::new("/api").as_str(), "/api");
        assert_eq!(NormalizedPathPrefix::new("/api/").as_str(), "/api");
        assert_eq!(NormalizedPathPrefix::new(" api ").as_str(), "/api");
        assert_eq!(NormalizedPathPrefix::new("/").as_str(), "");
        assert_eq!(NormalizedPathPrefix::new("").as_str(), "");
    }

    /// Two workloads declaring the same local hostname under different prefixes
    /// must resolve independently. Keyed on the hostname alone they landed in
    /// one replica set and a caller got whichever the random pick returned.
    #[tokio::test]
    async fn path_scoped_local_routes_resolve_independently_on_one_hostname() {
        let router = DynamicRouter::default();
        router.register_routes("api", &[IngressRoute::local("svc.internal", "/api")]);
        router.register_routes("web", &[IngressRoute::local("svc.internal", "/web")]);

        let local = |uri: &str| {
            router.route_local_egress(&uri.parse::<hyper::Uri>().unwrap(), &mut |_| true)
        };

        assert_eq!(local("http://svc.internal/api"), Some("api".into()));
        assert_eq!(local("http://svc.internal/api/items"), Some("api".into()));
        assert_eq!(local("http://svc.internal/web"), Some("web".into()));
        assert_eq!(
            local("http://svc.internal/other"),
            None,
            "a path no local route claims egresses to the network instead of guessing"
        );
    }

    /// A hostname served only under a narrower prefix must report the path as
    /// the reason, not pretend the hostname is unknown — the two are different
    /// configuration mistakes.
    #[tokio::test]
    async fn a_path_outside_every_prefix_is_reported_as_such() {
        let router = DynamicRouter::default();
        router.register_routes("api", &[IngressRoute::local("svc.internal", "/api")]);

        let err = router
            .select_workload("svc.internal", "/other", RouteScope::Local)
            .unwrap_err();
        assert!(
            matches!(err, RouteError::NoWorkloadForPath { .. }),
            "expected NoWorkloadForPath, got {err:?}"
        );
        assert_eq!(err.status(), 404);

        let err = router
            .select_workload("nope.internal", "/api", RouteScope::Local)
            .unwrap_err();
        assert!(
            matches!(err, RouteError::NoWorkloadForHost(_)),
            "an unserved hostname is a different failure, got {err:?}"
        );
    }

    /// The most specific prefix wins, and a bare `localRoute` registered
    /// alongside scoped ones is a fallback rather than a shadow over them.
    #[tokio::test]
    async fn the_longest_matching_prefix_wins_over_a_catch_all() {
        let router = DynamicRouter::default();
        router.register_routes("root", &[IngressRoute::local("svc.internal", "")]);
        router.register_routes("api", &[IngressRoute::local("svc.internal", "/api")]);
        router.register_routes("v2", &[IngressRoute::local("svc.internal", "/api/v2")]);

        let local = |uri: &str| {
            router.route_local_egress(&uri.parse::<hyper::Uri>().unwrap(), &mut |_| true)
        };

        assert_eq!(local("http://svc.internal/api/v2/items"), Some("v2".into()));
        assert_eq!(local("http://svc.internal/api/v1"), Some("api".into()));
        assert_eq!(
            local("http://svc.internal/elsewhere"),
            Some("root".into()),
            "the bare localRoute still serves paths no scoped route claims"
        );
    }

    /// Unbinding one path-scoped workload must leave its neighbours on the same
    /// hostname untouched, and must not leave an empty bucket that a later
    /// lookup would match and find nothing in.
    #[tokio::test]
    async fn unbinding_one_path_route_leaves_its_neighbours_serving() {
        let router = DynamicRouter::default();
        router.register_routes("api", &[IngressRoute::local("svc.internal", "/api")]);
        router.register_routes("web", &[IngressRoute::local("svc.internal", "/web")]);

        router.on_workload_unbind("api").await.unwrap();

        assert_eq!(
            router
                .select_workload("svc.internal", "/web", RouteScope::Local)
                .unwrap(),
            "web"
        );
        let err = router
            .select_workload("svc.internal", "/api", RouteScope::Local)
            .unwrap_err();
        assert!(
            matches!(err, RouteError::NoWorkloadForPath { .. }),
            "the vacated prefix must stop resolving, got {err:?}"
        );

        router.on_workload_unbind("web").await.unwrap();
        let err = router
            .select_workload("svc.internal", "/web", RouteScope::Local)
            .unwrap_err();
        assert!(
            matches!(err, RouteError::NoWorkloadForHost(_)),
            "the last route leaving must drop the hostname entirely, got {err:?}"
        );
    }

    /// Unbinding must clear a workload's routes at *both* scopes. Keying bucket
    /// removal on the prefix alone would strand whichever of the two shared it.
    #[tokio::test]
    async fn unbind_clears_both_scopes_for_one_name() {
        let router = DynamicRouter::default();
        router.register_routes(
            "callee",
            &[
                IngressRoute::ingress("both.example.com"),
                IngressRoute::local("both.example.com", ""),
            ],
        );

        router.on_workload_unbind("callee").await.unwrap();

        assert!(
            router
                .select_workload("both.example.com", "/", RouteScope::Ingress)
                .is_err(),
            "the ingress route must be gone"
        );
        assert_eq!(
            router.route_local_egress(&"http://both.example.com/".parse().unwrap(), &mut |_| true),
            None,
            "the local route must be gone too"
        );
    }

    /// Replicas of one workload share a `(hostname, prefix, scope)` bucket, so
    /// path-scoping must not cost the random spread across them.
    #[tokio::test]
    async fn replicas_of_a_path_scoped_route_share_one_bucket() {
        let router = DynamicRouter::default();
        for id in ["r0", "r1"] {
            router.register_routes(id, &[IngressRoute::local("svc.internal", "/api")]);
        }

        let mut seen = BTreeSet::new();
        for _ in 0..200 {
            seen.insert(
                router
                    .select_workload("svc.internal", "/api", RouteScope::Local)
                    .unwrap(),
            );
        }
        assert_eq!(
            seen,
            BTreeSet::from(["r0".to_string(), "r1".to_string()]),
            "both replicas must be selected"
        );
    }

    /// Hostnames are case-insensitive per RFC 1123, and both scopes must agree
    /// on that — previously registration preserved case while only the egress
    /// lookup folded it, so a mixed-case registration was unreachable.
    #[tokio::test]
    async fn hostname_matching_is_case_insensitive_at_both_scopes() {
        let router = DynamicRouter::default();
        router.register_routes(
            "callee",
            &[
                IngressRoute::ingress("Callee.Public"),
                IngressRoute::local("Callee.Internal", "/Hello"),
            ],
        );

        assert_eq!(
            router
                .select_workload("CALLEE.PUBLIC", "/", RouteScope::Ingress)
                .unwrap(),
            "callee"
        );
        assert_eq!(
            router.route_local_egress(
                &"http://CALLEE.INTERNAL/Hello".parse().unwrap(),
                &mut |_| true
            ),
            Some("callee".to_string()),
        );
        assert_eq!(
            router.route_local_egress(
                &"http://callee.internal/hello".parse().unwrap(),
                &mut |_| true
            ),
            None,
            "paths are case-sensitive even though hostnames are not"
        );
    }

    /// A fixed-length body: yields `data` once, then waits on trailers that
    /// never come, reporting how much of its declared length is left.
    struct FixedLength {
        data: Option<bytes::Bytes>,
        remaining: u64,
    }

    impl hyper::body::Body for FixedLength {
        type Data = bytes::Bytes;
        type Error = wasmtime_wasi_http::Error;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            match self.data.take() {
                Some(data) => {
                    self.remaining -= data.len() as u64;
                    std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(data))))
                }
                None => std::task::Poll::Pending,
            }
        }

        fn size_hint(&self) -> hyper::body::SizeHint {
            hyper::body::SizeHint::with_exact(self.remaining)
        }
    }

    /// The completion the ingress gives a `method` request over `version`.
    fn ingress_completion(
        version: hyper::Version,
        method: hyper::Method,
    ) -> ResponseBodyCompletion {
        let request = hyper::Request::builder()
            .method(method)
            .extension(Framing::for_network(version))
            .body(())
            .unwrap();
        ResponseBodyCompletion::for_request(&request)
    }

    /// Dropped with `polls` frames read, as hyper drops a body; whether the
    /// call was left abandoned.
    async fn abandoned_after(
        completion: ResponseBodyCompletion,
        polls: usize,
        data: &'static [u8],
        declared: u64,
    ) -> bool {
        let call = DispatchedCall::new("test", Duration::from_secs(60));
        let flag = call.flag();
        let ((), watch) = call.await_head(async {}).await.expect("a reply");
        let inner = FixedLength {
            data: Some(bytes::Bytes::from_static(data)),
            remaining: declared,
        }
        .boxed_unsync();
        let mut body = watch_body(hyper::Response::new(inner), watch, completion).into_body();
        for _ in 0..polls {
            let _ = body.frame().await;
        }
        drop(body);
        flag.is_armed()
    }

    /// hyper stops polling a fixed-length body once its declared length is
    /// written, before its trailers resolve: that response was delivered.
    #[tokio::test]
    async fn a_spent_fixed_length_body_is_not_abandoned() {
        assert!(!abandoned_after(ResponseBodyCompletion::HTTP1, 1, b"hello", 5).await);
    }

    /// Dropped with bytes still owed, the exchange broke off.
    #[tokio::test]
    async fn a_fixed_length_body_dropped_short_is_abandoned() {
        assert!(abandoned_after(ResponseBodyCompletion::HTTP1, 0, b"hello", 5).await);
    }

    #[tokio::test]
    async fn an_empty_http1_body_is_not_abandoned_without_polling() {
        assert!(!abandoned_after(ResponseBodyCompletion::HTTP1, 0, b"", 0).await);
    }

    #[tokio::test]
    async fn http2_pending_trailers_keep_abandonment_armed() {
        let completion = ingress_completion(hyper::Version::HTTP_2, hyper::Method::GET);
        assert!(abandoned_after(completion, 1, b"hello", 5).await);
        assert!(abandoned_after(completion, 0, b"", 0).await);
    }

    #[tokio::test]
    async fn local_pending_trailers_keep_abandonment_armed() {
        let request = hyper::Request::new(());
        let completion = ResponseBodyCompletion::for_request(&request);
        assert!(abandoned_after(completion, 1, b"hello", 5).await);
    }

    #[tokio::test]
    async fn completed_trailers_disarm_abandonment() {
        let call = DispatchedCall::new("test", Duration::from_secs(60));
        let flag = call.flag();
        let ((), watch) = call.await_head(async {}).await.expect("a reply");
        let inner = http_body_util::Full::new(bytes::Bytes::from_static(b"hello"))
            .map_err(|never| match never {})
            .with_trailers(std::future::ready(Some(Ok(hyper::HeaderMap::new()))))
            .boxed_unsync();
        let mut body = watch_body(
            hyper::Response::new(inner),
            watch,
            ResponseBodyCompletion::STREAM,
        )
        .into_body();
        body.frame().await.expect("data").expect("valid frame");
        let frame = body.frame().await.expect("trailers").expect("valid frame");
        assert!(frame.is_trailers());
        drop(body);
        assert!(!flag.is_armed());
    }

    #[test]
    fn responses_carrying_no_content_are_recognized() {
        let get = ingress_completion(hyper::Version::HTTP_11, hyper::Method::GET);
        let head = ingress_completion(hyper::Version::HTTP_11, hyper::Method::HEAD);
        assert!(head.carries_no_content(hyper::StatusCode::OK));
        for status in [100, 101, 204, 304] {
            assert!(get.carries_no_content(hyper::StatusCode::from_u16(status).unwrap()));
        }
        for status in [200, 205] {
            assert!(!get.carries_no_content(hyper::StatusCode::from_u16(status).unwrap()));
        }

        let connect = ingress_completion(hyper::Version::HTTP_2, hyper::Method::CONNECT);
        for status in [200, 204, 299] {
            assert!(connect.carries_no_content(hyper::StatusCode::from_u16(status).unwrap()));
        }
        assert!(!connect.carries_no_content(hyper::StatusCode::NOT_FOUND));
    }

    /// A request without the ingress's framing still has its method read.
    #[test]
    fn a_request_without_framing_keeps_its_method() {
        let request = hyper::Request::head("/").body(()).unwrap();
        let completion = ResponseBodyCompletion::for_request(&request);
        assert!(completion.carries_no_content(hyper::StatusCode::OK));
    }

    /// A HEAD response carries no content, even one declaring a length.
    #[tokio::test]
    async fn a_whole_head_response_dropped_unpolled_does_not_arm() {
        for version in [hyper::Version::HTTP_11, hyper::Version::HTTP_2] {
            let head = ingress_completion(version, hyper::Method::HEAD);
            assert!(!abandoned_after(head, 0, b"hello", 5).await, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_connect_2xx_response_dropped_unpolled_does_not_arm() {
        for version in [hyper::Version::HTTP_11, hyper::Version::HTTP_2] {
            let connect = ingress_completion(version, hyper::Method::CONNECT);
            assert!(
                !abandoned_after(connect, 0, b"hello", 5).await,
                "{version:?}"
            );
        }
    }

    /// A refused CONNECT carries content like any other response.
    #[tokio::test]
    async fn a_connect_error_response_dropped_unpolled_arms() {
        let call = DispatchedCall::new("test", Duration::from_secs(60));
        let flag = call.flag();
        let ((), watch) = call.await_head(async {}).await.expect("a reply");
        let body = FixedLength {
            data: None,
            remaining: 5,
        }
        .boxed_unsync();
        let mut resp = hyper::Response::new(body);
        *resp.status_mut() = hyper::StatusCode::NOT_FOUND;
        let connect = ingress_completion(hyper::Version::HTTP_11, hyper::Method::CONNECT);
        drop(watch_body(resp, watch, connect));
        assert!(flag.is_armed());
    }

    #[tokio::test]
    async fn a_local_head_response_counts_as_delivered() {
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<ServiceHttpJob>(1);
        let (flag_tx, flag_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let job = jobs.recv().await.expect("a job");
            let _ = flag_tx.send(Arc::clone(&job.abandoned));
            let body = FixedLength {
                data: None,
                remaining: 5,
            }
            .boxed_unsync();
            let _ = job.resp_tx.send(Ok(hyper::Response::new(body)));
        });

        let request = hyper::Request::head("http://callee/")
            .body(WasiBody::default())
            .unwrap();
        let response = dispatch_local(
            "callee",
            request,
            LocalTarget::Service(sender),
            GuestMeter::default(),
            Arc::new(GatewayHeaders::default()),
        )
        .await
        .expect("a response");
        drop(response);
        let flag = flag_rx.await.expect("the call's flag");
        assert!(!flag.is_armed());
    }

    /// A body owing bytes it never sends; dropped, it reports whether it was
    /// polled.
    struct OwedBody {
        polled: bool,
        dropped: Option<tokio::sync::oneshot::Sender<bool>>,
    }

    impl hyper::body::Body for OwedBody {
        type Data = bytes::Bytes;
        type Error = wasmtime_wasi_http::Error;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            self.polled = true;
            std::task::Poll::Pending
        }

        fn size_hint(&self) -> hyper::body::SizeHint {
            hyper::body::SizeHint::with_exact(5)
        }
    }

    impl Drop for OwedBody {
        fn drop(&mut self) {
            if let Some(dropped) = self.dropped.take() {
                let _ = dropped.send(self.polled);
            }
        }
    }

    /// Pins [`ResponseBodyCompletion::carries_no_content`] to the server, which
    /// drops the body of a response without content unpolled.
    #[tokio::test]
    async fn served_responses_without_content_are_delivered() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = DevRouter::default();
        router.on_service_http_resolved("svc", &[]).await.unwrap();
        let (sender, mut jobs) = mpsc::channel::<ServiceHttpJob>(1);
        let services = Arc::new(RwLock::new(HashMap::from([("svc".to_string(), sender)])));
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        // Every body owes bytes. The last case is the control: its client
        // leaves while the server waits on the body.
        let cases = [
            ("HEAD", 200, false),
            ("GET", 204, false),
            ("GET", 304, false),
            ("GET", 200, true),
        ];
        let limit = ConnectionLimit::new(cases.len());
        let server = tokio::spawn(async move {
            run_http_server(
                listener,
                Arc::new(router),
                WorkloadHandles::default(),
                services,
                &mut shutdown_rx,
                None,
                Arc::default(),
                Arc::default(),
                Meters::default().guest(),
                limit,
            )
            .await
        });

        let mut outcomes = Vec::new();
        let exchanges = async {
            for (method, status, client_leaves) in cases {
                let mut client = TcpStream::connect(addr).await.unwrap();
                let request = format!("{method} / HTTP/1.1\r\nHost: svc.test\r\n\r\n");
                client.write_all(request.as_bytes()).await.unwrap();

                let job = jobs.recv().await.expect("a job");
                let (dropped_tx, dropped) = tokio::sync::oneshot::channel();
                let body = OwedBody {
                    polled: false,
                    dropped: Some(dropped_tx),
                }
                .boxed_unsync();
                let mut response = hyper::Response::new(body);
                *response.status_mut() = hyper::StatusCode::from_u16(status).unwrap();
                let _ = job.resp_tx.send(Ok(response));

                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(client.read_u8().await.expect("a response head"));
                }
                assert!(
                    head.starts_with(format!("HTTP/1.1 {status} ").as_bytes()),
                    "{}",
                    String::from_utf8_lossy(&head)
                );
                if client_leaves {
                    drop(client);
                }

                let polled = dropped.await.expect("the body reports its drop");
                // On one runtime thread, a watch wrapping the body was dropped with it.
                outcomes.push((method, status, polled, job.abandoned.is_armed()));
            }
        };
        // A body the server keeps is never dropped, so bound the wait.
        let stalled = tokio::time::timeout(Duration::from_secs(10), exchanges)
            .await
            .is_err();
        assert!(!stalled, "an exchange stalled after {outcomes:?}");
        assert_eq!(
            outcomes,
            [
                ("HEAD", 200, false, false),
                ("GET", 204, false, false),
                ("GET", 304, false, false),
                ("GET", 200, true, true),
            ]
        );

        let _ = shutdown_tx.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    }
}
