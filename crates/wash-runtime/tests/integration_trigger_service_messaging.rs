//! Spike: the TriggerService co-drives the async `wasmcloud:messaging/handler`
//! alongside a p3 `wasi:cli/run` on one long-lived instance.
//!
//! The `msg-counter` fixture exports BOTH `wasi:cli/run@0.3` and the async
//! `wasmcloud:messaging/handler@0.3.0`. Its `handle-message` increments a
//! process-global counter and echoes `"{count}:{subject}"` through
//! `error::other`, which the host renders as `other: {count}:{subject}`.
//! Delivering two messages and observing the count climb (1, then 2) proves the
//! handler runs on the SAME long-lived instance the trigger service co-drives —
//! invoked through its typed `@0.3.0` bindings under `run_concurrent` — rather
//! than a fresh instance per message.
//!
//! Trigger services are p3-only, so `@0.3.0` is the only handler revision this
//! path resolves; a sync `@0.2.0` handler runs as a per-message component and is
//! covered by `integration_nats_messaging`.
//!
//! The end-to-end tests at the bottom drive the same path through a real
//! messaging backend rather than the host-side delivery API, once against the
//! in-memory backend and once against a NATS server in a container.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use testcontainers::{
    GenericImage,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::time::timeout;

use wash_runtime::engine::Engine;
use wash_runtime::engine::workload::{ResolvedWorkload, WorkloadItem};
use wash_runtime::host::http::{DevRouter, HostHandler, Ingress};
use wash_runtime::host::trigger_service::BrokerMessage;
use wash_runtime::host::{HostApi, HostBuilder};
use wash_runtime::plugin::wasmcloud_messaging::{InMemoryMessaging, NatsMessaging};
use wash_runtime::plugin::{
    HostPlugin, WitInterfaces, wasi_blobstore::InMemoryBlobstore, wasi_config::DynamicConfig,
    wasi_keyvalue::InMemoryKeyValue, wasi_logging::TracingLogger,
};
use wash_runtime::types::{
    LocalResources, Service, Workload, WorkloadStartRequest, WorkloadStopRequest,
};
use wash_runtime::wit::{WitInterface, WitWorld};

use crate::common;
use common::{
    guests::messaging_dual_handler, http_only_host_interfaces, start_host_with_p3_handler,
};

const MSG_COUNTER_WASM: &[u8] = include_bytes!("wasm/msg_counter.wasm");

fn msg_counter_request(workload_id: &str, max_restarts: u64) -> WorkloadStartRequest {
    service_request(workload_id, "msg-counter", MSG_COUNTER_WASM, max_restarts)
}

fn service_request(
    workload_id: &str,
    name: &str,
    wasm: &'static [u8],
    max_restarts: u64,
) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: name.to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(wasm),
                local_resources: LocalResources::default(),
                max_restarts,
                ports: Vec::new(),
            }),
            components: vec![],
            host_interfaces: vec![],
            volumes: vec![],
        },
    }
}

async fn deliver(
    ingress: &Arc<Ingress<DevRouter>>,
    workload_id: &str,
    subject: &str,
) -> Result<Result<(), String>> {
    let msg = BrokerMessage {
        subject: subject.to_string(),
        body: b"hi".to_vec(),
        reply_to: None,
    };
    timeout(
        Duration::from_secs(10),
        ingress.deliver_trigger_service_message(workload_id, msg, std::sync::Arc::from([])),
    )
    .await
    .context("deliver_trigger_service_message timed out")?
}

