//! A workload's service listens on a real port.
//!
//! The `svc-tcp-echo` service binds `127.0.0.1:9099` inside the workload's
//! virtual network, as any service does. With the port declared in
//! `service.ports` and `publish` set, the host binds a real port and splices
//! accepted connections into that listener. The guest code does not change.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use wash_runtime::engine::Engine;
use wash_runtime::host::declared_port::{DeclaredPort, Protocol};
use wash_runtime::host::ports::{PortOwner, PortTable, PublishConfig};
use wash_runtime::host::{HostApi, HostBuilder};
use wash_runtime::sockets::policy::SocketPolicy;
use wash_runtime::types::{
    LocalResources, Service, Workload, WorkloadStartRequest, WorkloadState, WorkloadStopRequest,
};

const SVC_TCP_ECHO_WASM: &[u8] = include_bytes!("wasm/svc_tcp_echo.wasm");

/// The port `svc-tcp-echo` binds inside the workload's virtual network.
const ECHO_VIRTUAL_PORT: u16 = 9099;

/// Find a free TCP port by binding and releasing it, so a test can name a
/// concrete `publish` number without colliding with a parallel test.
async fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn enabled_config() -> PublishConfig {
    PublishConfig {
        enabled: true,
        readiness_timeout: Duration::from_secs(10),
        ..Default::default()
    }
}

/// A host whose socket policy reserves from `table`, publishing under `config`.
async fn start_host(table: Arc<PortTable>, config: PublishConfig) -> Result<impl HostApi> {
    let engine = Engine::builder()
        .with_socket_policy(Arc::new(SocketPolicy {
            host_owned_ports: Some(table),
            ..Default::default()
        }))
        .build()?;
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_publish_config(Arc::new(config))
        .build()?;
    host.start().await.context("failed to start host")
}

fn service_workload(ports: Vec<DeclaredPort>) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "echo-service".to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(SVC_TCP_ECHO_WASM),
                local_resources: LocalResources::default(),
                max_restarts: 0,
                ports,
            }),
            components: vec![],
            host_interfaces: vec![],
            volumes: vec![],
        },
    }
}

fn published(host_port: u16) -> DeclaredPort {
    DeclaredPort {
        name: "echo".into(),
        port: ECHO_VIRTUAL_PORT,
        protocol: Protocol::Tcp,
        publish: Some(host_port),
        bind: None,
    }
}

fn local(port: u16) -> std::net::SocketAddr {
    std::net::SocketAddr::from(([127, 0, 0, 1], port))
}

/// A client outside the host reaches the service through its published port.
#[tokio::test(flavor = "multi_thread")]
async fn an_external_client_reaches_a_workload_service() -> Result<()> {
    let host_port = free_port().await?;
    let h = start_host(PortTable::new(), enabled_config()).await?;
    let response = h
        .workload_start(service_workload(vec![published(host_port)]))
        .await?;
    assert_eq!(
        response.workload_status.workload_state,
        WorkloadState::Running,
        "{}",
        response.workload_status.message
    );

    let mut client = tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect(local(host_port)),
    )
    .await
    .context("connecting to the published port timed out")??;
    // `svc-tcp-echo` answers one read with `echo:` and what it read.
    client.write_all(b"workload").await?;
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut buf))
        .await
        .context("waiting for the service's echo timed out")??;
    assert_eq!(&buf, b"echo:workload");
    Ok(())
}

/// Stopping the workload closes its listener and frees the port-table entry.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_workload_revokes_the_exposure() -> Result<()> {
    let host_port = free_port().await?;
    let table = PortTable::new();
    let h = start_host(Arc::clone(&table), enabled_config()).await?;

    let request = service_workload(vec![published(host_port)]);
    let workload_id = request.workload_id.clone();
    h.workload_start(request).await?;
    assert!(table.is_published(Protocol::Tcp, local(host_port)));

    h.workload_stop(WorkloadStopRequest { workload_id }).await?;
    assert!(
        !table.is_published(Protocol::Tcp, local(host_port)),
        "stopping a workload must release its port"
    );
    assert!(
        TcpStream::connect(local(host_port)).await.is_err(),
        "the real listener must be closed"
    );
    Ok(())
}

