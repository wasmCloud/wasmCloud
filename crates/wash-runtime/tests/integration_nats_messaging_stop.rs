//! What happens to the messages a NATS subscriber holds when it is stopped.
//!
//! The server hands each message to one member of a queue group and never
//! offers it to another, so a replica that stops has to handle what it was
//! handed. The guest answers a message only once the test answers the request
//! it makes to [`GATE`], which lets a test hold one message in the handler and
//! the rest behind it.
//!
//! Requires Docker (NATS); marked `#[ignore]`, run with `cargo test --include-ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::StreamExt as _;
use testcontainers::{
    ContainerAsync, GenericImage,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::time::timeout;

use wash_runtime::engine::Engine;
use wash_runtime::engine::workload::{ResolvedWorkload, WorkloadItem};
use wash_runtime::host::http::{DevRouter, Ingress};
use wash_runtime::host::{Host, HostApi, HostBuilder};
use wash_runtime::plugin::wasmcloud_messaging::NatsMessaging;
use wash_runtime::plugin::{HostPlugin, WitInterfaces};
use wash_runtime::types::{
    Component, LocalResources, Service, Workload, WorkloadStartRequest, WorkloadState,
    WorkloadStopRequest,
};
use wash_runtime::wit::{WitInterface, WitWorld};

mod common;
use common::guests::messaging_gate;

const SUBJECT: &str = "stop.work";
/// Where the guest sends the request that holds its handler.
const GATE: &str = "gate";
const MESSAGES: usize = 5;
const WORKLOAD_ID: &str = "stopping";

/// The default of `WASH_WORKLOAD_DRAIN_TIMEOUT_SECS`.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Long enough for what was just sent to arrive.
const SETTLE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug)]
enum Handler {
    /// A new instance for each message, one at a time.
    Component,
    /// One long-lived instance.
    Service,
}

fn request(handler: Handler) -> WorkloadStartRequest {
    let bytes = bytes::Bytes::from_static(messaging_gate());
    let mut workload = Workload {
        owner: None,
        plugin_secrets: Vec::new(),
        namespace: "test".to_string(),
        name: "stopping".to_string(),
        annotations: Default::default(),
        service: None,
        components: vec![],
        host_interfaces: vec![WitInterface {
            version: Some(semver::Version::new(0, 3, 0)),
            config: wash_runtime::wit::Config::from_iter([
                ("subscriptions".to_string(), SUBJECT.to_string()),
                ("max_in_flight".to_string(), "1".to_string()),
            ]),
            ..WitInterface::from("wasmcloud:messaging/handler,consumer")
        }],
        volumes: vec![],
    };
    match handler {
        Handler::Component => workload.components.push(Component {
            name: "gate".to_string(),
            bytes,
            ..Default::default()
        }),
        Handler::Service => {
            workload.service = Some(Service {
                digest: None,
                bytes,
                local_resources: LocalResources::default(),
                max_restarts: 0,
                ports: Vec::new(),
            })
        }
    }
    WorkloadStartRequest {
        workload_id: WORKLOAD_ID.to_string(),
        workload,
    }
}

async fn stop_workload(host: &Host) -> Result<()> {
    host.workload_stop(WorkloadStopRequest {
        workload_id: WORKLOAD_ID.to_string(),
    })
    .await?;
    Ok(())
}

struct NatsHost {
    _container: ContainerAsync<GenericImage>,
    host: Arc<Host>,
    client: async_nats::Client,
    gate: async_nats::Subscriber,
}

impl NatsHost {
    async fn start<P: HostPlugin>(messaging: impl FnOnce(async_nats::Client) -> P) -> Result<Self> {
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

        let client = async_nats::connect(&nats_url).await?;
        let gate = client.subscribe(GATE).await?;
        client.flush().await?;

        let ingress = Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?;
        let host = HostBuilder::new()
            .with_engine(Engine::builder().build()?)
            .with_http_handler(Arc::new(ingress))
            .with_plugin(Arc::new(messaging(async_nats::connect(&nats_url).await?)))?
            .build()?
            .start()
            .await?;
        Ok(Self {
            _container: container,
            host,
            client,
            gate,
        })
    }

