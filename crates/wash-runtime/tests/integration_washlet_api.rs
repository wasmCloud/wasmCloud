//! End-to-end tests for the washlet NATS API — the wire surface the
//! runtime-operator drives (`runtime.host.{id}.*` requests, JSON-encoded v2
//! types, and `runtime.operator.heartbeat.{id}` publishes).
//!
//! Pins the contracts the operator's controllers depend on:
//! - `reconcilePlacement`'s retry loop: re-sending `workload.start` for a
//!   live workload ID is rejected with `WORKLOAD_STATE_ERROR`, echoes the
//!   workload ID (the operator records it from the response without checking
//!   the state), and leaves the original workload untouched; the ID becomes
//!   reusable only after an explicit `workload.stop`.
//! - A start claims its workload ID before fetching anything, so a stop or a
//!   status arriving mid-start reports the workload rather than a gap; a start
//!   that then fails (OCI pull failure in the washlet) gives the ID back.
//! - `finalize`'s idempotent teardown: stop/status of an unknown ID answer
//!   `WORKLOAD_STATE_NOT_FOUND` instead of erroring.
//! - Shutdown's drain: the commands already running get `COMMAND_DRAIN_TIMEOUT`
//!   to finish and are abandoned after it, so one stalled on a pull cannot hold
//!   a terminating host past the grace period its pod was given.
//! - Host registration: the published heartbeat and the `heartbeat` RPC carry
//!   the host ID, the `hostgroup` label, and the environment the operator
//!   records verbatim, plus a workload count that tracks running workloads.
//!
//! Requires Docker (NATS) or `NATS_URL`; marked `#[ignore]`, run with
//! `cargo test --include-ignored`. A local server exercises the same cases.

// Like the library: the coverage nightly needs more depth to prove the large
// `start` handler future `Send`.
#![cfg_attr(coverage_nightly, recursion_limit = "256")]
#![cfg(feature = "washlet")]
// The coverage nightly's instrumentation overflows the default limit proving
// the `workload_start` future is `Send`.
#![cfg_attr(coverage_nightly, recursion_limit = "256")]

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::{FutureExt as _, StreamExt as _};
use serde::Serialize;
use serde::de::DeserializeOwned;
use testcontainers::{
    ContainerAsync, GenericImage,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use wash_runtime::host::http::{DevRouter, HostHandler, Ingress};
use wash_runtime::host::{HostApi, HostBuilder};
use wash_runtime::washlet::{
    AttachedHostControl, COMMAND_DRAIN_TIMEOUT, ClusterHostBuilder, HostCommandHandler,
    HostControlDefaults, heartbeat_subject, rpc_subject, types::v2,
};

const HOST_GROUP: &str = "e2e";
const ENVIRONMENT: &str = "e2e-env";
/// Slack over the drain for the abort to unwind and `host.stop()` to run, on a
/// runner busy with the rest of the suite.
const ABANDON_MARGIN: Duration = Duration::from_secs(10);

async fn nats_clients() -> Result<(
    Option<ContainerAsync<GenericImage>>,
    Arc<async_nats::Client>,
    async_nats::Client,
)> {
    wash_runtime::init_crypto();
    let (container, url) = nats_endpoint().await?;
    let host = Arc::new(
        async_nats::connect(&url)
            .await
            .context("failed to connect host NATS client")?,
    );
    let operator = async_nats::connect(&url)
        .await
        .context("failed to connect operator NATS client")?;
    Ok((container, host, operator))
}

async fn nats_endpoint() -> Result<(Option<ContainerAsync<GenericImage>>, String)> {
    Ok(match std::env::var("NATS_URL") {
        Ok(url) => (None, url),
        Err(_) => {
            let container = GenericImage::new("nats", "2.12.15-alpine")
                .with_exposed_port(4222.tcp())
                .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
                .start()
                .await
                .context("failed to start NATS container")?;
            let port = container.get_host_port_ipv4(4222).await?;
            (Some(container), format!("nats://127.0.0.1:{port}"))
        }
    })
}

/// Subscribe and wait for the server to have registered it. `Client::flush`
/// only writes to the socket, with no acknowledgement from the server, so the
/// proof is a marker published on the same connection and read back.
async fn subscribe_registered(
    client: &async_nats::Client,
    subject: String,
) -> Result<async_nats::Subscriber> {
    let mut subscription = client.subscribe(subject.clone()).await?;
    let marker = b"test-subscription-registered";
    client.publish(subject, marker.as_slice().into()).await?;
    let echoed = tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await?
        .context("subscription closed during registration")?;
    anyhow::ensure!(
        echoed.payload.as_ref() == marker,
        "subscription registration marker was not echoed"
    );
    Ok(subscription)
}

struct TestHarness {
    api_client: async_nats::Client,
    host_id: String,
    /// Subscribed before the host starts, so it observes the heartbeat the
    /// washlet publishes on its immediate first tick.
    heartbeat_sub: async_nats::Subscriber,
    shutdown: Pin<Box<dyn Future<Output = Result<()>> + Send>>,
    /// Present only under [`TestHarnessBuilder::with_ingress`].
    ingress: Option<Arc<dyn HostHandler>>,
    _container: Option<ContainerAsync<GenericImage>>,
}

/// A NATS container and a washlet on it, configured the way the code under
/// test is: `with_*` setters over the knobs a test cares about, defaults for
/// the rest.
#[derive(Default)]
struct TestHarnessBuilder {
    heartbeat_interval: Option<Duration>,
    max_concurrent_starts: Option<usize>,
    ingress: bool,
    #[cfg_attr(not(feature = "wasi-config"), allow(dead_code))]
    config_plugin: bool,
    handler: Option<Arc<dyn HostCommandHandler>>,
}

impl TestHarnessBuilder {
    fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = Some(interval);
        self
    }

    fn with_max_concurrent_starts(mut self, starts: usize) -> Self {
        self.max_concurrent_starts = Some(starts);
        self
    }

    fn with_handler(mut self, handler: Arc<dyn HostCommandHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    /// Give the host an HTTP ingress on an ephemeral port, kept on
    /// [`TestHarness::ingress`] so a test can stop it out from under the host.
    fn with_ingress(mut self) -> Self {
        self.ingress = true;
        self
    }

    /// Register the `wasi:config` native plugin, so its id is a registered
    /// plugin id on this host.
    #[cfg_attr(not(feature = "wasi-config"), allow(dead_code))]
    fn with_config_plugin(mut self) -> Self {
        self.config_plugin = true;
        self
    }

    async fn start(self) -> Result<TestHarness> {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init()
            .ok();

        let (container, washlet_client, api_client) = nats_clients().await?;

        let mut builder = ClusterHostBuilder::default()
            .with_host_group(HOST_GROUP)
            .with_environment(ENVIRONMENT)
            .with_nats_client(washlet_client);
        if let Some(interval) = self.heartbeat_interval {
            builder = builder.with_heartbeat_interval(interval);
        }
        if let Some(starts) = self.max_concurrent_starts {
            builder = builder.with_max_concurrent_starts(starts);
        }
        if let Some(handler) = self.handler {
            builder = builder.with_handler(handler);
        }
        #[cfg(feature = "wasi-config")]
        if self.config_plugin {
            builder = builder.with_plugin(Arc::new(
                wash_runtime::plugin::wasi_config::DynamicConfig::default(),
            ))?;
        }
        let mut ingress = None;
        if self.ingress {
            let handler = Arc::new(
                Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse()?)
                    .build()
                    .await
                    .context("failed to bind the test ingress")?,
            );
            builder = builder.with_http_handler(Arc::clone(&handler) as Arc<dyn HostHandler>);
            ingress = Some(handler as Arc<dyn HostHandler>);
        }
        let cluster_host = builder.build().context("failed to build cluster host")?;
        let host_id = cluster_host.host().id().to_string();

        // Registered before the host starts, so its first heartbeat is seen.
        let heartbeat_sub = subscribe_registered(&api_client, heartbeat_subject(&host_id))
            .await
            .context("failed to subscribe to heartbeats")?;

        let (_host, shutdown) = cluster_host
            .start()
            .await
            .context("failed to start cluster host")?;

        let harness = TestHarness {
            api_client,
            host_id,
            heartbeat_sub,
            shutdown: Box::pin(shutdown),
            ingress,
            _container: container,
        };
        harness.wait_for_api().await?;
        Ok(harness)
    }
}

