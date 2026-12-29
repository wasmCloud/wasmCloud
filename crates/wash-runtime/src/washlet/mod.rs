use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::component_source::{ComponentSource, LoadedComponent};
use crate::host::{Host, HostApi, HostConfig, WorkloadReservation};
use crate::oci::{self, OciConfig};
use crate::plugin::HostPlugin;
use anyhow::{Context as _, anyhow};
use async_trait::async_trait;
use futures::{FutureExt as _, StreamExt as _};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{debug, error, info, instrument, warn};

pub const HOST_API_PREFIX: &str = "runtime.host";
pub const OPERATOR_API_PREFIX: &str = "runtime.operator";

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

const CLEANUP_INTERVAL: Duration = Duration::from_secs(300);
const CLEANUP_AGE: Duration = Duration::from_secs(3600);

const CONTROL_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum accepted start commands, including starts waiting for a native permit.
pub const MAX_PENDING_STARTS: usize = 64;
const MAX_PENDING_QUERIES: usize = 64;
const MAX_PENDING_REPLIES: usize = MAX_PENDING_STARTS + MAX_PENDING_QUERIES;

fn attachment_shutdown_timeout() -> Duration {
    attachment_shutdown_budget(crate::timeouts::plugin_stop())
}

/// Covers every bounded shutdown step, including cleanup grace and scheduling slack.
fn attachment_shutdown_budget(plugin_stop: Duration) -> Duration {
    CONTROL_IO_TIMEOUT * 2
        + COMMAND_DRAIN_TIMEOUT
        + COMMAND_ABORT_TIMEOUT
        + plugin_stop
        + Duration::from_secs(2)
}

/// Built-in workload operations on the same host as the control loop.
/// A handler can add policy or logging and then delegate to these methods.
#[derive(Clone)]
pub struct HostControlDefaults {
    host: Arc<Host>,
    starts: Arc<tokio::sync::Semaphore>,
    /// Status lookups in flight across every `workload.status.batch` request.
    /// A batch holds one query admission slot, so without a shared pool its
    /// lookups would multiply the admission limit.
    batch_lookups: Arc<tokio::sync::Semaphore>,
    _control: Option<Arc<crate::host::HostControlLease>>,
}

impl HostControlDefaults {
    /// Perform the runtime's normal reservation, OCI pull and workload start.
    pub async fn start(
        &self,
        request: types::v2::WorkloadStartRequest,
    ) -> anyhow::Result<types::v2::WorkloadStartResponse> {
        workload_start(
            self.host.as_ref(),
            request,
            self.host.config(),
            &self.starts,
        )
        .await
    }

    /// Perform the runtime's normal stop.
    pub async fn stop(
        &self,
        request: types::v2::WorkloadStopRequest,
    ) -> anyhow::Result<types::v2::WorkloadStopResponse> {
        workload_stop(self.host.as_ref(), request).await
    }

    /// Perform the runtime's normal status lookup.
    pub async fn status(
        &self,
        request: types::v2::WorkloadStatusRequest,
    ) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
        workload_status(self.host.as_ref(), request).await
    }

    /// Replace a running workload's scheduling lease.
    pub fn identity_renew(
        &self,
        request: types::v2::WorkloadIdentityRenewRequest,
    ) -> types::v2::WorkloadIdentityRenewResponse {
        identity_renew(self.host.as_ref(), request)
    }
}

/// Optional command customization. The default implementation of each method
/// delegates to the runtime; overrides can do work before or after delegation.
///
/// Each override is responsible for its product's admission and workload
/// ownership. Errors become typed workload error replies. Delegating to
/// [`HostControlDefaults::start`] reserves the workload id and then waits for
/// the host's start permit; an override that does work before delegating
/// bounds that work itself. The loop admits at most [`MAX_PENDING_STARTS`]
/// start tasks, including overrides. Stop and status never wait for a start permit.
///
/// A start or status the loop has no room for is not answered: its caller
/// times out and retries, as it does when the host is unreachable. An error
/// reply would name a workload this host never claimed, and a status would
/// report a running workload as failed. A stop is never shed.
///
/// Methods run concurrently and may be cancelled after the shutdown drain.
/// Keep side effects cancellation-safe; do not detach work from these futures.
#[async_trait]
pub trait HostCommandHandler: Send + Sync {
    async fn start(
        &self,
        defaults: &HostControlDefaults,
        request: types::v2::WorkloadStartRequest,
    ) -> anyhow::Result<types::v2::WorkloadStartResponse> {
        defaults.start(request).await
    }
    async fn stop(
        &self,
        defaults: &HostControlDefaults,
        request: types::v2::WorkloadStopRequest,
    ) -> anyhow::Result<types::v2::WorkloadStopResponse> {
        defaults.stop(request).await
    }
    async fn status(
        &self,
        defaults: &HostControlDefaults,
        request: types::v2::WorkloadStatusRequest,
    ) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
        defaults.status(request).await
    }
    async fn identity_renew(
        &self,
        defaults: &HostControlDefaults,
        request: types::v2::WorkloadIdentityRenewRequest,
    ) -> anyhow::Result<types::v2::WorkloadIdentityRenewResponse> {
        Ok(defaults.identity_renew(request))
    }
}

type ControlCompletion =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<(), Arc<anyhow::Error>>>>;

/// The runtime's NATS control loop attached to a caller-owned, already-started host.
/// Call [`Self::shutdown`] before stopping that host. Dropping this handle aborts
/// the loop and its tasks; graceful shutdown requires awaiting `shutdown`.
pub struct AttachedHostControl {
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    abort: AbortHandle,
    completion: ControlCompletion,
}

/// Configure control for an existing host without changing its engine,
/// plugins, ingress, or lifecycle ownership.
pub struct AttachedHostControlBuilder {
    host: Arc<Host>,
    nats_client: Arc<async_nats::Client>,
    options: HostControlLoopOptions,
}

impl AttachedHostControlBuilder {
    /// Override the hostgroup in control heartbeats only. Other labels and
    /// the environment still come from the caller's host.
    pub fn with_host_group(mut self, host_group: impl Into<String>) -> Self {
        self.options.host_group = Some(Arc::from(host_group.into()));
        self
    }

    /// Inject product admission and ownership for remote commands.
    pub fn with_handler(mut self, handler: Arc<dyn HostCommandHandler>) -> Self {
        self.options.handler = Some(handler);
        self
    }

    /// Set the heartbeat cadence. Zero retains the default interval.
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.options.heartbeat_interval = if interval.is_zero() {
            HEARTBEAT_INTERVAL
        } else {
            interval
        };
        self
    }

    /// Bound native starts, including handlers delegating to
    /// [`HostControlDefaults::start`]. Work before delegation is bounded by
    /// the handler. Zero is read as one, as it is for
    /// [`ClusterHostBuilder::with_max_concurrent_starts`].
    pub fn with_max_concurrent_starts(mut self, starts: usize) -> Self {
        self.options.max_concurrent_starts = starts.max(1);
        self
    }

    /// Schedule maintenance for the host's selected cache. Zero retains the
    /// default interval; a backend that needs no maintenance gets no timer.
    pub fn with_artifact_cleaner(mut self, frequency: Duration, max_age: Duration) -> Self {
        self.options.cleanup_interval = if frequency.is_zero() {
            CLEANUP_INTERVAL
        } else {
            frequency
        };
        self.options.cleanup_age = max_age;
        self
    }

    /// Beat this probe whenever the control loop turns.
    pub fn with_liveness(mut self, liveness: Arc<crate::host::probes::Liveness>) -> Self {
        self.options.liveness = Some(liveness);
        self
    }

    /// Verify the API subscription with a broker round trip before returning.
    /// The client must publish to `runtime.host.{id}.__control.ready` and
    /// subscribe to `runtime.host.{id}.>`, and must receive its own messages:
    /// one connected with `no_echo` never sees the marker and cannot attach.
    /// A broker that refuses either permission is reported as a timeout.
    /// Failure leaves the host running.
    pub async fn attach(self) -> anyhow::Result<AttachedHostControl> {
        self.options.validate()?;
        let control = self.host.acquire_control()?;
        let (subscription, pending) =
            subscribe_host(&self.host, &self.nats_client, self.options.startup_timeout).await?;
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = spawn_control_loop(
            self.host,
            self.nats_client,
            subscription,
            pending,
            control,
            shutdown_rx,
            self.options,
        );
        Ok(AttachedHostControl::new(shutdown_tx, task))
    }
}

impl AttachedHostControl {
    /// Configure a native control loop on the same running host. Defaults
    /// match `ClusterHost`; heartbeat labels come from the host unless overridden.
    pub fn builder(
        host: Arc<Host>,
        nats_client: Arc<async_nats::Client>,
    ) -> AttachedHostControlBuilder {
        AttachedHostControlBuilder {
            host,
            nats_client,
            options: HostControlLoopOptions::default(),
        }
    }

    /// Verify registration before returning, so the first request can be served.
    /// See [`AttachedHostControlBuilder::attach`] for the client's permissions.
    pub async fn attach(
        host: Arc<Host>,
        nats_client: Arc<async_nats::Client>,
        host_group: impl Into<String>,
        handler: Option<Arc<dyn HostCommandHandler>>,
    ) -> anyhow::Result<Self> {
        let mut builder = Self::builder(host, nats_client).with_host_group(host_group);
        if let Some(handler) = handler {
            builder = builder.with_handler(handler);
        }
        builder.attach().await
    }

    fn new(shutdown_tx: oneshot::Sender<()>, task: JoinHandle<anyhow::Result<()>>) -> Self {
        let abort = task.abort_handle();
        let completion = async move {
            task.await
                .context("host control task failed")
                .and_then(std::convert::identity)
                .map_err(Arc::new)
        }
        .boxed()
        .shared();
        Self {
            shutdown: Mutex::new(Some(shutdown_tx)),
            abort,
            completion,
        }
    }

    /// Observe an unexpected exit without requesting shutdown. Multiple
    /// observers receive the same result, and cancelling a wait is safe.
    pub async fn stopped(&self) -> anyhow::Result<()> {
        self.completion
            .clone()
            .await
            .map_err(|error| anyhow!("{error:#}"))
    }

    /// Stop subscriptions and drain or abort commands within the runtime's bounds.
    /// The caller's host remains running.
    ///
    /// Cancellation of this wait does not detach the loop; another call can
    /// finish waiting. Concurrent callers all await the same completion.
    /// A forced abort is an error. Native starts and stops retain their IDs until resource
    /// cleanup finishes; failed cleanup is retried by the host in the background, or at
    /// once by a workload stop, and the error names the workloads still being cleaned up.
    /// Custom handlers remain responsible for recovery of their own side effects.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.shutdown_within(attachment_shutdown_timeout()).await
    }

    async fn shutdown_within(&self, timeout: Duration) -> anyhow::Result<()> {
        if let Some(tx) = self
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(());
        }
        match tokio::time::timeout(timeout, self.stopped()).await {
            Ok(result) => result,
            Err(_) => {
                self.abort.abort();
                let _ = tokio::time::timeout(COMMAND_ABORT_TIMEOUT, self.stopped()).await;
                anyhow::bail!("attached host control did not stop within {timeout:?}");
            }
        }
    }
}

impl Drop for AttachedHostControl {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// How long the command loop may go quiet before it counts as stopped rather
/// than slow.
///
/// Three of whatever interval the host actually heartbeats on: the loop turns
/// at least once per interval, and a restart costs every workload on the host,
/// so this must not fire on one that is merely behind.
pub fn liveness_silence(heartbeat_interval: Duration) -> Duration {
    heartbeat_interval * 3
}
/// Most `workload.start` requests a host pulls and compiles at once, however
/// many cores it has. Past this the images held in memory cost more than the
/// extra parallelism buys.
const MAX_CONCURRENT_STARTS: usize = 4;
/// How long shutdown waits for in-flight commands before abandoning them.
///
/// A start stalled on an unreachable registry runs to its own pull timeout, and
/// waiting all of them out would hold shutdown for minutes — past the grace
/// period a terminating pod gets, so it is killed before `host.stop()` unbinds
/// anything. Better to abandon them and stop the host, which unbinds whatever
/// they had bound anyway.
/// Attached loops report abandoned commands as an error so the caller can
/// recover custom handler side effects. Cancelled native starts release their
/// reservations after resource cleanup, without stopping unrelated workloads.
pub const COMMAND_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an aborted command is given to unwind before the host stops
/// regardless.
///
/// Separate from, and shorter than, [`COMMAND_DRAIN_TIMEOUT`]: that one waits
/// for commands to *finish*, this one only for already-aborted ones to reach an
/// await and let go. Together they bound the whole shutdown, which has to fit
/// inside the pod's termination grace period with room left for
/// `Host::stop` to unbind the plugins.
pub const COMMAND_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

/// How many starts a host runs at once when nothing sets it.
///
/// Each permitted start ends in a Cranelift compile, and one compile spreads
/// itself over rayon's pool, so a permit is a floor on the cores it takes for
/// as long as it runs, not a ceiling — the pool's own size is what bounds the
/// rest. `available_parallelism` reads the cgroup quota a container is limited to,
/// and one core is left out of the count: a host that cannot poll its HTTP
/// accept loop or drain its NATS socket while it compiles is one Kubernetes
/// restarts out from under its workloads.
fn default_max_concurrent_starts() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| starts_for_cores(cores.get()))
}

/// [`default_max_concurrent_starts`] against a known core count.
fn starts_for_cores(cores: usize) -> usize {
    cores.saturating_sub(1).clamp(1, MAX_CONCURRENT_STARTS)
}

mod nats_auth;

pub use nats_auth::{AuthHook, NatsAuth};

pub mod types {
    // Committed generator output, with no handwritten runtime code: the
    // style, complexity, performance and suspicious groups are the
    // generator's to answer for. Correctness lints stay on.
    #[allow(clippy::style, clippy::complexity, clippy::perf, clippy::suspicious)]
    // Doc comments are copied from the .proto files, whose `<placeholders>`
    // are not HTML.
    #[allow(rustdoc::invalid_html_tags)]
    pub mod v2 {
        // Committed output of `cargo xtask generate-protos` — regenerate
        // after changing /proto/wasmcloud/runtime/v2.
        // Generated by [`tonic-prost-build`]
        include!("generated/wasmcloud.runtime.v2.rs");
        // Generated by [`pbjson-build`]
        include!("generated/wasmcloud.runtime.v2.serde.rs");

        impl std::fmt::Debug for WorkloadIdentity {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("WorkloadIdentity")
                    .field("identity_ref", &self.identity_ref)
                    .field(
                        "scheduling_lease_expires_at",
                        &self.scheduling_lease_expires_at,
                    )
                    .finish_non_exhaustive()
            }
        }

        impl std::fmt::Debug for WorkloadIdentityRenewRequest {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("WorkloadIdentityRenewRequest")
                    .field("workload_id", &self.workload_id)
                    .field(
                        "scheduling_lease_expires_at",
                        &self.scheduling_lease_expires_at,
                    )
                    .finish_non_exhaustive()
            }
        }
    }
}

#[derive(Default)]
pub struct ClusterHostBuilder {
    host_builder: crate::host::HostBuilder,
    nats_client: Option<Arc<async_nats::Client>>,
    host_group: Option<String>,
    host_name: Option<String>,
    environment: Option<String>,
    heartbeat_interval: Option<Duration>,
    cleanup_interval: Option<Duration>,
    cleanup_age: Option<Duration>,
    host_config: Option<HostConfig>,
    max_concurrent_starts: Option<usize>,
    liveness: Option<Arc<crate::host::probes::Liveness>>,
    handler: Option<Arc<dyn HostCommandHandler>>,
}

impl ClusterHostBuilder {
    /// The host ID used in control subjects.
    pub fn host_id(&self) -> &str {
        self.host_builder.id()
    }

    /// Sets the host ID; see [`HostBuilder::with_id`](crate::host::HostBuilder::with_id).
    pub fn with_host_id(mut self, id: impl Into<String>) -> anyhow::Result<Self> {
        self.host_builder = self.host_builder.with_id(id)?;
        Ok(self)
    }

    /// The interval this host will actually heartbeat on, resolved.
    ///
    /// Public so a caller sizing a liveness bound reads the number the host was
    /// built with rather than restating a default that can move underneath it.
    pub fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval.unwrap_or(HEARTBEAT_INTERVAL)
    }

    /// Beat `liveness` every time the command loop turns, so `/livez` answers
    /// from whether this host is still servicing its control plane rather than
    /// from whether a socket accepted.
    pub fn with_liveness(mut self, liveness: Arc<crate::host::probes::Liveness>) -> Self {
        self.liveness = Some(liveness);
        self
    }

    /// Inject product admission and ownership for remote commands, as
    /// [`AttachedHostControlBuilder::with_handler`] does for an attached host.
    pub fn with_handler(mut self, handler: Arc<dyn HostCommandHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    pub fn with_host_group(mut self, host_group: impl AsRef<str>) -> Self {
        self.host_group = Some(host_group.as_ref().into());
        self
    }

    pub fn with_host_name(mut self, host_name: impl AsRef<str>) -> Self {
        self.host_name = Some(host_name.as_ref().into());
        self
    }

    /// Sets the environment the host advertises in its heartbeat. For
    /// in-cluster host pods this is the pod's namespace (sourced from
    /// the downward API); for external hosts it is whatever identifier
    /// the operator wants to attribute the host to.
    pub fn with_environment(mut self, environment: impl AsRef<str>) -> Self {
        self.environment = Some(environment.as_ref().into());
        self
    }

    pub fn with_host_config(mut self, host_config: HostConfig) -> Self {
        self.host_config = Some(host_config);
        self
    }

    pub fn with_host_builder(mut self, host_builder: crate::host::HostBuilder) -> Self {
        self.host_builder = host_builder;
        self
    }

    pub fn with_nats_client(mut self, nats_client: Arc<async_nats::Client>) -> Self {
        self.nats_client = Some(nats_client);
        self
    }

    pub fn with_plugin<T: HostPlugin>(mut self, plugin: Arc<T>) -> anyhow::Result<Self> {
        self.host_builder = self.host_builder.with_plugin(plugin)?;
        Ok(self)
    }

    /// Sets the operator's plugin binding declarations. See
    /// [`crate::host::HostBuilder::with_plugin_bindings`].
    pub fn with_plugin_bindings(mut self, bindings: crate::plugin::PluginBindings) -> Self {
        self.host_builder = self.host_builder.with_plugin_bindings(bindings);
        self
    }

    /// Every native (non-component) plugin registered so far. See
    /// [`crate::host::HostBuilder::native_plugins`].
    #[cfg(feature = "host-component-plugins")]
    pub fn native_plugins(&self) -> std::collections::HashMap<&'static str, Arc<dyn HostPlugin>> {
        self.host_builder.native_plugins()
    }

    /// The HTTP handler registered so far, if any. See
    /// [`crate::host::HostBuilder::http_handler`].
    #[cfg(feature = "host-component-plugins")]
    pub fn http_handler(&self) -> Option<Arc<dyn crate::host::http::HostHandler>> {
        self.host_builder.http_handler()
    }

    /// Reference for a component plugin built before the cluster host.
    #[cfg(feature = "host-component-plugins")]
    pub fn host_ref(&self) -> crate::host::HostRef {
        self.host_builder.host_ref()
    }

    /// Registers the multiplexed plugin set. See
    /// [`crate::host::HostBuilder::with_multiplexed_plugins`].
    #[cfg(feature = "wasm_component_model_implements")]
    pub fn with_multiplexed_plugins(self) -> anyhow::Result<Self> {
        self.with_multiplexed_plugins_ignoring_discovered(false)
    }

    /// Registers multiplexed plugins with the host's NATS discovery policy.
    /// Pass the same value used for the host's [`NatsConnectionOptions`].
    /// See [`crate::host::HostBuilder::with_multiplexed_plugins_ignoring_discovered`].
    #[cfg(feature = "wasm_component_model_implements")]
    pub fn with_multiplexed_plugins_ignoring_discovered(
        mut self,
        ignore: bool,
    ) -> anyhow::Result<Self> {
        self.host_builder = self
            .host_builder
            .with_multiplexed_plugins_ignoring_discovered(ignore)?;
        Ok(self)
    }

    /// A zero frequency is read as unset and takes the default. Passing it on
    /// would panic `tokio::time::interval` inside the spawned task, where the
    /// host reports itself started and then serves nothing; clamping it to some
    /// tiny period instead trades that for the cleanup walking the OCI cache
    /// thousands of times a second, inline in the loop that serves requests.
    pub fn with_artifact_cleaner(mut self, frequency: Duration, max_age: Duration) -> Self {
        self.cleanup_interval = (!frequency.is_zero()).then_some(frequency);
        self.cleanup_age = Some(max_age);
        self
    }

    /// Sets how often the host publishes to `runtime.operator.heartbeat.{id}`.
    /// It has to stay well inside the operator's unreachable window, which
    /// deletes a host it has not heard from along with its workloads.
    /// Zero is read as unset and takes the default, for the same reason as
    /// [`ClusterHostBuilder::with_artifact_cleaner`].
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = (!interval.is_zero()).then_some(interval);
        self
    }

    /// Caps how many `workload.start` requests this host serves at once,
    /// overriding [`default_max_concurrent_starts`].
    /// Zero is raised to one: a host that cannot start anything is not a host.
    pub fn with_max_concurrent_starts(mut self, starts: usize) -> Self {
        self.max_concurrent_starts = Some(starts.max(1));
        self
    }

    pub fn with_engine(mut self, engine: crate::engine::Engine) -> Self {
        self.host_builder = self.host_builder.with_engine(engine);
        self
    }

    pub fn with_meters(mut self, meters: crate::observability::Meters) -> Self {
        self.host_builder = self.host_builder.with_meters(meters);
        self
    }

    pub fn with_http_handler(
        mut self,
        http_handler: Arc<dyn crate::host::http::HostHandler>,
    ) -> Self {
        self.host_builder = self.host_builder.with_http_handler(http_handler);
        self
    }

    /// Let workload services publish declared ports; see
    /// [`crate::host::HostBuilder::with_publish_config`].
    #[must_use]
    pub fn with_publish_config(mut self, config: Arc<crate::host::ports::PublishConfig>) -> Self {
        self.host_builder = self.host_builder.with_publish_config(config);
        self
    }

    pub fn build(self) -> anyhow::Result<ClusterHost> {
        let Some(nats_client) = self.nats_client else {
            anyhow::bail!("nats_client is required");
        };
        let Some(host_group) = self.host_group else {
            anyhow::bail!("host_group is required");
        };

        let mut builder = self
            .host_builder
            .with_label("hostgroup", host_group.clone());

        if let Some(host_name) = self.host_name {
            builder = builder.with_hostname(host_name)
        }

        if let Some(environment) = self.environment {
            builder = builder.with_environment(environment);
        }

        if let Some(host_config) = self.host_config {
            builder = builder.with_config(host_config);
        }

        let heartbeat_interval = self.heartbeat_interval.unwrap_or(HEARTBEAT_INTERVAL);
        let host = builder.build()?;
        Ok(ClusterHost {
            prepared_host: host,
            nats_client,
            heartbeat_interval,
            cleanup_interval: self.cleanup_interval.unwrap_or(CLEANUP_INTERVAL),
            cleanup_age: self.cleanup_age.unwrap_or(CLEANUP_AGE),
            max_concurrent_starts: self
                .max_concurrent_starts
                .unwrap_or_else(default_max_concurrent_starts),
            liveness: self.liveness,
            handler: self.handler,
        })
    }
}

