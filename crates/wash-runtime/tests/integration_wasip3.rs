//! Integration tests for WASIP3 support.
//!
//! Tests that P3 bindings are registered, P2 components still work
//! alongside P3, and the detection logic correctly identifies P3
//! components.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::{collections::HashMap, time::Duration};
use tokio::time::timeout;

use wash_runtime::{
    engine::Engine,
    host::{HostApi, HostRef},
    types::{Component, LocalResources, Workload, WorkloadStartRequest},
};

use crate::common;
use common::{http_counter_host_interfaces, start_host_with_p3_http_handler};

const HTTP_COUNTER_WASM: &[u8] = include_bytes!("wasm/http_counter.wasm");

// P3 component detection tests

#[test]
fn test_targets_wasip3_detects_p3_import() {
    // Component that imports a wasi@0.3 interface
    let wat = r#"
        (component
            (import "wasi:cli/environment@0.3.0" (instance))
        )
    "#;
    let wasm = wat::parse_str(wat).expect("failed to parse WAT");

    let engine = Engine::builder().build().expect("failed to build engine");
    let component =
        wasmtime::component::Component::new(engine.inner(), &wasm).expect("failed to compile");
    assert!(
        wash_runtime::engine::targets_wasip3(&component),
        "should detect @0.3 import"
    );
}

#[test]
fn test_targets_wasip3_detects_p3_handler() {
    // Component that imports the wasi:http/handler@0.3 interface
    let wat = r#"
        (component
            (import "wasi:http/handler@0.3.0" (instance))
        )
    "#;
    let wasm = wat::parse_str(wat).expect("failed to parse WAT");

    let engine = Engine::builder().build().expect("failed to build engine");
    let component =
        wasmtime::component::Component::new(engine.inner(), &wasm).expect("failed to compile");
    assert!(
        wash_runtime::engine::targets_wasip3(&component),
        "should detect @0.3 import (handler)"
    );
}

#[test]
fn test_targets_wasip3_ignores_p2() {
    // Component that only imports wasi@0.2
    let wat = r#"
        (component
            (import "wasi:http/incoming-handler@0.2.0" (instance))
        )
    "#;
    let wasm = wat::parse_str(wat).expect("failed to parse WAT");

    let engine = Engine::builder().build().expect("failed to build engine");
    let component =
        wasmtime::component::Component::new(engine.inner(), &wasm).expect("failed to compile");
    assert!(
        !wash_runtime::engine::targets_wasip3(&component),
        "should not detect P2 component as P3"
    );
}

#[test]
fn test_targets_wasip3_ignores_empty() {
    let wat = r#"(component)"#;
    let wasm = wat::parse_str(wat).expect("failed to parse WAT");

    let engine = Engine::builder().build().expect("failed to build engine");
    let component =
        wasmtime::component::Component::new(engine.inner(), &wasm).expect("failed to compile");
    assert!(
        !wash_runtime::engine::targets_wasip3(&component),
        "empty component should not be detected as P3"
    );
}

#[test]
fn test_targets_wasip3_ignores_non_wasi() {
    // Component with @0.3 in a non-wasi namespace
    let wat = r#"
        (component
            (import "custom:thing/iface@0.3.0" (instance))
        )
    "#;
    let wasm = wat::parse_str(wat).expect("failed to parse WAT");

    let engine = Engine::builder().build().expect("failed to build engine");
    let component =
        wasmtime::component::Component::new(engine.inner(), &wasm).expect("failed to compile");
    assert!(
        !wash_runtime::engine::targets_wasip3(&component),
        "non-wasi @0.3 should not be detected"
    );
}

// P2 regression: P2 components work with P3 enabled

