//! Integration tests for the cross-store host bridge: a long-lived p3 service
//! (HTTP ingress + cli/run) calling a stateless `wasmcloud:bridge/ops` backend
//! that runs in a separate store, instantiated fresh per call.
//!
//! Exercises three cross-store behaviors:
//!   - async inter-component linking via `func_new_concurrent` — `/add`
//!   - stateless backends: a fresh instance per call — `/bump`
//!   - stream relocation across the store boundary (both directions, varied
//!     element types, nested) — the remaining endpoints
//!
//! Each endpoint returns `{"result":N,"expected":M}`: what reached the service
//! through the bridge, and what the fixture meant to send.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result};
use tokio::time::timeout;

use wash_runtime::types::{Component, LocalResources, Service, Workload, WorkloadStartRequest};

use crate::common;
use common::{
    http_only_host_interfaces, json_u64_field, start_host_with_dev_router, start_running,
};

const BRIDGE_SERVICE_WASM: &[u8] = include_bytes!("wasm/bridge_service.wasm");
const BRIDGE_BACKEND_WASM: &[u8] = include_bytes!("wasm/bridge_backend.wasm");

fn bridge_workload(host: &str) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: host.to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(BRIDGE_SERVICE_WASM),
                local_resources: LocalResources::default(),
                max_restarts: 0,
                ports: Vec::new(),
            }),
            // The backend is a stateless component linked to the service by its
            // `wasmcloud:bridge/ops` export; the host instantiates it fresh per
            // call in its own store. `pool_size: 0` is what asks for that —
            // keeping instances warm would carry the backend's counter across
            // calls, which the `/bump` crossings assert against.
            components: vec![Component {
                name: "bridge-backend".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(BRIDGE_BACKEND_WASM),
                local_resources: LocalResources::default(),
                pool_size: 0,
                max_invocations: 0,
                max_concurrency: 1,
                ..Default::default()
            }],
            host_interfaces: http_only_host_interfaces(host),
            volumes: vec![],
        },
    }
}

/// GET `path` and return the parsed `(result, expected)` pair from the JSON body.
async fn call(
    client: &reqwest::Client,
    addr: &std::net::SocketAddr,
    host: &str,
    path: &str,
) -> Result<(u64, u64)> {
    let resp = timeout(
        Duration::from_secs(15),
        client
            .get(format!("http://{addr}{path}"))
            .header("HOST", host)
            .send(),
    )
    .await
    .context("request timed out")??;
    anyhow::ensure!(
        resp.status().is_success(),
        "{path} should succeed, got {}",
        resp.status()
    );
    let body = resp.text().await?;
    Ok((
        json_u64_field(&body, "result"),
        json_u64_field(&body, "expected"),
    ))
}

/// What crosses the bridge, and the result the service must see for it.
const CROSSINGS: &[(&str, u64)] = &[
    // A handle-free `async func` import, linked via `func_new_concurrent`.
    ("/add", 42),
    // A `future<u64>` the backend returns, relocated into the service's store.
    // The ephemeral store is kept alive until it resolves.
    ("/delayed", 12345),
    // Every call instantiates a fresh backend in its own store, so its
    // process-global counter never gets past 1.
    ("/bump", 1),
    ("/bump", 1),
    ("/bump", 1),
    ("/bump", 1),
    // Streams: service to component, component to service, a non-`u8` element
    // type, and one nested inside a variant payload.
    ("/consume", 49 * 1234),
    ("/produce", 70_000),
    ("/sum", 499_500),
    ("/relay", 50_000),
    // A writer dropped without writing closes cleanly in each direction, and
    // the payload-less variant case crosses a stream-relocatable signature.
    ("/consume-empty", 0),
    ("/produce-empty", 0),
    ("/relay-none", 0),
    // 4 MiB through a relocation channel with room for a handful of chunks:
    // the channel must back-pressure the writer and lose nothing.
    ("/consume-large", 4 * 1024 * 1024),
];

/// Every call shape and stream direction reaches the backend's store and comes
/// back unchanged.
#[tokio::test]
async fn test_values_cross_the_bridge_intact() -> Result<()> {
    let host = "bridge-crossings";
    let (addr, h) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(&h, bridge_workload(host)).await?;
    let client = reqwest::Client::new();

    for (path, want) in CROSSINGS {
        let (result, expected) = call(&client, &addr, host, path)
            .await
            .with_context(|| format!("{path} failed"))?;
        assert_eq!(expected, *want, "{path}: what the fixture sends");
        assert_eq!(result, *want, "{path}: what crossed the bridge");
    }
    Ok(())
}

