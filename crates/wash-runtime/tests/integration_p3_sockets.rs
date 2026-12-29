//! Integration tests for P3 socket implementations.
//!
//! Tests the P3 TCP and UDP socket code paths using a component that
//! exercises TCP loopback listen/connect/send/receive and UDP loopback
//! send/receive.
//!
//! Code paths tested:
//! - `sockets/host_tcp_p3.rs`: ListenStreamProducer, ReceiveStreamProducer, SendStreamConsumer
//! - `sockets/host_udp_p3.rs`: HostUdpSocketWithStore send/receive
//! - `sockets/mod.rs`: add_p3_to_linker, error code mapping

#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, time::timeout};

use wash_runtime::{
    engine::{Engine, workload::WorkloadItem},
    host::{HostApi, HostBuilder},
    plugin::{HostPlugin, WitInterfaces},
    types::{Service, Workload, WorkloadStartRequest, WorkloadStopRequest},
    wit::WitWorld,
};

use crate::common;
use common::start_running;

const SOCKET_TEST_P3_WASM: &[u8] = include_bytes!("wasm/socket_test_p3.wasm");

struct Completion(Arc<Mutex<Option<oneshot::Sender<()>>>>);

#[async_trait::async_trait]
impl HostPlugin for Completion {
    fn id(&self) -> &'static str {
        "socket-completion"
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: ["wasmcloud:test-p3/completion@0.1.0".into()].into(),
            ..Default::default()
        }
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        _: WitInterfaces<'_>,
    ) -> Result<()> {
        let done = self.0.clone();
        item.linker()?
            .instance("wasmcloud:test-p3/completion@0.1.0")?
            .func_wrap("done", move |_, (): ()| {
                if let Some(tx) = done.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Ok(())
            })?;
        Ok(())
    }
}

/// The guest reports completion only after its TCP and UDP assertions pass.
#[tokio::test]
async fn test_p3_tcp_and_udp_loopback() -> Result<()> {
    let engine = Engine::builder().build()?;
    let (done_tx, done_rx) = oneshot::channel();
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_plugin(Arc::new(Completion(Arc::new(Mutex::new(Some(done_tx))))))?
        .build()?;
    let host = host.start().await?;

    let req = WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "p3-socket-tcp".to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(SOCKET_TEST_P3_WASM),
                local_resources: Default::default(),
                max_restarts: 0,
                ports: Vec::new(),
            }),
            components: vec![],
            host_interfaces: vec!["wasmcloud:test-p3/completion@0.1.0".into()],
            volumes: vec![],
        },
    };

    let workload_id = req.workload_id.clone();
    start_running(&host, req).await?;

    // The plugin holds the sender for the host's lifetime, so a guest that traps
    // before `done` surfaces as this timeout; the trap itself is in the log.
    timeout(Duration::from_secs(30), done_rx)
        .await
        .context("P3 socket guest did not report passing TCP/UDP assertions")?
        .expect("the completion plugin outlives the guest");
    host.workload_stop(WorkloadStopRequest { workload_id })
        .await?;

    Ok(())
}
