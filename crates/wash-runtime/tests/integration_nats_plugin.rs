//! Integration tests for the `wasmcloud:nats` host plugin.
//!
//! Requires Docker (NATS); marked `#[ignore]`, run with `cargo test --include-ignored`.
//!
//! Covers the properties the plugin exists to provide: per-workload
//! connections, subject/stream/bucket grants, auto-ack and redelivery, and
//! refusal to bind on a misconfiguration.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt as _;
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::time::timeout;

use wash_runtime::{
    engine::Engine,
    host::{HostApi, HostBuilder},
    plugin::wasmcloud_nats::{PLUGIN_NATS_ID, WasmcloudNats},
    plugin::{PluginBindingSet, PluginBindings, WorkloadConfigPolicy},
    types::{Component, LocalResources, Workload, WorkloadStartRequest, WorkloadState},
    wit::WitInterface,
};

/// Starts a workload expected to be refused, returning the refusal message.
async fn expect_refused(host: &impl HostApi, request: WorkloadStartRequest) -> Result<String> {
    let response = host.workload_start(request).await?;
    anyhow::ensure!(
        response.workload_status.workload_state == WorkloadState::Error,
        "expected the workload to be refused, got {:?}",
        response.workload_status
    );
    Ok(response.workload_status.message)
}

/// A P3 guest exporting the JetStream and core handlers.
const NATS_HANDLER_WASM: &[u8] = include_bytes!("wasm/nats_async_handler_p3.wasm");
/// Imports `wasmcloud:nats/core@0.1.4` twice, under `hub` and `leaf`.
const NATS_BRIDGE_WASM: &[u8] = include_bytes!("wasm/nats_implements_p3.wasm");
/// Imports `wasmcloud:nats/kv-admin@0.1.4` under `tenant`, and nothing plainly
/// but the `kv` its `bucket` resource comes from.
const NATS_KV_ADMIN_LABELED_WASM: &[u8] = include_bytes!("wasm/nats_kv_admin_labeled_p3.wasm");
/// Built against the published `wasmcloud:nats@0.1.3`: opens a granted bucket
/// and records a `key-not-found` and a `denied` error in it.
const NATS_LEGACY_V013_WASM: &[u8] = include_bytes!("wasm/nats_legacy_v013_p3.wasm");

const STREAM: &str = "TESTS";
const COUNTS_BUCKET: &str = "test-counts";

struct Harness {
    nats_url: String,
    client: async_nats::Client,
    js: async_nats::jetstream::Context,
    _container: ContainerAsync<GenericImage>,
}

async fn start_nats() -> Result<Harness> {
    start_nats_version("2.12.15-alpine", true).await
}

async fn start_nats_version(version: &str, with_kv: bool) -> Result<Harness> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init()
        .ok();

    let container = GenericImage::new("nats", version)
        .with_exposed_port(4222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .with_cmd(["-js"])
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("failed to start NATS container: {e}"))?;

    let port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get NATS port: {e}"))?;
    let nats_url = format!("nats://127.0.0.1:{port}");

    // The log-scraping wait strategy returns before the listener is accepting
    // on some Docker backends, so poll the port rather than trusting it.
    let client = connect_with_retry(&nats_url, Duration::from_secs(30)).await?;
    let js = async_nats::jetstream::new(client.clone());

    js.create_stream(async_nats::jetstream::stream::Config {
        name: STREAM.to_string(),
        subjects: vec![
            "test.orders.>".to_string(),
            "test.results".to_string(),
            "other.>".to_string(),
        ],
        ..Default::default()
    })
    .await
    .map_err(|e| anyhow::anyhow!("failed to create stream: {e}"))?;

    if with_kv {
        js.create_key_value(async_nats::jetstream::kv::Config {
            bucket: COUNTS_BUCKET.to_string(),
            history: 10,
            ..Default::default()
        })
        .await
        .map_err(|e| anyhow::anyhow!("failed to create kv bucket: {e}"))?;
    }

    Ok(Harness {
        nats_url,
        client,
        js,
        _container: container,
    })
}

/// JetStream accounts: `BOUNDED` limits streams and storage, `PERSTREAM` also
/// caps each memory stream at 64 KiB, and `OPEN` has no limits. Each has one
/// user whose name and password are the account's, in lower case.
const ACCOUNTS_CONF: &str = r#"
listen: 0.0.0.0:4222
jetstream { store_dir: "/tmp/js" }
accounts {
  BOUNDED {
    jetstream { max_mem: 8M, max_file: 8M, max_streams: 2, max_consumers: 100 }
    users: [{ user: bounded, password: bounded }]
  }
  PERSTREAM {
    jetstream { max_mem: 8M, max_file: 8M, max_streams: 5, max_consumers: 100, mem_max_stream_bytes: 64K }
    users: [{ user: perstream, password: perstream }]
  }
  OPEN {
    jetstream: enabled
    users: [{ user: open, password: open }]
  }
}
"#;

/// A server running [`ACCOUNTS_CONF`]; the harness client is `bounded`.
async fn start_nats_with_accounts() -> Result<Harness> {
    let container = GenericImage::new("nats", "2.12.15-alpine")
        .with_exposed_port(4222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .with_copy_to("/etc/nats/accounts.conf", ACCOUNTS_CONF.as_bytes().to_vec())
        .with_cmd(["-c", "/etc/nats/accounts.conf"])
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("failed to start NATS container: {e}"))?;
    let port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get NATS port: {e}"))?;
    let url = format!("nats://127.0.0.1:{port}");
    // The wait strategy can return before the listener accepts.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let client = loop {
        match async_nats::ConnectOptions::with_user_and_password("bounded".into(), "bounded".into())
            .connect(&url)
            .await
        {
            Ok(client) => break client,
            Err(e) if tokio::time::Instant::now() > deadline => {
                anyhow::bail!("NATS never became reachable at {url}: {e}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    };
    Ok(Harness {
        nats_url: url,
        js: async_nats::jetstream::new(client.clone()),
        client,
        _container: container,
    })
}

/// Connects once the server is actually accepting, or gives up at `budget`.
async fn connect_with_retry(url: &str, budget: Duration) -> Result<async_nats::Client> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut last: Option<async_nats::ConnectError> = None;
    while tokio::time::Instant::now() < deadline {
        match async_nats::connect(url).await {
            Ok(client) => return Ok(client),
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    match last {
        Some(e) => Err(anyhow::anyhow!("NATS never became reachable at {url}: {e}")),
        None => Err(anyhow::anyhow!("NATS never became reachable at {url}")),
    }
}

/// Builds the interface binding a workload is deployed with.
fn nats_interface(config: &[(&str, &str)]) -> WitInterface {
    WitInterface {
        namespace: "wasmcloud".to_string(),
        package: "nats".to_string(),
        interfaces: [
            "types".to_string(),
            "jetstream".to_string(),
            "kv".to_string(),
            "jetstream-handler".to_string(),
        ]
        .into_iter()
        .collect(),
        version: Some(semver::Version::new(0, 1, 4)),
        config: config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        name: None,
        plugin_secrets: Vec::new(),
    }
}

/// A binding with the core handler included so
/// the P3 fixture's second export is served too.
fn nats_async_interface(config: &[(&str, &str)]) -> WitInterface {
    WitInterface {
        namespace: "wasmcloud".to_string(),
        package: "nats".to_string(),
        interfaces: [
            "types".to_string(),
            "core".to_string(),
            "jetstream".to_string(),
            "kv".to_string(),
            "kv-admin".to_string(),
            "jetstream-handler".to_string(),
            "core-handler".to_string(),
        ]
        .into_iter()
        .collect(),
        version: Some(semver::Version::new(0, 1, 4)),
        config: config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        name: None,
        plugin_secrets: Vec::new(),
    }
}

fn workload_request(workload_id: &str, interface: WitInterface) -> WorkloadStartRequest {
    workload_request_with_pool(workload_id, interface, 1)
}

/// A workload whose component declares `pool_size` explicitly, so a test can
/// compare pooled and ephemeral delivery. `0` is the ephemeral default.
fn workload_request_with_pool(
    workload_id: &str,
    interface: WitInterface,
    pool_size: i32,
) -> WorkloadStartRequest {
    workload_request_with_limits(workload_id, interface, pool_size, 4)
}

/// As [`workload_request_with_pool`], but with `max_concurrency` too — how many
/// deliveries one warm instance may have in flight at once.
fn workload_request_with_limits(
    workload_id: &str,
    interface: WitInterface,
    pool_size: i32,
    max_concurrency: i32,
) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Workload {
            owner: None,
            namespace: "test".to_string(),
            name: format!("nats-{workload_id}"),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "nats-handler".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(NATS_HANDLER_WASM),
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
                pool_size,
                max_invocations: 100,
                max_concurrency,
                reclaim_window_seconds: 0,
                reclaim_min_instances: 0,
            }],
            host_interfaces: vec![interface],
            volumes: vec![],
        },
    }
}

async fn start_host() -> Result<impl HostApi> {
    // `allow`, the `wash dev` posture: these fixtures describe their own
    // bindings, which is what a project manifest does. The tests that declare
    // an operator's bindings switch to `deny` themselves.
    start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID).with_workload_config(WorkloadConfigPolicy::Allow),
    )
    .await
}

/// A host that declares its own bindings, the way `wash host` does.
async fn start_host_with(declared: PluginBindingSet) -> Result<impl HostApi> {
    let engine = Engine::builder().build()?;
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_plugin(Arc::new(WasmcloudNats::new().with_lattice_prefixes(vec![
            "runtime.host.".to_string(),
            "runtime.operator.".to_string(),
        ])))?
        .with_plugin_bindings(PluginBindings::new().with_plugin(declared))
        .build()?;
    host.start().await.context("failed to start host")
}

/// The config map an operator writes for one declared binding.
fn declared(config: &[(&str, &str)]) -> wash_runtime::wit::Config {
    config.iter().copied().collect()
}

