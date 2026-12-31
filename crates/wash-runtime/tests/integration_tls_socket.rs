//! Integration tests for wasi:tls round-trip (P3 only).
//!
//! A P3 guest component opens a `wasi:sockets` TCP stream, wraps it with
//! `wasi:tls/client::Connector`, and round-trips a `PING\r\n` / `PONG\r\n`
//! exchange against a local rustls echo server started in-process.

#![cfg(feature = "wasi-tls")]

use anyhow::{Context, Result};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::timeout;

use wash_runtime::{
    host::{HostApi, HostBuilder, allowed_loopback::AllowedLoopbackPort},
    types::{LocalResources, Service, Workload, WorkloadStartRequest, WorkloadState},
};

use crate::common;
use common::tls::{
    EchoServer, engine_with_p3_and_tls, install_default_crypto_provider, start_tls_echo_server,
};

const TLS_ECHO_CLIENT_P3_WASM: &[u8] = include_bytes!("wasm/tls_echo_client_p3.wasm");

fn echo_client_workload_request(
    name: &str,
    wasm: &'static [u8],
    echo_addr: std::net::SocketAddr,
) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: name.to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(wasm),
                local_resources: LocalResources {
                    memory_limit_mb: 256,
                    cpu_limit: 1,
                    config: HashMap::new(),
                    environment: HashMap::from([("ECHO_ADDR".to_string(), echo_addr.to_string())]),
                    volume_mounts: vec![],
                    allowed_hosts: Default::default(),
                    allowed_ip_name_lookups: Default::default(),
                    allowed_host_loopback_ports: Arc::from([AllowedLoopbackPort::tcp(
                        echo_addr.port(),
                    )]),
                },
                max_restarts: 0,
                ports: Vec::new(),
            }),
            components: vec![],
            host_interfaces: vec![],
            volumes: vec![],
        },
    }
}

/// `test_p3_tls_tcp_round_trip` exercises:
///
/// - TCP connect to a host-loopback echo server through the host sentinel
/// - TLS handshake against a self-signed cert via the custom `TestTlsProvider`
/// - Plaintext `PING\r\n` write through the encrypted stream
/// - Receipt verified via oneshot channel on the server side
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_p3_tls_tcp_round_trip() -> Result<()> {
    install_default_crypto_provider();

    let EchoServer {
        addr: echo_addr,
        cert_der,
        ping_rx,
    } = start_tls_echo_server().await?;

    let engine = engine_with_p3_and_tls(&cert_der)?;
    let host = HostBuilder::new()
        .with_engine(engine)
        .build()?
        .start()
        .await?;

    let req =
        echo_client_workload_request("tls-echo-client-p3", TLS_ECHO_CLIENT_P3_WASM, echo_addr);

    // Compiling the guest competes for CPU with the other tests in this binary.
    let resp = timeout(Duration::from_secs(60), host.workload_start(req))
        .await
        .context("P3 tls round-trip test timed out")?
        .context("workload_start failed")?;
    assert_eq!(
        resp.workload_status.workload_state,
        WorkloadState::Running,
        "expected Running, got {:?} (message: {})",
        resp.workload_status.workload_state,
        resp.workload_status.message,
    );

    let ping = timeout(Duration::from_secs(10), ping_rx)
        .await
        .context("echo server did not receive PING within timeout")?
        .context("echo server task dropped its sender before sending PING")?;
    assert!(
        ping.starts_with(b"PING\r\n"),
        "echo server received unexpected bytes from guest: {ping:?}",
    );

    Ok(())
}

/// A host component plugin uses the standard wasi:tls implementation with
/// trust selected from its own grant, which wins over the embedder's TLS
/// provider. That provider trusts only an unrelated certificate here, so the
/// handshake completes through the grant or not at all.
#[cfg(all(
    feature = "host-component-plugins",
    feature = "oci",
    feature = "wasi-config"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_component_plugin_tls_uses_granted_trust() -> Result<()> {
    use wash_runtime::plugin::{
        HostPlugin, component_host::ComponentHostPlugin, wasi_config::DynamicConfig,
    };

    install_default_crypto_provider();
    let EchoServer {
        addr,
        cert_der,
        ping_rx,
    } = start_tls_echo_server().await?;
    let unrelated = start_tls_echo_server().await?;
    let engine = engine_with_p3_and_tls(&unrelated.cert_der)?;
    use base64::Engine as _;
    use std::collections::BTreeMap;
    use wash_runtime::plugin::{
        PluginAllowedHost, PluginTlsPolicy, TlsCatalog, TlsGrant, TlsRoots, TrustBundle,
    };

    let material = tempfile::tempdir()?;
    let ca = material.path().join("ca.pem");
    std::fs::write(
        &ca,
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64::prelude::BASE64_STANDARD.encode(&cert_der),
        ),
    )?;
    let bundle = TrustBundle::new(ca).with_roots(TlsRoots::Replace);
    let catalog = TlsCatalog::load(&BTreeMap::from([("echo".into(), bundle)]), &BTreeMap::new())?;
    let policy = PluginTlsPolicy::from_grants(
        &[PluginAllowedHost {
            host: "localhost".parse()?,
            tls: Some(TlsGrant::default().with_trust("echo")),
        }],
        &catalog,
    )?
    .context("TLS grant must declare a policy")?;
    let config: Arc<dyn HostPlugin> = Arc::new(DynamicConfig::default());
    let plugin = ComponentHostPlugin::builder()
        .id("tls-echo-plugin")
        .tls_policy(Arc::new(policy))
        .wasm(include_bytes!("wasm/tls_echo_plugin_p3.wasm"))
        .engine(engine)
        .native_plugins(HashMap::from([(config.id(), config)]))
        .config(HashMap::from([("echo-addr".to_string(), addr.to_string())]))
        .allowed_host_loopback_ports(Arc::from([AllowedLoopbackPort::tcp(addr.port())]))
        .socket_policy(Arc::new(wash_runtime::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            ..Default::default()
        }))
        .build()
        .await
        .context("failed to load TLS component plugin")?;

    plugin.start().await?;
    let received = timeout(Duration::from_secs(15), ping_rx).await;
    plugin.stop().await?;

    let ping = received
        .context("TLS component plugin did not reach the echo server")?
        .context("echo server dropped its sender before receiving plugin PING")?;
    assert_eq!(
        ping, b"PING\r\n",
        "plugin must complete the TLS handshake using the custom trust root"
    );
    Ok(())
}