#[tokio::test]
async fn test_trigger_service_co_drives_messaging_handler() -> Result<()> {
    let workload_id = uuid::Uuid::new_v4().to_string();
    let (addr, host, ingress) = start_host_with_p3_handler("127.0.0.1:0").await?;

    host.workload_start(msg_counter_request(&workload_id, 0))
        .await
        .context("failed to start msg-counter trigger service workload")?;

    // Two messages land on the SAME long-lived instance, so the handler's
    // process-global count climbs 1 -> 2 (a fresh instance per message would
    // return 1 both times).
    //
    // The `other: ` prefix is the host rendering `@0.3.0`'s `error` variant:
    // the fixture echoes through `error::other`, the one case with a payload.
    let r1 = deliver(&ingress, &workload_id, "first").await?;
    assert_eq!(
        r1,
        Err("other: 1:first".to_string()),
        "first message handled on the co-driven instance"
    );

    let r2 = deliver(&ingress, &workload_id, "second").await?;
    assert_eq!(
        r2,
        Err("other: 2:second".to_string()),
        "second message hits the same long-lived instance (count persists)"
    );

    // Multi-ingress: the same instance also serves HTTP (`wasi:http/handler`
    // is a second co-driven ingress), and its response reads the SAME
    // process-global count the messaging handler advanced — proving both
    // ingresses share one live instance.
    let client = reqwest::Client::new();
    let resp = timeout(
        Duration::from_secs(10),
        client.get(format!("http://{addr}/")).send(),
    )
    .await
    .context("HTTP request to the co-driven instance timed out")??;
    anyhow::ensure!(
        resp.status().is_success(),
        "the co-driven instance should serve HTTP, got {}",
        resp.status()
    );
    let body = resp.text().await?;
    assert_eq!(
        common::json_u64_field(&body, "count"),
        2,
        "the HTTP ingress must observe the messaging ingress's state (one shared \
         instance), got {body}"
    );

    Ok(())
}

/// A component may legally export BOTH `wasmcloud:messaging/handler` revisions
/// at once — the versioned interface names are distinct exports. The trigger
/// service is p3-only, so the `@0.3.0` handler must be the one invoked and the
/// `@0.2.0` export must stay dead (the host warns that it is ignored). The
/// guest's two handlers fail with distinguishable markers, so the delivery
/// outcome itself proves which revision ran: `other: v3` is the `@0.3.0`
/// disposition; a bare `v2` would mean the sync export was chosen and this
/// selection regressed.
#[tokio::test]
async fn test_trigger_service_serves_only_v03_when_both_handlers_exported() -> Result<()> {
    let workload_id = uuid::Uuid::new_v4().to_string();
    let (_addr, host, ingress) = start_host_with_p3_handler("127.0.0.1:0").await?;

    host.workload_start(service_request(
        &workload_id,
        "dual-handler",
        messaging_dual_handler(),
        0,
    ))
    .await
    .context("failed to start the dual-handler trigger service workload")?;

    let outcome = deliver(&ingress, &workload_id, "which").await?;
    assert_eq!(
        outcome,
        Err("other: v3".to_string()),
        "the @0.3.0 handler must be the one invoked on a dual-export service; \
         `v2` here means the sync @0.2.0 export was chosen"
    );

    Ok(())
}

/// Teardown: a stopped trigger service drops its messaging subscription, so a
/// message published afterward is not delivered. Guards the unbind wiring — a
/// stopped service must deregister its handler, not keep receiving deliveries on
/// a torn-down instance.
#[tokio::test]
async fn test_trigger_service_stop_drops_messaging_subscription() -> Result<()> {
    let workload_id = uuid::Uuid::new_v4().to_string();
    let (_addr, host, ingress) = start_host_with_p3_handler("127.0.0.1:0").await?;

    host.workload_start(msg_counter_request(&workload_id, 0))
        .await
        .context("failed to start msg-counter trigger service workload")?;

    // Delivery works while running.
    let live = deliver(&ingress, &workload_id, "live").await?;
    assert_eq!(
        live,
        Err("other: 1:live".to_string()),
        "message handled while running"
    );

    host.workload_stop(WorkloadStopRequest {
        workload_id: workload_id.clone(),
    })
    .await
    .context("failed to stop trigger service workload")?;

    // Stop must DEREGISTER the handler, not merely tear down the instance: the
    // registration is gone, so delivery fails at lookup rather than reaching a
    // torn-down channel.
    assert!(
        !ingress.has_trigger_service_messaging(&workload_id).await,
        "stop must drop the messaging subscription"
    );
    let after = deliver(&ingress, &workload_id, "after").await;
    assert!(
        after.is_err(),
        "a message published after stop must not be delivered, got {after:?}"
    );

    Ok(())
}