/// Why the command loop stopped turning. All run the same shutdown; they
/// differ only in what the host reports afterwards.
enum Ended {
    /// The cleanup future was awaited.
    Requested,
    /// The HTTP ingress' accept loop returned.
    IngressStopped,
    /// A command task panicked or was cancelled.
    CommandPanicked(tokio::task::JoinError),
    /// The NATS API subscription ended and cannot serve further commands.
    SubscriptionClosed,
    /// The reply publisher returned while the loop still held its queue, so
    /// commands would run and never be answered.
    ReplyPublisherStopped,
}

/// A host that owns its lifecycle and serves the NATS control API. Its NATS
/// user must be allowed to subscribe to `runtime.host.{id}.>`, publish to
/// `runtime.host.{id}.__control.ready`, `runtime.operator.heartbeat.{id}` and
/// request reply subjects, and must receive its own messages; see
/// [`ClusterHost::start`].
pub struct ClusterHost {
    prepared_host: Host,
    nats_client: Arc<async_nats::Client>,
    heartbeat_interval: Duration,
    cleanup_interval: Duration,
    cleanup_age: Duration,
    max_concurrent_starts: usize,
    liveness: Option<Arc<crate::host::probes::Liveness>>,
    handler: Option<Arc<dyn HostCommandHandler>>,
}

struct HostControlLoopOptions {
    handler: Option<Arc<dyn HostCommandHandler>>,
    host_group: Option<Arc<str>>,
    heartbeat_interval: Duration,
    cleanup_interval: Duration,
    cleanup_age: Duration,
    max_concurrent_starts: usize,
    liveness: Option<Arc<crate::host::probes::Liveness>>,
    stop_host: bool,
    /// How long registration may wait for the broker to echo its marker.
    startup_timeout: Duration,
}

impl Default for HostControlLoopOptions {
    fn default() -> Self {
        Self {
            handler: None,
            host_group: None,
            heartbeat_interval: HEARTBEAT_INTERVAL,
            cleanup_interval: CLEANUP_INTERVAL,
            cleanup_age: CLEANUP_AGE,
            max_concurrent_starts: default_max_concurrent_starts(),
            liveness: None,
            stop_host: false,
            startup_timeout: CONTROL_STARTUP_TIMEOUT,
        }
    }
}

impl HostControlLoopOptions {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.max_concurrent_starts <= tokio::sync::Semaphore::MAX_PERMITS,
            "max_concurrent_starts exceeds the semaphore limit"
        );
        Ok(())
    }
}

struct OwnedHostStartup(Option<Arc<Host>>);

impl Drop for OwnedHostStartup {
    fn drop(&mut self) {
        let Some(host) = self.0.take() else {
            return;
        };
        // Spawning needs a runtime, and panicking here would do so inside a
        // destructor; a start future dropped off the runtime leaves the host
        // to its owner.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            error!("control startup dropped outside the runtime; the started host was not stopped");
            return;
        };
        runtime.spawn(async move {
            if let Err(error) = host.stop().await {
                error!(%error, "failed to stop host after cancelled control startup");
            }
        });
    }
}

fn control_ready_subject(host_id: &str) -> String {
    rpc_subject(host_id, "__control.ready")
}

/// Observe our marker through the subscription being verified. SUB and PUB
/// share a connection, so receiving it proves the broker processed the SUB.
/// A rejected wildcard cannot be masked by a separate, permitted subscription.
async fn verify_subscription(
    subscription: &mut async_nats::Subscriber,
    nats_client: &async_nats::Client,
    host_id: &str,
) -> anyhow::Result<VecDeque<async_nats::Message>> {
    let subject = control_ready_subject(host_id);
    let marker = uuid::Uuid::new_v4().to_string();
    nats_client
        .publish(subject.clone(), marker.clone().into())
        .await
        .context("failed to publish host API registration marker")?;
    let mut pending = VecDeque::new();
    let mut shed = 0usize;
    while let Some(message) = subscription.next().await {
        if message.subject.as_str() == subject && message.payload.as_ref() == marker.as_bytes() {
            if shed > 0 {
                warn!(
                    shed,
                    "dropped commands that arrived during host API registration; \
                     their callers will retry"
                );
            }
            return Ok(pending);
        }
        // Shed the way the running loop does rather than fail the
        // registration: a busy control plane is no reason to refuse to attach.
        // Stops are kept: the operator retries one that goes unanswered only
        // while the host still heartbeats, and gives up on it otherwise, so
        // a shed stop can mean a workload left running with nobody tracking it.
        if pending.len() < MAX_PENDING_REPLIES || command_name(&message) == "workload.stop" {
            pending.push_back(message);
        } else {
            shed += 1;
        }
    }
    anyhow::bail!("host API subscription closed during registration")
}

async fn control_barrier(host_id: &str, client: &async_nats::Client) -> anyhow::Result<()> {
    let mut subscription = client.subscribe(control_ready_subject(host_id)).await?;
    verify_subscription(&mut subscription, client, host_id).await?;
    subscription.unsubscribe().await?;
    client
        .flush()
        .await
        .context("failed to flush control barrier unsubscribe")
}

fn control_interval(interval: Duration) -> tokio::time::Interval {
    let mut timer = tokio::time::interval(interval);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer
}

async fn subscribe_host(
    host: &Host,
    nats_client: &async_nats::Client,
    timeout: Duration,
) -> anyhow::Result<(async_nats::Subscriber, VecDeque<async_nats::Message>)> {
    tokio::time::timeout(timeout, async {
        let mut subscription = nats_client
            .subscribe(host_subject(host.id()))
            .await
            .context("failed to subscribe for API requests")?;
        let pending = verify_subscription(&mut subscription, nats_client, host.id())
            .await
            .context("failed to verify host API subscription")?;
        Ok((subscription, pending))
    })
    .await
    // A broker that refuses the SUB or the marker says so on the connection,
    // not to this call, so a refusal looks the same from here as a marker that
    // never comes back. Name every cause the caller can act on.
    .with_context(|| {
        format!(
            "timed out registering host API subscription after {timeout:?}; check that the \
             NATS client is connected, may subscribe to `{}` and publish to `{}`, and was \
             not connected with `no_echo`",
            host_subject(host.id()),
            control_ready_subject(host.id()),
        )
    })?
}

fn spawn_control_loop(
    host: Arc<Host>,
    nats_client: Arc<async_nats::Client>,
    mut api_subscription: async_nats::Subscriber,
    mut pending: VecDeque<async_nats::Message>,
    control: Arc<crate::host::HostControlLease>,
    mut one_shot_rx: oneshot::Receiver<()>,
    options: HostControlLoopOptions,
) -> JoinHandle<anyhow::Result<()>> {
    let HostControlLoopOptions {
        handler,
        host_group,
        heartbeat_interval,
        cleanup_interval,
        cleanup_age,
        max_concurrent_starts,
        liveness,
        stop_host,
        startup_timeout: _,
    } = options;
    let host_id = host.id().to_string();
    tokio::task::spawn(async move {
        let heartbeat_subject = heartbeat_subject(&host_id);
        let mut heartbeat_timer = control_interval(heartbeat_interval);

        // Only `workload.start` waits on this permit; stops and status
        // never do, so neither queues behind a pull.
        let starts = Arc::new(tokio::sync::Semaphore::new(max_concurrent_starts));
        let defaults = HostControlDefaults {
            host: host.clone(),
            starts: starts.clone(),
            batch_lookups: Arc::new(tokio::sync::Semaphore::new(STATUS_BATCH_CONCURRENCY)),
            _control: Some(control),
        };
        // Commands run as their own tasks, so shutdown has to wait for
        // them before this loop or an attached host's owner stops the
        // host. `host.stop()` unbinds every plugin; a start running past
        // it would bind against stopped plugins.
        let mut commands = tokio::task::JoinSet::new();
        let mut background = tokio::task::JoinSet::new();
        let start_slots = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_STARTS));
        let query_slots = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_QUERIES));
        // One publisher and a bounded queue prevent disconnected NATS from
        // turning answered commands into unbounded reply tasks.
        let (replies, mut reply_rx) = tokio::sync::mpsc::channel::<ApiReply>(MAX_PENDING_REPLIES);
        let reply_client = Arc::clone(&nats_client);
        let mut publisher = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            while let Some((subject, bytes)) = reply_rx.recv().await {
                if let Err(error) = reply_client.publish(subject, bytes.into()).await {
                    error!(%error, "failed to publish API response");
                }
            }
        }));
        let mut publisher_finished = false;
        // Whether the last start or status found no room, so a run of shed
        // commands is reported once rather than once each.
        let mut shedding = false;

        let cache = host.oci_cache();
        let mut oci_cleanup = cache
            .oci_needs_maintenance()
            .then(|| (cache, control_interval(cleanup_interval)));

        // Heartbeats and cache cleanup run as their own tasks, for the
        // reason commands already do: `select!` runs one branch to
        // completion, so anything awaited in one stops the loop turning
        // — and the loop turning is the whole of what `/livez` reports.
        //
        // A heartbeat publish ends in a send on async-nats' bounded
        // command channel, which stops draining while NATS is
        // unreachable. Awaited here, an outage would hold the loop past
        // the liveness budget and the kubelet would restart the host:
        // every workload on it lost, every host in the fleet at once
        // because they all watch the same NATS, and none of it a thing
        // a restart can fix. Cache cleanup is a filesystem walk, the
        // same shape with a slower fuse.
        //
        // One at a time each, and a tick that finds the previous still
        // running is dropped rather than queued: a heartbeat that has
        // not gone out is not improved by a second behind it, and two
        // in flight can arrive out of order. The permit lives in the
        // task, so it comes back however the task ends.
        let heartbeat_slot = Arc::new(tokio::sync::Semaphore::new(1));
        let cleanup_slot = Arc::new(tokio::sync::Semaphore::new(1));

        // Built once and pinned rather than rebuilt every turn, over an
        // owned handle so the shutdown after the loop can still consume
        // `host`.
        let http_handler = Arc::clone(&host.http_handler);
        let mut ingress_stopped = std::pin::pin!(async move { http_handler.stopped().await });

        let ended = loop {
            // Every turn, whichever branch woke it. The heartbeat timer
            // alone guarantees one per interval, so silence here means
            // the loop itself has stopped — which is what `/livez`
            // reports and the only thing worth a restart.
            if let Some(liveness) = &liveness {
                liveness.beat();
            }
            tokio::select! {
                biased;

                // Shutdown signal
                _ = &mut one_shot_rx => break Ended::Requested,

                // The accept loop returned and nothing restarts it, so
                // this host would hold every workload it was given,
                // keep heartbeating, and serve no HTTP for as long as
                // it runs. Stop an owned host or report the failure
                // to an attached host's owner.
                () = &mut ingress_stopped => break Ended::IngressStopped,

                ended = async {
                    // Fairly choose work even when a short timer is always ready.
                    // Shutdown and ingress failure retain priority in the outer select.
                    tokio::select! {
                        // Native starts own cancellation cleanup. A handler panic
                        // still ends control so its owner can recover custom effects.
                        Some(finished) = commands.join_next() => {
                            if let Err(e) = finished {
                                return Some(Ended::CommandPanicked(e));
                            }
                        }

                        Some(finished) = background.join_next() => {
                            if let Err(error) = finished {
                                error!(%error, "host control background task failed");
                            }
                        }

                        // Cache maintenance
                        cache = next_cache_cleanup(&mut oci_cleanup) => {
                            if let Ok(slot) = Arc::clone(&cleanup_slot).try_acquire_owned() {
                                let age = cleanup_age;
                                background.spawn(async move {
                                    let _slot = slot;
                                    if let Err(e) = cache.oci_maintain(age).await {
                                        error!("error during cache maintenance: {e}");
                                    }
                                });
                            }
                        }

                        // Send heartbeat
                        _ = heartbeat_timer.tick() => {
                            // Dropped rather than queued when the last one is
                            // still going. Nothing here returns on failure:
                            // returning would drop `commands`, aborting
                            // in-flight starts after they have reserved their
                            // ids, and skip the `host.stop()` that unbinds
                            // their plugins. A missed heartbeat is worth none
                            // of that; the next tick tries again.
                            match Arc::clone(&heartbeat_slot).try_acquire_owned() {
                                Ok(slot) => {
                                    let host = host.clone();
                                    let nats_client = nats_client.clone();
                                    let subject = heartbeat_subject.clone();
                                    let host_group = host_group.clone();
                                    background.spawn(async move {
                                        let _slot = slot;
                                        match host_heartbeat(&host, host_group.as_deref()).await.and_then(|heartbeat| {
                                            serde_json::to_vec(&heartbeat).context("failed to serialize heartbeat")
                                        }) {
                                            Ok(heartbeat_bytes) => {
                                                if let Err(e) = nats_client
                                                    .publish(subject, heartbeat_bytes.into())
                                                    .await
                                                {
                                                    error!("failed to publish heartbeat: {e}");
                                                }
                                            }
                                            Err(e) => error!("failed to build heartbeat: {e}"),
                                        }
                                    });
                                }
                                // Every tick this reports is one the operator
                                // did not hear, which is what its unreachable
                                // window is for. Said out loud because the
                                // cause — a NATS that is not draining — is
                                // otherwise visible only as a host going quiet.
                                Err(_) => warn!(
                                    "previous heartbeat has not finished publishing; skipping this one"
                                ),
                            }
                        }

                        // Handle API requests
                        finished = &mut publisher => {
                            publisher_finished = true;
                            return Some(match finished {
                                Err(error) => Ended::CommandPanicked(error),
                                Ok(()) => Ended::ReplyPublisherStopped,
                            });
                        }

                        message = async {
                            match pending.pop_front() {
                                Some(message) => Some(message),
                                None => api_subscription.next().await,
                            }
                        } => {
                            let Some(msg) = message else {
                                return Some(Ended::SubscriptionClosed);
                            };
                            if command_name(&msg) == "__control.ready" {
                                return None;
                            }
                            // `select!` runs one branch to completion, so a
                            // command awaited here would hold up the heartbeat
                            // above for as long as it takes to pull and compile.
                            // A host whose heartbeats stop looks unreachable to
                            // the operator, which deletes it and its workloads.
                            //
                            // Commands naming one workload are ordered by the
                            // host's reservation on that id, not by this loop:
                            // a start claims the id before it fetches anything,
                            // and a stop that finds the claim hands the teardown
                            // back to the start holding it.
                            let command = command_name(&msg);
                            let slots = if command == "workload.start" {
                                &start_slots
                            } else {
                                &query_slots
                            };
                            let slot = match Arc::clone(slots).try_acquire_owned() {
                                Ok(slot) => {
                                    shedding = false;
                                    Some(slot)
                                }
                                // A stop always runs. The operator retries one
                                // that goes unanswered only while this host is
                                // still heartbeating and drops it otherwise, and
                                // a stop is cheap next to a start, so turning
                                // one away risks a workload left running with
                                // nobody tracking it for little gain.
                                Err(_) if command == "workload.stop" => None,
                                // Shed without a reply, so the caller times out
                                // and retries. Any typed reply would be read as
                                // the workload's own state: an errored start
                                // naming an id this host never claimed, or a
                                // running workload reported as failed.
                                Err(_) => {
                                    // Once per episode at `warn`: a flood is
                                    // what fills the slots, and a line for each
                                    // command in it would bury the first.
                                    if shedding {
                                        debug!(subject = %msg.subject, "host control is busy; dropping command");
                                    } else {
                                        warn!(
                                            subject = %msg.subject,
                                            "host control is busy; dropping commands for their callers to retry"
                                        );
                                        shedding = true;
                                    }
                                    return None;
                                }
                            };
                            let replies = replies.clone();
                            let defaults = defaults.clone();
                            let handler = handler.clone();
                            let host_group = host_group.clone();
                            commands.spawn(async move {
                                match handle_command(&defaults, &msg, handler.as_deref(), host_group.as_deref()).await {
                                    Ok(resp_bytes) => {
                                        if let Some(reply_to) = msg.reply {
                                            if slot.is_some() {
                                                let _ = replies.send((reply_to, resp_bytes)).await;
                                            } else {
                                                // Without a slot nothing bounds
                                                // how many of these wait on a
                                                // full queue, so the reply goes
                                                // out now or not at all.
                                                let _ = replies.try_send((reply_to, resp_bytes));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        error!("error handling command: {e}");
                                    }
                                }
                            });
                        }
                    }
                    None
                } => {
                    if let Some(ended) = ended {
                        break ended;
                    }
                }
            }
        };

        // `wash host` watches the same accept loop and asks for a
        // shutdown the moment it ends, so both branches above can be
        // ready at once. Shutdown has priority, but must still report a
        // failed ingress. Only checked on the `Requested` path, so
        // the future is never polled after it has already completed.
        let ended = match ended {
            Ended::Requested if ingress_stopped.as_mut().now_or_never().is_some() => {
                Ended::IngressStopped
            }
            ended => ended,
        };

        // Stop admitting native starts and periodic work; let replies drain.
        starts.close();
        drop(replies);
        background.abort_all();

        // Stop receiving API requests before draining accepted commands.
        let unsubscribed = tokio::time::timeout(CONTROL_IO_TIMEOUT, api_subscription.unsubscribe())
            .await
            .context("timed out unsubscribing from API requests")
            .and_then(|result| result.context("failed to unsubscribe from API requests"));

        // Let accepted commands finish and replies publish within the drain
        // budget. Queued native starts release their IDs now admission is closed.
        let mut command_failure = None;
        let mut publisher_failure = None;
        let drained = tokio::time::timeout(COMMAND_DRAIN_TIMEOUT, async {
            tokio::join!(
                async {
                    while let Some(finished) = commands.join_next().await {
                        if let Err(e) = finished {
                            error!("command task failed during shutdown: {e}");
                            command_failure = Some(e);
                        }
                    }
                },
                async { while background.join_next().await.is_some() {} },
                async {
                    if !publisher_finished {
                        if let Err(error) = (&mut publisher).await {
                            publisher_failure = Some(error);
                        }
                        publisher_finished = true;
                    }
                },
            );
        })
        .await;

        // Cancel tasks that exceeded the drain budget, then wait for them to unwind.
        let mut commands_still_running = false;
        if drained.is_err() {
            warn!(
                "commands still running after {COMMAND_DRAIN_TIMEOUT:?}; \
                         aborting them before control shutdown"
            );
            commands.abort_all();
            publisher.abort();

            // Await cancellation before stopping plugins that may still be binding.
            // Bound the wait because synchronous compilation can delay cancellation.
            let unwound = tokio::time::timeout(COMMAND_ABORT_TIMEOUT, async {
                tokio::join!(
                    async {
                        while let Some(finished) = commands.join_next().await {
                            // A panic while unwinding still matters: the task
                            // may hold a workload id it never released.
                            if let Err(e) = finished
                                && !e.is_cancelled()
                            {
                                error!("aborted command task failed: {e}");
                                command_failure = Some(e);
                            }
                        }
                    },
                    async { while background.join_next().await.is_some() {} },
                    async {
                        if !publisher_finished {
                            let _ = (&mut publisher).await;
                            publisher_finished = true;
                        }
                    }
                );
            })
            .await;

            // Remember tasks still running so attached control reports incomplete shutdown.
            if unwound.is_err() {
                commands_still_running = true;
                warn!(
                    "commands still unwinding {COMMAND_ABORT_TIMEOUT:?} after \
                             abort; returning without waiting longer"
                );
            }
        }

        // Wait for resource cleanup spawned by cancelled native starts and stops.
        let recovered = tokio::time::timeout(
            crate::timeouts::plugin_stop() + Duration::from_secs(1),
            host.wait_for_workload_cleanup(),
        )
        .await
        .context("timed out cleaning up interrupted workload operations")
        .and_then(std::convert::identity);

        // A marker echoed by the server confirms processing of UNSUB and
        // earlier replies; Client::flush alone only writes to the socket.
        let flushed =
            tokio::time::timeout(CONTROL_IO_TIMEOUT, control_barrier(&host_id, &nats_client))
                .await
                .context("timed out flushing host control shutdown")
                .and_then(|result| result.context("failed to flush host control shutdown"));

        // Stop the host only when control owns its lifecycle.
        let stopped = if stop_host {
            host.stop().await.context("failed to stop host")
        } else {
            Ok(())
        };

        // Everything shutdown left unfinished, in the order it limits what the
        // host's owner can do next: work that may still be running, cleanup
        // that needs a retry, then the control plane. All of it is reported
        // together, so a broker outage cannot hide a command still unwinding.
        let mut failures = Vec::new();
        if commands_still_running {
            failures.push("command tasks did not unwind after abort".to_string());
        } else if drained.is_err() {
            failures.push(
                "host control tasks exceeded the shutdown drain and were aborted".to_string(),
            );
        }
        if let Some(error) = command_failure {
            failures.push(format!("command task failed during shutdown: {error}"));
        }
        if let Some(error) = publisher_failure {
            failures.push(format!("reply publisher failed during shutdown: {error}"));
        }
        for result in [recovered, unsubscribed, flushed] {
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
        }
        let incomplete = (!failures.is_empty()).then(|| failures.join("; "));

        // Only a requested shutdown of an attached host returns these to its
        // owner; every other exit reports something else, so say them here.
        if let Some(incomplete) = &incomplete
            && (stop_host || !matches!(ended, Ended::Requested))
        {
            warn!(reason = %incomplete, "host control shutdown was incomplete");
        }

        // Report the exit reason and shutdown failures according to host ownership.
        match ended {
            Ended::Requested => {
                stopped?;
                match incomplete {
                    // Attached hosts stay running; surface failures to their owner.
                    Some(incomplete) if !stop_host => Err(anyhow::Error::msg(incomplete)),
                    // The owned host stopped cleanly; control-plane errors
                    // during shutdown do not fail the exit.
                    _ => Ok(()),
                }
            }
            Ended::ReplyPublisherStopped => {
                stopped?;
                Err(anyhow!("host API reply publisher stopped"))
            }
            Ended::IngressStopped => {
                // An owned host is stopped first. An attached host's
                // owner receives the error and controls recovery.
                stopped?;
                Err(anyhow!(
                    "HTTP ingress stopped accepting connections; \
                             the host can no longer serve traffic"
                ))
            }
            Ended::CommandPanicked(e) => {
                stopped?;
                Err(anyhow!("command task failed: {e}"))
            }
            Ended::SubscriptionClosed => {
                stopped?;
                Err(anyhow!("host API subscription closed"))
            }
        }
    })
}

