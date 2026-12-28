//! Resource-using components are reclaimed while their calling service lives.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use anyhow::{Context, Result};
use wash_runtime::{
    engine::Engine,
    host::HostApi,
    types::{Component, Service, Workload, WorkloadStartRequest},
};

use crate::common;

const CALLER: &[u8] = include_bytes!("wasm/borrow_caller_p3.wasm");
const MIDDLEWARE: &[u8] = include_bytes!("wasm/borrow_middleware_p3.wasm");
const CONSUMER: &[u8] = include_bytes!("wasm/borrow_consumer_p3.wasm");
const PRODUCER: &[u8] = include_bytes!("wasm/borrow_producer_p3.wasm");

#[tokio::test]
async fn service_reclaims_resource_components_between_requests() -> Result<()> {
    let engine = Engine::builder().with_pooling_allocator(true).build()?;
    let (address, host) =
        common::start_host_with_p3_http_handler_engine("127.0.0.1:0", engine.clone()).await?;
    let components = [
        ("middleware", MIDDLEWARE),
        ("consumer", CONSUMER),
        ("producer", PRODUCER),
    ]
    .into_iter()
    .map(|(name, bytes)| Component {
        name: name.into(),
        bytes: bytes::Bytes::from_static(bytes),
        pool_size: 0,
        ..Default::default()
    })
    .collect();
    let workload_id = uuid::Uuid::new_v4().to_string();
    host.workload_start(WorkloadStartRequest {
        workload_id,
        workload: Workload {
            namespace: "test".into(),
            name: "idle-companions".into(),
            owner: None,
            service: Some(Service {
                bytes: bytes::Bytes::from_static(CALLER),
                max_restarts: 0,
                digest: None,
                local_resources: Default::default(),
                ports: Default::default(),
            }),
            components,
            host_interfaces: common::http_only_host_interfaces("idle-companions"),
            annotations: Default::default(),
            volumes: Vec::new(),
            plugin_secrets: Default::default(),
        },
    })
    .await?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    for request in 0..4 {
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            client
                .get(format!("http://{address}/"))
                .header("host", "idle-companions")
                .send(),
        )
        .await
        .context("service request timed out")??;
        anyhow::ensure!(
            response.status().is_success(),
            "request {request} failed: {}",
            response.status()
        );
        let body = response.text().await?;
        anyhow::ensure!(
            body.ends_with("|hello world|greets=5"),
            "resource forwarding failed: {body}"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let usage = engine.pool_usage().expect("pooling allocator enabled");
                if usage.component_instances.in_use == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "idle components stayed alive after request {request}: {:?}",
                engine.pool_usage()
            )
        })?;
    }
    Ok(())
}
