//! Integration tests for `DynamicRouter` — routes incoming requests to
//! workloads by Host header (with optional comma-separated aliases).
//!
//! These tests drive a live HTTP server and fan out concurrent requests
//! against it, so they run on the multi-thread runtime. Per-request
//! `timeout(...)` on individual HTTP calls guards against hangs.
//!
//! Covers:
//! - One workload registered under a primary host plus aliases: concurrent
//!   requests targeting all three hostnames all route correctly.
//! - In-flight requests racing a `workload_stop` all resolve (success or
//!   graceful error); the router does not hang or panic when the Host-header
//!   mapping disappears mid-request.
//! - HTTP/1.0 request without a Host header returns 400 (RouteError::MissingHost).
//! - Invalid hostnames in host-aliases are silently filtered; only valid ones route.
//! - A host two workloads share keeps routing after one of them stops.
//! - Stopping a workload removes all of its routes — primary host and every
//!   alias — so requests to any former alias return 404 after unbind.

use anyhow::{Context, Result};
use futures::future::join_all;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

use wash_runtime::{
    host::HostApi,
    types::{LocalResources, WorkloadStartRequest, WorkloadStopRequest},
};

use crate::common;
use common::{
    component_workload_request, get_status, get_status_and_body, http_incoming_handler_interface,
    start_host_with_dynamic_router, start_running,
};

const HTTP_HANDLER_WASM: &[u8] = include_bytes!("wasm/http_handler_p2.wasm");

fn http_handler_request(host_header: &str, aliases: Option<&str>) -> WorkloadStartRequest {
    component_workload_request(
        "http-handler-p2.wasm",
        "http-handler-workload",
        HTTP_HANDLER_WASM,
        LocalResources::default(),
        vec![http_incoming_handler_interface(host_header, aliases)],
    )
}

/// Fan out concurrent requests across three hostnames (primary + 2 aliases)
/// registered to one workload. Every one must be routed and served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_dynamic_router_multiple_distinct_hosts_concurrent() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;
    start_running(
        &host,
        http_handler_request("api.local", Some("web.local,admin.local")),
    )
    .await?;

    let client = reqwest::Client::new();
    let hostnames = ["api.local", "web.local", "admin.local"];
    let requests = hostnames.iter().cycle().take(20).map(|hostname| {
        let client = client.clone();
        async move { (*hostname, get_status(&client, addr, hostname).await) }
    });
    let failures: Vec<_> = join_all(requests)
        .await
        .into_iter()
        .filter(|(_, status)| !matches!(status, Ok(reqwest::StatusCode::OK)))
        .collect();
    assert!(
        failures.is_empty(),
        "every hostname must serve under concurrent load, failures: {failures:?}"
    );

    Ok(())
}

/// workload_stop mid-flight must not deadlock readers. In-flight requests
/// resolve to either success or a graceful 5xx; no hang or panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_dynamic_router_routes_race_with_unbind() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;
    let req = http_handler_request("race.local", None);
    let workload_id = req.workload_id.clone();
    start_running(&host, req).await?;

    let client = reqwest::Client::new();
    let mut handles = Vec::with_capacity(20);
    for _ in 0..20 {
        let client = client.clone();
        handles.push(tokio::spawn(async move {
            timeout(
                Duration::from_secs(15),
                client
                    .get(format!("http://{addr}/"))
                    .header("HOST", "race.local")
                    .send(),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .map(|r| r.status())
        }));
    }

    // Give some requests a chance to get in-flight, then stop the workload.
    tokio::time::sleep(Duration::from_millis(20)).await;
    host.workload_stop(WorkloadStopRequest { workload_id })
        .await?;

    // Every task must resolve (success or graceful status), none may hang.
    let resolved = join_all(handles)
        .await
        .into_iter()
        .filter(|r| r.as_ref().ok().and_then(|s| s.as_ref()).is_some())
        .count();
    assert_eq!(
        resolved, 20,
        "all in-flight requests must resolve, got {resolved}/20"
    );

    Ok(())
}

/// An HTTP/1.0 request without a Host header must return 400
/// (RouteError::MissingHost). but since reqwest always injects a Host header, this
/// test uses a raw TCP connection to send a minimal HTTP/1.0 request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_missing_host_returns_400() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;
    start_running(&host, http_handler_request("present.local", None)).await?;

    let raw_request = "GET / HTTP/1.0\r\n\r\n";
    let mut stream = timeout(Duration::from_secs(5), tokio::net::TcpStream::connect(addr))
        .await
        .context("connect timed out")?
        .context("connect failed")?;

    stream.write_all(raw_request.as_bytes()).await?;

    let mut response = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .context("read timed out")?
        .context("read failed")?;

    assert!(
        response.starts_with("HTTP/1.1 400") || response.starts_with("HTTP/1.0 400"),
        "expected HTTP 400 for missing Host header, got: {response:?}"
    );

    Ok(())
}

