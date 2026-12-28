//! A workload's service invoking `wasi:cli/run` on one of its components.
//!
//! The service (`cli-run-caller`) imports `wasi:cli/run` and runs the
//! component exporting it (`command-p3`) once per inbound HTTP request.
//! Nothing special links the two: the WASI base never serves `run`, so the
//! import resolves to the sibling component's export like any other.
//!
//! What needs pinning is how a run ends. `wasi:cli/exit` unwinds the callee
//! instead of returning, and an error out of a linked call faults the caller's
//! store, so without containment a callee exiting, even successfully, would
//! take down the service that ran it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result};
use tokio::time::timeout;

use wash_runtime::host::HostApi;
use wash_runtime::types::{Component, LocalResources, Service, Workload, WorkloadStartRequest};
use wash_runtime::wit::WitInterface;

use crate::common;
use common::{http_only_host_interfaces, start_host_with_p3_http_handler};

const CLI_RUN_CALLER_WASM: &[u8] = include_bytes!("wasm/cli_run_caller.wasm");
/// Exports `wasi:cli/run` and ends each run the way `EXIT_MODE` says.
const COMMAND_P3_WASM: &[u8] = include_bytes!("wasm/command_p3.wasm");

/// A workload whose service imports `wasi:cli/run` and whose single component
/// exports it, ending each run the way `mode` says. `pool_size` 0 runs each
/// call in a store of its own; above 0 runs it on a warm instance.
fn cli_run_request(host: &str, mode: &str, pool_size: i32) -> WorkloadStartRequest {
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
                bytes: bytes::Bytes::from_static(CLI_RUN_CALLER_WASM),
                local_resources: LocalResources::default(),
                max_restarts: 0,
                ports: Vec::new(),
            }),
            components: vec![Component {
                name: "command-p3".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(COMMAND_P3_WASM),
                local_resources: LocalResources {
                    environment: HashMap::from([("EXIT_MODE".to_string(), mode.to_string())]),
                    ..LocalResources::default()
                },
                pool_size,
                max_invocations: 100,
                max_concurrency: 1,
                ..Default::default()
            }],
            // Declaring `wasi:cli/run` asks for a plugin that runs the
            // component; with none loaded the workload still deploys.
            host_interfaces: [
                http_only_host_interfaces(host),
                vec![WitInterface::from("wasi:cli/run@0.3.2")],
            ]
            .concat(),
            volumes: vec![],
        },
    }
}

/// Every way a run can end reaches the service as `run`'s own result, whether
/// the callee runs in a store of its own or on a warm instance, and the service
/// keeps answering afterwards.
#[tokio::test]
async fn test_run_endings_reach_the_caller() -> Result<()> {
    let (addr, host) = start_host_with_p3_http_handler("127.0.0.1:0").await?;
    // No connection pooling: a GET retried on a stale pooled connection would
    // dispatch a second run.
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()?;

    for pool_size in [0, 1] {
        for (mode, expected) in [
            ("ok", true),
            ("return-err", false),
            ("exit-ok", true),
            ("exit-err", false),
        ] {
            let name = format!("cli-run-{mode}-{pool_size}");
            host.workload_start(cli_run_request(&name, mode, pool_size))
                .await
                .with_context(|| format!("failed to start {name}"))?;

            // Twice: the second run proves the service survived the first.
            for attempt in 1..=2 {
                let resp = timeout(
                    Duration::from_secs(10),
                    client
                        .get(format!("http://{addr}/run"))
                        .header("HOST", &name)
                        .send(),
                )
                .await??;
                assert_eq!(
                    resp.status().as_u16(),
                    200,
                    "{name}: the service should answer run {attempt}"
                );
                let body = resp.text().await?;
                assert!(
                    body.contains(&format!("\"ok\":{expected}")),
                    "{name}: run {attempt} should read as ok={expected}, got {body}"
                );
            }
        }
    }
    Ok(())
}