/// Collects result lines the fixture publishes, up to `count` or the deadline.
async fn collect_results(client: &async_nats::Client, count: usize) -> Result<Vec<String>> {
    let mut sub = client.subscribe("test.results").await?;
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while out.len() < count {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, sub.next()).await {
            Ok(Some(msg)) => out.push(String::from_utf8_lossy(&msg.payload).to_string()),
            Ok(None) | Err(_) => break,
        }
    }
    Ok(out)
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn delivers_and_auto_acks() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-deliver",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await
    .context("failed to start workload")?;

    // Give the subscription time to attach before publishing.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 2).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.new", "order-1".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    assert!(
        results.iter().any(|r| r.starts_with("handled:order-1")),
        "expected the handler to process order-1, got {results:?}"
    );
    assert!(
        results.iter().any(|r| r == "count:order-1:1"),
        "expected first delivery to be counted once, got {results:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn handler_error_naks_and_redelivers() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-redeliver",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            ("ack-mode", "auto"),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 3).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.bad", "fail:once".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    // An `Err` from the handler naks under auto, so the same body is counted
    // more than once rather than stalling until ack-wait expires.
    let redeliveries = results
        .iter()
        .filter(|r| r.starts_with("count:fail:once"))
        .count();
    assert!(
        redeliveries >= 2,
        "expected a nak to redeliver, got {results:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn subject_outside_grant_is_denied() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-denied",
        nats_interface(&[
            ("servers", &h.nats_url),
            // Only test.> is granted, so test.results works but other.> does not.
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 2).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.probe", "denied:other.subject".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    assert!(
        results
            .iter()
            .any(|r| r == "denied-probe:denied:not-granted:subject:other.subject"),
        "expected the ungranted subject to be refused by name, got {results:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn reserved_subjects_are_denied_even_with_a_broad_grant() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-reserved",
        nats_interface(&[
            ("servers", &h.nats_url),
            // A grant of `>` still must not reach the JetStream API directly.
            ("subject-allow", ">"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 2).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.probe", "denied:$JS.API.STREAM.LIST".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    assert!(
        results
            .iter()
            .any(|r| r.starts_with("denied-probe:denied:reserved:subject:$JS.API")),
        "a `>` grant must not reach $JS.API, got {results:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn wildcard_publish_cannot_widen_a_grant() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    // A grant of `other.*` must not let a publish to `other.>` through: the
    // request would otherwise be matched by the grant's own wildcard.
    host.workload_start(workload_request(
        "wl-wildcard",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>,other.*"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 2).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.probe", "denied:other.>".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    assert!(
        results
            .iter()
            .any(|r| r == "denied-probe:denied:wildcard-not-allowed:subject:other.>"),
        "a wildcard publish must not be matched against the grant, got {results:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn missing_servers_fails_the_deployment() -> Result<()> {
    let _h = start_nats().await?;
    let host = start_host().await?;

    let message = expect_refused(
        &host,
        workload_request(
            "wl-noservers",
            nats_interface(&[("subject-allow", "test.>")]),
        ),
    )
    .await?;

    assert!(
        message.contains("servers"),
        "expected the refusal to name the missing key, got {message}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn subscription_outside_grant_fails_the_deployment() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    // Subscribing to a stream that was never granted must fail at deploy, not
    // start a workload that silently receives nothing.
    let message = expect_refused(
        &host,
        workload_request(
            "wl-badsub",
            nats_interface(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("stream-allow", "SOMETHING-ELSE"),
                (
                    "jetstream-subscriptions",
                    &format!("{STREAM}:test.orders.>:all"),
                ),
            ]),
        ),
    )
    .await?;

    assert!(
        message.contains("stream grant"),
        "expected the refusal to explain the refused stream, got {message}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn conflicting_credentials_fail_the_deployment() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    let message = expect_refused(
        &host,
        workload_request(
            "wl-badcreds",
            nats_interface(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("token", "t"),
                ("username", "u"),
                ("password", "p"),
            ]),
        ),
    )
    .await?;

    assert!(
        message.contains("conflicting NATS credentials"),
        "expected a credential conflict refusal, got {message}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn each_workload_is_held_to_its_own_grant() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    // Same servers, same everything except the grant. If connections or policy
    // were shared across workloads, the narrow one would inherit the broad
    // one's rights.
    host.workload_start(workload_request(
        "wl-broad",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>,other.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.broad:all"),
            ),
        ]),
    ))
    .await
    .context("failed to start wl-broad")?;

    host.workload_start(workload_request(
        "wl-narrow",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.narrow:all"),
            ),
        ]),
    ))
    .await
    .context("failed to start wl-narrow")?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 4).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    for subject in ["test.orders.broad", "test.orders.narrow"] {
        h.js.publish(subject, "denied:other.thing".into())
            .await
            .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
            .await
            .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;
    }

    let results = results.await??;
    let probes: Vec<&String> = results
        .iter()
        .filter(|r| r.starts_with("denied-probe:"))
        .collect();

    assert!(
        probes.iter().any(|r| r.as_str() == "denied-probe:allowed"),
        "the broad grant should reach other.thing, got {results:?}"
    );
    assert!(
        probes
            .iter()
            .any(|r| r.as_str() == "denied-probe:denied:not-granted:subject:other.thing"),
        "the narrow grant must not inherit the broad one, got {results:?}"
    );

    for id in ["wl-broad", "wl-narrow"] {
        host.workload_stop(wash_runtime::types::WorkloadStopRequest {
            workload_id: id.to_string(),
        })
        .await
        .with_context(|| format!("failed to stop {id}"))?;
    }
    Ok(())
}

/// The package delivers into a P3 component whose handler is an
/// `async fn` awaiting imported NATS calls. This is what `@0.1.0` cannot do: a
/// sync-signature export cannot be lifted with the async canonical ABI.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn async_p3_handler_delivers_and_auto_acks() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-async-deliver",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await
    .context("failed to start the async workload")?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 2).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.new", "async-order-1".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    assert!(
        results
            .iter()
            .any(|r| r.starts_with("handled:async-order-1")),
        "expected the async handler to process async-order-1, got {results:?}"
    );
    assert!(
        results.iter().any(|r| r == "count:async-order-1:1"),
        "expected the async KV round trip to count one delivery, got {results:?}"
    );
    Ok(())
}

/// A denial reaches the async guest as the structured `denied` variant, naming
/// both the reason and the kind of name refused.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn async_p3_denial_carries_reason_and_target() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-async-denied",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await
    .context("failed to start the async workload")?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    let results = tokio::spawn({
        let client = h.client.clone();
        async move { collect_results(&client, 1).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    h.js.publish("test.orders.new", "denied:other.subject".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    let results = results.await??;
    assert!(
        results
            .iter()
            .any(|r| r == "denied-probe:denied:not-granted:subject:other.subject"),
        "expected a structured denial naming the subject, got {results:?}"
    );
    Ok(())
}

/// A JetStream subscription whose filter subject sits outside `subject-allow`
/// is refused at bind: a stream grant alone would deliver whatever that stream
/// captures.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn jetstream_filter_outside_the_subject_grant_is_refused() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    let message = expect_refused(
        &host,
        workload_request(
            "wl-filter-denied",
            nats_interface(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.payments.>"),
                ("stream-allow", STREAM),
                (
                    "jetstream-subscriptions",
                    &format!("{STREAM}:test.orders.>:all"),
                ),
            ]),
        ),
    )
    .await?;
    assert!(
        message.contains("subject grant"),
        "expected the filter subject to be refused, got {message}"
    );
    Ok(())
}

/// A JetStream push subscription rebuilds when its delivery path dies.
///
/// Deleting the consumer and its stream is what a server restart does to an
/// ephemeral consumer: the client stays subscribed to a deliver subject
/// nothing publishes to any more. Before the rebuild path the subscription
/// parked forever — no error, no log, no recovery.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn jetstream_subscription_rebuilds_when_delivery_dies() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-rebuild",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:new"),
            ),
        ]),
    ))
    .await
    .context("failed to start workload")?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    // Establish a delivery position first: a subscription that never consumed
    // anything has nothing to resume from, and `deliver-policy: new` still
    // means new.
    let mut sub = h.client.subscribe("test.results").await?;
    h.js.publish("test.orders.new", "before-the-outage".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;
    timeout(Duration::from_secs(20), sub.next())
        .await
        .map_err(|_| anyhow::anyhow!("the first message was never handled"))?;

    // Take the stream out from under the live subscription, then put it back
    // as out-of-band provisioning would.
    h.js.delete_stream(STREAM)
        .await
        .map_err(|e| anyhow::anyhow!("failed to delete stream: {e}"))?;
    h.js.create_stream(async_nats::jetstream::stream::Config {
        name: STREAM.to_string(),
        subjects: vec![
            "test.orders.>".to_string(),
            "test.results".to_string(),
            "other.>".to_string(),
        ],
        ..Default::default()
    })
    .await
    .map_err(|e| anyhow::anyhow!("failed to recreate stream: {e}"))?;

    // Published while there is no consumer at all. Under the configured
    // `deliver-policy: new` a rebuilt consumer would never see this, so the
    // rebuild has to resume from what the stream holds instead.
    h.js.publish("test.orders.new", "during-the-outage".into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;

    // Recovery waits out the idle-heartbeat timeout, so wait for the delivery
    // rather than guessing a single sleep.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let mut seen = None;
    while tokio::time::Instant::now() < deadline && seen.is_none() {
        if let Ok(Some(msg)) = timeout(Duration::from_secs(5), sub.next()).await {
            let body = String::from_utf8_lossy(&msg.payload).to_string();
            if body.starts_with("handled:during-the-outage") {
                seen = Some(body);
            }
        }
    }

    assert!(
        seen.is_some(),
        "expected the message published during the outage to be delivered once \
         the subscription rebuilt"
    );
    Ok(())
}

/// Reads result lines until one starts with `prefix`, or the budget runs out.
async fn wait_for_result(
    sub: &mut async_nats::Subscriber,
    prefix: &str,
    budget: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match timeout(remaining, sub.next()).await {
            Ok(Some(msg)) => {
                let body = String::from_utf8_lossy(&msg.payload).to_string();
                if body.starts_with(prefix) {
                    return Some(body);
                }
            }
            Ok(None) | Err(_) => return None,
        }
    }
}

/// The delivery number the fixture reported in a `count:<body>:<n>` line.
fn reported_count(line: &str) -> u32 {
    line.rsplit(':')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// Takes the highest `count:<body>:<n>` already queued on the subscription,
/// leaving nothing buffered that a later wait could mistake for fresh traffic.
async fn drain_counts(sub: &mut async_nats::Subscriber, prefix: &str, highest: u32) -> u32 {
    let mut highest = highest;
    while let Ok(Some(msg)) = timeout(Duration::from_millis(250), sub.next()).await {
        let body = String::from_utf8_lossy(&msg.payload).to_string();
        if body.starts_with(prefix) {
            highest = highest.max(reported_count(&body));
        }
    }
    highest
}

/// Publishes to the stream and waits for the publish ack.
async fn publish_to_stream(h: &Harness, subject: &str, body: &str) -> Result<()> {
    h.js.publish(subject.to_string(), body.to_owned().into())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
        .await
        .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_nakd_message_survives_a_consumer_rebuild() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-nak-rebuild",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            ("ack-mode", "auto"),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:new"),
            ),
        ]),
    ))
    .await
    .context("failed to start workload")?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut sub = h.client.subscribe("test.results").await?;

    // The fixture fails on every delivery of this body, so it is nak'd and
    // never settled: the subscription has to keep resuming at it.
    publish_to_stream(&h, "test.orders.bad", "fail:always").await?;
    let first = wait_for_result(&mut sub, "count:fail:always:", Duration::from_secs(20))
        .await
        .context("the failing message was never delivered")?;

    // A message the handler does settle, so the delivery position moves past
    // the nak'd one — without that there is nothing for a rebuild to skip.
    publish_to_stream(&h, "test.orders.new", "after-the-nak").await?;
    wait_for_result(&mut sub, "handled:after-the-nak", Duration::from_secs(20))
        .await
        .context("the second message was never handled")?;

    // Drop the consumer the way a server restart would: an ephemeral push
    // consumer takes its ack state — including the pending redelivery of the
    // nak'd message — with it, so only the host's own in-flight tracking can
    // bring that message back.
    // Baseline on everything already delivered, buffered redeliveries included:
    // counted from a stale baseline, a backlog on a slow machine would satisfy
    // the assertion without a rebuild ever happening.
    let before = drain_counts(&mut sub, "count:fail:always:", reported_count(&first)).await;

    let stream =
        h.js.get_stream(STREAM)
            .await
            .map_err(|e| anyhow::anyhow!("failed to get stream: {e}"))?;
    let mut names = stream.consumer_names();
    let mut doomed = Vec::new();
    while let Some(name) = names.next().await {
        doomed.push(name.map_err(|e| anyhow::anyhow!("failed to list consumers: {e}"))?);
    }
    anyhow::ensure!(!doomed.is_empty(), "expected the subscription's consumer");
    for name in doomed {
        stream
            .delete_consumer(&name)
            .await
            .map_err(|e| anyhow::anyhow!("failed to delete consumer '{name}': {e}"))?;
    }

    // Recovery waits out the idle-heartbeat timeout, and the redelivery backoff
    // grows with the delivery count, so give it room. Two further deliveries,
    // not one, so a redelivery already in flight when the consumer went away
    // cannot pass for a rebuild that resumed correctly.
    let target = before + 2;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut highest = before;
    while tokio::time::Instant::now() < deadline && highest < target {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match wait_for_result(&mut sub, "count:fail:always:", remaining).await {
            Some(line) => highest = highest.max(reported_count(&line)),
            None => break,
        }
    }

    assert!(
        highest >= target,
        "expected the nak'd message to come round again after the rebuild \
         (saw delivery {highest}, wanted {target}); a sequence released before \
         the server settled it is skipped by the rebuilt consumer"
    );
    Ok(())
}

/// A NATS container with nothing provisioned on it: the multi-cluster tests
/// only need core pub/sub, and a second JetStream-enabled server would just be
/// slower to start.
async fn start_bare_nats() -> Result<(String, async_nats::Client, ContainerAsync<GenericImage>)> {
    let container = GenericImage::new("nats", "2.12.15-alpine")
        .with_exposed_port(4222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("failed to start NATS container: {e}"))?;
    let port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get NATS port: {e}"))?;
    let url = format!("nats://127.0.0.1:{port}");
    let client = connect_with_retry(&url, Duration::from_secs(30)).await?;
    Ok((url, client, container))
}

/// A binding of the async package under an `(implements ..)` name.
fn named_nats_interface(name: &str, interfaces: &[&str], config: &[(&str, &str)]) -> WitInterface {
    WitInterface {
        namespace: "wasmcloud".to_string(),
        package: "nats".to_string(),
        interfaces: interfaces.iter().map(|i| (*i).to_string()).collect(),
        version: Some(semver::Version::new(0, 1, 4)),
        config: config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        name: Some(name.to_string()),
        plugin_secrets: Vec::new(),
    }
}

