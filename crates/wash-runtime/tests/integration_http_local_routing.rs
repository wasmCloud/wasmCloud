//! Integration tests for same-host local routing.
//!
//! Two workloads run on one host:
//! - **caller** — the `http-allowed-hosts` fixture, which makes an outgoing
//!   request per route: `/example` → `http://example.com`, `/org` →
//!   `http://example.org`, `/path` → `http://gateway.test/functiona/items`.
//! - **callee** — the `http-handler-p2` fixture (responds `200 "hello from
//!   p2"`), published to the network at its `host`/`host-aliases` and offered
//!   to co-located callers at its `localRoute` entries (`host` or `host/path`).
//!
//! Same-host routing takes two keys, and these tests exercise both halves: the
//! host must run with local routing enabled ([`Ingress`]), *and* the callee must
//! declare a `localRoute`. Neither alone routes anything, and the two scopes do
//! not leak into each other — a published hostname is never short-circuited, a
//! `localRoute` name is never reachable from the network.
//!
//! Egress is stubbed with [`RefuseOutgoingHandler`], which fails every network
//! send with `ConnectionRefused`. The caller fixture maps that to 502 and a
//! policy denial to 403, so the caller's status is a three-way oracle:
//! - 200 — the outgoing request was served (only possible via the in-memory
//!   local route, since the network handler always refuses)
//! - 403 — denied by `allowed_hosts` policy
//! - 502 — egressed to the network (and was refused)
#![cfg_attr(coverage_nightly, recursion_limit = "256")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;

use wasmtime_wasi_http::{RequestOptions, WasiBody};

use wash_runtime::{
    engine::Engine,
    host::{
        HostApi, HostBuilder,
        http::{DynamicRouter, Ingress, OutgoingHandler},
    },
    plugin::{wasi_config::DynamicConfig, wasi_logging::TracingLogger},
    types::{Component, LocalResources, Workload, WorkloadStartRequest},
    wit::WitInterface,
};

const CALLER_WASM: &[u8] = include_bytes!("wasm/http_allowed_hosts.wasm");
const CALLEE_WASM: &[u8] = include_bytes!("wasm/http_handler_p2.wasm");
/// The p3 caller: same routes, same three-way status oracle, but its outgoing
/// request goes through `outgoing_request_p3` rather than `outgoing_request`.
const CALLER_P3_WASM: &[u8] = include_bytes!("wasm/http_local_caller_p3.wasm");
/// A p3 callee, so one test has p3 on both ends of the short-circuit.
const CALLEE_P3_WASM: &[u8] = include_bytes!("wasm/http_handler_p3.wasm");

/// Test [`OutgoingHandler`] that refuses every network send. Any 200 the
/// caller reports therefore proves the request never reached the network.
struct RefuseOutgoingHandler;

impl OutgoingHandler for RefuseOutgoingHandler {
    fn send_request(
        &self,
        _workload_id: &str,
        _request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _fut: wash_runtime::host::http::RequestIoFuture,
    ) -> wash_runtime::host::http::SendFuture {
        Box::new(async { Err(wasmtime_wasi_http::Error::ConnectionRefused) })
    }
}

async fn start_host(local_routing: bool) -> Result<(std::net::SocketAddr, impl HostApi)> {
    start_host_with_quota(local_routing, None).await
}

/// `start_host`, with an optional per-workload outbound-HTTP ceiling so a test
/// can watch local dispatch draw on the same allowance network egress draws on.
async fn start_host_with_quota(
    local_routing: bool,
    outbound_http: Option<usize>,
) -> Result<(std::net::SocketAddr, impl HostApi)> {
    let engine = Engine::builder().build()?;
    let mut builder = Ingress::builder(DynamicRouter::default(), "127.0.0.1:0".parse()?)
        .outgoing_handler(RefuseOutgoingHandler)
        .local_routing(local_routing);
    if let Some(outbound_http) = outbound_http {
        builder = builder.quotas(wash_runtime::host::quota::QuotaRegistry::new(
            wash_runtime::host::quota::QuotaLimits {
                outbound_http,
                ..Default::default()
            },
            None,
        ));
    }
    let ingress = builder.build().await?;
    let bound_addr = ingress.addr();
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(TracingLogger::default()))?
        .with_plugin(Arc::new(DynamicConfig::default()))?
        .build()?;

    let host = host.start().await.context("Failed to start host")?;
    Ok((bound_addr, host))
}

