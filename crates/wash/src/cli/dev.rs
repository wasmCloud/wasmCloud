use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

mod secrets;

use anyhow::{Context as _, bail, ensure};
use bytes::Bytes;
use clap::Args;
use tokio::select;
use tracing::{debug, info, instrument, warn};
use wash_runtime::{
    engine::{Engine, WasmProposal},
    host::{Host, HostApi},
    observability::Meters,
    oci::OciConfig,
    plugin::{self},
    types::{
        Component, HostPathVolume, LocalResources, Service, Volume, VolumeMount, VolumeType,
        Workload, WorkloadStartRequest, WorkloadState, WorkloadStopRequest,
    },
    wit::WitInterface,
};

use crate::{
    cli::{
        CliCommand, CliContext, CommandOutput, component_build::build_dev_component,
        oci::OCI_CACHE_DIR, signal,
    },
    config::{Config, DevComponent, DevConfig, WorkloadConfig, load_config_with_defaults},
    wit::WitConfig,
    workload::{ResolvedWorkload, resolve_component_workload, resolve_workload},
};

/// Start a development server for a Wasm component
#[derive(Debug, Clone, Args)]
pub struct DevCommand {}

fn dev_config_defaults() -> Config {
    Config {
        workload: Some(WorkloadConfig {
            allowed_hosts: vec![wash_runtime::host::allowed_hosts::AllowedHost::Any],
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn dev_socket_policy(
    quotas: &Arc<wash_runtime::host::quota::QuotaRegistry>,
) -> Arc<wash_runtime::sockets::policy::SocketPolicy> {
    // The guest's port list remains the per-guest gate in a dev session. The
    // port table is the session's single record of the real ports it holds —
    // the dev host's own ingress among them — so every guest policy derived
    // from this one reads the same reservations. `quotas` is the session's
    // one registry, so socket connections draw on the same allowance the
    // HTTP pool and the published ports do.
    Arc::new(wash_runtime::sockets::policy::SocketPolicy {
        host_loopback_enabled: true,
        host_owned_ports: Some(wash_runtime::host::ports::PortTable::new()),
        quotas: Some(Arc::clone(quotas)),
        ..Default::default()
    })
}

/// Publishing settings for a dev session.
///
/// On, unlike `wash host`: a developer running `wash dev` already trusts this
/// code, and needing a flag to reach a port on their own machine adds friction
/// and no safety. The default bind address is loopback, so nothing is exposed
/// to the network.
fn dev_publish_config() -> Arc<wash_runtime::host::ports::PublishConfig> {
    Arc::new(wash_runtime::host::ports::PublishConfig {
        enabled: true,
        ..Default::default()
    })
}

impl CliCommand for DevCommand {
    async fn handle(&self, ctx: &CliContext) -> anyhow::Result<CommandOutput> {
        wash_runtime::init_crypto();

        // Armed before the build below, so a signal during it stops this
        // process rather than being ignored until the session is up.
        let shutdown = signal::arm()?;

        let project_dir = ctx.project_dir();
        info!(path = ?project_dir, "starting development session for project");

        // Load configuration with wit fetch disabled for 2 reasons:
        // 1. During dev sessions, we want to avoid network calls for fetching WIT files to ensure faster startup times.
        // 2. It can cause file watchers to enter a build-loop as we touch wkg files during fetch.
        let config = load_config_with_defaults(
            &ctx.user_config_path(),
            Some(project_dir),
            Some(Config {
                dev: None,
                wit: Some(WitConfig {
                    skip_fetch: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            dev_config_defaults(),
        )
        .context("failed to load config for development")?;

        let dev_config = config.dev();
        // Checked before the session starts, so a bad declaration names the
        // config entry the author wrote.
        dev_config.validate_service_ports()?;
        let ingress_tls = dev_config.ingress_tls()?;

        // Before opening listeners or running the build.
        let dev_secrets = Arc::new(secrets::mint(&dev_config.secrets, project_dir)?);
        secrets::ensure_not_mounted(&dev_config.secrets, &dev_config.volumes, project_dir)?;

        // Shared by every image source a dev session can name: the dev
        // component's sidecars, its service, and the host component plugins.
        // Cached under the same directory `wash oci pull` uses, so a pull here
        // is a pull there.
        let mut oci_config = OciConfig::new_with_cache(ctx.cache_dir().join(OCI_CACHE_DIR));
        oci_config.insecure = dev_config.allow_insecure_registries;

        let http_addr = dev_config
            .address
            .clone()
            .unwrap_or_else(|| "0.0.0.0:8000".to_string());

        let mut engine_builder = Engine::builder()
            // What the cache holds is loaded as code: no workload may mount it.
            .with_reserved_host_paths([ctx.cache_dir().join(OCI_CACHE_DIR)])
            .with_reserved_host_paths(config.reserved_host_paths(project_dir))
            .with_reserved_host_paths(dev_config.secrets.iter().filter_map(|entry| {
                entry
                    .from_file
                    .as_deref()
                    .map(|path| wash_runtime::config_source::source_file_path(path, project_dir))
            }))
            .with_pooling_allocator(true)
            .with_fuel_consumption(ctx.meters().consumes_fuel());
        for name in &dev_config.wasm_proposals {
            let proposal: WasmProposal = name
                .parse()
                .with_context(|| format!("invalid dev.wasm_proposals entry {name:?}"))?;
            engine_builder = engine_builder.with_wasm_proposal(proposal);
        }
        // Off unless `dev.wasi_tls` asks for it.
        #[cfg(feature = "wasi-tls")]
        {
            engine_builder = engine_builder.with_wasi_tls(dev_config.wasi_tls);
            if dev_config.wasi_tls {
                debug!("WASI TLS enabled");
            }
        }
        if let Some(fuel) = wash_runtime::engine::host_memory::parse_hostcall_fuel(
            dev_config.hostcall_fuel.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!("invalid dev.hostcall_fuel: {e}"))?
        {
            engine_builder = engine_builder.with_hostcall_fuel(fuel);
        }
        // Raised before any ceiling is computed from it: every allowance below
        // is a share of the soft descriptor limit. `wash dev` applies it for
        // the same reason `wash host` does — both own their process.
        wash_runtime::host::quota::raise_descriptor_limit();

        // One registry for every surface: HTTP pool, raw sockets, inbound
        // published ports. Built here so the socket policy carries the
        // operator's configured allowance rather than a private default.
        let quotas = dev_config.connection_quotas()?;

        // Dev enables the host-wide gate. Each workload or component plugin
        // must still name its loopback ports.
        let socket_policy = dev_socket_policy(&quotas);
        engine_builder = engine_builder.with_socket_policy(Arc::clone(&socket_policy));
        // The session's volumes are the developer's own declaration, so they
        // are exactly what the session permits; nothing else can name one.
        engine_builder = engine_builder
            .with_allowed_host_paths(dev_config.volumes.iter().map(|v| v.host_path.clone()));
        let engine = engine_builder.build()?;

        let publish_config = dev_publish_config();
        let mut host_builder = Host::builder()
            .with_engine(engine.clone())
            .with_meters(Meters::new(ctx.meters()))
            .with_publish_config(Arc::clone(&publish_config));

        // Enable wasi config. `copy_environment = true` surfaces each
        // component's `LocalResources.environment` via `wasi:config/store`,
        // so resolved env vars are visible as both env vars and wasi:config
        // entries without further plumbing.
        host_builder = host_builder.with_plugin(Arc::new(
            plugin::wasi_config::DynamicConfig::builder()
                .copy_environment(true)
                .build(),
        ))?;

        // `wasmcloud:secrets`, served from each workload's bind-time
        // `secretFrom`-resolved config, same as `wash host`.
        host_builder = host_builder
            .with_plugin(Arc::new(plugin::wasmcloud_secrets::WasmcloudSecrets::new()))?;

        // Shared data-plane NATS connection, mirroring `wash host`
        // `--data-nats-url`. When `dev.data_nats_url` is set it backs
        // blobstore, keyvalue, and messaging unless a per-plugin config overrides
        // it. Connected once and shared across the three plugins.
        // Through `washlet::connect_nats` rather than `async_nats::connect`, so
        // dev installs the same event callback `wash host` does. `SlowConsumer`
        // is the only signal that a subscription buffer overflowed and dropped
        // messages; without the callback dev is the one place that failure stays
        // silent, which is exactly backwards for the command people reproduce
        // messaging problems in.
        let data_nats_client = if let Some(url) = &dev_config.data_nats_url {
            let client = wash_runtime::washlet::connect_nats(
                url.as_str(),
                wash_runtime::washlet::NatsConnectionOptions::default(),
            )
            .await
            .context("failed to connect to NATS for dev.data_nats_url")?;
            Some(Arc::new(client))
        } else {
            None
        };

        // One set of messaging ceilings for the dev host, derived from the pool
        // the engine above actually installed — same construction as `wash
        // host`, so a limit reproduced in dev is the limit production applies.
        // Dev takes no messaging flags, hence `None` for both knobs.
        let messaging_limits = crate::config::wasmcloud_messaging_limits(None, None, &engine)?;

        // Enable wasmcloud:messaging — NATS when data_nats_url is configured,
        // otherwise the in-memory backend.
        if let Some(client) = &data_nats_client {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasmcloud_messaging::NatsMessaging::with_limits(
                    client.clone(),
                    messaging_limits.clone(),
                ),
            ))?;
            debug!("wasmcloud:messaging plugin registered with NATS backend (data_nats_url)");
        } else {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasmcloud_messaging::InMemoryMessaging::with_limits(
                    messaging_limits.clone(),
                ),
            ))?;
            debug!("wasmcloud:messaging plugin registered with in-memory backend");
        }

        // `wasmcloud:nats` is a NATS-native core pub/sub, JetStream, and KV.
        // Unlike the plugins above it borrows no *client* from the dev host: it
        // opens one per workload, under that workload's own credentials and
        // grant.
        //
        // A dev host declares bindings the same way `wash host` does
        // (a `dev.plugins` entry with `id: wasmcloud-nats`, with
        // `dev.data_nats_url` as the address a binding falls back to), but
        // leaves a workload free to describe its own: a project's manifest has
        // to stay runnable on its own, and the operator boundary `wash host`
        // enforces has no one to enforce it for here. With no `data_nats_url`
        // there is no default, and a binding must name its own servers, in
        // that `dev.plugins` entry or inline on the interface.
        host_builder = host_builder.with_plugin(Arc::new(
            plugin::wasmcloud_nats::WasmcloudNats::new().with_lattice_prefixes(vec![
                format!("{}.", wash_runtime::washlet::HOST_API_PREFIX),
                format!("{}.", wash_runtime::washlet::OPERATOR_API_PREFIX),
            ]),
        ))?;

        // Per-plugin settings override the in-memory default. The order of precedence is:
        // use a filesystem backend if there is a path override,
        // otherwise it uses NATS if `data_nats_url` is set, otherwise it falls back to
        // the in-memory plugin.
        if let Some(blobstore_path) = &dev_config.wasi_blobstore_path {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasi_blobstore::FilesystemBlobstore::new(blobstore_path.clone()),
            ))?;
            debug!(
                path = %blobstore_path.display(),
                "WASI Blobstore plugin registered with filesystem backend"
            );
        } else if let Some(client) = &data_nats_client {
            host_builder = host_builder
                .with_plugin(Arc::new(plugin::wasi_blobstore::NatsBlobstore::new(client)))?;
            debug!("WASI Blobstore plugin registered with NATS backend (data_nats_url)");
        } else {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasi_blobstore::InMemoryBlobstore::default(),
            ))?;
            debug!("WASI Blobstore plugin registered with in-memory backend");
        }

        #[cfg(not(feature = "host-component-plugins"))]
        ensure!(
            dev_config.component_plugins()?.is_empty(),
            "a `dev.plugins` entry with a `file`/`image` requires a wash build with the \
             `host-component-plugins` feature"
        );

        // `localRoute` is accepted by the config schema but does nothing here.
        // Checked anyway, so an entry a host would refuse fails in dev first.
        check_local_routes(&dev_config.host_interfaces)?;

        let workload_id = uuid::Uuid::new_v4();
        let http_handler = wash_runtime::host::http::DevRouter::with_secrets(
            workload_id.to_string(),
            dev_secrets.iter().map(|m| m.secret.clone()),
        );

        // Outbound (egress) trust roots for the component's outgoing HTTPS
        // calls. Distinct from `tls_*_path` below, which configure the ingress
        // HTTP server.
        let outgoing_handler = wash_runtime::host::http::DefaultOutgoingHandler::from_tls_options(
            wash_runtime::host::http_client::ClientTlsOptions::new(
                dev_config.http_client_trust_roots.into(),
            )
            .with_ca_paths(dev_config.http_client_ca_paths.clone()),
        )
        .context("failed to load dev.http_client_ca_paths CA certificates")?
        // The same registry the socket policy uses, so a component's HTTP
        // pool and its raw sockets share one configured allowance.
        .with_quotas(Arc::clone(&quotas));

        // TODO(#19): Only spawn the server if the component exports wasi:http
        // Configure HTTP server with optional TLS, enable HTTP Server
        let mut ingress_builder =
            wash_runtime::host::http::Ingress::builder(http_handler, http_addr.parse()?)
                .outgoing_handler(outgoing_handler);
        let protocol = if let Some(tls) = ingress_tls {
            ingress_builder = ingress_builder.tls(tls);
            debug!("TLS configured - server will use HTTPS");
            "https"
        } else {
            debug!("No TLS configuration provided - server will use HTTP");
            "http"
        };
        let ingress = ingress_builder.build().await?;
        host_builder = host_builder.with_http_handler(Arc::new(ingress));

        // Add logging plugin
        host_builder =
            host_builder.with_plugin(Arc::new(plugin::wasi_logging::TracingLogger::default()))?;
        debug!("Logging plugin registered");

        // Add keyvalue plugin — Redis > NATS override > filesystem >
        // NATS (data_nats_url) > in-memory. Per-plugin settings win over the
        // shared data_nats_url default.
        if let Some(redis_url) = &dev_config.wasi_keyvalue_redis_url {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasi_keyvalue::RedisKeyValue::from_url(redis_url)
                    .context("failed to configure Redis keyvalue plugin")?,
            ))?;
            debug!(
                url = %crate::config::redact_url(redis_url),
                "WASI KeyValue plugin registered with Redis backend"
            );
        } else if let Some(nats_url) = &dev_config.wasi_keyvalue_nats_url {
            let nats_client = async_nats::connect(nats_url.as_str())
                .await
                .context("failed to connect to NATS for keyvalue plugin")?;
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasi_keyvalue::NatsKeyValue::new(&nats_client),
            ))?;
            debug!(
                url = %crate::config::redact_url(nats_url),
                "WASI KeyValue plugin registered with NATS backend"
            );
        } else if let Some(keyvalue_path) = &dev_config.wasi_keyvalue_path {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasi_keyvalue::FilesystemKeyValue::new(keyvalue_path.clone()),
            ))?;
            debug!(
                path = %keyvalue_path.display(),
                "WASI KeyValue plugin registered with filesystem backend"
            );
        } else if let Some(client) = &data_nats_client {
            host_builder = host_builder
                .with_plugin(Arc::new(plugin::wasi_keyvalue::NatsKeyValue::new(client)))?;
            debug!("WASI KeyValue plugin registered with NATS backend (data_nats_url)");
        } else {
            host_builder = host_builder
                .with_plugin(Arc::new(plugin::wasi_keyvalue::InMemoryKeyValue::default()))?;
            debug!("WASI KeyValue plugin registered with in-memory backend");
        }

        #[cfg(feature = "wasm_component_model_implements")]
        {
            host_builder = host_builder.with_multiplexed_plugins()?;
            debug!("multiplexed plugins registered (implements)");
        }

        // Add postgres plugin if configured
        if let Some(postgres_url) = &dev_config.postgres_url {
            host_builder = host_builder.with_plugin(Arc::new(
                plugin::wasmcloud_postgres::WasmcloudPostgres::new(postgres_url)
                    .context("failed to configure postgres plugin")?,
            ))?;
            debug!("wasmcloud:postgres plugin registered");
        } else {
            // No shared bouncer URL: still register postgres so workloads that
            // route purely through `(implements ..)` named imports (each
            // carrying its own URL) are served.
            #[cfg(feature = "wasm_component_model_implements")]
            {
                host_builder = host_builder.with_plugin(Arc::new(
                    plugin::wasmcloud_postgres::WasmcloudPostgres::multiplex_only(),
                ))?;
                debug!("wasmcloud:postgres multiplexed plugin registered (implements)");
            }
        }

        // Add otel plugin
        if dev_config.wasi_otel {
            host_builder =
                host_builder.with_plugin(Arc::new(plugin::wasi_otel::WasiOtel::default()))?;
            debug!("WASI OpenTelemetry plugin registered");
        }

        // Enable WASI WebGPU if requested
        #[cfg(all(
            not(target_os = "windows"),
            not(target_arch = "s390x"),
            feature = "wasi-webgpu"
        ))]
        if dev_config.wasi_webgpu {
            host_builder = host_builder.with_plugin(Arc::new(plugin::wasi_webgpu::WebGpu::new(
                plugin::wasi_webgpu::WebGpuBackend::All,
            )?))?;
            debug!("WASI WebGPU plugin registered");
        }

        // `dev.data_nats_url` is the address a `wasmcloud:nats` binding falls
        // back to. An anchored bundle rather than a plain default: a binding
        // that names its own `servers` is pointing somewhere else, and should
        // inherit nothing else from the dev NATS either. Resolved before the
        // component plugins load, which take their TLS trust from it.
        let mut plugin_bindings =
            dev_config.to_plugin_bindings(&config, project_dir, Some(project_dir))?;
        if let Some(url) = &dev_config.data_nats_url {
            for id in [
                plugin::wasmcloud_nats::PLUGIN_NATS_ID,
                plugin::wasi_blobstore::PLUGIN_BLOBSTORE_ID,
            ] {
                let set = plugin_bindings
                    .for_plugin(id)
                    .with_default_bundle("servers", [("servers", url.clone())]);
                plugin_bindings = plugin_bindings.with_plugin(set);
            }
        }

        // Host component plugins: WebAssembly components that provide host
        // capabilities, each in its own supervised store. Fetched (local file or
        // OCI) and registered before the host starts — last, so every native
        // plugin above is already registered and a loading plugin's own
        // capability imports (config, secrets, keyvalue, ...) can resolve
        // against the full native set.
        #[cfg(feature = "host-component-plugins")]
        {
            let native_plugins = host_builder.native_plugins();
            let host_ref = host_builder.host_ref();
            for hp in dev_config.component_plugins()? {
                let spec = hp.to_spec(&config, project_dir, Some(project_dir), &plugin_bindings)?;
                let plugin = wash_runtime::plugin::component_host::load_component_plugin(
                    &spec,
                    &engine,
                    oci_config.clone(),
                    &native_plugins,
                    Some(host_ref.clone()),
                    Some(Arc::clone(&socket_policy)),
                    Some(Arc::clone(&publish_config)),
                )
                .await
                .with_context(|| format!("failed to load host component plugin '{}'", spec.id))?;
                host_builder = host_builder.with_plugin(plugin)?;
                debug!(id = %spec.id, "host component plugin registered");
            }
        }

        // After every plugin is registered, so `build()` can refuse a
        // declaration naming an id this host has no plugin for.
        host_builder = host_builder.with_plugin_bindings(plugin_bindings);

        // Build and start the host
        let host = host_builder.build()?.start().await?;
        host.log_interfaces();

        info!("development session started, building and deploying component...");

        let build_result = build_dev_component(ctx, &config)
            .await
            .context("failed to build component")?;

        debug!(
            component_path = ?build_result.component_path.display(),
            "using component path for dev session"
        );
        // Deploy to local host
        let wasm_bytes = tokio::fs::read(&build_result.component_path)
            .await
            .context("failed to read component file")?;
        // After the build, which may write a `file:` source these read. Off the
        // runtime: a `file:` may be a named pipe that blocks until its writer
        // appears, and the host is already serving.
        let (resolved_workload, resolved_sidecars) = {
            let config = config.clone();
            let dev_config = dev_config.clone();
            let project_dir = project_dir.to_path_buf();
            let dev_secrets = Arc::clone(&dev_secrets);
            tokio::task::spawn_blocking(move || {
                let (workload, sidecars) =
                    resolve_environments(&config, &dev_config, &project_dir, &dev_secrets)?;
                anyhow::Ok((
                    workload,
                    sidecars
                        .into_iter()
                        .map(|(_, resolved)| resolved)
                        .collect::<Vec<_>>(),
                ))
            })
            .await
            .context("failed to resolve the dev environments")??
        };
        // `resolve_sidecars` keeps `dev.components` order.
        let sidecars = dev_config
            .components
            .iter()
            .zip(resolved_sidecars)
            .collect();
        if resolved_workload
            .allowed_hosts
            .contains(&wash_runtime::host::allowed_hosts::AllowedHost::Any)
        {
            info!(
                "workload allowedHosts admits every host; set workload.allowedHosts in \
                 .wash/config.yaml to restrict outbound HTTP and socket connections"
            );
        }
        let workload = create_workload(
            &host,
            &dev_config,
            wasm_bytes.into(),
            &resolved_workload,
            sidecars,
            &oci_config,
        )
        .await?;
        // Running workload ID for reloads
        let workload_id = reload_component(host.clone(), &workload, workload_id, None).await?;

        // Display 127.0.0.1 instead of 0.0.0.0 for user-friendly clickable URL
        let display_addr = http_addr.replace("0.0.0.0", "127.0.0.1");
        info!(address = %format!("{}://{}", protocol, display_addr), "listening for HTTP requests");

        // The component is running, so from here a signal stops the session
        // rather than ending the process.
        let shutdown = shutdown.ready();

        select! {
            // Process a stop
            _ = shutdown => {
                info!("Stopping development session ...");
            },
        }

        // Stop the workload and clean up resources
        if let Err(e) = host
            .workload_stop(WorkloadStopRequest {
                workload_id: workload_id.clone(),
            })
            .await
        {
            warn!(
                workload_id = workload_id,
                error = ?e,
                "failed to stop workload during shutdown, continuing cleanup"
            );
        } else {
            debug!(workload_id = workload_id, "workload stopped successfully");
        }

        Ok(CommandOutput::ok(
            "Development command executed successfully".to_string(),
            None,
        ))
    }
}