/// Invalid hostnames in `host-aliases` must be silently filtered by
/// `DynamicRouter::on_workload_resolved`. The valid alias must still route; the
/// invalid one must not appear in the routing table and must therefore return
/// 404.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_invalid_alias_is_silently_filtered() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;

    // `is_valid_hostname` rejects the underscore, while HTTP accepts it in an
    // authority — so this reaches routing and proves the alias was filtered,
    // rather than being refused as a malformed request (see
    // `test_unparseable_host_is_a_bad_request`).
    let req = http_handler_request("valid.local", Some("under_score.local"));
    start_running(&host, req).await?;

    let client = reqwest::Client::new();

    // valid.local is the primary host and must route successfully.
    assert!(
        get_status(&client, addr, "valid.local").await?.is_success(),
        "primary host should route successfully"
    );

    // The alias must not have been registered, so it must 404.
    let invalid_status = get_status(&client, addr, "under_score.local").await?;
    assert_eq!(
        invalid_status,
        reqwest::StatusCode::NOT_FOUND,
        "invalid alias must be filtered and return 404, got {invalid_status}"
    );

    Ok(())
}

/// A `Host` that is not a valid authority is answered with 400. The ingress
/// derives every guest's scheme and authority from it, and the hostname router
/// splits it on the last colon, so a value neither can read is refused rather
/// than guessed at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unparseable_host_is_a_bad_request() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;
    start_running(&host, http_handler_request("valid.local", None)).await?;

    let client = reqwest::Client::new();
    for host_header in ["not a hostname", "valid.local:8080:9090"] {
        let status = get_status(&client, addr, host_header).await?;
        assert_eq!(
            status,
            reqwest::StatusCode::BAD_REQUEST,
            "Host {host_header:?} is not a valid authority, got {status}"
        );
    }

    Ok(())
}

/// The router must keep a host routable as long as at least one workload is
/// bound to it: after one of two is stopped, requests must still succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_host_survives_one_workload_stopping() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;

    let req_a = http_handler_request("shared.local", None);
    let req_b = http_handler_request("shared.local", None);
    let workload_id_a = req_a.workload_id.clone();

    start_running(&host, req_a).await?;
    start_running(&host, req_b).await?;

    let client = reqwest::Client::new();

    // Both workloads are bound; shared.local must route.
    assert!(
        get_status(&client, addr, "shared.local")
            .await?
            .is_success(),
        "shared.local should route when two workloads are bound"
    );

    // Stop one workload — the other must keep the host alive.
    host.workload_stop(WorkloadStopRequest {
        workload_id: workload_id_a,
    })
    .await?;

    assert!(
        get_status(&client, addr, "shared.local")
            .await?
            .is_success(),
        "shared.local should still route after one of two workloads is stopped"
    );

    Ok(())
}

/// Requests targeting a host that no workload is bound to must return 404
/// (`RouteError::NoWorkloadForHost`)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dynamic_router_unknown_host_returns_404() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;
    start_running(&host, http_handler_request("known.local", None)).await?;

    let client = reqwest::Client::new();

    // A bound host succeeds (sanity check)
    let (status, body) = get_status_and_body(&client, addr, "known.local").await?;
    assert!(
        status.is_success(),
        "bound host should succeed; got {status} with body {body:?}"
    );

    // An unbound host will return 404
    let status = get_status(&client, addr, "nope.local").await?;
    assert_eq!(
        status,
        reqwest::StatusCode::NOT_FOUND,
        "unknown host must map to RouteError::NoWorkloadForHost -> 404, got {status}"
    );

    Ok(())
}

/// Stopping a workload must remove *all* of its routes — the primary host and
/// every alias — not just the primary hostname. After unbind, a request to any
/// former alias must map to `RouteError::NoWorkloadForHost` (404).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dynamic_router_aliases_removed_on_unbind() -> Result<()> {
    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;

    let primary = "primary.local";
    let aliases = ["alias-one.local", "alias-two.local"];

    let req = http_handler_request(primary, Some(&aliases.join(",")));
    let workload_id = req.workload_id.clone();
    start_running(&host, req).await?;

    let client = reqwest::Client::new();

    // Sanity check: the primary host and both aliases route while bound. On
    // failure, surface what actually came back — the guest's 500 carries its
    // error in the body, and a bare status has already cost one CI archaeology
    // session too many.
    for hostname in std::iter::once(primary).chain(aliases) {
        let (status, body) = get_status_and_body(&client, addr, hostname).await?;
        assert!(
            status.is_success(),
            "{hostname} should route while the workload is bound; got {status} with body {body:?}"
        );
    }

    host.workload_stop(WorkloadStopRequest { workload_id })
        .await?;

    // After unbind, every former route — primary and aliases — must 404.
    for hostname in std::iter::once(primary).chain(aliases) {
        let status = get_status(&client, addr, hostname).await?;
        assert_eq!(
            status,
            reqwest::StatusCode::NOT_FOUND,
            "{hostname} must be removed on unbind and return 404, got {status}"
        );
    }

    Ok(())
}