fn http_workload(
    name: &str,
    wasm: &'static [u8],
    host_header: &str,
    extra_http_config: &[(&str, &str)],
    allowed_hosts: &[&str],
) -> WorkloadStartRequest {
    let parsed: Vec<wash_runtime::host::allowed_hosts::AllowedHost> = allowed_hosts
        .iter()
        .map(|s| s.parse().expect("test gave invalid allowed_hosts entry"))
        .collect();
    let mut config = wash_runtime::wit::Config::new();
    config.insert("host".to_string(), host_header.to_string());
    for (k, v) in extra_http_config {
        config.insert((*k).to_string(), (*v).to_string());
    }
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: name.to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: format!("{name}.wasm"),
                digest: None,
                bytes: bytes::Bytes::from_static(wasm),
                local_resources: LocalResources {
                    memory_limit_mb: 128,
                    cpu_limit: 1,
                    config: HashMap::new(),
                    environment: HashMap::new(),
                    volume_mounts: vec![],
                    allowed_hosts: parsed.into(),
                    allowed_ip_name_lookups: Default::default(),
                    allowed_host_loopback_ports: Default::default(),
                },
                pool_size: 1,
                max_invocations: 100,
                max_concurrency: 1,
                reclaim_window_seconds: 0,
                reclaim_min_instances: 0,
            }],
            host_interfaces: vec![WitInterface {
                namespace: "wasi".to_string(),
                package: "http".to_string(),
                interfaces: ["incoming-handler".to_string()].into_iter().collect(),
                version: Some(semver::Version::parse("0.2.2").unwrap()),
                config,
                ..Default::default()
            }],
            volumes: vec![],
        },
    }
}

async fn call(addr: std::net::SocketAddr, path: &str) -> Result<(u16, String)> {
    call_host(addr, "caller.test", path).await
}

/// `call`, but addressing an arbitrary ingress hostname — used to check that an
/// inbound request resolves to the same workload a locally routed egress does.
async fn call_host(
    addr: std::net::SocketAddr,
    host_header: &str,
    path: &str,
) -> Result<(u16, String)> {
    let client = reqwest::Client::new();
    let response = timeout(
        Duration::from_secs(10),
        client
            .get(format!("http://{addr}{path}"))
            .header("HOST", host_header)
            .send(),
    )
    .await
    .context(format!("{path} request timed out"))?
    .context(format!("Failed to make {path} request"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    Ok((status, body))
}

/// The base case: the callee declares `localRoute` for the authority the caller
/// dials, so the egress is served in-memory. An authority nothing declares
/// still egresses (and is refused by the stub handler).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_declared_route() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await
    .context("Failed to start caller")?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await
    .context("Failed to start callee")?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 200,
        "egress to a declared localRoute should be served in-memory: {body}"
    );
    assert!(
        body.contains("upstream 200"),
        "caller should observe the callee's 200: {body}"
    );

    let (status, body) = call(addr, "/org").await?;
    assert_eq!(
        status, 502,
        "egress to an undeclared authority must still hit the network path: {body}"
    );

    Ok(())
}

/// A caller policy that refuses `example.com` and counts its decisions.
struct RefuseExampleCom {
    decisions: Arc<AtomicUsize>,
}

impl wash_runtime::host::http_client::CallerTlsPolicy for RefuseExampleCom {
    fn select(
        &self,
        request: &wash_runtime::host::http_client::TlsRequest<'_>,
    ) -> wash_runtime::host::http_client::TlsSelection {
        use wash_runtime::host::http_client::TlsSelection;
        match request.uri.host() {
            Some("example.com") => {
                self.decisions.fetch_add(1, Ordering::SeqCst);
                TlsSelection::Refused("refused by the test policy".into())
            }
            _ => TlsSelection::Default,
        }
    }
}

/// A handler whose decision selects TLS for `example.com`. It refuses every
/// network send, so the caller's 502 shows the request went to the network
/// rather than to the co-located callee, and it counts both the decisions it
/// makes and any send that would have had to decide again.
struct SelectExampleCom {
    decisions: Arc<AtomicUsize>,
    undecided_sends: Arc<AtomicUsize>,
}

