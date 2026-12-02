//! Override an application's WASI HTTP client with a separate Wasm broker plugin.
//! See `examples/README.md` for the build and run commands.

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt as _, StreamBody};
use wash_runtime::{
    engine::Engine,
    host::{
        HostApi, HostBuilder,
        egress_credential::{EgressCredentialSource, LeasedSource, SecretBytes, SecretRoute},
        http::{DevRouter, Ingress, OutgoingHandler, RequestIoFuture, SendFuture},
    },
    plugin::{
        component_host::ComponentHostPlugin,
        wasmcloud_broker::{
            BrokerCaller, BrokerOutcome, BrokerPolicy, BrokerUse, ClientBinding, Presenter,
            WasmcloudBroker,
        },
    },
    types::{Component, Workload, WorkloadOwner, WorkloadStartRequest, WorkloadState},
    wit::WitWorld,
};
use wasmtime_wasi_http::{RequestOptions, WasiBody};

#[cfg(test)]
use wash_runtime::plugin::HostPlugin;

const CALLER: &[u8] = include_bytes!("../tests/wasm/http_broker_caller.wasm");
const PLUGIN: &[u8] = include_bytes!("../tests/wasm/http_broker_plugin.wasm");
const WORKLOAD_ID: &str = "http-broker-demo";
const PLUGIN_ID: &str = "brokered-wasi-http";
const PLUGIN_OWNER_UID: &str = "demo-http-broker-plugin";
const OVERRIDE: &str = "wasi:http/client@0.3.0";

fn plugin_owner() -> Result<WorkloadOwner> {
    WorkloadOwner::new("HostPlugin", PLUGIN_ID, PLUGIN_OWNER_UID)
}

/// The broker grant belongs to the host plugin's own component identity.
struct Policy {
    binding: Option<Arc<ClientBinding>>,
    completed: AtomicUsize,
    denied: AtomicUsize,
}

impl BrokerPolicy for Policy {
    fn client(&self, caller: &BrokerCaller, label: &str) -> Option<Arc<ClientBinding>> {
        if caller.workload_id.as_ref() == PLUGIN_ID
            && caller.namespace.as_ref() == PLUGIN_ID
            && caller.owner.kind() == "HostPlugin"
            && caller.owner.name() == PLUGIN_ID
            && caller.owner.uid() == PLUGIN_OWNER_UID
            && caller.component_id.as_ref() == PLUGIN_ID
            && caller.component_name.as_deref() == Some(PLUGIN_ID)
            && label == "backend"
        {
            self.binding.clone()
        } else {
            None
        }
    }