/// Loaded inputs for [`build_workload`]: a component's raw bytes, its
/// extracted WIT interface set, and its resolved workload values (workload
/// base merged with the component's overrides), so the pure assembly step
/// needs no further I/O or host calls.
/// What a `Component`'s instance limits carry when `wash dev` has nothing to
/// say about them: they are `sint32` on the wire, and the runtime reads
/// anything that is not a positive pool size as "do not keep instances".
const UNSET_LIMIT: i32 = -1;

struct SidecarComponent {
    name: String,
    bytes: Bytes,
    /// The content/registry digest the source resolved this sidecar's bytes
    /// to, so it can share the engine's compiled-component cache instead of
    /// recompiling on every dev reload.
    digest: Option<String>,
    interfaces: HashSet<WitInterface>,
    workload: ResolvedWorkload,
    /// The warm-instance limits from `dev.components[]`, `None` where the
    /// config left them unset.
    pool_size: Option<i32>,
    max_invocations: Option<i32>,
    max_concurrency: Option<i32>,
    reclaim_window_seconds: Option<i32>,
    reclaim_min_instances: Option<i32>,
}

/// A configured `dev.service` source's loaded inputs, once fetched and its
/// interfaces extracted. Bundled so [`build_workload`] takes one optional
/// argument for the service rather than one per field.
struct LoadedService {
    bytes: Bytes,
    digest: Option<String>,
    interfaces: HashSet<WitInterface>,
}