impl ClusterHost {
    pub fn host(&self) -> &Host {
        &self.prepared_host
    }

    /// Start the host and verify its control subscription before returning.
    /// The NATS client needs the permissions documented by
    /// [`AttachedHostControlBuilder::attach`], along with heartbeat and reply
    /// publishing. Failed or cancelled registration tears down the started host.
    ///
    /// Earlier hosts only subscribed, so a deployment that locks the host's NATS
    /// user down to its old subjects needs two more things from here on: leave
    /// to publish to `runtime.host.{id}.__control.ready`, and a connection
    /// without `no_echo`, or the host fails to start after the registration
    /// timeout instead of serving no commands.
    pub async fn start(
        self,
    ) -> anyhow::Result<(impl HostApi, impl Future<Output = anyhow::Result<()>>)> {
        let (one_shot_tx, one_shot_rx) = oneshot::channel();
        let nats_client = self.nats_client.clone();
        let host = self
            .prepared_host
            .start()
            .await
            .context("failed to start host")?;

        let heartbeat_interval = self.heartbeat_interval;
        let cleanup_interval = self.cleanup_interval;
        let max_concurrent_starts = self.max_concurrent_starts;
        let liveness = self.liveness.clone();
        let host_id = host.id().to_string();

        info!(
        host_id=?host_id,
        friendly_name=?host.friendly_name(),
        host_name=?host.hostname(),
        labels=?host.labels(),
        version=?host.version(),
        max_concurrent_starts,
        "Host started");

        host.log_interfaces();

        let mut startup = OwnedHostStartup(Some(host.clone()));
        let control = host.acquire_control()?;
        let options = HostControlLoopOptions {
            heartbeat_interval,
            cleanup_interval,
            cleanup_age: self.cleanup_age,
            max_concurrent_starts,
            liveness,
            stop_host: true,
            handler: self.handler.clone(),
            ..HostControlLoopOptions::default()
        };
        options.validate()?;
        let registered = subscribe_host(&host, &nats_client, options.startup_timeout).await;
        let (subscription, pending) = match registered {
            Ok(subscription) => subscription,
            Err(error) => {
                if let Err(stop_error) = host.clone().stop().await {
                    warn!(%stop_error, "failed to stop host after control subscription failed");
                }
                startup.0 = None;
                return Err(error);
            }
        };
        let task = spawn_control_loop(
            host.clone(),
            nats_client,
            subscription,
            pending,
            control,
            one_shot_rx,
            options,
        );
        startup.0 = None;

        Ok((host, async move {
            let _ = one_shot_tx.send(());
            task.await?
        }))
    }

    /// Run the cluster host, with no API access
    pub async fn run(self) -> anyhow::Result<impl Future<Output = anyhow::Result<()>>> {
        let (_host, cleanup) = self.start().await?;
        Ok(cleanup)
    }
}

pub async fn run_cluster_host(
    cluster_host: ClusterHost,
) -> anyhow::Result<impl Future<Output = anyhow::Result<()>>> {
    cluster_host.run().await
}

/// Configuration options for NATS connections
///
/// `#[non_exhaustive]`: build one with [`Default`] and the `with_*` methods
/// rather than a struct literal, so that adding an option later is not a
/// breaking change for callers outside this crate.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct NatsConnectionOptions {
    /// Request timeout for NATS operations
    pub request_timeout: Option<Duration>,
    /// Path to TLS CA certificate file for NATS connection
    pub tls_ca: Option<PathBuf>,
    /// Enable TLS handshake first mode for NATS connection
    pub tls_first: bool,
    /// Path to NATS TLS certificate file
    pub tls_cert: Option<PathBuf>,
    /// Path to NATS TLS private key file
    pub tls_key: Option<PathBuf>,
    /// How long to keep retrying a refused *initial* connection before giving
    /// up. `None` gives up on the first refusal.
    ///
    /// Only the first connection needs this: once established, async-nats
    /// reconnects on its own and buffers through the gap. A host deployed
    /// beside its NATS has no ordering guarantee between the two, so without a
    /// window here it exits, and the pod restarts until NATS happens to be up
    /// first — which is a slower, noisier way to wait, and it spends the
    /// restart count that would otherwise mean something.
    ///
    /// Left unset by a command run against a NATS the operator already has up
    /// (`wash dev`), where a refusal is the answer rather than a race.
    pub connect_retry: Option<Duration>,
    /// The connection name sent in `CONNECT`, which the server shows in its
    /// connection reports and hands an auth callout as `client_info.name`.
    pub name: Option<String>,
    /// What the connection presents to a server that requires authentication.
    pub auth: NatsAuth,
    /// The prefix of the inboxes the client creates for request replies, in
    /// place of `_INBOX`.
    pub inbox_prefix: Option<String>,
    /// Reconnect only to the given servers, never to ones the cluster
    /// advertises.
    ///
    /// The client keeps every advertised address for its lifetime and picks
    /// among them at random on reconnect. Behind a Kubernetes Service those are
    /// pod IPs, which a later pod in another NATS cluster can take over.
    pub ignore_discovered_servers: bool,
}

impl NatsConnectionOptions {
    /// Bound every request on the connection by `timeout`.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// Trust the CA certificate at `path`.
    #[must_use]
    pub fn with_tls_ca(mut self, path: impl Into<PathBuf>) -> Self {
        self.tls_ca = Some(path.into());
        self
    }

    /// Start TLS before the server's `INFO`.
    #[must_use]
    pub fn with_tls_first(mut self, tls_first: bool) -> Self {
        self.tls_first = tls_first;
        self
    }

    /// Present the client certificate at `cert` with its key at `key`.
    #[must_use]
    pub fn with_tls_client_cert(
        mut self,
        cert: impl Into<PathBuf>,
        key: impl Into<PathBuf>,
    ) -> Self {
        self.tls_cert = Some(cert.into());
        self.tls_key = Some(key.into());
        self
    }

    /// See [`NatsConnectionOptions::connect_retry`].
    #[must_use]
    pub fn with_connect_retry(mut self, window: Duration) -> Self {
        self.connect_retry = Some(window);
        self
    }

    /// See [`NatsConnectionOptions::name`].
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// See [`NatsConnectionOptions::auth`].
    #[must_use]
    pub fn with_auth(mut self, auth: NatsAuth) -> Self {
        self.auth = auth;
        self
    }

    /// See [`NatsConnectionOptions::inbox_prefix`].
    #[must_use]
    pub fn with_inbox_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.inbox_prefix = Some(prefix.into());
        self
    }

    /// See [`NatsConnectionOptions::ignore_discovered_servers`].
    #[must_use]
    pub fn with_ignore_discovered_servers(mut self, ignore: bool) -> Self {
        self.ignore_discovered_servers = ignore;
        self
    }
}

/// Whether a connection keeps to its configured servers and ignores those an
/// INFO advertises.
///
/// Unless TLS comes first, INFO is read in plaintext, and async-nats dials an
/// advertised `ws://` server without TLS whatever it is told to require. So any
/// connection that means to use TLS ignores them: one with TLS material, one
/// that starts TLS first, and one dialing a `tls://` URL, which upgrades only
/// after that plaintext INFO.
fn ignores_discovered_servers(
    options: &NatsConnectionOptions,
    addrs: &[async_nats::ServerAddr],
) -> bool {
    options.ignore_discovered_servers
        || options.tls_ca.is_some()
        || options.tls_cert.is_some()
        || options.tls_first
        || addrs.iter().any(async_nats::ServerAddr::tls_required)
}