/// A service that has exited for good, here by trapping with no restarts
/// left, closes its published port. Left open, the port would accept each
/// client and reset it after the readiness window, which a TCP health check
/// reads as healthy.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_exits_for_good_closes_its_port() -> Result<()> {
    let host_port = free_port().await?;
    let table = PortTable::new();
    let h = start_host(Arc::clone(&table), enabled_config()).await?;
    h.workload_start(service_workload(vec![published(host_port)]))
        .await?;

    let mut client = TcpStream::connect(local(host_port)).await?;
    client.write_all(b"trap").await?;
    drop(client);

    // The reservation is released as the listener's task is told to stop,
    // so wait for the socket to close as well.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while table.is_published(Protocol::Tcp, local(host_port))
        || TcpStream::connect(local(host_port)).await.is_ok()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a dead service must release its published port, and close its real listener"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// A port declared without `publish` binds only inside the workload, and
/// starts on a host that forbids publishing.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_but_unpublished_port_exposes_nothing() -> Result<()> {
    let table = PortTable::new();
    let h = start_host(Arc::clone(&table), PublishConfig::default()).await?;
    let response = h
        .workload_start(service_workload(vec![DeclaredPort {
            publish: None,
            ..published(0)
        }]))
        .await?;
    assert_eq!(
        response.workload_status.workload_state,
        WorkloadState::Running,
        "{}",
        response.workload_status.message
    );
    assert!(!table.is_published(Protocol::Tcp, local(ECHO_VIRTUAL_PORT)));
    Ok(())
}

/// A workload asking to publish on a host that forbids it fails its start
/// instead of running unexposed.
#[tokio::test(flavor = "multi_thread")]
async fn publishing_without_the_host_flag_fails_the_workload() -> Result<()> {
    let host_port = free_port().await?;
    let h = start_host(PortTable::new(), PublishConfig::default()).await?;
    let response = h
        .workload_start(service_workload(vec![published(host_port)]))
        .await?;
    assert_eq!(
        response.workload_status.workload_state,
        WorkloadState::Error
    );
    assert!(
        response.workload_status.message.contains("--publish-ports"),
        "got: {}",
        response.workload_status.message
    );
    Ok(())
}

/// The port table is shared, so a workload cannot take a port another owner
/// holds, and the error names that owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_workload_cannot_take_a_port_another_owner_holds() -> Result<()> {
    let host_port = free_port().await?;
    let table = PortTable::new();
    let _held = table.reserve(
        Protocol::Tcp,
        local(host_port),
        PortOwner::Plugin("gateway".into()),
    )?;

    let h = start_host(Arc::clone(&table), enabled_config()).await?;
    let response = h
        .workload_start(service_workload(vec![published(host_port)]))
        .await?;
    assert_eq!(
        response.workload_status.workload_state,
        WorkloadState::Error
    );
    assert!(
        response
            .workload_status
            .message
            .contains("host plugin 'gateway'"),
        "the conflict should name the holder, got: {}",
        response.workload_status.message
    );
    Ok(())
}

/// `bind` hands the guest a real socket on an address it names, which is only
/// an operator's call, so a workload may not use it.
#[tokio::test(flavor = "multi_thread")]
async fn a_workload_may_not_bind_a_real_address() -> Result<()> {
    let h = start_host(PortTable::new(), enabled_config()).await?;
    let response = h
        .workload_start(service_workload(vec![DeclaredPort {
            publish: None,
            bind: Some("10.0.0.5".parse()?),
            ..published(0)
        }]))
        .await?;
    assert_eq!(
        response.workload_status.workload_state,
        WorkloadState::Error
    );
    assert!(
        response.workload_status.message.contains("`bind`"),
        "got: {}",
        response.workload_status.message
    );
    Ok(())
}