/// Restart: a handler trap faults the co-driven instance; the supervisor restarts
/// it within `max_restarts` and re-registers the messaging handler, so delivery
/// resumes on a FRESH instance (its per-instance count reset to 1, not 2).
///
/// A trap leaves the shared instance unenterable for every later message. It
/// faults the driver out of `run_concurrent`, and the driver answers the
/// delivery in flight with the fault through its lent reply, since
/// [`MessagingTask`] never runs again. The workload supervisor then
/// re-instantiates and re-registers. An ordinary handler `Err(string)` outcome does NOT fault the
/// driver — the co-drive test above proves consecutive deliveries keep the
/// instance.
///
/// [`MessagingTask`]: wash_runtime::host::trigger_service
#[tokio::test]
async fn test_trigger_service_restarts_and_resubscribes_on_fault() -> Result<()> {
    let workload_id = uuid::Uuid::new_v4().to_string();
    let (_addr, host, ingress) = start_host_with_p3_handler("127.0.0.1:0").await?;
    host.workload_start(msg_counter_request(&workload_id, 3))
        .await
        .context("failed to start msg-counter trigger service workload")?;

    // Prime the count on the initial instance.
    let r1 = deliver(&ingress, &workload_id, "first").await?;
    assert_eq!(
        r1,
        Err("other: 1:first".to_string()),
        "handled on the initial instance"
    );

    // `boom` traps the handler, faulting the instance; the supervisor restarts it.
    let _ = deliver(&ingress, &workload_id, "boom").await;

    // After the restart, delivery resumes (re-subscribed) on a fresh instance
    // whose per-instance count starts over at 1. The restart is async, so poll
    // until a delivery is HANDLED again — a `{count}:{subject}` echo. A delivery
    // that races the teardown of the poisoned incarnation surfaces a trap error
    // string instead ("cannot enter component instance"); keep polling through
    // those rather than mistaking them for a handled message.
    let mut got = None;
    for _ in 0..100 {
        if let Ok(Err(s)) = deliver(&ingress, &workload_id, "after").await
            && s.ends_with(":after")
        {
            got = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        got,
        Some("other: 1:after".to_string()),
        "after a fault the supervisor re-subscribes on a fresh instance (count reset)"
    );

    Ok(())
}

/// The `wasmcloud:messaging/handler` host interface, so the messaging plugin
/// binds to the service. `subscriptions` names the subjects the service
/// receives on; the in-memory backend also accepts none, which subscribes it to
/// everything.
fn messaging_handler_interface(subscriptions: Option<&str>) -> WitInterface {
    let mut config = wash_runtime::wit::Config::new();
    if let Some(subscriptions) = subscriptions {
        config.insert("subscriptions", subscriptions);
    }
    WitInterface {
        namespace: "wasmcloud".to_string(),
        package: "messaging".to_string(),
        interfaces: ["handler".to_string()].into_iter().collect(),
        version: Some(semver::Version::new(0, 3, 0)),
        config,
        ..Default::default()
    }
}

fn msg_counter_e2e_request(
    workload_id: &str,
    host: &str,
    subscriptions: Option<&str>,
) -> WorkloadStartRequest {
    let mut host_interfaces = http_only_host_interfaces(host);
    host_interfaces.push(messaging_handler_interface(subscriptions));
    WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: host.to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(MSG_COUNTER_WASM),
                local_resources: LocalResources::default(),
                max_restarts: 0,
                ports: Vec::new(),
            }),
            components: vec![],
            host_interfaces,
            volumes: vec![],
        },
    }
}