#[instrument(skip_all)]
pub async fn connect_nats(
    addr: impl async_nats::ToServerAddrs,
    options: NatsConnectionOptions,
) -> Result<async_nats::Client, anyhow::Error> {
    // async-nats takes the two as a pair, so one alone would connect with no
    // client certificate and no error.
    if options.tls_cert.is_some() != options.tls_key.is_some() {
        anyhow::bail!("NATS TLS client certificate and key must be set together");
    }

    // `to_server_addrs` here rather than per attempt: the addresses are what
    // the retry is over, and resolving them once means a malformed URL is
    // reported as one instead of being retried for the whole window.
    let addrs = addr
        .to_server_addrs()
        .context("failed to parse NATS server address")?
        .collect::<Vec<_>>();

    // Without async-nats's `websockets` feature these dial plain TCP and skip
    // the TLS upgrade, `require_tls` included. Host and port only, since a URL
    // can carry credentials.
    if let Some(server) = addrs.iter().find(|server| server.is_websocket()) {
        anyhow::bail!(
            "{}:{}: WebSocket NATS servers are not supported",
            server.host(),
            server.port()
        );
    }

    // Decided before the TLS options below are moved out of `options`.
    let ignore_discovered = ignores_discovered_servers(&options, &addrs);

    let mut opts = options.auth.into_connect_options()?;

    if let Some(name) = options.name {
        opts = opts.name(name);
    }

    if let Some(prefix) = options.inbox_prefix {
        opts = opts.custom_inbox_prefix(prefix);
    }

    if let Some(timeout) = options.request_timeout {
        opts = opts.request_timeout(Some(timeout));
    }

    // Configured TLS material means TLS is required. Otherwise async-nats
    // upgrades only when the server's plaintext INFO asks for it, and a peer
    // on the path can drop that and read the credentials in CONNECT.
    let tls_required = options.tls_ca.is_some() || options.tls_cert.is_some();
    if tls_required {
        opts = opts.require_tls(true);
    }

    if let Some(ca_path) = options.tls_ca {
        opts = opts.add_root_certificates(ca_path)
    }

    if options.tls_first {
        opts = opts.tls_first();
    }

    if let (Some(cert_path), Some(key_path)) = (options.tls_cert, options.tls_key) {
        opts = opts.add_client_certificate(cert_path, key_path)
    }

    if ignore_discovered {
        opts = opts.ignore_discovered_servers();
    }

    // Without a callback these events are raised and discarded. `SlowConsumer`
    // in particular is the *only* signal that a subscription's buffer
    // overflowed and messages were dropped — async-nats `try_send`s into that
    // buffer and drops silently on overflow, so an unobserved event means
    // core-NATS traffic disappearing from a host that otherwise looks healthy.
    opts = opts.event_callback(|event| async move {
        match event {
            async_nats::Event::SlowConsumer(sid) => tracing::warn!(
                subscription = sid,
                "NATS slow consumer: the subscription buffer overflowed and messages were \
                 dropped. The handler is not keeping up — check for saturated messaging \
                 admission (`messaging.admission.shed`) or slow handlers"
            ),
            async_nats::Event::Disconnected => {
                tracing::warn!("disconnected from NATS; buffered operations will be retried")
            }
            async_nats::Event::Connected => tracing::info!("connected to NATS"),
            async_nats::Event::ClientError(err) => tracing::warn!(%err, "NATS client error"),
            async_nats::Event::ServerError(err) => tracing::warn!(%err, "NATS server error"),
            other => tracing::debug!(event = %other, "NATS connection event"),
        }
    });

    let Some(window) = options.connect_retry else {
        return opts
            .connect(addrs)
            .await
            .context("failed to connect to NATS");
    };

    let deadline = tokio::time::Instant::now() + window;
    let mut backoff = Duration::from_millis(250);
    loop {
        let err = match opts.clone().connect(addrs.clone()).await {
            Ok(client) => return Ok(client),
            Err(err) => err,
        };
        // The window is for a server that is not up yet. A credential the
        // server refuses, or a TLS setup it will not accept, reads the same on
        // the last attempt as the first — waiting it out turns an accurate
        // error into a minute of silence followed by that same error, with the
        // host looking like it is still starting.
        use async_nats::ConnectErrorKind;
        if !matches!(
            err.kind(),
            ConnectErrorKind::Io | ConnectErrorKind::TimedOut | ConnectErrorKind::Dns
        ) {
            return Err(anyhow::Error::new(err)).context("failed to connect to NATS");
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(err))
                .with_context(|| format!("failed to connect to NATS within {window:?}"));
        }
        tracing::warn!(%err, retry_in = ?backoff, "NATS is not accepting connections yet");
        tokio::time::sleep(backoff.min(remaining)).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// The backend to maintain when cleanup falls due, or never when the backend
/// needs no scheduled maintenance.
///
/// A `select!` branch needs a future whether or not there is anything to wait
/// for. This gives the branch one that simply never completes, which is what a
/// host with nothing to clean should do, rather than arming a timer and testing
/// a condition that was settled before the loop began.
async fn next_cache_cleanup(
    cleanup: &mut Option<(Arc<dyn crate::cache::OciCache>, tokio::time::Interval)>,
) -> Arc<dyn crate::cache::OciCache> {
    let Some((cache, timer)) = cleanup else {
        return std::future::pending().await;
    };
    timer.tick().await;
    Arc::clone(cache)
}

pub fn host_subject(host_id: &str) -> String {
    format!("{HOST_API_PREFIX}.{host_id}.>")
}

pub fn rpc_subject(host_id: &str, command: &str) -> String {
    format!("{HOST_API_PREFIX}.{host_id}.{command}")
}

pub fn heartbeat_subject(host_id: &str) -> String {
    format!("{OPERATOR_API_PREFIX}.heartbeat.{host_id}")
}

/// Helper function to serialize a message to the API format.
fn to_api<T: prost::Message + serde::Serialize>(msg: &T) -> Result<Vec<u8>, anyhow::Error> {
    serde_json::to_vec(msg).map_err(anyhow::Error::new)
}

/// Helper function to deserialize a message from the API format.
fn from_api<'de, T: serde::Deserialize<'de>>(bytes: &'de [u8]) -> Result<T, anyhow::Error> {
    serde_json::from_slice(bytes).map_err(anyhow::Error::new)
}

type ApiReply = (async_nats::Subject, Vec<u8>);

fn command_name(msg: &async_nats::Message) -> &str {
    msg.subject.splitn(4, '.').nth(3).unwrap_or_default()
}

#[instrument(level = "debug", skip_all, fields(subject = %msg.subject))]
async fn handle_command(
    defaults: &HostControlDefaults,
    msg: &async_nats::Message,
    handler: Option<&dyn HostCommandHandler>,
    host_group: Option<&str>,
) -> Result<Vec<u8>, anyhow::Error> {
    let command = command_name(msg);
    let payload = &msg.payload;
    match command {
        "heartbeat" => to_api(&host_heartbeat(&defaults.host, host_group).await?),
        "workload.start" => {
            let req: types::v2::WorkloadStartRequest = match from_api(payload) {
                Ok(request) => request,
                Err(error) => {
                    return to_api(&workload_start_error(
                        "",
                        format!("invalid request: {error:#}"),
                    ));
                }
            };
            let workload_id = req.workload_id.clone();
            let response = match handler {
                Some(handler) => handler.start(defaults, req).await,
                None => defaults.start(req).await,
            };
            to_api(
                &response.unwrap_or_else(|error| {
                    workload_start_error(&workload_id, format!("{error:#}"))
                }),
            )
        }
        "workload.stop" => {
            let req: types::v2::WorkloadStopRequest = match from_api(payload) {
                Ok(request) => request,
                Err(error) => {
                    return to_api(&types::v2::WorkloadStopResponse {
                        workload_status: Some(command_error(
                            "",
                            format!("invalid request: {error:#}"),
                        )),
                    });
                }
            };
            let workload_id = req.workload_id.clone();
            let response = match handler {
                Some(handler) => handler.stop(defaults, req).await,
                None => defaults.stop(req).await,
            };
            to_api(
                &response.unwrap_or_else(|error| types::v2::WorkloadStopResponse {
                    workload_status: Some(command_error(&workload_id, format!("{error:#}"))),
                }),
            )
        }
        "workload.status.batch" => {
            let req: types::v2::WorkloadStatusBatchRequest = from_api(payload)?;
            anyhow::ensure!(
                !req.workload_ids.is_empty()
                    && req.workload_ids.len() <= 128
                    && req
                        .workload_ids
                        .iter()
                        .all(|id| !id.is_empty() && id.len() <= 128),
                "status batch requires 1..128 workload IDs of at most 128 bytes"
            );
            // Lookups run concurrently so a slow status plugin cannot push a full
            // batch past the caller's timeout. `buffered` keeps request order.
            let workloads = futures::stream::iter(req.workload_ids)
                .map(|workload_id| async move {
                    // The semaphore is never closed, so a permit always arrives.
                    let _lookup = defaults.batch_lookups.acquire().await;
                    let request = types::v2::WorkloadStatusRequest {
                        workload_id: workload_id.clone(),
                    };
                    // Preserve custom status authorization; do not bypass the handler.
                    let response = match handler {
                        Some(handler) => handler.status(defaults, request).await,
                        None => defaults.status(request).await,
                    };
                    // One failing lookup must not cost the whole batch its reply.
                    // Report it the way the single status subject does.
                    let mut status = match response.and_then(|response| {
                        response.workload_status.context("missing workload status")
                    }) {
                        Ok(status) => status,
                        Err(error) => command_error(&workload_id, format!("{error:#}")),
                    };
                    // Entries answer by position. A plugin that leaves the ID empty
                    // or normalizes it must not make the caller reject the batch.
                    status.workload_id = workload_id;
                    // Bound the reply even when a plugin supplies a large diagnostic.
                    if status.message.len() > 1024 {
                        let mut end = 1024;
                        while !status.message.is_char_boundary(end) {
                            end -= 1;
                        }
                        status.message.truncate(end);
                    }
                    status
                })
                .buffered(STATUS_BATCH_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            to_api(&types::v2::WorkloadStatusBatchResponse { workloads })
        }
        "workload.status" => {
            let req: types::v2::WorkloadStatusRequest = match from_api(payload) {
                Ok(request) => request,
                Err(error) => {
                    return to_api(&types::v2::WorkloadStatusResponse {
                        workload_status: Some(command_error(
                            "",
                            format!("invalid request: {error:#}"),
                        )),
                    });
                }
            };
            let workload_id = req.workload_id.clone();
            let response = match handler {
                Some(handler) => handler.status(defaults, req).await,
                None => defaults.status(req).await,
            };
            to_api(
                &response.unwrap_or_else(|error| types::v2::WorkloadStatusResponse {
                    workload_status: Some(command_error(&workload_id, format!("{error:#}"))),
                }),
            )
        }
        "workload.identity.renew" => {
            let req: types::v2::WorkloadIdentityRenewRequest = match from_api(payload) {
                Ok(request) => request,
                Err(error) => {
                    return to_api(&types::v2::WorkloadIdentityRenewResponse {
                        error: format!("invalid request: {error:#}"),
                    });
                }
            };
            let response = match handler {
                Some(handler) => handler.identity_renew(defaults, req).await,
                None => Ok(defaults.identity_renew(req)),
            };
            to_api(
                &response.unwrap_or_else(|error| types::v2::WorkloadIdentityRenewResponse {
                    error: format!("{error:#}"),
                }),
            )
        }
        _ => anyhow::bail!("unknown command: {command}"),
    }
}

/// Convert ImagePullSecret from protobuf to OciConfig
fn image_pull_secret_to_oci_config(
    config: &HostConfig,
    cache: Arc<dyn crate::cache::OciCache>,
    pull_secret: &Option<types::v2::ImagePullSecret>,
) -> oci::OciConfig {
    let mut oci_config = match &pull_secret {
        Some(creds) => oci::OciConfig::new_with_credentials(&creds.username, &creds.password),
        None => OciConfig::default(),
    };
    // The host's own backend, so every workload pull shares it. It carries
    // the host's cache directory, which `cache_dir` would only repeat.
    oci_config.cache = Some(cache);
    oci_config.insecure = config.allow_oci_insecure;
    oci_config.timeout = config.oci_pull_timeout;
    oci_config.max_component_size_bytes = config.oci_max_component_size_bytes;

    oci_config
}

/// Convert a wire [`Port`](types::v2::Port) into a
/// [`DeclaredPort`](crate::host::declared_port::DeclaredPort).
///
/// proto3 has no optional scalar without a wrapper, so `publish: 0` stands for
/// "declared but not published", the same as an absent field.
fn declared_port_from_wire(
    port: &types::v2::Port,
) -> anyhow::Result<crate::host::declared_port::DeclaredPort> {
    use crate::host::declared_port::{DeclaredPort, Protocol};
    let protocol = match port.protocol.trim().to_ascii_lowercase().as_str() {
        "" | "tcp" => Protocol::Tcp,
        "udp" => Protocol::Udp,
        other => anyhow::bail!(
            "port '{}' has unknown protocol {other:?}; expected TCP or UDP",
            port.name
        ),
    };
    let to_port = |value: u32, what: &str| {
        u16::try_from(value)
            .map_err(|_| anyhow::anyhow!("port '{}': {what} {value} is out of range", port.name))
    };
    Ok(DeclaredPort {
        name: port.name.clone(),
        port: to_port(port.port, "port")?,
        protocol,
        publish: match port.publish {
            0 => None,
            publish => Some(to_port(publish, "publish")?),
        },
        bind: None,
    })
}

/// Build the runtime's component from the one on the wire, once its image has
/// been pulled and its resources parsed.
///
/// Every field the wire carries has to land here: one dropped in this
/// conversion is unreachable from a deployed workload while looking wired
/// everywhere else. Split out from the pull loop so that stays true under test
/// without an image pull. The instance limits travel verbatim — the runtime
/// decodes them once, in [`crate::engine::InstancePolicy`].
fn component_from_wire(
    wire: &types::v2::Component,
    loaded: LoadedComponent,
    local_resources: crate::types::LocalResources,
) -> crate::types::Component {
    crate::types::Component {
        name: wire.name.clone(),
        bytes: loaded.bytes,
        digest: loaded.digest,
        local_resources,
        pool_size: wire.pool_size,
        max_invocations: wire.max_invocations,
        max_concurrency: wire.max_concurrency,
        reclaim_window_seconds: wire.reclaim_window_seconds,
        reclaim_min_instances: wire.reclaim_min_instances,
    }
}

#[instrument(level = "debug", skip_all)]
async fn host_heartbeat(
    host: &impl HostApi,
    host_group: Option<&str>,
) -> anyhow::Result<types::v2::HostHeartbeat> {
    let mut hb = host.heartbeat().await?;
    if let Some(host_group) = host_group {
        hb.labels.insert("hostgroup".into(), host_group.into());
    }

    Ok(hb.into())
}

/// A workload that could not be started, reported to the scheduler and to this
/// host's own log.
///
/// The response travels back to whoever asked, and nothing else here would say
/// why: an image the host cannot pull — a registry behind a CA it does not
/// trust, a reference that does not exist — otherwise leaves no trace on the
/// machine that failed to pull it.
fn workload_start_error(workload_id: &str, message: String) -> types::v2::WorkloadStartResponse {
    // `reason`, not `message`: `message` is the field tracing gives the event's
    // own text, and a second one under that name displaces it.
    error!(workload_id, reason = message, "failed to start workload");
    types::v2::WorkloadStartResponse {
        workload_status: Some(command_error(workload_id, message)),
    }
}

/// Status lookups all `workload.status.batch` requests on a host run at once.
/// It matches the query admission limit, so batching never has less lookup
/// parallelism than the same lookups sent as individual `workload.status`
/// requests: under a slow status handler, a full batch finishes in the time
/// those requests would.
const STATUS_BATCH_CONCURRENCY: usize = MAX_PENDING_QUERIES;

fn command_error(workload_id: &str, message: String) -> types::v2::WorkloadStatus {
    types::v2::WorkloadStatus {
        workload_id: workload_id.to_string(),
        workload_state: types::v2::WorkloadState::Error.into(),
        message,
    }
}

fn owner_from_wire(
    owner: Option<types::v2::WorkloadOwner>,
) -> anyhow::Result<Option<crate::types::WorkloadOwner>> {
    owner
        .map(|owner| crate::types::WorkloadOwner::new(&owner.kind, &owner.name, &owner.uid))
        .transpose()
}

#[instrument(skip_all, fields(
    workload_id = %req.workload_id,
    workload.name=?req.workload.as_ref().map(|w| &w.name).unwrap_or(&"<none>".to_string()),
    workload.namespace=?req.workload.as_ref().map(|w| &w.namespace).unwrap_or(&"<none>".to_string())),
    )]
async fn workload_start(
    host: &Host,
    req: types::v2::WorkloadStartRequest,
    config: &HostConfig,
    starts: &tokio::sync::Semaphore,
) -> anyhow::Result<types::v2::WorkloadStartResponse> {
    let Some(types::v2::Workload {
        namespace,
        name,
        annotations,
        service,
        wit_world,
        volumes,
        identity,
        owner,
        plugin_secrets,
    }) = req.workload
    else {
        anyhow::bail!("workload is required");
    };

    let workload_id = req.workload_id.clone();
    if workload_id.is_empty() {
        anyhow::bail!("workload_id is required");
    }
    let owner = owner_from_wire(owner)?;

    // Claimed before any image is fetched. Until the host holds the id a
    // status reports it missing and a stop reports it already gone, so a stop
    // arriving here would tell the operator the teardown is done while this
    // start goes on to run the workload.
    let reservation = match host.workload_reserve(&workload_id).await {
        Ok(reservation) => reservation,
        // Reported, not logged again: the host logs this refusal at `warn`
        // precisely because a scheduler replaying a start is not a malfunction,
        // and `workload_start_error` would raise the same event to `error`.
        Err(message) => {
            return Ok(types::v2::WorkloadStartResponse {
                workload_status: Some(types::v2::WorkloadStatus {
                    workload_id,
                    workload_state: types::v2::WorkloadState::Error.into(),
                    message,
                }),
            });
        }
    };

    let mut start_guard = host.workload_cleanup_guard(&workload_id, reservation);
    // Queued with the id already claimed. Waiting for a permit is time like
    // any other in which a stop or a status has to find this workload.
    let _permit = match starts.acquire().await {
        Ok(permit) => permit,
        Err(e) => {
            host.workload_release(&workload_id, reservation).await;
            start_guard.disarm();
            return Ok(workload_start_error(
                &workload_id,
                format!("host is no longer accepting starts: {e}"),
            ));
        }
    };

    // The guard retains the reservation until cancellation cleanup finishes.
    let prepared = async {
        host.check_start_memory()?;
        let (components, host_interfaces) = if let Some(wit_world) = wit_world {
            let mut pulled_components = Vec::with_capacity(wit_world.components.len());
            for component in &wit_world.components {
                host.check_start_memory()?;
                let oci_config = image_pull_secret_to_oci_config(
                    config,
                    host.oci_cache(),
                    &component.image_pull_secret,
                );
                let source = ComponentSource::Oci {
                    image: component.image.clone(),
                    pull_policy: component.image_pull_policy().into(),
                };
                // `load` already names the reference it failed on; this says which
                // of the workload's components asked for it, so a multi-component
                // start reports something the operator can act on.
                let loaded = match source.load(oci_config).await.with_context(|| {
                    format!("failed to pull image for component '{}'", component.name)
                }) {
                    Ok(loaded) => loaded,
                    Err(e) => return Err(format!("{e:#}")),
                };
                let local_resources = match component.local_resources.clone() {
                    Some(lr) => match crate::types::LocalResources::try_from(lr) {
                        Ok(lr) => lr,
                        Err(e) => {
                            return Err(format!(
                                "invalid local_resources for component {}: {e:#}",
                                component.name
                            ));
                        }
                    },
                    None => crate::types::LocalResources::default(),
                };
                pulled_components.push(component_from_wire(component, loaded, local_resources))
            }
            (
                pulled_components,
                wit_world
                    .host_interfaces
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            )
        } else {
            (vec![], vec![])
        };

        let service = if let Some(service) = service {
            // Checked before the pull, so a bad declaration fails fast and
            // names the field the author wrote.
            let ports = service
                .ports
                .iter()
                .map(declared_port_from_wire)
                .collect::<anyhow::Result<Vec<_>>>()
                .and_then(|ports| {
                    crate::host::declared_port::validate_workload_ports(&ports, "service.ports")
                        .map(|()| ports)
                })
                .map_err(|e| format!("invalid ports for service: {e:#}"))?;
            host.check_start_memory()?;
            let oci_config = image_pull_secret_to_oci_config(
                config,
                host.oci_cache(),
                &service.image_pull_secret,
            );
            let source = ComponentSource::Oci {
                image: service.image.clone(),
                pull_policy: service.image_pull_policy().into(),
            };
            // Distinguishes a service pull failure from a component one; both
            // otherwise report the same reference and cause.
            let loaded = match source
                .load(oci_config)
                .await
                .context("failed to pull image for the workload service")
            {
                Ok(loaded) => loaded,
                Err(e) => return Err(format!("{e:#}")),
            };
            let local_resources = match service.local_resources.clone() {
                Some(lr) => match crate::types::LocalResources::try_from(lr) {
                    Ok(lr) => lr,
                    Err(e) => {
                        return Err(format!("invalid local_resources for service: {e:#}"));
                    }
                },
                None => crate::types::LocalResources::default(),
            };
            Some(crate::types::Service {
                bytes: loaded.bytes,
                digest: loaded.digest,
                local_resources,
                max_restarts: service.max_restarts,
                ports,
            })
        } else {
            None
        };

        let volumes = volumes.into_iter().map(Into::into).collect();
        let plugin_secrets = plugin_secrets.into_iter().map(Into::into).collect();

        let request = crate::types::WorkloadStartRequest {
            workload_id: workload_id.clone(),
            workload: crate::types::Workload {
                namespace,
                name,
                annotations,
                service,
                components,
                host_interfaces,
                volumes,
                owner,
                plugin_secrets,
            },
        };
        Ok(request)
    }
    .await;

    let request = match prepared {
        Ok(request) => request,
        Err(message) => {
            host.workload_release(&workload_id, reservation).await;
            start_guard.disarm();
            return Ok(workload_start_error(&workload_id, message));
        }
    };

    if let Some(identity) = identity {
        if let Err(message) = bind_identity(
            host,
            &workload_id,
            reservation,
            &request.workload.namespace,
            request.workload.owner.as_ref(),
            identity,
        ) {
            host.workload_release(&workload_id, reservation).await;
            start_guard.disarm();
            return Ok(workload_start_error(&workload_id, message));
        }
        if let Some(credentials) = host.workload_credentials() {
            credentials.record_pulled_manifests(&workload_id, pulled_manifests(&request.workload));
        }
    }

    info!(
        workload_id=?workload_id,
        namespace=?request.workload.namespace,
        name=?request.workload.name,
        "Starting workload");

    // Transfer cleanup ownership to the native start, with no intervening await.
    start_guard.disarm();
    Ok(host
        .workload_start_reserved(reservation, request)
        .await?
        .into())
}

/// Each component of `workload`, and then its service under no name, with
/// the manifest digest its image was pulled by. Only for a workload this
/// module built, whose digests come from its own pulls.
fn pulled_manifests(
    workload: &crate::types::Workload,
) -> impl Iterator<Item = (Option<String>, Option<String>)> + '_ {
    workload
        .components
        .iter()
        .map(|component| (Some(component.name.clone()), component.digest.clone()))
        .chain(
            workload
                .service
                .iter()
                .map(|service| (None, service.digest.clone())),
        )
}

/// Record the identity the control plane granted `workload_id`, for the host
/// to check its digests against and to request SVIDs with.
fn bind_identity(
    host: &Host,
    workload_id: &str,
    reservation: crate::host::Reservation,
    namespace: &str,
    owner: Option<&crate::types::WorkloadOwner>,
    identity: types::v2::WorkloadIdentity,
) -> Result<(), String> {
    if host.workload_credentials().is_none() {
        return Err(crate::host::NO_IDENTITY_ISSUER.into());
    }
    let grant = identity_grant_from_wire(namespace, identity)?;
    host.bind_reserved_identity(workload_id, reservation, owner, grant)
        .map_err(|e| format!("{e:#}"))
}