/// The bridge component: `wasmcloud:nats/core` imported twice, under `hub` and
/// `leaf`, plus the `core-handler` export the leaf subscription dispatches into.
fn bridge_workload_request(
    workload_id: &str,
    interfaces: Vec<WitInterface>,
) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Workload {
            owner: None,
            namespace: "test".to_string(),
            name: format!("nats-{workload_id}"),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "nats-bridge".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(NATS_BRIDGE_WASM),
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
                max_concurrency: 4,
                reclaim_window_seconds: 0,
                reclaim_min_instances: 0,
            }],
            host_interfaces: interfaces,
            volumes: vec![],
        },
    }
}

/// Waits for one message on `subject`, or gives up at `budget`.
async fn await_one(client: &async_nats::Client, subject: &str, budget: Duration) -> Option<String> {
    let mut sub = client.subscribe(subject.to_string()).await.ok()?;
    match timeout(budget, sub.next()).await {
        Ok(Some(msg)) => Some(String::from_utf8_lossy(&msg.payload).to_string()),
        _ => None,
    }
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn two_named_bindings_reach_two_clusters() -> Result<()> {
    let (hub_url, hub_client, _hub) = start_bare_nats().await?;
    let (leaf_url, leaf_client, _leaf) = start_bare_nats().await?;
    let host = start_host().await?;

    // One component, two `wasmcloud:nats` bindings: `hub` publishes to one
    // server, `leaf` subscribes on and publishes to the other.
    host.workload_start(bridge_workload_request(
        "wl-bridge",
        vec![
            named_nats_interface(
                "hub",
                &["types", "core"],
                &[("servers", &hub_url), ("subject-allow", "bridge.>")],
            ),
            named_nats_interface(
                "leaf",
                &["types", "core", "core-handler"],
                &[
                    ("servers", &leaf_url),
                    ("subject-allow", "bridge.>,trigger.go"),
                    ("core-subscriptions", "trigger.go"),
                ],
            ),
        ],
    ))
    .await
    .context("failed to start the bridge workload")?;

    // Subscribe before triggering, then re-trigger on a timer: core NATS drops
    // a message published before the workload's subscription has attached, and
    // how long that takes depends on what else the machine is doing.
    let mut hub_sub = hub_client.subscribe("bridge.hub".to_string()).await?;
    let mut leaf_sub = leaf_client.subscribe("bridge.leaf".to_string()).await?;
    let triggering = tokio::spawn({
        let client = leaf_client.clone();
        async move {
            loop {
                let _ = client
                    .publish("trigger.go".to_string(), "over-the-leafnode".into())
                    .await;
                let _ = client.flush().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });

    let budget = Duration::from_secs(45);
    let hub_seen = timeout(budget, hub_sub.next())
        .await
        .ok()
        .flatten()
        .map(|msg| String::from_utf8_lossy(&msg.payload).to_string());
    let leaf_seen = timeout(budget, leaf_sub.next())
        .await
        .ok()
        .flatten()
        .map(|msg| String::from_utf8_lossy(&msg.payload).to_string());
    triggering.abort();

    assert_eq!(
        hub_seen.as_deref(),
        Some("hub:over-the-leafnode"),
        "the `hub` label should publish to the hub server"
    );
    assert_eq!(
        leaf_seen.as_deref(),
        Some("leaf:over-the-leafnode"),
        "the `leaf` label should publish to the leaf server"
    );

    // Each label really is its own cluster: neither subject exists on the other
    // server, so a single shared connection would have failed one of the two
    // assertions above.
    assert!(
        await_one(&hub_client, "bridge.leaf", Duration::from_secs(1))
            .await
            .is_none(),
        "the leaf publish must not appear on the hub server"
    );
    Ok(())
}

/// A burst that stays inside `subscription-capacity` must not lose anything.
///
/// The delivery loop cannot both wait for a handler permit and keep reading the
/// subscription, so it does not try: a reader task drains the client's channel
/// into a host-side backlog this loop takes from. That is a change to the path
/// every core delivery travels, and the property it must not break is this one
/// — under capacity, with the handler pool the bottleneck, nothing is shed.
///
/// The burst is deliberately wider than `max-in-flight`, so most of it is
/// sitting in the backlog rather than in a handler when the next message
/// arrives. A run that shed anything would come up short, and the count is
/// exact rather than a threshold because that is the whole claim.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_burst_under_capacity_loses_nothing() -> Result<()> {
    const BURST: usize = 100;

    let (url, client, _nats) = start_bare_nats().await?;
    let host = start_host().await?;

    // Both labels point at the one server: this test is about the subscription
    // path, not about which cluster a publish lands in.
    host.workload_start(bridge_workload_request(
        "wl-burst",
        vec![
            named_nats_interface(
                "hub",
                &["types", "core"],
                &[("servers", &url), ("subject-allow", "bridge.>")],
            ),
            named_nats_interface(
                "leaf",
                &["types", "core", "core-handler"],
                &[
                    ("servers", &url),
                    ("subject-allow", "bridge.>,trigger.go"),
                    ("core-subscriptions", "trigger.go"),
                ],
            ),
        ],
    ))
    .await
    .context("failed to start the burst workload")?;

    let mut leaf = client.subscribe("bridge.leaf".to_string()).await?;

    // Core NATS drops what is published before a subscription attaches, so the
    // burst cannot start until one round trip has actually completed. Retry
    // until the workload answers, then take that answer off the wire.
    let mut attached = false;
    for _ in 0..45 {
        client
            .publish("trigger.go".to_string(), "warmup".into())
            .await?;
        client.flush().await?;
        if timeout(Duration::from_secs(1), leaf.next()).await.is_ok() {
            attached = true;
            break;
        }
    }
    assert!(attached, "the workload never attached its subscription");

    // Warmups already in flight would otherwise be counted as burst messages.
    while timeout(Duration::from_millis(500), leaf.next())
        .await
        .is_ok()
    {}

    for n in 0..BURST {
        client
            .publish("trigger.go".to_string(), format!("burst-{n}").into())
            .await?;
    }
    client.flush().await?;

    let mut seen = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while seen < BURST {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, leaf.next()).await {
            Ok(Some(_)) => seen += 1,
            Ok(None) | Err(_) => break,
        }
    }

    assert_eq!(
        seen, BURST,
        "a {BURST}-message burst is well inside the default 1024-message \
         subscription capacity, so every one of them should have been delivered"
    );
    Ok(())
}

/// Drives the async fixture's pull probe and returns the line it reports.
async fn pull_probe(client: &async_nats::Client, spec: &str) -> Result<String> {
    let mut results = client.subscribe("test.results".to_string()).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client
        .publish("probe.pull".to_string(), format!("pull:{spec}").into())
        .await?;
    client.flush().await?;
    wait_for_result(&mut results, "pull:", Duration::from_secs(20))
        .await
        .context("the fixture never reported a pull outcome")
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_fetch_over_the_consumer_limit_is_refused_not_reported_empty() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    // A consumer that refuses any pull asking for more than 5 messages. The
    // server answers those with `409 Exceeded MaxRequestBatch`, which used to
    // reach the guest as `no-messages` — indistinguishable from an idle
    // consumer, and unfixable from the guest side.
    let stream =
        h.js.get_stream(STREAM)
            .await
            .map_err(|e| anyhow::anyhow!("failed to get stream: {e}"))?;
    stream
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            durable_name: Some("limited".to_string()),
            filter_subject: "test.orders.>".to_string(),
            max_batch: 5,
            max_bytes: 4096,
            ..Default::default()
        })
        .await
        .map_err(|e| anyhow::anyhow!("failed to create consumer: {e}"))?;

    for n in 0..8 {
        h.js.publish("test.orders.pull".to_string(), format!("order-{n}").into())
            .await
            .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
            .await
            .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;
    }

    host.workload_start(workload_request(
        "wl-pull-limits",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>,probe.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", COUNTS_BUCKET),
            ("core-subscriptions", "probe.pull"),
        ]),
    ))
    .await
    .context("failed to start workload")?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Over `max-request-batch`: a typed refusal, carrying the server's wording.
    let refused = pull_probe(&h.client, &format!("{STREAM}:limited:10")).await?;
    assert!(
        refused.starts_with("pull:err:limit-exceeded:"),
        "an over-limit fetch should be refused, got {refused:?}"
    );
    assert!(
        refused.contains("MaxRequestBatch"),
        "the refusal should carry the server's reason, got {refused:?}"
    );
    // And `info` reports the limits the guest needs to size the next request.
    assert!(
        refused.contains("max-request-batch=5") && refused.contains("max-request-max-bytes=4096"),
        "consumer-info should report both request limits, got {refused:?}"
    );

    // Within the limits: messages come back, and the batch says why it ended.
    let ok = pull_probe(&h.client, &format!("{STREAM}:limited:5")).await?;
    assert!(
        ok.starts_with("pull:ok:5:batch-filled:"),
        "a fetch inside the limits should fill the batch, got {ok:?}"
    );

    // Byte-bounded: the server closes the batch early, and that is now visible
    // rather than looking like a drained consumer.
    let capped = pull_probe(&h.client, &format!("{STREAM}:limited:5:100")).await?;
    assert!(
        capped.starts_with("pull:ok:") && capped.contains(":byte-limit:"),
        "a byte-capped batch should report `byte-limit`, got {capped:?}"
    );
    Ok(())
}

/// The shape this plugin is meant to be operated in: the host declares what
/// each binding is — where it points and what it may reach — and the workload's
/// manifest only names the binding and says which subject it wants delivered.
/// Nothing in the manifest could have widened its own reach.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn declared_bindings_serve_a_manifest_that_only_asks() -> Result<()> {
    let (hub_url, hub_client, _hub) = start_bare_nats().await?;
    let (leaf_url, leaf_client, _leaf) = start_bare_nats().await?;

    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_binding(
                "hub",
                declared(&[("servers", &hub_url), ("subject-allow", "bridge.>")]),
            )
            .with_binding(
                "leaf",
                declared(&[
                    ("servers", &leaf_url),
                    ("subject-allow", "bridge.>,trigger.go"),
                ]),
            ),
    )
    .await?;

    host.workload_start(bridge_workload_request(
        "wl-declared-bridge",
        vec![
            named_nats_interface("hub", &["types", "core"], &[]),
            named_nats_interface(
                "leaf",
                &["types", "core", "core-handler"],
                // All the manifest still says: which subject this handler wants.
                &[("core-subscriptions", "trigger.go")],
            ),
        ],
    ))
    .await
    .context("failed to start the bridge workload")?;

    let mut hub_sub = hub_client.subscribe("bridge.hub".to_string()).await?;
    let mut leaf_sub = leaf_client.subscribe("bridge.leaf".to_string()).await?;
    let triggering = tokio::spawn({
        let client = leaf_client.clone();
        async move {
            loop {
                let _ = client
                    .publish("trigger.go".to_string(), "over-the-leafnode".into())
                    .await;
                let _ = client.flush().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });

    let budget = Duration::from_secs(45);
    let hub_seen = timeout(budget, hub_sub.next())
        .await
        .ok()
        .flatten()
        .map(|msg| String::from_utf8_lossy(&msg.payload).to_string());
    let leaf_seen = timeout(budget, leaf_sub.next())
        .await
        .ok()
        .flatten()
        .map(|msg| String::from_utf8_lossy(&msg.payload).to_string());
    triggering.abort();

    assert_eq!(
        hub_seen.as_deref(),
        Some("hub:over-the-leafnode"),
        "the host's `hub` declaration should carry the workload to the hub server"
    );
    assert_eq!(
        leaf_seen.as_deref(),
        Some("leaf:over-the-leafnode"),
        "and its `leaf` declaration to the leaf server"
    );
    Ok(())
}

/// A manifest cannot hand itself a grant the operator withheld. The refusal is
/// at deploy, naming the key, rather than a workload that starts and then has
/// every call denied one at a time.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_manifest_cannot_widen_a_declared_grant() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_default_bundle("servers", [("servers", h.nats_url.clone())])
            .with_base(declared(&[("subject-allow", "test.orders.>")])),
    )
    .await?;

    let message = expect_refused(
        &host,
        workload_request(
            "wl-selfgrant",
            nats_interface(&[("subject-allow", "test.>"), ("stream-allow", STREAM)]),
        ),
    )
    .await?;

    // `subject-allow` is a ceiling, so the refusal is about widening rather
    // than about touching the key at all: `test.>` is not inside
    // `test.orders.>`. `stream-allow` has no ceiling declared, and a grant the
    // operator never declared cannot be narrowed into either.
    // Not `` `subject-allow` ``: a ceiling is refused with the value that
    // widened it, so the key is quoted together with what the manifest wrote.
    assert!(
        message.contains("`subject-allow: test.>`") && message.contains("`stream-allow`"),
        "expected the refusal to name the keys the host does not accept, got {message}"
    );
    assert!(
        message.contains("never widen") || message.contains("not within the grant"),
        "expected the refusal to say the manifest widened a grant, got {message}"
    );
    Ok(())
}