    /// A host running `handler` with [`MESSAGES`] messages, the first of them
    /// in the handler. Returns the request that holds it there.
    async fn holding_messages(handler: Handler) -> Result<(Self, async_nats::Message)> {
        let mut nats = Self::start(|client| NatsMessaging::new(Arc::new(client))).await?;
        let started = nats.host.workload_start(request(handler)).await?;
        anyhow::ensure!(
            started.workload_status.workload_state == WorkloadState::Running,
            "{}",
            started.workload_status.message
        );

        for message in 0..MESSAGES {
            nats.client
                .publish(SUBJECT, message.to_string().into())
                .await?;
        }
        nats.client.flush().await?;
        let first = nats.next_handled().await?;
        tokio::time::sleep(SETTLE).await;
        Ok((nats, first))
    }

    /// The request a handler makes for the next message.
    async fn next_handled(&mut self) -> Result<async_nats::Message> {
        timeout(DRAIN_TIMEOUT, self.gate.next())
            .await
            .context("no handler took the next message")?
            .context("the gate subscription ended")
    }

    /// Let the handler holding `request` finish.
    async fn finish(&self, request: async_nats::Message) -> Result<()> {
        let reply = request.reply.context("the guest waits for an answer")?;
        self.client.publish(reply, "".into()).await?;
        Ok(())
    }

    /// Finish `first` and every message behind it, checking none is missing.
    async fn finish_all(&mut self, first: async_nats::Message) -> Result<()> {
        let mut handled = vec![String::from_utf8(first.payload.to_vec())?];
        self.finish(first).await?;
        while handled.len() < MESSAGES {
            let next = self
                .next_handled()
                .await
                .with_context(|| format!("only {handled:?} of {MESSAGES} messages were handled"))?;
            handled.push(String::from_utf8(next.payload.to_vec())?);
            self.finish(next).await?;
        }
        let sent: Vec<String> = (0..MESSAGES).map(|message| message.to_string()).collect();
        assert_eq!(handled, sent);
        Ok(())
    }

    /// Check that the server has nobody left to hand a message to.
    async fn assert_unsubscribed(&self) {
        let error = self
            .client
            .request(SUBJECT, "late".into())
            .await
            .expect_err("the stopping workload still takes messages");
        assert_eq!(
            error.kind(),
            async_nats::RequestErrorKind::NoResponders,
            "{error}"
        );
    }
}

/// A stopping workload leaves the queue group at once, then handles every
/// message it had already been handed.
async fn stop_handles_held_messages(handler: Handler) -> Result<()> {
    let (mut nats, first) = NatsHost::holding_messages(handler).await?;

    let host = Arc::clone(&nats.host);
    let stop = tokio::spawn(async move { stop_workload(&host).await });
    tokio::time::sleep(SETTLE).await;
    nats.assert_unsubscribed().await;
    assert!(!stop.is_finished(), "the stop left its messages behind");

    nats.finish_all(first).await?;
    timeout(DRAIN_TIMEOUT, stop)
        .await
        .context("the stop did not end with its last message")??
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn stopping_a_component_handles_the_messages_it_holds() -> Result<()> {
    stop_handles_held_messages(Handler::Component).await
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn stopping_a_service_handles_the_messages_it_holds() -> Result<()> {
    stop_handles_held_messages(Handler::Service).await
}

/// A host that shuts down does not stop its workloads one by one, but their
/// messages are as lost if it drops them.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn stopping_the_host_handles_the_messages_it_holds() -> Result<()> {
    for handler in [Handler::Component, Handler::Service] {
        let (mut nats, first) = NatsHost::holding_messages(handler).await?;

        let stop = tokio::spawn(Arc::clone(&nats.host).stop());
        tokio::time::sleep(SETTLE).await;
        nats.assert_unsubscribed().await;

        nats.finish_all(first)
            .await
            .with_context(|| format!("{handler:?}"))?;
        timeout(DRAIN_TIMEOUT, stop)
            .await
            .context("the host did not stop")???;
    }
    Ok(())
}

/// A stop whose caller goes away mid-drain is finished by the host, and the
/// messages it was waiting for are still handled.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_cancelled_stop_still_handles_the_messages_it_holds() -> Result<()> {
    let (mut nats, first) = NatsHost::holding_messages(Handler::Service).await?;

    timeout(SETTLE, stop_workload(&nats.host))
        .await
        .expect_err("the stop did not wait for its messages");

    nats.finish_all(first).await?;
    timeout(DRAIN_TIMEOUT, async {
        while nats.host.heartbeat().await?.workload_count > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the cancelled stop was never finished")?
}

/// Collects what is logged on this thread.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(line)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    fn assert_contains(&self, expected: &str) {
        let logs = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains(expected), "no `{expected}` in:\n{logs}");
    }
}