/// Read the trigger service's `{"count":N}` over HTTP.
async fn get_count(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    host: &str,
) -> Result<u64> {
    let resp = timeout(
        Duration::from_secs(10),
        client
            .get(format!("http://{addr}/count"))
            .header("HOST", host)
            .send(),
    )
    .await
    .context("GET /count timed out")??;
    anyhow::ensure!(resp.status().is_success(), "GET /count: {}", resp.status());
    let body = resp.text().await?;
    Ok(common::json_u64_field(&body, "count"))
}

/// Poll [`get_count`] until it reaches `want`, giving up after ~5s. Returns the
/// last value observed, so a failed expectation reports what the service
/// actually handled rather than a bare timeout.
async fn await_count(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    host: &str,
    want: u64,
) -> Result<u64> {
    let mut observed = 0;
    for _ in 0..100 {
        observed = get_count(client, addr, host).await?;
        if observed >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(observed)
}

/// End-to-end: a message published through the in-memory messaging backend is
/// delivered to the long-lived trigger service (not a fresh per-message
/// instance), so the count observed over the service's HTTP handler advances.
#[tokio::test]
async fn test_trigger_service_messaging_via_in_memory_backend() -> Result<()> {
    let engine = Engine::builder().build()?;
    let ingress = Arc::new(Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?);
    let addr = ingress.addr();
    let messaging = Arc::new(InMemoryMessaging::new());
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(ingress.clone())
        .with_plugin(Arc::new(InMemoryBlobstore::new(None)))?
        .with_plugin(Arc::new(InMemoryKeyValue::new()))?
        .with_plugin(Arc::new(TracingLogger::default()))?
        .with_plugin(Arc::new(DynamicConfig::default()))?
        .with_plugin(messaging.clone())?
        .build()?;
    let host = host.start().await.context("failed to start host")?;

    let workload_id = uuid::Uuid::new_v4().to_string();
    let host_header = "msg-e2e";
    host.workload_start(msg_counter_e2e_request(&workload_id, host_header, None))
        .await
        .context("failed to start msg-counter trigger service workload")?;

    let client = reqwest::Client::new();
    assert_eq!(
        get_count(&client, addr, host_header).await?,
        0,
        "no messages handled yet"
    );

    // Publish through the in-memory backend; it routes to the subscribed trigger
    // service, whose receive loop delivers to the co-driven instance.
    messaging
        .publish(&workload_id, "test.subject", b"hello".to_vec())
        .await
        .map_err(|e| anyhow::anyhow!("publish failed: {e}"))?;

    // Delivery + handling is async; poll until the count reflects it.
    assert_eq!(
        await_count(&client, addr, host_header, 1).await?,
        1,
        "the published message was handled on the co-driven trigger service instance"
    );

    Ok(())
}

/// The same end-to-end path as [`test_trigger_service_messaging_via_in_memory_backend`],
/// but over a real NATS server: the in-memory backend delivers in-process, so it
/// cannot catch a break in `NatsMessaging`'s own subscribe/receive loop —
/// notably that a *service* workload has no per-message instance to
/// pre-instantiate and must instead be recognized as a registered trigger
/// service and delivered to its live instance.
///
/// Two messages are published: the count climbing 1 → 2 proves both landed on
/// the SAME long-lived instance the trigger service co-drives.
///
/// Requires Docker (NATS); marked `#[ignore]`, run with `cargo test --include-ignored`.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn test_trigger_service_messaging_via_nats_backend() -> Result<()> {
    // NATS needs an explicit subject to subscribe to, unlike the in-memory
    // backend, where an empty config subscribes the service to everything.
    const SUBJECT: &str = "trigger.service.e2e";

    let container = GenericImage::new("nats", "2.12.15-alpine")
        .with_exposed_port(4222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("failed to start NATS container: {e}"))?;
    let port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get NATS host port: {e}"))?;
    let nats_url = format!("nats://127.0.0.1:{port}");

    // The plugin holds its own client, matching how `wash host` wires it up.
    let plugin_client = Arc::new(
        async_nats::connect(&nats_url)
            .await
            .context("failed to connect the plugin's NATS client")?,
    );
    let publisher = async_nats::connect(&nats_url)
        .await
        .context("failed to connect the test's NATS client")?;

    let engine = Engine::builder().build()?;
    let ingress = Arc::new(Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?);
    let addr = ingress.addr();
    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(ingress.clone())
        .with_plugin(Arc::new(InMemoryBlobstore::new(None)))?
        .with_plugin(Arc::new(InMemoryKeyValue::new()))?
        .with_plugin(Arc::new(TracingLogger::default()))?
        .with_plugin(Arc::new(DynamicConfig::default()))?
        .with_plugin(Arc::new(NatsMessaging::new(plugin_client)))?
        .build()?;
    let host = host.start().await.context("failed to start host")?;

    let workload_id = uuid::Uuid::new_v4().to_string();
    let host_header = "msg-nats-e2e";
    host.workload_start(msg_counter_e2e_request(
        &workload_id,
        host_header,
        Some(SUBJECT),
    ))
    .await
    .context("failed to start msg-counter trigger service workload")?;

    let client = reqwest::Client::new();
    assert_eq!(
        get_count(&client, addr, host_header).await?,
        0,
        "no messages handled yet"
    );

    publisher
        .publish(SUBJECT, bytes::Bytes::from_static(b"first"))
        .await
        .context("failed to publish the first message")?;
    assert_eq!(
        await_count(&client, addr, host_header, 1).await?,
        1,
        "the message published to NATS reached the co-driven trigger service instance"
    );

    publisher
        .publish(SUBJECT, bytes::Bytes::from_static(b"second"))
        .await
        .context("failed to publish the second message")?;
    assert_eq!(
        await_count(&client, addr, host_header, 2).await?,
        2,
        "the second message hit the same long-lived instance (count persists)"
    );

    Ok(())
}