/// The harness every test that needs no particular configuration starts from.
async fn setup() -> Result<TestHarness> {
    TestHarness::builder().start().await
}

impl TestHarness {
    fn builder() -> TestHarnessBuilder {
        TestHarnessBuilder::default()
    }

    fn subject(&self, command: &str) -> String {
        rpc_subject(&self.host_id, command)
    }

    /// The washlet registers its API subscription inside a spawned task, so a
    /// request sent immediately after `start()` can race it and get "no
    /// responders". Probe with a harmless status query until the API answers.
    async fn wait_for_api(&self) -> Result<()> {
        let probe = v2::WorkloadStatusRequest {
            workload_id: "washlet-api-e2e-probe".to_string(),
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let res: Result<v2::WorkloadStatusResponse> =
                    rpc(&self.api_client, self.subject("workload.status"), &probe).await;
                if res.is_ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("washlet API did not come up within 10s")
    }

    async fn start(&self, request: &v2::WorkloadStartRequest) -> Result<v2::WorkloadStatus> {
        let resp: v2::WorkloadStartResponse =
            rpc(&self.api_client, self.subject("workload.start"), request).await?;
        status_of(resp.workload_status)
    }

    async fn status(&self, workload_id: &str) -> Result<v2::WorkloadStatus> {
        let resp: v2::WorkloadStatusResponse = rpc(
            &self.api_client,
            self.subject("workload.status"),
            &v2::WorkloadStatusRequest {
                workload_id: workload_id.to_string(),
            },
        )
        .await?;
        status_of(resp.workload_status)
    }

    async fn stop(&self, workload_id: &str) -> Result<v2::WorkloadStatus> {
        let resp: v2::WorkloadStopResponse = rpc(
            &self.api_client,
            self.subject("workload.stop"),
            &v2::WorkloadStopRequest {
                workload_id: workload_id.to_string(),
            },
        )
        .await?;
        status_of(resp.workload_status)
    }

    async fn heartbeat(&self) -> Result<v2::HostHeartbeat> {
        let reply = self
            .api_client
            .request(self.subject("heartbeat"), Vec::new().into())
            .await
            .context("heartbeat request failed")?;
        serde_json::from_slice(&reply.payload).context("failed to deserialize heartbeat")
    }

    async fn shutdown(self) -> Result<()> {
        self.shutdown.await.context("washlet shutdown failed")
    }
}

/// One washlet API round trip: JSON-encoded request out, JSON-decoded
/// response back, matching `to_api`/`from_api` on the host side.
async fn rpc<Req, Resp>(client: &async_nats::Client, subject: String, req: &Req) -> Result<Resp>
where
    Req: Serialize,
    Resp: DeserializeOwned,
{
    let payload = serde_json::to_vec(req).context("failed to serialize request")?;
    let reply = client
        .request(subject, payload.into())
        .await
        .context("washlet API request failed")?;
    serde_json::from_slice(&reply.payload).context("failed to deserialize response")
}

/// A registry that completes the TCP connect and then says nothing, so a pull
/// against it hangs where a refused connection would fail fast.
struct StallingRegistry {
    addr: std::net::SocketAddr,
    reached: Arc<std::sync::atomic::AtomicUsize>,
    accept: tokio::task::JoinHandle<()>,
}

impl StallingRegistry {
    async fn bind() -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .context("failed to bind stalling registry")?;
        let addr = listener
            .local_addr()
            .context("failed to read stalling registry address")?;
        let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accept = tokio::spawn({
            let reached = Arc::clone(&reached);
            async move {
                // Accepted and held, never answered.
                let mut accepted = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    reached.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    accepted.push(stream);
                }
            }
        });
        Ok(Self {
            addr,
            reached,
            accept,
        })
    }

    /// Connections accepted so far: one per start that got as far as pulling.
    fn reached(&self) -> usize {
        self.reached.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn start_request(&self, workload_id: &str) -> v2::WorkloadStartRequest {
        let mut request = empty_start_request(workload_id);
        request.workload = request.workload.map(|workload| v2::Workload {
            wit_world: Some(v2::WitWorld {
                components: vec![v2::Component {
                    name: "stalled".to_string(),
                    image: format!("{}/{workload_id}:latest", self.addr),
                    ..Default::default()
                }],
                host_interfaces: vec![],
            }),
            ..workload
        });
        request
    }

    /// Fires a start whose only component pulls from here, so it hangs. The
    /// handle is the caller's to abort; the reply never comes.
    fn spawn_start(&self, harness: &TestHarness, workload_id: &str) -> tokio::task::JoinHandle<()> {
        let request = self.start_request(workload_id);
        let client = harness.api_client.clone();
        let subject = harness.subject("workload.start");
        tokio::spawn(async move {
            let _: Result<v2::WorkloadStartResponse> = rpc(&client, subject, &request).await;
        })
    }
}

impl Drop for StallingRegistry {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// Polls `condition` until it holds or `limit` elapses.
async fn wait_for(limit: Duration, mut condition: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(limit, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("condition did not hold in time")
}

fn status_of(status: Option<v2::WorkloadStatus>) -> Result<v2::WorkloadStatus> {
    status.context("response missing workload_status")
}

/// A minimal workload start request: no components, no service, no OCI
/// pulls — for tests about workload-ID bookkeeping, not resolution.
fn empty_start_request(workload_id: &str) -> v2::WorkloadStartRequest {
    v2::WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Some(v2::Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "default".to_string(),
            name: "washlet-api-e2e".to_string(),
            annotations: Default::default(),
            service: None,
            wit_world: None,
            volumes: vec![],
            identity: None,
        }),
    }
}

/// This handler changes admission, then uses the same built-in operations as
/// the uncustomized cluster host for workloads it owns.
struct AttachedPolicy;

#[async_trait::async_trait]
impl HostCommandHandler for AttachedPolicy {
    async fn start(
        &self,
        defaults: &HostControlDefaults,
        request: v2::WorkloadStartRequest,
    ) -> Result<v2::WorkloadStartResponse> {
        if request.workload_id == "denied" {
            anyhow::bail!("admission denied");
        }
        defaults.start(request).await
    }

    async fn stop(
        &self,
        defaults: &HostControlDefaults,
        request: v2::WorkloadStopRequest,
    ) -> Result<v2::WorkloadStopResponse> {
        if !request.workload_id.starts_with("owned-") {
            return Ok(v2::WorkloadStopResponse {
                workload_status: Some(v2::WorkloadStatus {
                    workload_id: request.workload_id,
                    workload_state: v2::WorkloadState::NotFound.into(),
                    message: String::new(),
                }),
            });
        }
        defaults.stop(request).await
    }

