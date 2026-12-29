//! Integration tests for warm-instance pooling (`pool_size` /
//! `max_invocations` on a [`Component`]), across both paths that build a store
//! per call by default.
//!
//! Every case reads a counter kept in the guest's own state, so the
//! response says directly whether an instance was reused or freshly built:
//! `1` every time means a fresh instance per call, a climbing count means one
//! instance served them all.
//!
//!  * **Linked calls** — `ephemeral-caller-p3` calls the plain-value async
//!    `calls()` export of the linked `ephemeral_callee`.
//!  * **HTTP dispatch** — `svc-no-run` deployed as a plain component (not a
//!    service), reporting its own per-instance request count.
//!  * **Linked components share the store's lifetime**, so a component is kept
//!    warm only when everything instantiated alongside it has opted in too.
//!    Otherwise `pool_size: 0` on a callee would stop meaning "my state is
//!    ephemeral" the moment something else imported it.
//!  * **Idle reclaim** — `reclaim_window_seconds` gives a warm instance back
//!    once the pool goes a window without needing it, so a spike's
//!    high-water mark does not outlive the spike.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::{collections::HashMap, time::Duration};
use tokio::time::timeout;

use wash_runtime::{
    host::HostApi,
    types::{Component, LocalResources, Workload, WorkloadStartRequest},
};

use crate::common;
use common::{
    get_status_and_body, guests::ephemeral_callee, http_only_host_interfaces,
    start_host_with_dev_router, start_host_with_dynamic_router, start_running,
};

const EPHEMERAL_CALLER_P3_WASM: &[u8] = include_bytes!("wasm/ephemeral_caller_p3.wasm");
/// A p3 HTTP handler reporting a per-instance request count.
const SVC_NO_RUN_WASM: &[u8] = include_bytes!("wasm/svc_no_run.wasm");

/// How long the reclaim cases leave a pool alone. The window they configure
/// is one second — the smallest `reclaim_window_seconds` can name — and a
/// sweep needs two of them to give an instance back, so this is generous
/// enough that a runner slow enough to miss a tick or three still agrees.
const RECLAIM_IDLE: Duration = Duration::from_secs(5);

/// Start a host running the caller/callee pair, with the callee configured to
/// the given warm-instance limits. The caller is never pooled, so only the
/// callee's behavior is under test.
async fn start_pair(
    host_header: &'static str,
    callee_pool_size: i32,
    callee_max_invocations: i32,
) -> Result<(std::net::SocketAddr, impl HostApi)> {
    start_pair_with_caller_pool(host_header, 0, callee_pool_size, callee_max_invocations).await
}

/// As [`start_pair`], but with the caller's `pool_size` set too — the caller's
/// store is what the callee is instantiated into, so the two interact.
async fn start_pair_with_caller_pool(
    host_header: &'static str,
    caller_pool_size: i32,
    callee_pool_size: i32,
    callee_max_invocations: i32,
) -> Result<(std::net::SocketAddr, impl HostApi)> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;

    start_running(
        &host,
        WorkloadStartRequest {
            workload_id: uuid::Uuid::new_v4().to_string(),
            workload: Workload {
                owner: None,
                plugin_secrets: Vec::new(),
                namespace: "test".to_string(),
                name: host_header.to_string(),
                annotations: HashMap::new(),
                service: None,
                components: vec![
                    Component {
                        name: "ephemeral-caller".to_string(),
                        digest: None,
                        bytes: bytes::Bytes::from_static(EPHEMERAL_CALLER_P3_WASM),
                        local_resources: LocalResources::default(),
                        pool_size: caller_pool_size,
                        max_invocations: 0,
                        max_concurrency: 1,
                        ..Default::default()
                    },
                    Component {
                        name: "ephemeral-callee".to_string(),
                        digest: None,
                        bytes: bytes::Bytes::from_static(ephemeral_callee()),
                        local_resources: LocalResources::default(),
                        pool_size: callee_pool_size,
                        max_invocations: callee_max_invocations,
                        max_concurrency: 1,
                        ..Default::default()
                    },
                ],
                host_interfaces: http_only_host_interfaces(host_header),
                volumes: vec![],
            },
        },
    )
    .await?;

    Ok((addr, host))
}

/// Start a host running `svc-no-run` as a plain **component** (not a service),
/// so requests take the HTTP dispatch path: a store and an instance per
/// request unless `pool_size` says otherwise. Its body reports how many
/// requests its own instance has served.
async fn start_http_component(
    host_header: &'static str,
    pool_size: i32,
    max_invocations: i32,
    max_concurrency: i32,
) -> Result<(std::net::SocketAddr, impl HostApi)> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;
    let limits = Component {
        pool_size,
        max_invocations,
        max_concurrency,
        ..Default::default()
    };
    start_running(&host, http_component_workload(host_header, limits)).await?;
    Ok((addr, host))
}

