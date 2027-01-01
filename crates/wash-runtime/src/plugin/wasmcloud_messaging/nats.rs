use std::collections::HashSet;
use std::sync::Arc;

use async_nats::Subscriber;
use tokio::sync::{RwLock, watch};
use tracing::{Instrument, debug, instrument, trace, warn};
use wasmtime::error::Context as _;

mod drain;

use drain::{Drain, Intake};

mod bindings {
    crate::wasmtime::component::bindgen!({
        world: "messaging",
        imports: { default: async | trappable | tracing },
        exports: { default: async | tracing },
    });
}

/// Bindings for the async `wasmcloud:messaging@0.3.0` surface, served off the
/// same NATS client. A separate `bindgen!` (rather than one shared module)
/// because each plugin implements the generated host traits for its own backend
/// — the same arrangement the sync world already uses across the three plugins.
mod async_bindings {
    crate::wasmtime::component::bindgen!({
        world: "async-messaging",
        imports: { default: async | trappable | tracing },
        exports: { default: async | tracing },
    });
}

// The two messaging surfaces, imported symmetrically: `*P2` is the sync
// `@0.2.0` binding, `*P3` the async `@0.3.0` one. Both are generated from the
// same WIT package but by different `bindgen!` invocations, so they are
// unrelated Rust types with identical names — aliasing both at the top keeps
// every use site below reading as a straight p2/p3 pair.
use bindings::wasmcloud::messaging0_2_0::consumer::{self as consumer_p2, Host as HostP2};
use bindings::wasmcloud::messaging0_2_0::types::{self as types_p2, Host as TypesHostP2};

use async_bindings::wasmcloud::messaging0_3_0::consumer::{
    self as consumer_p3, Host as HostP3, HostWithStore as HostWithStoreP3,
};
use async_bindings::wasmcloud::messaging0_3_0::types::{
    self as types_p3, BrokerMessage as AsyncBrokerMessage, Error as AsyncMsgError,
    Host as TypesHostP3,
};
use wasmtime::component::Accessor;

use super::MsgError;

super::async_messaging_conversions! {
    error: AsyncMsgError,
}

super::messaging_handler_dispatch! {
    sync: bindings,
    async: async_bindings,
}

use crate::engine::ctx::{ActiveCtx, SharedCtx, extract_active_ctx};
use crate::engine::workload::{ResolvedWorkload, ServiceMessaging, WorkloadItem};
use crate::observability::{MeterKind, Meters};
use crate::plugin::wasmcloud_messaging::Admitted;
use crate::plugin::{HostPlugin, WitInterfaces, WorkloadTracker};
use crate::wit::{ConfigStr, ConfigValue, WitInterface, WitWorld};

pub(crate) const PLUGIN_MESSAGING_ID: &str = "wasmcloud-messaging";
const CONSUMER_GROUP_CONFIG: &str = "consumer_group";
const BROADCAST_CONSUMER_GROUP: &str = "broadcast";
const DEFAULT_CONSUMER_GROUP_PREFIX: &str = "wasmcloud";
const MAX_DEFAULT_CONSUMER_GROUP_LEN: usize = 128;

pub struct ComponentData {
    subscriptions: Vec<String>,
    consumer_group: ConsumerGroup,
    cancel_token: tokio_util::sync::CancellationToken,
    drain: Drain,
    task_handle: Option<tokio::task::JoinHandle<()>>,
    /// Bounds how many messages this component processes at once, and so how
    /// many instances the subscription may create. See [`super::Admission`].
    admission: super::Admission,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConsumerGroup {
    Grouped(String),
    Broadcast,
}

/// A component's own config, which is text, or else the interface's, which may
/// be a secret.
fn first<'a>(
    local: &'a Option<String>,
    interface: &'a Option<ConfigValue>,
) -> Option<ConfigStr<'a>> {
    local
        .as_deref()
        .map(ConfigStr::from)
        .or_else(|| interface.as_ref()?.as_config_str())
}

impl ConsumerGroup {
    fn resolve(
        configured: Option<&str>,
        workload_namespace: &str,
        workload_name: &str,
        component_name: &str,
    ) -> anyhow::Result<Self> {
        match configured {
            None => Ok(Self::Grouped(default_consumer_group(
                workload_namespace,
                workload_name,
                component_name,
            ))),
            Some(value) if value == BROADCAST_CONSUMER_GROUP => Ok(Self::Broadcast),
            Some(value) => {
                validate_consumer_group(value)?;
                Ok(Self::Grouped(value.to_string()))
            }
        }
    }

    #[cfg(test)]
    fn name(&self) -> Option<&str> {
        match self {
            Self::Grouped(name) => Some(name),
            Self::Broadcast => None,
        }
    }
}

fn admission_workload_name<'a>(
    local: Option<&'a str>,
    interface: Option<&'a ConfigValue>,
    fallback: &'a str,
) -> &'a str {
    super::parse_admission_group(local)
        .or_else(|| super::parse_admission_group(interface.and_then(ConfigValue::as_text)))
        .unwrap_or(fallback)
}

#[derive(Clone)]
pub struct NatsMessaging {
    tracker: Arc<RwLock<WorkloadTracker<(), ComponentData>>>,
    client: Arc<async_nats::Client>,
    meters: Arc<RwLock<Meters>>,
    limits: super::MessagingLimits,
}

impl NatsMessaging {
    /// Build the plugin with the default messaging ceilings
    /// ([`super::DEFAULT_MAX_IN_FLIGHT_HOST`] /
    /// [`super::DEFAULT_MAX_IN_FLIGHT_PER_COMPONENT`]).
    pub fn new(client: Arc<async_nats::Client>) -> Self {
        Self::with_limits(client, super::MessagingLimits::default())
    }

    /// Build the plugin with operator-configured ceilings. The `limits` carry
    /// the host-wide semaphore, so pass the *same* value to every messaging
    /// backend on a host or each gets its own host budget.
    pub fn with_limits(client: Arc<async_nats::Client>, limits: super::MessagingLimits) -> Self {
        Self {
            client,
            tracker: Arc::new(RwLock::new(WorkloadTracker::default())),
            meters: Arc::new(RwLock::new(Meters::new(MeterKind::Off))),
            limits,
        }
    }
}

