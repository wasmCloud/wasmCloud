//! End-to-end integration test for the NatsMessaging plugin's subscriber path.
//!
//! Asserts the happy path: subscriptions configured via host_interfaces lead
//! to a NATS SUB landing on the bus, the handler component receives the
//! delivered message, and a reply published back via consumer.publish makes
//! the round trip. Future regressions in plugin lifecycle, tracker storage,
//! or the spawn loop that silently break subscription delivery will fail this
//! test.
//!
//! Requires Docker (NATS); marked `#[ignore]`, run with `cargo test --include-ignored`.

use anyhow::{Context, Result};
use futures::StreamExt as _;
use std::{collections::HashMap, sync::Arc, time::Duration};
use testcontainers::{
    GenericImage,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

use wash_runtime::{
    engine::{Engine, workload::WORKLOAD_DEPLOYMENT_ANNOTATION},
    host::{
        HostApi, HostBuilder,
        http::{DevRouter, Ingress},
    },
    plugin::wasmcloud_messaging::{MessagingLimits, NatsMessaging},
    types::{Component, LocalResources, Workload, WorkloadStartRequest},
    wit::WitInterface,
};

const MESSAGING_ECHO_WASM: &[u8] = include_bytes!("wasm/messaging_echo.wasm");

const SUBSCRIPTION_SUBJECT: &str = "test.echo";

struct TestHarness {
    nats_client: async_nats::Client,
    _host: Box<dyn std::any::Any + Send>,
    _container: Box<dyn std::any::Any + Send>,
}

async fn setup(workloads: Vec<WorkloadStartRequest>) -> Result<TestHarness> {
    setup_with_limits(workloads, MessagingLimits::default()).await
}

/// As [`setup`], but with explicit messaging admission ceilings so a test can
/// make the bound bind at a number small enough to assert against.
async fn setup_with_limits(
    workloads: Vec<WorkloadStartRequest>,
    limits: MessagingLimits,
) -> Result<TestHarness> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init()
        .ok();

    let container = GenericImage::new("nats", "2.12.15-alpine")
        .with_exposed_port(4222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to start NATS container: {e}"))?;

    let port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get NATS host port: {e}"))?;

    let nats_url = format!("nats://127.0.0.1:{port}");
    let nats_client = async_nats::connect(&nats_url)
        .await
        .context("Failed to connect to NATS")?;

    // The plugin holds its own client — match the pattern host.rs uses, which
    // is what the runtime-operator chart wires up in production.
    let plugin_client = Arc::new(
        async_nats::connect(&nats_url)
            .await
            .context("Failed to connect plugin client to NATS")?,
    );

    let engine = Engine::builder().build()?;
    // Ingress is required by HostBuilder even though this test doesn't
    // exercise HTTP — bind to ephemeral port 0.
    let ingress = Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?;
    let messaging_plugin = NatsMessaging::with_limits(plugin_client, limits);

    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(messaging_plugin))?
        .build()?;

    let host = host.start().await.context("Failed to start host")?;

    // Start all workloads
    for req in workloads {
        host.workload_start(req)
            .await
            .context("Failed to start workload")?;
    }

    Ok(TestHarness {
        nats_client,
        _host: Box::new(host),
        _container: Box::new(container),
    })
}

#[derive(Default)]
struct MessagingHandlerWorkloadConfig {
    workload_name: Option<String>,
    /// The deployment the workload is a replica of, as the operator names it.
    deployment: Option<String>,
    /// The component's `max_in_flight`, carried in its `LocalResources.config`
    /// the way the messaging plugin's other per-component settings are. `None`
    /// leaves it unset, which resolves to the host default.
    max_in_flight: Option<usize>,
}

/// Build a messaging workload with a variable amount of handlers
fn messaging_handler_workload(
    MessagingHandlerWorkloadConfig {
        workload_name,
        deployment,
        max_in_flight,
    }: MessagingHandlerWorkloadConfig,
) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: workload_name.unwrap_or_else(|| "unnamed".into()),
            annotations: deployment
                .map(|name| (WORKLOAD_DEPLOYMENT_ANNOTATION.to_string(), name))
                .into_iter()
                .collect(),
            service: None,
            components: vec![Component {
                name: "messaging-handler".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(MESSAGING_ECHO_WASM),
                local_resources: LocalResources {
                    memory_limit_mb: 256,
                    cpu_limit: 1,
                    config: max_in_flight
                        .map(|v| ("max_in_flight".to_string(), v.to_string()))
                        .into_iter()
                        .collect(),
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
            host_interfaces: vec![WitInterface {
                namespace: "wasmcloud".to_string(),
                package: "messaging".to_string(),
                interfaces: ["handler".to_string()].into_iter().collect(),
                version: Some(semver::Version::new(0, 2, 0)),
                config: wash_runtime::wit::Config::from_iter([(
                    "subscriptions".to_string(),
                    SUBSCRIPTION_SUBJECT.to_string(),
                )]),
                ..Default::default()
            }],
            volumes: vec![],
        },
    }
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn test_nats_messaging_handler_subscription_round_trip() -> Result<()> {
    // One distinct workload with 1 component
    let harness = setup(vec![messaging_handler_workload(Default::default())]).await?;

    // Give the plugin a moment to flush its SUB to the server. The handler
    // pushes its reply via the consumer interface, and request() waits for
    // it. If the plugin's subscription never landed (issue #5074), the
    // request times out.
    let payload = b"ping".to_vec();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        harness
            .nats_client
            .request(SUBSCRIPTION_SUBJECT, payload.clone().into()),
    )
    .await
    .context("request timed out — handler did not reply, subscription likely never registered")?
    .context("nats request failed")?;

    assert_eq!(
        response.payload.as_ref(),
        payload.as_slice(),
        "handler echoed wrong payload"
    );

    Ok(())
}