/// Refuse `localRoute` entries a host would refuse, and warn that valid ones
/// are not used.
///
/// `wash dev` has no route table and runs one component at a time, so it does
/// not use `localRoute`. The key is still accepted so a project's
/// `.wash/config.yaml` can carry the config it deploys with.
fn check_local_routes(host_interfaces: &[WitInterface]) -> anyhow::Result<()> {
    let (valid, invalid) = partition_local_routes(host_interfaces);
    ensure!(
        invalid.is_empty(),
        "invalid `localRoute` entries {invalid:?}: expected `host` or `host/path` with a valid \
         RFC 1123 hostname, and no scheme or port. A host refuses a workload declaring one"
    );
    if !valid.is_empty() {
        warn!(
            entries = valid.len(),
            "`localRoute` is ignored by `wash dev`: local routing needs a hostname-routing host \
             and a co-located second workload, and a dev session has neither. To exercise the \
             same call locally, run the callee in its own `wash dev` on another port and point \
             the caller at it over loopback"
        );
    }
    Ok(())
}

/// Split the HTTP handler interface's `localRoute` config into the entries a
/// host would register and the ones it would refuse.
///
/// Empty entries are skipped rather than reported: a trailing comma is
/// punctuation, not a mistake worth warning about. Returns two empty vectors
/// when no handler interface declares the key at all.
fn partition_local_routes(host_interfaces: &[WitInterface]) -> (Vec<&str>, Vec<&str>) {
    let Some(declared) = host_interfaces
        .iter()
        .find(|iface| iface.is_incoming_http_handler())
        .and_then(|iface| iface.config.get("localRoute"))
    else {
        return (Vec::new(), Vec::new());
    };

    declared
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .partition(|entry| wash_runtime::host::http::parse_local_route(entry).is_some())
}

/// Resolve the workload and sidecar environments, with each dev secret's
/// placeholder in place of its value.
fn resolve_environments<'a>(
    config: &Config,
    dev_config: &'a DevConfig,
    project_dir: &Path,
    dev_secrets: &[secrets::Minted],
) -> anyhow::Result<(ResolvedWorkload, Vec<(&'a DevComponent, ResolvedWorkload)>)> {
    let mut workload = resolve_workload(config, project_dir, Some(project_dir))
        .context("failed to resolve workload-level configuration")?;
    secrets::deliver(dev_secrets, &mut workload.environment)?;
    let sidecars = resolve_sidecars(config, dev_config, project_dir, &workload)?;
    Ok((workload, sidecars))
}

fn resolve_sidecars<'a>(
    config: &Config,
    dev_config: &'a DevConfig,
    project_dir: &Path,
    base: &ResolvedWorkload,
) -> anyhow::Result<Vec<(&'a DevComponent, ResolvedWorkload)>> {
    dev_config
        .components
        .iter()
        .map(|component| {
            let resolved = resolve_component_workload(
                base,
                component,
                config,
                project_dir,
                Some(project_dir),
            )?;
            secrets::ensure_inherited(
                &dev_config.secrets,
                &base.environment,
                &resolved.environment,
                &component.name,
            )?;
            Ok((component, resolved))
        })
        .collect()
}

/// Load the component interfaces and sidecar and service bytes for the resolved workload.
async fn create_workload(
    host: &Host,
    dev_config: &DevConfig,
    bytes: Bytes,
    resolved_workload: &ResolvedWorkload,
    resolved_sidecars: Vec<(&DevComponent, ResolvedWorkload)>,
    oci_config: &OciConfig,
) -> anyhow::Result<Workload> {
    let dev_interfaces = host
        .intersect_interfaces(&bytes)
        .context("failed to extract component interfaces")?;

    let mut sidecars = Vec::with_capacity(resolved_sidecars.len());
    for (dev_component, workload) in resolved_sidecars {
        let name = &dev_component.name;
        let loaded = dev_component
            .source
            .to_source(&format!("dev.components['{name}']"))?
            .load(oci_config.clone())
            .await
            .with_context(|| format!("dev.components['{name}']"))?;
        let interfaces = host
            .intersect_interfaces(&loaded.bytes)
            .context("failed to extract component interfaces")?;
        sidecars.push(SidecarComponent {
            name: name.clone(),
            bytes: loaded.bytes,
            digest: loaded.digest,
            interfaces,
            workload,
            pool_size: dev_component.pool_size,
            max_invocations: dev_component.max_invocations,
            max_concurrency: dev_component.max_concurrency,
            reclaim_window_seconds: dev_component.reclaim_window_seconds,
            reclaim_min_instances: dev_component.reclaim_min_instances,
        });
    }

    // The configured service is only deployed as one when the dev component
    // isn't itself the service (`dev.service = false`); see `build_workload`.
    // When `dev.service` is true it is ignored, so there's no point fetching it
    // or folding its imports into the workload host interfaces.
    let configured_service = match dev_config.service_source()? {
        Some(source) if !dev_config.service => {
            let loaded = source
                .load(oci_config.clone())
                .await
                .context("failed to load the dev service component")?;
            let interfaces = host
                .intersect_interfaces(&loaded.bytes)
                .context("failed to extract service interfaces")?;
            Some(LoadedService {
                bytes: loaded.bytes,
                digest: loaded.digest,
                interfaces,
            })
        }
        _ => None,
    };

    Ok(build_workload(
        dev_config,
        bytes,
        dev_interfaces,
        sidecars,
        configured_service,
        resolved_workload,
    ))
}