impl<'a> HostP2 for ActiveCtx<'a> {
    #[instrument(name = "wasmcloud.messaging.request", skip_all, fields(subject = %subject, timeout_ms))]
    async fn request(
        &mut self,
        subject: String,
        body: Vec<u8>,
        timeout_ms: u32,
    ) -> wasmtime::Result<Result<types_p2::BrokerMessage, String>> {
        let plugin = self.try_get_plugin::<NatsMessaging>(PLUGIN_MESSAGING_ID)?;

        let timeout_duration = std::time::Duration::from_millis(timeout_ms as u64);
        let request_future = plugin.client.request(subject, body.into());

        let resp = match tokio::time::timeout(timeout_duration, request_future).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(e)) => {
                warn!("failed to send request: {e}");
                return Ok(Err(format!("failed to send request: {e}")));
            }
            Err(_) => {
                warn!("request timed out after {timeout_ms}ms");
                return Ok(Err(format!("request timed out after {timeout_ms}ms")));
            }
        };
        let reply_to = resp.reply.as_ref().map(|r| r.to_string());
        Ok(Ok(types_p2::BrokerMessage {
            subject: resp.subject.to_string(),
            reply_to,
            body: resp.payload.into(),
        }))
    }

    #[instrument(name = "wasmcloud.messaging.publish", skip_all, fields(subject = %msg.subject, reply_to = %msg.reply_to.as_deref().unwrap_or("<none>")))]
    async fn publish(
        &mut self,
        msg: types_p2::BrokerMessage,
    ) -> wasmtime::Result<Result<(), String>> {
        let plugin = self.try_get_plugin::<NatsMessaging>(PLUGIN_MESSAGING_ID)?;

        let subject = msg.subject;

        if let Some(reply_to) = msg.reply_to {
            plugin
                .client
                .publish_with_reply(subject, reply_to, msg.body.into())
                .await
                .context("failed to send message")?;
        } else {
            plugin
                .client
                .publish(subject, msg.body.into())
                .await
                .context("failed to send message")?;
        }

        Ok(Ok(()))
    }
}

impl<'a> TypesHostP2 for ActiveCtx<'a> {}

/// The async `@0.3.0` consumer, over the same NATS client as the sync one.
///
/// `async func`s bind through wasmtime's concurrent ABI, so these are `async
/// fn`s on `SharedCtx` taking an [`Accessor`] rather than `&mut self` methods on
/// `ActiveCtx`. Errors are classified into [`MsgError`] and lowered into the WIT
/// `error` variant. Note this differs from the sync `publish` above, which
/// *traps* the guest on a publish failure; the async surface reports it as an
/// ordinary `result` error, which is what the WIT says it is.
impl<T: 'static + Send> HostWithStoreP3<T> for SharedCtx {
    async fn request(
        accessor: &Accessor<T, Self>,
        subject: String,
        body: wasmtime::component::StreamReader<u8>,
        timeout_ms: Option<u32>,
    ) -> wasmtime::Result<Result<AsyncBrokerMessage, AsyncMsgError>> {
        let plugin =
            accessor.with(|mut a| a.get().try_get_plugin::<NatsMessaging>(PLUGIN_MESSAGING_ID))?;

        // The client takes a complete payload, so the body is drained before the
        // request goes out (see `collect_body`). `timeout-ms` therefore covers
        // only the broker round-trip, not how fast the guest wrote the body.
        let body = match super::collect_body(accessor, body).await? {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Err(e.into())),
        };

        // `None` falls through to the NATS client's own request timeout
        // (10s unless configured otherwise); `TimedOut` classifies below.
        let request_future = plugin.client.request(subject, body.into());
        let resp = match timeout_ms {
            Some(ms) => {
                let duration = std::time::Duration::from_millis(ms as u64);
                match tokio::time::timeout(duration, request_future).await {
                    Ok(Ok(msg)) => msg,
                    Ok(Err(e)) => return Ok(Err(classify_request(&e).into())),
                    Err(_) => {
                        warn!("request timed out after {ms}ms");
                        return Ok(Err(AsyncMsgError::Timeout));
                    }
                }
            }
            None => match request_future.await {
                Ok(msg) => msg,
                Err(e) => return Ok(Err(classify_request(&e).into())),
            },
        };
        let body = super::mint_body(accessor, resp.payload.into())?;
        Ok(Ok(AsyncBrokerMessage {
            subject: resp.subject.to_string(),
            reply_to: resp.reply.as_ref().map(|r| r.to_string()),
            body,
        }))
    }

    async fn publish(
        accessor: &Accessor<T, Self>,
        msg: AsyncBrokerMessage,
    ) -> wasmtime::Result<Result<(), AsyncMsgError>> {
        let plugin =
            accessor.with(|mut a| a.get().try_get_plugin::<NatsMessaging>(PLUGIN_MESSAGING_ID))?;

        let AsyncBrokerMessage {
            subject,
            body,
            reply_to,
        } = msg;
        let body = match super::collect_body(accessor, body).await? {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Err(e.into())),
        };

        let result = if let Some(reply_to) = reply_to {
            plugin
                .client
                .publish_with_reply(subject, reply_to, body.into())
                .await
        } else {
            plugin.client.publish(subject, body.into()).await
        };
        Ok(result.map_err(|e| classify_publish(&e).into()))
    }
}

impl HostP3 for ActiveCtx<'_> {}
impl TypesHostP3 for ActiveCtx<'_> {}

/// Classify an `async_nats` request failure into a [`MsgError`].
///
/// `NoResponders` has no named WIT case — the broker is healthy and the subject
/// is valid, there is simply nothing subscribed — so it stays `Other` rather
/// than being misreported as a timeout or an unavailable broker.
pub(super) fn classify_request(e: &async_nats::RequestError) -> MsgError {
    use async_nats::RequestErrorKind::*;
    let detail = format!("failed to send request: {e}");
    match e.kind() {
        TimedOut => MsgError::Timeout(detail),
        InvalidSubject => MsgError::SubjectInvalid(detail),
        MaxPayloadExceeded => MsgError::MessageTooLarge(detail),
        Other => MsgError::BrokerUnavailable(detail),
        NoResponders => MsgError::Other(detail),
    }
}

