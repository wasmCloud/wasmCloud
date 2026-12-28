//! Integration test for cron-service component
//!
//! This test demonstrates:
//! 1. Starting a host with no plugins
//! 2. Creating and starting a workload with a service that runs periodically
//! 3. Capturing and verifying stderr output from the service and component

use anyhow::{Context, Result};
use gag::BufferRedirect;
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

use wash_runtime::{
    engine::Engine,
    host::{HostApi, HostBuilder},
    types::{Component, Service, Workload, WorkloadStartRequest},
};

#[path = "common/guests.rs"]
mod guests;
use guests::{cron_component, cron_service};

#[tokio::test]
async fn test_cron_service_integration() -> Result<()> {
    // Capture stderr to verify WASI component output
    let mut stderr_capture = BufferRedirect::stderr().expect("failed to redirect stderr");

    println!("Starting cron-service integration test");

    // Create engine
    let engine = Engine::builder().build()?;

    // Build host with no plugins
    let host = HostBuilder::new().with_engine(engine.clone()).build()?;

    println!("Created host with no plugins");

    // Start the host
    let host = host.start().await.context("Failed to start host")?;
    println!("Host started");

    // Create a workload request with a service and component
    let req = WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "cron-service-workload".to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(cron_service()),
                local_resources: Default::default(),
                max_restarts: 0,
                ports: Vec::new(),
            }),
            components: vec![Component {
                name: "cron-component".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(cron_component()),
                local_resources: Default::default(),
                max_invocations: 1,
                max_concurrency: 1,
                pool_size: 0,
                ..Default::default()
            }],
            host_interfaces: vec![],
            volumes: vec![],
        },
    };

    // Start the workload
    let _workload_response = host
        .workload_start(req)
        .await
        .context("Failed to start cron-service workload")?;

    println!("Workload started successfully");

    // The service calls the component every 50 ms, so this is quick unless
    // something is broken.
    let started = "cron-service started";
    let hello = "Hello from the cron-component!";
    let mut output = String::new();
    let ran = tokio::time::timeout(Duration::from_secs(10), async {
        while !output.contains(started) || output.matches(hello).count() < 3 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stderr_capture
                .read_to_string(&mut output)
                .expect("failed to read captured stderr");
        }
    })
    .await;
    // Give stderr back before asserting, so a failure is printed.
    drop(stderr_capture);
    assert!(
        ran.is_ok(),
        "expected {started:?}, and {hello:?} at least 3 times.\nCaptured stderr:\n{output}"
    );

    Ok(())
}