/// Pure assembly of a [`Workload`] from already-loaded inputs.
///
/// This is the function `wash dev` actually uses to construct the workload
/// it ships to the host. `create_workload` is just I/O around it. Keeping
/// it pure lets the unit tests verify the real production codepath:
/// per-component LocalResources placement, sidecar handling, the service
/// vs component branch, volume wiring, and the wasi:config injection (via
/// [`build_workload_host_interfaces`]).
///
/// Workload values (`environment`, `config`, `allowed_hosts`) land on every
/// component and service: the dev component and any service carry the
/// workload-level values; each `dev.components` sidecar carries its own
/// pre-merged values from [`create_workload`]. Workload-level decisions
/// (notably the `wasi:config` interface injection) consider every
/// component's imports, including sidecars.
fn build_workload(
    dev_config: &crate::config::DevConfig,
    bytes: Bytes,
    dev_interfaces: HashSet<WitInterface>,
    sidecars: Vec<SidecarComponent>,
    configured_service: Option<LoadedService>,
    resolved_workload: &ResolvedWorkload,
) -> Workload {
    let mut volumes = Vec::<Volume>::new();
    let mut volume_mounts = Vec::<VolumeMount>::new();

    for cfg_volume in &dev_config.volumes {
        let name = uuid::Uuid::new_v4().to_string();
        volumes.push(Volume {
            name: name.clone(),
            volume_type: VolumeType::HostPath(HostPathVolume {
                local_path: cfg_volume.host_path.to_string_lossy().to_string(),
            }),
        });
        volume_mounts.push(VolumeMount {
            name,
            mount_path: cfg_volume.guest_path.to_string_lossy().to_string(),
            read_only: false,
        });
    }

    // dev component + sidecars + optional service file.
    let mut all_component_interfaces = Vec::with_capacity(2 + sidecars.len());
    all_component_interfaces.push(dev_interfaces);
    for s in &sidecars {
        all_component_interfaces.push(s.interfaces.clone());
    }
    if let Some(svc) = &configured_service {
        all_component_interfaces.push(svc.interfaces.clone());
    }

    let host_interfaces = build_workload_host_interfaces(
        dev_config.host_interfaces.clone(),
        &all_component_interfaces,
        &resolved_workload.config,
    );

    let local_resources_for = |w: &ResolvedWorkload| LocalResources {
        volume_mounts: volume_mounts.clone(),
        environment: w.environment.clone(),
        config: w.config.clone(),
        allowed_hosts: w.allowed_hosts.clone().into(),
        allowed_ip_name_lookups: w.allowed_ip_name_lookups.clone().into(),
        allowed_host_loopback_ports: w.allowed_host_loopback_ports.clone().into(),
        ..Default::default()
    };

    let mut service: Option<Service> = None;
    let mut components = Vec::new();
    if dev_config.service {
        service = Some(Service {
            bytes,
            digest: None,
            max_restarts: 0,
            ports: dev_config.service_ports.clone(),
            local_resources: local_resources_for(resolved_workload),
        })
    } else {
        components.push(Component {
            name: "wash-dev-component".to_string(),
            bytes,
            digest: None,
            local_resources: local_resources_for(resolved_workload),
            pool_size: UNSET_LIMIT,
            max_invocations: UNSET_LIMIT,
            max_concurrency: UNSET_LIMIT,
            reclaim_window_seconds: UNSET_LIMIT,
            reclaim_min_instances: UNSET_LIMIT,
        });

        if let Some(configured_service) = configured_service {
            service = Some(Service {
                bytes: configured_service.bytes,
                digest: configured_service.digest,
                max_restarts: 0,
                ports: dev_config.service_ports.clone(),
                local_resources: local_resources_for(resolved_workload),
            });
        }
    }

    for sidecar in sidecars {
        components.push(Component {
            name: sidecar.name,
            bytes: sidecar.bytes,
            digest: sidecar.digest,
            local_resources: local_resources_for(&sidecar.workload),
            // `Component` carries these as `sint32`, where a negative means
            // "not configured"; the runtime decodes them into an
            // `InstancePolicy`.
            pool_size: sidecar.pool_size.unwrap_or(UNSET_LIMIT),
            max_invocations: sidecar.max_invocations.unwrap_or(UNSET_LIMIT),
            max_concurrency: sidecar.max_concurrency.unwrap_or(UNSET_LIMIT),
            reclaim_window_seconds: sidecar.reclaim_window_seconds.unwrap_or(UNSET_LIMIT),
            reclaim_min_instances: sidecar.reclaim_min_instances.unwrap_or(UNSET_LIMIT),
        });
    }

    debug!("workload host interfaces: {:?}", host_interfaces);

    Workload {
        owner: None,
        plugin_secrets: Vec::new(),
        namespace: "default".to_string(),
        name: "dev".to_string(),
        annotations: HashMap::default(),
        components,
        host_interfaces,
        service,
        volumes,
    }
}

/// Merge per-component WIT interface sets into a workload-level
/// `host_interfaces` list, optionally injecting `workload.config` values into
/// the `wasi:config` entry.
///
/// The wasi:config entry is workload-scoped (one per workload, not per
/// component), so injection happens at most once even when multiple
/// components import wasi:config. They all read from the same map. When NO
/// component in the workload imports wasi:config the entry is not created at
/// all, to avoid dead state and to leave room for an explicit declaration in
/// `dev.host_interfaces`. When the user has already declared a wasi:config
/// entry in `dev.host_interfaces`, their values win on key conflicts.
///
/// `base` is the user's `dev.host_interfaces` (the explicit declarations);
/// `component_interfaces` is one set per component in the workload, in any
/// order; `workload_config` is the resolved `workload.config` map.
fn build_workload_host_interfaces(
    mut base: Vec<WitInterface>,
    component_interfaces: &[HashSet<WitInterface>],
    workload_config: &HashMap<String, String>,
) -> Vec<WitInterface> {
    let mut any_imports_wasi_config = false;
    let user_declared = base.len();
    for set in component_interfaces {
        for interface in set {
            if interface.namespace == "wasi" && interface.package == "config" {
                any_imports_wasi_config = true;
            }
            // Introspection yields one `WitInterface` per imported instance
            // (e.g. `wasmcloud:secrets/store` and `.../reveal` arrive
            // separately), so a match against an existing entry unions
            // interface names into it rather than dropping the new one.
            // Incompatible versions of a package are distinct interfaces and
            // keep their own entries.
            match base
                .iter_mut()
                .enumerate()
                .find(|(_, i)| i.same_package(interface) && i.name == interface.name)
            {
                Some((index, existing)) => {
                    existing
                        .interfaces
                        .extend(interface.interfaces.iter().cloned());
                    // A derived entry settles on the newest compatible version
                    // rather than whichever component was introspected first.
                    // A user's declared version is left as written.
                    if index >= user_declared
                        && let (Some(existing_version), Some(version)) =
                            (&mut existing.version, &interface.version)
                        && version > existing_version
                    {
                        *existing_version = version.clone();
                    }
                }
                None => base.push(interface.clone()),
            }
        }
    }

    if any_imports_wasi_config && !workload_config.is_empty() {
        match base
            .iter_mut()
            .find(|i| i.namespace == "wasi" && i.package == "config")
        {
            Some(existing) => {
                for (k, v) in workload_config {
                    existing.config.entry(k.clone()).or_insert_with(|| v.into());
                }
            }
            None => {
                base.push(WitInterface {
                    namespace: "wasi".into(),
                    package: "config".into(),
                    interfaces: Default::default(),
                    version: None,
                    config: workload_config.clone().into(),
                    name: None,
                });
            }
        }
    }

    base
}

/// Reload the component in the host, stopping the previous workload if needed
#[instrument(name = "reload_component", skip_all, fields(workload_id = ?workload_id))]
async fn reload_component(
    host: Arc<Host>,
    workload: &Workload,
    new_id: uuid::Uuid,
    workload_id: Option<String>,
) -> anyhow::Result<String> {
    if let Some(workload_id) = workload_id {
        host.workload_stop(WorkloadStopRequest { workload_id })
            .await?;
    }

    let response = host
        .workload_start(WorkloadStartRequest {
            workload_id: new_id.to_string(),
            workload: workload.to_owned(),
        })
        .await?;

    if response.workload_status.workload_state != WorkloadState::Running {
        bail!(
            "failed to reload component: {}",
            response.workload_status.message
        );
    }

    Ok(response.workload_status.workload_id)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used)]
mod lifecycle_tests {
    use super::*;
    use crate::config::{DevComponent, DevConfig};
    use wash_runtime::types::WorkloadStatusRequest;