fn identity_grant_from_wire(
    namespace: &str,
    mut identity: types::v2::WorkloadIdentity,
) -> Result<crate::host::workload_identity::IdentityGrant, String> {
    use crate::host::trust_bundle::{SpiffePeer, TrustDomain};
    use crate::host::workload_identity::{
        DigestPolicy, IdentityGrant, MtlsDestination, SchedulingLease,
    };
    let lease = zeroize::Zeroizing::new(std::mem::take(&mut identity.scheduling_lease));
    let expires_at = lease_expiry(identity.scheduling_lease_expires_at)?;
    let mut scheduling_lease = SchedulingLease::new(lease.to_vec(), expires_at);
    if !identity.signed_lease.is_empty() {
        scheduling_lease =
            scheduling_lease.with_signed_lease(std::mem::take(&mut identity.signed_lease));
    }
    let mtls_destinations = identity
        .mtls_destinations
        .iter()
        .map(|d| {
            let port =
                u16::try_from(d.port).map_err(|_| format!("port {} is out of range", d.port))?;
            let destination = MtlsDestination::new(&d.host, port).map_err(|e| format!("{e:#}"))?;
            if d.server_spiffe_id.is_empty() {
                return Ok(destination);
            }
            let server = SpiffePeer::parse(&d.server_spiffe_id)
                .map_err(|e| format!("mTLS destination {}:{port}: {e:#}", d.host))?;
            Ok(destination.with_server(server))
        })
        .collect::<Result<_, String>>()?;
    let peer_trust_domains = identity
        .peer_trust_domains
        .map(|peers| {
            peers
                .trust_domains
                .iter()
                .map(|domain| {
                    TrustDomain::new(domain)
                        .map_err(|e| format!("peer trust domain {domain:?}: {e:#}"))
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .transpose()?;
    // An empty list stays pinned, so a caller that forgot its digests is refused.
    let digest_policy = match (
        identity.allow_any_digest,
        identity.approved_digests.is_empty(),
    ) {
        (true, true) => DigestPolicy::Unpinned,
        (true, false) => {
            return Err("allow_any_digest cannot be set together with approved_digests".into());
        }
        (false, _) => DigestPolicy::Pinned(identity.approved_digests),
    };
    Ok(IdentityGrant {
        namespace: Some(namespace.to_string()).filter(|n| !n.is_empty()),
        identity_ref: Some(identity.identity_ref).filter(|r| !r.is_empty()),
        digest_policy,
        scheduling_lease,
        mtls_destinations,
        jwt_audiences: identity.jwt_audiences,
        ingress_hosts: identity.ingress_hosts,
        peer_trust_domains,
    })
}

fn lease_expiry(seconds: i64) -> Result<std::time::SystemTime, String> {
    u64::try_from(seconds)
        .ok()
        .and_then(|secs| std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs)))
        .ok_or_else(|| format!("the scheduling lease expiry {seconds} is out of range"))
}

/// Replace a running workload's scheduling lease.
#[instrument(skip_all, fields(workload_id = %req.workload_id))]
fn identity_renew(
    host: &Host,
    mut req: types::v2::WorkloadIdentityRenewRequest,
) -> types::v2::WorkloadIdentityRenewResponse {
    let lease = zeroize::Zeroizing::new(std::mem::take(&mut req.scheduling_lease));
    let renewed = lease_expiry(req.scheduling_lease_expires_at).and_then(|expires_at| {
        let credentials = host
            .workload_credentials()
            .ok_or_else(|| "this host has no identity issuer".to_string())?;
        let mut scheduling_lease =
            crate::host::workload_identity::SchedulingLease::new(lease.to_vec(), expires_at);
        if !req.signed_lease.is_empty() {
            scheduling_lease =
                scheduling_lease.with_signed_lease(std::mem::take(&mut req.signed_lease));
        }
        credentials
            .renew_lease(
                &req.workload_id,
                Some(req.identity_ref.as_str()).filter(|r| !r.is_empty()),
                scheduling_lease,
            )
            .map_err(|e| format!("{e:#}"))
    });
    types::v2::WorkloadIdentityRenewResponse {
        error: renewed.err().unwrap_or_default(),
    }
}

#[instrument(skip_all, fields(workload_id = %req.workload_id))]
async fn workload_stop(
    host: &impl HostApi,
    req: types::v2::WorkloadStopRequest,
) -> anyhow::Result<types::v2::WorkloadStopResponse> {
    info!(
        workload_id=?req.workload_id,
        "Stopping workload");

    host.workload_stop(req.into()).await.map(|resp| resp.into())
}

#[instrument(skip_all, fields(workload_id = %req.workload_id))]
async fn workload_status(
    host: &impl HostApi,
    req: types::v2::WorkloadStatusRequest,
) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
    debug!(
        workload_id=?req.workload_id,
        "Fetching workload status");

    host.workload_status(req.into())
        .await
        .map(|resp| resp.into())
}

impl From<types::v2::WitInterface> for crate::wit::WitInterface {
    fn from(wi: types::v2::WitInterface) -> Self {
        crate::wit::WitInterface {
            namespace: wi.namespace,
            package: wi.package,
            version: if wi.version.is_empty() {
                None
            } else {
                wi.version.parse::<semver::Version>().ok()
            },
            interfaces: wi.interfaces.into_iter().collect(),
            config: wi.config.into(),
            name: if wi.name.is_empty() {
                None
            } else {
                Some(wi.name)
            },
        }
    }
}

impl From<types::v2::PluginSecretRef> for crate::plugin::PluginSecretFrom {
    fn from(secret: types::v2::PluginSecretRef) -> Self {
        crate::plugin::PluginSecretFrom {
            name: secret.name.into(),
            keys: secret.keys.into_iter().collect(),
        }
    }
}

impl From<crate::plugin::PluginSecretFrom> for types::v2::PluginSecretRef {
    fn from(secret: crate::plugin::PluginSecretFrom) -> Self {
        types::v2::PluginSecretRef {
            name: secret.name.into_string(),
            keys: secret.keys.into_iter().collect(),
        }
    }
}
impl From<types::v2::VolumeMount> for crate::types::VolumeMount {
    fn from(vm: types::v2::VolumeMount) -> Self {
        crate::types::VolumeMount {
            name: vm.name,
            mount_path: vm.mount_path,
            read_only: vm.read_only,
        }
    }
}

impl From<types::v2::Volume> for crate::types::Volume {
    fn from(v: types::v2::Volume) -> Self {
        crate::types::Volume {
            name: v.name,
            volume_type: match v.volume_type {
                Some(vt) => match vt {
                    types::v2::volume::VolumeType::HostPath(hp) => {
                        crate::types::VolumeType::HostPath(crate::types::HostPathVolume {
                            local_path: hp.local_path,
                        })
                    }
                    types::v2::volume::VolumeType::EmptyDir(_) => {
                        crate::types::VolumeType::EmptyDir(crate::types::EmptyDirVolume {})
                    }
                },
                None => crate::types::VolumeType::EmptyDir(crate::types::EmptyDirVolume {}),
            },
        }
    }
}

impl TryFrom<types::v2::LocalResources> for crate::types::LocalResources {
    type Error = anyhow::Error;

    fn try_from(lr: types::v2::LocalResources) -> Result<Self, Self::Error> {
        Ok(crate::types::LocalResources {
            memory_limit_mb: lr.memory_limit_mb,
            cpu_limit: lr.cpu_limit,
            config: lr.config,
            volume_mounts: lr.volume_mounts.into_iter().map(Into::into).collect(),
            allowed_hosts: parse_policy_entries(&lr.allowed_hosts, "allowed_hosts")?,
            environment: lr.environment,
            allowed_ip_name_lookups: parse_policy_entries(
                &lr.allowed_ip_name_lookups,
                "allowed_ip_name_lookups",
            )?,
            allowed_host_loopback_ports: parse_policy_entries(
                &lr.allowed_host_loopback_ports,
                "allowed_host_loopback_ports",
            )?,
        })
    }
}

/// Parses each entry of a policy list arriving from the wire, reporting
/// every bad entry at once.
///
/// A malformed entry fails the conversion so the workload start surfaces a
/// clear error rather than silently widening what the component may reach.
/// Failures are collected and joined into one message, rendered as a
/// heading line plus a bullet per bad entry, so a workload with several bad
/// entries doesn't have to be fixed one at a time.
fn parse_policy_entries<T>(entries: &[String], field: &str) -> anyhow::Result<Arc<[T]>>
where
    T: std::str::FromStr<Err = anyhow::Error>,
{
    let mut parsed: Vec<T> = Vec::with_capacity(entries.len());
    let mut errors: Vec<String> = Vec::new();
    for entry in entries {
        match entry.parse::<T>() {
            Ok(value) => parsed.push(value),
            Err(e) => errors.push(format!("'{entry}': {e:#}")),
        }
    }
    if !errors.is_empty() {
        return Err(anyhow!("invalid {field}:\n  - {}", errors.join("\n  - ")));
    }
    Ok(parsed.into())
}

fn heartbeat_timestamp(started_at: std::time::SystemTime) -> pbjson_types::Timestamp {
    let (seconds, nanos) = match started_at.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => (
            i128::from(duration.as_secs()),
            duration.subsec_nanos() as i32,
        ),
        Err(error) => {
            let duration = error.duration();
            let seconds = -i128::from(duration.as_secs());
            let nanos = duration.subsec_nanos() as i32;
            if nanos == 0 {
                (seconds, 0)
            } else {
                (seconds - 1, 1_000_000_000 - nanos)
            }
        }
    };
    // The protobuf field has signed seconds even on platforms with a wider clock range.
    let seconds = i64::try_from(seconds).unwrap_or(if seconds < 0 { i64::MIN } else { i64::MAX });
    pbjson_types::Timestamp { seconds, nanos }
}

/// Tells the operator this host reads `Workload.owner`. Older hosts refuse a
/// start request with a field they do not know, so the operator sends an owner
/// only to hosts with this label.
pub const ACCEPTS_WORKLOAD_OWNER_LABEL: &str = "runtime.wasmcloud.dev/accepts-workload-owner";

const ACCEPTS_WORKLOAD_IDENTITY_LABEL: &str = "runtime.wasmcloud.dev/accepts-workload-identity";

/// Prefix of the heartbeat label naming each start-request feature this host
/// acts on. Labels keep the heartbeat readable by operators that refuse an
/// unknown protobuf field.
pub const HOST_FEATURE_LABEL_PREFIX: &str = "runtime.wasmcloud.dev/feature.";

/// Heartbeat label prefix naming, one label per port, a real TCP port the
/// host holds for one of its plugins or its own listeners. The operator does
/// not place a workload that publishes one of them here. Labels keep the
/// heartbeat readable by operators that refuse an unknown protobuf field.
pub const RESERVED_PORT_LABEL_PREFIX: &str = "runtime.wasmcloud.dev/reserved-port.";

impl From<crate::types::HostHeartbeat> for types::v2::HostHeartbeat {
    fn from(hb: crate::types::HostHeartbeat) -> Self {
        let mut labels = hb.labels;
        labels.insert(ACCEPTS_WORKLOAD_OWNER_LABEL.into(), "true".into());
        labels.insert(ACCEPTS_WORKLOAD_IDENTITY_LABEL.into(), "true".into());
        for feature in hb.features {
            labels.insert(
                format!("{HOST_FEATURE_LABEL_PREFIX}{feature}"),
                "true".into(),
            );
        }
        for port in hb.reserved_ports {
            labels.insert(format!("{RESERVED_PORT_LABEL_PREFIX}{port}"), "true".into());
        }
        types::v2::HostHeartbeat {
            id: hb.id,
            hostname: hb.hostname,
            version: hb.version,
            started_at: Some(heartbeat_timestamp(hb.started_at)),
            imports: hb.imports.into_iter().map(Into::into).collect(),
            exports: hb.exports.into_iter().map(Into::into).collect(),
            os_name: hb.os_name,
            os_arch: hb.os_arch,
            os_kernel: hb.os_kernel,
            system_cpu_usage: hb.system_cpu_usage,
            component_count: hb.component_count,
            workload_count: hb.workload_count,
            system_memory_total: hb.system_memory_total,
            system_memory_free: hb.system_memory_free,
            labels,
            friendly_name: hb.friendly_name,
            http_port: hb.http_port.into(),
            environment: hb.environment,
            // Leave the legacy field out of protobuf JSON for strict older readers.
            workload_identity: false,
        }
    }
}

impl From<crate::wit::WitInterface> for types::v2::WitInterface {
    fn from(wi: crate::wit::WitInterface) -> Self {
        types::v2::WitInterface {
            namespace: wi.namespace,
            package: wi.package,
            version: wi.version.map(|v| v.to_string()).unwrap_or_default(),
            interfaces: wi.interfaces.into_iter().collect(),
            config: wi.config.redacted().into_iter().collect(),
            name: wi.name.unwrap_or_default(),
        }
    }
}

// Conversions from API v2 request types to runtime::host types

impl From<types::v2::WorkloadStopRequest> for crate::types::WorkloadStopRequest {
    fn from(req: types::v2::WorkloadStopRequest) -> Self {
        crate::types::WorkloadStopRequest {
            workload_id: req.workload_id,
        }
    }
}

impl From<types::v2::WorkloadStatusRequest> for crate::types::WorkloadStatusRequest {
    fn from(req: types::v2::WorkloadStatusRequest) -> Self {
        crate::types::WorkloadStatusRequest {
            workload_id: req.workload_id,
        }
    }
}

// Conversions from runtime::host response types to API v2 types

impl From<crate::types::WorkloadStartResponse> for types::v2::WorkloadStartResponse {
    fn from(resp: crate::types::WorkloadStartResponse) -> Self {
        types::v2::WorkloadStartResponse {
            workload_status: Some(resp.workload_status.into()),
        }
    }
}

impl From<crate::types::WorkloadStopResponse> for types::v2::WorkloadStopResponse {
    fn from(resp: crate::types::WorkloadStopResponse) -> Self {
        types::v2::WorkloadStopResponse {
            workload_status: Some(resp.workload_status.into()),
        }
    }
}

impl From<crate::types::WorkloadStatusResponse> for types::v2::WorkloadStatusResponse {
    fn from(resp: crate::types::WorkloadStatusResponse) -> Self {
        types::v2::WorkloadStatusResponse {
            workload_status: Some(resp.workload_status.into()),
        }
    }
}

impl From<crate::types::WorkloadStatus> for types::v2::WorkloadStatus {
    fn from(status: crate::types::WorkloadStatus) -> Self {
        types::v2::WorkloadStatus {
            workload_id: status.workload_id,
            workload_state: status.workload_state as i32,
            message: status.message,
        }
    }
}