/// The counter component under the given instance limits. `limits` carries
/// nothing but those: the name, bytes and resources are this helper's.
fn http_component_workload(host_header: &str, limits: Component) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: host_header.to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "http-counter".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(SVC_NO_RUN_WASM),
                local_resources: LocalResources::default(),
                ..limits
            }],
            host_interfaces: http_only_host_interfaces(host_header),
            volumes: vec![],
        },
    }
}

/// Issue `n` sequential `GET /` requests, returning the `http_calls` count the
/// instance reports for each.
async fn http_call_counts(
    addr: std::net::SocketAddr,
    host_header: &str,
    n: usize,
) -> Result<Vec<u64>> {
    // No connection reuse: a retried GET on a stale pooled connection would
    // land twice and break the exactly-once counts.
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()?;
    let mut counts = Vec::with_capacity(n);
    for i in 0..n {
        let response = timeout(
            Duration::from_secs(10),
            client
                .get(format!("http://{addr}/"))
                .header("HOST", host_header)
                .send(),
        )
        .await
        .with_context(|| format!("request {i} timed out"))?
        .with_context(|| format!("request {i} failed"))?;
        anyhow::ensure!(
            response.status().is_success(),
            "request {i} returned {}",
            response.status()
        );
        counts.push(common::json_u64_field(
            &response.text().await?,
            "http_calls",
        ));
    }
    Ok(counts)
}

/// Issue `n` sequential `GET /calls` requests, returning each body parsed as
/// the callee instance's call count.
async fn call_counts(addr: std::net::SocketAddr, host_header: &str, n: usize) -> Result<Vec<u32>> {
    let client = reqwest::Client::new();
    let mut counts = Vec::with_capacity(n);
    for i in 0..n {
        let response = timeout(
            Duration::from_secs(10),
            client
                .get(format!("http://{addr}/calls"))
                .header("HOST", host_header)
                .send(),
        )
        .await
        .with_context(|| format!("request {i} timed out"))?
        .with_context(|| format!("request {i} failed"))?;
        anyhow::ensure!(
            response.status().is_success(),
            "request {i} returned {}",
            response.status()
        );
        let body = response.text().await?;
        counts.push(
            body.trim()
                .parse::<u32>()
                .with_context(|| format!("request {i} returned non-numeric body {body:?}"))?,
        );
    }
    Ok(counts)
}

/// `calls()` takes nothing. `/` calls `run(21)`, so a parameter crosses to the
/// callee's store as well as the result coming back.
async fn assert_run_round_trips(addr: std::net::SocketAddr, host_header: &str) -> Result<()> {
    let (status, body) = get_status_and_body(&reqwest::Client::new(), addr, host_header).await?;
    assert!(status.is_success(), "got {status} with body {body:?}");
    assert_eq!(body, "43", "run(21) must round-trip as 2 * 21 + 1");
    Ok(())
}

/// Without pooling every linked call gets its own instance, so the callee's
/// in-memory counter is back at zero each time. This is the default and pins
/// the ephemeral contract: component state does not survive a call.
#[tokio::test]
async fn unpooled_component_gets_a_fresh_instance_per_call() -> Result<()> {
    let (addr, _host) = start_pair("warm-off", 0, 0).await?;

    let counts = call_counts(addr, "warm-off", 5).await?;

    assert_eq!(
        counts,
        vec![1, 1, 1, 1, 1],
        "each call to an unpooled component must run in a fresh instance"
    );

    assert_run_round_trips(addr, "warm-off").await
}

/// With `pool_size: 1` the instance is parked after each call and picked up by
/// the next, so guest state accumulates — the reason a component would opt in.
#[tokio::test]
async fn pooled_component_reuses_a_warm_instance() -> Result<()> {
    let (addr, _host) = start_pair("warm-on", 1, 0).await?;

    let counts = call_counts(addr, "warm-on", 5).await?;

    assert_eq!(
        counts,
        vec![1, 2, 3, 4, 5],
        "a pooled component must keep serving from the same warm instance"
    );

    assert_run_round_trips(addr, "warm-on").await
}

/// `max_invocations` bounds how long any one instance lives: it serves that
/// many calls and is then retired, so the next call starts from a cold store
/// and the counter restarts.
#[tokio::test]
async fn max_invocations_retires_a_warm_instance() -> Result<()> {
    let (addr, _host) = start_pair("warm-retire", 1, 3).await?;

    let counts = call_counts(addr, "warm-retire", 7).await?;

    assert_eq!(
        counts,
        vec![1, 2, 3, 1, 2, 3, 1],
        "an instance must be retired once it has served max_invocations calls"
    );
    Ok(())
}