/// A NATS server, a host whose messaging plugin uses it, and a client for the
/// test to publish on.
struct NatsHost {
    _container: testcontainers::ContainerAsync<GenericImage>,
    host: Arc<wash_runtime::host::Host>,
    addr: std::net::SocketAddr,
    publisher: async_nats::Client,
}

async fn start_nats_host<P: HostPlugin>(
    messaging: impl FnOnce(async_nats::Client) -> P,
) -> Result<NatsHost> {
    let container = GenericImage::new("nats", "2.12.15-alpine")
        .with_exposed_port(4222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("failed to start NATS container: {e}"))?;
    let port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("failed to get NATS host port: {e}"))?;
    let nats_url = format!("nats://127.0.0.1:{port}");
    let messaging = messaging(async_nats::connect(&nats_url).await?);
    let publisher = async_nats::connect(&nats_url).await?;

    let ingress = Arc::new(Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?);
    let addr = ingress.addr();
    let host = HostBuilder::new()
        .with_engine(Engine::builder().build()?)
        .with_http_handler(ingress)
        .with_plugin(Arc::new(InMemoryBlobstore::new(None)))?
        .with_plugin(Arc::new(InMemoryKeyValue::new()))?
        .with_plugin(Arc::new(TracingLogger::default()))?
        .with_plugin(Arc::new(DynamicConfig::default()))?
        .with_plugin(Arc::new(messaging))?
        .build()?;
    let host = host.start().await.context("failed to start host")?;
    Ok(NatsHost {
        _container: container,
        host,
        addr,
        publisher,
    })
}

/// [`NatsMessaging`], except that messages arrive on `subject` once it has
/// subscribed, well before the start goes on to run the service.
struct EarlyMessages {
    inner: NatsMessaging,
    client: async_nats::Client,
    subject: &'static str,
    count: u64,
}