/// The other direction: a manifest asking for *less* than the host declared is
/// served, and runs with exactly what it asked for.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_manifest_may_narrow_a_declared_grant() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_default_bundle("servers", [("servers", h.nats_url.clone())])
            .with_base(declared(&[
                ("subject-allow", "test.>"),
                ("stream-allow", STREAM),
            ])),
    )
    .await?;

    host.workload_start(workload_request(
        "wl-narrowed",
        nats_interface(&[("subject-allow", "test.orders.new")]),
    ))
    .await
    .context("a workload that asks for less than the ceiling must be served")?;
    Ok(())
}

/// Asking for a binding the host does not serve is a deployment error, not a
/// workload started against the right cluster with an empty grant.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn asking_for_an_undeclared_binding_fails_the_deployment() -> Result<()> {
    let (hub_url, _hub_client, _hub) = start_bare_nats().await?;
    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_binding("hub", declared(&[("servers", &hub_url)])),
    )
    .await?;

    let message = expect_refused(
        &host,
        bridge_workload_request(
            "wl-undeclared",
            vec![
                named_nats_interface("hub", &["types", "core"], &[]),
                named_nats_interface("leaf", &["types", "core", "core-handler"], &[]),
            ],
        ),
    )
    .await?;

    assert!(
        message.contains("leaf"),
        "expected the refusal to name the binding asked for, got {message}"
    );
    Ok(())
}

/// Publishes `runs` `conc:` triggers back to back on a core subject and returns
/// the peak in-flight each delivery saw on its own instance.
///
/// Published without waiting between them, which is the point: the fixture
/// holds each delivery open for 50ms, so a burst of four is still in flight
/// when the last arrives — *if* an instance is allowed to take more than one.
async fn conc_probe(h: &Harness, runs: usize) -> Result<Vec<u32>> {
    let mut results = h.client.subscribe("test.results".to_string()).await?;

    // Core NATS drops anything published before the workload's subscription has
    // attached, and how long that takes depends on what else the machine is
    // doing. Prove it is attached before sending the burst: a burst that landed
    // on nothing is indistinguishable here from one the host refused to overlap.
    //
    // The ping takes the handler's echo branch, which leaves the in-flight
    // counters alone, so warming the subscription cannot colour the result.
    let mut attached = false;
    for _ in 0..45 {
        h.client
            .publish("trigger.conc".to_string(), "ready".into())
            .await
            .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?;
        h.client
            .flush()
            .await
            .map_err(|e| anyhow::anyhow!("flush failed: {e}"))?;
        if matches!(
            timeout(Duration::from_secs(1), results.next()).await,
            Ok(Some(_))
        ) {
            attached = true;
            break;
        }
    }
    anyhow::ensure!(
        attached,
        "the workload's core subscription never attached to `trigger.conc`"
    );

    for run in 0..runs {
        h.client
            .publish("trigger.conc".to_string(), format!("conc:{run}").into())
            .await
            .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?;
    }
    h.client
        .flush()
        .await
        .map_err(|e| anyhow::anyhow!("flush failed: {e}"))?;

    let mut peaks = Vec::new();
    while peaks.len() < runs {
        let got = timeout(Duration::from_secs(20), results.next())
            .await
            .context("no result before the deadline")?
            .context("results subscription ended")?;
        let body = String::from_utf8_lossy(&got.payload).to_string();
        // A retried readiness ping echoes on this subject too.
        if !body.starts_with("conc:") {
            continue;
        }
        let peak = body
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .with_context(|| format!("unparseable result `{body}`"))?;
        peaks.push(peak);
    }
    Ok(peaks)
}

/// A core subscription bound to the `conc:` trigger.
///
/// The async variant, because only it declares `core-handler`: a
/// `core-subscriptions` key on a binding without that export subscribes nothing.
fn conc_interface(h: &Harness) -> WitInterface {
    nats_async_interface(&[
        ("servers", &h.nats_url),
        ("subject-allow", "trigger.>,test.>"),
        ("core-subscriptions", "trigger.conc"),
    ])
}

/// `maxConcurrency` reaches core deliveries: one warm instance takes several at
/// once rather than serving them in turn while its siblings fall back to stores
/// of their own.
///
/// The peak the fixture reports is the signal, not wall clock. A delivery the
/// warm set cannot take is served from a store of its own and runs in parallel
/// anyway, so both configurations drain the burst in about the same time — what
/// differs is *where* the calls ran, and so how much per-instance state they
/// could share.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn max_concurrency_overlaps_core_deliveries_on_one_instance() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request_with_limits(
        "wl-conc",
        conc_interface(&h),
        1,
        4,
    ))
    .await
    .context("failed to start the concurrent workload")?;

    let peaks = conc_probe(&h, 4).await?;
    assert!(
        peaks.iter().any(|p| *p > 1),
        "one instance should have taken more than one delivery at a time, saw {peaks:?}"
    );
    assert!(
        peaks.iter().all(|p| *p <= 4),
        "no instance may exceed max_concurrency of 4, saw {peaks:?}"
    );
    Ok(())
}

/// The control, and the default: `max_concurrency` of one means one call at a
/// time on an instance however hard it is driven. A component that only asked
/// for `poolSize` keeps the behaviour it had before this existed — which
/// matters, because a guest driving its own executor cannot survive a second
/// concurrent call entering it.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn without_max_concurrency_core_deliveries_do_not_overlap() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request_with_limits(
        "wl-serial",
        conc_interface(&h),
        1,
        1,
    ))
    .await
    .context("failed to start the serial workload")?;

    let peaks = conc_probe(&h, 4).await?;
    assert!(
        peaks.iter().all(|p| *p == 1),
        "no instance may serve two deliveries at once at max_concurrency 1, saw {peaks:?}"
    );
    Ok(())
}

/// Drives the fixture's `warm:` marker over JetStream and returns what the
/// guest reported for each run, in order.
///
/// JetStream rather than core, deliberately: a core trigger published before
/// the workload's SUB has reached the server is dropped silently, which made
/// the first delivery a race against machine load. A JetStream publish is
/// stored and delivered whenever the consumer attaches, so the trigger cannot
/// be lost — and the delivery counter the test asserts on stays exact.
async fn warm_probe(h: &Harness, runs: &[&str]) -> Result<Vec<String>> {
    let mut results = h.client.subscribe("test.results".to_string()).await?;
    let mut out = Vec::new();
    for run in runs {
        h.js.publish("test.orders.warm".to_string(), format!("warm:{run}").into())
            .await
            .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?
            .await
            .map_err(|e| anyhow::anyhow!("publish ack failed: {e}"))?;
        let got = timeout(Duration::from_secs(15), results.next())
            .await
            .context("no result before the deadline")?
            .context("results subscription ended")?;
        out.push(String::from_utf8_lossy(&got.payload).to_string());
        // The guest publishes its result from *inside* the handler, so the
        // result can arrive here before the host has parked the instance.
        // Give the park a moment, or the next delivery races it for a cold
        // store and the counter this test asserts on goes nondeterministic.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(out)
}

/// `poolSize` now applies to NATS deliveries: a component that opted in serves
/// consecutive messages from one instance, so what it built in linear memory
/// survives between them. The fixture counts deliveries in a `static`; only a
/// reused instance can ever report 2.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_pooled_component_keeps_state_across_deliveries() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request(
        "wl-warm",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
    ))
    .await
    .context("failed to start the pooled workload")?;

    let got = warm_probe(&h, &["a", "b", "c"]).await?;
    assert_eq!(
        got,
        vec!["warm:a:1", "warm:b:2", "warm:c:3"],
        "each delivery should have found the previous delivery's linear memory"
    );
    Ok(())
}

/// The control for the test above: a component that did not opt in keeps
/// nothing, exactly as before pooling existed on this path.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn an_ephemeral_component_starts_fresh_every_delivery() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    host.workload_start(workload_request_with_pool(
        "wl-cold",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            (
                "jetstream-subscriptions",
                &format!("{STREAM}:test.orders.>:all"),
            ),
        ]),
        0,
    ))
    .await
    .context("failed to start the ephemeral workload")?;

    let got = warm_probe(&h, &["a", "b"]).await?;
    assert_eq!(
        got,
        vec!["warm:a:1", "warm:b:1"],
        "an ephemeral component must never see a previous delivery's memory"
    );
    Ok(())
}

const SELECT_BUCKET: &str = "test-select";
/// More than `keys()`'s 1000-key page, and than two of the host's 1024-entry
/// `select` batches.
const SELECT_ITEMS: usize = 2500;

/// Drives the async fixture's select probe; `args` is
/// `<filter>:<values>:<tombstones>:<max>:<timeout-ms>:<delay-ms>`.
async fn select_probe(client: &async_nats::Client, tag: &str, args: &str) -> Result<String> {
    let mut results = client.subscribe("test.results".to_string()).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client
        .publish(
            "probe.select".to_string(),
            format!("select:{tag}:{SELECT_BUCKET}:{args}").into(),
        )
        .await?;
    client.flush().await?;
    wait_for_result(
        &mut results,
        &format!("select:{tag}:"),
        Duration::from_secs(30),
    )
    .await
    .with_context(|| format!("the fixture never reported select `{tag}`"))
}

/// `select` streams every live entry with its value, past the cap `keys()`
/// has, and its paired future says whether the drain completed.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_select_streams_entries_with_values() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;

    let kv =
        h.js.create_key_value(async_nats::jetstream::kv::Config {
            bucket: SELECT_BUCKET.to_string(),
            ..Default::default()
        })
        .await
        .map_err(|e| anyhow::anyhow!("failed to create select bucket: {e}"))?;

    // Values are `<key>=<generation>`; the fixture checks each against its key.
    let puts: Vec<_> = futures::stream::iter(0..SELECT_ITEMS)
        .map(|n| {
            let kv = kv.clone();
            async move {
                let key = format!("item.{n:04}");
                kv.put(&key, format!("{key}=1").into()).await
            }
        })
        .buffer_unordered(64)
        .collect()
        .await;
    for put in puts {
        put.map_err(|e| anyhow::anyhow!("seed put failed: {e}"))?;
    }
    for key in ["other.a", "other.b", "other.c"] {
        kv.put(key, format!("{key}=1").into())
            .await
            .map_err(|e| anyhow::anyhow!("seed put failed: {e}"))?;
    }
    // Last-per-subject must hand back the overwrite, and skip the delete
    // unless tombstones are asked for.
    kv.put("item.0000", "item.0000=2".into())
        .await
        .map_err(|e| anyhow::anyhow!("overwrite failed: {e}"))?;
    kv.delete("item.0001")
        .await
        .map_err(|e| anyhow::anyhow!("delete failed: {e}"))?;
    let live = SELECT_ITEMS - 1 + 3;

    host.workload_start(workload_request(
        "wl-kv-select",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>,probe.>"),
            ("stream-allow", STREAM),
            ("bucket-allow", SELECT_BUCKET),
            ("core-subscriptions", "probe.select"),
        ]),
    ))
    .await
    .context("failed to start workload")?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let all = select_probe(&h.client, "all", ">:1:0:0:0:0").await?;
    assert_eq!(
        all,
        format!("select:all:ok:count={live},deletes=0,empty=0,latest=1,bad=0"),
        "every live entry should arrive once, paired with its latest value"
    );

    let tombstones = select_probe(&h.client, "tombstones", "item.>:1:1:0:0:0").await?;
    assert_eq!(
        tombstones,
        format!("select:tombstones:ok:count={SELECT_ITEMS},deletes=1,empty=1,latest=1,bad=0"),
        "include-tombstones should add the deleted key, with no value"
    );

    let keys_only = select_probe(&h.client, "keys-only", "item.>:0:0:0:0:0").await?;
    let items = SELECT_ITEMS - 1;
    assert_eq!(
        keys_only,
        format!("select:keys-only:ok:count={items},deletes=0,empty={items},latest=0,bad=0"),
        "include-values=false should list every key with no value bytes"
    );

    let narrowed = select_probe(&h.client, "narrowed", "other.*:1:0:0:0:0").await?;
    assert_eq!(
        narrowed, "select:narrowed:ok:count=3,deletes=0,empty=0,latest=0,bad=0",
        "the filter should narrow the drain to its subjects"
    );

    let capped = select_probe(&h.client, "capped", ">:1:0:10:0:0").await?;
    assert!(
        capped.starts_with("select:capped:ok:count=10,"),
        "max-entries should end the drain cleanly at the caller's ceiling, got {capped:?}"
    );

    let none = select_probe(&h.client, "none", "missing.>:1:0:0:0:0").await?;
    assert_eq!(
        none, "select:none:ok:count=0,deletes=0,empty=0,latest=0,bad=0",
        "a filter matching nothing should complete empty rather than hang"
    );

    let invalid = select_probe(&h.client, "invalid", "item..x:1:0:0:0:0").await?;
    assert!(
        invalid.starts_with("select:invalid:refused:unexpected:"),
        "a malformed filter should be refused before any consumer exists, got {invalid:?}"
    );

    // The guest waits out the 50ms deadline before its first read.
    let deadline = select_probe(&h.client, "deadline", ">:1:0:0:50:500").await?;
    assert!(
        deadline.starts_with("select:deadline:err:timeout:"),
        "a lapsed timeout-ms must resolve the future with timeout, not ok, got {deadline:?}"
    );
    Ok(())
}