/// A component reached over **HTTP** — no service, no linked call — is also
/// kept warm when it opts in. The runtime builds a store and instantiates per
/// request by default, which is what `pool_size` is meant to avoid.
#[tokio::test]
async fn pooled_component_serving_http_reuses_a_warm_instance() -> Result<()> {
    let (addr, _host) = start_http_component("warm-http", 1, 0, 1).await?;

    let counts = http_call_counts(addr, "warm-http", 5).await?;

    assert_eq!(
        counts,
        vec![1, 2, 3, 4, 5],
        "an HTTP component that opted in must be served from one warm instance"
    );
    Ok(())
}

/// The default for an HTTP component is unchanged: a store and an instance per
/// request, so nothing carries over.
#[tokio::test]
async fn unpooled_component_serving_http_is_fresh_per_request() -> Result<()> {
    let (addr, _host) = start_http_component("cold-http", 0, 0, 1).await?;

    let counts = http_call_counts(addr, "cold-http", 4).await?;

    assert_eq!(
        counts,
        vec![1, 1, 1, 1],
        "an HTTP component that did not opt in must get a fresh instance per request"
    );
    Ok(())
}

/// `max_invocations` applies to the HTTP path too.
#[tokio::test]
async fn max_invocations_retires_an_http_instance() -> Result<()> {
    let (addr, _host) = start_http_component("warm-http-retire", 1, 2, 1).await?;

    let counts = http_call_counts(addr, "warm-http-retire", 6).await?;

    assert_eq!(
        counts,
        vec![1, 2, 1, 2, 1, 2],
        "an HTTP instance must be retired once it has served max_invocations requests"
    );
    Ok(())
}

/// A store holds the component's linked components too, and they live exactly
/// as long as it does. So a component is kept warm only when everything
/// instantiated alongside it has also opted in — otherwise `pool_size: 0` on
/// the callee would stop meaning "my state is ephemeral" as soon as something
/// else imported it.
///
/// Here the caller opts in and the callee does not, so neither is kept warm:
/// the callee reports `1` every time.
#[tokio::test]
async fn a_linked_component_that_did_not_opt_in_keeps_the_caller_cold() -> Result<()> {
    let (addr, _host) = start_pair_with_caller_pool("warm-mixed", 4, 0, 0).await?;

    let counts = call_counts(addr, "warm-mixed", 4).await?;

    assert_eq!(
        counts,
        vec![1, 1, 1, 1],
        "a warm caller must not silently give warm state to a callee that did not opt in"
    );
    Ok(())
}

/// The same shape with both opted in does keep them warm, so the rule above is
/// about the callee's own setting and not an accident of the caller's.
#[tokio::test]
async fn both_opted_in_keeps_the_pair_warm() -> Result<()> {
    let (addr, _host) = start_pair_with_caller_pool("warm-both", 4, 1, 0).await?;

    let counts = call_counts(addr, "warm-both", 4).await?;

    assert_eq!(
        counts,
        vec![1, 2, 3, 4],
        "with both components opted in the callee instance must be reused"
    );
    Ok(())
}

/// A window of the pool needing nothing gives the warm instance back. Without
/// this a pool grows to `pool_size` under load and stays there for the life of
/// the workload: nothing but `max_invocations`, a trap or a stop ever ends a
/// warm instance, so a spike's high-water mark outlives the spike.
///
/// The counter is what says the instance went: it climbs while the same one
/// serves, and restarts at `1` on the cold instance built after the sweep.
///
/// The cases sit out one idle spell together.
#[tokio::test]
async fn an_idle_pool_reclaims_down_to_its_configured_floor() -> Result<()> {
    // (host, reclaim_window_seconds, reclaim_min_instances, counts afterwards)
    let cases = [
        // The sweep gives back the instance the idle pool held.
        ("warm-reclaim", 1, 0, [1, 2]),
        // The floor is what a sweep never retires below.
        ("warm-reclaim-floor", 1, 1, [3, 4]),
        // No window set means no sweep, however long the traffic stays away.
        ("warm-no-reclaim", 0, 0, [3, 4]),
    ];

    let (addr, host) = start_host_with_dynamic_router("127.0.0.1:0").await?;
    for (name, reclaim_window_seconds, reclaim_min_instances, _) in cases {
        let limits = Component {
            pool_size: 1,
            max_concurrency: 1,
            reclaim_window_seconds,
            reclaim_min_instances,
            ..Default::default()
        };
        start_running(&host, http_component_workload(name, limits)).await?;
        assert_eq!(
            http_call_counts(addr, name, 2).await?,
            [1, 2],
            "{name}: back-to-back requests must share the warm instance"
        );
    }

    // A sweep needs two windows to give an instance back: the one that
    // follows the traffic still measures the peak that traffic set, and only
    // the one after it sees a window of nothing. Windows are whole seconds,
    // so this waits out five of them for the two it needs.
    tokio::time::sleep(RECLAIM_IDLE).await;

    for (name, _, _, expected) in cases {
        assert_eq!(
            http_call_counts(addr, name, 2).await?,
            expected,
            "{name}: counts after the idle spell"
        );
    }
    Ok(())
}