    async fn status(
        &self,
        defaults: &HostControlDefaults,
        request: v2::WorkloadStatusRequest,
    ) -> Result<v2::WorkloadStatusResponse> {
        if !request.workload_id.starts_with("owned-") {
            return Ok(v2::WorkloadStatusResponse {
                workload_status: Some(v2::WorkloadStatus {
                    workload_id: request.workload_id,
                    workload_state: v2::WorkloadState::NotFound.into(),
                    message: String::new(),
                }),
            });
        }
        defaults.status(request).await
    }
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn attached_control_delegates_and_leaves_caller_host_running() -> Result<()> {
    let (_container, nats, operator) = nats_clients().await?;
    check_attached_control(nats, operator).await
}

async fn check_attached_control(
    nats: Arc<async_nats::Client>,
    operator: async_nats::Client,
) -> Result<()> {
    let host = HostBuilder::default()
        .with_label("product", "desktop")
        .with_environment("desktop-env")
        .build()?
        .start()
        .await?;
    host.workload_start(wash_runtime::types::WorkloadStartRequest {
        workload_id: "local-1".into(),
        workload: wash_runtime::types::Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "default".into(),
            name: "local".into(),
            annotations: Default::default(),
            service: None,
            components: vec![],
            host_interfaces: vec![],
            volumes: vec![],
        },
    })
    .await?;
    let host_id = host.id().to_string();
    let mut heartbeats = subscribe_registered(&operator, heartbeat_subject(&host_id)).await?;
    let channel = AttachedHostControl::builder(host.clone(), nats.clone())
        .with_host_group("attached-group")
        .with_handler(Arc::new(AttachedPolicy))
        .with_max_concurrent_starts(1)
        .with_heartbeat_interval(Duration::from_millis(30))
        .attach()
        .await?;

    let beat: v2::HostHeartbeat = rpc(&operator, rpc_subject(&host_id, "heartbeat"), &()).await?;
    assert_eq!(beat.id, host_id);
    assert_eq!(beat.environment, "desktop-env");
    assert_eq!(
        beat.labels.get("product").map(String::as_str),
        Some("desktop")
    );
    assert!(!host.labels().contains_key("hostgroup"));
    assert_eq!(
        beat.labels.get("hostgroup").map(String::as_str),
        Some("attached-group")
    );
    let published = tokio::time::timeout(Duration::from_secs(5), heartbeats.next())
        .await?
        .context("heartbeat subscription closed")?;
    let published: v2::HostHeartbeat = serde_json::from_slice(&published.payload)?;
    assert_eq!(published.id, host_id);

    let denied: v2::WorkloadStartResponse = rpc(
        &operator,
        rpc_subject(&host_id, "workload.start"),
        &empty_start_request("denied"),
    )
    .await?;
    assert_eq!(
        status_of(denied.workload_status)?.message,
        "admission denied"
    );

    let started: v2::WorkloadStartResponse = rpc(
        &operator,
        rpc_subject(&host_id, "workload.start"),
        &empty_start_request("owned-1"),
    )
    .await?;
    assert_eq!(
        status_of(started.workload_status)?.workload_state(),
        v2::WorkloadState::Running
    );
    let status: v2::WorkloadStatusResponse = rpc(
        &operator,
        rpc_subject(&host_id, "workload.status"),
        &v2::WorkloadStatusRequest {
            workload_id: "owned-1".into(),
        },
    )
    .await?;
    assert_eq!(
        status_of(status.workload_status)?.workload_state(),
        v2::WorkloadState::Running
    );
    let refused: v2::WorkloadStopResponse = rpc(
        &operator,
        rpc_subject(&host_id, "workload.stop"),
        &v2::WorkloadStopRequest {
            workload_id: "local-1".into(),
        },
    )
    .await?;
    assert_eq!(
        status_of(refused.workload_status)?.workload_state(),
        v2::WorkloadState::NotFound
    );
    let hidden: v2::WorkloadStatusResponse = rpc(
        &operator,
        rpc_subject(&host_id, "workload.status"),
        &v2::WorkloadStatusRequest {
            workload_id: "local-1".into(),
        },
    )
    .await?;
    assert_eq!(
        status_of(hidden.workload_status)?.workload_state(),
        v2::WorkloadState::NotFound
    );
    assert_eq!(
        host.workload_status(wash_runtime::types::WorkloadStatusRequest {
            workload_id: "local-1".into(),
        })
        .await?
        .workload_status
        .workload_state,
        wash_runtime::types::WorkloadState::Running
    );
    let stopped: v2::WorkloadStopResponse = rpc(
        &operator,
        rpc_subject(&host_id, "workload.stop"),
        &v2::WorkloadStopRequest {
            workload_id: "owned-1".into(),
        },
    )
    .await?;
    assert_eq!(
        status_of(stopped.workload_status)?.workload_state(),
        v2::WorkloadState::Stopping
    );