async fn api_probe(h: &Harness, spec: impl Into<String>) -> Result<String> {
    let response = timeout(
        Duration::from_secs(20),
        h.client.request("test.api", spec.into().into()),
    )
    .await??;
    Ok(String::from_utf8(response.payload.to_vec())?)
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn jetstream_message_operations_and_timestamps() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    let stream = h.js.get_stream(STREAM).await?;
    let created = stream.cached_info().created.unix_timestamp_nanos() as u64;
    let mut config = stream.cached_info().config.clone();
    let first =
        h.js.publish("test.orders.mine", "first".into())
            .await?
            .await?
            .sequence;
    let last =
        h.js.publish("test.orders.mine", "last".into())
            .await?
            .await?
            .sequence;
    let other =
        h.js.publish("other.secret", "secret".into())
            .await?
            .await?
            .sequence;
    let stored = stream.get_raw_message(last).await?;
    let stored_at = stored.time.unix_timestamp_nanos() as u64;

    let protected =
        h.js.create_stream(async_nats::jetstream::stream::Config {
            name: "PROTECTED".into(),
            subjects: vec!["test.protected".into()],
            deny_delete: true,
            deny_purge: true,
            ..Default::default()
        })
        .await?;
    let protected_seq =
        h.js.publish("test.protected", "protected".into())
            .await?
            .await?
            .sequence;
    let response = host
        .workload_start(workload_request(
            "wl-js-api",
            nats_async_interface(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("stream-allow", "TESTS,PROTECTED"),
                ("stream-delete-allow", "TESTS,PROTECTED"),
                ("core-subscriptions", "test.api"),
                ("jetstream-subscriptions", "TESTS:test.orders.push:all"),
            ]),
        ))
        .await?;
    anyhow::ensure!(
        response.workload_status.workload_state != WorkloadState::Error,
        "{:?}",
        response.workload_status
    );
    tokio::time::sleep(Duration::from_millis(300)).await;

    let expected = format!("test.orders.mine:{last}:{stored_at}:last");
    assert_eq!(
        api_probe(&h, format!("js-api:last:{STREAM}:test.orders.mine")).await?,
        expected
    );
    config.allow_direct = true;
    h.js.update_stream(config).await?;
    assert_eq!(
        api_probe(&h, format!("js-api:at:{STREAM}:{last}")).await?,
        expected
    );
    assert_eq!(
        api_probe(&h, format!("js-api:created:{STREAM}")).await?,
        created.to_string()
    );
    assert!(
        api_probe(&h, format!("js-api:last:{STREAM}:test.orders.absent"))
            .await?
            .starts_with("not-found:")
    );
    assert!(
        api_probe(&h, format!("js-api:at:{STREAM}:{other}"))
            .await?
            .starts_with(&format!("denied:not-granted:message#{other}:"))
    );
    assert!(
        api_probe(&h, format!("js-api:delete:{STREAM}:{other}"))
            .await?
            .starts_with(&format!("denied:not-granted:message#{other}:"))
    );
    assert!(stream.get_raw_message(other).await.is_ok());
    for subject in ["test.orders.*", "$KV.secrets.key", "runtime.host.events"] {
        assert!(
            api_probe(&h, format!("js-api:last:{STREAM}:{subject}"))
                .await?
                .starts_with("denied:")
        );
    }
    for pattern in [
        ">",
        "*.orders.>",
        "$KV.>",
        "runtime.host.>",
        "",
        "test.orders.foo*",
        "test.orders. bad",
    ] {
        assert!(
            api_probe(&h, format!("js-api:purge:{STREAM}:{pattern}"))
                .await?
                .starts_with("denied:"),
            "{pattern}"
        );
    }
    assert_eq!(
        api_probe(&h, format!("js-api:purge:{STREAM}:test.orders.mine:1")).await?,
        "1"
    );
    assert!(stream.get_raw_message(first).await.is_err());
    assert!(stream.get_raw_message(last).await.is_ok());
    assert_eq!(
        api_probe(&h, format!("js-api:delete:{STREAM}:{last}")).await?,
        "ok"
    );
    assert!(
        api_probe(&h, format!("js-api:delete:{STREAM}:{last}"))
            .await?
            .starts_with("not-found:")
    );
    assert!(
        api_probe(&h, format!("js-api:at:{STREAM}:{last}"))
            .await?
            .starts_with("not-found:")
    );

    for spec in [
        format!("js-api:delete:PROTECTED:{protected_seq}"),
        "js-api:purge:PROTECTED:test.protected".into(),
    ] {
        assert!(api_probe(&h, spec).await?.starts_with("jetstream:"));
    }
    assert!(protected.get_raw_message(protected_seq).await.is_ok());
    for subject in ["test.orders.removable.a", "test.orders.removable.b"] {
        h.js.publish(subject, "remove".into()).await?.await?;
    }
    assert_eq!(
        api_probe(&h, format!("js-api:purge:{STREAM}:test.orders.removable.*")).await?,
        "2"
    );
    assert!(stream.get_raw_message(other).await.is_ok());

    let seq =
        h.js.publish("test.orders.pull", "clock".into())
            .await?
            .await?
            .sequence;
    let time = stream
        .get_raw_message(seq)
        .await?
        .time
        .unix_timestamp_nanos() as u64;
    stream
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            durable_name: Some("clock".into()),
            filter_subject: "test.orders.pull".into(),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        api_probe(&h, format!("js-api:pull-time:{STREAM}:clock")).await?,
        format!("{seq}:{time}")
    );
    let mut results = h.client.subscribe("test.results").await?;
    h.client.flush().await?;
    let push_seq =
        h.js.publish("test.orders.push", "stored-time:push".into())
            .await?
            .await?
            .sequence;
    let push_time = stream
        .get_raw_message(push_seq)
        .await?
        .time
        .unix_timestamp_nanos() as u64;
    let result = timeout(Duration::from_secs(10), results.next())
        .await?
        .context("missing push timestamp")?;
    assert_eq!(
        String::from_utf8(result.payload.to_vec())?,
        format!("stored-time:push:{push_seq}:{push_time}")
    );
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-js-api".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn timestamped_reads_preserve_bucket_grants() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    let store = h.js.get_key_value(COUNTS_BUCKET).await?;
    let allowed = store.put("allowed", "visible".into()).await?;
    let hidden = store.put("hidden", "secret".into()).await?;
    let stored = store.stream.get_raw_message(allowed).await?;
    let stream = &store.stream_name;
    let subject = format!("$KV.{COUNTS_BUCKET}.allowed");
    let expected = format!(
        "{subject}:{allowed}:{}:visible",
        stored.time.unix_timestamp_nanos()
    );
    let private =
        h.js.create_key_value(async_nats::jetstream::kv::Config {
            bucket: "private-counts".into(),
            ..Default::default()
        })
        .await?;
    let private_revision = private.put("key", "private".into()).await?;

    let response = host
        .workload_start(workload_request(
            "wl-bucket-reads",
            nats_async_interface(&[
                ("servers", &h.nats_url),
                (
                    "subject-allow",
                    "test.api,$KV.test-counts.allowed,$KV.private-counts.>",
                ),
                ("bucket-allow", COUNTS_BUCKET),
                // Broad stream grants cannot bypass the separate bucket grant or
                // enable destructive stream calls on a bucket's backing stream.
                ("stream-allow", ">"),
                ("stream-delete-allow", ">"),
                ("core-subscriptions", "test.api"),
            ]),
        ))
        .await?;
    anyhow::ensure!(
        response.workload_status.workload_state != WorkloadState::Error,
        "{:?}",
        response.workload_status
    );
    tokio::time::sleep(Duration::from_millis(300)).await;

    for spec in [
        format!("js-api:last:{stream}:{subject}"),
        format!("js-api:at:{stream}:{allowed}"),
    ] {
        assert_eq!(api_probe(&h, spec).await?, expected);
    }
    // Knowing a sequence must not expose the name of a denied subject.
    assert_eq!(
        api_probe(&h, format!("js-api:at:{stream}:{hidden}")).await?,
        format!("denied:not-granted:message#{hidden}:{stream}")
    );
    for subject in [
        "$KV.test-counts.hidden",
        "$KV.test-counts.*",
        "$KV.test-counts.>",
        "$KV.test-counts.allow*",
        "$KV.test-counts. allowed",
    ] {
        assert!(
            api_probe(&h, format!("js-api:last:{stream}:{subject}"))
                .await?
                .starts_with("denied:")
        );
    }
    for spec in [
        "js-api:last:KV_private-counts:$KV.private-counts.key".to_string(),
        format!("js-api:at:KV_private-counts:{private_revision}"),
    ] {
        assert_eq!(
            api_probe(&h, spec).await?,
            "denied:reserved:stream:KV_private-counts"
        );
    }
    for spec in [
        format!("js-api:purge:{stream}:{subject}"),
        format!("js-api:delete:{stream}:{allowed}"),
    ] {
        assert_eq!(
            api_probe(&h, spec).await?,
            format!("denied:reserved:stream:{stream}")
        );
    }
    assert!(store.stream.get_raw_message(allowed).await.is_ok());
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-bucket-reads".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn destructive_stream_calls_require_a_host_owned_ceiling() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(declared(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("stream-allow", STREAM),
            ])),
    )
    .await?;
    let message = expect_refused(
        &host,
        workload_request(
            "wl-escalate-delete",
            nats_async_interface(&[
                ("stream-delete-allow", STREAM),
                ("core-subscriptions", "test.api"),
            ]),
        ),
    )
    .await?;
    assert!(message.contains("stream-delete-allow"), "{message}");

    let seq =
        h.js.publish("test.orders.mine", "keep".into())
            .await?
            .await?
            .sequence;
    host.workload_start(workload_request(
        "wl-no-delete",
        nats_async_interface(&[("core-subscriptions", "test.api")]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    for spec in [
        format!("js-api:delete:{STREAM}:{seq}"),
        format!("js-api:purge:{STREAM}:test.orders.mine"),
    ] {
        assert_eq!(
            api_probe(&h, spec).await?,
            format!("denied:not-granted:stream:{STREAM}")
        );
    }
    assert!(
        h.js.get_stream(STREAM)
            .await?
            .get_raw_message(seq)
            .await
            .is_ok()
    );
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-no-delete".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_bucket_lifecycle_from_a_guest() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(declared(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("bucket-allow", "guest-made,guest-readonly,guest-kept"),
                ("bucket-create-allow", "guest-made,guest-kept"),
                ("bucket-delete-allow", "guest-made"),
                ("bucket-max-bytes", "1048576"),
                ("bucket-storage-allow", "memory"),
            ])),
    )
    .await?;
    // A manifest may not widen the host's create grant.
    let message = expect_refused(
        &host,
        workload_request(
            "wl-kv-admin-widen",
            nats_async_interface(&[
                ("bucket-create-allow", "guest-made,guest-readonly"),
                ("core-subscriptions", "test.api"),
            ]),
        ),
    )
    .await?;
    assert!(
        message.contains("`bucket-create-allow: guest-made,guest-readonly` is not within"),
        "{message}"
    );

    h.js.create_key_value(async_nats::jetstream::kv::Config {
        bucket: "guest-readonly".into(),
        ..Default::default()
    })
    .await?;
    host.workload_start(workload_request(
        "wl-kv-admin",
        nats_async_interface(&[("core-subscriptions", "test.api")]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Outside `bucket-create-allow`, and over `bucket-max-bytes`.
    assert_eq!(
        api_probe(&h, "kv-admin:create:guest-readonly:0:-").await?,
        "denied:not-granted:bucket:guest-readonly"
    );
    assert!(
        api_probe(&h, "kv-admin:create:guest-made:2097152:-")
            .await?
            .starts_with("limit-exceeded:")
    );

    // Created with a marker TTL and written through the returned handle; the
    // probe's 1s lease would fail on a bucket without message TTLs.
    assert_eq!(
        api_probe(&h, "kv-admin:create:guest-made:0:1500").await?,
        "created"
    );
    let made = h.js.get_key_value("guest-made").await?;
    assert_eq!(made.get("k").await?, Some(bytes::Bytes::from_static(b"v")));
    let info = made.stream.cached_info().config.clone();
    assert!(info.allow_message_ttl);
    assert_eq!(info.subject_delete_marker_ttl, Some(Duration::from_secs(2)));
    assert_eq!(info.max_bytes, 1_048_576);
    assert_eq!(
        api_probe(&h, "kv-admin:config:guest-made").await?,
        "history=3,max-bytes=1048576,marker=2000,storage=memory"
    );

    // Idempotent on the same config; a different one is refused, untouched.
    assert_eq!(
        api_probe(&h, "kv-admin:create:guest-made:0:1500").await?,
        "created"
    );
    assert_eq!(
        api_probe(&h, "kv-admin:create:guest-made:4096:1500").await?,
        "conflict:history=3,max-bytes=1048576,marker=2000,storage=memory"
    );

    // Create without delete: `guest-kept` stays.
    assert_eq!(
        api_probe(&h, "kv-admin:create:guest-kept:4096:-").await?,
        "created"
    );
    assert_eq!(
        api_probe(&h, "kv-admin:delete:guest-kept").await?,
        "denied:not-granted:bucket:guest-kept"
    );
    assert!(h.js.get_key_value("guest-kept").await.is_ok());

    assert_eq!(api_probe(&h, "kv-admin:delete:guest-made").await?, "ok");
    assert!(h.js.get_key_value("guest-made").await.is_err());
    assert!(
        api_probe(&h, "kv-admin:delete:guest-made")
            .await?
            .starts_with("not-found:")
    );
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-kv-admin".into(),
    })
    .await?;
    Ok(())
}