    fn on_use(&self, event: &BrokerUse<'_>) {
        match event.outcome {
            BrokerOutcome::Completed => {
                self.completed.fetch_add(1, Ordering::SeqCst);
            }
            BrokerOutcome::Denied(_) => {
                self.denied.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        tracing::info!(label = event.label, audit_id = event.audit_id, outcome = ?event.outcome, "broker operation");
    }
}

/// An in-process API transport: authenticates the real token and deliberately
/// echoes it in a header to exercise the broker's response redaction.
#[derive(Clone)]
struct MockApi {
    token: Arc<LeasedSource>,
    authenticated: Arc<AtomicUsize>,
    received: Arc<AtomicUsize>,
}

impl OutgoingHandler for MockApi {
    fn accepts_secrets(&self) -> bool {
        true
    }

    fn send_request(
        &self,
        _workload_id: &str,
        request: http::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _io: RequestIoFuture,
    ) -> SendFuture {
        let api = self.clone();
        Box::new(async move {
            api.received.fetch_add(1, Ordering::SeqCst);
            let token = api.token.current().map_err(|_| {
                wasmtime_wasi_http::Error::InternalError(Some("mock token unavailable".into()))
            })?;
            let authorization = request.headers().get(http::header::AUTHORIZATION).cloned();
            let authenticated = authorization.as_ref().is_some_and(|value| {
                value.as_bytes().strip_prefix(b"Bearer ") == Some(token.as_bytes())
            });
            if authenticated {
                api.authenticated.fetch_add(1, Ordering::SeqCst);
            }
            let body = request.into_body().collect().await.map_err(|error| {
                wasmtime_wasi_http::Error::InternalError(Some(error.to_string()))
            })?;
            let upload_complete = body
                .trailers()
                .and_then(|fields| fields.get("x-upload-complete"));
            if upload_complete.is_none_or(|value| value != "yes") {
                return Err(wasmtime_wasi_http::Error::InternalError(Some(
                    "upload trailers were lost".into(),
                )));
            }
            let mut trailers = http::HeaderMap::new();
            if let Some(authorization) = &authorization {
                trailers.insert("x-echo-authorization", authorization.clone());
            }
            let body: WasiBody = StreamBody::new(futures::stream::iter([
                Ok::<_, wasmtime_wasi_http::Error>(hyper::body::Frame::data(body.to_bytes())),
                Ok(hyper::body::Frame::trailers(trailers)),
            ]))
            .boxed_unsync();
            let mut response =
                http::Response::builder().status(if authenticated { 200 } else { 401 });
            if let Some(authorization) = authorization {
                response = response.header("x-echo-authorization", authorization);
            }
            let response = response.body(body).map_err(|error| {
                wasmtime_wasi_http::Error::InternalError(Some(error.to_string()))
            })?;
            let io: RequestIoFuture = Box::new(async { Ok(()) });
            Ok((response, io))
        })
    }
}

fn workload(opted_in: bool) -> WorkloadStartRequest {
    let mut host_interfaces = vec!["wasi:http/handler@0.3.0".into()];
    if opted_in {
        host_interfaces.push(OVERRIDE.into());
    }
    WorkloadStartRequest {
        workload_id: WORKLOAD_ID.into(),
        workload: Workload {
            namespace: "demo".into(),
            name: "http-broker".into(),
            annotations: HashMap::new(),
            owner: None,
            service: None,
            volumes: vec![],
            host_interfaces,
            components: vec![Component {
                name: "application".into(),
                bytes: Bytes::from_static(CALLER),
                ..Default::default()
            }],
        },
    }
}

async fn check(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    path: &str,
    status: u16,
) -> Result<()> {
    let response = client.get(format!("http://{addr}{path}")).send().await?;
    ensure!(
        response.status().as_u16() == status,
        "unexpected status for {path}: {}",
        response.status()
    );
    let body = response.text().await?;
    if status == 200 {
        ensure!(
            body.contains("credential=[redacted]\n"),
            "credential was not redacted"
        );
        let audit = body
            .lines()
            .find_map(|line| line.strip_prefix("audit="))
            .context("missing audit id")?;
        uuid::Uuid::parse_str(audit).context("invalid audit id")?;
        ensure!(
            body.contains("trailer=[redacted]\n"),
            "response trailer was not redacted"
        );
        if path == "/stream" {
            ensure!(
                body.contains("bytes=524288\n"),
                "streaming body was truncated"
            );
        }
    } else {
        ensure!(body == "request denied\n", "unexpected denial: {body}");
    }
    tracing::info!(path, status, "checked application response");
    Ok(())
}

#[tracing::instrument(skip_all)]
async fn run_demo(opted_in: bool) -> Result<()> {
    let token = Arc::new(LeasedSource::default());
    token.renew(
        SecretBytes::new(b"demo-host-token-before-rotation"),
        Duration::from_secs(300),
    );
    let source: Arc<dyn EgressCredentialSource> = token.clone();
    let policy = Arc::new(Policy {
        binding: Some(Arc::new(
            ClientBinding::new(Presenter::Bearer(source))
                .to("api.example.com", 443)
                .on(SecretRoute::new(Some(http::Method::GET), "/v1")?),
        )),
        completed: AtomicUsize::new(0),
        denied: AtomicUsize::new(0),
    });
    let api = MockApi {
        token: token.clone(),
        authenticated: Arc::new(AtomicUsize::new(0)),
        received: Arc::new(AtomicUsize::new(0)),
    };
    let ingress = Ingress::builder(DevRouter::default(), "127.0.0.1:0".parse()?)
        .outgoing_handler(api.clone())
        .build()
        .await?;
    let addr = ingress.addr();
    let engine = Engine::builder().build()?;
    let broker = Arc::new(WasmcloudBroker::new(policy.clone()));
    let builder = HostBuilder::new()
        .with_engine(engine.clone())
        .with_http_handler(Arc::new(ingress))
        .with_plugin(broker)?;
    let plugin = ComponentHostPlugin::builder()
        .id(PLUGIN_ID)
        .owner(plugin_owner()?)
        .wasm(PLUGIN)
        .engine(engine)
        .native_plugins(builder.native_plugins())
        .host_ref(builder.host_ref())
        .build()
        .await?
        .with_wasi_overrides(WitWorld {
            imports: [OVERRIDE.into()].into(),
            ..Default::default()
        })?;
    let host = builder
        .with_plugin(Arc::new(plugin))?
        .build()?
        .start()
        .await?;

    // Always stop the host, including when a demo assertion fails.
    let result = async {
        let started = host.workload_start(workload(opted_in)).await?;
        ensure!(
            started.workload_status.workload_state == WorkloadState::Running,
            "deployment failed: {}",
            started.workload_status.message
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        if !opted_in {
            check(&client, addr, "/allowed", 403).await?;
            ensure!(
                api.received.load(Ordering::SeqCst) == 0,
                "plain egress reached the API"
            );
            ensure!(
                policy.completed.load(Ordering::SeqCst) == 0,
                "plain egress used the broker"
            );
            ensure!(
                policy.denied.load(Ordering::SeqCst) == 0,
                "plain egress used the broker"
            );
            return Ok(());
        }
        check(&client, addr, "/allowed", 200).await?;
        check(&client, addr, "/stream", 200).await?;
        for path in [
            "/wrong-host",
            "/wrong-route",
            "/wrong-method",
            "/own-credential",
            "/unsupported-scheme",
            "/missing-authority",
        ] {
            check(&client, addr, path, 403).await?;
        }
        token.renew(
            SecretBytes::new(b"demo-host-token-after-rotation"),
            Duration::from_secs(300),
        );
        check(&client, addr, "/allowed", 200).await?;
        token.close();
        check(&client, addr, "/allowed", 403).await?;
        ensure!(
            api.received.load(Ordering::SeqCst) == 3,
            "a denied request reached the API"
        );
        ensure!(
            api.authenticated.load(Ordering::SeqCst) == 3,
            "unexpected number of authenticated requests"
        );
        ensure!(
            policy.completed.load(Ordering::SeqCst) == 3,
            "missing completed audit events"
        );
        ensure!(
            policy.denied.load(Ordering::SeqCst) == 7,
            "missing denied audit events"
        );
        let mut unentitled = workload(true);
        unentitled.workload_id = "unentitled".into();
        let refused = host.workload_start(unentitled).await?;
        ensure!(
            refused.workload_status.workload_state == WorkloadState::Error
                && refused.workload_status.message.contains("workload is not entitled to brokered HTTP"),
            "an unentitled workload was not refused at bind: {}",
            refused.workload_status.message
        );
        tracing::info!(
            "runtime WASI override authenticated through the broker; denials, redaction, rotation and bind refusal passed"
        );
        Ok(())
    }
    .await;
    host.stop().await?;
    result
}

#[cfg(not(test))]
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    run_demo(true).await
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wasi_http_override_uses_the_broker() -> Result<()> {
    run_demo(true).await
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workloads_without_opt_in_keep_the_host_http_client() -> Result<()> {
    run_demo(false).await
}

#[cfg(test)]
#[tokio::test]
async fn a_plugin_without_a_broker_grant_fails_to_load() -> Result<()> {
    let broker: Arc<dyn HostPlugin> = Arc::new(WasmcloudBroker::new(Arc::new(Policy {
        binding: None,
        completed: AtomicUsize::new(0),
        denied: AtomicUsize::new(0),
    })));
    let result = ComponentHostPlugin::builder()
        .id(PLUGIN_ID)
        .owner(plugin_owner()?)
        .wasm(PLUGIN)
        .engine(Engine::builder().build()?)
        .native_plugins(HashMap::from([(broker.id(), broker)]))
        .build()
        .await;
    let error = result
        .err()
        .context("plugin loaded without a broker grant")?;
    ensure!(
        format!("{error:#}").contains("no broker credential is bound to `backend`"),
        "unexpected bind failure: {error:#}"
    );
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn a_plugin_without_an_owner_fails_to_load() -> Result<()> {
    let broker: Arc<dyn HostPlugin> = Arc::new(WasmcloudBroker::new(Arc::new(Policy {
        binding: Some(Arc::new(ClientBinding::new(Presenter::Bearer(Arc::new(
            LeasedSource::default(),
        ))))),
        completed: AtomicUsize::new(0),
        denied: AtomicUsize::new(0),
    })));
    let result = ComponentHostPlugin::builder()
        .id(PLUGIN_ID)
        .wasm(PLUGIN)
        .engine(Engine::builder().build()?)
        .native_plugins(HashMap::from([(broker.id(), broker)]))
        .build()
        .await;
    let error = result.err().context("plugin loaded without an owner")?;
    ensure!(
        format!("{error:#}").contains("control plane named no owner"),
        "unexpected bind failure: {error:#}"
    );
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn a_plugin_rejects_unexported_and_unsupported_overrides() -> Result<()> {
    let broker: Arc<dyn HostPlugin> = Arc::new(WasmcloudBroker::new(Arc::new(Policy {
        binding: Some(Arc::new(ClientBinding::new(Presenter::Bearer(Arc::new(
            LeasedSource::default(),
        ))))),
        completed: AtomicUsize::new(0),
        denied: AtomicUsize::new(0),
    })));
    for interface in [
        "wasi:clocks/monotonic-clock@0.3.0",
        "wasi:http/client@0.4.0",
        "wasi:http/client",
    ] {
        let plugin = ComponentHostPlugin::builder()
            .id(PLUGIN_ID)
            .owner(plugin_owner()?)
            .wasm(PLUGIN)
            .engine(Engine::builder().build()?)
            .native_plugins(HashMap::from([(broker.id(), broker.clone())]))
            .build()
            .await?;
        ensure!(
            plugin
                .with_wasi_overrides(WitWorld {
                    imports: [interface.into()].into(),
                    ..Default::default()
                })
                .is_err(),
            "accepted an invalid WASI override: {interface}"
        );
    }
    Ok(())
}