    channel.shutdown().await?;
    assert_eq!(host.heartbeat().await?.id, host_id);
    let after_shutdown = tokio::time::timeout(
        Duration::from_secs(2),
        operator.request(rpc_subject(&host_id, "heartbeat"), Vec::new().into()),
    )
    .await;
    assert!(!matches!(after_shutdown, Ok(Ok(_))));
    while matches!(heartbeats.next().now_or_never(), Some(Some(_))) {}
    assert!(
        tokio::time::timeout(Duration::from_millis(100), heartbeats.next())
            .await
            .is_err(),
        "attachment kept publishing after shutdown"
    );
    assert_eq!(
        host.workload_status(wash_runtime::types::WorkloadStatusRequest {
            workload_id: "local-1".into(),
        })
        .await?
        .workload_status
        .workload_state,
        wash_runtime::types::WorkloadState::Running
    );
    // The stopped attachment can be replaced without rebuilding the host.
    let replacement = AttachedHostControl::attach(host.clone(), nats, "replacement", None).await?;
    replacement.shutdown().await?;
    host.stop().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn attached_control_reports_a_closed_subscription_without_stopping_the_host() -> Result<()> {
    let (_container, nats, _) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let host_id = host.id().to_string();
    let channel = AttachedHostControl::attach(host.clone(), nats.clone(), "attached", None).await?;
    nats.drain().await?;
    let error = tokio::time::timeout(Duration::from_secs(5), channel.stopped())
        .await?
        .err()
        .context("closed subscription was reported healthy")?;
    assert!(error.to_string().contains("host API subscription closed"));
    assert!(channel.shutdown().await.is_err());
    assert_eq!(host.heartbeat().await?.id, host_id);
    // A failed registration must also leave the caller's host untouched.
    assert!(
        AttachedHostControl::attach(host.clone(), nats, "failed", None)
            .await
            .is_err()
    );
    assert_eq!(host.heartbeat().await?.id, host_id);
    host.stop().await
}

struct StallingPolicy {
    entered: tokio::sync::Notify,
    cancelled: std::sync::atomic::AtomicBool,
}

struct MarkCancelled<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for MarkCancelled<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl HostCommandHandler for StallingPolicy {
    async fn start(
        &self,
        _defaults: &HostControlDefaults,
        _request: v2::WorkloadStartRequest,
    ) -> Result<v2::WorkloadStartResponse> {
        let _cancelled = MarkCancelled(&self.cancelled);
        self.entered.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn attached_control_reports_forced_abort_and_leaves_host_recovery_to_the_owner() -> Result<()>
{
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let id = host.id().to_string();
    let handler = Arc::new(StallingPolicy {
        entered: tokio::sync::Notify::new(),
        cancelled: std::sync::atomic::AtomicBool::new(false),
    });
    let channel = AttachedHostControl::builder(host.clone(), nats)
        .with_handler(handler.clone())
        .with_max_concurrent_starts(1)
        .attach()
        .await?;
    let client = operator.clone();
    let start_subject = rpc_subject(&id, "workload.start");
    let request = tokio::spawn(async move {
        rpc::<_, v2::WorkloadStartResponse>(&client, start_subject, &empty_start_request("stalled"))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), handler.entered.notified()).await?;
    let status: v2::WorkloadStatusResponse = rpc(
        &operator,
        rpc_subject(&id, "workload.status"),
        &v2::WorkloadStatusRequest {
            workload_id: "local".into(),
        },
    )
    .await?;
    assert_eq!(
        status_of(status.workload_status)?.workload_state(),
        v2::WorkloadState::NotFound
    );
    let began = std::time::Instant::now();
    let error = channel
        .shutdown()
        .await
        .err()
        .context("forced abort was reported as clean shutdown")?;
    assert!(error.to_string().contains("exceeded the shutdown drain"));
    assert!(began.elapsed() >= COMMAND_DRAIN_TIMEOUT);
    assert!(began.elapsed() < COMMAND_DRAIN_TIMEOUT + ABANDON_MARGIN);
    assert!(handler.cancelled.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(host.heartbeat().await?.id, id);
    assert!(channel.shutdown().await.is_err());
    request.abort();
    host.stop().await
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn attached_control_reports_an_aborted_native_start_and_preserves_local_workloads()
-> Result<()> {
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    host.workload_start(wash_runtime::types::WorkloadStartRequest {
        workload_id: "local".into(),
        workload: wash_runtime::types::Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "default".into(),
            name: "local".into(),
            annotations: Default::default(),
            service: None,
            components: vec![],
            host_interfaces: vec![],
            volumes: vec![],
        },
    })
    .await?;
    let channel = AttachedHostControl::attach(host.clone(), nats.clone(), "attached", None).await?;
    let registry = StallingRegistry::bind().await?;
    let subject = rpc_subject(host.id(), "workload.start");
    let request = registry.start_request("stalled-native");
    let start_client = operator.clone();
    let start = tokio::spawn(async move {
        rpc::<_, v2::WorkloadStartResponse>(&start_client, subject, &request).await
    });
    wait_for(Duration::from_secs(10), || registry.reached() > 0).await?;
    let error = channel
        .shutdown()
        .await
        .err()
        .context("an aborted native start was reported as clean shutdown")?;
    assert!(error.to_string().contains("exceeded the shutdown drain"));
    assert_eq!(
        host.workload_status(wash_runtime::types::WorkloadStatusRequest {
            workload_id: "local".into(),
        })
        .await?
        .workload_status
        .workload_state,
        wash_runtime::types::WorkloadState::Running
    );
    start.abort();
    assert_eq!(
        host.workload_status(wash_runtime::types::WorkloadStatusRequest {
            workload_id: "stalled-native".into(),
        })
        .await?
        .workload_status
        .workload_state,
        wash_runtime::types::WorkloadState::NotFound
    );
    let replacement = AttachedHostControl::attach(host.clone(), nats, "replacement", None).await?;
    let reused: v2::WorkloadStartResponse = rpc(
        &operator,
        rpc_subject(host.id(), "workload.start"),
        &empty_start_request("stalled-native"),
    )
    .await?;
    assert_eq!(
        status_of(reused.workload_status)?.workload_state(),
        v2::WorkloadState::Running
    );
    replacement.shutdown().await?;
    host.stop().await
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn duplicate_workload_id_rejected_over_washlet_api() -> Result<()> {
    let harness = setup().await?;
    let workload_id = "washlet-api-e2e-duplicate";

    // First start claims the ID.
    let first = harness.start(&empty_start_request(workload_id)).await?;
    assert_eq!(
        first.workload_state(),
        v2::WorkloadState::Running,
        "first start should run: {}",
        first.message
    );

    // Re-sending the same workload ID must be rejected, not silently
    // replace the running workload.
    let duplicate = harness.start(&empty_start_request(workload_id)).await?;
    assert_eq!(duplicate.workload_state(), v2::WorkloadState::Error);
    assert!(
        duplicate
            .message
            .contains(&format!("Workload ID [{workload_id}] already exists")),
        "unexpected rejection message: {}",
        duplicate.message
    );
    // The rejection must echo the ID: `reconcilePlacement` records it from
    // the response without checking the state, then converges via status.
    assert_eq!(duplicate.workload_id, workload_id);

    // The rejected start left the original workload untouched.
    assert_eq!(
        harness.status(workload_id).await?.workload_state(),
        v2::WorkloadState::Running
    );

    // An explicit stop releases the ID...
    assert_eq!(
        harness.stop(workload_id).await?.workload_state(),
        v2::WorkloadState::Stopping
    );

    // ...after which the same ID starts cleanly (the explicit replace flow).
    let restarted = harness.start(&empty_start_request(workload_id)).await?;
    assert_eq!(
        restarted.workload_state(),
        v2::WorkloadState::Running,
        "restart after stop should run: {}",
        restarted.message
    );

    harness.shutdown().await
}

/// A workload id equal to a registered plugin id is refused over the wire the
/// same way a duplicate is: `WORKLOAD_STATE_ERROR`, the id echoed, and nothing
/// left reserved, so the operator's status poll converges on NOT_FOUND. An id
/// unrelated to any plugin still starts.
#[cfg(feature = "wasi-config")]
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn plugin_workload_id_rejected_over_washlet_api() -> Result<()> {
    let harness = TestHarness::builder().with_config_plugin().start().await?;
    let plugin_id = "wasi-config";

    let refused = harness.start(&empty_start_request(plugin_id)).await?;
    assert_eq!(refused.workload_state(), v2::WorkloadState::Error);
    assert_eq!(
        refused.message,
        format!("Workload ID [{plugin_id}] is reserved by host plugin [{plugin_id}]"),
    );
    assert_eq!(refused.workload_id, plugin_id);
    assert_eq!(
        harness.status(plugin_id).await?.workload_state(),
        v2::WorkloadState::NotFound,
        "a refused start must leave no reservation behind"
    );

    let unrelated = "washlet-api-e2e-not-a-plugin";
    let started = harness.start(&empty_start_request(unrelated)).await?;
    assert_eq!(
        started.workload_state(),
        v2::WorkloadState::Running,
        "an id unrelated to any plugin should start: {}",
        started.message
    );

    harness.shutdown().await
}

/// The operator's `finalize` stops a workload whose ID may already be gone
/// (host restarted, or a previous stop raced the finalizer retry). Teardown
/// must be idempotent: unknown IDs answer NOT_FOUND, they don't error and
/// they don't create state.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn unknown_workload_ids_answer_not_found() -> Result<()> {
    let harness = setup().await?;
    let workload_id = "washlet-api-e2e-unknown";

    let status = harness.status(workload_id).await?;
    assert_eq!(status.workload_state(), v2::WorkloadState::NotFound);
    assert_eq!(status.workload_id, workload_id);

    let stop = harness.stop(workload_id).await?;
    assert_eq!(stop.workload_state(), v2::WorkloadState::NotFound);
    assert_eq!(stop.workload_id, workload_id);

    // The probes above must not have materialized an entry.
    assert_eq!(
        harness.status(workload_id).await?.workload_state(),
        v2::WorkloadState::NotFound
    );

    harness.shutdown().await
}

/// An OCI pull failure leaves the workload ID free. The ID is claimed before
/// the pull, so this pins the release on the failure path: a corrected start
/// with the same ID succeeds without an intervening stop.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn pull_failure_does_not_consume_workload_id() -> Result<()> {
    let harness = setup().await?;
    let workload_id = "washlet-api-e2e-pull-failure";

    // A closed local port makes the pull fail fast with connection refused.
    let mut request = empty_start_request(workload_id);
    request.workload = request.workload.map(|workload| v2::Workload {
        wit_world: Some(v2::WitWorld {
            components: vec![v2::Component {
                name: "unpullable".to_string(),
                image: "127.0.0.1:1/nope:latest".to_string(),
                ..Default::default()
            }],
            host_interfaces: vec![],
        }),
        ..workload
    });

    let failed = harness.start(&request).await?;
    assert_eq!(failed.workload_state(), v2::WorkloadState::Error);
    // The operator surfaces this message verbatim, so it has to say which
    // component wanted which image, not just that some pull failed.
    for expected in [
        "failed to pull image for component 'unpullable'",
        "127.0.0.1:1/nope:latest",
    ] {
        assert!(
            failed.message.contains(expected),
            "failure message should contain {expected:?}, got: {}",
            failed.message
        );
    }

    // The failed start gave the ID back, so it is free again.
    assert_eq!(
        harness.status(workload_id).await?.workload_state(),
        v2::WorkloadState::NotFound
    );
    let started = harness.start(&empty_start_request(workload_id)).await?;
    assert_eq!(
        started.workload_state(),
        v2::WorkloadState::Running,
        "start after pull failure should run: {}",
        started.message
    );

    harness.shutdown().await
}

/// A start holds the washlet's request handler for as long as its image pull
/// and compilation take. Heartbeats have to keep flowing while it does: the
/// operator deletes a host it has not heard from inside its unreachable
/// window, and every workload on that host goes with it.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn heartbeats_continue_while_a_start_is_in_flight() -> Result<()> {
    const HEARTBEAT: Duration = Duration::from_millis(200);
    let mut harness = TestHarness::builder()
        .with_heartbeat_interval(HEARTBEAT)
        .start()
        .await?;
    let registry = StallingRegistry::bind().await?;

    let start = registry.spawn_start(&harness, "washlet-api-e2e-slow-start");

    // Wait until the start is genuinely stuck on the pull, so the window below
    // measures a busy host rather than an idle one.
    wait_for(Duration::from_secs(10), || registry.reached() > 0)
        .await
        .context("no start reached the stalling registry")?;

    // Drop whatever was published before the start: those heartbeats sit in the
    // subscriber's buffer and would count toward the window on their own. The
    // budget has to be long enough for the reader task to hand over what it has
    // already taken off the socket, and `Ok(None)` means the subscription
    // closed, which no amount of waiting will improve.
    while let Ok(Some(_)) =
        tokio::time::timeout(Duration::from_millis(50), harness.heartbeat_sub.next()).await
    {}

    // Count what the host publishes while that start is stuck on the pull.
    let window = HEARTBEAT * 6;
    let deadline = tokio::time::Instant::now() + window;
    let mut heard = 0usize;
    while let Ok(Some(_)) = tokio::time::timeout_at(deadline, harness.heartbeat_sub.next()).await {
        heard += 1;
    }

    assert!(
        heard >= 3,
        "only {heard} heartbeats in {window:?} while a start was in flight; \
         the request handler is holding the washlet's select loop"
    );

    start.abort();
    harness.shutdown().await
}

/// Handling requests off the loop let starts overlap, so something has to cap
/// how many images a host pulls and compiles at once. Only starts wait on it:
/// a stop or a status stuck behind a slow start is a host that looks wedged.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn concurrent_workload_starts_are_bounded() -> Result<()> {
    const LIMIT: usize = 2;
    let harness = TestHarness::builder()
        .with_max_concurrent_starts(LIMIT)
        .start()
        .await?;