/// Classify an `async_nats` publish failure into a [`MsgError`].
pub(super) fn classify_publish(e: &async_nats::PublishError) -> MsgError {
    use async_nats::PublishErrorKind::*;
    let detail = format!("failed to send message: {e}");
    match e.kind() {
        InvalidSubject => MsgError::SubjectInvalid(detail),
        MaxPayloadExceeded => MsgError::MessageTooLarge(detail),
        Send => MsgError::BrokerUnavailable(detail),
    }
}

#[async_trait::async_trait]
impl HostPlugin for NatsMessaging {
    fn id(&self) -> &'static str {
        PLUGIN_MESSAGING_ID
    }

    /// Serves both messaging revisions. A workload selects one by the version on
    /// its `wasmcloud:messaging` host-interface entry; a versionless entry gets
    /// the sync `@0.2.0` surface, preserving the behaviour of workloads written
    /// before `@0.3.0` existed.
    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([
                WitInterface::from("wasmcloud:messaging/consumer,types@0.2.0"),
                WitInterface::from("wasmcloud:messaging/consumer,types@0.3.0"),
            ]),
            exports: HashSet::from([
                WitInterface::from("wasmcloud:messaging/handler@0.2.0"),
                WitInterface::from("wasmcloud:messaging/handler@0.3.0"),
            ]),
        }
    }

    async fn inject_meters(&self, meters: &Meters) {
        *self.meters.write().await = meters.clone();
    }

    async fn on_workload_item_bind<'a>(
        &self,
        component_handle: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let Some(interface) = interfaces.get("wasmcloud", "messaging", &[]) else {
            return Ok(());
        };

        // Subscriptions come from this component's own `LocalResources.config`
        // (so workers in one workload can subscribe to different subjects),
        // falling back to the workload-scoped host interface config. Capture
        // the host-interface fallback before borrowing the component.
        let interface_subscriptions = interface.config.expose("subscriptions").map(str::to_string);
        let interface_consumer_group = interface.config.get_value(CONSUMER_GROUP_CONFIG).cloned();
        let interface_max_in_flight = interface
            .config
            .get_value(super::MAX_IN_FLIGHT_CONFIG)
            .cloned();
        let interface_admission_wait = interface
            .config
            .get_value(super::ADMISSION_WAIT_CONFIG)
            .cloned();
        let interface_admission_group = interface
            .config
            .get_value(super::ADMISSION_GROUP_CONFIG)
            .cloned();

        // Bind only the revision(s) the workload actually declared: the two
        // surfaces are separate linker instances, and binding one a component
        // never imports is harmless but binding the wrong one is not.
        if super::declares_async_messaging(&interfaces) {
            types_p3::add_to_linker::<_, SharedCtx>(
                component_handle.linker()?,
                extract_active_ctx,
            )?;
            consumer_p3::add_to_linker::<_, SharedCtx>(
                component_handle.linker()?,
                extract_active_ctx,
            )?;
        } else {
            types_p2::add_to_linker::<_, SharedCtx>(
                component_handle.linker()?,
                extract_active_ctx,
            )?;
            consumer_p2::add_to_linker::<_, SharedCtx>(
                component_handle.linker()?,
                extract_active_ctx,
            )?;
        }

        let local_subscriptions = component_handle
            .local_resources()
            .config
            .get("subscriptions")
            .cloned();
        let local_consumer_group = component_handle
            .local_resources()
            .config
            .get(CONSUMER_GROUP_CONFIG)
            .cloned();
        let local_max_in_flight = component_handle
            .local_resources()
            .config
            .get(super::MAX_IN_FLIGHT_CONFIG)
            .cloned();
        let local_admission_wait = component_handle
            .local_resources()
            .config
            .get(super::ADMISSION_WAIT_CONFIG)
            .cloned();
        let local_admission_group = component_handle
            .local_resources()
            .config
            .get(super::ADMISSION_GROUP_CONFIG)
            .cloned();

        // Track a handler component OR a long-lived handler service:
        // `WorkloadItem` derefs to the underlying metadata for both, so the
        // subscriber loop is set up either way (and its receive loop delivers to
        // the running service when one is registered). Works whether or not the
        // workload declares a `wasmcloud:messaging` host interface entry, and
        // matches the handler export version-tolerantly.
        if super::exports_messaging_handler(&component_handle.world()) {
            let raw = local_subscriptions.or(interface_subscriptions);
            let raw_subscriptions = super::parse_subscriptions(raw.as_deref());
            let component_name = match component_handle {
                WorkloadItem::Component(component) => component.name().to_string(),
                // A long-lived handler service has no per-message instance to
                // bound; its delivery path is gated elsewhere.
                WorkloadItem::Service(_) => "service".to_string(),
            };
            let max_in_flight =
                super::parse_max_in_flight(first(&local_max_in_flight, &interface_max_in_flight));
            let configured_group = first(&local_consumer_group, &interface_consumer_group);
            let resolved_group = ConsumerGroup::resolve(
                configured_group.map(ConfigStr::expose),
                component_handle.workload_namespace(),
                &component_handle.replica_set_name(),
                &component_name,
            );
            let consumer_group = match configured_group {
                Some(group) => group.guard(CONSUMER_GROUP_CONFIG, resolved_group)?,
                None => resolved_group?,
            };

            let admission_wait = super::parse_admission_wait(first(
                &local_admission_wait,
                &interface_admission_wait,
            ));
            // It both attributes a shed message to something a manifest author
            // recognizes and selects the gate, so replicas of this deployment
            // on this host share one ceiling rather than getting one apiece.
            // The workload name is looser than the consumer group's above:
            // unrelated workloads may share a ceiling, but not a queue group.
            let workload_name = admission_workload_name(
                local_admission_group.as_deref(),
                interface_admission_group.as_ref(),
                component_handle.stable_workload_name(),
            );
            let identity = super::AdmissionIdentity::new(
                component_handle.workload_namespace(),
                workload_name,
                &component_name,
            );
            let admission = self
                .limits
                .admission(&identity, max_in_flight)
                .with_admission_wait(admission_wait)
                .with_subscriptions(&raw_subscriptions);

            debug!(
                component_id = component_handle.id(),
                subscriptions = ?raw_subscriptions,
                max_in_flight = admission.limit(),
                "tracking handler component for NATS messaging"
            );
            let cancel_token = tokio_util::sync::CancellationToken::new();
            self.tracker.write().await.add_component(
                component_handle,
                ComponentData {
                    drain: Drain::new(cancel_token.clone()),
                    cancel_token,
                    subscriptions: raw_subscriptions,
                    consumer_group,
                    task_handle: None,
                    admission,
                },
            );
        }

        Ok(())
    }

    #[instrument(name = "wasmcloud.messaging.on_workload_resolved", skip_all, fields(component_id = %component_id, workload.id = %workload.id()))]
    async fn on_workload_resolved(
        &self,
        workload: &ResolvedWorkload,
        component_id: &str,
    ) -> anyhow::Result<()> {
        debug!("on_workload_resolved entered for NATS messaging");

        let (cancel_token, drain, subjects, consumer_group, admission) = {
            let lock = self.tracker.read().await;
            match lock.get_component_data(component_id) {
                Some(data) => (
                    data.cancel_token.clone(),
                    data.drain.clone(),
                    data.subscriptions.clone(),
                    data.consumer_group.clone(),
                    data.admission.clone(),
                ),
                None => {
                    debug!("no tracker entry for component, skipping subscription setup");
                    return Ok(());
                }
            }
        };

        debug!(?subjects, "loaded subscriptions from tracker");

        if subjects.is_empty() {
            debug!("no subscriptions configured, skipping subscription setup");
            return Ok(());
        }

        // A long-lived handler service has no per-component instance to
        // pre-instantiate; its receive loop delivers to the running service
        // instead. Only components get a `MessagingPre` for per-message work.
        let pre = match workload.instantiate_pre(component_id).await {
            Ok(instance_pre) => Some(
                HandlerTarget::new(instance_pre).context("failed to instantiate messaging pre")?,
            ),
            Err(e) => {
                trace!(component_id, error = %e, "no per-message instance (long-lived service); messages delivered to the service");
                None
            }
        };

        let admission = match &pre {
            Some(_) => admission.with_workload(workload, component_id).await?,
            None => admission,
        };

        let workload = workload.clone();
        let component_id = component_id.to_string();
        let tracker_component_id = component_id.clone();

        let mut subscriptions = Vec::<Subscriber>::new();
        for subject in &subjects {
            debug!(
                %subject,
                "subscribing to NATS subject"
            );
            let result = match &consumer_group {
                ConsumerGroup::Grouped(group) => {
                    self.client
                        .queue_subscribe(subject.clone(), group.clone())
                        .await
                }
                ConsumerGroup::Broadcast => self.client.subscribe(subject.clone()).await,
            };
            let sub = match result {
                Ok(sub) => sub,
                Err(e) => {
                    for sub in subscriptions {
                        drop(sub);
                    }
                    return Err(
                        anyhow::anyhow!(e).context(format!("failed to subscribe to {subject}"))
                    );
                }
            };
            debug!(
                %subject,
                "successfully subscribed"
            );

            subscriptions.push(sub);
        }

        // Make sure NATS has actually processed all the subscriptions above
        // before we let `on_workload_resolved` return Ok. `client.flush()`
        // only flushes the local TCP write buffer — NATS may not have seen
        // the SUB protocol messages yet by the time it returns, so a
        // request to the subscribed subject fired immediately after can
        // race ahead and get "no responders". To force a true server-side
        // round-trip we subscribe to a fresh inbox subject, publish a single
        // sentinel byte to it, and wait for the message to come back. NATS
        // processes commands per-connection in order, so by the time the
        // sentinel arrives, every SUB queued earlier on this connection has
        // also been processed. See https://github.com/wasmCloud/wasmCloud/issues/5074.
        if let Err(e) = sync_with_server(&self.client).await {
            warn!(error = ?e, "failed to sync subscriptions with NATS server");
        }

        let mut intake = Intake::new(subscriptions, drain.stop.clone());
        let deliveries = drain.deliveries;
        let guest_meter = self.meters.read().await.guest();
        // The identity every message on this component is measured under,
        // resolved once here rather than per delivery.
        let identity = workload.component_identity(&component_id).await;
        let attributes = identity.attributes(PLUGIN_MESSAGING_ID, super::MESSAGING_OPERATION);

        // The loop runs for the workload's life, so its span is a root of its
        // own, linked to the start that created it. Parenting it on the
        // current span would hold the start's span, and every span above it
        // (`workload_start`, `handle_command`), open for as long as the
        // workload runs, keeping them unexported and in memory. DEBUG, so a
        // host not tracing at that level keeps no span per subscriber at all.
        let span = tracing::debug_span!(
            parent: None,
            "wasmcloud.messaging.subscriber",
            workload.id = %workload.id(),
            component_id = %component_id,
        );
        span.follows_from(tracing::Span::current());
        // Only a service's own subscriptions wait on it; a component serves
        // each message on an instance of its own.
        let mut service = (workload.service_id() == Some(component_id.as_str()))
            .then(|| workload.watch_service_messaging());
        let handle = drain.subscriber.spawn(async move {
            debug!(
                parent: &span,
                subjects = ?subjects,
                "NATS subscriber loop started"
            );
            loop {
                intake.settle();
                // Take a message only while the service can handle it. The rest
                // of the queue group never sees one taken here, so messages
                // wait in the subscription while the service starts, and the
                // subscription ends with the service.
                if let Some(service) = &mut service {
                    let ended = tokio::select! {
                        state = service.wait_for(|state| *state != ServiceMessaging::Starting) => {
                            !matches!(state.as_deref(), Ok(ServiceMessaging::Serving))
                        }
                        _ = intake.drained() => break,
                        _ = cancel_token.cancelled() => break,
                    };
                    if ended {
                        // Stopping a workload ends its service too.
                        if !intake.stopping() && !workload.released() {
                            warn!(
                                parent: &span,
                                workload.id = %workload.id(),
                                component_id = %component_id,
                                "service is no longer running; ending its NATS subscriptions"
                            );
                        }
                        break;
                    }
                }
                tokio::select! {
                    // Messages last, so that none is taken for a workload that
                    // is stopping or a service already known to be gone.
                    biased;
                    _ = cancel_token.cancelled() => {
                        debug!(
                            parent: &span,
                            component_id = %component_id,
                            "NATS subscriber loop cancelled"
                        );
                        break;
                    }
                    _ = service_changed(&mut service) => {}
                    maybe_msg = intake.next() => {
                        let msg = match maybe_msg {
                            None if intake.stopping() => {
                                debug!(
                                    parent: &span,
                                    component_id = %component_id,
                                    "NATS subscriber loop drained"
                                );
                                break;
                            }
                            None => {
                                warn!(
                                    parent: &span,
                                    workload.id = %workload.id(),
                                    component_id = %component_id,
                                    "NATS subscriber stream closed unexpectedly; handler will stop receiving messages"
                                );
                                break;
                            }
                            Some(msg) => {
                                msg
                            }
                        };

                        let subject = msg.subject.to_string();
                        let reply_to = msg.reply.as_ref().map(|r| r.to_string());
                        let body: Vec<u8> = msg.payload.into();

                        // Only the trigger-service branch below needs the
                        // handler; a per-message component is delivered to
                        // without it. A gone handler therefore skips that
                        // branch rather than ending the loop — the message is
                        // already consumed, and tearing the subscriptions down
                        // here would drop it with nothing able to redeliver.
                        let http_handler = workload.try_http_handler();

                        // Unless nothing else can serve it either. A workload
                        // whose handler is its trigger service has no
                        // per-message instance to fall back to, so going on
                        // would win this component's share of a queue group
                        // forever and drop every message in it.
                        if http_handler.is_none() && pre.is_none() {
                            warn!(
                                parent: &span,
                                workload.id = %workload.id(),
                                component_id = %component_id,
                                "host is gone and this component has no per-message \
                                 instance; ending the NATS subscriber loop"
                            );
                            break;
                        }

                        // If this workload runs a long-lived trigger service for
                        // messaging, deliver to it (preserving its in-memory
                        // state) rather than instantiating a component per message.
                        if let Some(http_handler) = &http_handler
                            && http_handler
                                .has_trigger_service_messaging(workload.id())
                                .await
                        {
                            let broker = crate::host::trigger_service::BrokerMessage {
                                subject: subject.clone(),
                                body,
                                reply_to,
                            };
                            let delivery = http_handler.deliver_trigger_service_message(
                                workload.id(),
                                broker,
                                attributes.clone(),
                            );
                            let delivered = tokio::select! {
                                delivered = intake.during(delivery) => delivered,
                                _ = cancel_token.cancelled() => break,
                            };
                            match delivered {
                                Ok(Ok(())) => debug!(%subject, "trigger service handled message"),
                                Ok(Err(e)) => {
                                    warn!(workload.id = %workload.id(), %subject, error = %e, "trigger service message handler returned error")
                                }
                                Err(e) => {
                                    warn!(workload.id = %workload.id(), %subject, error = %e, "failed to deliver message to trigger service")
                                }
                            }
                            continue;
                        }

                        let Some(pre) = &pre else {
                            warn!(
                                workload.id = %workload.id(),
                                %subject,
                                component_id = %component_id,
                                "no trigger service registered and no per-message instance; dropping message"
                            );
                            continue;
                        };

                        // Admission. Taken BEFORE any store or instance is
                        // built and held until the handler returns, so the
                        // ceiling is structural rather than advisory. For a
                        // component with no pool it is equally a ceiling on
                        // instances, one per permit; for a pooled one the
                        // instance count is bounded by `poolSize` and only the
                        // deliveries past it build stores of their own.
                        //
                        // Waiting here stops us draining the subscription.
                        // That cannot back up the socket or endanger the shared
                        // connection — async-nats' reader `try_send`s into a
                        // per-subscription buffer and drops on overflow rather
                        // than blocking — but the overflow it does cause is
                        // silent, so the wait is bounded and we shed loudly at
                        // the deadline instead of letting the buffer discard
                        // messages nobody counted.
                        //
                        // Selecting on the cancel token keeps shutdown prompt
                        // while parked on a saturated semaphore, and is
                        // cancel-safe: dropping the future releases whichever
                        // permit it had already taken.
                        // Looked up before admission: a warm instance already
                        // holds its pool slots, so only a store of this
                        // delivery's own reserves them (see `PoolCharge`).
                        let pool = if pre.serves_async() {
                            workload.instance_pool_for_component(&component_id).await
                        } else {
                            None
                        };
                        let charge = if pool.is_some() {
                            super::PoolCharge::Defer
                        } else {
                            super::PoolCharge::Reserve
                        };
                        let permit = tokio::select! {
                            admitted = intake.during(admission.acquire_before_deadline(&component_id, &subject, charge)) => {
                                match admitted {
                                    Admitted::Slot(permit) => permit,
                                    // Already logged and counted; drop this
                                    // message and resume draining.
                                    //
                                    // A request/reply caller is NOT told, and
                                    // waits out its own `timeout_ms`. Telling
                                    // it would mean publishing to `reply_to`,
                                    // and `request` resolves on the first
                                    // message to reach its inbox — so where
                                    // more than one component subscribes to a
                                    // subject, the saturated one's instant
                                    // notice would beat a healthy one's real
                                    // reply and fail a request that was about
                                    // to succeed. The in-memory backend can
                                    // fast-fail precisely because it knows its
                                    // own fan-out; here that is unknowable
                                    // from inside a single subscriber.
                                    Admitted::Shed => continue,
                                    // Closed: the component is going away.
                                    Admitted::Closed => break,
                                }
                            }
                            _ = cancel_token.cancelled() => {
                                debug!(
                                    parent: &span,
                                    component_id = %component_id,
                                    "NATS subscriber loop cancelled while awaiting admission"
                                );
                                break;
                            }
                        };

                        let span = tracing::span!(
                            tracing::Level::INFO,
                            "incoming_wasmcloud_message",
                            subject = %subject,
                            reply_to = %reply_to.as_deref().unwrap_or("<none>"),
                        );

                        // An async `@0.3.0` handler on a component that opted
                        // into pooling is served on a warm instance, honouring
                        // the `poolSize`, `maxInvocations` and `maxConcurrency`
                        // it declared. Everything else keeps a store per
                        // message: without a pool there is nothing to reuse,
                        // and the sync `@0.2.0` call holds `&mut Store` so it
                        // could not share an instance anyway.
                        if let Some(pool) = pool {
                            let msg = crate::host::trigger_service::BrokerMessage {
                                subject,
                                body,
                                reply_to,
                            };
                            let attributes = attributes.clone();
                            let workload = workload.clone();
                            let component_id = component_id.clone();
                            let instance_pre = pre.instance_pre().clone();
                            let admission = admission.clone();
                            deliveries.spawn(async move {
                                // The permit goes along: released on
                                // completion, trap or not — which is what
                                // frees the slot this message holds — and
                                // reserved against if a store gets built.
                                let result = super::deliver_pooled(
                                    &workload,
                                    &component_id,
                                    &instance_pre,
                                    &pool,
                                    &admission,
                                    permit,
                                    msg,
                                    attributes,
                                )
                                .instrument(span)
                                .await;
                                super::log_delivery(&result);
                            });
                            continue;
                        }

                        let store = tokio::select! {
                            store = intake.during(workload.new_store_as(&component_id, Some(&identity))) => store,
                            _ = cancel_token.cancelled() => break,
                        };
                        let mut store = match store {
                            Err(e) => {
                                warn!(workload.id = %workload.id(), "failed to create store for component {component_id}: {e}");
                                continue;
                            }
                            Ok(s) => s,
                        };
                        let proxy = tokio::select! {
                            proxy = intake.during(pre.instantiate(&mut store)) => proxy,
                            _ = cancel_token.cancelled() => break,
                        };
                        let proxy = match proxy {
                            Err(e) => {
                                warn!(workload.id = %workload.id(), "failed to instantiate component {component_id}: {e}");
                                continue;
                            }
                            Ok(p) => p,
                        };
                        let msg = types_p2::BrokerMessage {
                            subject,
                            reply_to,
                            body,
                        };

                        let guest_meter = guest_meter.clone();

                        // Nothing awaits this call, so its deadline is a timer
                        // outliving the store's own task; without it a guest
                        // pinned on a poison message holds this store, and its
                        // instance slot, for the life of the host.
                        let call = crate::engine::abandon::DispatchedCall::new(
                            "messaging (per-message store)",
                            crate::timeouts::messaging_deliver(),
                        );
                        let abandoned = store.data().abandoned.watch(call.flag());
                        let deadline = call.arm_on_timer();

                        let attributes = std::sync::Arc::clone(&attributes);
                        deliveries.spawn(async move {
                            // Released on completion, trap or not — which is
                            // what frees the instance slot this message holds.
                            let _permit = permit;
                            // Dropped when the call ends, however it ends.
                            let _abandoned = abandoned;
                            let _deadline = deadline;
                            let result = guest_meter.observe(
                                &attributes,
                                &mut store,
                                async move |store| {
                                    proxy
                                        .call_handle_message(store, &msg)
                                        .instrument(span)
                                        .await
                                        .map_err(Into::into)
                                }
                            ).await;

                            super::log_delivery(&result);
                        });
                    }
                }
            }

            let dropped = intake.unhandled().await;
            if dropped > 0 {
                warn!(
                    parent: &span,
                    workload.id = %workload.id(),
                    component_id = %component_id,
                    dropped,
                    "NATS subscriber loop ended with messages it did not handle; dropping them"
                );
            }
        });

        {
            let mut lock = self.tracker.write().await;
            if let Some(data) = lock.get_component_data_mut(&tracker_component_id) {
                data.task_handle = Some(handle);
            } else {
                warn!(
                    component_id = %tracker_component_id,
                    "tracker entry vanished before task handle could be stored"
                );
            }
        }

        Ok(())
    }

    async fn on_workload_quiesce(&self, workload_id: &str) {
        let drains: Vec<(String, Drain)> = self
            .tracker
            .read()
            .await
            .workloads
            .get(workload_id)
            .into_iter()
            .flat_map(|workload| &workload.components)
            .map(|(component_id, data)| (component_id.clone(), data.drain.clone()))
            .collect();
        let limit = crate::timeouts::workload_drain();

        futures::future::join_all(
            drains
                .iter()
                .map(|(component_id, drain)| drain.run(component_id, limit)),
        )
        .await;
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let workload_cleanup = |_| async {};
        let component_cleanup = |component_data: ComponentData| async move {
            component_data.cancel_token.cancel();
            // Wakes a loop parked on a saturated gate with `Admitted::Closed`.
            // The token above covers the same case; this makes the closed
            // semaphore a real signal rather than a documented one that only
            // tests ever produce.
            component_data.admission.close();
            if let Some(handle) = component_data.task_handle {
                handle.abort();
            }
        };

        self.tracker
            .write()
            .await
            .remove_workload_with_cleanup(workload_id, workload_cleanup, component_cleanup)
            .await;

        Ok(())
    }
}