#[tokio::test]
async fn test_p2_http_component_works_with_p3_enabled() -> Result<()> {
    let (addr, host) = start_host_with_p3_http_handler("127.0.0.1:0").await?;

    let req = WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "p2-with-p3-enabled".to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "http-counter.wasm".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(HTTP_COUNTER_WASM),
                local_resources: LocalResources {
                    memory_limit_mb: 256,
                    cpu_limit: 1,
                    config: HashMap::from([
                        ("test_key".to_string(), "test_value".to_string()),
                        ("counter_enabled".to_string(), "true".to_string()),
                    ]),
                    environment: HashMap::new(),
                    volume_mounts: vec![],
                    // http-counter calls example.com — empty-list default would deny.
                    allowed_hosts: vec!["example.com".parse().unwrap()].into(),
                    allowed_ip_name_lookups: Default::default(),
                    allowed_host_loopback_ports: Default::default(),
                },
                pool_size: 1,
                max_invocations: 100,
                max_concurrency: 1,
                ..Default::default()
            }],
            host_interfaces: http_counter_host_interfaces("p2-test"),
            volumes: vec![],
        },
    };

    host.workload_start(req)
        .await
        .context("Failed to start P2 workload with P3 enabled")?;

    let client = reqwest::Client::new();
    let response = timeout(
        Duration::from_secs(10),
        client
            .get(format!("http://{addr}/"))
            .header("HOST", "p2-test")
            .send(),
    )
    .await
    .context("Request timed out")?
    .context("Failed to send request")?;

    assert!(
        response.status().is_success(),
        "P2 component should work with P3 enabled, got status {}",
        response.status()
    );

    let body = response.text().await?;
    assert_eq!(body.trim(), "1", "P2 counter should work normally");

    Ok(())
}

#[tokio::test]
async fn test_p2_concurrent_requests_with_p3_enabled() -> Result<()> {
    let (addr, host) = start_host_with_p3_http_handler("127.0.0.1:0").await?;

    let req = WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "p2-concurrent-p3".to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "http-counter.wasm".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(HTTP_COUNTER_WASM),
                local_resources: LocalResources {
                    // http-counter calls example.com.
                    allowed_hosts: vec!["example.com".parse().unwrap()].into(),
                    ..Default::default()
                },
                pool_size: 1,
                max_invocations: 100,
                max_concurrency: 1,
                ..Default::default()
            }],
            host_interfaces: http_counter_host_interfaces("concurrent-test"),
            volumes: vec![],
        },
    };

    host.workload_start(req).await?;

    let client = reqwest::Client::new();
    let mut handles = Vec::new();
    for _ in 0..5 {
        let client = client.clone();
        handles.push(tokio::spawn(async move {
            timeout(
                Duration::from_secs(10),
                client
                    .get(format!("http://{addr}/"))
                    .header("HOST", "concurrent-test")
                    .send(),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        }));
    }

    let mut successful = 0;
    for handle in handles {
        if handle.await.unwrap_or(false) {
            successful += 1;
        }
    }
    assert!(
        successful >= 3,
        "at least 3/5 concurrent requests should succeed with P3 enabled, got {successful}"
    );

    Ok(())
}

// Component initialization with P3 linker

#[tokio::test]
async fn test_p3_linker_accepts_p2_component() -> Result<()> {
    // Engine with P3 enabled should still link P2 components. Each import names
    // a resource or function, so linking fails if the host does not provide it.
    let engine = Engine::builder().build().expect("failed to build engine");
    let wasm = wat::parse_str(
        r#"(component
            (import "wasi:io/poll@0.2.0" (instance
                (export "pollable" (type (sub resource)))))
            (import "wasi:clocks/monotonic-clock@0.2.0" (instance
                (export "now" (func (result u64)))))
            (import "wasi:http/types@0.2.0" (instance
                (export "fields" (type (sub resource))))))"#,
    )?;

    let workload = Workload {
        owner: None,
        plugin_secrets: Vec::new(),
        namespace: "test".to_string(),
        name: "p2-on-p3-linker".to_string(),
        annotations: HashMap::new(),
        service: None,
        components: vec![Component {
            name: "p2-http".to_string(),
            digest: None,
            bytes: wasm.into(),
            local_resources: LocalResources::default(),
            pool_size: 1,
            max_invocations: 100,
            max_concurrency: 1,
            ..Default::default()
        }],
        host_interfaces: vec![],
        volumes: vec![],
    };

    let resolved = engine
        .initialize_workload("test-id", workload)
        .await?
        .resolve(
            None,
            &Default::default(),
            &HostRef::detached(),
            &Default::default(),
        )
        .await
        .context("P3-enabled engine should accept a P2 component")?;
    let components = resolved.components().read_owned().await;
    assert_eq!(components.len(), 1);
    for component in components.values() {
        component
            .pre_instantiate()
            .map_err(anyhow::Error::from)
            .context("the P3-enabled linker should provide P2 interfaces")?;
    }

    Ok(())
}