    // Each start that gets a permit reaches the registry and hangs there, so
    // the connections it accepts count the starts in flight.
    let registry = StallingRegistry::bind().await?;

    let inflight: Vec<_> = (0..LIMIT + 2)
        .map(|i| registry.spawn_start(&harness, &format!("washlet-api-e2e-bounded-{i}")))
        .collect();

    // Wait for the permitted starts to arrive rather than guessing at a delay,
    // then hold to see whether any more follow them through.
    wait_for(Duration::from_secs(10), || registry.reached() >= LIMIT)
        .await
        .context("the permitted starts never reached the registry")?;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let reached_now = registry.reached();
    assert!(
        reached_now <= LIMIT,
        "{reached_now} starts reached the registry at once, past the cap of {LIMIT}"
    );

    // A status query must not be stuck behind the starts holding the permits.
    tokio::time::timeout(
        Duration::from_secs(5),
        harness.status("washlet-api-e2e-bounded-unknown"),
    )
    .await
    .context("status queued behind the in-flight starts")??;

    for task in inflight {
        task.abort();
    }
    harness.shutdown().await
}

/// The shape a scheduler actually produces: a whole deployment's worth of
/// `workload.start` messages landing together, several times over the cap. The
/// permit holds most of them back, and what has to survive the wait is the
/// host itself — it stays heard from, it answers, and it has claimed every id
/// in the burst, so a stop arriving for a still-queued workload finds it.
///
/// The host's own behaviour once a herd is let through — no permit, every
/// start running at once — is `integration_thundering_herd`, which drives
/// `HostApi` directly because this permit is exactly what stops that herd
/// forming here.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn a_burst_of_starts_keeps_the_host_answering() -> Result<()> {
    const BURST: usize = 15;
    const LIMIT: usize = 2;
    const HEARTBEAT: Duration = Duration::from_millis(200);

    let mut harness = TestHarness::builder()
        .with_heartbeat_interval(HEARTBEAT)
        .with_max_concurrent_starts(LIMIT)
        .start()
        .await?;
    let registry = StallingRegistry::bind().await?;

    let ids: Vec<String> = (0..BURST)
        .map(|i| format!("washlet-api-e2e-burst-{i}"))
        .collect();
    // Every one of them hangs on its pull, so the whole burst is outstanding at
    // once: `LIMIT` holding permits, the rest queued behind them.
    let inflight: Vec<_> = ids
        .iter()
        .map(|id| registry.spawn_start(&harness, id))
        .collect();

    wait_for(Duration::from_secs(30), || registry.reached() >= LIMIT)
        .await
        .context("the permitted starts never reached the registry")?;
    let reached = registry.reached();
    assert!(
        reached <= LIMIT,
        "{reached} of a {BURST}-start burst reached the registry at once, past the cap of {LIMIT}"
    );

    // Drop the heartbeats published before the burst: they sit in the
    // subscriber's buffer and would count toward the window on their own.
    while let Ok(Some(_)) =
        tokio::time::timeout(Duration::from_millis(50), harness.heartbeat_sub.next()).await
    {}