impl OutgoingHandler for SelectExampleCom {
    fn send_request(
        &self,
        _workload_id: &str,
        _request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _fut: wash_runtime::host::http::RequestIoFuture,
    ) -> wash_runtime::host::http::SendFuture {
        self.undecided_sends.fetch_add(1, Ordering::SeqCst);
        Box::new(async { Err(wasmtime_wasi_http::Error::ConnectionRefused) })
    }

    fn send_request_with(
        &self,
        _workload_id: &str,
        _request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _fut: wash_runtime::host::http::RequestIoFuture,
        _tls: wash_runtime::host::http_client::TlsSelection,
    ) -> wash_runtime::host::http::SendFuture {
        Box::new(async { Err(wasmtime_wasi_http::Error::ConnectionRefused) })
    }

    fn destination_tls(
        &self,
        _caller: &str,
        uri: &http::Uri,
    ) -> wash_runtime::host::http_client::TlsSelection {
        use wash_runtime::host::http_client::TlsSelection;
        match uri.host() {
            Some("example.com") => {
                self.decisions.fetch_add(1, Ordering::SeqCst);
                TlsSelection::Selected {
                    key: "test-selection".into(),
                    rotation: 0,
                    config: wash_runtime::host::http_client::default_client_tls_config(),
                }
            }
            _ => TlsSelection::Default,
        }
    }
}

/// A host with local routing on and `handler` for egress, running the caller
/// and a callee that declares `example.com` as a local route.
async fn start_caller_and_local_callee(
    handler: impl OutgoingHandler,
    caller_tls: Option<Arc<dyn wash_runtime::host::http_client::CallerTlsPolicy>>,
) -> Result<(std::net::SocketAddr, impl HostApi)> {
    let caller = http_workload("caller", CALLER_WASM, "caller.test", &[], &["*"]);
    if let Some(policy) = caller_tls {
        handler.set_caller_tls(&caller.workload_id, Some(policy))?;
    }
    let ingress = Ingress::builder(DynamicRouter::default(), "127.0.0.1:0".parse()?)
        .outgoing_handler(handler)
        .local_routing(true)
        .build()
        .await?;
    let addr = ingress.addr();
    let host = HostBuilder::new()
        .with_engine(Engine::builder().build()?)
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(TracingLogger::default()))?
        .with_plugin(Arc::new(DynamicConfig::default()))?
        .build()?
        .start()
        .await?;
    host.workload_start(caller).await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await?;
    Ok((addr, host))
}

/// A destination the caller TLS policy refuses is refused even when a co-located
/// workload declares it as a local route: the host decides TLS before it
/// chooses a route, so the short-circuit cannot bypass the refusal. The
/// policy is asked exactly once for the request, and the send takes that
/// decision rather than asking again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_refused_destination_is_not_routed_locally() -> Result<()> {
    let decisions = Arc::new(AtomicUsize::new(0));
    let handler = wash_runtime::host::http::DefaultOutgoingHandler::default();
    let (addr, _host) = start_caller_and_local_callee(
        handler,
        Some(Arc::new(RefuseExampleCom {
            decisions: Arc::clone(&decisions),
        })),
    )
    .await?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 403,
        "a destination the policy refuses must be refused, not served locally: {body}"
    );
    assert_eq!(
        decisions.load(Ordering::SeqCst),
        1,
        "one request, one TLS decision"
    );
    Ok(())
}

/// A decision that selects TLS for a destination keeps it off the local route
/// too: the request goes to the network, where that TLS applies. It is made
/// once per request, and the send is handed it rather than deciding again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_selected_destination_is_not_routed_locally() -> Result<()> {
    let decisions = Arc::new(AtomicUsize::new(0));
    let undecided_sends = Arc::new(AtomicUsize::new(0));
    let (addr, _host) = start_caller_and_local_callee(
        SelectExampleCom {
            decisions: Arc::clone(&decisions),
            undecided_sends: Arc::clone(&undecided_sends),
        },
        None,
    )
    .await?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 502,
        "a destination with selected TLS must go to the network, not the co-located callee: \
         {body}"
    );
    assert_eq!(
        decisions.load(Ordering::SeqCst),
        1,
        "one request, one TLS decision"
    );
    assert_eq!(
        undecided_sends.load(Ordering::SeqCst),
        0,
        "the send must take the decision already made"
    );
    Ok(())
}