/// The service stays responsive after a client cancels a request mid-flight
/// (drops the connection while a streaming backend call is in progress).
/// Exercises the service_http disconnect path — the response `oneshot` failing
/// and the frame-forward loop breaking — without wedging the shared service
/// instance or leaking it into later requests.
#[tokio::test]
async fn test_service_survives_client_cancellation() -> Result<()> {
    let host = "bridge-cancel";
    let (addr, h) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(&h, bridge_workload(host)).await?;
    let client = reqwest::Client::new();

    let (result, _) = call(&client, &addr, host, "/add").await?;
    assert_eq!(result, 42, "service should be serving before the cancel");

    // A streaming call that cannot end by itself.
    let cancelled = tokio::spawn({
        let client = client.clone();
        async move { call(&client, &addr, host, "/consume-stalled").await }
    });
    // Wait for its stream to have carried a chunk, so there is a call in
    // progress to cancel.
    timeout(Duration::from_secs(15), async {
        while call(&client, &addr, host, "/stalled").await?.0 == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("the call to cancel never started streaming")??;
    assert!(!cancelled.is_finished(), "nothing was left to cancel");
    // Dropping the request closes its connection.
    cancelled.abort();
    let _ = cancelled.await;

    // The service must still serve subsequent requests.
    let (result, _) = call(&client, &addr, host, "/add").await?;
    assert_eq!(
        result, 42,
        "service stays responsive after a client cancels a request mid-flight"
    );
    Ok(())
}

/// While a backend call busy-spins (monopolizing its own ephemeral store),
/// the long-lived service keeps serving other HTTP requests. If the backend
/// shared the service's store, the spin would freeze the service's HTTP ingress
/// and no concurrent request could complete until the spin finished — this test
/// would then observe zero requests served during the block.
///
/// Needs a multi-threaded runtime: a single worker thread would be consumed by
/// the spin regardless of the store split, masking the property under test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_bridge_isolation_under_blocking_backend() -> Result<()> {
    let host = "bridge-block";
    let (addr, h) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(&h, bridge_workload(host)).await?;
    let client = reqwest::Client::new();

    // Kick off a long blocking backend call in the background.
    let block = tokio::spawn({
        let client = client.clone();
        let host = host.to_string();
        async move { call(&client, &addr, &host, "/block").await }
    });

    // While that call spins in the backend's store, the service must remain
    // responsive. Count `/add` requests that complete before the block returns.
    let mut served_during_block = 0u32;
    while !block.is_finished() && served_during_block < 5 {
        match call(&client, &addr, host, "/add").await {
            Ok((42, _)) => served_during_block += 1,
            Ok((other, _)) => anyhow::bail!("unexpected /add result {other}"),
            Err(_) => break,
        }
    }

    let block_result = timeout(Duration::from_secs(30), block).await???;
    assert_eq!(block_result.0, 1, "/block should complete cleanly");
    // Require MORE than one: a frozen service could still let exactly one
    // queued request complete the instant the block resolves, which `>= 1`
    // would wrongly accept. Several completing mid-block proves the backend
    // spin never touched the service's store.
    assert!(
        served_during_block >= 2,
        "the service must serve requests while a backend call blocks its own \
         store (served {served_during_block}); a shared store would freeze ingress"
    );
    Ok(())
}

/// Early close: the service reads only the first chunk of a large
/// component-produced stream and drops its reader. The backend's writer side
/// must unwind cleanly — the request completes (no trap) having delivered a
/// partial, non-empty prefix.
#[tokio::test]
async fn test_bridge_reader_drops_early() -> Result<()> {
    let host = "bridge-drop";
    let (addr, h) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(&h, bridge_workload(host)).await?;
    let client = reqwest::Client::new();

    // A 200 with a parseable body already proves no trap on early reader drop.
    let (read, full) = call(&client, &addr, host, "/produce-drop-early").await?;
    assert!(
        read > 0,
        "should have read a non-empty prefix before dropping"
    );
    assert!(
        read < full,
        "should have stopped early (read {read} of {full}), not drained the whole stream"
    );
    Ok(())
}