    #[test]
    fn dev_egress_defaults_respect_configured_policies() {
        use wash_runtime::host::allowed_hosts::AllowedHost;

        let dir = tempfile::tempdir().unwrap();
        let wash_dir = dir.path().join(crate::cli::CONFIG_DIR_NAME);
        std::fs::create_dir(&wash_dir).unwrap();
        let global = dir.path().join("global.yaml");
        let local = wash_dir.join(crate::cli::CONFIG_FILE_NAME);
        let cases = [
            (None, None, vec![AllowedHost::Any]),
            (None, Some("workload: {}"), vec![AllowedHost::Any]),
            (
                None,
                Some("workload:\n  environment:\n    config: {LOG: debug}"),
                vec![AllowedHost::Any],
            ),
            (None, Some("workload:\n  allowedHosts: []"), vec![]),
            (
                None,
                Some("workload:\n  allowedHosts: ['api.example.com']"),
                vec!["api.example.com".parse().unwrap()],
            ),
            (
                Some("workload:\n  allowedHosts: []"),
                Some("workload: {}"),
                vec![],
            ),
            (
                Some("workload:\n  allowedHosts: ['*']"),
                Some("workload:\n  allowedHosts: []"),
                vec![],
            ),
        ];
        for (global_yaml, local_yaml, expected) in cases {
            for (path, yaml) in [(&global, global_yaml), (&local, local_yaml)] {
                if let Some(yaml) = yaml {
                    std::fs::write(path, yaml).unwrap();
                } else if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
            let config = load_config_with_defaults::<Config>(
                &global,
                Some(dir.path()),
                None,
                dev_config_defaults(),
            )
            .unwrap();
            let resolved = resolve_workload(&config, dir.path(), None).unwrap();
            assert_eq!(
                resolved.allowed_hosts, expected,
                "{global_yaml:?}, {local_yaml:?}"
            );
            assert!(resolved.allowed_ip_name_lookups.is_empty());
            assert!(resolved.allowed_host_loopback_ports.is_empty());
            let saved = serde_saphyr::to_string(&config).unwrap();
            let reloaded: Config = serde_saphyr::from_str(&saved).unwrap();
            assert_eq!(
                resolve_workload(&reloaded, dir.path(), None).unwrap(),
                resolved
            );
        }
    }

    #[test]
    fn an_environment_that_replaces_a_placeholder_is_refused() -> anyhow::Result<()> {
        use std::io::Write as _;
        let dir = tempfile::tempdir()?;
        let mut token = tempfile::NamedTempFile::new_in(dir.path())?;
        token.write_all(b"synthetic-credential")?;
        for (section, expected) in [
            (
                "workload:\n  environment: {configFrom: [shared]}",
                "workload.environment",
            ),
            (
                "  components:\n    - name: sidecar\n      file: missing.wasm\n      environment: {configFrom: [shared]}",
                "dev.components['sidecar'].environment",
            ),
        ] {
            let yaml = format!(
                "configs:\n  shared:\n    inline: {{TOKEN: overridden}}\ndev:\n  secrets:\n    - env: TOKEN\n      fromFile: {}\n      destinations: [api.example.com]\n{section}\n",
                token.path().file_name().unwrap().to_string_lossy()
            );
            let config: Config = serde_saphyr::from_str(&yaml)?;
            let dev = config.dev();
            let minted = secrets::mint(&dev.secrets, dir.path())?;
            let err = resolve_environments(&config, &dev, dir.path(), &minted).unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{err:#}");
        }
        Ok(())
    }

    fn component() -> Bytes {
        // Empty component with no imports or exports.
        Bytes::from_static(b"\0asm\x0d\0\x01\0")
    }

    fn host() -> Host {
        Host::builder()
            .with_engine(
                Engine::builder()
                    .with_pooling_allocator(false)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn loads_sidecars_and_service_with_resolved_resources() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("component.wasm");
        std::fs::write(&path, component())?;
        let config = Config {
            dev: Some(DevConfig {
                service_file: Some(path.clone()),
                components: vec![DevComponent {
                    config: HashMap::from([("shared".into(), "sidecar".into())]),
                    pool_size: Some(2),
                    max_invocations: Some(3),
                    max_concurrency: Some(4),
                    reclaim_window_seconds: Some(5),
                    reclaim_min_instances: Some(1),
                    ..DevComponent::new("sidecar", path)
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved = ResolvedWorkload {
            environment: HashMap::from([("APP".into(), "development".into())]),
            config: HashMap::from([("shared".into(), "workload".into())]),
            ..Default::default()
        };
        let dev = config.dev();
        let sidecars = resolve_sidecars(&config, &dev, dir.path(), &resolved)?;
        let workload = create_workload(
            &host(),
            &dev,
            component(),
            &resolved,
            sidecars,
            &OciConfig::new_with_cache(dir.path().join("cache")),
        )
        .await?;
        let mut components = workload.components.iter();
        let main = components.next().unwrap();
        let sidecar = components.next().unwrap();
        assert!(components.next().is_none());
        assert_eq!(main.local_resources.config, resolved.config);
        assert_eq!(sidecar.name, "sidecar");
        assert_eq!(sidecar.bytes, component());
        assert!(sidecar.digest.is_some());
        assert_eq!(sidecar.local_resources.environment, resolved.environment);
        assert_eq!(
            sidecar.local_resources.config.get("shared").unwrap(),
            "sidecar"
        );
        assert_eq!(
            (
                sidecar.pool_size,
                sidecar.max_invocations,
                sidecar.max_concurrency
            ),
            (2, 3, 4)
        );
        assert_eq!(
            (
                sidecar.reclaim_window_seconds,
                sidecar.reclaim_min_instances
            ),
            (5, 1)
        );
        let service = workload.service.unwrap();
        assert_eq!(service.bytes, component());
        assert!(service.digest.is_some());
        assert_eq!(service.local_resources.config, resolved.config);
        Ok(())
    }

    #[tokio::test]
    async fn dev_service_does_not_fetch_the_configured_service() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            dev: Some(DevConfig {
                service: true,
                service_file: Some(dir.path().join("missing.wasm")),
                ..Default::default()
            }),
            ..Default::default()
        };
        let workload = create_workload(
            &host(),
            &config.dev(),
            component(),
            &ResolvedWorkload::default(),
            vec![],
            &OciConfig::new_with_cache(dir.path().join("cache")),
        )
        .await?;
        assert!(workload.components.is_empty());
        assert_eq!(workload.service.unwrap().bytes, component());
        Ok(())
    }

    #[tokio::test]
    async fn loading_errors_identify_the_failing_component() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let host = host();
        let oci = OciConfig::new_with_cache(dir.path().join("cache"));
        for (dev, bytes, expected) in [
            (
                DevConfig::default(),
                Bytes::from_static(b"invalid wasm"),
                "failed to extract component interfaces",
            ),
            (
                DevConfig {
                    components: vec![DevComponent::new(
                        "missing-sidecar",
                        dir.path().join("missing.wasm"),
                    )],
                    ..Default::default()
                },
                component(),
                "dev.components['missing-sidecar']",
            ),
            (
                DevConfig {
                    service_file: Some(dir.path().join("missing-service.wasm")),
                    ..Default::default()
                },
                component(),
                "failed to load the dev service component",
            ),
        ] {
            let config = Config {
                dev: Some(dev),
                ..Default::default()
            };
            let dev = config.dev();
            let base = ResolvedWorkload::default();
            let sidecars = resolve_sidecars(&config, &dev, dir.path(), &base)?;
            let error = create_workload(&host, &dev, bytes, &base, sidecars, &oci)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn reload_replaces_the_previous_workload() -> anyhow::Result<()> {
        let host = host().start().await?;
        let workload = build_workload(
            &DevConfig::default(),
            component(),
            HashSet::new(),
            vec![],
            None,
            &ResolvedWorkload::default(),
        );
        let first =
            reload_component(Arc::clone(&host), &workload, uuid::Uuid::new_v4(), None).await?;
        let second = reload_component(
            Arc::clone(&host),
            &workload,
            uuid::Uuid::new_v4(),
            Some(first.clone()),
        )
        .await?;
        assert_ne!(first, second);
        let old = host
            .workload_status(WorkloadStatusRequest { workload_id: first })
            .await?;
        assert_eq!(old.workload_status.workload_state, WorkloadState::NotFound);
        let current = host
            .workload_status(WorkloadStatusRequest {
                workload_id: second,
            })
            .await?;
        assert_eq!(
            current.workload_status.workload_state,
            WorkloadState::Running
        );
        host.stop().await
    }

    #[tokio::test]
    async fn reload_reports_a_failed_workload() -> anyhow::Result<()> {
        let host = host().start().await?;
        let workload = build_workload(
            &DevConfig::default(),
            Bytes::from_static(b"invalid wasm"),
            HashSet::new(),
            vec![],
            None,
            &ResolvedWorkload::default(),
        );
        let error = reload_component(Arc::clone(&host), &workload, uuid::Uuid::new_v4(), None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("failed to reload component"),
            "{error:#}"
        );
        host.stop().await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::config::{DevComponent, DevConfig, DevVolume};
    use std::path::PathBuf;

    #[test]
    fn dev_enables_only_the_host_side_of_loopback_access() {
        let policy = dev_socket_policy(&DevConfig::default().connection_quotas().unwrap());
        assert!(policy.host_loopback_enabled);
        assert!(policy.host_loopback.is_empty());
        assert!(
            policy.quotas.is_some(),
            "a dev session's sockets draw on its one connection registry"
        );
    }

    fn iface(namespace: &str, package: &str) -> WitInterface {
        WitInterface {
            namespace: namespace.into(),
            package: package.into(),
            ..Default::default()
        }
    }

    fn iface_with_config(namespace: &str, package: &str, kvs: &[(&str, &str)]) -> WitInterface {
        let mut i = iface(namespace, package);
        for (k, v) in kvs {
            i.config.insert(*k, *v);
        }
        i
    }

    /// A `wasi:http` handler interface carrying the given config, the shape
    /// `partition_local_routes` looks for.
    fn http_handler_with_config(kvs: &[(&str, &str)]) -> WitInterface {
        let mut i = iface_with_config("wasi", "http", kvs);
        i.interfaces.insert("incoming-handler".to_string());
        i
    }

    /// Both `localRoute` forms survive, and empty entries left by punctuation
    /// are dropped rather than reported as mistakes.
    #[test]
    fn local_routes_partition_keeps_both_valid_forms() {
        let ifaces = vec![http_handler_with_config(&[(
            "localRoute",
            "svc.internal, api.internal/v1 ,",
        )])];
        let (valid, invalid) = partition_local_routes(&ifaces);
        assert_eq!(valid, vec!["svc.internal", "api.internal/v1"]);
        assert!(
            invalid.is_empty(),
            "unexpected invalid entries: {invalid:?}"
        );
    }

    /// The entries a host would refuse are the ones `wash dev` refuses too.
    #[test]
    fn local_routes_partition_reports_entries_a_host_would_refuse() {
        let ifaces = vec![http_handler_with_config(&[(
            "localRoute",
            "http://svc.internal/x, svc.internal:8080, /hello, bad_host/hello, ok.internal",
        )])];
        let (valid, invalid) = partition_local_routes(&ifaces);
        assert_eq!(valid, vec!["ok.internal"]);
        assert_eq!(
            invalid,
            vec![
                "http://svc.internal/x",
                "svc.internal:8080",
                "/hello",
                "bad_host/hello"
            ]
        );
    }

    /// No handler interface, or one without the key, is the overwhelmingly
    /// common case — it must stay silent.
    #[test]
    fn local_routes_partition_is_empty_without_the_key() {
        assert_eq!(partition_local_routes(&[]), (vec![], vec![]));

        let no_key = vec![http_handler_with_config(&[("host", "svc.example.com")])];
        assert_eq!(partition_local_routes(&no_key), (vec![], vec![]));

        // `localRoute` on a non-HTTP interface is not a handler declaration.
        let wrong_iface = vec![iface_with_config(
            "wasi",
            "keyvalue",
            &[("localRoute", "svc.internal")],
        )];
        assert_eq!(partition_local_routes(&wrong_iface), (vec![], vec![]));
    }

    /// The example's own callee config, so the check is exercised against a
    /// string the docs tell people to write.
    #[test]
    fn the_shipped_example_local_route_parses() {
        let ifaces = vec![http_handler_with_config(&[
            ("host", "functiona.example.com"),
            ("localRoute", "functiona.internal/hello"),
        ])];
        let (valid, invalid) = partition_local_routes(&ifaces);
        assert_eq!(valid, vec!["functiona.internal/hello"]);
        assert!(invalid.is_empty());
    }

    /// Like `iface`, but with one named interface set — introspection yields
    /// one `WitInterface` per imported instance, so e.g.
    /// `wasmcloud:secrets/store` and `.../reveal` arrive as two separate
    /// values with the same namespace:package, each naming only its own
    /// interface.
    fn iface_named(namespace: &str, package: &str, interface: &str) -> WitInterface {
        let mut i = iface(namespace, package);
        i.interfaces.insert(interface.into());
        i
    }

    fn find_iface<'a>(
        list: &'a [WitInterface],
        namespace: &str,
        package: &str,
    ) -> Option<&'a WitInterface> {
        list.iter()
            .find(|i| i.namespace == namespace && i.package == package)
    }

    /// Cheap stand-in for "real wasm bytes". `build_workload` never inspects
    /// the bytes; it just threads them into the Component/Service struct.
    fn fake_bytes(tag: &str) -> Bytes {
        Bytes::from(tag.as_bytes().to_vec())
    }

    fn dev_component_named(name: &str) -> DevComponent {
        DevComponent::new(name, format!("/dev/null/{name}.wasm"))
    }

    /// A sidecar input with the given pre-merged workload values, as
    /// `create_workload` would produce it.
    fn loaded_sidecar(name: &str, workload: ResolvedWorkload) -> SidecarComponent {
        SidecarComponent {
            name: name.into(),
            bytes: fake_bytes(name),
            digest: None,
            interfaces: HashSet::new(),
            workload,
            pool_size: None,
            max_invocations: None,
            max_concurrency: None,
            reclaim_window_seconds: None,
            reclaim_min_instances: None,
        }
    }

    /// Find a component by name in a built Workload.
    fn find_component<'a>(workload: &'a Workload, name: &str) -> Option<&'a Component> {
        workload.components.iter().find(|c| c.name == name)
    }

    #[test]
    fn build_workload_lands_workload_values_on_every_component() {
        // Workload values (environment / config / allowed_hosts) are
        // workload-wide: the dev component and every sidecar receive them.
        // A sidecar without overrides carries the workload values unchanged.
        let resolved = ResolvedWorkload {
            environment: HashMap::from([("LOG".into(), "debug".into())]),
            config: HashMap::from([("flag".into(), "on".into())]),
            allowed_hosts: vec!["https://api.example.com".parse().unwrap()],
            allowed_ip_name_lookups: vec!["*".parse().unwrap()],
            allowed_host_loopback_ports: vec![],
        };
        let dev_cfg = DevConfig {
            components: vec![dev_component_named("sidecar-a")],
            ..Default::default()
        };
        let sidecars = vec![loaded_sidecar("sidecar-a", resolved.clone())];

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            sidecars,
            None,
            &resolved,
        );

        let dev = find_component(&workload, "wash-dev-component").unwrap();
        assert_eq!(dev.local_resources.environment.get("LOG").unwrap(), "debug");
        assert_eq!(dev.local_resources.config.get("flag").unwrap(), "on");
        assert_eq!(
            &dev.local_resources.allowed_hosts[..],
            &["https://api.example.com".parse().unwrap()]
        );
        assert_eq!(
            &dev.local_resources.allowed_ip_name_lookups[..],
            &["*".parse().unwrap()]
        );

        let sidecar = find_component(&workload, "sidecar-a").unwrap();
        assert_eq!(
            sidecar.local_resources.environment.get("LOG").unwrap(),
            "debug"
        );
        assert_eq!(sidecar.local_resources.config.get("flag").unwrap(), "on");
        assert_eq!(
            &sidecar.local_resources.allowed_hosts[..],
            &["https://api.example.com".parse().unwrap()]
        );
    }

    /// The warm-instance limits on a `dev.components` entry must reach the
    /// workload component; the runtime reads them to decide whether to keep
    /// instances warm and when to give them back. A sidecar that sets none
    /// stays at `-1` (unset), which the runtime reads as "no pooling".
    #[test]
    fn build_workload_carries_warm_instance_limits() {
        let resolved = ResolvedWorkload::default();
        let dev_cfg = DevConfig {
            components: vec![
                dev_component_named("pooled"),
                dev_component_named("unpooled"),
            ],
            ..Default::default()
        };
        let mut pooled = loaded_sidecar("pooled", resolved.clone());
        pooled.pool_size = Some(4);
        pooled.max_invocations = Some(100);
        pooled.reclaim_window_seconds = Some(30);
        pooled.reclaim_min_instances = Some(1);
        let sidecars = vec![pooled, loaded_sidecar("unpooled", resolved.clone())];

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            sidecars,
            None,
            &resolved,
        );

        let pooled = find_component(&workload, "pooled").unwrap();
        assert_eq!(pooled.pool_size, 4);
        assert_eq!(pooled.max_invocations, 100);
        assert_eq!(pooled.reclaim_window_seconds, 30);
        assert_eq!(pooled.reclaim_min_instances, 1);

        let unpooled = find_component(&workload, "unpooled").unwrap();
        assert_eq!(unpooled.pool_size, UNSET_LIMIT);
        assert_eq!(unpooled.max_invocations, UNSET_LIMIT);
        assert_eq!(unpooled.reclaim_window_seconds, UNSET_LIMIT);
        assert_eq!(unpooled.reclaim_min_instances, UNSET_LIMIT);
    }

    /// The digest `create_workload` resolved when loading a sidecar's bytes
    /// must reach the sidecar's `Component`, or it can never share the
    /// engine's compiled-component cache with another workload using the
    /// same source.
    #[test]
    fn build_workload_sidecar_carries_its_resolved_digest() {
        let resolved = ResolvedWorkload::default();
        let dev_cfg = DevConfig {
            components: vec![dev_component_named("sidecar-a")],
            ..Default::default()
        };
        let mut sidecar = loaded_sidecar("sidecar-a", resolved.clone());
        sidecar.digest = Some("sha256:sidecar-digest".to_string());

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            vec![sidecar],
            None,
            &resolved,
        );

        let sidecar = find_component(&workload, "sidecar-a").unwrap();
        assert_eq!(sidecar.digest.as_deref(), Some("sha256:sidecar-digest"));
    }

    /// The config keys are camelCase on the wire and optional, so a component
    /// entry that omits them round-trips as "unset" rather than zero.
    #[test]
    fn dev_component_warm_instance_limits_deserialize() {
        let with: DevComponent = serde_saphyr::from_str(
            "name: pooled\nfile: pooled.wasm\npoolSize: 8\nmaxInvocations: 50\n\
             reclaimWindowSeconds: 60\nreclaimMinInstances: 2",
        )
        .unwrap();
        assert_eq!(with.pool_size, Some(8));
        assert_eq!(with.max_invocations, Some(50));
        assert_eq!(with.reclaim_window_seconds, Some(60));
        assert_eq!(with.reclaim_min_instances, Some(2));

        let without: DevComponent =
            serde_saphyr::from_str("name: plain\nfile: plain.wasm").unwrap();
        assert_eq!(without.pool_size, None);
        assert_eq!(without.max_invocations, None);
        assert_eq!(without.reclaim_window_seconds, None);
        assert_eq!(without.reclaim_min_instances, None);
    }

    #[test]
    fn build_workload_sidecar_carries_its_own_merged_values() {
        // A sidecar's pre-merged per-component values land on that sidecar's
        // LocalResources; the dev component keeps the workload-level values.
        let resolved = ResolvedWorkload {
            environment: HashMap::from([("LOG".into(), "debug".into())]),
            allowed_hosts: vec![wash_runtime::host::allowed_hosts::AllowedHost::Any],
            ..Default::default()
        };
        let sidecar_resolved = ResolvedWorkload {
            environment: HashMap::from([
                ("LOG".into(), "trace".into()),
                ("SIDECAR_ONLY".into(), "1".into()),
            ]),
            config: HashMap::from([("flag".into(), "on".into())]),
            allowed_hosts: vec!["https://api.example.com".parse().unwrap()],
            allowed_ip_name_lookups: vec![],
            allowed_host_loopback_ports: vec![],
        };
        let dev_cfg = DevConfig {
            components: vec![dev_component_named("sidecar-a")],
            ..Default::default()
        };
        let sidecars = vec![loaded_sidecar("sidecar-a", sidecar_resolved)];

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            sidecars,
            None,
            &resolved,
        );

        let dev = find_component(&workload, "wash-dev-component").unwrap();
        assert_eq!(dev.local_resources.environment.get("LOG").unwrap(), "debug");
        assert!(!dev.local_resources.environment.contains_key("SIDECAR_ONLY"));
        assert!(dev.local_resources.config.is_empty());

        let sidecar = find_component(&workload, "sidecar-a").unwrap();
        assert_eq!(
            sidecar.local_resources.environment.get("LOG").unwrap(),
            "trace"
        );
        assert_eq!(
            sidecar
                .local_resources
                .environment
                .get("SIDECAR_ONLY")
                .unwrap(),
            "1"
        );
        assert_eq!(sidecar.local_resources.config.get("flag").unwrap(), "on");
        assert_eq!(
            &sidecar.local_resources.allowed_hosts[..],
            &["https://api.example.com".parse().unwrap()]
        );
    }