/// Three JetStream nodes on one Docker network, reachable from the test
/// through the first. `--no_advertise` keeps clients off the other nodes'
/// container addresses.
async fn start_nats_cluster() -> Result<(String, Vec<ContainerAsync<GenericImage>>)> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init()
        .ok();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let network = format!("kvr-{id}");
    let names: Vec<String> = (1..=3).map(|n| format!("kvr-{id}-n{n}")).collect();
    let routes = names
        .iter()
        .map(|n| format!("nats://{n}:6222"))
        .collect::<Vec<_>>()
        .join(",");
    let mut nodes = Vec::new();
    for name in &names {
        nodes.push(
            GenericImage::new("nats", "2.12.15-alpine")
                .with_exposed_port(4222.tcp())
                .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
                .with_network(network.clone())
                .with_container_name(name.clone())
                .with_cmd([
                    "-js",
                    "--server_name",
                    name,
                    "--cluster_name",
                    "kvr",
                    "--cluster",
                    "nats://0.0.0.0:6222",
                    "--routes",
                    &routes,
                    "--no_advertise",
                ])
                .start()
                .await
                .map_err(|e| anyhow::anyhow!("failed to start NATS node {name}: {e}"))?,
        );
    }
    let port = nodes
        .first()
        .context("the cluster has nodes")?
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get NATS port: {e}"))?;
    Ok((format!("nats://127.0.0.1:{port}"), nodes))
}

/// The operator's `bucket-replicas` gives a guest-created bucket that many
/// copies across the cluster.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_buckets_take_the_hosts_replica_count() -> Result<()> {
    let (nats_url, _nodes) = start_nats_cluster().await?;
    let client = connect_with_retry(&nats_url, Duration::from_secs(30)).await?;
    let js = async_nats::jetstream::new(client.clone());
    // The JetStream API answers once the cluster has elected a meta leader.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while js.query_account().await.is_err() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the JetStream cluster never elected a leader"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // One host per `bucket-replicas` value the operator declares.
    let start = |replicas: &'static str| {
        let nats_url = nats_url.clone();
        async move {
            let host = start_host_with(
                PluginBindingSet::new(PLUGIN_NATS_ID)
                    .with_workload_config(WorkloadConfigPolicy::Deny)
                    .with_base(declared(&[
                        ("servers", &nats_url),
                        ("subject-allow", "test.>"),
                        ("bucket-allow", "replicated"),
                        ("bucket-create-allow", "replicated"),
                        ("bucket-max-bytes", "unlimited"),
                        ("bucket-storage-allow", "memory"),
                        ("bucket-replicas", replicas),
                    ])),
            )
            .await?;
            host.workload_start(workload_request(
                "wl-kv-replicas",
                nats_async_interface(&[("core-subscriptions", "test.api")]),
            ))
            .await?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            anyhow::Ok(host)
        }
    };
    let stop = |host| async move {
        HostApi::workload_stop(
            &host,
            wash_runtime::types::WorkloadStopRequest {
                workload_id: "wl-kv-replicas".into(),
            },
        )
        .await
    };
    let probe = |spec: &'static str| {
        let client = client.clone();
        async move {
            let reply = timeout(
                Duration::from_secs(20),
                client.request("test.api", spec.into()),
            )
            .await??;
            anyhow::Ok(String::from_utf8(reply.payload.to_vec())?)
        }
    };

    let host = start("3").await?;
    assert_eq!(probe("kv-admin:create:replicated:0:-").await?, "created");
    let mut stream = js.get_key_value("replicated").await?.stream;
    let info = stream.info().await?;
    assert_eq!(info.config.num_replicas, 3);
    // The leader plus two followers, each on its own node.
    let cluster = info
        .cluster
        .clone()
        .context("a clustered stream reports its peers")?;
    assert_eq!(cluster.replicas.len(), 2, "{cluster:?}");
    assert_eq!(probe("kv-admin:create:replicated:0:-").await?, "created");
    stop(host).await?;

    // The operator lowers `bucket-replicas`: a workload's startup create
    // still opens the bucket, which keeps the three copies it was made with.
    let host = start("1").await?;
    assert_eq!(probe("kv-admin:create:replicated:0:-").await?, "created");
    assert_eq!(stream.info().await?.config.num_replicas, 3);
    stop(host).await?;
    Ok(())
}

/// `kv-admin` under a label, with no plain binding at all. Its `bucket`
/// resource is the plain `kv` interface's, so that has to link anyway.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_under_a_label_creates_and_writes_without_a_plain_binding() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    let mut request = bridge_workload_request(
        "wl-tenant",
        vec![named_nats_interface(
            "tenant",
            &["types", "kv-admin", "core-handler"],
            &[
                ("servers", &h.nats_url),
                ("subject-allow", "tenant.create"),
                ("bucket-allow", "tenant-made"),
                ("bucket-create-allow", "tenant-made"),
                ("bucket-max-bytes", "1048576"),
                ("bucket-storage-allow", "memory"),
                ("core-subscriptions", "tenant.create"),
            ],
        )],
    );
    request
        .workload
        .components
        .first_mut()
        .context("the request has a component")?
        .bytes = bytes::Bytes::from_static(NATS_KV_ADMIN_LABELED_WASM);
    let response = host.workload_start(request).await?;
    anyhow::ensure!(
        response.workload_status.workload_state != WorkloadState::Error,
        "the labeled kv-admin workload failed to start: {}",
        response.workload_status.message
    );

    assert_eq!(
        trigger_until_status(&h, "tenant.create", "tenant-made", "tenant-made").await?,
        Some(bytes::Bytes::from_static(b"created"))
    );
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-tenant".into(),
    })
    .await?;
    Ok(())
}

/// Publishes `body` to `subject` until `bucket` holds a `status` key, since
/// core NATS drops a message published before the subscription attaches.
async fn trigger_until_status(
    h: &Harness,
    subject: &str,
    body: &str,
    bucket: &str,
) -> Result<Option<bytes::Bytes>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        h.client
            .publish(subject.to_string(), body.to_string().into())
            .await?;
        h.client.flush().await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(kv) = h.js.get_key_value(bucket).await
            && let Some(status) = kv.get("status").await?
        {
            return Ok(Some(status));
        }
        if tokio::time::Instant::now() > deadline {
            return Ok(None);
        }
    }
}

/// Labeled kv-admin under `workloadConfig: deny`: the label gets the grant the
/// operator declared for it, a manifest may only narrow it, and the narrowed
/// size is what a create takes.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_under_a_label_is_held_to_the_labels_declared_grant() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host_with(
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_binding(
                "tenant",
                declared(&[
                    ("servers", &h.nats_url),
                    ("subject-allow", "tenant.create"),
                    ("bucket-allow", "tenant-made,tenant-other"),
                    ("bucket-create-allow", "tenant-made"),
                    ("bucket-max-bytes", "1048576"),
                    ("bucket-storage-allow", "memory"),
                ]),
            ),
    )
    .await?;
    let request = |id: &str, config: &[(&str, &str)]| -> Result<WorkloadStartRequest> {
        let mut request = bridge_workload_request(
            id,
            vec![named_nats_interface(
                "tenant",
                &["types", "kv-admin", "core-handler"],
                config,
            )],
        );
        request
            .workload
            .components
            .first_mut()
            .context("the request has a component")?
            .bytes = bytes::Bytes::from_static(NATS_KV_ADMIN_LABELED_WASM);
        Ok(request)
    };

    // The label's create grant may not be widened from the manifest.
    let message = expect_refused(
        &host,
        request(
            "wl-tenant-widen",
            &[
                ("bucket-create-allow", "tenant-made,tenant-other"),
                ("core-subscriptions", "tenant.create"),
            ],
        )?,
    )
    .await?;
    assert!(
        message.contains("`bucket-create-allow: tenant-made,tenant-other` is not within"),
        "{message}"
    );

    // Narrowing the size is allowed, and a `max-bytes: 0` create takes it.
    let response = host
        .workload_start(request(
            "wl-tenant",
            &[
                ("bucket-max-bytes", "524288"),
                ("core-subscriptions", "tenant.create"),
            ],
        )?)
        .await?;
    anyhow::ensure!(
        response.workload_status.workload_state != WorkloadState::Error,
        "the labeled kv-admin workload failed to start: {}",
        response.workload_status.message
    );

    // `tenant-other` is readable but not creatable under this label.
    h.client
        .publish("tenant.create", "tenant-other".into())
        .await?;
    assert_eq!(
        trigger_until_status(&h, "tenant.create", "tenant-made", "tenant-made").await?,
        Some(bytes::Bytes::from_static(b"created"))
    );
    assert!(h.js.get_key_value("tenant-other").await.is_err());
    let made = h.js.get_key_value("tenant-made").await?;
    assert_eq!(made.stream.cached_info().config.max_bytes, 524_288);

    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-tenant".into(),
    })
    .await?;
    Ok(())
}

/// `bucket-create-allow: *` is bounded by the JetStream account: a binding to
/// an account without limits is refused at bind, and in a bounded account the
/// server refuses the create past its stream limit as `limit-exceeded`.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_any_name_creation_is_bounded_by_the_account() -> Result<()> {
    let h = start_nats_with_accounts().await?;
    let host = start_host().await?;
    let grant = |user: &'static str| {
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("username", user),
            ("password", user),
            ("subject-allow", "test.>"),
            ("bucket-allow", "*"),
            ("bucket-create-allow", "*"),
            ("bucket-max-bytes", "1048576"),
            ("bucket-storage-allow", "memory"),
            ("core-subscriptions", "test.api"),
        ])
    };

    let message = expect_refused(&host, workload_request("wl-any-open", grant("open"))).await?;
    assert!(
        message.contains("no max streams, max memory storage limit"),
        "{message}"
    );

    host.workload_start(workload_request("wl-any-bounded", grant("bounded")))
        .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Any name, up to the account's two streams.
    for name in ["dyn-a", "dyn-b"] {
        assert_eq!(
            api_probe(&h, format!("kv-admin:create:{name}:0:-")).await?,
            "created",
            "{name}"
        );
    }
    let refused = api_probe(&h, "kv-admin:create:dyn-c:0:-").await?;
    assert!(refused.starts_with("limit-exceeded:"), "{refused}");
    assert!(h.js.get_key_value("dyn-c").await.is_err());
    h.js.get_key_value("dyn-a")
        .await?
        .put("sentinel", "kept".into())
        .await?;
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-any-bounded".into(),
    })
    .await?;

    // A restart can ensure its existing bucket even with no free stream slots.
    host.workload_start(workload_request("wl-any-restarted", grant("bounded")))
        .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(api_probe(&h, "kv-admin:create:dyn-a:0:-").await?, "created");
    let before =
        h.js.get_key_value("dyn-a")
            .await?
            .stream
            .cached_info()
            .config
            .clone();
    assert!(
        api_probe(&h, "kv-admin:create:dyn-a:4096:-")
            .await?
            .starts_with("conflict:")
    );
    let after =
        h.js.get_key_value("dyn-a")
            .await?
            .stream
            .cached_info()
            .config
            .clone();
    assert_eq!(before.max_bytes, after.max_bytes);
    assert_eq!(before.num_replicas, after.num_replicas);
    assert_eq!(
        h.js.get_key_value("dyn-a").await?.get("sentinel").await?,
        Some(bytes::Bytes::from_static(b"kept"))
    );
    assert_eq!(h.js.query_account().await?.streams, 2);
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-any-restarted".into(),
    })
    .await?;
    Ok(())
}