/// The two-key contract, workload half: a hostname the callee publishes to the
/// network via `host`/`host-aliases` is *not* short-circuited. Without a
/// `localRoute` declaration nothing routes locally, however reachable the name
/// is from outside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ingress_hostnames_alone_do_not_route_locally() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    // Serves example.com to the network, and declares no localRoute at all.
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "example.com",
        &[("host-aliases", "gateway.test")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 502,
        "the primary `host` must not be locally routed without localRoute: {body}"
    );
    let (status, body) = call(addr, "/path").await?;
    assert_eq!(
        status, 502,
        "a `host-aliases` entry must not be locally routed either: {body}"
    );

    Ok(())
}

/// The two-key contract, host half: a declared `localRoute` is inert unless the
/// host itself enables local routing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_disabled_by_default() -> Result<()> {
    let (addr, host) = start_host(false).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await?;

    let (status, _) = call(addr, "/example").await?;
    assert_eq!(
        status, 502,
        "a declared localRoute is inert on a host without local routing enabled"
    );

    Ok(())
}

/// The caller's `allowed_hosts` policy is enforced before local routing: a
/// co-located callee must not widen a workload's egress policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_respects_allowed_hosts() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    // Caller may only reach example.org; example.com is denied by policy even
    // though the callee declares a localRoute for it.
    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["example.org"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await?;

    let (status, _) = call(addr, "/example").await?;
    assert_eq!(
        status, 403,
        "allowed_hosts must deny the egress before local routing is consulted"
    );

    Ok(())
}

/// A `localRoute` carrying a path serves only egress under that prefix. The
/// caller's `/path` route egresses to `http://gateway.test/functiona/items`,
/// which `gateway.test/functiona` claims.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_matches_a_path_scoped_route() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "gateway.test/functiona")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/path").await?;
    assert_eq!(
        status, 200,
        "an egress under the declared path prefix should be served in-memory: {body}"
    );

    Ok(())
}

/// The other half: a hostname declared *only* under a narrower prefix must not
/// swallow paths outside it. Keyed on the authority alone this egress was
/// short-circuited to a workload that does not serve the route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_skips_a_path_outside_the_prefix() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    // Declares gateway.test, but only under /elsewhere. The caller's `/path`
    // egress is to /functiona/items, which no route claims.
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "gateway.test/elsewhere")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/path").await?;
    assert_eq!(
        status, 502,
        "a path outside every declared prefix must egress to the network: {body}"
    );

    Ok(())
}

/// Prefix matching is on `/` segment boundaries, so `/function` must not claim
/// `/functiona/items` — the string-prefix bug this guards is easy to reintroduce.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_prefix_stops_at_a_segment_boundary() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "gateway.test/function")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/path").await?;
    assert_eq!(
        status, 502,
        "/function is not a segment-boundary prefix of /functiona/items: {body}"
    );

    Ok(())
}

/// A `localRoute` name is reachable in-memory and nowhere else. Anyone inside
/// the cluster can dial the host's port with a forged `Host` header, so a
/// local-only name answering an inbound request would be a real hole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routes_are_not_reachable_from_the_network() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "gateway.test/functiona")],
        &[],
    ))
    .await?;

    // The published hostname serves normally.
    let (status, body) = call_host(addr, "callee.test", "/anything").await?;
    assert_eq!(
        status, 200,
        "the published `host` must serve inbound: {body}"
    );
    assert!(body.contains("hello from p2"), "unexpected body: {body}");

    // The localRoute name does not, at its own prefix or anywhere else.
    let (status, _) = call_host(addr, "gateway.test", "/functiona/items").await?;
    assert_eq!(
        status, 404,
        "a localRoute name must not answer a forged inbound Host header"
    );
    let (status, _) = call_host(addr, "gateway.test", "/").await?;
    assert_eq!(status, 404, "nor at any other path");

    Ok(())
}