    #[test]
    fn build_workload_service_mode_lands_workload_values_on_service() {
        // When dev.service = true the dev bytes become the workload's
        // Service, and the workload values land there instead of on a
        // component.
        let resolved = ResolvedWorkload {
            environment: HashMap::from([("LOG".into(), "trace".into())]),
            ..Default::default()
        };
        let dev_cfg = DevConfig {
            service: true,
            ..Default::default()
        };

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            Vec::new(),
            None,
            &resolved,
        );

        let svc = workload
            .service
            .as_ref()
            .expect("service mode should produce a Service");
        assert_eq!(svc.local_resources.environment.get("LOG").unwrap(), "trace");
        // No "wash-dev-component" Component when running as service.
        assert!(find_component(&workload, "wash-dev-component").is_none());
    }

    #[test]
    fn build_workload_service_file_sidecar_gets_workload_values() {
        // dev.service = false plus a configured service source (file or image)
        // loads a sidecar service alongside the dev component. Workload values
        // are workload-wide, so the sidecar service receives them too.
        let resolved = ResolvedWorkload {
            environment: HashMap::from([("LOG".into(), "info".into())]),
            ..Default::default()
        };
        let dev_cfg = DevConfig::default();

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            Vec::new(),
            Some(LoadedService {
                bytes: fake_bytes("svc-sidecar"),
                digest: Some("sha256:svc-sidecar-digest".to_string()),
                interfaces: HashSet::new(),
            }),
            &resolved,
        );

        let svc = workload
            .service
            .as_ref()
            .expect("service_file should produce a Service");
        assert_eq!(svc.local_resources.environment.get("LOG").unwrap(), "info");
        // The digest resolved when loading the service's bytes must reach
        // the Service, or it can never share the engine's compiled-component
        // cache with another workload using the same source.
        assert_eq!(svc.digest.as_deref(), Some("sha256:svc-sidecar-digest"));
        let dev = find_component(&workload, "wash-dev-component").unwrap();
        assert_eq!(dev.local_resources.environment.get("LOG").unwrap(), "info");
    }

    #[test]
    fn build_workload_volumes_mount_into_every_component_and_service() {
        // dev.volumes get mounted into every Component and the Service, with
        // matching VolumeMount entries pointing at the workload-level Volume.
        let dev_cfg = DevConfig {
            volumes: vec![DevVolume {
                host_path: PathBuf::from("/host"),
                guest_path: PathBuf::from("/guest"),
            }],
            components: vec![dev_component_named("sidecar")],
            ..Default::default()
        };
        let sidecars = vec![loaded_sidecar("sidecar", ResolvedWorkload::default())];

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            sidecars,
            Some(LoadedService {
                bytes: fake_bytes("svc"),
                digest: None,
                interfaces: HashSet::new(),
            }),
            &ResolvedWorkload::default(),
        );

        assert_eq!(workload.volumes.len(), 1);
        let volume_name = &workload.volumes[0].name;

        for c in &workload.components {
            assert_eq!(
                c.local_resources.volume_mounts.len(),
                1,
                "component {} missing mount",
                c.name
            );
            assert_eq!(&c.local_resources.volume_mounts[0].name, volume_name);
            assert_eq!(c.local_resources.volume_mounts[0].mount_path, "/guest");
        }
        let svc = workload.service.unwrap();
        assert_eq!(svc.local_resources.volume_mounts.len(), 1);
        assert_eq!(&svc.local_resources.volume_mounts[0].name, volume_name);
    }

    #[test]
    fn build_workload_sidecar_only_wasi_config_importer_triggers_injection() {
        // The dev component imports nothing wasi:config-related; a sidecar
        // does. End-to-end: the workload's host_interfaces should contain
        // a wasi:config entry populated with workload.config.
        let resolved = ResolvedWorkload {
            config: HashMap::from([("KEY".into(), "value".into())]),
            ..Default::default()
        };
        let dev_cfg = DevConfig {
            components: vec![dev_component_named("sidecar")],
            ..Default::default()
        };
        let sidecars = vec![SidecarComponent {
            name: "sidecar".into(),
            bytes: fake_bytes("sidecar"),
            digest: None,
            interfaces: HashSet::from([iface("wasi", "config")]),
            workload: ResolvedWorkload::default(),
            pool_size: None,
            max_invocations: None,
            max_concurrency: None,
            reclaim_window_seconds: None,
            reclaim_min_instances: None,
        }];

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::from([iface("wasi", "http")]),
            sidecars,
            None,
            &resolved,
        );

        let entry = find_iface(&workload.host_interfaces, "wasi", "config")
            .expect("sidecar import should have triggered wasi:config injection");
        assert_eq!(entry.config.get("KEY").unwrap(), "value");
    }

    #[test]
    fn build_workload_service_file_interfaces_reach_host_interfaces() {
        // Regression for #5351: a configured service that imports a plugin
        // interface (e.g. wasi:keyvalue) must have that interface folded into
        // the workload's host_interfaces so the plugin binds to the service.
        // Here neither the dev component nor any sidecar imports it, so the
        // interface can only reach host_interfaces via the service.
        let dev_cfg = DevConfig::default();

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            Vec::new(),
            Some(LoadedService {
                bytes: fake_bytes("svc"),
                digest: None,
                interfaces: HashSet::from([iface("wasi", "keyvalue")]),
            }),
            &ResolvedWorkload::default(),
        );

        assert!(
            find_iface(&workload.host_interfaces, "wasi", "keyvalue").is_some(),
            "service file import should appear in host_interfaces"
        );
    }

    #[test]
    fn build_workload_assembles_components_in_dev_then_sidecar_order() {
        // Sanity: the dev component is component[0]; sidecars follow in
        // dev_config.components order. Some downstream wiring depends on
        // the dev component being identifiable as "wash-dev-component" but
        // it's worth pinning the order too.
        let dev_cfg = DevConfig {
            components: vec![
                dev_component_named("first-sidecar"),
                dev_component_named("second-sidecar"),
            ],
            ..Default::default()
        };
        let sidecars = vec![
            loaded_sidecar("first-sidecar", ResolvedWorkload::default()),
            loaded_sidecar("second-sidecar", ResolvedWorkload::default()),
        ];

        let workload = build_workload(
            &dev_cfg,
            fake_bytes("dev"),
            HashSet::new(),
            sidecars,
            None,
            &ResolvedWorkload::default(),
        );

        let names: Vec<_> = workload
            .components
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["wash-dev-component", "first-sidecar", "second-sidecar"]
        );
    }

    // ---------------------------------------------------------------------
    // Tests for `build_workload_host_interfaces`.
    // These cover edge cases of the merge/inject logic in isolation; the
    // build_workload tests above prove the helper is actually invoked.
    // ---------------------------------------------------------------------

    #[test]
    fn multi_component_workload_shares_one_wasi_config_entry() {
        // Two components both import wasi:config. The workload-level
        // host_interfaces list should contain exactly one wasi:config entry,
        // populated from workload.config — both components bind the same map.
        let comp_a = HashSet::from([iface("wasi", "config"), iface("wasi", "http")]);
        let comp_b = HashSet::from([iface("wasi", "config"), iface("wasi", "logging")]);
        let workload_cfg = HashMap::from([
            ("feature.flags".into(), "v2,beta".into()),
            ("LOG_LEVEL".into(), "debug".into()),
        ]);

        let result = build_workload_host_interfaces(Vec::new(), &[comp_a, comp_b], &workload_cfg);

        let wasi_config: Vec<_> = result
            .iter()
            .filter(|i| i.namespace == "wasi" && i.package == "config")
            .collect();
        assert_eq!(
            wasi_config.len(),
            1,
            "expected a single wasi:config entry shared across both components, got {}",
            wasi_config.len()
        );
        assert_eq!(
            wasi_config[0].config.get("feature.flags").unwrap(),
            "v2,beta"
        );
        assert_eq!(wasi_config[0].config.get("LOG_LEVEL").unwrap(), "debug");

        // The other interfaces from each component should also appear.
        assert!(find_iface(&result, "wasi", "http").is_some());
        assert!(find_iface(&result, "wasi", "logging").is_some());
    }

    #[test]
    fn multi_component_workload_only_one_imports_wasi_config() {
        // Only the second component imports wasi:config. The injection
        // should still happen — workload.config is workload-scoped, so a
        // sidecar-only importer is enough to surface it. The non-importing
        // component is unaffected.
        let comp_no_config = HashSet::from([iface("wasi", "http"), iface("wasi", "cli")]);
        let comp_with_config = HashSet::from([iface("wasi", "config"), iface("wasi", "logging")]);
        let workload_cfg = HashMap::from([("KEY".into(), "value".into())]);

        let result = build_workload_host_interfaces(
            Vec::new(),
            &[comp_no_config, comp_with_config],
            &workload_cfg,
        );

        let wasi_config = find_iface(&result, "wasi", "config")
            .expect("wasi:config entry should be present because one component imports it");
        assert_eq!(wasi_config.config.get("KEY").unwrap(), "value");

        // Non-importer's interfaces are still merged in.
        assert!(find_iface(&result, "wasi", "http").is_some());
        assert!(find_iface(&result, "wasi", "cli").is_some());
    }

    #[test]
    fn no_component_imports_wasi_config_means_no_injection() {
        // Even with non-empty workload.config, if no component imports
        // wasi:config we don't add a dead entry — leaves room for a future
        // explicit declaration without surprise overrides.
        let comp = HashSet::from([iface("wasi", "http")]);
        let workload_cfg = HashMap::from([("KEY".into(), "value".into())]);

        let result = build_workload_host_interfaces(Vec::new(), &[comp], &workload_cfg);

        assert!(find_iface(&result, "wasi", "config").is_none());
    }

    #[test]
    fn empty_workload_config_means_no_injection_even_when_imported() {
        // The component imports wasi:config so the entry gets merged in
        // either way. The injection contract is that no *workload* values
        // are added — verify the entry's config map stays empty.
        let comp = HashSet::from([iface("wasi", "config")]);
        let result = build_workload_host_interfaces(Vec::new(), &[comp], &HashMap::new());
        let entry = find_iface(&result, "wasi", "config").unwrap();
        assert!(
            entry.config.is_empty(),
            "no workload.config means no injected values"
        );
    }

    #[test]
    fn explicit_dev_host_interfaces_wasi_config_wins_on_conflicts() {
        // User declared wasi:config in dev.host_interfaces with their own
        // values for some keys. Workload.config fills in missing keys but
        // does not overwrite user-declared ones.
        let user_declared = iface_with_config(
            "wasi",
            "config",
            &[("LOG_LEVEL", "user_value"), ("USER_ONLY", "yes")],
        );
        let comp = HashSet::from([iface("wasi", "config")]);
        let workload_cfg = HashMap::from([
            ("LOG_LEVEL".into(), "workload_value".into()),
            ("WORKLOAD_ONLY".into(), "yes".into()),
        ]);

        let result = build_workload_host_interfaces(vec![user_declared], &[comp], &workload_cfg);

        let entry = find_iface(&result, "wasi", "config").unwrap();
        assert_eq!(
            entry.config.get("LOG_LEVEL").unwrap(),
            "user_value",
            "explicit dev.host_interfaces declaration must win on conflict"
        );
        assert_eq!(entry.config.get("USER_ONLY").unwrap(), "yes");
        assert_eq!(
            entry.config.get("WORKLOAD_ONLY").unwrap(),
            "yes",
            "workload.config keys not in user declaration must fill in"
        );
    }

    #[test]
    fn user_declared_wasi_config_untouched_when_no_component_imports_it() {
        // User declared wasi:config in dev.host_interfaces with their own
        // values, but nothing in the workload imports wasi:config. The
        // injection branch is gated on at least one importer, so the user's
        // entry must pass through unmodified. The workload.config doesn't
        // sneak values in via a non-importer.
        let user_declared = iface_with_config("wasi", "config", &[("USER_KEY", "user_value")]);
        let comp = HashSet::from([iface("wasi", "http")]);
        let workload_cfg = HashMap::from([("WORKLOAD_KEY".into(), "workload_value".into())]);

        let result = build_workload_host_interfaces(vec![user_declared], &[comp], &workload_cfg);

        let entry = find_iface(&result, "wasi", "config").unwrap();
        assert_eq!(
            entry.config.len(),
            1,
            "no workload values should have been merged in"
        );
        assert_eq!(entry.config.get("USER_KEY").unwrap(), "user_value");
        assert!(!entry.config.contains_key("WORKLOAD_KEY"));
    }

    #[test]
    fn merging_does_not_duplicate_interfaces() {
        // Two components import the same wasi:http; only one entry should
        // appear. Important when checking shared config as duplicates would
        // confuse plugin binding.
        let comp_a = HashSet::from([iface("wasi", "http")]);
        let comp_b = HashSet::from([iface("wasi", "http"), iface("wasi", "logging")]);
        let result = build_workload_host_interfaces(Vec::new(), &[comp_a, comp_b], &HashMap::new());

        let http_count = result
            .iter()
            .filter(|i| i.namespace == "wasi" && i.package == "http")
            .count();
        assert_eq!(http_count, 1);
    }

    #[test]
    fn distinct_interfaces_of_the_same_package_are_unioned_not_dropped() {
        // A single component importing `wasmcloud:secrets/store` and
        // `.../reveal` introspects as two separate WitInterface values
        // (same namespace:package, each naming only its own interface) —
        // both must survive into one merged entry. Regression test: the
        // namespace:package dedup used to treat "an entry already exists"
        // as "nothing more to do", silently dropping whichever of the two
        // didn't win the (HashSet-ordered) race to arrive first — a
        // component plugin then failed to instantiate because the host only
        // wired a shim for the interface that survived.
        let comp = HashSet::from([
            iface_named("wasmcloud", "secrets", "store"),
            iface_named("wasmcloud", "secrets", "reveal"),
        ]);
        let result = build_workload_host_interfaces(Vec::new(), &[comp], &HashMap::new());

        let secrets: Vec<_> = result
            .iter()
            .filter(|i| i.namespace == "wasmcloud" && i.package == "secrets")
            .collect();
        assert_eq!(
            secrets.len(),
            1,
            "store and reveal must merge into one wasmcloud:secrets entry, got {}",
            secrets.len()
        );
        assert!(
            secrets[0].interfaces.contains("store") && secrets[0].interfaces.contains("reveal"),
            "merged entry must carry both interface names, got {:?}",
            secrets[0].interfaces
        );
    }

    #[test]
    fn a_labeled_import_keeps_its_own_entry() {
        // A labeled `wasmcloud:secrets/secret` import shares its package with
        // the unlabeled `store`/`reveal`, but the plugin links it under its
        // label, so folding it into the unlabeled entry loses the import.
        let mut labeled = iface_named("wasmcloud", "secrets", "secret");
        labeled.name = Some("upstream-password".into());
        let comp = HashSet::from([
            iface_named("wasmcloud", "secrets", "store"),
            iface_named("wasmcloud", "secrets", "reveal"),
            labeled,
        ]);
        let result = build_workload_host_interfaces(Vec::new(), &[comp], &HashMap::new());

        let secrets: Vec<_> = result
            .iter()
            .filter(|i| i.namespace == "wasmcloud" && i.package == "secrets")
            .collect();
        let labels: Vec<_> = secrets.iter().map(|i| i.name.as_deref()).collect();
        assert_eq!(
            secrets.len(),
            2,
            "expected two entries, got labels {labels:?}"
        );
        let labeled = secrets
            .iter()
            .find(|i| i.name.as_deref() == Some("upstream-password"))
            .expect("the labeled entry survives");
        assert_eq!(labeled.interfaces, HashSet::from(["secret".to_string()]));
        let unlabeled = secrets.iter().find(|i| i.name.is_none()).unwrap();
        assert!(!unlabeled.interfaces.contains("secret"));
    }

    fn versions_of(result: &[WitInterface], package: &str) -> Vec<Option<String>> {
        let mut versions: Vec<_> = result
            .iter()
            .filter(|i| i.package == package)
            .map(|i| i.version.as_ref().map(ToString::to_string))
            .collect();
        versions.sort();
        versions
    }

    #[test]
    fn incompatible_versions_of_a_package_keep_their_own_entries() {
        let comp_sync = HashSet::from([WitInterface::from("wasmcloud:messaging/consumer@0.2.0")]);
        let comp_async = HashSet::from([WitInterface::from("wasmcloud:messaging/consumer@0.3.0")]);
        let result =
            build_workload_host_interfaces(Vec::new(), &[comp_sync, comp_async], &HashMap::new());

        assert_eq!(
            versions_of(&result, "messaging"),
            vec![Some("0.2.0".to_string()), Some("0.3.0".to_string())]
        );
    }

    #[test]
    fn compatible_versions_settle_on_the_newest() {
        let comp_a = HashSet::from([WitInterface::from("wasi:keyvalue/store@0.2.1")]);
        let comp_b = HashSet::from([WitInterface::from("wasi:keyvalue/atomics@0.2.6")]);
        let comp_c = HashSet::from([WitInterface::from("wasi:keyvalue/store@0.2.3")]);
        let result =
            build_workload_host_interfaces(Vec::new(), &[comp_a, comp_b, comp_c], &HashMap::new());

        assert_eq!(
            versions_of(&result, "keyvalue"),
            vec![Some("0.2.6".to_string())]
        );
    }

    #[test]
    fn a_declared_version_is_left_as_written() {
        let declared = WitInterface::from("wasi:keyvalue/store@0.2.1");
        let comp = HashSet::from([WitInterface::from("wasi:keyvalue/store@0.2.6")]);
        let result = build_workload_host_interfaces(vec![declared], &[comp], &HashMap::new());

        assert_eq!(
            versions_of(&result, "keyvalue"),
            vec![Some("0.2.1".to_string())]
        );
    }
}