/// A handler that does not finish holds a stop up to the drain timeout and no
/// longer, and the messages given up on are counted.
async fn stop_gives_up_at_the_deadline(handler: Handler) -> Result<Logs> {
    let (logs, _guard) = Logs::capture();
    let (nats, _first) = NatsHost::holding_messages(handler).await?;

    let started = Instant::now();
    stop_workload(&nats.host).await?;
    let took = started.elapsed();

    assert!(took >= DRAIN_TIMEOUT, "gave up after only {took:?}");
    assert!(
        took < DRAIN_TIMEOUT + Duration::from_secs(2),
        "the stop took {took:?}"
    );
    Ok(logs)
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_component_that_does_not_finish_is_stopped_at_the_deadline() -> Result<()> {
    let logs = stop_gives_up_at_the_deadline(Handler::Component).await?;
    logs.assert_contains("running=1");
    logs.assert_contains(&format!("dropped={}", MESSAGES - 1));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_service_that_does_not_finish_is_stopped_at_the_deadline() -> Result<()> {
    let logs = stop_gives_up_at_the_deadline(Handler::Service).await?;
    // The one in the handler ends with the service.
    logs.assert_contains(&format!("dropped={MESSAGES}"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_workload_without_messages_stops_at_once() -> Result<()> {
    let nats = NatsHost::start(|client| NatsMessaging::new(Arc::new(client))).await?;
    for handler in [Handler::Component, Handler::Service] {
        nats.host.workload_start(request(handler)).await?;
        let started = Instant::now();
        stop_workload(&nats.host).await?;
        let took = started.elapsed();
        assert!(took < Duration::from_millis(500), "{handler:?}: {took:?}");
    }
    Ok(())
}

/// [`NatsMessaging`], except that a start fails once it has subscribed and been
/// handed a message, as when a plugin after it refuses the workload.
struct FailsAfterSubscribing {
    inner: NatsMessaging,
    client: async_nats::Client,
}

#[async_trait::async_trait]
impl HostPlugin for FailsAfterSubscribing {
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
        self.client.publish(SUBJECT, "early".into()).await?;
        self.client.flush().await?;
        tokio::time::sleep(SETTLE).await;
        anyhow::bail!("refused")
    }

    async fn on_workload_quiesce(&self, workload_id: &str) {
        self.inner.on_workload_quiesce(workload_id).await
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        interfaces: WitInterfaces<'_>,
    ) -> Result<()> {
        self.inner.on_workload_unbind(workload_id, interfaces).await
    }
}

/// The messages of a service that never ran have nothing to wait for.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_service_that_fails_to_start_does_not_wait_for_its_messages() -> Result<()> {
    let (logs, _guard) = Logs::capture();
    let nats = NatsHost::start(|client| FailsAfterSubscribing {
        inner: NatsMessaging::new(Arc::new(client.clone())),
        client,
    })
    .await?;

    let started = Instant::now();
    let response = nats.host.workload_start(request(Handler::Service)).await?;
    let took = started.elapsed();

    assert_eq!(
        response.workload_status.workload_state,
        WorkloadState::Error
    );
    assert!(took < DRAIN_TIMEOUT, "the failed start took {took:?}");
    logs.assert_contains("dropped=1");
    Ok(())
}
