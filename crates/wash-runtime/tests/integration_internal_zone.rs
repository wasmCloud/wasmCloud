//! `wasi:http` to `service.wasmcloud.internal`, end to end.
//!
//! The name reaches the workload's own virtual network, never the machine.
//! These pin the gate and the routing:
//!   - the name must be listed in `allowedHosts`; `*` grants the internet, not
//!     the workload's own service
//!   - a granted request with no service listening is a transport failure, not
//!     a policy refusal, and does not fall through to the machine's loopback
//!   - a granted request reaches the workload's listening service

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::net::TcpListener;

use wash_runtime::engine::Engine;
use wash_runtime::host::{HostApi, HostBuilder};
use wash_runtime::sockets::policy::{EgressMode, SocketPolicy};
use wash_runtime::types::{LocalResources, Service};

use crate::common;
use common::{component_workload_request, http_only_host_interfaces, req};

const INTERNAL_FETCH_WASM: &[u8] = include_bytes!("wasm/http_internal_fetch.wasm");

/// Start a host whose engine carries `policy`, with a DevRouter ingress.
async fn start_host(policy: SocketPolicy) -> Result<(std::net::SocketAddr, impl HostApi)> {
    let engine = Engine::builder()
        .with_socket_policy(Arc::new(policy))
        .build()?;
    let ingress = wash_runtime::host::http::Ingress::new(
        wash_runtime::host::http::DevRouter::default(),
        "127.0.0.1:0".parse()?,
    )
    .await?;
    let addr = ingress.addr();
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(Arc::new(ingress))
        .build()?;
    Ok((addr, host.start().await?))
}

fn fetch_workload(allowed_hosts: &[&str]) -> wash_runtime::types::WorkloadStartRequest {
    component_workload_request(
        "internal-fetch",
        "fetch",
        INTERNAL_FETCH_WASM,
        LocalResources {
            allowed_hosts: allowed_hosts
                .iter()
                .map(|entry| entry.parse().unwrap())
                .collect::<Vec<_>>()
                .into(),
            ..Default::default()
        },
        http_only_host_interfaces("fetch"),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_granted_request_reaches_the_workloads_service() -> Result<()> {
    let (addr, h) = start_host(SocketPolicy::default()).await?;
    let mut request = fetch_workload(&["service.wasmcloud.internal:9099"]);
    request.workload.service = Some(Service {
        digest: None,
        bytes: bytes::Bytes::from_static(include_bytes!("wasm/svc_tcp_echo_p2.wasm")),
        local_resources: LocalResources::default(),
        max_restarts: 0,
        ports: Vec::new(),
    });
    h.workload_start(request).await?;

    let client = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, body) =
                req(&client, &addr, "fetch", "/service.wasmcloud.internal:9099").await?;
            // The service starts asynchronously. Retry only until it binds.
            if status.as_u16() == 502
                && (body.contains("ConnectionRefused") || body.contains("refused"))
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            assert_eq!(status.as_u16(), 200, "{body}");
            assert!(body.contains("upstream 204"), "{body}");
            return Ok(());
        }
    })
    .await?
}

/// `*` grants the internet, not the workload's own service.
#[tokio::test(flavor = "multi_thread")]
async fn star_in_allowed_hosts_does_not_grant_the_service() -> Result<()> {
    let (addr, h) = start_host(SocketPolicy {
        egress_mode: EgressMode::Enforce,
        ..Default::default()
    })
    .await?;
    h.workload_start(fetch_workload(&["*"])).await?;

    let client = reqwest::Client::new();
    let (status, body) = req(&client, &addr, "fetch", "/service.wasmcloud.internal:8080").await?;
    assert_eq!(
        status.as_u16(),
        403,
        "`*` must not grant the workload's own service: {body}"
    );
    Ok(())
}

/// A workload with no service has nothing listening in its virtual network,
/// so a granted request is a transport failure rather than a policy refusal.
/// A listener on the machine's loopback at the same port must not answer it.
#[tokio::test(flavor = "multi_thread")]
async fn http_to_the_service_name_stays_inside_the_workload() -> Result<()> {
    let machine = TcpListener::bind("127.0.0.1:0").await?;
    let port = machine.local_addr()?.port();
    let (addr, h) = start_host(SocketPolicy {
        egress_mode: EgressMode::Enforce,
        host_loopback_enabled: true,
        ..Default::default()
    })
    .await?;
    let name = format!("service.wasmcloud.internal:{port}");
    h.workload_start(fetch_workload(&[&name])).await?;

    let client = reqwest::Client::new();
    let (status, body) = req(&client, &addr, "fetch", &format!("/{name}")).await?;
    assert_eq!(
        status.as_u16(),
        502,
        "expected a transport failure from the empty virtual network: {body}"
    );
    assert!(
        body.contains("ConnectionRefused") || body.contains("refused"),
        "expected connection refused: {body}"
    );
    Ok(())
}