/// Multiple workload instances should receive duplicate messages from
/// a given subscription.
///
/// NOTE: workloads must have different *names* to be considered distinct
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn test_distinct_workloads_recieve_duplicate_messages() -> Result<()> {
    // Two distinct workloads with 1 component each, replying to the same return address
    let harness = setup(vec![
        messaging_handler_workload(MessagingHandlerWorkloadConfig {
            workload_name: Some("worker-0".into()),
            ..Default::default()
        }),
        messaging_handler_workload(MessagingHandlerWorkloadConfig {
            workload_name: Some("worker-1".into()),
            ..Default::default()
        }),
    ])
    .await?;

    let inbox = harness.nats_client.new_inbox();
    let mut replies = harness
        .nats_client
        .subscribe(inbox.clone())
        .await
        .context("failed to subscribe to reply inbox")?;
    let payload = bytes::Bytes::from_static(b"one-message");

    harness
        .nats_client
        .publish_with_reply(SUBSCRIPTION_SUBJECT, inbox, payload.clone())
        .await
        .context("failed to publish test message")?;

    let first = tokio::time::timeout(Duration::from_secs(5), replies.next())
        .await
        .context("timed out waiting for first workload component to reply")?
        .context("reply subscription closed unexpectedly")?;
    assert_eq!(first.payload, payload);

    let second = tokio::time::timeout(Duration::from_secs(5), replies.next())
        .await
        .context("timed out waiting for second workload component  to reply")?
        .context("reply subscription closed unexpectedly")?;
    assert_eq!(second.payload, payload);

    Ok(())
}

/// The replicas of one deployment share its messages: each is a workload of
/// its own name, and exactly one of them handles a given message.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn test_deployment_replicas_consume_each_message_once() -> Result<()> {
    let replica = |name: &str| {
        messaging_handler_workload(MessagingHandlerWorkloadConfig {
            workload_name: Some(name.into()),
            deployment: Some("orders".into()),
            ..Default::default()
        })
    };
    let harness = setup(vec![
        replica("orders-7f9c-aaaaa"),
        replica("orders-7f9c-bbbbb"),
    ])
    .await?;

    let inbox = harness.nats_client.new_inbox();
    let mut replies = harness
        .nats_client
        .subscribe(inbox.clone())
        .await
        .context("failed to subscribe to reply inbox")?;
    let payload = bytes::Bytes::from_static(b"one-message");

    harness
        .nats_client
        .publish_with_reply(SUBSCRIPTION_SUBJECT, inbox, payload.clone())
        .await
        .context("failed to publish test message")?;

    let first = tokio::time::timeout(Duration::from_secs(5), replies.next())
        .await
        .context("timed out waiting for a replica to reply")?
        .context("reply subscription closed unexpectedly")?;
    assert_eq!(first.payload, payload);

    assert!(
        tokio::time::timeout(Duration::from_secs(1), replies.next())
            .await
            .is_err(),
        "more than one replica of the deployment handled the same message"
    );

    Ok(())
}

/// A burst far larger than the admission ceiling must still be processed in
/// full — the gate delays messages, it must not drop them, wedge the
/// subscriber loop, or leak permits.
///
/// A leak is the failure mode this is really guarding: with `max_in_flight: 1`,
/// one un-released permit stops the loop dead after the first message, so the
/// reply count would stall at 1 rather than reaching `BURST`. Peak concurrency
/// itself is asserted by the unit tests over `Admission`, which can observe it
/// directly; here the observable is that everything still gets through.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn test_max_in_flight_delays_a_burst_without_losing_it() -> Result<()> {
    const BURST: usize = 25;

    // Host total deliberately above the component ceiling so it is the
    // component level under test, not the host one.
    let harness = setup_with_limits(
        vec![messaging_handler_workload(MessagingHandlerWorkloadConfig {
            max_in_flight: Some(1),
            ..Default::default()
        })],
        MessagingLimits::new(8, 32),
    )
    .await?;

    let inbox = harness.nats_client.new_inbox();
    let mut replies = harness
        .nats_client
        .subscribe(inbox.clone())
        .await
        .context("failed to subscribe to reply inbox")?;

    for i in 0..BURST {
        harness
            .nats_client
            .publish_with_reply(
                SUBSCRIPTION_SUBJECT,
                inbox.clone(),
                bytes::Bytes::from(format!("msg-{i}")),
            )
            .await
            .with_context(|| format!("failed to publish message {i}"))?;
    }
    harness
        .nats_client
        .flush()
        .await
        .context("failed to flush publishes")?;

    for seen in 0..BURST {
        tokio::time::timeout(Duration::from_secs(30), replies.next())
            .await
            .with_context(|| {
                format!(
                    "timed out after {seen}/{BURST} replies — the admission gate \
                     dropped messages or stopped releasing permits"
                )
            })?
            .context("reply subscription closed unexpectedly")?;
    }
    Ok(())
}
