//! The `wasi:webgpu` plugin serving a guest reached over HTTP: the guest puts
//! the numbers in the request path in a buffer on the device, dispatches a
//! shader over it, and answers with what it reads back. The `Noop` backend
//! executes no shader, so the numbers come back unchanged.

#![cfg(all(
    feature = "wasi-webgpu",
    not(target_os = "windows"),
    not(target_arch = "s390x")
))]

use anyhow::{Context, Result};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::timeout;

use wash_runtime::{
    engine::Engine,
    host::{
        HostBuilder,
        http::{DevRouter, Ingress},
    },
    plugin::wasi_webgpu::{WebGpu, WebGpuBackend},
    types::{Component, LocalResources, Workload, WorkloadStartRequest},
    wit::WitInterface,
};

use crate::common;
use common::start_running;

const HTTP_WEBGPU_WASM: &[u8] = include_bytes!("wasm/http_webgpu.wasm");

#[tokio::test]
async fn test_http_webgpu_integration() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let engine = Engine::builder().build()?;

    let ingress = Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?;
    let addr = ingress.addr();

    let host = HostBuilder::new()
        .with_engine(engine.clone())
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(WebGpu::new(WebGpuBackend::Noop)?))?
        .build()?;

    let host = host.start().await.context("Failed to start host")?;

    let req = WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "test-workload".to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "http-webgpu-component".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(HTTP_WEBGPU_WASM),
                local_resources: LocalResources {
                    memory_limit_mb: 256,
                    cpu_limit: 1,
                    config: HashMap::new(),
                    environment: HashMap::new(),
                    volume_mounts: vec![],
                    allowed_hosts: Default::default(),
                    allowed_ip_name_lookups: Default::default(),
                    allowed_host_loopback_ports: Default::default(),
                },
                pool_size: 1,
                max_invocations: 100,
                max_concurrency: 1,
                ..Default::default()
            }],
            host_interfaces: vec![
                WitInterface {
                    namespace: "wasi".to_string(),
                    package: "http".to_string(),
                    interfaces: ["incoming-handler".to_string()].into_iter().collect(),
                    version: Some(semver::Version::parse("0.2.2").unwrap()),
                    config: {
                        let mut config = wash_runtime::wit::Config::new();
                        config.insert("host".to_string(), "foo".to_string());
                        config
                    },
                    ..Default::default()
                },
                WitInterface::from("wasi:webgpu/webgpu@0.3.0-rc.2"),
            ],
            volumes: vec![],
        },
    };

    start_running(&host, req).await?;

    let response = timeout(
        Duration::from_secs(5),
        reqwest::Client::new()
            .post(format!("http://{addr}/1,2,3,4"))
            .send(),
    )
    .await
    .context("HTTP request timed out")?
    .context("Failed to make HTTP request")?;

    let status = response.status();
    let body = response
        .text()
        .await
        .context("Failed to read response body")?;
    assert!(status.is_success(), "Expected success, got {status}");
    // The guest's shader doubles the numbers; `Noop` never runs it.
    assert_eq!(body, "results: [1, 2, 3, 4]");
    Ok(())
}
