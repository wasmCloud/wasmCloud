//! Fault-injection coverage for the NatsMessaging plugin.
//!
//! Targets the race behind #5074: `on_workload_resolved` has to wait until the
//! server has processed the workload's SUB, or a request sent as soon as
//! `workload_start` returns finds no responders. Against a nearby server the
//! race usually goes the right way whether or not the plugin waits.
//!
//! Mechanism: a Rust TCP proxy sits between the wash-runtime data NATS
//! client and a real NATS testcontainer. The proxy:
//!   * can hold what the client sends short of the server,
//!   * captures all bytes the client sends into an in-memory buffer.
//!
//! Holding the SUB makes the race window as wide as the test likes. The
//! captured bytes let us assert protocol-level invariants (NATS' wire
//! protocol is line-based ASCII so substring matches on the buffer are
//! sufficient: `SUB <subject> <sid>\r\n`, `UNSUB <sid>\r\n`).
//!
//! Requires Docker (NATS); marked `#[ignore]`, run with `cargo test --include-ignored`.

use anyhow::{Context, Result};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use testcontainers::{
    GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
};

use wash_runtime::{
    engine::Engine,
    host::{
        Host, HostApi, HostBuilder,
        http::{DevRouter, Ingress},
    },
    plugin::wasmcloud_messaging::NatsMessaging,
    types::{Component, LocalResources, Workload, WorkloadStartRequest},
    wit::WitInterface,
};

const MESSAGING_ECHO_WASM: &[u8] = include_bytes!("wasm/messaging_echo.wasm");

const SUBSCRIPTION_SUBJECT: &str = "test.echo";

// ---------------------------------------------------------------------------
// FaultProxy: TCP proxy that captures and can hold what the client sends.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FaultProxy {
    listen_addr: SocketAddr,
    /// Bytes the wash-runtime client wrote toward NATS, held ones included.
    client_to_server: Arc<Mutex<Vec<u8>>>,
    /// While true, what the client writes is captured but not forwarded.
    held: watch::Sender<bool>,
}

impl FaultProxy {
    /// Bind to an ephemeral local port and forward to `upstream`. Returns once
    /// the listener is accepting; the underlying accept loop runs as a tokio
    /// task that lives until the test process exits.
    async fn start(upstream: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("failed to bind fault proxy listener")?;
        let listen_addr = listener.local_addr()?;

        let client_to_server = Arc::new(Mutex::new(Vec::new()));
        let (held, _) = watch::channel(false);

        let capture = Arc::clone(&client_to_server);
        let gate = held.clone();
        tokio::spawn(async move {
            loop {
                let (client, _) = match listener.accept().await {
                    Ok(c) => c,
                    Err(_) => break,
                };
                let upstream = match TcpStream::connect(upstream).await {
                    Ok(u) => u,
                    Err(_) => continue,
                };

                let capture = Arc::clone(&capture);
                let gate = gate.subscribe();
                tokio::spawn(async move {
                    let (mut cr, mut cw) = client.into_split();
                    let (mut ur, mut uw) = upstream.into_split();
                    let _ = tokio::join!(
                        forward_captured(&mut cr, &mut uw, capture, gate),
                        tokio::io::copy(&mut ur, &mut cw),
                    );
                });
            }
        });

        Ok(Self {
            listen_addr,
            client_to_server,
            held,
        })
    }

    fn url(&self) -> String {
        format!("nats://{}", self.listen_addr)
    }

    /// Keep what the client writes from here on short of the server.
    fn hold(&self) {
        self.held.send_replace(true);
    }

    /// Forward what was held, and everything after it.
    fn release(&self) {
        self.held.send_replace(false);
    }

    async fn client_to_server_bytes(&self) -> Vec<u8> {
        self.client_to_server.lock().await.clone()
    }