    let window = HEARTBEAT * 6;
    let deadline = tokio::time::Instant::now() + window;
    let mut heard = 0usize;
    while let Ok(Some(_)) = tokio::time::timeout_at(deadline, harness.heartbeat_sub.next()).await {
        heard += 1;
    }
    assert!(
        heard >= 3,
        "only {heard} heartbeats in {window:?} while a {BURST}-start burst was outstanding; \
         the operator reaps a host it stops hearing from"
    );

    // Queued behind a permit is still claimed. Every id in the burst has to
    // report as something other than NOT_FOUND, because NOT_FOUND is what tells
    // the operator a teardown is already complete.
    for id in &ids {
        let status = tokio::time::timeout(Duration::from_secs(5), harness.status(id))
            .await
            .with_context(|| format!("status for {id} queued behind the burst"))??;
        assert_ne!(
            status.workload_state(),
            v2::WorkloadState::NotFound,
            "{id} was not claimed while its start was queued: {}",
            status.message
        );
    }

    for task in inflight {
        task.abort();
    }
    harness.shutdown().await
}

/// A start waiting for a concurrency permit has claimed its id too. The wait is
/// time like any other in which a stop can arrive, and a stop that finds no
/// workload tells the operator the teardown is done — so the record goes while
/// the start is still queued to run it.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn a_stop_during_a_queued_start_reports_the_workload() -> Result<()> {
    // One permit, held by a start that never finishes pulling, so the workload
    // below is still waiting for it.
    let harness = TestHarness::builder()
        .with_max_concurrent_starts(1)
        .start()
        .await?;
    let registry = StallingRegistry::bind().await?;

    let holder = registry.spawn_start(&harness, "washlet-api-e2e-permit-holder");
    wait_for(Duration::from_secs(10), || registry.reached() > 0)
        .await
        .context("the first start never reached the stalling registry")?;

    let queued_id = "washlet-api-e2e-permit-queued";
    let queued = registry.spawn_start(&harness, queued_id);

    // Wait for the queued start to claim its id. It cannot be pulling — the one
    // permit is taken — so this is the claim and nothing else, and until it
    // lands there is no race for the stop below to lose.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match harness.status(queued_id).await {
                Ok(observed) if observed.workload_state() != v2::WorkloadState::NotFound => return,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .context("a start queued for a permit never claimed its workload id")?;

    let stopped = tokio::time::timeout(Duration::from_secs(5), harness.stop(queued_id))
        .await
        .context("stop did not answer while a start was queued")??;
    assert_ne!(
        stopped.workload_state(),
        v2::WorkloadState::NotFound,
        "stop reported a queued start as already gone: {}",
        stopped.message
    );

    holder.abort();
    queued.abort();
    harness.shutdown().await
}

/// A workload id is claimed before its images are fetched, so a stop arriving
/// while a start is still pulling finds the workload rather than a gap. It has
/// to: NOT_FOUND tells the operator the teardown is complete, so it drops the
/// record and the start goes on to run a workload nothing is tracking. The stop
/// answers promptly — the start owns the teardown and finishes it — so the
/// operator is neither misled nor left waiting out its own timeout.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn a_stop_during_a_start_reports_the_workload() -> Result<()> {
    let harness = setup().await?;
    let workload_id = "washlet-api-e2e-stop-races-start";

    let registry = StallingRegistry::bind().await?;

    let start = registry.spawn_start(&harness, workload_id);

    wait_for(Duration::from_secs(10), || registry.reached() > 0)
        .await
        .context("the start never reached the stalling registry")?;

    let stopped = tokio::time::timeout(Duration::from_secs(5), harness.stop(workload_id))
        .await
        .context("stop did not answer while a start was in flight")??;
    assert_ne!(
        stopped.workload_state(),
        v2::WorkloadState::NotFound,
        "stop reported a workload that is on its way up as already gone: {}",
        stopped.message
    );

    // And a status in the same window reports it too, rather than answering
    // for an id the host does not know yet.
    let observed = tokio::time::timeout(Duration::from_secs(5), harness.status(workload_id))
        .await
        .context("status did not answer while a start was in flight")??;
    assert_ne!(
        observed.workload_state(),
        v2::WorkloadState::NotFound,
        "status reported a workload that is on its way up as missing: {}",
        observed.message
    );

    start.abort();
    harness.shutdown().await
}

/// Host registration contract: the published heartbeat (which the operator's
/// host controller consumes to create Host CRDs) and the `heartbeat` RPC
/// (which reconciles refresh from) carry the host identity, the `hostgroup`
/// label placement matches on, and the environment recorded verbatim for
/// tenant attribution. The workload count tracks running workloads.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn heartbeat_reports_identity_and_workload_count() -> Result<()> {
    let mut harness = setup().await?;

    let published = tokio::time::timeout(Duration::from_secs(10), harness.heartbeat_sub.next())
        .await
        .context("no heartbeat published within 10s")?
        .context("heartbeat subscription closed")?;
    let published: v2::HostHeartbeat = serde_json::from_slice(&published.payload)
        .context("failed to deserialize published heartbeat")?;
    assert_eq!(published.id, harness.host_id);
    assert_eq!(
        published.labels.get("hostgroup").map(String::as_str),
        Some(HOST_GROUP)
    );
    assert_eq!(published.environment, ENVIRONMENT);
    assert_eq!(published.workload_count, 0);

    let workload_id = "washlet-api-e2e-heartbeat";
    let started = harness.start(&empty_start_request(workload_id)).await?;
    assert_eq!(
        started.workload_state(),
        v2::WorkloadState::Running,
        "start should run: {}",
        started.message
    );

    let refreshed = harness.heartbeat().await?;
    assert_eq!(refreshed.id, harness.host_id);
    assert_eq!(refreshed.workload_count, 1);

    harness.shutdown().await
}