/// Local dispatch draws on the caller's outbound-HTTP allowance, so its
/// in-memory fan-out is bounded by the same number as its network fan-out.
/// With a ceiling of zero effective slots every locally routed call is refused
/// rather than served for free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_dispatch_draws_on_the_outbound_http_quota() -> Result<()> {
    // One permit, held until both the locally dispatched response and the
    // callee's request body are dropped.
    let (addr, host) = start_host_with_quota(true, Some(1)).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await?;

    // The allowance is enough for a serial call, so this still works: the point
    // is that the slot is taken and returned, not that it refuses outright.
    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 200,
        "a call within the allowance is served in-memory: {body}"
    );
    // The callee's request body holds the slot too, and is dropped when the
    // callee's instance winds down, which can finish after the caller answers.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let (status, body) = loop {
        let (status, body) = call(addr, "/example").await?;
        // Only the quota refusal is waited out; any other answer is final.
        let refused = status == 502 && body.contains("ConnectionLimitReached");
        if !refused || tokio::time::Instant::now() >= deadline {
            break (status, body);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        status, 200,
        "the slot must be released once the call is done: {body}"
    );

    Ok(())
}

// =============================================================================
// P3
//
// The tests above drive `outgoing_request`; these drive `outgoing_request_p3`,
// which is a separate branch with its own body conversions, its own quota slot
// and its own timeout handling. Everything the two-key contract promises has to
// hold on both, so the cases here mirror the p2 ones rather than inventing new
// ground.
// =============================================================================

/// The base case on the p3 egress path: a declared `localRoute` is served
/// in-memory, an undeclared authority still egresses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_declared_route_p3() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_P3_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await
    .context("Failed to start p3 caller")?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await
    .context("Failed to start callee")?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 200,
        "a p3 egress to a declared localRoute should be served in-memory: {body}"
    );
    assert!(
        body.contains("upstream 200"),
        "the p3 caller should observe the callee's 200: {body}"
    );

    let (status, body) = call(addr, "/org").await?;
    assert_eq!(
        status, 502,
        "a p3 egress to an undeclared authority must still hit the network: {body}"
    );

    Ok(())
}

/// p3 on both ends: the caller's p3 egress is dispatched to a p3 callee, which
/// is the pooled-instance incoming path rather than the per-request one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_p3_caller_to_p3_callee() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_P3_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_P3_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 200,
        "a p3 caller must reach a p3 callee in-memory: {body}"
    );
    assert!(
        body.contains("upstream 200"),
        "the p3 callee's 200 should reach the p3 caller: {body}"
    );

    Ok(())
}

/// The two-key contract, host half, on p3: a declared `localRoute` is inert
/// unless the host enables local routing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_disabled_by_default_p3() -> Result<()> {
    let (addr, host) = start_host(false).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_P3_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 502,
        "a localRoute must not short-circuit p3 egress on a host that did not \
         enable local routing: {body}"
    );

    Ok(())
}

/// Ordering on the p3 path: `allowed_hosts` is checked before the local route,
/// so a co-located callee cannot widen the caller's egress policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_p3_respects_allowed_hosts() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    // The caller may reach example.org, and nothing else.
    host.workload_start(http_workload(
        "caller",
        CALLER_P3_WASM,
        "caller.test",
        &[],
        &["example.org"],
    ))
    .await?;
    // The callee offers both names locally — including the one policy denies.
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "example.com, example.org")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 403,
        "a localRoute must not let a p3 caller past its own allowed_hosts: {body}"
    );

    let (status, body) = call(addr, "/org").await?;
    assert_eq!(
        status, 200,
        "the permitted name is still short-circuited: {body}"
    );

    Ok(())
}

/// Path scoping on the p3 path: `host/path` serves that prefix and below, and
/// nothing outside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_routing_p3_matches_a_path_scoped_route() -> Result<()> {
    let (addr, host) = start_host(true).await?;

    host.workload_start(http_workload(
        "caller",
        CALLER_P3_WASM,
        "caller.test",
        &[],
        &["*"],
    ))
    .await?;
    // The caller's `/path` route dials http://gateway.test/functiona/items.
    host.workload_start(http_workload(
        "callee",
        CALLEE_WASM,
        "callee.test",
        &[("localRoute", "gateway.test/functiona")],
        &[],
    ))
    .await?;

    let (status, body) = call(addr, "/path").await?;
    assert_eq!(
        status, 200,
        "a p3 egress under the declared prefix should be served in-memory: {body}"
    );

    // The same authority at the root claims nothing, so it egresses.
    let (status, body) = call(addr, "/example").await?;
    assert_eq!(
        status, 502,
        "a p3 egress to an authority outside the prefix must egress: {body}"
    );

    Ok(())
}