    /// Wait up to `within` for the client to have written `needle`.
    async fn client_wrote(&self, needle: &str, within: Duration) -> Result<()> {
        let deadline = std::time::Instant::now() + within;
        loop {
            let bytes = self.client_to_server_bytes().await;
            if bytes.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                return Ok(());
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "the client did not write `{needle}` within {within:?}. captured bytes ({n}):\n{preview}",
                n = bytes.len(),
                preview = String::from_utf8_lossy(&bytes),
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// Capture everything `reader` yields as it arrives, and pass it on to `writer`
/// whenever `held` is false. Reading goes on while held, so that a write such as
/// the client's keepalive `PING` cannot hide the ones after it from the capture.
async fn forward_captured<R, W>(
    reader: &mut R,
    writer: &mut W,
    capture: Arc<Mutex<Vec<u8>>>,
    mut held: watch::Receiver<bool>,
) where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = [0u8; 8192];
    let mut pending = Vec::new();
    loop {
        tokio::select! {
            // Forward what is pending before reading more.
            biased;
            open = async { held.wait_for(|held| !held).await.is_ok() }, if !pending.is_empty() => {
                if !open || writer.write_all(&pending).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
                pending.clear();
            }
            read = reader.read(&mut buf) => {
                let n = match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                // `n <= buf.len()` always holds for `read`; `get` keeps it
                // panic-free.
                let Some(chunk) = buf.get(..n) else { break };
                capture.lock().await.extend_from_slice(chunk);
                pending.extend_from_slice(chunk);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct TestHarness {
    proxy: FaultProxy,
    monitoring_url: String,
    host: Arc<Host>,
    _container: Box<dyn std::any::Any + Send>,
}

/// A host whose messaging plugin reaches NATS through the proxy, running no
/// workload yet.
async fn setup() -> Result<TestHarness> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init()
        .ok();

    let container = GenericImage::new("nats", "2.12.15-alpine")
        .with_exposed_port(4222.tcp())
        .with_exposed_port(8222.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .with_cmd(["-m", "8222"])
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to start NATS container: {e}"))?;

    let nats_port = container
        .get_host_port_ipv4(4222)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get NATS host port: {e}"))?;
    let monitoring_port = container
        .get_host_port_ipv4(8222)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get NATS monitoring host port: {e}"))?;

    let nats_addr: SocketAddr = format!("127.0.0.1:{nats_port}").parse()?;
    let proxy = FaultProxy::start(nats_addr).await?;
    let monitoring_url = format!("http://127.0.0.1:{monitoring_port}");

    let plugin_client = Arc::new(
        async_nats::connect(proxy.url())
            .await
            .context("Failed to connect plugin client through fault proxy")?,
    );

    let engine = Engine::builder().build()?;
    let ingress = Ingress::new(DevRouter::default(), "127.0.0.1:0".parse()?).await?;
    let messaging_plugin = NatsMessaging::new(plugin_client);

    let host = HostBuilder::new()
        .with_engine(engine)
        .with_http_handler(Arc::new(ingress))
        .with_plugin(Arc::new(messaging_plugin))?
        .build()?;
    let host = host.start().await.context("Failed to start host")?;

    Ok(TestHarness {
        proxy,
        monitoring_url,
        host,
        _container: Box::new(container),
    })
}

/// A workload whose one handler component subscribes to [`SUBSCRIPTION_SUBJECT`].
fn handler_workload() -> WorkloadStartRequest {
    let mut subscription_config = wash_runtime::wit::Config::new();
    subscription_config.insert(
        "subscriptions".to_string(),
        SUBSCRIPTION_SUBJECT.to_string(),
    );

    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: "messaging-fault".to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "messaging-handler".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(MESSAGING_ECHO_WASM),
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
                max_concurrency: 1,
                ..Default::default()
            }],
            host_interfaces: vec![WitInterface {
                namespace: "wasmcloud".to_string(),
                package: "messaging".to_string(),
                interfaces: ["handler".to_string()].into_iter().collect(),
                version: Some(semver::Version::new(0, 2, 0)),
                config: subscription_config,
                ..Default::default()
            }],
            volumes: vec![],
        },
    }
}

// ---------------------------------------------------------------------------
// Fault injection: a start waits for a server that is slow to see the SUB
// ---------------------------------------------------------------------------

/// Regression test for #5074: when `workload_start` returns, the subscription
/// is on the server. The proxy holds the SUB, so a start that only flushed it
/// to the socket, or did not wait at all, would return while it is held.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn a_start_waits_until_the_server_has_the_subscription() -> Result<()> {
    let harness = setup().await?;

    harness.proxy.hold();
    // Polled here rather than spawned, so the compiler need not prove this large
    // future `Send`: a coverage build overflowed the recursion limit doing it.
    let mut start = std::pin::pin!(harness.host.workload_start(handler_workload()));
    // Compiling the component comes first, so wait for the SUB itself. Past
    // it, only the wait for the server is left to keep the start from
    // returning.
    let sub = format!("SUB {SUBSCRIPTION_SUBJECT} ");
    tokio::select! {
        wrote = harness.proxy.client_wrote(&sub, Duration::from_secs(60)) => wrote?,
        started = start.as_mut() => {
            started.context("workload_start failed before subscribing")?;
            anyhow::bail!("workload_start returned before the server had the subscription");
        }
    }
    // Well short of the 5s after which the plugin gives up on the server.
    let early = tokio::time::timeout(Duration::from_secs(1), start.as_mut()).await;
    assert!(
        early.is_err(),
        "workload_start returned before the server had the subscription"
    );

    harness.proxy.release();
    start
        .await
        .context("workload_start failed once the server had the subscription")?;

    // One read, no retries: this is what the start promised.
    let connz = reqwest::get(format!("{}/connz?subs=true", harness.monitoring_url))
        .await?
        .text()
        .await?;
    assert!(
        connz.contains(SUBSCRIPTION_SUBJECT),
        "`{SUBSCRIPTION_SUBJECT}` is not subscribed on the server after \
         workload_start returned"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Protocol-level assertions
// ---------------------------------------------------------------------------

/// Component replicas use a stable queue group by default. Assert this at the
/// NATS protocol boundary so a regression back to plain `SUB <subject> <sid>`
/// cannot accidentally preserve the request/reply tests while reintroducing
/// broadcast delivery to every replica.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn default_subscription_uses_component_consumer_group() -> Result<()> {
    let harness = setup().await?;
    harness.host.workload_start(handler_workload()).await?;
    harness
        .proxy
        .client_wrote(
            &format!(
                "SUB {SUBSCRIPTION_SUBJECT} wasmcloud.test.messaging-fault.messaging-handler."
            ),
            Duration::from_secs(2),
        )
        .await
}

/// Asserts the steady-state behavior: after `workload_start` returns and the
/// subscriber loop has time to settle, the workload's user-facing subject
/// (`test.echo`) is still subscribed — no UNSUB has been sent for *its* sid.
/// This catches the cleanup-on-error path firing inappropriately or the
/// spawned loop exiting and dropping its Subscribers.
///
/// `on_workload_resolved`'s server-side sync barrier intentionally creates
/// and tears down a sentinel inbox subscription, so a generic substring
/// match for `UNSUB ` would false-positive on that. Instead, parse the
/// `SUB <subject> <sid>` line for our subject and assert no `UNSUB <sid>`
/// follows it.
#[tokio::test]
#[ignore = "requires Docker (NATS); run with `cargo test --include-ignored`"]
async fn no_unsubscribe_during_steady_state() -> Result<()> {
    let harness = setup().await?;
    harness.host.workload_start(handler_workload()).await?;
    // Give the subscriber loop a moment to be polled; if it were going to
    // exit immediately and drop its Subscribers, the UNSUB would land here.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let bytes = harness.proxy.client_to_server_bytes().await;
    let text = String::from_utf8_lossy(&bytes);
    let needle = format!("SUB {SUBSCRIPTION_SUBJECT} ");
    let sid = text
        .lines()
        .find_map(|line| line.strip_prefix(&needle))
        // Queue subscriptions include the group before the sid, while plain
        // subscriptions contain only the sid. The sid is always last.
        .map(|tail| tail.split_whitespace().next_back().unwrap_or("").to_string())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no `SUB {SUBSCRIPTION_SUBJECT} [queue] <sid>` line in captured bytes; can't verify \
             the workload's subscription is still active. captured:\n{text}"
            )
        })?;

    let unsub_for_sid = format!("UNSUB {sid}");
    if text.lines().any(|line| line.starts_with(&unsub_for_sid)) {
        anyhow::bail!(
            "found `{unsub_for_sid}` in client→server bytes during steady state; the \
             subscriber loop has dropped the workload's Subscriber (regression of \
             #5074-class behavior). captured bytes:\n{text}"
        );
    }
    Ok(())
}