#[async_trait::async_trait]
impl HostPlugin for EarlyMessages {
    fn id(&self) -> &'static str {
        self.inner.id()
    }

    fn world(&self) -> WitWorld {
        self.inner.world()
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> Result<()> {
        self.inner.on_workload_item_bind(item, interfaces).await
    }

    async fn on_workload_resolved(
        &self,
        workload: &ResolvedWorkload,
        component_id: &str,
    ) -> Result<()> {
        self.inner
            .on_workload_resolved(workload, component_id)
            .await?;
        for _ in 0..self.count {
            self.client.publish(self.subject, "early".into()).await?;
        }
        self.client.flush().await?;
        // Long enough for the messages to reach the subscription.
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(())
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        interfaces: WitInterfaces<'_>,
    ) -> Result<()> {
        self.inner.on_workload_unbind(workload_id, interfaces).await
    }
}

/// A service that has died for good gives up its subscriptions. Left in the
/// queue group, it would go on winning its share of the messages and dropping
/// them, while healthy replicas never saw them.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_dead_service_leaves_the_queue_group() -> Result<()> {
    let nats = start_nats_host(|client| NatsMessaging::new(Arc::new(client))).await?;
    let workload_id = uuid::Uuid::new_v4().to_string();
    nats.host
        .workload_start(msg_counter_e2e_request(
            &workload_id,
            "dead-service",
            Some("dead.subject,boom"),
        ))
        .await?;

    // `boom` traps the service, which has no restarts to spend.
    nats.publisher.publish("boom", "".into()).await?;

    timeout(Duration::from_secs(10), async {
        loop {
            let request = async_nats::Request::new()
                .payload("hi".into())
                .timeout(Some(Duration::from_millis(200)));
            if let Err(e) = nats.publisher.send_request("dead.subject", request).await
                && e.kind() == async_nats::RequestErrorKind::NoResponders
            {
                break;
            }
        }
    })
    .await
    .context("the dead service still holds its NATS subscription")
}

/// Messages that arrive after a starting service subscribes, and before its
/// handler is registered, wait for it.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_starting_service_keeps_the_messages_it_is_handed() -> Result<()> {
    const HOST: &str = "starting-service";
    const SUBJECT: &str = "starting.subject";
    const EARLY: u64 = 20;
    let nats = start_nats_host(|client| EarlyMessages {
        inner: NatsMessaging::new(Arc::new(client.clone())),
        client,
        subject: SUBJECT,
        count: EARLY,
    })
    .await?;

    let workload_id = uuid::Uuid::new_v4().to_string();
    nats.host
        .workload_start(msg_counter_e2e_request(&workload_id, HOST, Some(SUBJECT)))
        .await?;

    let client = reqwest::Client::new();
    assert_eq!(
        await_count(&client, nats.addr, HOST, EARLY).await?,
        EARLY,
        "messages handed to the service while it started were lost"
    );
    Ok(())
}

/// A service that restarts keeps its subscription, and messages that arrive
/// meanwhile wait for the new instance.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_restarting_service_keeps_the_messages_it_is_handed() -> Result<()> {
    const HOST: &str = "restarting-service";
    let nats = start_nats_host(|client| NatsMessaging::new(Arc::new(client))).await?;
    let workload_id = uuid::Uuid::new_v4().to_string();
    let mut request = msg_counter_e2e_request(&workload_id, HOST, Some("restarting.subject,boom"));
    request
        .workload
        .service
        .as_mut()
        .context("the request has a service")?
        .max_restarts = 1;
    nats.host.workload_start(request).await?;

    // The trap ends the first instance, so the count starts again from zero
    // and covers only what came after it.
    nats.publisher.publish("boom", "".into()).await?;
    for _ in 0..50 {
        nats.publisher
            .publish("restarting.subject", "hi".into())
            .await?;
    }
    nats.publisher.flush().await?;

    let client = reqwest::Client::new();
    let mut count = 0;
    for _ in 0..100 {
        // HTTP is refused while the service is down.
        count = get_count(&client, nats.addr, HOST).await.unwrap_or(0);
        if count >= 50 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(count, 50, "messages were lost while the service restarted");
    Ok(())
}