/// Resolves when the service's state changes, or never without a service.
async fn service_changed(service: &mut Option<watch::Receiver<ServiceMessaging>>) {
    match service {
        // An error means the workload is gone, which the caller's next look at
        // the state reports.
        Some(service) => drop(service.changed().await),
        None => std::future::pending().await,
    }
}

fn validate_consumer_group(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.is_empty(),
        "`{CONSUMER_GROUP_CONFIG}` cannot be empty; omit it for the default group or set it to `{BROADCAST_CONSUMER_GROUP}` for broadcast delivery"
    );
    anyhow::ensure!(
        !value
            .chars()
            .any(|c| c.is_whitespace() || c == '*' || c == '>'),
        "invalid `{CONSUMER_GROUP_CONFIG}` `{value}`: NATS consumer groups cannot contain whitespace, `*`, or `>`"
    );
    Ok(())
}

/// Return a stable, NATS-safe queue name for every replica of a logical
/// component. The readable prefix helps operators identify the consumer while
/// the FNV-1a suffix preserves distinctions lost through sanitization or
/// truncation without adding a hashing dependency to the runtime.
fn default_consumer_group(namespace: &str, workload: &str, component: &str) -> String {
    let identity = format!("{namespace}\0{workload}\0{component}");
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in identity.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }

    let readable = [namespace, workload, component]
        .into_iter()
        .map(|part| {
            part.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(".");
    let suffix = format!(".{hash:016x}");
    let max_readable_len = MAX_DEFAULT_CONSUMER_GROUP_LEN
        .saturating_sub(DEFAULT_CONSUMER_GROUP_PREFIX.len() + 1 + suffix.len());
    let readable = &readable[..readable.floor_char_boundary(max_readable_len)];
    format!("{DEFAULT_CONSUMER_GROUP_PREFIX}.{readable}{suffix}")
}

/// Server-side synchronization barrier for the NATS client.
///
/// `client.flush()` in `async_nats` only flushes the local TCP write buffer
/// — it does not wait for the server to acknowledge that prior SUBs have
/// been registered. After flush returns, NATS may not yet have processed
/// our subscriptions, so an immediate request on a subscribed subject can
/// race ahead and hit "no responders" (this is exactly the failure mode
/// of #5074 in environments where the data path is slow enough to widen
/// the race window — kubernetes with TLS).
///
/// To bound the race, this helper subscribes to a fresh inbox, publishes a
/// single byte to it, and awaits the round-tripped message. NATS processes
/// per-connection commands in order, so once we receive the sentinel back
/// every earlier SUB on this connection is guaranteed to be active.
async fn sync_with_server(client: &async_nats::Client) -> anyhow::Result<()> {
    use futures::stream::StreamExt;

    let inbox = client.new_inbox();
    let mut sentinel = client
        .subscribe(inbox.clone())
        .await
        .context("failed to subscribe to sync inbox")?;
    client
        .publish(inbox, bytes::Bytes::from_static(&[0]))
        .await
        .context("failed to publish sync message")?;
    // Tight bound — if NATS is genuinely unreachable we'll bail; otherwise
    // the round trip is sub-millisecond locally, low single-digit ms in
    // kubernetes.
    match tokio::time::timeout(std::time::Duration::from_secs(5), sentinel.next()).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => anyhow::bail!("sync inbox subscription closed before sentinel arrived"),
        Err(_) => anyhow::bail!("sync with NATS timed out after 5s"),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    //! Locks in the plugin's state-machine invariants without Docker or a NATS
    //! server: what a bind records in the tracker, and pure-data parsing.
    //! Anything that requires a real `ResolvedWorkload` is exercised by the
    //! integration suite instead.
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::engine::workload::{
        K8S_APP_NAME_ANNOTATION, WORKLOAD_DAEMONSET_ANNOTATION, WORKLOAD_DEPLOYMENT_ANNOTATION,
        WORKLOAD_REPLICASET_ANNOTATION, WORKLOAD_REPLICASET_LEGACY_ANNOTATION,
    };

    /// A plugin on a client that finished its handshake and needs no server
    /// after it: binding only records the group.
    async fn plugin() -> NatsMessaging {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_, client) = tokio::try_join!(
            crate::nats_credentials::tests::accept_connect(&listener),
            async {
                anyhow::Ok(async_nats::connect(format!("nats://{}", listener.local_addr()?)).await?)
            },
        )
        .unwrap();
        NatsMessaging::new(Arc::new(client))
    }

    /// Bind a handler component `worker` of the workload `name`, whose id is
    /// `id-{name}`, and return the component's id.
    async fn bind(
        plugin: &NatsMessaging,
        name: &str,
        annotations: &[(&str, &str)],
        consumer_group: Option<&str>,
    ) -> String {
        let engine = wasmtime::Engine::default();
        let wasm = wat::parse_str(
            r#"(component
                (instance $handler)
                (export "wasmcloud:messaging/handler@0.2.0" (instance $handler)))"#,
        )
        .unwrap();
        let mut component = crate::engine::workload::WorkloadComponent::new(
            format!("id-{name}"),
            name,
            "default",
            "worker",
            wasmtime::component::Component::new(&engine, &wasm).unwrap(),
            wasmtime::component::Linker::new(&engine),
            Vec::new(),
            crate::types::LocalResources {
                config: consumer_group
                    .map(|group| (CONSUMER_GROUP_CONFIG.to_string(), group.to_string()))
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            Arc::default(),
            crate::engine::instance_pool::InstancePolicy::Ephemeral,
        )
        .with_annotations(
            annotations
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect::<std::collections::HashMap<_, _>>(),
        );
        let id = component.id().to_string();
        let interfaces = HashSet::from([WitInterface::from("wasmcloud:messaging/handler@0.2.0")]);
        plugin
            .on_workload_item_bind(
                &mut WorkloadItem::Component(&mut component),
                WitInterfaces::new(&interfaces),
            )
            .await
            .unwrap();
        id
    }

    /// The group the plugin records when it [`bind`]s that component, or `None`
    /// for broadcast.
    async fn bound_group(
        plugin: &NatsMessaging,
        name: &str,
        annotations: &[(&str, &str)],
        consumer_group: Option<&str>,
    ) -> Option<String> {
        let id = bind(plugin, name, annotations, consumer_group).await;
        plugin
            .tracker
            .read()
            .await
            .get_component_data(&id)
            .unwrap()
            .consumer_group
            .name()
            .map(String::from)
    }

    /// Unbinding stops the subscriber loop, through the token it selects on and
    /// the gate it may be parked at, and forgets the component.
    #[tokio::test]
    async fn unbind_cancels_the_loop_and_releases_the_gate() {
        let plugin = plugin().await;
        let id = bind(&plugin, "orders", &[], None).await;
        let identity = super::super::AdmissionIdentity::new("default", "orders", "worker");
        let cancel_token = plugin
            .tracker
            .read()
            .await
            .get_component_data(&id)
            .unwrap()
            .cancel_token
            .clone();
        assert!(!cancel_token.is_cancelled());
        assert_eq!(plugin.limits.gates.bindings(&identity), 1);

        plugin
            .on_workload_unbind("id-orders", WitInterfaces::new(&HashSet::new()))
            .await
            .unwrap();

        assert!(cancel_token.is_cancelled(), "the loop was not cancelled");
        assert_eq!(
            plugin.limits.gates.bindings(&identity),
            0,
            "the admission gate was not released"
        );
        assert!(
            plugin
                .tracker
                .read()
                .await
                .get_component_data(&id)
                .is_none()
        );
    }

    /// Every replica the operator starts is a workload of its own name. They
    /// have to land in one group, or each of them handles every message.
    #[tokio::test]
    async fn replicas_of_one_controller_share_the_default_group() {
        let plugin = plugin().await;
        for annotation in [
            WORKLOAD_DEPLOYMENT_ANNOTATION,
            WORKLOAD_DAEMONSET_ANNOTATION,
            WORKLOAD_REPLICASET_ANNOTATION,
            WORKLOAD_REPLICASET_LEGACY_ANNOTATION,
        ] {
            let owner = [(annotation, "orders")];
            let first = bound_group(&plugin, "orders-7f9c-aaaaa", &owner, None).await;
            let second = bound_group(&plugin, "orders-7f9c-bbbbb", &owner, None).await;
            assert!(first.is_some(), "{annotation}: replicas must be grouped");
            assert_eq!(first, second, "{annotation}");
        }
    }

    /// Unrelated workloads in one group would each miss the messages the other
    /// is handed, so the default groups only what one controller owns.
    #[tokio::test]
    async fn unrelated_workloads_never_share_the_default_group() {
        let plugin = plugin().await;
        let app = [(K8S_APP_NAME_ANNOTATION, "shop")];
        let deployment = [(WORKLOAD_DEPLOYMENT_ANNOTATION, "orders")];
        let daemonset = [(WORKLOAD_DAEMONSET_ANNOTATION, "orders")];
        let replicaset = [(WORKLOAD_REPLICASET_ANNOTATION, "orders")];
        for (case, first, second) in [
            (
                "only the application name in common",
                ("orders", &app[..]),
                ("billing", &app[..]),
            ),
            (
                "a deployment and a daemonset of one name",
                ("orders-a", &deployment[..]),
                ("orders-b", &daemonset[..]),
            ),
            (
                "a deployment and a replicaset of one name",
                ("orders-a", &deployment[..]),
                ("orders-b", &replicaset[..]),
            ),
            (
                "a deployment and a standalone workload of one name",
                ("orders-a", &deployment[..]),
                ("orders", &[][..]),
            ),
        ] {
            assert_ne!(
                bound_group(&plugin, first.0, first.1, None).await,
                bound_group(&plugin, second.0, second.1, None).await,
                "{case}"
            );
        }
    }

    /// Hosts of different versions serve one workload during an upgrade and
    /// have to agree on its group, so the names are pinned: changing one splits
    /// the group, and each half handles every message.
    #[tokio::test]
    async fn default_group_names_are_pinned() {
        let plugin = plugin().await;
        for (annotations, expected) in [
            (&[][..], "wasmcloud.default.orders.worker.98ae1b4b02cb5f93"),
            (
                &[(WORKLOAD_DEPLOYMENT_ANNOTATION, "orders")][..],
                "wasmcloud.default.deployment-orders.worker.2366c527e374f543",
            ),
            (
                &[(WORKLOAD_DAEMONSET_ANNOTATION, "orders")][..],
                "wasmcloud.default.daemonset-orders.worker.4d0023cd22bd1220",
            ),
            (
                &[(WORKLOAD_REPLICASET_ANNOTATION, "orders")][..],
                "wasmcloud.default.replicaset-orders.worker.fabccb00ea46636c",
            ),
        ] {
            assert_eq!(
                bound_group(&plugin, "orders", annotations, None)
                    .await
                    .as_deref(),
                Some(expected),
                "{annotations:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_configured_group_wins_over_the_controller() {
        let plugin = plugin().await;
        let owner = [(WORKLOAD_DEPLOYMENT_ANNOTATION, "orders")];
        for (configured, expected) in [
            ("shared-workers", Some("shared-workers")),
            (BROADCAST_CONSUMER_GROUP, None),
        ] {
            assert_eq!(
                bound_group(&plugin, "orders-7f9c-aaaaa", &owner, Some(configured))
                    .await
                    .as_deref(),
                expected,
                "{configured}"
            );
        }
    }

    #[test]
    fn default_group_is_isolated_by_logical_component_identity() {
        let base = default_consumer_group("orders", "processor", "worker");

        assert_ne!(base, default_consumer_group("other", "processor", "worker"));
        assert_ne!(base, default_consumer_group("orders", "other", "worker"));
        assert_ne!(base, default_consumer_group("orders", "processor", "other"));
    }

    #[test]
    fn default_group_is_nats_safe_and_bounded() {
        let group = default_consumer_group(
            "namespace with spaces.*",
            &"workload".repeat(40),
            "handler.>",
        );

        assert!(group.len() <= MAX_DEFAULT_CONSUMER_GROUP_LEN);
        assert!(
            !group
                .chars()
                .any(|c| c.is_whitespace() || c == '*' || c == '>')
        );
        assert_eq!(
            group,
            "wasmcloud.namespace-with-spaces--.workloadworkloadworkloadworkloadworkload\
             workloadworkloadworkloadworkloadworkl.50d99fb076960a55"
        );
    }

    #[test]
    fn secret_admission_groups_never_become_telemetry_identities() {
        let secret = ConfigValue::from(crate::plugin::SecretValue::new("private-group"));
        let plain = ConfigValue::from("public-group");
        assert_eq!(
            admission_workload_name(None, Some(&secret), "workload"),
            "workload"
        );
        assert_eq!(
            admission_workload_name(None, Some(&plain), "workload"),
            "public-group"
        );
        assert_eq!(
            admission_workload_name(Some("local"), Some(&secret), "workload"),
            "local"
        );
    }

    #[test]
    fn consumer_group_configuration_selects_default_explicit_or_broadcast() {
        let default = ConsumerGroup::resolve(None, "ns", "workload", "component").unwrap();
        assert_eq!(
            default,
            ConsumerGroup::Grouped(default_consumer_group("ns", "workload", "component"))
        );
        assert_eq!(
            ConsumerGroup::resolve(Some("shared-workers"), "ns", "workload", "component").unwrap(),
            ConsumerGroup::Grouped("shared-workers".to_string())
        );
        assert_eq!(
            ConsumerGroup::resolve(
                Some(BROADCAST_CONSUMER_GROUP),
                "ns",
                "workload",
                "component"
            )
            .unwrap(),
            ConsumerGroup::Broadcast
        );
    }

    #[test]
    fn consumer_group_configuration_rejects_invalid_values() {
        for value in ["", "two groups", "workers.*", "workers.>"] {
            assert!(
                ConsumerGroup::resolve(Some(value), "ns", "workload", "component").is_err(),
                "expected `{value}` to be rejected"
            );
        }
    }
}