/// Two hosts share the broker's account quota, including non-KV streams.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_two_hosts_share_an_account_budget() -> Result<()> {
    let h = start_nats_with_accounts().await?;
    h.js.create_stream(async_nats::jetstream::stream::Config {
        name: "unrelated".into(),
        subjects: vec!["other.events".into()],
        max_bytes: 1048576,
        ..Default::default()
    })
    .await?;
    let left = start_host().await?;
    let right = start_host().await?;
    for (host, id, subject) in [
        (&left, "wl-left", "test.left"),
        (&right, "wl-right", "test.right"),
    ] {
        let response = host
            .workload_start(workload_request(
                id,
                nats_async_interface(&[
                    ("servers", &h.nats_url),
                    ("username", "bounded"),
                    ("password", "bounded"),
                    ("subject-allow", subject),
                    ("bucket-allow", "*"),
                    ("bucket-create-allow", "*"),
                    ("bucket-max-bytes", "1048576"),
                    ("bucket-storage-allow", "memory"),
                    ("core-subscriptions", subject),
                ]),
            ))
            .await?;
        anyhow::ensure!(
            response.workload_status.workload_state != WorkloadState::Error,
            "{id} failed to start: {}",
            response.workload_status.message
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let created = timeout(
        Duration::from_secs(20),
        h.client
            .request("test.left", "kv-admin:create:existing:0:-".into()),
    )
    .await??;
    assert_eq!(created.payload.as_ref(), b"created");
    // Both hosts bound before the quota filled. Neither has its own allowance
    // or reserved slot; each new create sees the account's current limits.
    let (left_result, right_result) = timeout(Duration::from_secs(20), async {
        tokio::try_join!(
            h.client
                .request("test.left", "kv-admin:create:left:0:-".into()),
            h.client
                .request("test.right", "kv-admin:create:right:0:-".into()),
        )
    })
    .await??;
    let results = [
        String::from_utf8(left_result.payload.to_vec())?,
        String::from_utf8(right_result.payload.to_vec())?,
    ];
    assert!(
        results.iter().all(|r| r.starts_with("limit-exceeded:")),
        "{results:?}"
    );
    assert_eq!(h.js.query_account().await?.streams, 2);
    for (host, id) in [(&left, "wl-left"), (&right, "wl-right")] {
        host.workload_stop(wash_runtime::types::WorkloadStopRequest {
            workload_id: id.into(),
        })
        .await?;
    }
    Ok(())
}

/// The operator's `*` needs a bounded account even when the workload narrows
/// it: otherwise redeploying with new names would create buckets without
/// limit.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_a_narrowed_operator_wildcard_still_needs_a_bounded_account() -> Result<()> {
    let h = start_nats_with_accounts().await?;
    let operator = |user: &str| {
        PluginBindingSet::new(PLUGIN_NATS_ID)
            .with_workload_config(WorkloadConfigPolicy::Deny)
            .with_base(declared(&[
                ("servers", &h.nats_url),
                ("username", user),
                ("password", user),
                ("subject-allow", "test.>"),
                ("bucket-allow", "*"),
                ("bucket-create-allow", "*"),
                ("bucket-max-bytes", "1048576"),
                ("bucket-storage-allow", "memory"),
            ]))
    };
    let manifest = |create: Option<&'static str>| {
        let mut config = vec![("core-subscriptions", "test.api")];
        config.extend(create.map(|c| ("bucket-create-allow", c)));
        nats_async_interface(&config)
    };

    let open = start_host_with(operator("open")).await?;
    for (id, create) in [("wl-open-inherit", None), ("wl-open-narrow", Some("dyn-a"))] {
        let message = expect_refused(&open, workload_request(id, manifest(create))).await?;
        assert!(message.contains("no max streams"), "{create:?}: {message}");
    }
    // An undeclared label is served the operator's base `*` too.
    let mut labeled = bridge_workload_request(
        "wl-open-label",
        vec![named_nats_interface(
            "tenant",
            &["types", "kv-admin", "core-handler"],
            &[
                ("bucket-create-allow", "tenant-made"),
                ("core-subscriptions", "test.create"),
            ],
        )],
    );
    labeled
        .workload
        .components
        .first_mut()
        .context("the request has a component")?
        .bytes = bytes::Bytes::from_static(NATS_KV_ADMIN_LABELED_WASM);
    let message = expect_refused(&open, labeled).await?;
    assert!(message.contains("no max streams"), "labeled: {message}");

    let bounded = start_host_with(operator("bounded")).await?;
    bounded
        .workload_start(workload_request("wl-bounded", manifest(Some("dyn-a"))))
        .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let probe = |spec: &'static str| {
        let client = h.client.clone();
        async move {
            let response = timeout(
                Duration::from_secs(20),
                client.request("test.api", spec.into()),
            )
            .await??;
            anyhow::Ok(String::from_utf8(response.payload.to_vec())?)
        }
    };
    assert_eq!(probe("kv-admin:create:dyn-a:0:-").await?, "created");
    // The narrowed grant holds.
    assert!(
        probe("kv-admin:create:dyn-b:0:-")
            .await?
            .starts_with("denied:not-granted:bucket:dyn-b")
    );
    Ok(())
}

/// A bucket over the account's per-stream byte limit is refused by the
/// server as `limit-exceeded`.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_a_bucket_over_the_accounts_per_stream_limit_is_limit_exceeded() -> Result<()> {
    let h = start_nats_with_accounts().await?;
    let host = start_host().await?;
    let client =
        async_nats::ConnectOptions::with_user_and_password("perstream".into(), "perstream".into())
            .connect(&h.nats_url)
            .await?;
    host.workload_start(workload_request(
        "wl-perstream",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("username", "perstream"),
            ("password", "perstream"),
            ("subject-allow", "test.>"),
            ("bucket-allow", "big"),
            ("bucket-create-allow", "big"),
            ("bucket-max-bytes", "1048576"),
            ("bucket-storage-allow", "memory"),
            ("core-subscriptions", "test.api"),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // `max-bytes: 0` takes the 1 MiB ceiling, over the 64 KiB per stream.
    let response = timeout(
        Duration::from_secs(20),
        client.request("test.api", "kv-admin:create:big:0:-".into()),
    )
    .await??;
    let refused = String::from_utf8(response.payload.to_vec())?;
    assert!(refused.starts_with("limit-exceeded:"), "{refused}");
    Ok(())
}

/// A component built against the published `wasmcloud:nats@0.1.3` still links
/// and runs on this host, and its errors (`key-not-found`, `denied`) arrive as
/// the cases it was compiled with.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_component_built_against_0_1_3_still_runs() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    h.js.create_key_value(async_nats::jetstream::kv::Config {
        bucket: "legacy".into(),
        ..Default::default()
    })
    .await?;
    let mut interface = nats_interface(&[
        ("servers", &h.nats_url),
        ("subject-allow", "legacy.check"),
        ("bucket-allow", "legacy"),
        ("core-subscriptions", "legacy.check"),
    ]);
    interface.interfaces = ["types", "kv", "core-handler"]
        .into_iter()
        .map(str::to_string)
        .collect();
    interface.version = Some(semver::Version::new(0, 1, 3));
    let mut request = bridge_workload_request("wl-legacy", vec![interface]);
    request
        .workload
        .components
        .first_mut()
        .context("the request has a component")?
        .bytes = bytes::Bytes::from_static(NATS_LEGACY_V013_WASM);
    let response = host.workload_start(request).await?;
    anyhow::ensure!(
        response.workload_status.workload_state != WorkloadState::Error,
        "the 0.1.3 component failed to start: {}",
        response.workload_status.message
    );

    assert_eq!(
        trigger_until_status(&h, "legacy.check", "legacy", "legacy").await?,
        Some(bytes::Bytes::from_static(
            b"key-not-found|denied:legacy-denied"
        ))
    );
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-legacy".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_ttl_and_conditional_delete() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    let store = h.js.get_key_value(COUNTS_BUCKET).await?;
    h.js.create_key_value(async_nats::jetstream::kv::Config {
        bucket: "no-ttl".into(),
        ..Default::default()
    })
    .await?;
    let mut config = store.stream.cached_info().config.clone();
    config.allow_message_ttl = true;
    h.js.update_stream(config).await?;
    let old = store.create("lock", "old".into()).await?;
    let current = store.update("lock", "new".into(), old).await?;
    host.workload_start(workload_request(
        "wl-kv-api",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("bucket-allow", "test-counts,no-ttl"),
            ("core-subscriptions", "test.api"),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        api_probe(
            &h,
            format!("kv-api:delete-by-revision:{COUNTS_BUCKET}:lock:{old}")
        )
        .await?,
        format!("revision-mismatch:{current}")
    );
    // Zero is refused before it reaches the server: there it would match an
    // absent key and tombstone one that was never written.
    for key in ["lock", "never-written"] {
        assert!(
            api_probe(
                &h,
                format!("kv-api:delete-by-revision:{COUNTS_BUCKET}:{key}:0")
            )
            .await?
            .starts_with("jetstream:")
        );
    }
    assert!(store.entry("never-written").await?.is_none());
    assert_eq!(
        store.get("lock").await?,
        Some(bytes::Bytes::from_static(b"new"))
    );
    assert_eq!(
        api_probe(
            &h,
            format!("kv-api:delete-by-revision:{COUNTS_BUCKET}:lock:{current}")
        )
        .await?,
        "ok"
    );
    assert_eq!(store.get("lock").await?, None);
    for key in ["fresh", "lock"] {
        // Cover both a fresh key and recreation over a tombstone. Sending
        // 1999ms unchanged would let NATS truncate the lease to one second.
        let revision: u64 = api_probe(&h, format!("kv-api:ttl:{COUNTS_BUCKET}:{key}:1999"))
            .await?
            .parse()?;
        let message = store.stream.get_raw_message(revision).await?;
        assert_eq!(message.headers.get("Nats-TTL").unwrap().as_str(), "2s");
        assert_eq!(
            store.get(key).await?,
            Some(bytes::Bytes::from_static(b"lease"))
        );
        assert!(
            api_probe(&h, format!("kv-api:ttl:{COUNTS_BUCKET}:{key}:2000"))
                .await?
                .starts_with("jetstream:")
        );
    }
    assert!(
        api_probe(&h, "kv-api:ttl:no-ttl:lock:2000")
            .await?
            .starts_with("jetstream:")
    );
    for key in ["$JS.API", "*", ">", ".bad", "bad.", "bad key"] {
        assert!(
            api_probe(&h, format!("kv-api:ttl:{COUNTS_BUCKET}:{key}:2000"))
                .await?
                .starts_with("jetstream:")
        );
    }
    for ttl in [0, 999, u64::MAX] {
        assert!(
            api_probe(&h, format!("kv-api:ttl:{COUNTS_BUCKET}:invalid:{ttl}"))
                .await?
                .starts_with("jetstream:")
        );
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(store.get("fresh").await?, None);
    assert_eq!(store.get("lock").await?, None);
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-kv-api".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn filtered_purge_refuses_servers_with_unsafe_purge_replay() -> Result<()> {
    let h = start_nats_version("2.9.17-alpine", false).await?;
    let host = start_host().await?;
    let seq =
        h.js.publish("test.orders.mine", "keep".into())
            .await?
            .await?
            .sequence;
    host.workload_start(workload_request(
        "wl-old-purge",
        nats_async_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("stream-allow", STREAM),
            ("stream-delete-allow", STREAM),
            ("core-subscriptions", "test.api"),
        ]),
    ))
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        api_probe(&h, format!("js-api:purge:{STREAM}:test.orders.mine"))
            .await?
            .starts_with("unsupported-by-server:")
    );
    assert!(
        h.js.get_stream(STREAM)
            .await?
            .get_raw_message(seq)
            .await
            .is_ok()
    );
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-old-purge".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn kv_admin_create_refuses_servers_without_support() -> Result<()> {
    // 2.9 cannot create a bucket at all; 2.10 can, but without marker TTLs.
    for (version, plain) in [("2.9.17-alpine", false), ("2.10.29-alpine", true)] {
        let h = start_nats_version(version, false).await?;
        let host = start_host().await?;
        host.workload_start(workload_request(
            "wl-old-kv-admin",
            nats_async_interface(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("bucket-allow", "old-ttl,old-plain"),
                ("bucket-create-allow", "old-ttl,old-plain"),
                ("bucket-max-bytes", "1048576"),
                ("bucket-storage-allow", "memory"),
                ("core-subscriptions", "test.api"),
            ]),
        ))
        .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let marker = api_probe(&h, "kv-admin:create:old-ttl:0:1500").await?;
        assert!(
            marker.starts_with("unsupported-by-server:"),
            "{version}: {marker}"
        );
        assert!(h.js.get_key_value("old-ttl").await.is_err(), "{version}");
        let created = api_probe(&h, "kv-admin:create:old-plain:0:-").await?;
        if plain {
            assert_eq!(created, "created", "{version}");
        } else {
            assert!(
                created.starts_with("unsupported-by-server:"),
                "{version}: {created}"
            );
        }
        host.workload_stop(wash_runtime::types::WorkloadStopRequest {
            workload_id: "wl-old-kv-admin".into(),
        })
        .await?;
    }
    Ok(())
}

