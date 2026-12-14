//! Guest work that outlives its HTTP response on a cold (unpooled) store.
//!
//! `background-caller-p3` answers `GET /bg?id=X` with 202 at once and, in a
//! task spawned with `wit_bindgen::spawn_local`, waits a second, calls the
//! linked `ephemeral-callee-p3` (`run(21) == 43`) and records the answer in
//! keyvalue. `GET /check?id=X` reads the record back.
//!
//! Neither component keeps instances warm, so the request is served from a
//! store built for it alone, and the linked call from another. A component-model
//! task may keep running after it returns its result, and the record proves the
//! host let it: the caller's store had to keep its event loop going after the
//! response was delivered, through the timer, the linked call and its answer.

#![cfg(feature = "wasm_component_model_implements")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::time::timeout;

use wash_runtime::{
    engine::Engine,
    host::{
        HostApi, HostBuilder,
        http::{DevRouter, Ingress},
    },
    plugin::wasi_keyvalue::{InMemoryProvider, MultiplexedAsyncKeyValue},
    types::{Component, LocalResources, Workload, WorkloadStartRequest, WorkloadState},
    wit::WitInterface,
};

mod common;
use common::http_incoming_handler_interface;

const BACKGROUND_CALLER_P3_WASM: &[u8] = include_bytes!("wasm/background_caller_p3.wasm");
const EPHEMERAL_CALLEE_P3_WASM: &[u8] = include_bytes!("wasm/ephemeral_callee_p3.wasm");

const HOST_HEADER: &str = "p3-background";

fn keyvalue_iface() -> WitInterface {
    WitInterface {
        namespace: "wasmcloud".to_string(),
        package: "keyvalue".to_string(),
        interfaces: ["store".to_string()].into_iter().collect(),
        version: Some(semver::Version::parse("0.2.0").unwrap()),
        config: Default::default(),
        name: None,
    }
}

fn cold(name: &str, bytes: &'static [u8]) -> Component {
    Component {
        name: name.to_string(),
        digest: None,
        bytes: bytes::Bytes::from_static(bytes),
        local_resources: LocalResources::default(),
        // No warm instances: every call gets a store of its own.
        pool_size: 0,
        ..Default::default()
    }
}

async fn get(client: &reqwest::Client, addr: &str, path: &str) -> Result<(u16, String)> {
    let response = timeout(
        Duration::from_secs(15),
        client
            .get(format!("http://{addr}{path}"))
            .header("HOST", HOST_HEADER)
            .send(),
    )
    .await
    .with_context(|| format!("{path} timed out"))??;
    let status = response.status().as_u16();
    Ok((status, response.text().await?))
}

#[tokio::test]
async fn p3_cold_store_finishes_work_left_running_after_the_response() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let engine = Engine::builder().build()?;
    let ingress = Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?;
    let addr = ingress.addr().to_string();
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(
            MultiplexedAsyncKeyValue::new().with_provider(Arc::new(InMemoryProvider)),
        ))?
        .build()?;
    let host = host.start().await.context("failed to start host")?;

    let resp = host
        .workload_start(WorkloadStartRequest {
            workload_id: uuid::Uuid::new_v4().to_string(),
            workload: Workload {
                owner: None,
                plugin_secrets: Vec::new(),
                namespace: "test".to_string(),
                name: "p3-background".to_string(),
                annotations: HashMap::new(),
                service: None,
                components: vec![
                    cold("background-caller", BACKGROUND_CALLER_P3_WASM),
                    cold("ephemeral-callee", EPHEMERAL_CALLEE_P3_WASM),
                ],
                host_interfaces: vec![
                    http_incoming_handler_interface(HOST_HEADER, None),
                    keyvalue_iface(),
                ],
                volumes: vec![],
            },
        })
        .await
        .context("workload_start call failed")?;
    assert_eq!(
        resp.workload_status.workload_state,
        WorkloadState::Running,
        "{}",
        resp.workload_status.message
    );

    let client = reqwest::Client::new();

    let started = Instant::now();
    let (status, body) = get(&client, &addr, "/bg?id=1").await?;
    assert_eq!(status, 202, "body: {body}");
    // The response did not wait for the spawned work, which sleeps a second
    // before doing anything...
    let (status, body) = get(&client, &addr, "/check?id=1").await?;
    assert_eq!(
        status, 404,
        "the background work recorded before its one-second wait was up: {body}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the 202 waited for the background work: {:?}",
        started.elapsed()
    );

    // ...and that work still ran to the end once the response was out: the
    // timer fired, the linked call was made and answered, and the answer was
    // recorded.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, body) = get(&client, &addr, "/check?id=1").await?;
        if status == 200 {
            assert_eq!(body, "43", "the linked callee's answer");
            break;
        }
        assert_eq!(status, 404, "unexpected /check answer: {body}");
        assert!(
            Instant::now() < deadline,
            "work the guest left running after its 202 never finished"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Ok(())
}