impl From<types::v2::ImagePullPolicy> for crate::oci::OciPullPolicy {
    fn from(policy: types::v2::ImagePullPolicy) -> Self {
        match policy {
            types::v2::ImagePullPolicy::Always => crate::oci::OciPullPolicy::Always,
            types::v2::ImagePullPolicy::IfNotPresent => crate::oci::OciPullPolicy::IfNotPresent,
            types::v2::ImagePullPolicy::Never => crate::oci::OciPullPolicy::Never,
            _ => crate::oci::OciPullPolicy::IfNotPresent,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {

    use super::*;
    use crate::host::allowed_hosts::AllowedHost;
    use crate::host::allowed_ip_name::AllowedIpName;
    use crate::host::workload_identity::{
        IdentityIssuer, IssueRequest, IssuerError, JwtSvid, WorkloadCredentials, X509Svid,
        sha256_digest,
    };

    fn wire_port(protocol: &str, port: u32, publish: u32) -> types::v2::Port {
        types::v2::Port {
            name: "echo".into(),
            port,
            protocol: protocol.into(),
            publish,
        }
    }

    #[test]
    fn a_wire_port_converts_with_tcp_as_the_default_protocol() {
        use crate::host::declared_port::Protocol;
        let port = declared_port_from_wire(&wire_port("", 7000, 31000)).unwrap();
        assert_eq!(port.protocol, Protocol::Tcp);
        assert_eq!(port.port, 7000);
        assert_eq!(port.publish, Some(31000));
        assert_eq!(port.bind, None);

        let udp = declared_port_from_wire(&wire_port("UDP", 5353, 0)).unwrap();
        assert_eq!(udp.protocol, Protocol::Udp);
        assert_eq!(udp.publish, None, "publish 0 declares without exposing");
    }

    #[test]
    fn a_wire_port_out_of_range_or_of_unknown_protocol_is_refused() {
        let err = declared_port_from_wire(&wire_port("sctp", 7000, 0)).unwrap_err();
        assert!(format!("{err:#}").contains("unknown protocol"), "{err:#}");
        let err = declared_port_from_wire(&wire_port("tcp", 70000, 0)).unwrap_err();
        assert!(format!("{err:#}").contains("port 70000"), "{err:#}");
        let err = declared_port_from_wire(&wire_port("tcp", 7000, 70000)).unwrap_err();
        assert!(format!("{err:#}").contains("publish 70000"), "{err:#}");
    }

    #[tokio::test]
    async fn heartbeat_advertises_capabilities_in_legacy_wire_labels() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::new()
            .with_engine(crate::engine::Engine::builder().build()?)
            .with_label(ACCEPTS_WORKLOAD_OWNER_LABEL, "false")
            .build()?;
        let heartbeat: types::v2::HostHeartbeat = host.heartbeat().await?.into();
        assert_eq!(
            heartbeat
                .labels
                .get(ACCEPTS_WORKLOAD_OWNER_LABEL)
                .map(String::as_str),
            Some("true")
        );
        let wire = serde_json::to_value(heartbeat)?;
        assert_eq!(wire["labels"][ACCEPTS_WORKLOAD_IDENTITY_LABEL], "true");
        assert!(wire.get("workloadIdentity").is_none());
        let peers_label = format!(
            "{HOST_FEATURE_LABEL_PREFIX}{}",
            crate::types::FEATURE_IDENTITY_PEER_TRUST_DOMAINS
        );
        assert_eq!(wire["labels"][peers_label.as_str()], "true");
        let any_digest_label = format!(
            "{HOST_FEATURE_LABEL_PREFIX}{}",
            crate::types::FEATURE_IDENTITY_ANY_DIGEST
        );
        assert_eq!(wire["labels"][any_digest_label.as_str()], "true");
        let ports_label = format!(
            "{HOST_FEATURE_LABEL_PREFIX}{}",
            crate::types::FEATURE_SERVICE_PORTS
        );
        assert_eq!(wire["labels"][ports_label.as_str()], "true");
        // A reserved port travels as a label, not a field older operators refuse.
        let mut held = host.heartbeat().await?;
        held.reserved_ports = vec![31900];
        let held = serde_json::to_value(types::v2::HostHeartbeat::from(held))?;
        assert_eq!(
            held["labels"][format!("{RESERVED_PORT_LABEL_PREFIX}31900").as_str()],
            "true"
        );
        assert!(held.get("reservedPorts").is_none());
        let feature_label = format!(
            "{HOST_FEATURE_LABEL_PREFIX}{}",
            crate::types::FEATURE_PLUGIN_SECRET_REFS
        );
        // Without `wasmcloud-secrets` and a workload-accessible catalog entry,
        // the host does not advertise `plugin-secret-refs`.
        assert!(wire["labels"].get(feature_label.as_str()).is_none());
        assert!(wire.get("features").is_none());

        let catalog_host = crate::host::HostBuilder::new()
            .with_engine(crate::engine::Engine::builder().build()?)
            .with_plugin(std::sync::Arc::new(
                crate::plugin::wasmcloud_secrets::WasmcloudSecrets::new(),
            ))?
            .with_plugin_bindings(crate::plugin::PluginBindings::new().with_secret_catalog([(
                "billing-api".into(),
                crate::config_source::PluginSecretSource::new(
                    "vault",
                    [("token".to_string(), "token".into())],
                    crate::plugin::WorkloadGrant::All,
                ),
            )]))
            .build()?;
        let catalog_heartbeat = catalog_host.heartbeat().await?;
        // This host meets every condition, so it advertises the whole list.
        let mut advertised = catalog_heartbeat.features.clone();
        advertised.sort_unstable();
        let mut known = crate::types::HOST_FEATURES.to_vec();
        known.sort_unstable();
        assert_eq!(advertised, known);
        let catalog_wire = serde_json::to_value(types::v2::HostHeartbeat::from(catalog_heartbeat))?;
        assert_eq!(catalog_wire["labels"][feature_label.as_str()], "true");
        assert!(catalog_wire.get("features").is_none());
        Ok(())
    }

    #[test]
    fn a_whole_owner_crosses_the_wire_intact() -> anyhow::Result<()> {
        let owner = owner_from_wire(Some(types::v2::WorkloadOwner {
            kind: "WorkloadDeployment".into(),
            name: "billing".into(),
            uid: "deployment-uid".into(),
        }))?
        .expect("an owner was sent");
        assert_eq!(
            (owner.kind(), owner.name(), owner.uid()),
            ("WorkloadDeployment", "billing", "deployment-uid")
        );
        assert!(owner_from_wire(None)?.is_none());
        Ok(())
    }

    /// A start that names an owner names all of it, or is refused before the
    /// host claims the id or pulls anything.
    #[tokio::test]
    async fn a_partial_owner_is_refused() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::new()
            .with_engine(crate::engine::Engine::builder().build()?)
            .build()?;
        for owner in [
            types::v2::WorkloadOwner {
                kind: "WorkloadDeployment".into(),
                name: "billing".into(),
                uid: String::new(),
            },
            types::v2::WorkloadOwner {
                kind: String::new(),
                name: "billing".into(),
                uid: "uid".into(),
            },
        ] {
            let request = types::v2::WorkloadStartRequest {
                workload_id: "w1".into(),
                workload: Some(types::v2::Workload {
                    namespace: "default".into(),
                    name: "billing-7d9f".into(),
                    owner: Some(owner),
                    plugin_secrets: Vec::new(),
                    ..Default::default()
                }),
            };
            let err = workload_start(
                &host,
                request,
                host.config(),
                &tokio::sync::Semaphore::new(1),
            )
            .await
            .expect_err("a partial owner starts nothing");
            assert!(
                format!("{err:#}").contains("needs a kind, a name and a uid"),
                "{err:#}"
            );
        }
        assert!(
            host.workload_reserve("w1").await.is_ok(),
            "the id was never claimed"
        );
        Ok(())
    }

    #[test]
    fn protobuf_debug_redacts_scheduling_leases() {
        let token = b"secret-lease-token".to_vec();
        let identity = types::v2::WorkloadIdentity {
            scheduling_lease: token.clone(),
            signed_lease: token.clone(),
            ..Default::default()
        };
        let renew = types::v2::WorkloadIdentityRenewRequest {
            scheduling_lease: token.clone(),
            signed_lease: token.clone(),
            ..Default::default()
        };
        let nested = types::v2::Workload {
            identity: Some(identity.clone()),
            ..Default::default()
        };
        for debug in [
            format!("{identity:?}"),
            format!("{renew:?}"),
            format!("{nested:?}"),
        ] {
            assert!(!debug.contains("scheduling_lease:"), "{debug}");
            assert!(!debug.contains("signed_lease:"), "{debug}");
            assert!(!debug.contains("secret-lease-token"), "{debug}");
            assert!(!debug.contains(&format!("{token:?}")), "{debug}");
        }
    }

    #[test]
    fn peer_trust_domains_cross_the_wire_with_unset_kept_apart_from_empty() {
        let grant = |peers: Option<&[&str]>| {
            identity_grant_from_wire(
                "tenant-a",
                types::v2::WorkloadIdentity {
                    identity_ref: "i1".into(),
                    scheduling_lease_expires_at: 4_000_000_000,
                    peer_trust_domains: peers.map(|names| types::v2::PeerTrustDomains {
                        trust_domains: names.iter().map(|n| n.to_string()).collect(),
                    }),
                    ..Default::default()
                },
            )
        };
        let peers = |names: Option<&[&str]>| {
            grant(names).map(|g| {
                g.peer_trust_domains()
                    .map(|d| d.iter().map(|d| d.as_str().to_string()).collect::<Vec<_>>())
            })
        };
        assert_eq!(peers(None), Ok(None));
        assert_eq!(peers(Some(&[])), Ok(Some(vec![])));
        assert_eq!(
            peers(Some(&["peer.test", "b.test"])),
            Ok(Some(vec!["peer.test".into(), "b.test".into()]))
        );
        assert!(
            peers(Some(&["spiffe://peer.test/x"])).is_err_and(|e| e.contains("peer trust domain"))
        );
    }

    #[derive(Debug, PartialEq)]
    struct ReportedDigests {
        content: Vec<String>,
        components: Vec<(Option<String>, Option<String>)>,
    }

    /// Records what the host tells it about the components that loaded.
    struct RecordingIssuer(tokio::sync::mpsc::UnboundedSender<ReportedDigests>);

    #[async_trait::async_trait]
    impl IdentityIssuer for RecordingIssuer {
        async fn issue_x509(
            &self,
            _: &IssueRequest<'_>,
            _: &[u8],
        ) -> Result<X509Svid, IssuerError> {
            Err(IssuerError::Unavailable("test".into()))
        }

        async fn issue_jwt(
            &self,
            request: &IssueRequest<'_>,
            _: &str,
        ) -> Result<JwtSvid, IssuerError> {
            let _ = self.0.send(ReportedDigests {
                content: request.loaded_digests.to_vec(),
                components: request
                    .loaded_components
                    .iter()
                    .map(|loaded| (loaded.component.clone(), loaded.manifest_digest.clone()))
                    .collect(),
            });
            Err(IssuerError::Unavailable("test".into()))
        }
    }

    #[tokio::test]
    async fn a_start_reports_the_manifest_digest_it_pulled_by() -> anyhow::Result<()> {
        let wasm = wat::parse_str("(component)")?;
        let registry = oci::test_registry::Registry::start().await;
        *registry.image.write().unwrap() =
            oci::test_registry::Image::build(wasm.clone(), None, Vec::new());
        let cache = tempfile::tempdir()?;
        let (issuer, mut reported) = tokio::sync::mpsc::unbounded_channel();
        let host = crate::host::Host::builder()
            .with_config(
                HostConfig::default()
                    .with_allow_oci_insecure(true)
                    .with_oci_cache_dir(Some(cache.path().to_path_buf())),
            )
            .with_workload_credentials(WorkloadCredentials::new(
                Arc::new(RecordingIssuer(issuer)),
                crate::host::http_client::default_client_tls_config(),
            ))
            .build()?
            .start()
            .await?;
        let pull_config = OciConfig {
            credentials: Some(("user".into(), "secret".into())),
            insecure: true,
            cache_dir: Some(cache.path().to_path_buf()),
            ..Default::default()
        };
        let (_, manifest) = oci::pull_component(
            &registry.reference(),
            pull_config,
            oci::OciPullPolicy::Always,
        )
        .await?;
        assert_ne!(manifest, sha256_digest(&wasm));

        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 600;
        let component = types::v2::Component {
            name: "app".into(),
            image: registry.reference(),
            image_pull_secret: Some(types::v2::ImagePullSecret {
                username: "user".into(),
                password: "secret".into(),
            }),
            ..Default::default()
        };
        let request = types::v2::WorkloadStartRequest {
            workload_id: "w1".into(),
            workload: Some(types::v2::Workload {
                namespace: "tenant-a".into(),
                name: "app".into(),
                wit_world: Some(types::v2::WitWorld {
                    components: vec![component],
                    ..Default::default()
                }),
                identity: Some(types::v2::WorkloadIdentity {
                    allow_any_digest: true,
                    scheduling_lease: b"lease".to_vec(),
                    scheduling_lease_expires_at: expires_at.try_into()?,
                    jwt_audiences: vec!["sts".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        let permits = tokio::sync::Semaphore::new(1);
        let started = workload_start(&host, request, host.config(), &permits).await?;
        let status = started.workload_status.unwrap_or_default();
        assert_eq!(
            status.workload_state(),
            types::v2::WorkloadState::Running,
            "{}",
            status.message
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), reported.recv()).await?,
            Some(ReportedDigests {
                content: vec![sha256_digest(&wasm)],
                components: vec![(Some("app".into()), Some(manifest))],
            })
        );
        host.stop().await?;
        Ok(())
    }

    #[test]
    fn only_an_explicit_allow_any_digest_unpins_a_grant() {
        use crate::host::workload_identity::DigestPolicy;

        let policy = |allow_any_digest, approved: &[&str]| {
            identity_grant_from_wire(
                "tenant-a",
                types::v2::WorkloadIdentity {
                    scheduling_lease_expires_at: 4_000_000_000,
                    approved_digests: approved.iter().map(|d| d.to_string()).collect(),
                    allow_any_digest,
                    ..Default::default()
                },
            )
            .map(|grant| grant.digest_policy().clone())
        };
        assert_eq!(policy(true, &[]), Ok(DigestPolicy::Unpinned));
        assert_eq!(policy(false, &[]), Ok(DigestPolicy::Pinned(vec![])));
        assert_eq!(
            policy(false, &["sha256:a"]),
            Ok(DigestPolicy::Pinned(vec!["sha256:a".into()]))
        );
        assert!(policy(true, &["sha256:a"]).is_err_and(|e| e.contains("allow_any_digest")));
    }

    #[test]
    fn heartbeat_timestamps_keep_nonnegative_nanoseconds_before_the_epoch() {
        use std::time::{Duration, UNIX_EPOCH};

        for (instant, seconds, nanos) in [
            (UNIX_EPOCH, 0, 0),
            (UNIX_EPOCH + Duration::new(1, 250_000_000), 1, 250_000_000),
            (UNIX_EPOCH - Duration::from_nanos(100), -1, 999_999_900),
            (UNIX_EPOCH - Duration::from_secs(1), -1, 0),
            (UNIX_EPOCH - Duration::new(1, 250_000_000), -2, 750_000_000),
        ] {
            let timestamp = heartbeat_timestamp(instant);
            assert_eq!((timestamp.seconds, timestamp.nanos), (seconds, nanos));
        }
    }

    /// A start request's plugin secret references reach the runtime as names
    /// and renames, and go back onto the wire unchanged.
    #[test]
    fn plugin_secret_refs_cross_the_wire() {
        let wire = vec![
            types::v2::PluginSecretRef {
                name: "billing-db".to_string(),
                keys: std::collections::HashMap::new(),
            },
            types::v2::PluginSecretRef {
                name: "billing-api".to_string(),
                keys: std::collections::HashMap::from([(
                    "api-token".to_string(),
                    "token".to_string(),
                )]),
            },
        ];
        let runtime: Vec<crate::plugin::PluginSecretFrom> =
            wire.clone().into_iter().map(Into::into).collect();
        assert_eq!(
            runtime,
            vec![
                crate::plugin::PluginSecretFrom {
                    name: "billing-db".into(),
                    keys: Default::default(),
                },
                crate::plugin::PluginSecretFrom {
                    name: "billing-api".into(),
                    keys: [("api-token".to_string(), "token".to_string())].into(),
                },
            ]
        );
        let round_tripped: Vec<types::v2::PluginSecretRef> =
            runtime.into_iter().map(Into::into).collect();
        assert_eq!(round_tripped, wire);
    }

    #[test]
    fn cluster_host_id_matches_the_inner_builder() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::default().with_id("host-test_1")?;
        let cluster = ClusterHostBuilder::default().with_host_builder(host);
        assert_eq!(cluster.host_id(), "host-test_1");
        Ok(())
    }

    #[test]
    fn cluster_host_id_is_validated() -> anyhow::Result<()> {
        let cluster = ClusterHostBuilder::default().with_host_id("host-test_2")?;
        assert_eq!(cluster.host_id(), "host-test_2");
        assert!(ClusterHostBuilder::default().with_host_id("a.b").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_and_concurrent_shutdowns_wait_for_the_same_task() -> anyhow::Result<()> {
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (observed_tx, observed_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            shutdown_rx.await?;
            let _ = observed_tx.send(());
            finish_rx.await?;
            Ok(())
        });
        let channel = AttachedHostControl::new(shutdown_tx, task);
        // Poll and cancel the first wait after it has signalled shutdown.
        assert!(channel.shutdown().now_or_never().is_none());
        observed_rx.await?;
        let mut second = Box::pin(channel.shutdown());
        assert!(second.as_mut().now_or_never().is_none());
        assert!(channel.shutdown().now_or_never().is_none());
        let _ = finish_tx.send(());
        second.await?;
        channel.shutdown().await?;
        channel.stopped().await
    }

    // Paused, so the twenty seconds below cost nothing: only timers are
    // waited on, and the clock skips to whichever is due first. The budget is
    // computed from a parameter rather than read from the environment, so this
    // runs in-process instead of re-running the binary with an override.
    #[tokio::test(start_paused = true)]
    async fn attachment_shutdown_honors_the_configured_plugin_cleanup_budget() -> anyhow::Result<()>
    {
        let plugin_stop = Duration::from_secs(20);
        let budget = attachment_shutdown_budget(plugin_stop);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            shutdown_rx.await?;
            // A loop still inside native-start cleanup, past every other step.
            tokio::time::sleep(plugin_stop).await;
            Ok(())
        });
        let control = AttachedHostControl::new(shutdown_tx, task);
        control.shutdown_within(budget).await?;
        control.stopped().await
    }

    #[tokio::test]
    async fn batched_status_is_bounded_and_preserves_status_authorization() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let defaults = control_defaults(host.clone());
        let msg = command_message(
            "workload.status.batch",
            br#"{"workloadIds":["absent-a","absent-b"]}"#.to_vec(),
        );
        let reply = handle_command(&defaults, &msg, None, None).await?;
        let reply: types::v2::WorkloadStatusBatchResponse = from_api(&reply)?;
        assert_eq!(reply.workloads.len(), 2);
        assert_eq!(reply.workloads[0].workload_id, "absent-a");
        assert_eq!(reply.workloads[1].workload_id, "absent-b");
        assert!(
            reply
                .workloads
                .iter()
                .all(|s| s.workload_state == types::v2::WorkloadState::NotFound as i32)
        );
        // A refused lookup is reported per entry, as on the single status
        // subject, so the rest of the batch still gets an answer.
        let reply = handle_command(&defaults, &msg, Some(&RefusingCommands), None).await?;
        let reply: types::v2::WorkloadStatusBatchResponse = from_api(&reply)?;
        assert_eq!(reply.workloads.len(), 2);
        for (status, id) in reply.workloads.iter().zip(["absent-a", "absent-b"]) {
            assert_eq!(status.workload_id, id);
            assert_eq!(
                status.workload_state,
                types::v2::WorkloadState::Error as i32
            );
            assert!(status.message.contains("status denied"));
        }
        for ids in [vec![], vec!["id"; 129]] {
            let msg = command_message(
                "workload.status.batch",
                serde_json::to_vec(&serde_json::json!({"workloadIds":ids}))?,
            );
            assert!(handle_command(&defaults, &msg, None, None).await.is_err());
        }
        host.stop().await
    }

    struct NotifyOnDrop(Option<oneshot::Sender<()>>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[tokio::test]
    async fn dropping_after_a_cancelled_shutdown_still_aborts_the_task() -> anyhow::Result<()> {
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (observed_tx, observed_rx) = oneshot::channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _drop = NotifyOnDrop(Some(dropped_tx));
            shutdown_rx.await?;
            let _ = observed_tx.send(());
            std::future::pending::<()>().await;
            Ok(())
        });
        let channel = AttachedHostControl::new(shutdown_tx, task);
        assert!(channel.shutdown().now_or_never().is_none());
        observed_rx.await?;
        drop(channel);
        tokio::time::timeout(Duration::from_secs(1), dropped_rx).await??;
        Ok(())
    }

    #[tokio::test]
    async fn every_completion_observer_receives_the_exit_error() -> anyhow::Result<()> {
        let (shutdown_tx, _) = oneshot::channel();
        let task = tokio::spawn(async { Err(anyhow!("control subscription failed")) });
        let channel = AttachedHostControl::new(shutdown_tx, task);
        for result in [
            channel.stopped().await,
            channel.shutdown().await,
            channel.shutdown().await,
        ] {
            let error = result.err().context("exit failure was lost")?;
            assert!(error.to_string().contains("control subscription failed"));
        }
        Ok(())
    }

    fn command_message(command: &str, payload: Vec<u8>) -> async_nats::Message {
        async_nats::Message {
            subject: rpc_subject("test-host", command).into(),
            reply: None,
            length: payload.len(),
            payload: payload.into(),
            headers: None,
            status: None,
            description: None,
        }
    }

    fn control_defaults(host: Arc<Host>) -> HostControlDefaults {
        HostControlDefaults {
            host,
            starts: Arc::new(tokio::sync::Semaphore::new(1)),
            batch_lookups: Arc::new(tokio::sync::Semaphore::new(STATUS_BATCH_CONCURRENCY)),
            _control: None,
        }
    }

    struct RefusingCommands;

    #[async_trait]
    impl HostCommandHandler for RefusingCommands {
        async fn start(
            &self,
            _defaults: &HostControlDefaults,
            _request: types::v2::WorkloadStartRequest,
        ) -> anyhow::Result<types::v2::WorkloadStartResponse> {
            anyhow::bail!("admission denied");
        }

        async fn stop(
            &self,
            _defaults: &HostControlDefaults,
            _request: types::v2::WorkloadStopRequest,
        ) -> anyhow::Result<types::v2::WorkloadStopResponse> {
            anyhow::bail!("ownership denied");
        }

        async fn status(
            &self,
            _defaults: &HostControlDefaults,
            _request: types::v2::WorkloadStatusRequest,
        ) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
            anyhow::bail!("status denied");
        }
    }

    /// Answers every status lookup without naming the workload.
    struct AnonymousStatus;