/// An ingress accept loop that ends has to end the host with it.
///
/// The loop is spawned detached and nothing restarts it, so a host that only
/// logged the exit would hold every workload it was given and keep
/// heartbeating — the operator sees a healthy host — while serving no HTTP for
/// the rest of its life. Stopping is what gets those workloads onto a host that
/// can serve them; they are lost either way.
///
/// Stopping the ingress directly is the same exit an error or a panic takes:
/// `AcceptingGuard` drops however the loop ends.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn a_stopped_ingress_stops_the_host() -> Result<()> {
    let mut harness = TestHarness::builder().with_ingress().start().await?;
    let ingress = harness
        .ingress
        .clone()
        .context("the harness was built with an ingress")?;

    // Serving normally first, so what follows is the ingress dying and not a
    // host that never came up.
    harness.heartbeat().await?;
    ingress.stop().await.context("failed to stop the ingress")?;

    // Nothing here asks the host to shut down — awaiting the cleanup future
    // would. It has to end on its own, and it unsubscribes from its API subject
    // on the way out, so an unanswered request is the host gone rather than the
    // host busy.
    tokio::time::timeout(COMMAND_DRAIN_TIMEOUT + ABANDON_MARGIN, async {
        loop {
            let probe = v2::WorkloadStatusRequest {
                workload_id: "washlet-api-e2e-ingress-probe".to_string(),
            };
            let answered: Result<v2::WorkloadStatusResponse> = rpc(
                &harness.api_client,
                harness.subject("workload.status"),
                &probe,
            )
            .await;
            if answered.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("the host kept serving its API after its ingress stopped accepting")?;

    // Only now, so this joins the finished loop rather than racing a shutdown
    // request against it.
    let stopped = tokio::time::timeout(
        COMMAND_DRAIN_TIMEOUT + ABANDON_MARGIN,
        &mut harness.shutdown,
    )
    .await
    .context("the host did not finish stopping after its ingress stopped accepting")?;

    let err = stopped.expect_err("a host that lost its ingress must not report a clean stop");
    let message = format!("{err:#}");
    assert!(
        message.contains("ingress"),
        "the error has to name what ended the host, got: {message}"
    );
    Ok(())
}

/// A shutdown asked for at the same moment must not mask a dead ingress.
///
/// `wash host` watches the same accept loop, so it requests a shutdown as soon
/// as the loop ends — both `select!` branches in the command loop go ready at
/// once, and it picks between them at random. Reporting a clean stop for a host
/// that lost its ingress is the one thing this must not do, and it would do it
/// about half the time if the branch that fired were the evidence.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn a_shutdown_racing_a_dead_ingress_still_reports_the_ingress() -> Result<()> {
    let mut harness = TestHarness::builder().with_ingress().start().await?;
    let ingress = harness
        .ingress
        .clone()
        .context("the harness was built with an ingress")?;

    harness.heartbeat().await?;
    ingress.stop().await.context("failed to stop the ingress")?;

    // Deliberately no wait: awaiting the cleanup future is what asks for the
    // shutdown, so this is the race itself rather than a test around it.
    let stopped = tokio::time::timeout(
        COMMAND_DRAIN_TIMEOUT + ABANDON_MARGIN,
        &mut harness.shutdown,
    )
    .await
    .context("the host did not stop after its ingress stopped accepting")?;

    let err = stopped
        .expect_err("a shutdown racing a dead ingress must still report the ingress, not success");
    let message = format!("{err:#}");
    assert!(
        message.contains("ingress"),
        "the error has to name what ended the host, got: {message}"
    );
    Ok(())
}

/// Shutdown waits for the commands already running — but a start stalled on an
/// unreachable registry runs to its own pull timeout, which is minutes. Waiting
/// that out means the pod is killed before `host.stop()` unbinds anything, so
/// the drain is bounded and whatever outlasts it is abandoned.
#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL; run with `cargo test --include-ignored`"]
async fn shutdown_abandons_a_start_that_outlasts_the_drain() -> Result<()> {
    let mut harness = setup().await?;
    let registry = StallingRegistry::bind().await?;

    let start = registry.spawn_start(&harness, "washlet-api-e2e-stalled-shutdown");
    wait_for(Duration::from_secs(10), || registry.reached() > 0)
        .await
        .context("no start reached the stalling registry")?;

    // Awaited here rather than through `TestHarness::shutdown` so the elapsed
    // time covers the drain alone, not the container teardown behind it.
    let began = std::time::Instant::now();
    let stopped = (&mut harness.shutdown).await;
    let drained_in = began.elapsed();
    start.abort();
    stopped.context("shutdown failed with a start still in flight")?;

    assert!(
        drained_in >= COMMAND_DRAIN_TIMEOUT,
        "shutdown gave the start in flight {drained_in:?}, short of the {COMMAND_DRAIN_TIMEOUT:?} drain"
    );
    assert!(
        drained_in < COMMAND_DRAIN_TIMEOUT + ABANDON_MARGIN,
        "shutdown held for {drained_in:?} on a start stalled at its registry; \
         it must abandon the start once the {COMMAND_DRAIN_TIMEOUT:?} drain is up"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn registration_waits_for_the_broker_before_the_first_request() -> Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    wash_runtime::init_crypto();
    let (_container, url) = nats_endpoint().await?;
    let address = reqwest::Url::parse(&url)?;
    let endpoint = (
        address.host_str().context("missing NATS host")?.to_string(),
        address.port().unwrap_or(4222),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let proxy_addr = listener.local_addr()?;
    let reached = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let proxy = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let reached = reached.clone();
        let release = release.clone();
        async move {
            let (downstream, _) = listener.accept().await?;
            let upstream = tokio::net::TcpStream::connect(endpoint).await?;
            let (mut down_r, mut down_w) = downstream.into_split();
            let (mut up_r, mut up_w) = upstream.into_split();
            let to_client = async { tokio::io::copy(&mut up_r, &mut down_w).await };
            let to_server = async {
                let mut buffer = [0; 65536];
                let mut held = false;
                loop {
                    let count = down_r.read(&mut buffer).await?;
                    if count == 0 {
                        break;
                    }
                    if !held && buffer[..count].windows(4).any(|bytes| bytes == b"SUB ") {
                        held = true;
                        reached.add_permits(1);
                        let permit = release.acquire().await?;
                        permit.forget();
                    }
                    up_w.write_all(&buffer[..count]).await?;
                }
                anyhow::Ok(())
            };
            tokio::select! {
                result = to_client => { result?; }

                result = to_server => { result?; }
            }
            anyhow::Ok(())
        }
    }));
    let client = Arc::new(async_nats::connect(format!("nats://{proxy_addr}")).await?);
    let operator = async_nats::connect(url).await?;
    let host = HostBuilder::default().build()?.start().await?;
    let attach = tokio::spawn(AttachedHostControl::builder(host.clone(), client).attach());
    let permit = tokio::time::timeout(Duration::from_secs(2), reached.acquire()).await??;
    permit.forget();
    assert!(
        !attach.is_finished(),
        "attach returned before the server saw SUB"
    );
    release.add_permits(1);
    let control = tokio::time::timeout(Duration::from_secs(2), attach).await???;
    let beat: v2::HostHeartbeat = rpc(&operator, rpc_subject(host.id(), "heartbeat"), &()).await?;
    assert_eq!(beat.id, host.id());
    control.shutdown().await?;
    host.stop().await?;
    drop(proxy);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn a_second_attachment_cannot_bypass_the_first_handlers_policy() -> Result<()> {
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let first = AttachedHostControl::builder(host.clone(), nats.clone())
        .with_handler(Arc::new(AttachedPolicy))
        .attach()
        .await?;
    let error = AttachedHostControl::builder(host.clone(), nats.clone())
        .attach()
        .await
        .err()
        .context("a second controller was admitted")?;
    assert!(error.to_string().contains("active control attachment"));
    let response: v2::WorkloadStartResponse = rpc(
        &operator,
        rpc_subject(host.id(), "workload.start"),
        &empty_start_request("denied"),
    )
    .await?;
    assert_eq!(
        status_of(response.workload_status)?.workload_state(),
        v2::WorkloadState::Error
    );
    assert_eq!(
        host.workload_status(wash_runtime::types::WorkloadStatusRequest {
            workload_id: "denied".into(),
        })
        .await?
        .workload_status
        .workload_state,
        wash_runtime::types::WorkloadState::NotFound
    );
    first.shutdown().await?;
    let next = AttachedHostControl::builder(host.clone(), nats)
        .attach()
        .await?;
    next.shutdown().await?;
    host.stop().await
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn continuously_ready_timers_do_not_starve_commands() -> Result<()> {
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let control = AttachedHostControl::builder(host.clone(), nats)
        .with_heartbeat_interval(Duration::from_nanos(1))
        .attach()
        .await?;
    for _ in 0..20 {
        let beat: v2::HostHeartbeat = tokio::time::timeout(
            Duration::from_secs(1),
            rpc(&operator, rpc_subject(host.id(), "heartbeat"), &()),
        )
        .await??;
        assert_eq!(beat.id, host.id());
    }
    control.shutdown().await?;
    host.stop().await
}

struct GatedStarts {
    entered: std::sync::atomic::AtomicUsize,
    gate: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl HostCommandHandler for GatedStarts {
    async fn start(
        &self,
        defaults: &HostControlDefaults,
        request: v2::WorkloadStartRequest,
    ) -> Result<v2::WorkloadStartResponse> {
        self.entered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let permit = self.gate.acquire().await?;
        permit.forget();
        defaults.start(request).await
    }
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn pending_starts_are_bounded_and_queries_remain_responsive() -> Result<()> {
    use wash_runtime::washlet::MAX_PENDING_STARTS;
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let handler = Arc::new(GatedStarts {
        entered: std::sync::atomic::AtomicUsize::new(0),
        gate: tokio::sync::Semaphore::new(0),
    });
    let control = AttachedHostControl::builder(host.clone(), nats)
        .with_max_concurrent_starts(1)
        .with_handler(handler.clone())
        .attach()
        .await?;
    let inbox = operator.new_inbox();
    let mut responses = operator.subscribe(inbox.clone()).await?;
    for index in 0..MAX_PENDING_STARTS * 2 {
        operator
            .publish_with_reply(
                rpc_subject(host.id(), "workload.start"),
                inbox.clone(),
                serde_json::to_vec(&empty_start_request(&format!("bounded-{index}")))?.into(),
            )
            .await?;
    }
    wait_for(Duration::from_secs(2), || {
        handler.entered.load(std::sync::atomic::Ordering::SeqCst) == MAX_PENDING_STARTS
    })
    .await?;
    // Published after the starts on the same connection, so its reply means
    // the loop has read every one of them — and a stop is answered however
    // full the loop is.
    let stop: v2::WorkloadStopResponse = rpc(
        &operator,
        rpc_subject(host.id(), "workload.stop"),
        &v2::WorkloadStopRequest {
            workload_id: "unrelated".into(),
        },
    )
    .await?;
    assert_eq!(
        status_of(stop.workload_status)?.workload_state(),
        v2::WorkloadState::NotFound
    );
    let beat: v2::HostHeartbeat = rpc(&operator, rpc_subject(host.id(), "heartbeat"), &()).await?;
    assert_eq!(beat.id, host.id());
    // The starts past the limit were shed without an answer. A reply of any
    // kind would be read as the workload's own state: the operator records a
    // start it gets an answer to as placed, and never sends it again.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), responses.next())
            .await
            .is_err(),
        "a start the host had no room for was answered"
    );
    for index in MAX_PENDING_STARTS..MAX_PENDING_STARTS * 2 {
        assert_eq!(
            host.workload_status(wash_runtime::types::WorkloadStatusRequest {
                workload_id: format!("bounded-{index}"),
            })
            .await?
            .workload_status
            .workload_state,
            wash_runtime::types::WorkloadState::NotFound
        );
    }
    handler.gate.add_permits(MAX_PENDING_STARTS);
    for _ in 0..MAX_PENDING_STARTS {
        let msg = tokio::time::timeout(Duration::from_secs(5), responses.next())
            .await?
            .context("reply subscription closed")?;
        let response: v2::WorkloadStartResponse = serde_json::from_slice(&msg.payload)?;
        assert_eq!(
            status_of(response.workload_status)?.workload_state(),
            v2::WorkloadState::Running
        );
    }
    assert_eq!(
        handler.entered.load(std::sync::atomic::Ordering::SeqCst),
        MAX_PENDING_STARTS
    );
    // A caller that timed out on a shed start retries it, and now there is room.
    handler.gate.add_permits(1);
    let retried: v2::WorkloadStartResponse = rpc(
        &operator,
        rpc_subject(host.id(), "workload.start"),
        &empty_start_request(&format!("bounded-{MAX_PENDING_STARTS}")),
    )
    .await?;
    assert_eq!(
        status_of(retried.workload_status)?.workload_state(),
        v2::WorkloadState::Running
    );
    control.shutdown().await?;
    host.stop().await
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn dropping_real_control_aborts_commands_and_releases_its_lease() -> Result<()> {
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let handler = Arc::new(StallingPolicy {
        entered: tokio::sync::Notify::new(),
        cancelled: std::sync::atomic::AtomicBool::new(false),
    });
    let control = AttachedHostControl::builder(host.clone(), nats.clone())
        .with_handler(handler.clone())
        .attach()
        .await?;
    operator
        .publish(
            rpc_subject(host.id(), "workload.start"),
            serde_json::to_vec(&empty_start_request("dropped"))?.into(),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(2), handler.entered.notified()).await?;
    drop(control);
    wait_for(Duration::from_secs(2), || {
        handler.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await?;
    let replacement = AttachedHostControl::builder(host.clone(), nats)
        .attach()
        .await?;
    // Poll and cancel a real shutdown wait, then let concurrent callers finish it.
    assert!(replacement.shutdown().now_or_never().is_none());
    let (left, right) = tokio::join!(replacement.shutdown(), replacement.shutdown());
    left?;
    right?;
    host.stop().await
}

struct PanicOnRelease {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl HostCommandHandler for PanicOnRelease {
    async fn start(
        &self,
        _defaults: &HostControlDefaults,
        _request: v2::WorkloadStartRequest,
    ) -> Result<v2::WorkloadStartResponse> {
        self.entered.notify_one();
        self.release.notified().await;
        std::panic::resume_unwind(Box::new("deliberate regression-test panic"))
    }
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn a_handler_panic_during_the_real_drain_is_reported() -> Result<()> {
    let (_container, nats, operator) = nats_clients().await?;
    let host = HostBuilder::default().build()?.start().await?;
    let handler = Arc::new(PanicOnRelease {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let control = AttachedHostControl::builder(host.clone(), nats)
        .with_handler(handler.clone())
        .attach()
        .await?;
    operator
        .publish(
            rpc_subject(host.id(), "workload.start"),
            serde_json::to_vec(&empty_start_request("panic"))?.into(),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(2), handler.entered.notified()).await?;
    let shutdown = tokio::spawn(async move { control.shutdown().await });
    // Observe the server processing UNSUB while the handler is still blocked.
    // Its subsequent panic must be collected by the shutdown drain.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(Err(error)) = tokio::time::timeout(
                Duration::from_millis(20),
                operator.request(rpc_subject(host.id(), "heartbeat"), Vec::new().into()),
            )
            .await
                && error.kind() == async_nats::RequestErrorKind::NoResponders
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    handler.release.notify_one();
    let error = shutdown
        .await?
        .err()
        .context("panic was reported as clean shutdown")?;
    assert!(error.to_string().contains("command task failed"));
    assert_eq!(host.heartbeat().await?.id, host.id());
    host.stop().await
}

#[tokio::test]
#[ignore = "requires Docker (NATS) or NATS_URL"]
async fn a_cluster_host_routes_commands_through_its_handler() -> Result<()> {
    let harness = TestHarness::builder()
        .with_handler(Arc::new(AttachedPolicy))
        .start()
        .await?;
    let denied = harness.start(&empty_start_request("denied")).await?;
    assert_eq!(denied.message, "admission denied");
    let started = harness.start(&empty_start_request("owned-1")).await?;
    assert_eq!(
        started.workload_state(),
        v2::WorkloadState::Running,
        "{}",
        started.message
    );
    harness.shutdown().await
}