/// A binding that serves the fixture's KV handler.
fn kv_watch_interface(config: &[(&str, &str)]) -> WitInterface {
    WitInterface {
        interfaces: ["types", "core", "kv", "kv-handler"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ..nats_interface(config)
    }
}

/// Writes `key` until its watch reports it, since a fresh watch only sees what
/// is written after it attaches.
async fn put_until_reported(
    bucket: &async_nats::jetstream::kv::Store,
    sub: &mut async_nats::Subscriber,
    key: &str,
    budget: Duration,
) -> Result<String> {
    let prefix = format!("kv:watched:{key}:put:");
    let deadline = tokio::time::Instant::now() + budget;
    while tokio::time::Instant::now() < deadline {
        bucket.put(key, "v".into()).await?;
        if let Some(line) = wait_for_result(sub, &prefix, Duration::from_millis(500)).await {
            return Ok(line);
        }
    }
    anyhow::bail!("the watch never reported `{key}`")
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_kv_watch_waits_for_its_bucket_and_reports_every_operation() -> Result<()> {
    let h = start_nats_version("2.12.15-alpine", false).await?;
    let host = start_host().await?;
    let mut sub = h.client.subscribe("test.results").await?;

    host.workload_start(workload_request(
        "wl-kv-watch",
        kv_watch_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("bucket-allow", "watched"),
            ("kv-watches", "watched:items.>"),
        ]),
    ))
    .await
    .context("failed to start workload")?;

    // Created only once the watch has found the bucket missing, so it attaches
    // on a retry.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let bucket =
        h.js.create_key_value(async_nats::jetstream::kv::Config {
            bucket: "watched".to_string(),
            history: 5,
            ..Default::default()
        })
        .await?;
    put_until_reported(&bucket, &mut sub, "items.a", Duration::from_secs(30)).await?;

    bucket.put("skipped.x", "outside".into()).await?;
    bucket.put("items.b", "fail:refused".into()).await?;
    bucket.delete("items.a").await?;
    bucket.purge("items.b").await?;
    // One watch delivers in revision order, so every event before the purge
    // is read here, the skipped key's included had it been delivered.
    let mut lines = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !lines
        .iter()
        .any(|l: &String| l.starts_with("kv:watched:items.b:purge:"))
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match wait_for_result(&mut sub, "kv:", remaining).await {
            Some(line) => lines.push(line),
            None => anyhow::bail!("the purge was never delivered, saw {lines:?}"),
        }
    }
    for expected in [
        "kv:watched:items.b:put:fail:refused",
        "kv:watched:items.a:delete:",
    ] {
        assert!(
            lines.iter().any(|l| l == expected),
            "no `{expected}` in {lines:?}"
        );
    }
    assert!(
        !lines.iter().any(|l| l.contains("skipped.x")),
        "a key outside the filter was delivered: {lines:?}"
    );

    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-kv-watch".into(),
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn replicas_in_a_queue_group_share_one_durable() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    let subscription = format!("{STREAM}:test.orders.>:last-per-subject:workers");
    let stream = h.js.get_stream(STREAM).await?;
    let durables = || async {
        let mut names = stream.consumer_names();
        let mut out = Vec::new();
        while let Some(name) = names.next().await {
            out.push(name?);
        }
        anyhow::Ok(out)
    };
    // The second replica starts only once the first has created the durable,
    // so it is the one that attaches, with limits that differ from it.
    for (workload_id, max_deliver) in [("wl-queue-a", "5"), ("wl-queue-b", "3")] {
        host.workload_start(workload_request(
            workload_id,
            nats_interface(&[
                ("servers", &h.nats_url),
                ("subject-allow", "test.>"),
                ("stream-allow", STREAM),
                ("bucket-allow", COUNTS_BUCKET),
                ("max-deliver", max_deliver),
                ("jetstream-subscriptions", &subscription),
            ]),
        ))
        .await
        .context("failed to start workload")?;
        timeout(Duration::from_secs(20), async {
            while durables().await?.is_empty() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            anyhow::Ok(())
        })
        .await??;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;

    let consumers = durables().await?;
    assert_eq!(
        consumers.len(),
        1,
        "expected one shared durable: {consumers:?}"
    );
    assert!(consumers[0].starts_with("workers_"), "{consumers:?}");
    let info = stream.consumer_info(&consumers[0]).await?;
    assert_eq!(info.config.max_deliver, 5, "the attach rewrote the durable");

    // With the creator gone, only the replica that attached can deliver.
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-queue-a".into(),
    })
    .await?;
    assert_eq!(durables().await?, consumers, "the shared durable went away");
    let mut sub = h.client.subscribe("test.results").await?;
    for i in 0..4 {
        publish_to_stream(&h, &format!("test.orders.q{i}"), &format!("queued-{i}")).await?;
    }
    let mut handled = std::collections::BTreeSet::new();
    while handled.len() < 4 {
        let line = wait_for_result(&mut sub, "handled:queued-", Duration::from_secs(20))
            .await
            .with_context(|| format!("only {handled:?} were handled"))?;
        handled.insert(line.split(':').nth(1).unwrap_or_default().to_string());
    }
    assert_eq!(
        handled.into_iter().collect::<Vec<_>>(),
        ["queued-0", "queued-1", "queued-2", "queued-3"]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_subscription_attaches_once_its_stream_is_provisioned() -> Result<()> {
    let h = start_nats().await?;
    let host = start_host().await?;
    host.workload_start(workload_request(
        "wl-late-stream",
        nats_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>,late.>"),
            ("stream-allow", format!("{STREAM},LATE").as_str()),
            ("bucket-allow", COUNTS_BUCKET),
            ("jetstream-subscriptions", "LATE:late.>:all"),
        ]),
    ))
    .await
    .context("failed to start workload")?;

    tokio::time::sleep(Duration::from_secs(1)).await;
    h.js.create_stream(async_nats::jetstream::stream::Config {
        name: "LATE".to_string(),
        subjects: vec!["late.>".to_string()],
        ..Default::default()
    })
    .await?;
    let mut sub = h.client.subscribe("test.results").await?;
    // Published before the retry attaches, which `deliver-policy: all` still
    // delivers whichever side of the attach each one lands on.
    publish_to_stream(&h, "late.one", "older").await?;
    publish_to_stream(&h, "late.one", "latest").await?;
    let mut handled = std::collections::BTreeSet::new();
    while handled.len() < 2 {
        let line = wait_for_result(&mut sub, "handled:", Duration::from_secs(30))
            .await
            .with_context(|| format!("only {handled:?} were handled from the late stream"))?;
        handled.insert(line.split(':').nth(1).unwrap_or_default().to_string());
    }
    assert_eq!(handled.into_iter().collect::<Vec<_>>(), ["latest", "older"]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_recreated_kv_bucket_replays_early_writes_during_consumer_recovery() -> Result<()> {
    let h = start_nats_version("2.12.15-alpine", false).await?;
    let config = async_nats::jetstream::kv::Config {
        bucket: "watched".into(),
        history: 5,
        ..Default::default()
    };
    let bucket = h.js.create_key_value(config.clone()).await?;
    for _ in 0..64 {
        bucket.put("padding", "old".into()).await?;
    }

    // Forward a test domain's API calls, with a gate on consumer creation.
    let mut api = h.client.subscribe("$JS.RECOVERY.API.>").await?;
    let (block_creates, create_gate) = tokio::sync::watch::channel(false);
    let (attempts, mut attempted) = tokio::sync::mpsc::channel(16);
    h.client.flush().await?;
    let client = h.client.clone();
    let proxy = tokio::spawn(async move {
        while let Some(request) = api.next().await {
            let Some(reply) = request.reply else {
                continue;
            };
            let operation = request
                .subject
                .strip_prefix("$JS.RECOVERY.API.")
                .context("unexpected API subject")?;
            let blocked = *create_gate.borrow();
            let response = if blocked && operation.starts_with("CONSUMER.CREATE.") {
                let body: serde_json::Value = serde_json::from_slice(&request.payload)?;
                let _ = attempts.try_send(body);
                bytes::Bytes::from_static(
                    br#"{"error":{"code":404,"err_code":10059,"description":"stream not found"}}"#,
                )
            } else {
                client
                    .request(format!("$JS.API.{operation}"), request.payload)
                    .await?
                    .payload
            };
            client.publish(reply, response).await?;
        }
        anyhow::Ok(())
    });

    let host = start_host().await?;
    let mut sub = h.client.subscribe("test.results").await?;
    host.workload_start(workload_request(
        "wl-kv-recreated",
        kv_watch_interface(&[
            ("servers", &h.nats_url),
            ("subject-allow", "test.>"),
            ("bucket-allow", "watched"),
            ("jetstream-domain", "RECOVERY"),
            ("kv-watches", "watched:items.>"),
        ]),
    ))
    .await?;
    put_until_reported(&bucket, &mut sub, "items.ready", Duration::from_secs(30)).await?;
    let checkpoint = bucket.put("items.checkpoint", "old-head".into()).await?;
    wait_for_result(
        &mut sub,
        "kv:watched:items.checkpoint:put:old-head",
        Duration::from_secs(20),
    )
    .await
    .context("the old checkpoint was never delivered")?;

    let stream = h.js.get_stream("KV_watched").await?;
    let mut consumers = stream.consumer_names();
    let name = consumers
        .next()
        .await
        .context("the watch has no consumer")??;
    let info = stream.consumer_info(&name).await?;
    let deliver_subject = info.config.deliver_subject.context("no deliver subject")?;

    // A replacement consumer's heartbeats reset its delivery sequence,
    // which sends the SDK into its internal recreation loop.
    block_creates.send_replace(true);
    stream.delete_consumer(&name).await?;
    stream
        .create_consumer(async_nats::jetstream::consumer::push::Config {
            name: Some(name),
            deliver_subject,
            filter_subject: "$KV.watched.items.>".into(),
            deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::New,
            ack_policy: async_nats::jetstream::consumer::AckPolicy::None,
            idle_heartbeat: Duration::from_millis(500),
            ..Default::default()
        })
        .await?;
    let attempt = timeout(Duration::from_secs(20), attempted.recv())
        .await
        .context("the SDK did not retry consumer creation")?
        .context("the ordered consumer never retried creation")?;
    assert_eq!(attempt["config"]["opt_start_seq"], checkpoint + 1);

    h.js.delete_key_value("watched").await?;
    let bucket = h.js.create_key_value(config).await?;
    for (key, value) in [
        ("items.first", "early-first"),
        ("items.second", "early-second"),
    ] {
        assert!(bucket.put(key, value.into()).await? < checkpoint);
    }
    block_creates.send_replace(false);

    let expected = std::collections::BTreeSet::from([
        "kv:watched:items.first:put:early-first".to_string(),
        "kv:watched:items.second:put:early-second".to_string(),
    ]);
    let mut delivered = std::collections::BTreeSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while delivered != expected {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = wait_for_result(&mut sub, "kv:watched:items.", remaining)
            .await
            .with_context(|| format!("early writes were skipped: {delivered:?}"))?;
        if expected.contains(&line) {
            delivered.insert(line);
        }
    }
    host.workload_stop(wash_runtime::types::WorkloadStopRequest {
        workload_id: "wl-kv-recreated".into(),
    })
    .await?;
    proxy.abort();
    let _ = proxy.await;
    Ok(())
}