    #[async_trait]
    impl HostCommandHandler for AnonymousStatus {
        async fn status(
            &self,
            defaults: &HostControlDefaults,
            request: types::v2::WorkloadStatusRequest,
        ) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
            let mut response = defaults.status(request).await?;
            if let Some(status) = response.workload_status.as_mut() {
                status.workload_id.clear();
            }
            Ok(response)
        }
    }

    #[tokio::test]
    async fn batched_status_names_each_requested_workload() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let defaults = control_defaults(host.clone());
        let msg = command_message(
            "workload.status.batch",
            br#"{"workloadIds":["absent-a","absent-b"]}"#.to_vec(),
        );
        let reply = handle_command(&defaults, &msg, Some(&AnonymousStatus), None).await?;
        let reply: types::v2::WorkloadStatusBatchResponse = from_api(&reply)?;
        let ids: Vec<_> = reply
            .workloads
            .iter()
            .map(|s| s.workload_id.as_str())
            .collect();
        assert_eq!(ids, ["absent-a", "absent-b"]);
        host.stop().await
    }

    #[tokio::test]
    async fn invalid_requests_and_handler_errors_have_typed_replies() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let defaults = control_defaults(host.clone());
        for command in ["workload.start", "workload.stop", "workload.status"] {
            for payload in [br#"{"workloadId":"denied"}"#.to_vec(), b"{".to_vec()] {
                let malformed = payload == b"{";
                let msg = command_message(command, payload);
                let reply = handle_command(&defaults, &msg, Some(&RefusingCommands), None).await?;
                let reply: serde_json::Value = serde_json::from_slice(&reply)?;
                let status = reply
                    .get("workloadStatus")
                    .context("missing typed status")?;
                assert_eq!(
                    status
                        .get("workloadState")
                        .and_then(serde_json::Value::as_str),
                    Some("WORKLOAD_STATE_ERROR")
                );
                let id = status
                    .get("workloadId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                assert_eq!(id, if malformed { "" } else { "denied" });
            }
        }
        let msg = command_message(
            "workload.start",
            br#"{"workloadId":"missing-body"}"#.to_vec(),
        );
        let reply: types::v2::WorkloadStartResponse =
            serde_json::from_slice(&handle_command(&defaults, &msg, None, None).await?)?;
        let status = reply
            .workload_status
            .context("missing default error reply")?;
        assert_eq!(status.workload_state(), types::v2::WorkloadState::Error);
        assert_eq!(status.workload_id, "missing-body");
        host.stop().await
    }

    struct BlockingStart {
        entered: std::sync::atomic::AtomicUsize,
        gate: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl HostCommandHandler for BlockingStart {
        async fn start(
            &self,
            defaults: &HostControlDefaults,
            request: types::v2::WorkloadStartRequest,
        ) -> anyhow::Result<types::v2::WorkloadStartResponse> {
            self.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _permit = self.gate.acquire().await?;
            defaults.start(request).await
        }
    }

    #[tokio::test]
    async fn custom_handlers_control_work_before_native_delegation() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let defaults = control_defaults(host.clone());
        let handler = BlockingStart {
            entered: std::sync::atomic::AtomicUsize::new(0),
            gate: tokio::sync::Semaphore::new(0),
        };
        let message = |id: &str| -> anyhow::Result<_> {
            Ok(command_message(
                "workload.start",
                serde_json::to_vec(&types::v2::WorkloadStartRequest {
                    workload_id: id.into(),
                    workload: Some(types::v2::Workload::default()),
                })?,
            ))
        };
        let first_msg = message("first")?;
        let second_msg = message("second")?;
        let mut first = Box::pin(handle_command(&defaults, &first_msg, Some(&handler), None));
        let mut second = Box::pin(handle_command(&defaults, &second_msg, Some(&handler), None));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        assert_eq!(handler.entered.load(std::sync::atomic::Ordering::SeqCst), 2);
        let status_msg = command_message(
            "workload.status",
            serde_json::to_vec(&types::v2::WorkloadStatusRequest {
                workload_id: "local".into(),
            })?,
        );
        let status: types::v2::WorkloadStatusResponse = serde_json::from_slice(
            &handle_command(&defaults, &status_msg, Some(&handler), None).await?,
        )?;
        assert_eq!(
            status
                .workload_status
                .context("missing status")?
                .workload_state(),
            types::v2::WorkloadState::NotFound
        );
        handler.gate.add_permits(2);
        for bytes in [first.await?, second.await?] {
            let response: types::v2::WorkloadStartResponse = serde_json::from_slice(&bytes)?;
            assert_eq!(
                response
                    .workload_status
                    .context("missing start status")?
                    .workload_state(),
                types::v2::WorkloadState::Running
            );
        }
        host.stop().await
    }

    struct AnnotatingStatus;

    #[async_trait]
    impl HostCommandHandler for AnnotatingStatus {
        async fn status(
            &self,
            defaults: &HostControlDefaults,
            request: types::v2::WorkloadStatusRequest,
        ) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
            let mut response = defaults.status(request).await?;
            if let Some(status) = &mut response.workload_status {
                status.message = "checked by embedder".into();
            }
            Ok(response)
        }
    }

    #[tokio::test]
    async fn delegated_starts_reserve_before_waiting_and_honor_a_queued_stop() -> anyhow::Result<()>
    {
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let defaults = control_defaults(host.clone());
        let permit = defaults.starts.acquire().await?;
        let message = |id: &str| -> anyhow::Result<_> {
            Ok(command_message(
                "workload.start",
                serde_json::to_vec(&types::v2::WorkloadStartRequest {
                    workload_id: id.into(),
                    workload: Some(types::v2::Workload::default()),
                })?,
            ))
        };
        let first_msg = message("first")?;
        let second_msg = message("second")?;
        // A status-only override still delegates starts through the handler.
        let handler = AnnotatingStatus;
        let mut first = Box::pin(handle_command(&defaults, &first_msg, Some(&handler), None));
        let mut second = Box::pin(handle_command(&defaults, &second_msg, Some(&handler), None));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        for id in ["first", "second"] {
            let status = defaults
                .status(types::v2::WorkloadStatusRequest {
                    workload_id: id.into(),
                })
                .await?
                .workload_status
                .context("missing queued start status")?;
            assert_eq!(status.workload_state(), types::v2::WorkloadState::Starting);
            let stopped = handler
                .stop(
                    &defaults,
                    types::v2::WorkloadStopRequest {
                        workload_id: id.into(),
                    },
                )
                .await?
                .workload_status
                .context("missing queued stop status")?;
            assert_eq!(stopped.workload_state(), types::v2::WorkloadState::Stopping);
        }
        drop(permit);
        let (first, second) = tokio::join!(first, second);
        for bytes in [first?, second?] {
            let response: types::v2::WorkloadStartResponse = serde_json::from_slice(&bytes)?;
            let status = response.workload_status.context("missing start status")?;
            assert_eq!(status.workload_state(), types::v2::WorkloadState::Stopping);
            let final_status = defaults
                .status(types::v2::WorkloadStatusRequest {
                    workload_id: status.workload_id,
                })
                .await?
                .workload_status
                .context("missing final status")?;
            assert_eq!(
                final_status.workload_state(),
                types::v2::WorkloadState::NotFound
            );
        }
        host.stop().await
    }

    #[tokio::test(start_paused = true)]
    async fn queued_start_rechecks_memory_before_preparing_and_releases_its_id()
    -> anyhow::Result<()> {
        let guard = Arc::new(crate::engine::process_memory::ProcessMemoryGuard::new(
            1 << 30,
        ));
        // This guard is deliberately unsampled; admit the initial reservation
        // before the test moves memory pressure above the limit while queued.
        guard.observe(0);
        let engine = crate::engine::Engine::builder()
            .without_max_process_memory()
            .build()?
            .with_unsampled_admission_guard(guard.clone());
        let host = crate::host::HostBuilder::default()
            .with_engine(engine)
            .build()?
            .start()
            .await?;
        let defaults = control_defaults(host.clone());
        let permit = defaults.starts.acquire().await?;
        let request = types::v2::WorkloadStartRequest {
            workload_id: "queued-memory".into(),
            workload: Some(types::v2::Workload::default()),
        };
        let mut start = Box::pin(defaults.start(request.clone()));
        assert!(start.as_mut().now_or_never().is_none());
        guard.observe(u64::MAX);
        drop(permit);
        let status = start.await?.workload_status.context("start status")?;
        assert_eq!(status.workload_state(), types::v2::WorkloadState::Error);
        assert!(status.message.contains("max-process-memory"));
        assert_eq!(
            defaults
                .status(types::v2::WorkloadStatusRequest {
                    workload_id: request.workload_id.clone(),
                })
                .await?
                .workload_status
                .context("status")?
                .workload_state(),
            types::v2::WorkloadState::NotFound
        );
        guard.observe(0);
        // The ID was released and can be reserved again after recovery.
        let reservation = host
            .workload_reserve(&request.workload_id)
            .await
            .map_err(anyhow::Error::msg)?;
        host.workload_release(&request.workload_id, reservation)
            .await;
        host.stop().await
    }

    /// What an override returns is what the caller reads, and a command it does
    /// not override still gets the native answer.
    #[tokio::test]
    async fn a_reply_edited_by_a_custom_handler_reaches_the_wire() -> anyhow::Result<()> {
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let defaults = control_defaults(host.clone());

        let status = command_message("workload.status", br#"{"workloadId":"missing"}"#.to_vec());
        let reply = handle_command(&defaults, &status, Some(&AnnotatingStatus), None).await?;
        let status = from_api::<types::v2::WorkloadStatusResponse>(&reply)?
            .workload_status
            .context("missing status")?;
        assert_eq!(status.workload_state(), types::v2::WorkloadState::NotFound);
        assert_eq!(status.message, "checked by embedder");

        let stop = command_message("workload.stop", br#"{"workloadId":"missing"}"#.to_vec());
        let reply = handle_command(&defaults, &stop, Some(&AnnotatingStatus), None).await?;
        let stopped = from_api::<types::v2::WorkloadStopResponse>(&reply)?
            .workload_status
            .context("missing stop status")?;
        assert_eq!(stopped.workload_state(), types::v2::WorkloadState::NotFound);
        assert_ne!(stopped.message, "checked by embedder");
        host.stop().await
    }

    #[tokio::test]
    async fn requested_shutdown_handles_a_failed_flush_by_host_ownership() -> anyhow::Result<()> {
        use crate::host::http::{DevRouter, HostHandler as _, Ingress};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        crate::init_crypto();
        for stop_host in [true, false] {
            // A minimal NATS peer allows registration before disconnecting.
            // While the client reconnects, shutdown's flush cannot finish.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await?;
                socket
                    .write_all(b"INFO {\"max_payload\":1048576}\r\n")
                    .await?;
                let (reader, mut writer) = socket.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Some(line) = lines.next_line().await? {
                    if line == "PING" {
                        writer.write_all(b"PONG\r\n").await?;
                    }
                }
                anyhow::Ok(())
            }));
            let client = Arc::new(async_nats::connect(format!("nats://{addr}")).await?);
            let ingress = Arc::new(
                Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse()?)
                    .build()
                    .await?,
            );
            let host = crate::host::HostBuilder::default()
                .with_http_handler(ingress.clone())
                .build()?
                .start()
                .await?;
            let subscription = client.subscribe(host_subject(host.id())).await?;
            client.flush().await?;
            server.abort();
            let _ = server.await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while client.connection_state() != async_nats::connection::State::Disconnected {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            let (tx, rx) = oneshot::channel();
            // Request shutdown before the loop starts so the test exercises
            // the requested exit rather than a subscription or ingress exit.
            let _ = tx.send(());
            let task = spawn_control_loop(
                host.clone(),
                client,
                subscription,
                VecDeque::new(),
                host.acquire_control()?,
                rx,
                HostControlLoopOptions {
                    stop_host,
                    ..HostControlLoopOptions::default()
                },
            );
            let result = tokio::time::timeout(Duration::from_secs(5), task).await??;
            if stop_host {
                result.context("control-plane failure failed a clean owned-host shutdown")?;
                tokio::time::timeout(Duration::from_secs(1), ingress.stopped()).await?;
            } else {
                let error = result
                    .err()
                    .context("attached shutdown lost the flush error")?;
                assert!(
                    error
                        .to_string()
                        .contains("timed out flushing host control shutdown")
                );
                assert!(ingress.stopped().now_or_never().is_none());
                host.stop().await?;
            }
        }
        Ok(())
    }

    #[derive(Clone, Copy, PartialEq)]
    enum PeerPolicy {
        DenySubscribe,
        DenyPublish,
        /// Deny nothing, and deliver the registration marker back.
        AllowControl,
    }

    /// A minimal NATS server that handles the connection handshake and then
    /// applies `policy`, rejecting exactly the permission under test. A denied
    /// SUB must not be mistaken for successful readiness.
    /// The `Notify` fires when the peer reads a SUB, which is how a test
    /// learns that registration has begun without guessing how long it takes.
    async fn nats_peer(
        policy: PeerPolicy,
    ) -> anyhow::Result<(
        Arc<async_nats::Client>,
        tokio_util::task::AbortOnDropHandle<anyhow::Result<()>>,
        Arc<tokio::sync::Notify>,
    )> {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        crate::init_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let subscribed = Arc::new(tokio::sync::Notify::new());
        let saw_subscribe = Arc::clone(&subscribed);
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            socket
                .write_all(b"INFO {\"max_payload\":1048576}\r\n")
                .await?;
            let (reader, mut writer) = socket.into_split();
            let mut reader = BufReader::new(reader);
            let mut control_sid = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await? == 0 {
                    break;
                }
                let parts: Vec<_> = line.split_whitespace().collect();
                match parts.first().copied() {
                    Some("PING") => writer.write_all(b"PONG\r\n").await?,
                    Some("SUB") => {
                        saw_subscribe.notify_one();
                        control_sid = parts.last().context("missing sid")?.to_string();
                        if policy == PeerPolicy::DenySubscribe {
                            writer
                                .write_all(b"-ERR 'Permissions Violation for Subscription'\r\n")
                                .await?;
                        }
                    }
                    Some("PUB") => {
                        let size: usize = parts.last().context("missing payload size")?.parse()?;
                        let mut payload = vec![0; size + 2];
                        reader.read_exact(&mut payload).await?;
                        let subject = parts.get(1).context("missing subject")?;
                        if policy == PeerPolicy::DenyPublish {
                            writer
                                .write_all(b"-ERR 'Permissions Violation for Publish'\r\n")
                                .await?;
                        } else if policy == PeerPolicy::AllowControl
                            && subject.ends_with(".__control.ready")
                        {
                            let header = format!("MSG {subject} {control_sid} {size}\r\n");
                            writer.write_all(header.as_bytes()).await?;
                            writer.write_all(&payload).await?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        }));
        let client = Arc::new(
            async_nats::ConnectOptions::new()
                .client_capacity(16)
                .connect(format!("nats://{addr}"))
                .await?,
        );
        Ok((client, server, subscribed))
    }

    #[tokio::test]
    async fn denied_control_permissions_fail_registration_and_release_the_lease()
    -> anyhow::Result<()> {
        for policy in [PeerPolicy::DenySubscribe, PeerPolicy::DenyPublish] {
            let (client, _server, _) = nats_peer(policy).await?;
            let host = crate::host::HostBuilder::default().build()?.start().await?;
            let mut builder = AttachedHostControl::builder(host.clone(), client);
            // A refusal only ever shows as the marker not coming back, so the
            // default wait would be spent in full on each permission.
            builder.options.startup_timeout = Duration::from_millis(500);
            let error = builder
                .attach()
                .await
                .err()
                .context("registration succeeded with denied permissions")?;
            let error = format!("{error:#}");
            assert!(error.contains("timed out"));
            // Nothing else tells the caller a refused permission from a slow
            // broker, so the message has to name what to check.
            assert!(error.contains("__control.ready") && error.contains("no_echo"));
            assert!(host.acquire_control().is_ok());
            assert_eq!(host.heartbeat().await?.id, host.id());
            host.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_owned_registration_stops_the_started_ingress() -> anyhow::Result<()> {
        use crate::host::http::{DevRouter, HostHandler as _, Ingress};
        let (client, _server, subscribed) = nats_peer(PeerPolicy::DenySubscribe).await?;
        let ingress = Arc::new(
            Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse()?)
                .build()
                .await?,
        );
        let cluster = ClusterHostBuilder::default()
            .with_host_group("cancelled-start")
            .with_nats_client(client)
            .with_http_handler(ingress.clone())
            .build()?;
        let start = tokio::spawn(cluster.start());
        // The host subscribes only once it has started, so the peer seeing the
        // SUB is the ingress being up and the start waiting on registration.
        tokio::time::timeout(Duration::from_secs(5), subscribed.notified()).await?;
        assert!(ingress.stopped().now_or_never().is_none());
        start.abort();
        assert!(start.await.is_err());
        tokio::time::timeout(Duration::from_secs(2), ingress.stopped()).await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_control_work_skips_missed_ticks() {
        let mut interval = control_interval(Duration::from_secs(1));
        interval.tick().await;
        tokio::time::sleep(Duration::from_millis(2100)).await;
        interval.tick().await;
        assert!(interval.tick().now_or_never().is_none());
    }

    /// Records the age each maintenance run was given.
    #[derive(Default)]
    struct RecordingMaintenance(Mutex<Vec<Duration>>);

    #[async_trait]
    impl crate::cache::OciCache for RecordingMaintenance {
        async fn oci_maintain(&self, age: Duration) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(age);
            Ok(())
        }
        fn oci_needs_maintenance(&self) -> bool {
            true
        }
    }

    impl RecordingMaintenance {
        /// Wait for a second run, which only the configured interval brings:
        /// the first tick is immediate whatever the interval is.
        async fn repeated_ages(&self) -> anyhow::Result<Vec<Duration>> {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let ages = self
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if ages.len() >= 2 {
                        return ages;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("the control loop did not repeat cache maintenance")
        }
    }

    /// The control loop maintains the backend the host was built with, at the
    /// configured interval and age, whether or not the control owns the host.
    #[tokio::test]
    async fn cleanup_uses_the_selected_backend_without_a_directory() -> anyhow::Result<()> {
        const INTERVAL: Duration = Duration::from_millis(10);
        const AGE: Duration = Duration::from_secs(60);

        let backend = Arc::new(RecordingMaintenance::default());
        let (client, _server, _) = nats_peer(PeerPolicy::AllowControl).await?;
        let cluster = ClusterHostBuilder::default()
            .with_host_builder(crate::host::Host::builder().with_oci_cache(backend.clone()))
            .with_host_group("cleanup")
            .with_nats_client(client)
            .with_artifact_cleaner(INTERVAL, AGE)
            .build()?;
        assert!(cluster.host().config().oci_cache_dir.is_none());
        let (_host, shutdown) = cluster.start().await?;
        let ages = backend.repeated_ages().await.context("owned host")?;
        assert!(ages.iter().all(|age| *age == AGE), "owned host: {ages:?}");
        shutdown.await?;

        let backend = Arc::new(RecordingMaintenance::default());
        let (client, _server, _) = nats_peer(PeerPolicy::AllowControl).await?;
        let host = crate::host::Host::builder()
            .with_oci_cache(backend.clone())
            .build()?
            .start()
            .await?;
        let control = AttachedHostControl::builder(host.clone(), client)
            .with_artifact_cleaner(INTERVAL, AGE)
            .attach()
            .await?;
        let ages = backend.repeated_ages().await.context("attached host")?;
        assert!(
            ages.iter().all(|age| *age == AGE),
            "attached host: {ages:?}"
        );
        control.shutdown().await?;
        host.stop().await
    }

    #[tokio::test]
    #[ignore = "requires Docker (NATS) or NATS_URL"]
    async fn registration_retains_requests_received_before_the_marker() -> anyhow::Result<()> {
        use testcontainers::{
            GenericImage,
            core::{IntoContainerPort as _, WaitFor},
            runners::AsyncRunner as _,
        };

        crate::init_crypto();
        let (_container, url) = match std::env::var("NATS_URL") {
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
        };
        let client = Arc::new(async_nats::connect(url).await?);
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let mut subscription = client.subscribe(host_subject(host.id())).await?;
        let inbox = client.new_inbox();
        let mut response = client.subscribe(inbox.clone()).await?;
        // Both SUBs, the real RPC, and the marker use one connection, fixing
        // their server order without relying on Client::flush or a delay.
        client
            .publish_with_reply(
                rpc_subject(host.id(), "heartbeat"),
                inbox,
                b"null".as_slice().into(),
            )
            .await?;
        // Fill registration to its cap, then a few starts past it, then a stop:
        // the excess starts are shed as the running loop would shed them, and
        // the stop is kept however full registration is.
        let start = rpc_subject(host.id(), "workload.start");
        for _ in 1..MAX_PENDING_REPLIES + 4 {
            client
                .publish(
                    start.clone(),
                    br#"{"workloadId":"queued"}"#.as_slice().into(),
                )
                .await?;
        }
        client
            .publish(
                rpc_subject(host.id(), "workload.stop"),
                br#"{"workloadId":"queued"}"#.as_slice().into(),
            )
            .await?;
        let pending = tokio::time::timeout(
            Duration::from_secs(2),
            verify_subscription(&mut subscription, &client, host.id()),
        )
        .await??;
        assert_eq!(pending.len(), MAX_PENDING_REPLIES + 1);
        assert_eq!(command_name(&pending[0]), "heartbeat");
        assert_eq!(
            command_name(pending.back().context("no retained stop")?),
            "workload.stop"
        );
        let (tx, rx) = oneshot::channel();
        let control = AttachedHostControl::new(
            tx,
            spawn_control_loop(
                host.clone(),
                client,
                subscription,
                pending,
                host.acquire_control()?,
                rx,
                HostControlLoopOptions::default(),
            ),
        );
        let reply = tokio::time::timeout(Duration::from_secs(2), response.next())
            .await?
            .context("reply subscription closed")?;
        let heartbeat: types::v2::HostHeartbeat = from_api(&reply.payload)?;
        assert_eq!(heartbeat.id, host.id());
        control.shutdown().await?;
        host.stop().await
    }

    /// Counts what the loop let through: starts and statuses together, which
    /// it bounds, and stops apart, which it never sheds.
    #[derive(Default)]
    struct CountingReplies {
        accepted: std::sync::atomic::AtomicUsize,
        stops: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl HostCommandHandler for CountingReplies {
        async fn start(
            &self,
            _defaults: &HostControlDefaults,
            _request: types::v2::WorkloadStartRequest,
        ) -> anyhow::Result<types::v2::WorkloadStartResponse> {
            self.accepted
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("test response")
        }
        async fn stop(
            &self,
            _defaults: &HostControlDefaults,
            _request: types::v2::WorkloadStopRequest,
        ) -> anyhow::Result<types::v2::WorkloadStopResponse> {
            self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("test response")
        }
        async fn status(
            &self,
            _defaults: &HostControlDefaults,
            _request: types::v2::WorkloadStatusRequest,
        ) -> anyhow::Result<types::v2::WorkloadStatusResponse> {
            self.accepted
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("test response")
        }
    }

    #[tokio::test]
    async fn saturated_replies_during_an_outage_bound_tasks_and_keep_the_loop_alive()
    -> anyhow::Result<()> {
        const STOPS: usize = 8;
        let (client, server, _) = nats_peer(PeerPolicy::DenyPublish).await?;
        let host = crate::host::HostBuilder::default().build()?.start().await?;
        let subscription = client.subscribe(host_subject(host.id())).await?;
        client.flush().await?;
        server.abort();
        let _ = server.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.connection_state() != async_nats::connection::State::Disconnected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        // Fill the client's bounded send channel so even the single publisher
        // cannot enqueue another response while the broker is unreachable.
        let mut saturated = false;
        for _ in 0..1024 {
            if tokio::time::timeout(
                Duration::from_millis(50),
                client.publish("test.backpressure", Vec::new().into()),
            )
            .await
            .is_err()
            {
                saturated = true;
                break;
            }
        }
        assert!(saturated, "NATS send channel did not fill");
        let mut pending = VecDeque::new();
        for index in 0..1024 {
            let mut msg = command_message(
                if index % 2 == 0 {
                    "workload.start"
                } else {
                    "workload.status"
                },
                br#"{"workloadId":"backpressure","workload":{}}"#.to_vec(),
            );
            msg.reply = Some("_INBOX.backpressure".into());
            pending.push_back(msg);
        }
        // Last, so they reach the loop once every slot and the reply queue are
        // taken by the commands above.
        for _ in 0..STOPS {
            let mut msg = command_message(
                "workload.stop",
                br#"{"workloadId":"backpressure"}"#.to_vec(),
            );
            msg.reply = Some("_INBOX.backpressure".into());
            pending.push_back(msg);
        }
        let handler = Arc::new(CountingReplies::default());
        let liveness = crate::host::probes::Liveness::new(Duration::from_millis(100));
        let (tx, rx) = oneshot::channel();
        let control = AttachedHostControl::new(
            tx,
            spawn_control_loop(
                host.clone(),
                client,
                subscription,
                pending,
                host.acquire_control()?,
                rx,
                HostControlLoopOptions {
                    handler: Some(handler.clone()),
                    liveness: Some(liveness.clone()),
                    heartbeat_interval: Duration::from_millis(10),
                    ..HostControlLoopOptions::default()
                },
            ),
        );
        // Every stop ran, though nothing had room for one: a stop turned away
        // is a workload left running. They were queued last, so this is also
        // the loop having worked through everything ahead of them.
        tokio::time::timeout(Duration::from_secs(5), async {
            while handler.stops.load(std::sync::atomic::Ordering::SeqCst) < STOPS {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("stops were shed while host control was saturated")?;
        let accepted = handler.accepted.load(std::sync::atomic::Ordering::SeqCst);
        assert!(accepted > 0);
        assert!(
            accepted <= MAX_PENDING_REPLIES + MAX_PENDING_STARTS + MAX_PENDING_QUERIES + 1,
            "unbounded commands ran while replies were stalled: {accepted}"
        );
        // Polled rather than read once: a stalled loop never beats again, while
        // a healthy one on a loaded machine is merely late.
        tokio::time::timeout(Duration::from_secs(5), async {
            while liveness
                .silence()
                .is_none_or(|silence| silence >= Duration::from_millis(100))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("control loop stopped turning while replies were stalled")?;
        let error = tokio::time::timeout(Duration::from_secs(10), control.shutdown())
            .await?
            .err()
            .context("disconnected attached shutdown lost its error")?;
        assert!(error.to_string().contains("timed out"));
        assert_eq!(host.heartbeat().await?.id, host.id());
        host.stop().await
    }

    /// Port 1 is privileged and nothing in a test environment listens on it, so
    /// a connection there is refused rather than left hanging.
    const REFUSED: &str = "nats://127.0.0.1:1";

    /// A host and its NATS come up together with no ordering between them, so a
    /// refusal at startup is a race to wait out. Exiting instead spends a pod
    /// restart on it, and restarts are the signal that something went wrong.
    #[tokio::test]
    async fn a_refused_connection_is_retried_for_the_whole_window() {
        const WINDOW: Duration = Duration::from_millis(700);

        let started = std::time::Instant::now();
        let err = connect_nats(
            REFUSED,
            NatsConnectionOptions {
                connect_retry: Some(WINDOW),
                ..Default::default()
            },
        )
        .await
        .expect_err("nothing is listening on port 1");

        assert!(
            started.elapsed() >= WINDOW,
            "gave up after {:?}, before the {WINDOW:?} window was out",
            started.elapsed()
        );
        let message = format!("{err:#}");
        assert!(
            message.contains("within"),
            "the error should say the window it exhausted: {message}"
        );
    }

    /// Waiting is for the deployment that cannot order its own startup. A
    /// command run against a NATS the operator already has up wants the
    /// refusal, not a minute of patience.
    #[tokio::test]
    async fn without_a_window_a_refused_connection_is_reported_at_once() {
        let started = std::time::Instant::now();
        connect_nats(REFUSED, NatsConnectionOptions::default())
            .await
            .expect_err("nothing is listening on port 1");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a refusal with no window took {:?}, so it was retried",
            started.elapsed()
        );
    }

    /// The credentials file is read on every connect, so a rotated one is what
    /// the next reconnect presents, and the connection keeps its name.
    #[tokio::test]
    async fn a_rotated_credentials_file_is_presented_on_reconnect() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::{accept_connect, creds_file};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("host.creds");
        let key = nkeys::KeyPair::new_user();
        std::fs::write(&path, creds_file("first.jwt", &key.seed()?))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let client = tokio::spawn(connect_nats(
            format!("nats://{addr}"),
            NatsConnectionOptions {
                name: Some("host:test".into()),
                auth: NatsAuth {
                    credentials: Some(path.clone()),
                    hook: Some(AuthHook::new(|auth| {
                        auth.token = auth.jwt.clone();
                        Ok(())
                    })),
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
        let first = accept_connect(&listener).await?;
        let _client = client.await??;
        assert_eq!(first["name"], "host:test");
        assert_eq!(first["jwt"], "first.jwt");
        assert_eq!(first["auth_token"], "first.jwt");
        assert!(first["sig"].is_string(), "the nonce went unsigned: {first}");

        std::fs::write(&path, creds_file("rotated.jwt", &key.seed()?))?;
        let second = accept_connect(&listener).await?;
        assert_eq!(second["name"], "host:test");
        assert_eq!(second["jwt"], "rotated.jwt");
        assert_eq!(second["auth_token"], "rotated.jwt");
        Ok(())
    }

    /// An embedder that opens its own connection keeps the rereading of
    /// credential files, and the inbox prefix it sets on top.
    #[tokio::test]
    async fn an_embedder_connection_rereads_credentials() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::accept_connect;

        let dir = tempfile::tempdir()?;
        let token = dir.path().join("token");
        std::fs::write(&token, "first")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = NatsAuth::default()
            .with_token_file(&token)
            .into_connect_options()?
            .custom_inbox_prefix("agent.inbox");

        let (first, client) = tokio::try_join!(accept_connect(&listener), async {
            options
                .connect(format!("nats://{}", listener.local_addr()?))
                .await
                .map_err(anyhow::Error::new)
        },)?;
        assert_eq!(first["auth_token"], "first");
        assert!(client.new_inbox().starts_with("agent.inbox."));

        std::fs::write(&token, "second")?;
        let second = accept_connect(&listener).await?;
        assert_eq!(second["auth_token"], "second");
        Ok(())
    }

    #[tokio::test]
    async fn connect_nats_sets_the_inbox_prefix() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::accept_connect;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = NatsConnectionOptions::default()
            .with_name("host:test")
            .with_inbox_prefix("runtime.inbox");
        let (connect, client) = tokio::try_join!(
            accept_connect(&listener),
            connect_nats(format!("nats://{}", listener.local_addr()?), options),
        )?;
        assert_eq!(connect["name"], "host:test");
        assert!(client.new_inbox().starts_with("runtime.inbox."));
        Ok(())
    }

    /// A server whose INFO omits `tls_required` gets a TLS handshake, never a
    /// plaintext CONNECT carrying the token.
    #[tokio::test]
    async fn a_configured_ca_requires_tls() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::{record_after_plaintext_info, write_ca};
        crate::init_crypto();

        let dir = tempfile::tempdir()?;
        let ca = write_ca(dir.path())?;
        let token = dir.path().join("token");
        std::fs::write(&token, "secret-token")?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = NatsConnectionOptions::default()
            .with_tls_ca(&ca)
            .with_auth(NatsAuth {
                token_file: Some(token),
                ..Default::default()
            });
        let (received, client) = tokio::join!(
            record_after_plaintext_info(&listener),
            connect_nats(format!("nats://{}", listener.local_addr()?), options),
        );
        let received = received?;
        assert!(!received.contains("CONNECT"), "{received}");
        assert!(!received.contains("secret-token"), "{received}");
        assert!(client.is_err());
        Ok(())
    }

    /// A client certificate is an identity to present, and only a TLS
    /// connection presents it.
    #[tokio::test]
    async fn a_client_certificate_requires_tls() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::record_after_plaintext_info;
        crate::init_crypto();

        let dir = tempfile::tempdir()?;
        let key = rcgen::KeyPair::generate()?;
        let cert = rcgen::CertificateParams::new(vec!["host".into()])?.self_signed(&key)?;
        let (cert_path, key_path) = (dir.path().join("tls.crt"), dir.path().join("tls.key"));
        std::fs::write(&cert_path, cert.pem())?;
        std::fs::write(&key_path, key.serialize_pem())?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = NatsConnectionOptions::default().with_tls_client_cert(cert_path, key_path);
        let (received, client) = tokio::join!(
            record_after_plaintext_info(&listener),
            connect_nats(format!("nats://{}", listener.local_addr()?), options),
        );
        assert!(!received?.contains("CONNECT"));
        assert!(client.is_err());
        Ok(())
    }

    /// A configuration mistake is not worth retrying for, so a host with a
    /// window still reports it at once rather than looking like it is waiting
    /// for NATS.
    #[tokio::test]
    async fn half_a_client_certificate_is_refused() {
        for options in [
            NatsConnectionOptions {
                tls_cert: Some("tls.crt".into()),
                ..Default::default()
            },
            NatsConnectionOptions {
                tls_key: Some("tls.key".into()),
                ..Default::default()
            },
        ] {
            let options = NatsConnectionOptions {
                connect_retry: Some(Duration::from_secs(60)),
                ..options
            };
            let err = connect_nats(REFUSED, options)
                .await
                .expect_err("half a client certificate must not connect");
            assert!(
                format!("{err:#}").contains("must be set together"),
                "{err:#}"
            );
        }
    }

    #[tokio::test]
    async fn websocket_servers_are_refused() {
        for servers in [
            vec!["ws://127.0.0.1:1"],
            vec!["wss://127.0.0.1:1"],
            vec!["WSS://127.0.0.1:1"],
            vec!["nats://127.0.0.1:1", "wss://127.0.0.1:1"],
        ] {
            let options = NatsConnectionOptions {
                connect_retry: Some(Duration::from_secs(60)),
                ..Default::default()
            };
            let err = connect_nats(&servers, options)
                .await
                .expect_err("a WebSocket server must not be dialed");
            assert!(
                format!("{err:#}").contains("WebSocket"),
                "{servers:?}: {err:#}"
            );
        }
    }

    /// The error names the server, and a server URL can carry credentials.
    #[tokio::test]
    async fn a_refused_websocket_server_keeps_its_credentials_out_of_the_error() {
        let err = connect_nats("wss://user:hunter2@127.0.0.1:1", Default::default())
            .await
            .expect_err("a WebSocket server must not be dialed");
        let message = format!("{err:#}");
        assert!(message.contains("127.0.0.1:1"), "{message}");
        assert!(!message.contains("hunter2"), "{message}");
    }

    #[tokio::test]
    async fn advertised_servers_are_only_added_when_discovery_is_enabled() -> anyhow::Result<()> {
        use crate::nats_test::accept_advertising;

        for ignore in [false, true] {
            let given = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let advertised = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let options = NatsConnectionOptions::default().with_ignore_discovered_servers(ignore);
            let (_socket, client) = tokio::try_join!(
                accept_advertising(&given, advertised.local_addr()?),
                connect_nats(format!("nats://{}", given.local_addr()?), options),
            )?;
            let pool = client.server_pool().await?;
            assert_eq!(pool.len(), if ignore { 1 } else { 2 });
            assert_eq!(
                pool.iter().filter(|s| s.is_discovered).count(),
                usize::from(!ignore)
            );
        }
        Ok(())
    }

    /// A `ws://` server is dialed without TLS, so a connection that requires TLS
    /// never takes one from the plaintext INFO.
    #[tokio::test]
    async fn a_tls_connection_ignores_advertised_servers() -> anyhow::Result<()> {
        let server = crate::nats_test::TlsServer::new()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let options = NatsConnectionOptions {
            tls_ca: Some(server.ca.clone()),
            ..Default::default()
        };
        let (_stream, client) = tokio::try_join!(
            server.accept_advertising(&listener, "ws://127.0.0.1:1"),
            connect_nats(
                format!("nats://localhost:{}", listener.local_addr()?.port()),
                options,
            ),
        )?;
        let pool = client.server_pool().await?;
        assert_eq!(pool.len(), 1);
        assert!(pool.iter().all(|s| !s.is_discovered));
        Ok(())
    }

    /// A `tls://` URL with no CA or client certificate still reads the INFO in
    /// plaintext before it upgrades, so it never takes an advertised server
    /// from it either. Checked on the decision itself: a live handshake would
    /// need a CA, which is the case `a_tls_connection_ignores_advertised_servers`
    /// already covers.
    #[test]
    fn a_tls_url_ignores_advertised_servers() -> anyhow::Result<()> {
        use async_nats::ToServerAddrs as _;
        let addrs = |urls: &[&str]| -> anyhow::Result<Vec<async_nats::ServerAddr>> {
            Ok(urls.to_server_addrs()?.collect())
        };
        let none = NatsConnectionOptions::default();
        assert!(ignores_discovered_servers(
            &none,
            &addrs(&["tls://localhost:4222"])?
        ));
        assert!(ignores_discovered_servers(
            &none,
            &addrs(&["TLS://localhost:4222"])?
        ));
        assert!(ignores_discovered_servers(
            &none,
            &addrs(&["nats://a:4222", "tls://b:4222"])?
        ));
        assert!(!ignores_discovered_servers(
            &none,
            &addrs(&["nats://localhost:4222"])?
        ));
        Ok(())
    }

    // Records the compatibility default. A safer default should break this test.
    #[tokio::test]
    async fn a_reconnect_follows_advertised_servers_by_default() -> anyhow::Result<()> {
        use crate::nats_test::accept_advertising;

        let given = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let advertised = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (socket, _client) = tokio::try_join!(
            accept_advertising(&given, advertised.local_addr()?),
            connect_nats(
                format!("nats://{}", given.local_addr()?),
                NatsConnectionOptions::default(),
            ),
        )?;
        drop(given);
        drop(socket);
        tokio::time::timeout(Duration::from_secs(5), advertised.accept()).await??;
        Ok(())
    }

    /// A credentials file that cannot be read reads the same on every attempt,
    /// so it is reported at once rather than retried for the whole window.
    #[tokio::test]
    async fn an_unreadable_credentials_file_is_not_retried() -> anyhow::Result<()> {
        use crate::nats_credentials::tests::accept_connect;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                let _ = accept_connect(&listener).await;
            }
        }));

        let started = std::time::Instant::now();
        let err = connect_nats(
            format!("nats://{addr}"),
            NatsConnectionOptions {
                connect_retry: Some(Duration::from_secs(30)),
                auth: NatsAuth {
                    credentials: Some("/nonexistent/host.creds".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .expect_err("the credentials file does not exist");
        assert!(format!("{err:#}").contains("host.creds"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    /// A host always keeps a start it can run and a core it can serve on.
    #[test]
    fn starts_leave_a_core_to_serve_with() {
        assert_eq!(starts_for_cores(0), 1);
        assert_eq!(starts_for_cores(1), 1);
        assert_eq!(starts_for_cores(2), 1);
        assert_eq!(starts_for_cores(4), 3);
        assert_eq!(starts_for_cores(5), MAX_CONCURRENT_STARTS);
        assert_eq!(starts_for_cores(64), MAX_CONCURRENT_STARTS);
    }

    /// Every instance limit a component declares on the wire has to reach the
    /// runtime. An in-process test builds `types::Component` directly and so
    /// never crosses this conversion, which is where a limit that exists on
    /// both sides can go missing — leaving the knob unreachable from a
    /// workload deployed through the operator.
    #[test]
    fn wire_limits_reach_the_runtime() {
        let wire = types::v2::Component {
            name: "pooled".to_string(),
            pool_size: 4,
            max_invocations: 100,
            max_concurrency: 8,
            reclaim_window_seconds: 30,
            reclaim_min_instances: 2,
            ..Default::default()
        };

        let component = component_from_wire(
            &wire,
            LoadedComponent {
                bytes: b"\0asm".as_slice().into(),
                digest: Some("sha256:abc".to_string()),
            },
            crate::types::LocalResources::default(),
        );
        assert_eq!(component.name, "pooled");
        assert_eq!(component.digest.as_deref(), Some("sha256:abc"));
        assert_eq!(component.pool_size, 4);
        assert_eq!(component.max_invocations, 100);
        assert_eq!(component.max_concurrency, 8);
        assert_eq!(component.reclaim_window_seconds, 30);
        assert_eq!(component.reclaim_min_instances, 2);

        // And the runtime reads those limits as the policy they name.
        assert_eq!(
            crate::engine::InstancePolicy::from_component(&component),
            crate::engine::InstancePolicy::Warm {
                pool_size: std::num::NonZeroUsize::new(4).unwrap(),
                max_invocations: std::num::NonZeroUsize::new(100),
                max_concurrency: std::num::NonZeroUsize::new(8).unwrap(),
                reclaim: Some(crate::engine::ReclaimPolicy {
                    window: std::time::Duration::from_secs(30),
                    min_instances: 2,
                }),
            }
        );
    }

    #[test]
    fn try_from_v2_local_resources_parses_allowed_hosts() {
        // Strings flowing in from the proto wire are parsed into typed
        // `AllowedHost` entries. Valid forms should round-trip cleanly.
        let proto = types::v2::LocalResources {
            memory_limit_mb: 0,
            cpu_limit: 0,
            config: Default::default(),
            environment: Default::default(),
            volume_mounts: vec![],
            allowed_hosts: vec![
                "*".to_string(),
                "*.example.com".to_string(),
                "api.example.com:8443".to_string(),
                "https://api.example.com".to_string(),
            ],
            allowed_ip_name_lookups: vec!["*.example.com".to_string(), "127.0.0.1".to_string()],
            allowed_host_loopback_ports: vec![],
        };
        let lr = crate::types::LocalResources::try_from(proto).expect("conversion should succeed");
        assert_eq!(lr.allowed_ip_name_lookups.len(), 2);
        assert!(matches!(
            lr.allowed_ip_name_lookups[0],
            AllowedIpName::SuffixWildcard { .. }
        ));
        assert!(matches!(
            lr.allowed_ip_name_lookups[1],
            AllowedIpName::Ip(_)
        ));
        assert_eq!(lr.allowed_hosts.len(), 4);
        assert!(matches!(lr.allowed_hosts[0], AllowedHost::Any));
        assert!(matches!(
            lr.allowed_hosts[1],
            AllowedHost::SuffixWildcard { .. }
        ));
        assert!(matches!(lr.allowed_hosts[2], AllowedHost::Authority(_)));
        assert!(matches!(lr.allowed_hosts[3], AllowedHost::Url(_)));
    }

    #[test]
    fn try_from_v2_local_resources_collects_all_allowed_hosts_errors() {
        // Three bad entries in one workload — the conversion should report
        // all three in a single error so the user doesn't have to iterate
        // fix → start → fail → fix → start → ... for each entry.
        //
        // The K8s pattern guards these at admission, but workloads built by
        // other paths land here. `*com` would match every .com, so accepting
        // it would silently widen egress.
        let proto = types::v2::LocalResources {
            memory_limit_mb: 0,
            cpu_limit: 0,
            config: Default::default(),
            environment: Default::default(),
            volume_mounts: vec![],
            allowed_hosts: vec![
                "*com".to_string(),                       // bare-star wildcard
                "https://api.example.com/v1".to_string(), // has path
                "example.com:notaport".to_string(),       // bad port
            ],
            allowed_ip_name_lookups: vec![],
            allowed_host_loopback_ports: vec![],
        };
        let err = crate::types::LocalResources::try_from(proto)
            .expect_err("conversion should reject all bad entries");
        let msg = format!("{err:#}");
        assert!(msg.contains("*com"), "{msg}");
        assert!(msg.contains("leading dot required"), "{msg}");
        assert!(msg.contains("/v1"), "{msg}");
        assert!(msg.contains("notaport"), "{msg}");
    }

    /// Every host setting here differs from its default, so one that is not
    /// carried over shows up as the default.
    #[tokio::test]
    async fn host_pull_settings_and_the_pull_secret_reach_workload_pulls() {
        let limit = 2 * oci::DEFAULT_MAX_COMPONENT_SIZE_BYTES;
        let timeout = Some(Duration::from_secs(7));
        let host_config = HostConfig {
            allow_oci_insecure: true,
            oci_pull_timeout: timeout,
            oci_max_component_size_bytes: Some(limit),
            ..Default::default()
        };
        assert_ne!(HostConfig::default().oci_pull_timeout, timeout);
        assert_ne!(OciConfig::default().timeout, timeout);

        let secret = types::v2::ImagePullSecret {
            username: "testuser".to_string(),
            password: "testpass".to_string(),
        };
        let credentials = ("testuser".to_string(), "testpass".to_string());
        for (name, secret, credentials) in [
            ("without a secret", None, None),
            ("with a secret", Some(secret), Some(credentials)),
        ] {
            let config = image_pull_secret_to_oci_config(
                &host_config,
                crate::cache::oci::standalone(None),
                &secret,
            );
            assert!(config.credentials == credentials, "credentials {name}");
            assert!(config.insecure, "insecure {name}");
            assert_eq!(config.timeout, timeout, "timeout {name}");
            assert_eq!(
                config.effective_max_component_size_bytes(),
                limit,
                "size limit {name}"
            );
        }

        let config = image_pull_secret_to_oci_config(
            &HostConfig::default(),
            crate::cache::oci::standalone(None),
            &None,
        );
        assert!(
            !config.insecure,
            "registries are verified unless told not to"
        );
        assert_eq!(
            config.effective_max_component_size_bytes(),
            oci::DEFAULT_MAX_COMPONENT_SIZE_BYTES
        );
    }
}
