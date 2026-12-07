//! Host component plugins: a host capability provided by a WebAssembly
//! *component* rather than by Rust code.
//!
//! Where a Rust [`HostPlugin`] installs its implementation into the caller's own
//! store via `add_to_linker` (running as `ActiveCtx` host-trait methods), a host
//! component plugin runs in **its own long-lived, supervised store** and is
//! reached across the store boundary. It is the Service co-driver pattern
//! generalized to host scope: one persistent, `run_concurrent`-driven store
//! (the [`crate::host::trigger_service::TriggerService`] with a [`Ingress::Capability`]),
//! instantiated once at host start, serving concurrent capability calls from
//! every workload that imports the interface it exports.
//!
//! [`ComponentHostPlugin`] is the adapter that flows a wasm plugin through the
//! unchanged `bind_plugins` matching machinery:
//! - [`ComponentHostPlugin::world`] is derived from the component's exported
//!   interfaces, so `includes_bidirectional` matches a workload's import.
//! - [`ComponentHostPlugin::start`] instantiates the persistent store + driver
//!   under supervision.
//! - [`ComponentHostPlugin::on_workload_item_bind`] installs `func_new_concurrent`
//!   shims on the workload's linker that route each call to the persistent store
//!   — instead of `add_to_linker`.
//!
//! Arguments and results cross the boundary via [`crate::engine::store::relocate`]:
//! handle-free values are copied; `stream<T>`/`future<T>` handles are relocated
//! (pumped); and `resource` handles are proxied — `own<r>` returns become a
//! proxy in the caller, `borrow<r>`/method calls route to the real resource in
//! the plugin store, and dropping the proxy frees it (see
//! [`crate::engine::store::resource_bridge`]). A plugin may also import an interface it
//! exports (a self-import), wired back to the plugin itself; runaway re-entrant
//! recursion is bounded by the TriggerService's in-flight-task ceiling. A plugin that
//! imports `wasmcloud:host/identity` can partition state by its caller's
//! `(workload_id, component_id)`, attributed exactly under concurrency via the
//! caller's root guest task (tracked in the per-incarnation
//! [`crate::host::job_registry::JobRegistry`]). A plugin that imports
//! `wasmcloud:host/cancel` can cooperatively cancel one of its own in-flight
//! invocations: `request-cancel` marks the job and the guest unwinds itself
//! (polling `is-cancelled`, or observing a dropped stream reader) — without
//! disturbing the store's other tenants. Only `error-context` values remain
//! unsupported.
//!
//! A plugin may additionally *export* `wasmcloud:host/workload-lifecycle` to
//! hear about the workloads calling it, so it can provision and reclaim
//! per-workload state eagerly rather than lazily on first call. `wasmcloud:host`
//! exports are reserved: they are host-invoked contracts, never
//! workload-matchable capabilities. The whole hook path — signature check,
//! delivery, post-restart replay, and quarantine — lives in the `lifecycle`
//! submodule; this module drives it from `ComponentHostPlugin`'s `HostPlugin`
//! impl.
//!
//! Nonempty imports containing only structural types need no provider and do
//! not become workload callbacks. Empty marker interfaces remain capabilities.
//!
//! Calls also run the other way. A plugin that imports
//! `wasmcloud:host/workload-call` may *import* an interface no host built-in
//! provides, in which case a workload that exports it satisfies it — the
//! arrangement `wasi:http` and `wasmcloud:messaging` already have, where the
//! host both serves a workload's imports and calls the handler it exports.
//! Such an interface must be `async func` throughout, because the shim the host
//! installs for it is concurrent and a sync-typed import cannot bind to one,
//! and every function of it must return a `result` the host can build an error
//! into — a call out to another workload's guest can trap or stop mid-call, and
//! the plugin's store is shared by every workload it serves, so the host
//! answers with a value instead of faulting it.
//! [`classify_workload_imports`] decides which imports those are, and the
//! `workload_call` submodule holds the rest: the per-workload routes (claimed in
//! `on_workload_resolved`, exactly as a native plugin claims them), the
//! `wasmcloud:host/workload-call` `target` handle a plugin uses to name which
//! workload a call goes to, and the fallback that sends an unaddressed call back
//! to the workload whose capability call is being served.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use futures::FutureExt as _;
use tracing::{debug, error, warn};
use wasmtime::AsContextMut;
use wasmtime::component::types::Type;
use wasmtime::component::{
    Accessor, Component, InstancePre, Linker, Resource, TaskGroupId, Val, types::ComponentItem,
};
use wasmtime::{Store, StoreContextMut};

use crate::engine::Engine;
use crate::engine::ctx::{CallerIdentity, Ctx, SharedCtx, WorkloadCaller};
use crate::engine::instance_pool::InstancePolicy;
use crate::engine::store::relocate::{self, Relocated};
use crate::engine::store::resource_bridge::{self, ProxyResource};
use crate::engine::volumes::{HostPathPolicy, ResolvedVolumeMount};
use crate::engine::workload::{
    ResolvedWorkload, UnresolvedWorkload, WorkloadComponent, WorkloadItem,
};
use crate::host::job_registry::JobRegistry;
use crate::host::trigger_service::{
    CapabilityCall, CapabilityFunc, CapabilityJob, CliRunError, Ingress, LifecycleReplay,
    decode_bind_reply, run_trigger_driver,
};
use crate::oci::OciConfig;
use crate::plugin::binding_of;
use crate::plugin::component_plugin_spec::ComponentPluginSpec;
use crate::plugin::wasmcloud_secrets::secret_handle;
use crate::plugin::{HostPlugin, WitInterfaces};
use crate::sockets::loopback;
use crate::types::{LocalResources, Volume, VolumeMount};
use crate::wit::{WitInterface, WitWorld, versions_compatible};

pub(crate) mod caller_egress;
mod lifecycle;
mod secret_source;
mod workload_call;

use lifecycle::{
    BindInfo, BindLease, BindReply, HOST_LIFECYCLE_EXPORT, LifecycleFuncs, POISON_EVICT_STRIKES,
    attribute_replay_fault, await_bind_reply, bind_info, evict_workload, lifecycle_funcs,
    remove_and_unbind, replay_snapshot, report_workload_failed, send_lifecycle_job,
    spawn_deferred_unbind,
};
use secret_source::{ComponentSecretSource, HOST_SECRET_SOURCE_EXPORT, check_secret_source_export};
pub(crate) use secret_source::{ResolveFailed, SecretSourceResolve, secret_source_resolve};
use workload_call::{WorkloadCalls, add_workload_calls_to_linker, install_host_workload};

/// Capacity of a plugin incarnation's capability-call channel. Bounds queued
/// (not-yet-served) calls; in-flight (being-served) calls are separately capped
/// by the TriggerService's per-store in-flight-task ceiling.
const CAPABILITY_CHANNEL_CAPACITY: usize = 256;

/// Default number of times a plugin's driver is restarted under supervision
/// before the plugin is declared dead. One store now serves every workload, so
/// a restart story is required rather than optional.
const DEFAULT_MAX_RESTARTS: u32 = 3;

pub(super) type CapabilitySender = tokio::sync::mpsc::Sender<CapabilityJob>;

/// One exported capability function, introspected from the plugin component's
/// type at construction. The param/result types drive the relocation pass that
/// moves arguments and results across the store boundary.
struct ExportedFunc {
    name: Arc<str>,
    param_tys: Arc<[Type]>,
    result_tys: Arc<[Type]>,
    /// Whether the function is declared `async func`. Every shim the host
    /// installs is concurrent, and async-ness is part of a function's type
    /// identity — a concurrent definition against a sync-typed import fails to
    /// link with "type mismatch with async" — so a workload-facing import is
    /// refused unless it is declared `async`
    /// ([`workload_call::add_workload_calls_to_linker`]).
    is_async: bool,
}

/// One interface, with the functions and resource types it carries, as
/// introspected from a plugin component's type. Used for all three kinds the
/// plugin deals in — a capability it exports, an interface it both imports and
/// exports (a self-import), and an interface it imports for a *workload* to
/// export ([`workload_call`]) — because the shape the host needs is the same
/// for each: the instance name to address it by, its functions' names and
/// types, and any resources it defines.
struct ExportedInterface {
    /// Full component instance name, e.g. `acme:kv/store@0.1.0` — the exact
    /// string used to address the interface on both the plugin's own instance
    /// and a workload's linker.
    name: Arc<str>,
    /// Parsed form for `world()` derivation and plugin matching.
    wit: WitInterface,
    funcs: Vec<ExportedFunc>,
    /// Resource types the interface defines (e.g. `bucket`). Registered on a
    /// caller's linker as cross-store proxies; their methods/constructors/statics
    /// appear in `funcs` (they are ordinary interface functions).
    resources: Vec<Arc<str>>,
}

/// Whether an interface belongs to the reserved `wasmcloud:host` package —
/// host-invoked contracts (like the lifecycle export), never capabilities a
/// workload may import.
fn is_reserved(wit: &WitInterface) -> bool {
    wit.namespace == "wasmcloud" && wit.package == "host"
}

/// Runtime state shared between the plugin, the linker shims it installs, and
/// its supervisor task.
pub(crate) struct ComponentHostPluginState {
    id: &'static str,
    /// Sender for the *current* incarnation's capability channel. Swapped by the
    /// supervisor on a restart (so already-installed shims reach the new
    /// instance), and cleared on `stop()` (so the driver's serve loop ends). An
    /// `ArcSwapOption` so the per-call read in [`Self::sender`] is lock-free —
    /// writes happen only on start/stop/restart.
    tx: ArcSwapOption<CapabilitySender>,
    /// The supervisor task, taken and awaited on `stop()`.
    supervisor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The *current* incarnation's job registry, swapped alongside `tx` on each
    /// (re)start. The host `identity`/`cancel` imports — baked into the reused
    /// linker at construction — read it from here so they reach the live store's
    /// registry. Lock-free reads for the same reason as `tx`.
    registry: ArcSwapOption<JobRegistry>,
    /// Workloads currently bound to this plugin, as workload id → the
    /// `workload-info` delivered to `on-workload-bind`. The supervisor
    /// snapshots it on each (re)start to replay binds into the fresh
    /// incarnation. Empty unless the plugin exports the lifecycle interface.
    bound: Mutex<BTreeMap<Arc<str>, Arc<BindInfo>>>,
    /// Workload IDs reserved until their bind and rollback finish.
    binding: Mutex<std::collections::BTreeSet<Arc<str>>>,
    /// Consecutive `on-workload-bind` traps attributed to each workload since it
    /// last bound cleanly — the quarantine strike count. Harvested from the
    /// faulted incarnation's registry after each fault; a workload reaching
    /// [`POISON_EVICT_STRIKES`] is evicted so its poison bind stops crash-looping
    /// the shared store for every other tenant. Reset for all workloads after a
    /// healthy uptime, like the restart budget.
    poison: Mutex<BTreeMap<Arc<str>, u32>>,
    /// Append-only log of workload ids whose `on-workload-bind` was observed to
    /// trap, in harvest order. Diagnostic, and the observable the attribution
    /// tests assert against.
    bind_trap_log: Mutex<Vec<Arc<str>>>,
    /// Sink for reporting an evicted workload to the host so its scheduling
    /// health becomes failed. Injected once at start; absent when the plugin is
    /// used without a host (e.g. driven directly in tests).
    failure_sink: ArcSwapOption<crate::plugin::WorkloadFailureSink>,
    /// Per-call budget for a lifecycle (bind/unbind) delivery, in milliseconds.
    /// Defaults to [`crate::timeouts::plugin_lifecycle_call`]; overridable via
    /// [`ComponentHostPlugin::with_lifecycle_call_timeout`]. Read on every
    /// lifecycle call, written at most once (before start), so a relaxed atomic
    /// is enough.
    lifecycle_timeout_ms: AtomicU64,
    /// The native (non-component) plugins this plugin's own imports resolved
    /// against at construction ([`link_native_imports`]). Reinjected into every
    /// incarnation's own `Ctx` ([`build_plugin_store`]) so a native's host
    /// function — reading its own plugin state via
    /// [`crate::engine::ctx::Ctx::try_get_plugin`] — finds it there the same
    /// way it would in a workload's store.
    native_plugins: HashMap<&'static str, Arc<dyn HostPlugin>>,
    /// The other direction: the interfaces this plugin imports for a *workload*
    /// to export, which workloads currently serve them, and which workload each
    /// in-flight guest task is addressing. Empty for a plugin that only
    /// provides capabilities. See [`workload_call`].
    workload_calls: WorkloadCalls,
    /// Whether this plugin declares any `identity: { caller: true }` grant, so
    /// capability calls only capture a [`crate::host::CallerNetwork`] when
    /// delegation is actually enabled.
    has_caller_identity: bool,
}

impl ComponentHostPluginState {
    /// A clone of the current capability sender, or `None` if the plugin is not
    /// running (before `start()` / after `stop()` / restart budget exhausted).
    fn sender(&self) -> Option<CapabilitySender> {
        self.tx.load_full().map(|tx| (*tx).clone())
    }

    /// A shared handle to the current incarnation's sender.
    fn sender_arc(&self) -> Option<Arc<CapabilitySender>> {
        self.tx.load_full()
    }

    /// Remove `workload_id` from the bound-workloads map without delivering an
    /// unbind. Used when a bind never reached the guest (its enqueue failed) or
    /// when its unbind is being deferred separately.
    fn forget_workload(&self, workload_id: &str) {
        if let Some(info) = self
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(workload_id)
        {
            info.generation.revoke();
        }
    }

    /// The current incarnation's job registry, or `None` if the plugin is not
    /// running. Read by the host `identity`/`cancel` imports.
    fn registry(&self) -> Option<Arc<JobRegistry>> {
        self.registry.load_full()
    }

    /// The per-call budget for a lifecycle (bind/unbind) delivery.
    fn lifecycle_timeout(&self) -> Duration {
        Duration::from_millis(self.lifecycle_timeout_ms.load(Ordering::Relaxed))
    }
}

/// A [`HostPlugin`] backed by a WebAssembly component running in its own
/// long-lived, supervised store.
#[derive(Clone)]
struct PluginStoreContext {
    allowed_hosts: Arc<[crate::host::allowed_hosts::AllowedHost]>,
    allowed_ip_name_lookups: Arc<[crate::host::allowed_ip_name::AllowedIpName]>,
    /// The TLS trust declared for the plugin's HTTP and `wasi:tls` clients.
    tls_policy: Option<Arc<crate::plugin::PluginTlsPolicy>>,
    /// The host lifetime and optional outgoing HTTP handler for this store.
    host_ref: Option<crate::host::HostRef>,
    network: crate::host::ports::NetworkHandle,
    socket_policy: Arc<crate::sockets::policy::SocketPolicy>,
    /// The plugin's volumes, opened once at load. Every incarnation's store
    /// gets the same directory handles.
    volumes: Arc<[ResolvedVolumeMount]>,
    /// Keeps workloads out of the directories in `volumes`. It sits beside the
    /// handles so it lives as long as any copy of them does, including the
    /// one a running supervisor holds.
    _volume_registration: Arc<crate::engine::volumes::PluginVolumeRegistration>,
    delegation_state: Option<Arc<ComponentHostPluginState>>,
}

#[derive(Clone)]
struct PluginRuntime {
    engine: Engine,
    pre: InstancePre<SharedCtx>,
    store: PluginStoreContext,
}

pub struct ComponentHostPlugin {
    id: &'static str,
    runtime: PluginRuntime,
    egress_policy: crate::plugin::PluginEgressPolicy,
    tls_policy: Option<Arc<crate::plugin::PluginTlsPolicy>>,
    /// Whether the plugin imports `wasi:http`, so its egress takes a caller
    /// TLS policy: `tls_policy`, or [`crate::plugin::tls::NoGrantedIdentity`].
    http_tls: bool,
    world: WitWorld,
    exports: Arc<Vec<ExportedInterface>>,
    /// Every exported function, flattened, for the TriggerService to resolve up front.
    capability_funcs: Vec<CapabilityFunc>,
    /// The plugin's `wasmcloud:host/workload-lifecycle` export, if it has one.
    lifecycle: Option<Arc<LifecycleFuncs>>,
    /// Name of the plugin's `wasmcloud:host/secret-source` export, if it has
    /// one. Called through its typed `resolve`, not the capability path.
    secret_source: Option<Arc<str>>,
    max_restarts: u32,
    state: Arc<ComponentHostPluginState>,
    /// This plugin's claim on the real addresses its `ports` declared, held so
    /// nothing else takes one while the plugin is loaded.
    _port_reservations: Vec<crate::host::ports::PortReservation>,
    /// Ports this plugin declared, as the operator wrote them.
    ports: Arc<[crate::host::declared_port::DeclaredPort]>,
    /// The host's one port table, so a published port colliding with another
    /// owner fails with both holders named.
    port_table: Arc<crate::host::ports::PortTable>,
    /// Host-wide publishing settings. The default has publishing off.
    publish_config: Arc<crate::host::ports::PublishConfig>,
    /// Live published listeners. Filled by `start()` and dropped by `stop()`,
    /// or by the supervisor once the restart budget runs out, which closes
    /// them and releases their port-table reservations.
    published: Arc<Mutex<Vec<crate::host::ports::PublishedPort>>>,
}

#[bon::bon]
impl ComponentHostPlugin {
    /// Build a host component plugin from a compiled wasm `component` and the
    /// `engine` it will run on. `id` must be unique across the host's plugins.
    ///
    /// The component's exported interfaces become the capabilities this plugin
    /// provides. Fails if it exports no interface functions to serve.
    ///
    /// If the plugin *imports* an interface it also exports (a self-dependency,
    /// e.g. a recursive capability), those imports are wired on the plugin's own
    /// store to route back to the plugin itself — a re-entrant call chain the
    /// TriggerService's in-flight-task ceiling bounds.
    ///
    /// Any other capability import is resolved against `native_plugins` — the
    /// host's non-component `HostPlugin`s (`config`, `secrets`, `keyvalue`, and
    /// so on) — never against another component plugin, so a loading plugin can
    /// depend on host natives fully without ever forming an import cycle.
    /// `config` is this plugin's own resolved bind-time config, delivered to
    /// every native it imports the same way a workload's is.
    ///
    /// `allowed_hosts`, `allowed_ip_name_lookups`, and
    /// `allowed_host_loopback_ports` gate this plugin's own egress the same way
    /// a workload's `LocalResources` do. `host_ref` tracks host teardown and
    /// supplies its optional outgoing HTTP handler.
    /// `tls_policy` is the trust the `tls` blocks on those hosts declared,
    /// served through its HTTP or `wasi:tls` imports.
    /// `socket_policy` supplies the host-wide gate and address policy. If it is
    /// omitted, the default keeps host loopback closed; a non-empty loopback
    /// grant then warns and remains denied.
    ///
    /// `publish_config` governs the `ports` that set `publish`: the host binds
    /// each one on a real address at `start()` and splices accepted
    /// connections into the plugin's virtual network. Omitted, publishing is
    /// off and such a port fails `start()`. Published ports are reserved in
    /// the `socket_policy`'s port table when it has one.
    ///
    /// `volumes` are named host directories, and `volume_mounts` preopen them
    /// into the plugin's store, as a workload's volumes and mounts do. A
    /// declaration that cannot work fails here.
    ///
    /// Egress lists, `volumes` and `volume_mounts` default to empty. `native_plugins`, `config`,
    /// and `host_ref` also defaults to `None`.
    #[builder(finish_fn = build)]
    pub async fn new(
        id: &'static str,
        wasm: &[u8],
        engine: Engine,
        #[builder(default)] native_plugins: HashMap<&'static str, Arc<dyn HostPlugin>>,
        #[builder(default)] config: HashMap<String, String>,
        #[builder(default)] allowed_hosts: Arc<[crate::host::allowed_hosts::AllowedHost]>,
        #[builder(default)] allowed_ip_name_lookups: Arc<
            [crate::host::allowed_ip_name::AllowedIpName],
        >,
        #[builder(default)] allowed_host_loopback_ports: Arc<
            [crate::host::allowed_loopback::AllowedLoopbackPort],
        >,
        host_ref: Option<crate::host::HostRef>,
        #[builder(default)] ports: Arc<[crate::host::declared_port::DeclaredPort]>,
        #[builder(default)] volumes: Arc<[crate::types::Volume]>,
        #[builder(default)] volume_mounts: Arc<[crate::types::VolumeMount]>,
        socket_policy: Option<Arc<crate::sockets::policy::SocketPolicy>>,
        tls_policy: Option<Arc<crate::plugin::PluginTlsPolicy>>,
        publish_config: Option<Arc<crate::host::ports::PublishConfig>>,
    ) -> anyhow::Result<Self> {
        crate::host::declared_port::validate_plugin_ports(&ports, &format!("host plugin '{id}'"))?;
        let ResolvedPluginVolumes {
            mounts: volumes,
            registration: volume_registration,
        } = resolve_plugin_volumes(id, &volumes, &volume_mounts, engine.host_paths()).await?;
        let socket_policy = socket_policy.unwrap_or_default();
        // A host without a shared table still gets the OS's own collision
        // check at bind; it just cannot name the other holder.
        let port_table = socket_policy.host_owned_ports.clone().unwrap_or_default();
        let egress_policy = crate::plugin::PluginEgressPolicy::new(
            Arc::clone(&allowed_hosts),
            Arc::clone(&allowed_ip_name_lookups),
            Arc::clone(&allowed_host_loopback_ports),
            &socket_policy,
        );
        // Each direct bind is claimed from the host's one port table as it is
        // collected, so two plugins declaring the same real address fail here,
        // with both holders named, rather than at the second plugin's bind with
        // a bare `AddressInUse` naming neither. The reservations live as long as
        // the plugin does.
        let mut binds = Vec::new();
        let mut port_reservations = Vec::new();
        for port in ports.iter() {
            let crate::host::declared_port::PortMode::Direct { bind } = port.mode() else {
                continue;
            };
            let addr = core::net::SocketAddr::new(bind, port.port);
            binds.push(crate::sockets::policy::DirectBind {
                addr,
                udp: port.protocol.is_udp(),
            });
            if let Some(table) = &socket_policy.host_owned_ports {
                port_reservations.push(
                    table
                        .reserve(
                            port.protocol,
                            addr,
                            crate::host::ports::PortOwner::Plugin(id.into()),
                        )
                        .with_context(|| format!("host plugin '{id}': port '{}'", port.name))?,
                );
            }
        }
        let direct_binds: Arc<[crate::sockets::policy::DirectBind]> = binds.into();
        let socket_policy = Arc::new(component_plugin_socket_policy(
            id,
            &direct_binds,
            &allowed_hosts,
            &allowed_host_loopback_ports,
            &socket_policy,
        ));
        // Defense-in-depth: re-filter to natives only. Both real call sites
        // already pass a pre-filtered map (`HostBuilder::native_plugins()`),
        // so this is a no-op today, but it makes the cycle-safety invariant
        // hold by construction here too, not just at the caller.
        let native_plugins = native_only(&native_plugins);
        let (component, base_linker) = engine.prepare_host_component(wasm).await?;
        let clients = crate::plugin::tls::component::ClientImports::of(
            introspect_imports(&component)?.iter().map(|i| &i.wit),
        );
        anyhow::ensure!(
            tls_policy.is_none() || clients.any(),
            "host component plugin '{id}' declares `tls` on its allowedHosts entries, but imports \
             no supported HTTP or TLS client interface, so nothing would apply that \
             trust. Drop `tls` from its `host.plugins` entry, or build the plugin against one of \
             those interfaces"
        );
        anyhow::ensure!(
            !tls_policy.as_ref().is_some_and(|p| p.has_caller_identity()) || clients.http_client_p3,
            "host component plugin '{id}' declares `identity: {{ caller: true }}` but does not \
             import `wasi:http/client@0.3.x`"
        );
        // Without `wasi-tls` the host links no `wasi:tls`, so a plugin importing it
        // fails to instantiate and this warning has nothing to add.
        #[cfg(feature = "wasi-tls")]
        if tls_policy.is_none() && clients.tls_client && engine.tls_provider.is_none() {
            warn!(
                plugin_id = id,
                "host component plugin imports client TLS, but no allowedHosts entry declares \
                 `tls`, so every handshake it starts is refused; add `tls: {{}}` to an entry \
                 to trust the public roots for that host"
            );
        }
        let (exports, (lifecycle, secret_source), exports_cli_run) =
            introspect_capability_exports(id, &component)?;
        check_export_payloads(id, &exports, engine.stream_payloads())?;
        let workload_imports = classify_workload_imports(
            id,
            &component,
            &exports,
            &native_plugins,
            engine.stream_payloads(),
        )?;
        // A plugin has to participate somehow: serve a capability a workload
        // imports, call an interface a workload exports, serve the host
        // secrets, or run work of its own off a co-driven `wasi:cli/run` — a
        // trigger exporting no capability at all.
        anyhow::ensure!(
            exports.iter().any(|e| !e.funcs.is_empty())
                || !workload_imports.is_empty()
                || secret_source.is_some()
                || exports_cli_run,
            "host component plugin '{id}' exports no capability functions to serve, imports no \
             interface for a workload to export, serves no secrets, and has no wasi:cli/run of \
             its own to drive"
        );

        let has_caller_identity = tls_policy
            .as_deref()
            .is_some_and(crate::plugin::PluginTlsPolicy::has_caller_identity);
        let state = Arc::new(ComponentHostPluginState {
            id,
            tx: ArcSwapOption::empty(),
            supervisor: Mutex::new(None),
            registry: ArcSwapOption::empty(),
            bound: Mutex::new(BTreeMap::new()),
            binding: Mutex::new(Default::default()),
            poison: Mutex::new(BTreeMap::new()),
            bind_trap_log: Mutex::new(Vec::new()),
            failure_sink: ArcSwapOption::empty(),
            lifecycle_timeout_ms: AtomicU64::new(
                crate::timeouts::plugin_lifecycle_call().as_millis() as u64,
            ),
            native_plugins: native_plugins.clone(),
            workload_calls: WorkloadCalls::new(id, workload_imports),
            has_caller_identity,
        });

        let pre = build_plugin_linker(
            &engine,
            id,
            &component,
            base_linker,
            &exports,
            &state,
            &native_plugins,
            &config,
            has_caller_identity,
        )
        .await?;

        // A capability the plugin exports and an interface it calls on a
        // workload are both entries in the world the host matches a workload
        // against: `includes_bidirectional` already covers a workload that
        // satisfies one by *exporting* it, so the two directions need no
        // distinction here.
        let world = WitWorld {
            imports: exports
                .iter()
                .chain(state.workload_calls.imports())
                .map(|e| e.wit.clone())
                .collect(),
            exports: Default::default(),
        };
        let mut capability_funcs: Vec<CapabilityFunc> = exports
            .iter()
            .flat_map(|e| {
                e.funcs.iter().map(|f| CapabilityFunc {
                    interface: Arc::clone(&e.name),
                    func: Arc::clone(&f.name),
                })
            })
            .collect();
        // The lifecycle hooks are served on the same instance as the
        // capabilities, so the TriggerService must resolve them too.
        if let Some(lifecycle) = &lifecycle {
            capability_funcs.push(CapabilityFunc {
                interface: Arc::clone(&lifecycle.interface),
                func: Arc::clone(&lifecycle.bind.name),
            });
            capability_funcs.push(CapabilityFunc {
                interface: Arc::clone(&lifecycle.interface),
                func: Arc::clone(&lifecycle.unbind.name),
            });
        }
        Ok(Self {
            id,
            runtime: PluginRuntime {
                engine,
                pre,
                store: PluginStoreContext {
                    allowed_hosts,
                    allowed_ip_name_lookups,
                    tls_policy: tls_policy.clone(),
                    host_ref,
                    network: crate::host::ports::NetworkHandle::new(),
                    socket_policy,
                    volumes,
                    _volume_registration: Arc::new(volume_registration),
                    delegation_state: Some(Arc::clone(&state)),
                },
            },
            egress_policy,
            http_tls: clients.http_client,
            tls_policy,
            world,
            exports: Arc::new(exports),
            capability_funcs,
            lifecycle: lifecycle.map(Arc::new),
            secret_source,
            max_restarts: DEFAULT_MAX_RESTARTS,
            state,
            _port_reservations: port_reservations,
            ports,
            port_table,
            publish_config: publish_config.unwrap_or_default(),
            published: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Override the number of supervised driver restarts before the plugin is
    /// declared dead (default [`DEFAULT_MAX_RESTARTS`]).
    pub fn with_max_restarts(mut self, max_restarts: u32) -> Self {
        self.max_restarts = max_restarts;
        self
    }

    /// Bind a real listener for every declared port that sets `publish`.
    ///
    /// A port without `publish` binds nothing here: the plugin binds it inside
    /// its own virtual network, where nothing outside the plugin reaches it. A
    /// port with `bind` is the plugin's own socket and was reserved at load.
    ///
    /// # Errors
    ///
    /// Fails if publishing is off, a port is outside the host's range, another
    /// owner holds it, or the OS refuses the bind. Nothing stays published on
    /// failure: the ports bound so far drop here, closing their listeners and
    /// releasing their reservations.
    async fn publish_declared_ports(&self) -> anyhow::Result<()> {
        let owner = crate::host::ports::PortOwner::Plugin(Arc::from(self.id));
        let mut published = Vec::new();
        for port in self.ports.iter() {
            let crate::host::declared_port::PortMode::Splice { publish } = port.mode() else {
                continue;
            };
            let target = core::net::SocketAddr::new(
                core::net::IpAddr::V4(core::net::Ipv4Addr::LOCALHOST),
                port.port,
            );
            let request = crate::host::ports::PublishRequest::new(
                port.protocol,
                owner.clone(),
                port.name.as_str(),
                publish,
                target,
                self.runtime.store.network.clone(),
            )
            // The allowance the plugin's own sockets draw on, so its exposed
            // ports cannot outrun it.
            .with_quota(self.runtime.store.socket_policy.quota_for(self.id));
            let handle =
                crate::host::ports::publish(&self.publish_config, &self.port_table, request)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to publish port '{}' for host plugin '{}'",
                            port.name, self.id
                        )
                    })?;
            debug!(
                id = self.id,
                port = %port.name,
                addr = %handle.local_addr(),
                "published host plugin port"
            );
            published.push(handle);
        }
        *self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = published;
        Ok(())
    }

    /// Override the per-call budget for a lifecycle (bind/unbind) delivery
    /// (default [`crate::timeouts::plugin_lifecycle_call`]). Bounds how long a
    /// deploy or stop waits on a hook before failing and, for bind, deferring
    /// the rollback unbind.
    pub fn with_lifecycle_call_timeout(self, timeout: Duration) -> Self {
        self.state
            .lifecycle_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
        self
    }

    /// The workload ids whose `on-workload-bind` has been observed to trap, in
    /// harvest order — a diagnostic view of the fault-attribution the supervisor
    /// performs after each restart.
    pub fn bind_trap_log(&self) -> Vec<String> {
        self.state
            .bind_trap_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|id| id.to_string())
            .collect()
    }

    /// Whether `workload_id` is still bound (present in the replay set). A
    /// workload evicted for a crash-looping bind is no longer bound.
    pub fn is_bound(&self, workload_id: &str) -> bool {
        self.state
            .bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(workload_id)
    }

    /// Wire one workload item against the interfaces it matched this plugin on:
    /// check the ones this plugin *calls*, and install shims for the ones it
    /// *serves*. Every failure is returned rather than handled, so
    /// [`HostPlugin::on_workload_item_bind`] can roll the workload's bind back
    /// on any of them from one place.
    fn wire_workload_item<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // An interface this plugin calls puts nothing on the item's linker —
        // the item provides it rather than consuming it. But a match on such an
        // interface only means the item's world mentions the package, so check
        // here that it really exports it: an item that imports it instead has
        // nobody to serve it, and would otherwise fail later as an unresolved
        // wasmtime import with no mention of this plugin.
        // The item's own world says what it imports and under which name; the
        // matched entries say which bindings the workload declared. Both are
        // needed below, and the world is a recompute, so read it once.
        let world = item.world();
        for called in self.state.workload_calls.imports() {
            let iface_names: Vec<&str> = called.wit.interfaces.iter().map(String::as_str).collect();
            if !interfaces.contains(&called.wit.namespace, &called.wit.package, &iface_names) {
                continue;
            }
            // An entry naming its package alone matches every interface in it,
            // this one included, so an item may be here without touching the
            // interface at all. Only an item that does has anything to answer
            // for below.
            if !world.uses(&called.wit) {
                continue;
            }
            anyhow::ensure!(
                world
                    .exports
                    .iter()
                    .any(|exported| exported.contains(&called.wit)),
                "host component plugin '{}' calls {} rather than serving it, and no host built-in \
                 serves it either, so '{}' must export it — but component '{}' imports it instead",
                self.id,
                called.name,
                item.workload_id(),
                item.id(),
            );
        }

        let linker = item.linker()?;
        for exported in self.exports.iter() {
            // Shared value types carry no callable capability or resource.
            // WIT imports them plainly even when every operation is labeled.
            if exported.funcs.is_empty() && exported.resources.is_empty() {
                for label in import_labels(&world, &exported.wit) {
                    add_capabilities_to_linker(
                        linker,
                        &self.state,
                        exported,
                        label.as_deref(),
                        None,
                    )?;
                }
                continue;
            }
            let iface_names: Vec<&str> =
                exported.wit.interfaces.iter().map(String::as_str).collect();
            // Only wire interfaces this workload was actually matched on.
            let entries =
                interfaces.matching(&exported.wit.namespace, &exported.wit.package, &iface_names);
            if entries.is_empty() {
                continue;
            }
            let declared: BTreeSet<Option<&str>> = entries
                .iter()
                .map(|entry| binding_of(self.id, entry.name.as_deref()))
                .collect();
            for label in import_labels(&world, &exported.wit) {
                // The binding a call through this import carries: the matched
                // entry of the same shape. A labeled import needs an entry
                // naming its label and a plain import needs the unnamed entry.
                // A named entry says nothing about a plain import — the host
                // cannot vouch for a binding the component never asked for by
                // name — so a mismatch is refused here rather than bound
                // unnamed or left as an unresolved import.
                let binding = match binding_of(self.id, label.as_deref()) {
                    Some(name) if declared.contains(&Some(name)) => Some(name),
                    Some(name) => anyhow::bail!(
                        "component '{}' imports {} under label `{name}`, but no {}:{} entry of \
                         workload '{}' names it; add an entry with `name: {name}` (host \
                         component plugin '{}')",
                        item.id(),
                        exported.name,
                        exported.wit.namespace,
                        exported.wit.package,
                        item.workload_id(),
                        self.id,
                    ),
                    None if declared.contains(&None) => None,
                    None => anyhow::bail!(
                        "component '{}' imports {} plainly, but every {}:{} entry of workload \
                         '{}' is named ({}); import it under one of those labels or add an \
                         unnamed entry (host component plugin '{}')",
                        item.id(),
                        exported.name,
                        exported.wit.namespace,
                        exported.wit.package,
                        item.workload_id(),
                        declared
                            .iter()
                            .flatten()
                            .copied()
                            .collect::<Vec<_>>()
                            .join(", "),
                        self.id,
                    ),
                }
                .map(Arc::<str>::from);
                add_capabilities_to_linker(
                    linker,
                    &self.state,
                    exported,
                    label.as_deref(),
                    binding.clone(),
                )?;
                debug!(
                    id = self.id,
                    interface = %exported.name,
                    instance = label.as_deref().unwrap_or(&exported.name),
                    binding = binding.as_deref().unwrap_or("<unnamed>"),
                    "wired host component capability"
                );
            }
        }
        Ok(())
    }
}

/// The names a component imports `exported` under: `None` for a plain import
/// and each distinct `(implements ..)` label, unnamed first. From the
/// component's own world, because that is what has to be defined on its
/// linker; the manifest's entries say which of them are bindings.
///
/// Versions are matched the way wasmtime's linker matches them (see
/// [`versions_compatible`]), since the plain instance is defined under the
/// plugin's own version and resolved by that rule.
fn import_labels(world: &WitWorld, exported: &WitInterface) -> BTreeSet<Option<Arc<str>>> {
    world
        .imports
        .iter()
        .filter(|imported| {
            imported.namespace == exported.namespace
                && imported.package == exported.package
                && versions_compatible(imported.version.as_ref(), exported.version.as_ref())
                && exported
                    .interfaces
                    .iter()
                    .any(|name| imported.interfaces.contains(name))
        })
        .map(|imported| imported.name.as_deref().map(Arc::from))
        .collect()
}

/// Filters `plugins` down to the natives — every entry that is not itself a
/// [`ComponentHostPlugin`]. This is what a loading plugin's own capability
/// imports are resolved against ([`link_native_imports`]): natives only, never
/// another component plugin, so cycle-safety holds by construction rather than
/// by walking a dependency graph.
pub(crate) fn native_only(
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
) -> HashMap<&'static str, Arc<dyn HostPlugin>> {
    plugins
        .iter()
        .filter(|(_, p)| {
            (p.as_ref() as &dyn std::any::Any)
                .downcast_ref::<ComponentHostPlugin>()
                .is_none()
        })
        .map(|(k, v)| (*k, Arc::clone(v)))
        .collect()
}

/// Resolve a [`ComponentPluginSpec`] into a ready-to-register plugin: fetch its
/// wasm (OCI pull or local file), verify an optional digest pin, and build the
/// [`ComponentHostPlugin`]. The caller registers the result with
/// `HostBuilder::with_plugin` before `Host::start`; this does not start it.
///
/// `native_plugins` should be every native (non-component) plugin already
/// registered on the host — typically `HostBuilder::native_plugins()` — so
/// this plugin's own capability imports can resolve against them.
///
/// `spec.ports` supplies the plugin's declared ports. A `bind` entry is a
/// direct-bind grant; a `publish` entry is bound by the host under
/// `publish_config`, which defaults to publishing off.
pub async fn load_component_plugin(
    spec: &ComponentPluginSpec,
    engine: &Engine,
    oci_config: OciConfig,
    native_plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    host_ref: Option<crate::host::HostRef>,
    socket_policy: Option<Arc<crate::sockets::policy::SocketPolicy>>,
    publish_config: Option<Arc<crate::host::ports::PublishConfig>>,
) -> anyhow::Result<Arc<ComponentHostPlugin>> {
    let loaded = spec
        .source
        .load_pinned(oci_config, spec.expected_digest.as_deref())
        .await
        .with_context(|| format!("loading host component plugin '{}'", spec.id))?;

    let id = intern_plugin_id(&spec.id);
    let socket_policy = socket_policy.unwrap_or_else(|| Arc::clone(&engine.socket_policy));
    let mut plugin = ComponentHostPlugin::builder()
        .id(id)
        .wasm(&loaded.bytes)
        .engine(engine.clone())
        .native_plugins(native_plugins.clone())
        .config(spec.config.clone())
        .allowed_hosts(Arc::clone(&spec.allowed_hosts))
        .allowed_ip_name_lookups(Arc::clone(&spec.allowed_ip_name_lookups))
        .allowed_host_loopback_ports(Arc::clone(&spec.allowed_host_loopback_ports))
        .ports(Arc::clone(&spec.ports))
        .volumes(Arc::clone(&spec.volumes))
        .volume_mounts(Arc::clone(&spec.volume_mounts))
        .maybe_tls_policy(spec.tls_policy.clone())
        .maybe_host_ref(host_ref)
        .socket_policy(socket_policy)
        .maybe_publish_config(publish_config)
        .build()
        .await
        .with_context(|| format!("failed to build host component plugin '{}'", spec.id))?;
    if let Some(max_restarts) = spec.max_restarts {
        plugin = plugin.with_max_restarts(max_restarts);
    }
    Ok(Arc::new(plugin))
}

/// Intern a config-supplied plugin id as `&'static str`, which is what a
/// [`HostPlugin`] id must be. Host component plugins load once at host start
/// from a bounded config and live for the whole process, so leaking these few
/// ids is acceptable and bounded. If plugins ever load dynamically on a running
/// host, the id must instead become an owned `Arc<str>` on the plugin so this
/// does not grow without bound.
fn intern_plugin_id(id: &str) -> &'static str {
    Box::leak(id.to_owned().into_boxed_str())
}

/// The id a plugin's outgoing HTTP is pooled, quota'd and TLS-selected
/// under. It starts with a control character, which the host refuses in a
/// workload id, so no workload can share a plugin's pools or policy by
/// taking its name.
pub(crate) fn plugin_egress_caller(id: &str) -> String {
    format!("\u{1f}plugin\u{1f}{id}")
}

impl ComponentHostPlugin {
    /// The host's HTTP handler, when there is one and the host is still up.
    fn http_handler(&self) -> Option<Arc<dyn crate::host::http::HostHandler>> {
        self.runtime.store.host_ref.as_ref()?.handler()
    }
}

#[async_trait]
impl HostPlugin for ComponentHostPlugin {
    fn id(&self) -> &'static str {
        self.id
    }

    fn world(&self) -> WitWorld {
        self.world.clone()
    }

    fn configure_egress_policy(
        &self,
        policy: Arc<crate::plugin::PluginEgressPolicy>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.egress_policy.same_declaration(&policy),
            "component plugin '{}' was built with an egress policy different from its host.plugins declaration",
            self.id
        );
        Ok(())
    }

    fn configure_tls_policy(
        &self,
        policy: Arc<crate::plugin::PluginTlsPolicy>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.tls_policy
                .as_deref()
                .is_some_and(|built| built.same_declaration(&policy)),
            "component plugin '{}' was built with TLS trust different from its host.plugins \
             declaration",
            self.id
        );
        Ok(())
    }

    /// Never: one store answers a labeled and an unlabeled import alike, so
    /// declaring a binding must not hand the plain imports this plugin already
    /// served to a single-backend native. Which labels route here is the
    /// operator's `host.plugins` declaration, read by the engine.
    fn defers_unnamed_instances(&self) -> bool {
        false
    }

    fn set_workload_failure_sink(&self, sink: crate::plugin::WorkloadFailureSink) {
        self.state.failure_sink.store(Some(Arc::new(sink)));
    }

    fn takes_plugin_secrets(&self) -> bool {
        self.lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.takes_secrets)
    }

    fn secret_source(&self) -> Option<Arc<dyn crate::plugin::HostSecretSource>> {
        self.secret_source.as_ref()?;
        Some(Arc::new(ComponentSecretSource {
            state: Arc::clone(&self.state),
        }))
    }

    async fn start(&self) -> anyhow::Result<()> {
        // Before the plugin runs anything: its HTTPS takes the declared trust
        // from its first request, and a handler that cannot apply it fails the
        // start rather than letting the plugin send without it. A plugin that
        // declared none still gets a policy, so it never presents the host's
        // client identity.
        if self.http_tls
            && let Some(handler) = self.http_handler()
        {
            let policy: Arc<dyn crate::host::http_client::CallerTlsPolicy> = match &self.tls_policy
            {
                Some(policy) => Arc::clone(policy) as _,
                None => Arc::new(crate::plugin::tls::NoGrantedIdentity),
            };
            match handler
                .egress()
                .set_caller_tls(&plugin_egress_caller(self.id), Some(policy))
            {
                Ok(()) => {}
                Err(err) if self.tls_policy.is_some() => {
                    return Err(err.context(format!("host component plugin '{}'", self.id)));
                }
                Err(_) if handler.egress().never_presents_client_identity() => {}
                Err(err) => {
                    return Err(err.context(format!(
                        "host component plugin '{}' imports wasi:http, and this host's HTTP \
                         handler can neither withhold its client identity from the plugin nor \
                         guarantee it presents none",
                        self.id
                    )));
                }
            }
        }

        // Bind real ports before the first incarnation exists, so a conflict
        // fails the start with both holders named. Connections that arrive
        // before the guest listens wait out the readiness window.
        self.publish_declared_ports().await?;

        let (tx, rx) = tokio::sync::mpsc::channel(CAPABILITY_CHANNEL_CAPACITY);
        // Publish the sender and snapshot the bound workloads atomically (see
        // [`replay_snapshot`]); leftover binds (a stop()/start() cycle) replay,
        // while binds arriving from now on deliver through the channel.
        let replay = {
            let bound = self
                .state
                .bound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.state.tx.store(Some(Arc::new(tx)));
            replay_snapshot(&bound, self.lifecycle.as_deref())
        };

        let supervisor = tokio::spawn(run_supervisor(
            self.runtime.clone(),
            self.capability_funcs.clone(),
            self.lifecycle.clone(),
            self.secret_source.clone(),
            Arc::clone(&self.state),
            self.max_restarts,
            Arc::clone(&self.published),
            replay,
            rx,
        ));
        *self
            .state
            .supervisor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(supervisor);
        debug!(id = self.id, "started host component plugin");
        Ok(())
    }

    async fn on_workload_bind(
        &self,
        workload: &UnresolvedWorkload,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let Some(lifecycle) = &self.lifecycle else {
            if let Some(key) = interfaces
                .iter()
                .flat_map(|iface| &iface.config)
                .find_map(|(key, value)| value.is_secret().then_some(key))
            {
                anyhow::bail!(
                    "host component plugin '{}' exports no workload-lifecycle, so it cannot read \
                     the secret in `{key}`",
                    self.id
                );
            }
            return Ok(());
        };
        let info = Arc::new(bind_info(
            self.id,
            workload,
            &interfaces,
            lifecycle.takes_secrets,
        )?);
        let workload_id: Arc<str> = Arc::from(workload.id());
        let lease = BindLease::acquire(&self.state, &workload_id)?;
        // Record the workload and read the current sender (as an incarnation
        // handle) under one `bound` lock: the supervisor swaps incarnations
        // under the same lock (see [`replay_snapshot`]), so this bind is either
        // in the next replay snapshot (and this send targets the previous, dead
        // channel) or delivered through the live channel — never both.
        // Recording before delivery also means a restart DURING the call
        // replays the bind (the hook is idempotent); rolled back below on
        // failure.
        let sender_arc = {
            let mut bound = self
                .state
                .bound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            bound.insert(Arc::clone(&workload_id), Arc::clone(&info));
            self.state.sender_arc()
        };
        let Some(sender_arc) = sender_arc else {
            self.state.forget_workload(&workload_id);
            return Err(anyhow::anyhow!(
                "host component plugin '{}' is not running",
                self.id
            ));
        };

        // Enqueue the bind. A send timeout / closed channel means it never
        // reached the guest (tokio's bounded send does not enqueue a dropped
        // send), so no hook is running — forget the workload and fail, no
        // unbind needed.
        let (reply_rx, call) = match send_lifecycle_job(
            &sender_arc,
            &self.state,
            lifecycle,
            &lifecycle.bind,
            info.relocate(),
            &workload_id,
            Some(info.generation.clone()),
        )
        .await
        {
            Ok(sent) => sent,
            Err(e) => {
                self.state.forget_workload(&workload_id);
                return Err(e.context(format!(
                    "failed to deliver workload bind to host component plugin '{}'",
                    self.id
                )));
            }
        };

        // Await the reply, but keep the receiver if it times out: we cannot
        // cancel a running guest hook, so on timeout the bind is still in
        // flight. Fail the deploy now and defer the rollback unbind until the
        // hook actually returns — guaranteeing bind-then-unbind ordering so
        // whatever it provisions late is still reclaimed (see
        // [`spawn_deferred_unbind`]).
        let failure = match await_bind_reply(reply_rx, call, &self.state, &info.generation).await {
            BindReply::Completed(Ok(results)) => match decode_bind_reply(&results) {
                Ok(Ok(())) => {
                    debug!(id = self.id, %workload_id, "workload bound to host component plugin");
                    return Ok(());
                }
                Ok(Err(msg)) => {
                    let msg = info.rejection_message(msg);
                    anyhow::anyhow!(
                        "host component plugin '{}' rejected workload '{workload_id}': {msg}",
                        self.id
                    )
                }
                // The error quotes the guest's payload.
                Err(_) if info.has_secrets() => anyhow::anyhow!(
                    "host component plugin '{}' returned a malformed on-workload-bind reply; \
                     its payload is withheld because the bind carried secrets",
                    self.id
                ),
                Err(e) => anyhow::Error::from(e).context(format!(
                    "host component plugin '{}' returned a malformed on-workload-bind reply",
                    self.id
                )),
            },
            BindReply::Completed(Err(e)) => e.context(format!(
                "failed to deliver workload bind to host component plugin '{}'",
                self.id
            )),
            BindReply::TimedOut(pending) => {
                self.state.forget_workload(&workload_id);
                let _cleanup = spawn_deferred_unbind(
                    pending,
                    Arc::clone(&workload_id),
                    Arc::clone(lifecycle),
                    Arc::clone(&self.state),
                    lease,
                );
                return Err(anyhow::anyhow!(
                    "on-workload-bind to host component plugin '{}' timed out; deploy failed, \
                     cleanup deferred until the hook returns",
                    self.id
                ));
            }
        };

        // The bind returned (rejection, malformed reply, or a delivery error
        // after the hook ran): the hook is no longer in flight, so roll back
        // immediately with a best-effort unbind.
        if let Err(e) = remove_and_unbind(&self.state, lifecycle, &workload_id).await {
            let err = info.scrub(e);
            warn!(id = self.id, %workload_id, err = %format!("{err:#}"), "post-failure unbind not delivered");
        }
        Err(info.scrub(failure))
    }

    async fn on_workload_item_bind<'a>(
        &self,
        item: &mut WorkloadItem<'a>,
        interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        let workload_id: Arc<str> = Arc::from(item.workload_id());
        let Err(e) = self.wire_workload_item(item, interfaces) else {
            return Ok(());
        };
        // However this item bind failed, the bind delivered in
        // `on_workload_bind` has to come back off: the engine's bind-failure
        // cleanup only unbinds plugins whose item binds ALL succeeded, and a
        // plugin failing its own item bind is not yet on that list. Left
        // undone, the workload stays in the replay set and its bind is
        // re-delivered to every later incarnation of a plugin it never
        // deployed against.
        if let Some(lifecycle) = &self.lifecycle
            && let Err(unbind_err) = remove_and_unbind(&self.state, lifecycle, &workload_id).await
        {
            warn!(
                id = self.id,
                %workload_id,
                err = %unbind_err,
                "item-bind rollback unbind not delivered"
            );
        }
        Err(e)
    }

    async fn on_workload_resolved(
        &self,
        workload: &ResolvedWorkload,
        component_id: &str,
    ) -> anyhow::Result<()> {
        if self.state.workload_calls.is_empty() {
            return Ok(());
        }
        self.state
            .workload_calls
            .register(workload, component_id)
            .await
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Drop the routes into this workload first: its stores and warm
        // instances go away with it, and an unbind hook below may run for a
        // while.
        self.state.workload_calls.unregister(workload_id);

        let Some(lifecycle) = &self.lifecycle else {
            return Ok(());
        };
        // Best-effort by design: the workload is going away regardless, and if
        // the plugin is stopped or restarting its per-workload state is already
        // gone with the store.
        let workload_id: Arc<str> = Arc::from(workload_id);
        match remove_and_unbind(&self.state, lifecycle, &workload_id).await {
            Ok(()) => {
                debug!(id = self.id, %workload_id, "workload unbound from host component plugin");
            }
            Err(e) => {
                warn!(
                    id = self.id,
                    %workload_id,
                    err = %e,
                    "failed to deliver workload unbind to host component plugin (best-effort)"
                );
            }
        }
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        // Close the real listeners first: past this point there is no
        // incarnation to splice into, so an accepted connection would only wait
        // out a readiness window that cannot be met. Closing each
        // `PublishedPort` also releases its port-table reservation once its
        // socket is closed.
        let published = std::mem::take(
            &mut *self
                .published
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        crate::host::ports::close_all(published).await;

        // Clearing the sender closes the current incarnation's channel, ending
        // the TriggerService's serve loop and letting the supervisor exit cleanly; the
        // registry goes with it (the driver's tasks retire their jobs as they end).
        // Cleared under the `bound` lock so it cannot interleave with the
        // supervisor's restart republish, which re-checks the sender under the
        // same lock — otherwise a republish racing this clear could leave a
        // "stopped" plugin with a live sender.
        {
            let _bound = self
                .state
                .bound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.state.tx.store(None);
        }
        self.state.registry.store(None);
        let supervisor = self
            .state
            .supervisor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut handle) = supervisor
            && tokio::time::timeout(crate::timeouts::plugin_stop(), &mut handle)
                .await
                .is_err()
        {
            // The supervisor owns the driver, so aborting it also cancels the store.
            warn!(
                id = self.id,
                "host component plugin supervisor did not stop in time; aborting it"
            );
            handle.abort();
            // Cancellation is complete only after the task has dropped its store.
            // Keep the caller's TLS policy installed until then.
            let _ = handle.await;
        }
        // Last: until the plugin has stopped it may still be sending, and must
        // not fall back to the host's default TLS while it does.
        if self.http_tls
            && let Some(handler) = self.http_handler()
        {
            let _ = handler
                .egress()
                .set_caller_tls(&plugin_egress_caller(self.id), None);
        }
        debug!(id = self.id, "stopped host component plugin");
        Ok(())
    }
}

/// A WIT package that's part of the WASI base linked unconditionally into
/// every plugin store by [`Engine::prepare_host_component`] (`wasi:io`,
/// `wasi:filesystem`, `wasi:clocks`, `wasi:random`, `wasi:cli`,
/// `wasi:sockets`), plus `wasi:http` (linked whenever the component uses it).
/// An import in one of these packages is never a candidate for native-builtin
/// resolution below — it's already satisfied. `wasi:cli/run` is the one
/// exception within them: a component exports it, the host never serves it.
fn is_base_wasi(wit: &WitInterface) -> bool {
    wit.namespace == "wasi"
        && crate::wit::WASI_BASE_PACKAGES.contains(&wit.package.as_str())
        && !wit.is_cli_run()
}

/// Resolve a plugin's remaining unsatisfied imports against the host's native
/// (non-component) plugins — `config`, `secrets`, `keyvalue`, and so on — and
/// wire them into `linker`. Delivers this plugin's own resolved bind-time
/// `config` to whichever natives it imports via the same `on-workload-bind`
/// hook a workload gets, by representing the plugin as a synthetic
/// single-component workload purely to reuse `bind_plugins`'s matching and
/// rollback logic — never by writing `config` to a file the plugin reads.
///
/// Natives file that bind-time state under the synthetic workload's id, which
/// is the plugin id. It cannot collide with a real workload's state because
/// the host refuses to start a workload whose id is a registered plugin id
/// (`Host::workload_reserve`).
///
/// `native_plugins` must already exclude every [`ComponentHostPlugin`] (this
/// plugin's own natural self-imports are handled separately, before this
/// runs): a loading plugin may depend on host natives fully, but never on
/// another component plugin, so there is no cycle to detect, only natives to
/// resolve.
async fn link_native_imports(
    engine: &Engine,
    id: &str,
    component: &Component,
    linker: Linker<SharedCtx>,
    already_linked: &std::collections::HashSet<Arc<str>>,
    native_plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    config: &HashMap<String, String>,
) -> anyhow::Result<Linker<SharedCtx>> {
    // Merge same-instance imports (e.g. `wasmcloud:secrets/store` and
    // `wasmcloud:secrets/reveal` are two separate introspected imports but one
    // logical binding) before attaching `config`, mirroring
    // `WorkloadMetadata::world()`'s own import merge — otherwise each would
    // carry its own copy of the plugin's whole config and collide as two
    // bindings setting the same keys.
    let mut merged: HashMap<String, WitInterface> = HashMap::new();
    for imported in introspect_imports(component)? {
        if already_linked.contains(&imported.name) {
            continue;
        }
        let wit = imported.wit;
        if is_reserved(&wit) || is_base_wasi(&wit) {
            continue;
        }
        merged
            .entry(wit.instance())
            .and_modify(|existing| {
                existing.merge(&wit);
            })
            .or_insert(wit);
    }
    let native_imports: Vec<WitInterface> = merged
        .into_values()
        .map(|mut wit| {
            wit.config = config.clone().into();
            wit
        })
        .collect();
    if native_imports.is_empty() {
        return Ok(linker);
    }

    let mut plugin_component = WorkloadComponent::new(
        id,
        id,
        id,
        id,
        component.clone(),
        linker,
        Vec::new(),
        LocalResources::default(),
        Arc::new(std::sync::Mutex::new(loopback::Network::default())),
        InstancePolicy::Ephemeral,
    );
    // `WorkloadComponent::new` always mints its own fresh random component
    // id, the same as it would for a real workload component instance. But
    // this synthetic component stands in for the plugin's own real running
    // store, which self-identifies as `id` (`build_plugin_store` below) —
    // and natives that key bind-time state by component id (e.g.
    // `DynamicConfig`'s `wasi:config` store) must see that same `id` here,
    // or the plugin's own runtime lookups miss everything resolved at bind
    // time.
    let component_id: Arc<str> = Arc::from(id);
    plugin_component.metadata.id = Arc::clone(&component_id);

    // The engine's `wasi:tls` setting, which this plugin's store links by, so
    // its imports are not warned about as a capability the host turned off.
    let mut synthetic =
        UnresolvedWorkload::new(id, id, id, None, [plugin_component], native_imports)
            .with_wasi_tls(engine.wasi_tls_enabled());
    // No operator bindings: a plugin's own native imports are configured by the
    // plugin entry's `config`, delivered through `on-workload-bind`, not by a
    // workload naming a binding. That config is the operator's, so it may set
    // the keys a native plugin keeps from workloads under `deny`. It is also
    // shared by every import, so no one native's closed schema can judge it.
    let operator_config = crate::plugin::PluginBindings::new()
        .with_default_workload_config(crate::plugin::WorkloadConfigPolicy::Allow);
    synthetic
        .bind_plugins(native_plugins, &operator_config)
        .await
        .with_context(|| {
            format!("failed to resolve native capability imports for plugin '{id}'")
        })?;

    let mut plugin_component = synthetic
        .take_component(&component_id)
        .context("plugin's own synthetic workload component vanished during binding")?;
    Ok(std::mem::replace(
        plugin_component.metadata.linker()?,
        Linker::new(engine.inner()),
    ))
}

/// The host-invoked exports a plugin may provide besides its capabilities.
type HostInvokedExports = (Option<LifecycleFuncs>, Option<Arc<str>>);

/// Partition a plugin component's exports: the reserved `wasmcloud:host`
/// lifecycle and secret-source interfaces are host-invoked contracts and
/// `wasi:cli/run` is the plugin's own run loop, while everything else is a
/// capability workloads may import. The flag reports whether that run loop is
/// present.
fn introspect_capability_exports(
    id: &str,
    component: &Component,
) -> anyhow::Result<(Vec<ExportedInterface>, HostInvokedExports, bool)> {
    let mut lifecycle = None;
    let mut secret_source = None;
    let mut exports = Vec::new();
    let mut exports_cli_run = false;
    for export in introspect_exports(component)? {
        if export.wit.is_cli_run() {
            // The plugin's own run loop, not a capability it serves. Advertised
            // as one it would take the routing that belongs to the workload's
            // own `run` component.
            exports_cli_run = true;
            continue;
        }
        if is_reserved(&export.wit) {
            // Matched by interface name, not the exact `export.name` string —
            // `wasmcloud:host` is versioned as one package, so a patch bump
            // anywhere in it must not break a plugin built against the
            // previous patch version of an interface it already exports.
            if export.wit.interfaces.contains(HOST_LIFECYCLE_EXPORT) {
                let takes_secrets = imports_binding_secrets(component);
                lifecycle = Some(lifecycle_funcs(id, export, takes_secrets)?);
            } else if export.wit.interfaces.contains(HOST_SECRET_SOURCE_EXPORT) {
                check_secret_source_export(id, &export)?;
                secret_source = Some(export.name);
            } else {
                anyhow::bail!(
                    "host component plugin '{id}' exports reserved host interface {}",
                    export.name
                );
            }
        } else {
            exports.push(export);
        }
    }
    Ok((exports, (lifecycle, secret_source), exports_cli_run))
}

/// Refuses a capability export whose `stream<T>`/`future<T>` payload the host
/// cannot copy between the plugin's store and a caller's, so the plugin fails
/// to load instead of every call that carries one faulting the instance.
/// Resource handles are left to the resource bridge.
fn check_export_payloads(
    id: &str,
    exports: &[ExportedInterface],
    payloads: &crate::engine::stream_payload::StreamPayloads,
) -> anyhow::Result<()> {
    for export in exports {
        for func in &export.funcs {
            let unbridgeable = func
                .param_tys
                .iter()
                .chain(func.result_tys.iter())
                .find_map(|ty| unbridgeable_payload(ty, payloads));
            if let Some(payload) = unbridgeable {
                anyhow::bail!(
                    "host component plugin '{id}' exports {}#{}, whose signature carries a \
                     `stream<T>`/`future<T>` of {payload:?}, which cannot cross the boundary \
                     between a plugin's store and a caller's; an application-defined payload \
                     needs `Engine::stream_payloads().register`",
                    export.name,
                    func.name
                );
            }
        }
    }
    Ok(())
}

/// The first `stream<T>`/`future<T>` payload in `ty` that `payloads` cannot
/// relocate.
fn unbridgeable_payload(
    ty: &Type,
    payloads: &crate::engine::stream_payload::StreamPayloads,
) -> Option<Type> {
    match ty {
        Type::Stream(stream) => stream.ty().filter(|t| !payloads.supports(t)),
        Type::Future(future) => future.ty().filter(|t| !payloads.supports(t)),
        Type::List(list) => unbridgeable_payload(&list.ty(), payloads),
        Type::FixedLengthList(list) => unbridgeable_payload(&list.ty(), payloads),
        Type::Option(option) => unbridgeable_payload(&option.ty(), payloads),
        Type::Tuple(tuple) => tuple
            .types()
            .find_map(|t| unbridgeable_payload(&t, payloads)),
        Type::Record(record) => record
            .fields()
            .find_map(|f| unbridgeable_payload(&f.ty, payloads)),
        Type::Variant(variant) => variant
            .cases()
            .find_map(|c| c.ty.and_then(|t| unbridgeable_payload(&t, payloads))),
        Type::Result(result) => result
            .ok()
            .and_then(|t| unbridgeable_payload(&t, payloads))
            .or_else(|| {
                result
                    .err()
                    .and_then(|t| unbridgeable_payload(&t, payloads))
            }),
        Type::Map(map) => unbridgeable_payload(&map.key(), payloads)
            .or_else(|| unbridgeable_payload(&map.value(), payloads)),
        _ => None,
    }
}

/// Whether an import is already accounted for by something other than a
/// workload: an interface the plugin exports itself (a self-import), the WASI
/// base, or the reserved `wasmcloud:host` package.
fn is_self_satisfied(imported: &ExportedInterface, exports: &[ExportedInterface]) -> bool {
    exports.iter().any(|e| e.name == imported.name)
        || is_reserved(&imported.wit)
        || is_base_wasi(&imported.wit)
}

/// Whether the plugin declares that it calls workloads, by importing
/// `wasmcloud:host/workload-call`.
///
/// This is what opens its import surface: only a plugin that says it calls
/// workloads may have an otherwise-unsatisfiable import answered by a workload
/// export. Without it every import must resolve to the plugin's own exports,
/// the WASI base, or a native — and one that does not fails the load in
/// [`link_native_imports`], naming the missing built-in.
///
/// Matched on the interface name within the reserved package rather than the
/// exact import string, so a `wasmcloud:host` patch bump does not change what a
/// plugin built against the previous one declares.
fn declares_workload_calls(imports: &[ExportedInterface]) -> bool {
    imports.iter().any(|imported| {
        is_reserved(&imported.wit) && imported.wit.interfaces.contains("workload-call")
    })
}

/// The plugin's imports that a *workload* must export, in the order the
/// component declares them.
///
/// An import lands here only when the plugin [`declares_workload_calls`] and
/// nothing else can satisfy it: it is not [`is_self_satisfied`], and no native
/// plugin *provides* it. Natives win, so a built-in's interface is never handed
/// to a workload instead.
///
/// The native check is per import and asks what a native provides (its world's
/// imports), not what it mentions. That is what lets a plugin importing both
/// `wasmcloud:messaging/consumer` and `handler` get `consumer` from the native
/// and `handler` from a workload — the split the native messaging plugin itself
/// has.
///
/// An import no workload ever exports is reported to the plugin as
/// `not-exported` on the call that needs it, naming the interface.
fn classify_workload_imports(
    id: &str,
    component: &Component,
    exports: &[ExportedInterface],
    native_plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    payloads: &crate::engine::stream_payload::StreamPayloads,
) -> anyhow::Result<Vec<ExportedInterface>> {
    let imports = introspect_imports(component)?;
    if !declares_workload_calls(&imports) {
        return Ok(Vec::new());
    }
    let native_worlds: Vec<WitWorld> = native_plugins.values().map(|p| p.world()).collect();

    let mut workload_imports = Vec::new();
    for imported in imports {
        if is_self_satisfied(&imported, exports)
            || native_worlds
                .iter()
                .any(|world| world.provides(&imported.wit))
        {
            continue;
        }
        anyhow::ensure!(
            imported.wit.name.is_none(),
            "host component plugin '{id}' imports {} under an `(implements ..)` label, but no \
             host built-in serves it, so a workload export would have to — and a workload's \
             export carries no label to route by. Import the interface directly instead.",
            imported.name
        );
        anyhow::ensure!(
            imported.resources.is_empty(),
            "host component plugin '{id}' imports {} for a workload to export, but the interface \
             defines resource types, which cannot cross the boundary between a plugin's store \
             and a workload's",
            imported.name
        );
        // The interface may define no resource of its own and still name one in
        // a signature — a `borrow<session>` from a sibling `types` interface, or
        // a `wasi:io` stream. Classify every function the way the call itself
        // will be classified, so an unbridgeable signature is one clear failure
        // when the plugin loads rather than a deploy failure in every workload
        // that exports the interface.
        for func in &imported.funcs {
            anyhow::ensure!(
                crate::engine::linked_call::types_are_bridge_safe(&func.param_tys, payloads)
                    && crate::engine::linked_call::types_are_bridge_safe(
                        &func.result_tys,
                        payloads
                    ),
                "host component plugin '{id}' imports {}#{} for a workload to export, but its \
                 signature carries a handle that cannot cross the boundary between a plugin's \
                 store and a workload's; only plain values, `stream<T>`, and `future<T>` can; \
                 a `stream<T>`/`future<T>` of an application-defined payload needs \
                 `Engine::stream_payloads().register`",
                imported.name,
                func.name
            );
            anyhow::ensure!(
                workload_call::error_shape(&func.result_tys).is_some(),
                "host component plugin '{id}' imports {}#{} for a workload to export, but it \
                 returns nothing the host can report a failure through. Such a call reaches \
                 another workload's guest, which can trap or stop mid-call, and the host will \
                 not take the plugin down for it — so the signature has to be able to say so. \
                 Return a `result` whose error arm the host can build: \
                 `wasmcloud:host/types.{{call-error}}` for the structured form (recommended), a \
                 plain `string`, the interface's own error type so long as one of its cases \
                 carries nothing, a `string`, or an `option<string>`, or a payload-less error arm \
                 (`result<T>` or `result`).",
                imported.name,
                func.name
            );
        }
        debug!(
            id,
            interface = %imported.name,
            "host component plugin import will be served by a workload export"
        );
        workload_imports.push(imported);
    }
    Ok(workload_imports)
}

/// Wire the plugin store's linker and pre-instantiate the component against it.
/// This is the single place that declares the plugin's whole import surface:
///
/// - the WASI (and `wasi:http`) base, from [`Engine::prepare_host_component`];
/// - the `wasmcloud:host` identity/cancel/workload/binding-secrets imports
///   (unused unless the plugin imports them);
/// - a route back to the plugin's own capability channel for any interface it
///   both imports and exports (a self-import);
/// - a route out to a workload's export for every import
///   [`classify_workload_imports`] found no other provider for;
/// - every other capability import, resolved against the host's native
///   plugins ([`link_native_imports`]) — never against another component
///   plugin.
#[allow(clippy::too_many_arguments)]
async fn build_plugin_linker(
    engine: &Engine,
    id: &str,
    component: &Component,
    mut linker: Linker<SharedCtx>,
    exports: &[ExportedInterface],
    state: &Arc<ComponentHostPluginState>,
    native_plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    config: &HashMap<String, String>,
    has_caller_identity: bool,
) -> anyhow::Result<InstancePre<SharedCtx>> {
    let imported_interfaces = introspect_imports(component)?;
    if has_caller_identity {
        for imported in &imported_interfaces {
            if imported.wit.name.is_none()
                && imported.wit.namespace == "wasi"
                && imported.wit.package == "http"
                && imported
                    .wit
                    .version
                    .as_ref()
                    .is_some_and(|version| version.major == 0 && version.minor == 3)
                && imported.wit.interfaces.contains("client")
            {
                caller_egress::add_delegated_http_to_linker(&mut linker, &imported.name)?;
            }
        }
    }
    install_host_identity(&mut linker, state)
        .with_context(|| format!("failed to install host identity on plugin '{id}'"))?;
    install_host_cancel(&mut linker, state)
        .with_context(|| format!("failed to install host cancel on plugin '{id}'"))?;
    install_host_workload(&mut linker, state)
        .with_context(|| format!("failed to install host workload targeting on plugin '{id}'"))?;
    install_host_binding_secrets(&mut linker, state)
        .with_context(|| format!("failed to install host binding secrets on plugin '{id}'"))?;

    let mut linked = std::collections::HashSet::new();
    for imported in imported_interfaces {
        // A self-import, plain or under a label, is the plugin calling its own
        // capability: it carries no binding, and routes to the export by the
        // export's name whatever the import is called.
        let own = exports.iter().find(|e| {
            e.wit.same_package(&imported.wit)
                && e.wit
                    .interfaces
                    .iter()
                    .any(|i| imported.wit.interfaces.contains(i))
        });
        if let Some(own) = own {
            add_capabilities_to_linker(&mut linker, state, own, imported.wit.name.as_deref(), None)
                .with_context(|| {
                    format!(
                        "failed to wire self-import {} on plugin '{id}'",
                        imported.name
                    )
                })?;
            linked.insert(Arc::clone(&imported.name));
        }
    }
    for imported in state.workload_calls.imports() {
        add_workload_calls_to_linker(&mut linker, state, imported).with_context(|| {
            format!(
                "failed to wire workload-served import {} on plugin '{id}'",
                imported.name
            )
        })?;
        linked.insert(Arc::clone(&imported.name));
    }

    let linker = link_native_imports(
        engine,
        id,
        component,
        linker,
        &linked,
        native_plugins,
        config,
    )
    .await?;

    linker
        .instantiate_pre(component)
        .map_err(anyhow::Error::from)
        .context("failed to pre-instantiate host component plugin")
}

/// Interface name of the host identity import a plugin may use to partition
/// state by caller.
const HOST_IDENTITY_INTERFACE: &str = "wasmcloud:host/identity@0.1.0";

/// The caller's active task group, or `None` if no guest task group is entered.
fn caller_root_task(state: &ComponentHostPluginState) -> Option<TaskGroupId> {
    state.registry()?.current_task_group()
}

/// Install the `wasmcloud:host/identity` import on the plugin's own linker:
/// no-argument funcs describing the caller whose capability call is currently
/// running (its workload, component and binding). Each reads the active task
/// group tracked by the current incarnation's [`JobRegistry`], so the answer is
/// exact even while calls from other workloads interleave. A plugin that
/// imports the interface can thereby partition its state per caller; a plugin
/// that does not import it leaves these definitions unused.
fn install_host_identity(
    linker: &mut Linker<SharedCtx>,
    state: &Arc<ComponentHostPluginState>,
) -> anyhow::Result<()> {
    let mut instance = linker
        .instance(HOST_IDENTITY_INTERFACE)
        .map_err(|e| e.context("failed to open the host identity linker instance"))?;

    let workload_state = Arc::clone(state);
    instance
        .func_new("get-workload-id", move |_store, _ty, _params, results| {
            let root = caller_root_task(&workload_state);
            let id = root
                .and_then(|task| workload_state.registry()?.caller_for_task(task))
                .and_then(|c| Some(c.workload()?.workload_id.to_string()))
                .unwrap_or_default();
            if let Some(slot) = results.first_mut() {
                *slot = Val::String(id);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/identity#get-workload-id"))?;
    let component_state = Arc::clone(state);
    instance
        .func_new("get-component-id", move |_store, _ty, _params, results| {
            let root = caller_root_task(&component_state);
            // `get-component-id` returns a bare `string`, so "there is no
            // component" has no representation of its own — a lifecycle
            // hook (`component_id: None`) and an unresolvable caller both
            // collapse to the empty string here, at the WIT boundary and
            // nowhere earlier. Widening this to `option<string>` would
            // break the released `wasmcloud:host/identity`; until then a
            // plugin must read `workload-info` inside a hook rather than
            // ask who is calling.
            let id = root
                .and_then(|task| component_state.registry()?.caller_for_task(task))
                .and_then(|c| c.workload()?.component_id.clone())
                .map(|id| id.to_string())
                .unwrap_or_default();
            if let Some(slot) = results.first_mut() {
                *slot = Val::String(id);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/identity#get-component-id"))?;
    let binding_state = Arc::clone(state);
    instance
        .func_new("get-binding-name", move |_store, _ty, _params, results| {
            let root = caller_root_task(&binding_state);
            // `option<string>`: a plain import genuinely has no binding,
            // and that is the common case rather than a degradation.
            let binding = root
                .and_then(|task| binding_state.registry()?.caller_for_task(task))
                .and_then(|c| c.workload()?.binding.clone())
                .map(|name| Box::new(Val::String(name.to_string())));
            if let Some(slot) = results.first_mut() {
                *slot = Val::Option(binding);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/identity#get-binding-name"))?;
    Ok(())
}

/// Interface name of the host import a plugin reads its bindings' secrets
/// through, and its bare name, matched against the plugin's imports.
const HOST_BINDING_SECRETS_INTERFACE: &str = "wasmcloud:host/binding-secrets@0.1.6";
const HOST_BINDING_SECRETS: &str = "binding-secrets";

/// Whether the plugin imports `wasmcloud:host/binding-secrets`, read from its
/// import names alone.
fn imports_binding_secrets(component: &Component) -> bool {
    component
        .component_type()
        .imports(component.engine())
        .any(|(name, _)| {
            let wit = WitInterface::from(name);
            is_reserved(&wit) && wit.interfaces.contains(HOST_BINDING_SECRETS)
        })
}

/// Install the `wasmcloud:host/binding-secrets` import on the plugin's own
/// linker. `get` answers only inside `on-workload-bind`: the caller's root
/// task must be a lifecycle call, which carries no component, for a workload
/// still in `bound`. A plugin that does not import it leaves it unused.
fn install_host_binding_secrets(
    linker: &mut Linker<SharedCtx>,
    state: &Arc<ComponentHostPluginState>,
) -> anyhow::Result<()> {
    let mut instance = linker
        .instance(HOST_BINDING_SECRETS_INTERFACE)
        .map_err(|e| e.context("failed to open the host binding-secrets linker instance"))?;
    let state = Arc::clone(state);
    instance
        .func_new("get", move |mut store, _ty, params, results| {
            let (namespace, package, name) = match params {
                [
                    Val::String(namespace),
                    Val::String(package),
                    Val::Option(name),
                ] => {
                    let name = match name.as_deref() {
                        None => None,
                        Some(Val::String(name)) => Some(name.as_str()),
                        Some(_) => wasmtime::bail!("binding-secrets#get expects an option<string>"),
                    };
                    (namespace.as_str(), package.as_str(), name)
                }
                _ => wasmtime::bail!("binding-secrets#get expects a namespace, package and name"),
            };
            let caller =
                caller_root_task(&state).and_then(|task| state.registry()?.caller_for_task(task));
            let result = bound_secrets_for_caller(
                &state,
                caller.as_ref(),
                namespace,
                package,
                name,
                |secrets| binding_secret_handles(&mut store, secrets),
            )
            .map(|handles| Some(Box::new(Val::List(handles))))
            .map_err(|message| Some(Box::new(Val::String(message))));
            if let Some(slot) = results.first_mut() {
                *slot = Val::Result(result);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/binding-secrets#get"))?;
    Ok(())
}

fn binding_secret_handles(
    store: &mut StoreContextMut<'_, SharedCtx>,
    secrets: &[(String, crate::plugin::SecretValue)],
) -> Result<Vec<Val>, String> {
    let mut handles = Vec::with_capacity(secrets.len());
    for (key, value) in secrets {
        match secret_handle(store.as_context_mut(), value) {
            Ok(handle) => handles.push((key.clone(), handle)),
            Err(_) => {
                for (_, value) in handles {
                    if let Val::Resource(handle) = value
                        && let Ok(resource) = handle
                            .try_into_resource::<crate::plugin::wasmcloud_secrets::SecretState>(
                                store.as_context_mut(),
                            )
                    {
                        let _ = store.data_mut().table.delete(resource);
                    }
                }
                return Err("unable to allocate binding secret handles".to_string());
            }
        }
    }
    Ok(handles
        .into_iter()
        .map(|(key, handle)| Val::Tuple(vec![Val::String(key), handle]))
        .collect())
}

/// `read` applied, under the `bound` lock, to the secrets of `caller`'s
/// binding of `namespace:package` labeled `name`, or why there are none to
/// hand over.
fn bound_secrets_for_caller<T>(
    state: &ComponentHostPluginState,
    caller: Option<&CallerIdentity>,
    namespace: &str,
    package: &str,
    name: Option<&str>,
    read: impl FnOnce(&[(String, crate::plugin::SecretValue)]) -> Result<T, String>,
) -> Result<T, String> {
    let (workload_id, generation) = match caller.and_then(CallerIdentity::workload) {
        Some(workload) if workload.bind_generation.is_some() => {
            (&workload.workload_id, workload.bind_generation.as_ref())
        }
        _ => return Err("binding-secrets answers only inside on-workload-bind".to_string()),
    };
    let bound = state
        .bound
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(info) = bound.get(workload_id).filter(|info| {
        generation.is_some_and(|generation| generation.authorizes(&info.generation))
    }) else {
        return Err(format!("workload {workload_id} is not being bound"));
    };
    let Some(secrets) = info.secrets(namespace, package, name) else {
        let label = name.map(|n| format!(" labeled {n}")).unwrap_or_default();
        return Err(format!(
            "workload {workload_id} has no binding of {namespace}:{package}{label}"
        ));
    };
    read(secrets)
}

/// Interface name of the host cancel import a plugin may use to cancel one of its
/// own in-flight invocations.
const HOST_CANCEL_INTERFACE: &str = "wasmcloud:host/cancel@0.1.0";

/// Install the `wasmcloud:host/cancel` import on the plugin's own linker:
/// `current-job` returns the job the caller runs under (or `0`), `request-cancel`
/// marks a job when the requester shares its owner's workload, and `is-cancelled`
/// lets the running guest poll its own job. All resolve the caller's root guest
/// task against the current incarnation's [`JobRegistry`]; a plugin that does not
/// import the interface leaves them unused. See the module docs for the
/// cooperative-cancellation model.
fn install_host_cancel(
    linker: &mut Linker<SharedCtx>,
    state: &Arc<ComponentHostPluginState>,
) -> anyhow::Result<()> {
    let mut instance = linker
        .instance(HOST_CANCEL_INTERFACE)
        .map_err(|e| e.context("failed to open the host cancel linker instance"))?;

    let current_state = Arc::clone(state);
    instance
        .func_new("current-job", move |_store, _ty, _params, results| {
            let root = caller_root_task(&current_state);
            let job = root
                .and_then(|task| current_state.registry()?.job_for_task(task))
                .unwrap_or(0);
            if let Some(slot) = results.first_mut() {
                *slot = Val::U64(job);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/cancel#current-job"))?;
    let cancel_state = Arc::clone(state);
    instance
        .func_new("request-cancel", move |_store, _ty, params, results| {
            let job = match params.first() {
                Some(Val::U64(job)) => *job,
                _ => wasmtime::bail!("request-cancel expects a single u64 job id"),
            };
            let root = caller_root_task(&cancel_state);
            let accepted = match (root, cancel_state.registry()) {
                (Some(task), Some(registry)) => match registry.caller_for_task(task) {
                    Some(requester) => registry.request_cancel(job, &requester),
                    None => false,
                },
                _ => false,
            };
            if let Some(slot) = results.first_mut() {
                *slot = Val::Bool(accepted);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/cancel#request-cancel"))?;
    let is_cancelled_state = Arc::clone(state);
    instance
        .func_new("is-cancelled", move |_store, _ty, _params, results| {
            let root = caller_root_task(&is_cancelled_state);
            let cancelled = root
                .and_then(|task| {
                    let registry = is_cancelled_state.registry()?;
                    let job = registry.job_for_task(task)?;
                    Some(registry.is_cancelled(job))
                })
                .unwrap_or(false);
            if let Some(slot) = results.first_mut() {
                *slot = Val::Bool(cancelled);
            }
            Ok(())
        })
        .map_err(|e| e.context("failed to define wasmcloud:host/cancel#is-cancelled"))?;
    Ok(())
}

/// Add this plugin's capability for `iface` to `linker` — the cross-store
/// counterpart of a Rust `HostPlugin`'s `add_to_linker`. Where `add_to_linker`
/// installs host functions that run in the caller's own store, these
/// `func_new_concurrent` shims route each call across the store boundary to the
/// plugin's persistent store via the channel held by `state`. Used on a
/// workload's linker ([`ComponentHostPlugin::on_workload_item_bind`]) and on the
/// plugin's own linker for self-imports ([`build_plugin_linker`]).
///
/// `label` is the `(implements ..)` name the caller imports the interface
/// under, if any: the component model names such an import by its label, so
/// that is the linker instance defined, and `iface.name` otherwise. `binding`
/// rides along on every routed call for `wasmcloud:host/identity#get-binding-name`.
/// The plugin's own instance is always addressed by `iface.name`.
fn add_capabilities_to_linker(
    linker: &mut Linker<SharedCtx>,
    state: &Arc<ComponentHostPluginState>,
    iface: &ExportedInterface,
    label: Option<&str>,
    binding: Option<Arc<str>>,
) -> anyhow::Result<()> {
    let instance_name = label.unwrap_or(&iface.name);
    let mut linker_instance = linker
        .instance(instance_name)
        .map_err(|e| e.context(format!("failed to open linker instance {instance_name}")))?;

    // Register each resource the interface defines as a cross-store proxy. A
    // caller holds an opaque proxy; dropping it here routes a drop of the real
    // resource back to the plugin store. (Methods/constructors/statics are
    // ordinary functions, installed below.)
    for resource in &iface.resources {
        let state = Arc::clone(state);
        linker_instance
            .resource(
                resource.as_ref(),
                resource_bridge::proxy_resource_type(),
                move |store, rep| drop_proxy_resource(store, &state, rep),
            )
            .map_err(|e| {
                e.context(format!(
                    "failed to register proxied resource {instance_name}/{resource}"
                ))
            })?;
    }

    for func in &iface.funcs {
        let state = Arc::clone(state);
        let interface = Arc::clone(&iface.name);
        let call_binding = binding.clone();
        let func_name = Arc::clone(&func.name);
        let param_tys = Arc::clone(&func.param_tys);
        let result_tys = Arc::clone(&func.result_tys);

        linker_instance
            .func_new_concurrent(
                func.name.as_ref(),
                move |accessor, _func_ty, params: &[Val], results: &mut [Val]| {
                    let state = Arc::clone(&state);
                    let interface = Arc::clone(&interface);
                    let binding = call_binding.clone();
                    let func = Arc::clone(&func_name);
                    let param_tys = Arc::clone(&param_tys);
                    let result_tys = Arc::clone(&result_tys);
                    Box::pin(async move {
                        route_capability_call(
                            accessor, &state, interface, binding, func, params, &param_tys,
                            result_tys, results,
                        )
                        .await
                    })
                },
            )
            .map_err(|e| {
                e.context(format!(
                    "failed to install capability shim for {instance_name}/{}",
                    func.name
                ))
            })?;
    }
    Ok(())
}

/// A caller dropped its proxy for a plugin resource: read the proxy's id out of
/// the caller table, then route a drop of the real resource to the plugin store.
///
/// A resource destructor has its caller's store to itself until it returns, so
/// nothing else in that store runs in the meantime, and a plugin that is busy,
/// restarting or stuck would stall every task in it. The drop is therefore
/// handed over without waiting: see [`route_proxy_drop`].
fn drop_proxy_resource(
    mut store: StoreContextMut<'_, SharedCtx>,
    state: &ComponentHostPluginState,
    rep: u32,
) -> wasmtime::Result<()> {
    let proxy = store
        .data_mut()
        .table
        .delete(Resource::<ProxyResource>::new_own(rep))?;
    route_proxy_drop(state.sender_arc().as_deref(), proxy);
    Ok(())
}

/// Hand the drop of `proxy`'s real resource to its plugin, without waiting for
/// the plugin to act on it.
///
/// The job is put on the plugin's queue, which is all the ordering a drop
/// needs: the plugin takes jobs in order and runs the destructor before it
/// reads the next one, so the drop still lands before any call this caller
/// makes afterwards.
///
/// A queue with no room is not waited on either. The proxy is dropped armed
/// instead, and the store that owns the resource releases it from its own
/// cleanup task. That destructor may then run ahead of calls still queued, none
/// of which can be using the resource: a handle cannot be dropped while it is
/// lent to a call.
fn route_proxy_drop(sender: Option<&CapabilitySender>, mut proxy: ProxyResource) {
    // The store that owned the resource is gone, and the resource with it. A
    // restarted plugin has a queue again, but nothing behind this id to drop.
    if proxy.owner_gone() {
        return;
    }
    // A stopped plugin has no queue; dropping the proxy armed covers a store
    // that is still shutting down.
    let Some(sender) = sender else {
        return;
    };
    // Nothing reads the reply: it reports that the drop was staged, which the
    // queue's order already guarantees.
    let (reply, _) = tokio::sync::oneshot::channel();
    let job = CapabilityJob::DropResource {
        proxy_id: proxy.proxy_id,
        reply,
    };
    if sender.try_send(job).is_ok() {
        proxy.disarm();
    }
}

/// Route one capability call from a workload store to the persistent plugin
/// store.
///
/// Arguments are extracted in the caller store (handle-free values copied;
/// `stream`/`future` handles relocated), sent over the current incarnation's
/// channel, and the plugin's relocated results are injected back into the
/// caller's results slots. The `extract → await → inject` ordering keeps each
/// `Accessor::with` borrow in a discrete sync block, never held across the
/// await.
#[allow(clippy::too_many_arguments)]
async fn route_capability_call(
    accessor: &Accessor<SharedCtx>,
    state: &ComponentHostPluginState,
    interface: Arc<str>,
    binding: Option<Arc<str>>,
    func: Arc<str>,
    params: &[Val],
    param_tys: &[Type],
    result_tys: Arc<[Type]>,
    results: &mut [Val],
) -> wasmtime::Result<()> {
    // Read the calling workload's identity (for per-caller state partitioning)
    // and extract the arguments in the caller store (handle-free values copied;
    // `stream`/`future` handles relocated), in one discrete sync block. Any
    // argument-stream pumps run under the caller's (long-lived) runtime, so their
    // drain signals are dropped here. Runaway re-entrant recursion is bounded by
    // the TriggerService's in-flight-task ceiling, not here.
    let (caller, args) = accessor.with(
        |mut access| -> wasmtime::Result<(CallerIdentity, Vec<Relocated>)> {
            let caller = {
                let shared = access.data_mut();
                let network = (state.has_caller_identity && shared.caller_is_attested())
                    .then(|| shared.active_ctx.delegated_network())
                    .flatten();
                let ctx = &shared.active_ctx;
                CallerIdentity::Workload(WorkloadCaller {
                    network,
                    bind_generation: None,
                    workload_id: Arc::clone(&ctx.workload_id),
                    component_id: Some(Arc::clone(&ctx.component_id)),
                    // Fixed when the shim was installed, not read from the
                    // call, so nothing the guest passes can influence it.
                    binding,
                })
            };
            let mut dones = Vec::new();
            let mut out = Vec::with_capacity(params.len());
            for (val, ty) in params.iter().zip(param_tys.iter()) {
                out.push(relocate::extract(
                    access.as_context_mut(),
                    val,
                    ty,
                    &mut dones,
                )?);
            }
            Ok((caller, out))
        },
    )?;

    let sender = state.sender().ok_or_else(|| {
        wasmtime::format_err!("host component plugin '{}' is not running", state.id)
    })?;

    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    // Deadline enforced here, in the calling workload's task, outside the
    // plugin's store (see `crate::engine::abandon`). The plugin store is
    // `WarnThenTrap`: an abandoned call is logged at the grace and only traps
    // the shared store at the escalation.
    let call = crate::engine::abandon::DispatchedCall::new(
        "capability (plugin)",
        crate::timeouts::plugin_capability_call(),
    );
    sender
        .send(CapabilityJob::Call(CapabilityCall {
            interface,
            func,
            caller,
            args,
            result_tys,
            reply: reply_tx,
            abandoned: call.flag(),
        }))
        .await
        .map_err(|_| {
            wasmtime::format_err!("host component plugin '{}' channel closed", state.id)
        })?;

    let produced = call
        .await_reply(reply_rx)
        .await
        .ok_or_else(|| {
            wasmtime::format_err!(
                "host component plugin '{}' produced no reply in time",
                state.id
            )
        })?
        .map_err(|_| {
            wasmtime::format_err!("host component plugin '{}' dropped the reply", state.id)
        })??;

    // Inject the relocated results into the caller store.
    accessor.with(|mut access| -> wasmtime::Result<()> {
        for (slot, relocated) in results.iter_mut().zip(produced) {
            *slot = relocate::inject(access.as_context_mut(), relocated)?;
        }
        Ok(())
    })
}

/// Supervise the plugin's persistent driver: (re)build the store, spawn the
/// TriggerService, and await the driver. A clean shutdown (the sender cleared by
/// `stop()`) exits; a fault restarts up to `max_restarts` times, handing each
/// new incarnation a fresh channel whose sender the installed shims pick up.
#[allow(clippy::too_many_arguments)]
async fn run_supervisor(
    runtime: PluginRuntime,
    funcs: Vec<CapabilityFunc>,
    lifecycle: Option<Arc<LifecycleFuncs>>,
    secret_source: Option<Arc<str>>,
    state: Arc<ComponentHostPluginState>,
    max_restarts: u32,
    published: Arc<Mutex<Vec<crate::host::ports::PublishedPort>>>,
    mut replay: Vec<LifecycleReplay>,
    mut rx: tokio::sync::mpsc::Receiver<CapabilityJob>,
) {
    let mut restarts = 0u32;
    loop {
        // Installs this incarnation's virtual network on the handle, which is
        // how a listener published before this incarnation existed finds it.
        let mut store = build_plugin_store(
            &runtime.engine,
            state.id,
            &state.native_plugins,
            &runtime.store,
        );
        // A fresh job registry per incarnation, published on `state` so the
        // baked-in identity/cancel imports reach this store's live jobs. Stale
        // jobs from a faulted incarnation die with its store (their guards retire
        // as the tasks drop).
        let registry = JobRegistry::new();
        state.registry.store(Some(Arc::clone(&registry)));
        // Target handles are per-store, but the stacks recording them live on
        // `state` and so outlive a faulted incarnation, whose guests never ran
        // their destructors. Guest task ids are reused once their task ends, so
        // a stranded entry would otherwise route some later task's unaddressed
        // calls to a workload it never named.
        state.workload_calls.clear_targets();
        // `replay` was snapshotted when this incarnation's channel was
        // published (in `start()` or the restart path below): the incarnation
        // rebuilds its per-workload state from it before serving any queued
        // capability call (the TriggerService completes the replay before
        // reading the channel).
        let ingress = Ingress::Capability {
            funcs: funcs.clone(),
            rx,
            registry,
            replay: std::mem::take(&mut replay),
            secret_source: secret_source.clone(),
        };
        // The supervisor owns the store through driver shutdown and cancellation.
        let started = tokio::time::Instant::now();
        let driver =
            run_trigger_driver(&mut store, &runtime.pre, vec![ingress], CliRunError::Logged);
        match AssertUnwindSafe(driver).catch_unwind().await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!(id = state.id, err = ?e, "trigger service driver faulted"),
            Err(_) => error!(id = state.id, "trigger service driver panicked"),
        }
        drop(store);
        let uptime = started.elapsed();

        // `stop()` clears the sender; if it is gone, this was a clean shutdown.
        if state.sender().is_none() {
            debug!(id = state.id, "host component plugin driver stopped");
            state.registry.store(None);
            runtime.store.network.clear();
            return;
        }

        // A driver that stayed up for a while before faulting gets a fresh
        // budget — only rapid crash loops should exhaust it. The poison strikes
        // reset on the same signal, so a transient bind failure spread across
        // healthy periods never accrues to eviction.
        let healthy = uptime >= crate::timeouts::plugin_healthy_uptime();
        if healthy {
            restarts = 0;
            state
                .poison
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }

        // Attribute the fault. A fault during replay names the workload whose
        // bind crash-looped the shared store (via the serve-loop marker, still
        // reachable in the faulted registry). That is the workload's own poison,
        // so it strikes that workload — evicting at the ceiling so the next
        // incarnation stops replaying it and recovers for every other tenant —
        // and does NOT consume the plugin-wide restart budget. Only an
        // unattributed fault (a serving-phase trap, or a deploy bind trap) is
        // charged to the budget.
        // Only a plugin that exports the lifecycle interface replays binds, so
        // only it can have a replay fault to attribute.
        let culprit = if lifecycle.is_some() {
            attribute_replay_fault(&state)
        } else {
            None
        };
        if let Some(workload_id) = culprit {
            let strikes = {
                let mut poison = state
                    .poison
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let strikes = poison.entry(Arc::clone(&workload_id)).or_insert(0);
                *strikes += 1;
                *strikes
            };
            warn!(
                id = state.id,
                %workload_id,
                strikes,
                "on-workload-bind trapped during replay; struck the workload"
            );
            if strikes >= POISON_EVICT_STRIKES {
                evict_workload(&state, &workload_id);
                report_workload_failed(&state, &workload_id);
            }
        } else {
            if restarts >= max_restarts {
                error!(
                    id = state.id,
                    restarts, "host component plugin exceeded its restart budget; giving up"
                );
                state.tx.store(None);
                state.registry.store(None);
                // No further incarnation will register a listener, so close the
                // real ports now. Left open they would accept and then reset each
                // client after the readiness window, which a TCP health check
                // reads as healthy.
                published
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                runtime.store.network.clear();
                return;
            }
            restarts += 1;
        }

        // Fresh channel for the new incarnation; installed shims read the new
        // sender via `state.sender()` on their next call, and calls made during
        // the backoff below queue on it rather than failing. Published under
        // the `bound` lock, atomically with the replay snapshot (see
        // [`replay_snapshot`] for why).
        let (new_tx, new_rx) = tokio::sync::mpsc::channel(CAPABILITY_CHANNEL_CAPACITY);
        {
            let bound = state
                .bound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The sender was live when the fault was observed; if it is gone
            // now, `stop()` cleared it (under this same lock) in the window
            // since — republishing would undo the stop and leave a zombie
            // incarnation running past `stop()`.
            if state.sender().is_none() {
                debug!(
                    id = state.id,
                    "host component plugin stopped during fault handling"
                );
                return;
            }
            state.tx.store(Some(Arc::new(new_tx)));
            replay = replay_snapshot(&bound, lifecycle.as_deref());
        }
        rx = new_rx;

        // Back off before restarting so a store that faults instantly (e.g. a
        // component that traps on instantiation) cannot spin the budget away in a
        // tight, delay-free loop.
        let backoff = crate::timeouts::plugin_restart_backoff_max().min(
            std::time::Duration::from_millis(200u64.saturating_mul(u64::from(restarts))),
        );
        warn!(
            id = state.id,
            restarts,
            backoff_ms = backoff.as_millis() as u64,
            "restarting host component plugin driver after backoff"
        );
        tokio::time::sleep(backoff).await;

        // `stop()` may have run during the backoff.
        if state.sender().is_none() {
            debug!(
                id = state.id,
                "host component plugin stopped during restart backoff"
            );
            return;
        }
    }
}

/// Build the plugin's own store with a minimal host-scoped context. The plugin
/// is not part of any workload; its `workload_id`/`component_id` are just its
/// own id. Carries the native plugins this plugin's own imports resolved
/// against ([`link_native_imports`]), so a native's host function — reading
/// its own plugin state via `Ctx::try_get_plugin` — finds it here the same way
/// it would in a workload's store.
fn build_plugin_store(
    engine: &Engine,
    id: &'static str,
    native_plugins: &HashMap<&'static str, Arc<dyn HostPlugin>>,
    store_context: &PluginStoreContext,
) -> Store<SharedCtx> {
    let policy = Arc::clone(&store_context.socket_policy);
    // A fresh network per incarnation, published on the handle so a
    // `PublishedPort` bound before this incarnation existed splices into it.
    let loopback = store_context.network.replace();
    // The policy is reused by every incarnation; the lookup history
    // `for_store` allocates is this incarnation's alone.
    let sockets_ctx = crate::sockets::WasiSocketsCtx::for_store(
        policy,
        loopback,
        Arc::clone(&store_context.allowed_ip_name_lookups),
    );

    let mut ctx_builder = Ctx::builder(id, id)
        .with_egress_caller(plugin_egress_caller(id))
        .with_plugins(
            native_plugins
                .iter()
                .map(|(k, v)| (*k, Arc::clone(v) as Arc<dyn HostPlugin + Send + Sync>))
                .collect(),
        )
        .with_sockets(sockets_ctx)
        .with_allowed_hosts(Arc::clone(&store_context.allowed_hosts))
        .with_plugin_tls(store_context.tls_policy.clone())
        .with_plugin_network(crate::plugin::tls::PluginNetwork {
            sockets: Arc::clone(&store_context.socket_policy),
        });
    if let Some(host) = &store_context.host_ref {
        ctx_builder = ctx_builder.with_host(host);
    }
    #[cfg(feature = "wasi-tls")]
    {
        ctx_builder = ctx_builder.with_tls_provider(crate::engine::ctx::SharedTlsProvider::new(
            crate::plugin::tls::provider::PluginTlsProvider::with_fallback(
                store_context.tls_policy.clone(),
                engine.tls_provider.clone(),
            ),
        ));
    }
    let mut ctx = ctx_builder.build();
    ctx.plugin_callers = store_context.delegation_state.clone();
    // The handles pinned at load, handed over the way a workload's store gets
    // its volume mounts.
    ctx.volume_mounts = store_context.volumes.to_vec();
    // The registry marks this as the plugin (real) side of the resource bridge
    // and keeps the resources it hands out across the boundary alive.
    // A host component plugin is a guest too: its linear memory is charged to
    // the same host-wide budget the workloads on this engine draw on.
    let mut store = Store::new(
        engine.inner(),
        SharedCtx::new(ctx)
            .with_resource_registry()
            .with_guest_memory(engine.guest_memory()),
    );
    store.data_mut().stream_payloads = engine.stream_payloads().clone();
    // `WarnThenTrap` because this one store serves every workload that imports
    // the plugin's capability: an abandoned call gets a long runway to finish
    // on its own before ending it costs every tenant a supervised restart.
    crate::engine::store_settings::configure_store(
        &mut store,
        engine.store_settings,
        crate::engine::abandon::AbandonedCallPolicy::WarnThenTrap,
    );
    store
}

/// A plugin's volumes, resolved at load.
struct ResolvedPluginVolumes {
    /// What each incarnation of the plugin mounts.
    mounts: Arc<[ResolvedVolumeMount]>,
    /// Keeps workloads out while the plugin loads or uses the mounts.
    registration: crate::engine::volumes::PluginVolumeRegistration,
}

/// Resolve a plugin's declared volumes once, at load: a declaration that cannot
/// work fails the host's start naming the plugin, rather than failing every
/// incarnation the supervisor starts. Each mounted directory is opened here and
/// its handle kept, so what was checked is what every incarnation mounts.
///
/// A volume no mount uses is not opened: the plugin cannot see it.
async fn resolve_plugin_volumes(
    id: &str,
    volumes: &[Volume],
    volume_mounts: &[VolumeMount],
    host_paths: &HostPathPolicy,
) -> anyhow::Result<ResolvedPluginVolumes> {
    let owner = format!("host component plugin '{id}'");
    crate::plugin::component_plugin_spec::validate_plugin_volumes(volumes, volume_mounts, &owner)?;

    let mounted: BTreeSet<&str> = volume_mounts.iter().map(|m| m.name.as_str()).collect();
    let mut to_open = Vec::with_capacity(mounted.len());
    for volume in volumes {
        let local_path = crate::plugin::component_plugin_spec::plugin_host_path(volume, &owner)?;
        if mounted.contains(volume.name.as_str()) {
            to_open.push((volume.name.clone(), std::path::PathBuf::from(local_path)));
        } else {
            warn!(
                plugin = id,
                volume = %volume.name,
                "host component plugin declares a volume no volumeMount uses; it is not opened"
            );
        }
    }

    // Reserved for the host's life, not only while this plugin holds them, so
    // no workload can open one after the plugin fails or stops restarting.
    // Every embedder that loads a plugin gets this, not just one CLI.
    host_paths.reserve_plugin_volumes(to_open.iter().map(|(_, path)| path.clone()));

    let policy = host_paths.clone();
    let open_owner = owner.clone();
    let (opened, registration) =
        tokio::task::spawn_blocking(move || policy.open_plugin_volumes(to_open, &open_owner))
            .await??;

    let mounts = volume_mounts
        .iter()
        .map(|mount| {
            // Validation checked every mount names a declared volume, and every
            // mounted volume was opened, so this does not fail.
            let dir = opened.get(mount.name.as_str()).ok_or_else(|| {
                anyhow::anyhow!("{owner}: volume '{}' was not opened", mount.name)
            })?;
            ResolvedVolumeMount::from_opened(dir, mount)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(ResolvedPluginVolumes {
        mounts: mounts.into(),
        registration,
    })
}

fn component_plugin_socket_policy(
    id: &str,
    direct_binds: &Arc<[crate::sockets::policy::DirectBind]>,
    allowed_hosts: &Arc<[crate::host::allowed_hosts::AllowedHost]>,
    allowed_host_loopback_ports: &Arc<[crate::host::allowed_loopback::AllowedLoopbackPort]>,
    socket_policy: &Arc<crate::sockets::policy::SocketPolicy>,
) -> crate::sockets::policy::SocketPolicy {
    socket_policy.for_guest(
        crate::sockets::policy::GuestKind::Plugin {
            direct_binds: Arc::clone(direct_binds),
        },
        &plugin_egress_caller(id),
        Arc::clone(allowed_hosts),
        Arc::clone(allowed_host_loopback_ports),
    )
}

/// Introspect a plugin component's exported interfaces and their functions from
/// its component type.
fn introspect_exports(component: &Component) -> anyhow::Result<Vec<ExportedInterface>> {
    let ty = component.component_type();
    introspect_interfaces(component, ty.exports(component.engine()))
}

/// Introspect a plugin component's *imported* interfaces and their functions.
/// Used to wire self-imports (an interface the plugin both imports and exports)
/// back to the plugin's own capability channel.
///
/// Imports that define only types are left out (see [`is_type_only`]),
/// so no caller mistakes one for a capability or a workload callback.
fn introspect_imports(component: &Component) -> anyhow::Result<Vec<ExportedInterface>> {
    let engine = component.engine();
    let ty = component.component_type();
    introspect_interfaces(
        component,
        ty.imports(engine)
            .filter(|(_, item)| !is_type_only(engine, item)),
    )
}

/// Whether an imported instance defines types and nothing else.
///
/// Wasmtime needs no definition for such an import,
/// so it needs no provider either.
/// Linking an empty instance for it anyway could shadow
/// a native's semver-compatible version of the same interface
/// that another import needs functions from.
///
/// An empty instance is not type-only:
/// a marker interface still names a capability.
fn is_type_only(
    engine: &wasmtime::Engine,
    item: &wasmtime::component::types::ComponentExtern<'_>,
) -> bool {
    let ComponentItem::ComponentInstance(instance) = &item.ty else {
        return false;
    };
    let mut exports = instance.exports(engine).peekable();
    exports.peek().is_some() && exports.all(|(_, item)| matches!(item.ty, ComponentItem::Type(_)))
}

/// Collect the capability interfaces (and their functions and resource types)
/// from one side of a component's type — its exports or its imports. A
/// top-level func not inside an interface is not a capability we route, so it
/// is skipped.
fn introspect_interfaces<'a>(
    component: &Component,
    items: impl Iterator<Item = (&'a str, wasmtime::component::types::ComponentExtern<'a>)>,
) -> anyhow::Result<Vec<ExportedInterface>> {
    let engine = component.engine();
    let mut interfaces = Vec::new();

    for (iface_name, iface_item) in items {
        // A plain import's `iface_name` IS its `namespace:package/interface`
        // path, so parsing it directly works. A `(implements ..)`-labeled
        // import's `iface_name` is just the label (e.g. "db-password") — the
        // component-model type carries the real interface it implements
        // separately, in `implements`, which is what must be parsed instead,
        // with the label preserved as `WitInterface.name` (the routing key
        // multiplexing plugins match on).
        let implements = iface_item.implements;

        let ComponentItem::ComponentInstance(instance_ty) = iface_item.ty else {
            continue;
        };

        let mut funcs = Vec::new();
        let mut resources = Vec::new();
        for (func_name, func_item) in instance_ty.exports(engine) {
            match func_item.ty {
                ComponentItem::ComponentFunc(func_ty) => funcs.push(ExportedFunc {
                    name: func_name.into(),
                    param_tys: func_ty.params().map(|(_, ty)| ty).collect(),
                    result_tys: func_ty.results().collect(),
                    is_async: func_ty.async_(),
                }),
                ComponentItem::Resource(_) => resources.push(func_name.into()),
                _ => {}
            }
        }

        let wit = match implements {
            Some(target) => {
                let mut wit = WitInterface::from(target);
                wit.name = Some(iface_name.to_string());
                wit
            }
            None => WitInterface::from(iface_name),
        };
        interfaces.push(ExportedInterface {
            name: iface_name.into(),
            wit,
            funcs,
            resources,
        });
    }

    Ok(interfaces)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod type_import_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::host::allowed_loopback::AllowedLoopbackPort;
    use crate::sockets::{AddrDecision, DenyReason, Plane, SocketAddrUse};
    use crate::types::{HostPathVolume, VolumeType};

    /// A proxy that owns its resource, and the channel its owner is released on.
    fn owned_proxy(proxy_id: u64) -> (ProxyResource, mpsc::UnboundedReceiver<u64>) {
        let (release, released) = mpsc::unbounded_channel();
        (ProxyResource::owned(proxy_id, release), released)
    }

    fn queued_drop(jobs: &mut mpsc::Receiver<CapabilityJob>) -> Option<u64> {
        match jobs.try_recv() {
            Ok(CapabilityJob::DropResource { proxy_id, .. }) => Some(proxy_id),
            _ => None,
        }
    }

    #[test]
    fn a_proxy_drop_is_queued_without_the_plugin_answering() {
        let (sender, mut jobs) = mpsc::channel(1);
        let (proxy, mut released) = owned_proxy(7);

        // Nothing reads `jobs` or answers the drop, and this still returns.
        route_proxy_drop(Some(&sender), proxy);

        assert_eq!(queued_drop(&mut jobs), Some(7));
        assert!(
            released.try_recv().is_err(),
            "a queued drop must not also be released by the owner"
        );
    }

    #[test]
    fn a_proxy_drop_on_a_full_queue_is_released_by_its_owner() {
        let (sender, mut jobs) = mpsc::channel(1);
        let (first, _first_released) = owned_proxy(1);
        route_proxy_drop(Some(&sender), first);

        let (second, mut released) = owned_proxy(2);
        route_proxy_drop(Some(&sender), second);

        assert_eq!(released.try_recv().ok(), Some(2));
        assert_eq!(queued_drop(&mut jobs), Some(1));
        assert_eq!(queued_drop(&mut jobs), None);
    }

    #[test]
    fn a_proxy_drop_for_a_stopped_plugin_is_released_by_its_owner() {
        let (proxy, mut released) = owned_proxy(3);

        route_proxy_drop(None, proxy);

        assert_eq!(released.try_recv().ok(), Some(3));
    }

    #[test]
    fn a_proxy_from_a_dead_incarnation_is_not_queued_on_the_next() {
        let (proxy, released) = owned_proxy(4);
        // The store that owned the resource is gone, and a restart has
        // published a new queue.
        drop(released);
        let (sender, mut jobs) = mpsc::channel(1);

        route_proxy_drop(Some(&sender), proxy);

        assert_eq!(queued_drop(&mut jobs), None);
    }

    /// A registration that keeps no directory closed, for stores built by hand.
    fn no_volume_registration() -> Arc<crate::engine::volumes::PluginVolumeRegistration> {
        let (_, registration) = HostPathPolicy::default()
            .open_plugin_volumes(Vec::new(), "test plugin")
            .unwrap();
        Arc::new(registration)
    }

    const CANCELLATION_PROBE: &str = r#"(component
          (core module $m
            (func (export "f") (result i32) i32.const 0)
            (func (export "callback") (param i32 i32 i32) (result i32) i32.const 0))
          (core instance $m (instantiate $m))
          (func $f async (canon lift (core func $m "f") async
            (callback (core func $m "callback"))))
          (instance $api (export "f" (func $f)))
          (export "test:probe/api@0.1.0" (instance $api)))"#;

    /// [`CANCELLATION_PROBE`] on disk, for tests that load a plugin from a file
    /// and care only that it loads.
    fn probe_plugin_file() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), wat::parse_str(CANCELLATION_PROBE).unwrap()).unwrap();
        file
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_plugin_stop_releases_its_store() -> anyhow::Result<()> {
        let wasm = wat::parse_str(CANCELLATION_PROBE)?;
        let plugin = ComponentHostPlugin::builder()
            .id("supervisor-cancellation")
            .wasm(&wasm)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .build()
            .await?;
        plugin.start().await?;
        // Sleeping, not yielding, lets the paused clock reach each deadline.
        tokio::time::timeout(Duration::from_secs(5), async {
            while plugin.state.registry.load_full().is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        let network = Arc::downgrade(
            &plugin
                .runtime
                .store
                .network
                .current()
                .context("plugin network missing")?,
        );
        // An in-flight caller can keep the driver's channel open during stop.
        let _incarnation = plugin.state.sender_arc().context("plugin sender missing")?;
        plugin.stop().await?;
        drop(plugin);
        tokio::time::timeout(Duration::from_secs(5), async {
            while network.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .context("a detached driver retained the plugin store")?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_stop_keeps_tls_policy_until_cancellation_finishes() -> anyhow::Result<()> {
        use crate::host::http::{DefaultOutgoingHandler, HostHandler, Ingress, OutgoingHandler};
        use crate::host::http_client::{CallerTlsPolicy, TlsSelection};

        struct ForwardOutgoing(Arc<DefaultOutgoingHandler>);

        impl OutgoingHandler for ForwardOutgoing {
            fn send_request(
                &self,
                caller: &str,
                request: hyper::Request<wasmtime_wasi_http::WasiBody>,
                options: Option<wasmtime_wasi_http::RequestOptions>,
                fut: crate::host::http::RequestIoFuture,
            ) -> crate::host::http::SendFuture {
                self.0.send_request(caller, request, options, fut)
            }

            fn set_caller_tls(
                &self,
                caller: &str,
                policy: Option<Arc<dyn CallerTlsPolicy>>,
            ) -> anyhow::Result<()> {
                self.0.set_caller_tls(caller, policy)
            }

            fn destination_tls(&self, caller: &str, uri: &http::Uri) -> TlsSelection {
                self.0.destination_tls(caller, uri)
            }

            fn send_request_with(
                &self,
                caller: &str,
                request: hyper::Request<wasmtime_wasi_http::WasiBody>,
                options: Option<wasmtime_wasi_http::RequestOptions>,
                fut: crate::host::http::RequestIoFuture,
                tls: TlsSelection,
            ) -> crate::host::http::SendFuture {
                self.0.send_request_with(caller, request, options, fut, tls)
            }

            fn grpc_transport_with(
                &self,
                caller: &str,
                uri: &http::Uri,
                tls: TlsSelection,
            ) -> Result<Option<crate::host::http_client::PooledClient>, wasmtime_wasi_http::Error>
            {
                self.0.grpc_transport_with(caller, uri, tls)
            }
        }

        struct CancellationEgress {
            outgoing: Arc<DefaultOutgoingHandler>,
            caller: String,
            observed: Option<tokio::sync::oneshot::Sender<bool>>,
        }

        impl Drop for CancellationEgress {
            fn drop(&mut self) {
                let selection = self
                    .outgoing
                    .destination_tls(&self.caller, &"https://example.com/".parse().unwrap());
                let _ = self
                    .observed
                    .take()
                    .unwrap()
                    .send(matches!(selection, TlsSelection::WithoutIdentity));
            }
        }

        let outgoing = Arc::new(DefaultOutgoingHandler::default());
        let handler: Arc<dyn HostHandler> = Arc::new(
            Ingress::builder(
                crate::host::http::DevRouter::default(),
                "127.0.0.1:0".parse()?,
            )
            .outgoing_handler(ForwardOutgoing(Arc::clone(&outgoing)))
            .build()
            .await?,
        );
        let mut plugin = ComponentHostPlugin::builder()
            .id("tls-policy-cancellation")
            .wasm(&wat::parse_str(CANCELLATION_PROBE)?)
            .engine(Engine::builder().with_pooling_allocator(false).build()?)
            .maybe_host_ref(Some(crate::host::HostRef::from_handler(&handler)))
            .build()
            .await?;
        // Model an HTTP plugin whose supervisor is parked until cancellation.
        plugin.http_tls = true;
        let caller = plugin_egress_caller(plugin.id);
        handler.egress().set_caller_tls(
            &caller,
            Some(Arc::new(crate::plugin::tls::NoGrantedIdentity)),
        )?;
        let (observed, observation) = tokio::sync::oneshot::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let guard = CancellationEgress {
            outgoing: Arc::clone(&outgoing),
            caller: caller.clone(),
            observed: Some(observed),
        };
        let supervisor = tokio::spawn(async move {
            let _guard = guard;
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        *plugin.state.supervisor.lock().unwrap() = Some(supervisor);
        ready.await?;

        plugin.stop().await?;
        assert!(
            observation.await?,
            "cancellation egress inherited default TLS"
        );
        assert!(
            matches!(
                outgoing.destination_tls(&caller, &"https://example.com/".parse()?),
                TlsSelection::Default
            ),
            "the stopped caller's policy was not removed"
        );
        Ok(())
    }

    #[test]
    fn plugin_loopback_grant_is_applied_without_widening_the_host_gate() {
        let direct_binds: Arc<[crate::sockets::policy::DirectBind]> = Arc::from([]);
        let allowed_hosts: Arc<[crate::host::allowed_hosts::AllowedHost]> = Arc::from([]);
        let allowed_loopback = Arc::from([AllowedLoopbackPort::tcp(5432)]);
        let host_policy = Arc::new(crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            ..Default::default()
        });
        let policy = component_plugin_socket_policy(
            "postgres-plugin",
            &direct_binds,
            &allowed_hosts,
            &allowed_loopback,
            &host_policy,
        );

        let sentinel = "127.255.255.254:5432".parse().unwrap();
        match policy.decide(SocketAddrUse::TcpConnect, sentinel) {
            AddrDecision::Allow(allowed) => {
                assert_eq!(allowed.addr, "127.0.0.1:5432".parse().unwrap());
                assert_eq!(allowed.plane, Plane::Host);
            }
            AddrDecision::Deny(reason) => panic!("declared port was denied: {reason:?}"),
        }

        let undeclared = "127.255.255.254:6379".parse().unwrap();
        assert!(matches!(
            policy.decide(SocketAddrUse::TcpConnect, undeclared),
            AddrDecision::Deny(DenyReason::HostLoopbackNotPermitted)
        ));

        let closed_host_policy = Arc::new(crate::sockets::policy::SocketPolicy::default());
        let policy = component_plugin_socket_policy(
            "postgres-plugin",
            &direct_binds,
            &allowed_hosts,
            &allowed_loopback,
            &closed_host_policy,
        );
        assert!(matches!(
            policy.decide(SocketAddrUse::TcpConnect, sentinel),
            AddrDecision::Deny(DenyReason::HostLoopbackNotPermitted)
        ));
    }

    #[tokio::test]
    async fn plugin_store_applies_the_engine_hostcall_fuel() {
        let engine = Engine::builder()
            .with_hostcall_fuel(std::num::NonZeroUsize::new(4096).unwrap())
            .build()
            .unwrap();
        let store_context = PluginStoreContext {
            allowed_hosts: Arc::from([]),
            allowed_ip_name_lookups: Arc::from([]),
            tls_policy: None,
            host_ref: None,
            network: crate::host::ports::NetworkHandle::new(),
            socket_policy: Arc::default(),
            volumes: Arc::from([]),
            _volume_registration: no_volume_registration(),
            delegation_state: None,
        };
        let store = build_plugin_store(
            &engine,
            "hostcall-fuel-plugin",
            &HashMap::new(),
            &store_context,
        );
        assert_eq!(store.hostcall_fuel(), 4096);
        assert_eq!(store.data().store_settings, engine.store_settings);
    }

    #[tokio::test]
    async fn plugin_store_enforces_its_loopback_and_udp_policy() {
        let engine = Engine::builder().build().unwrap();
        let allowed_hosts = Arc::from([]);
        let allowed_names = Arc::from([]);
        let direct_binds = Arc::from([]);
        let host_policy = Arc::new(crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            ..Default::default()
        });
        let policy = Arc::new(component_plugin_socket_policy(
            "socket-test-plugin",
            &direct_binds,
            &allowed_hosts,
            &Arc::from([AllowedLoopbackPort::udp(53)]),
            &host_policy,
        ));
        let store_context = PluginStoreContext {
            allowed_hosts,
            allowed_ip_name_lookups: allowed_names,
            tls_policy: None,
            host_ref: None,
            network: crate::host::ports::NetworkHandle::new(),
            socket_policy: policy,
            volumes: Arc::from([]),
            _volume_registration: no_volume_registration(),
            delegation_state: None,
        };
        let mut store = build_plugin_store(
            &engine,
            "socket-test-plugin",
            &HashMap::new(),
            &store_context,
        );
        let check = store
            .data_mut()
            .active_ctx
            .sockets
            .socket_addr_check
            .clone();

        check
            .check("0.0.0.0:0".parse().unwrap(), SocketAddrUse::UdpBind)
            .expect("plugin UDP may bind an unspecified local endpoint");
        let allowed = check
            .check(
                "127.255.255.254:53".parse().unwrap(),
                SocketAddrUse::UdpConnect,
            )
            .expect("the store must retain the declared UDP loopback grant");
        assert_eq!(allowed.addr, "127.0.0.1:53".parse().unwrap());
        assert_eq!(allowed.plane, Plane::Host);
    }

    /// A plugin may declare a published port, but a host that does not allow
    /// publishing refuses it at start rather than running it unexposed.
    #[tokio::test]
    async fn a_published_port_fails_start_when_publishing_is_off() {
        let plugin_file = probe_plugin_file();
        let engine = Engine::builder().build().unwrap();
        let mut spec = crate::plugin::ComponentPluginSpec::from_plugin_source(
            "published-port-plugin",
            crate::component_source::ComponentSource::File(plugin_file.path().into()),
        );
        spec.ports = Arc::from([crate::host::declared_port::DeclaredPort {
            name: "grpc".into(),
            port: 50051,
            protocol: crate::host::declared_port::Protocol::Tcp,
            publish: Some(31051),
            bind: None,
        }]);

        let plugin = load_component_plugin(
            &spec,
            &engine,
            crate::oci::OciConfig::default(),
            &HashMap::new(),
            None,
            None,
            None,
        )
        .await
        .expect("a published port is a valid declaration");
        let err = plugin
            .start()
            .await
            .expect_err("a host with publishing off must refuse the port");
        assert!(
            format!("{err:#}").contains("--publish-ports"),
            "the error should name the flag: {err:#}"
        );
    }

    #[tokio::test]
    async fn loader_threads_ports_and_loopback_into_the_plugin_store() {
        let plugin_file = probe_plugin_file();
        let host_policy = Arc::new(crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            host_owned_ports: Some(crate::host::ports::PortTable::new()),
            ..Default::default()
        });
        // The same host policy, carrying a declaration this plugin was not
        // built with: what `configure_egress_policy` must refuse.
        let host_policy_for_mismatch = crate::sockets::policy::SocketPolicy {
            host_loopback_enabled: true,
            ..Default::default()
        };
        let engine = Engine::builder()
            .with_socket_policy(Arc::clone(&host_policy))
            .build()
            .unwrap();
        let mut spec = crate::plugin::ComponentPluginSpec::from_plugin_source(
            "socket-test-plugin",
            crate::component_source::ComponentSource::File(plugin_file.path().into()),
        );
        spec.allowed_host_loopback_ports = Arc::from([AllowedLoopbackPort::udp(53)]);
        spec.ports = Arc::from([crate::host::declared_port::DeclaredPort {
            name: "metrics".into(),
            port: 9100,
            protocol: crate::host::declared_port::Protocol::Tcp,
            publish: None,
            bind: Some("192.0.2.10".parse().unwrap()),
        }]);

        let plugin = load_component_plugin(
            &spec,
            &engine,
            crate::oci::OciConfig::default(),
            &HashMap::new(),
            None,
            Some(host_policy),
            None,
        )
        .await
        .unwrap();
        let mismatched = Arc::new(crate::plugin::PluginEgressPolicy::new(
            Arc::from([]),
            Arc::from([]),
            Arc::from([]),
            &host_policy_for_mismatch,
        ));
        assert!(plugin.configure_egress_policy(mismatched).is_err());
        let mut store = build_plugin_store(
            &plugin.runtime.engine,
            plugin.id,
            &plugin.state.native_plugins,
            &plugin.runtime.store,
        );
        let check = store
            .data_mut()
            .active_ctx
            .sockets
            .socket_addr_check
            .clone();

        check
            .check("192.0.2.10:9100".parse().unwrap(), SocketAddrUse::TcpBind)
            .expect("the loader must retain the declared direct bind");

        use wasmtime::component::Resource;
        use wasmtime_wasi::p3::bindings::sockets::types::{HostUdpSocket, IpAddressFamily};
        let mut sockets = crate::engine::ctx::extract_sockets(store.data_mut());
        let socket = HostUdpSocket::create(&mut sockets, IpAddressFamily::Ipv4)
            .await
            .expect("create plugin UDP socket");
        HostUdpSocket::bind(
            &mut sockets,
            Resource::new_borrow(socket.rep()),
            "0.0.0.0:0".parse::<std::net::SocketAddr>().unwrap().into(),
        )
        .await
        .expect("plugin UDP may bind an unspecified local endpoint");
        HostUdpSocket::connect(
            &mut sockets,
            Resource::new_borrow(socket.rep()),
            "127.255.255.254:53"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        )
        .await
        .expect("the plugin socket must retain the loopback grant");
        let socket = Resource::<crate::sockets::UdpSocket>::new_borrow(socket.rep());
        assert_eq!(
            sockets
                .table
                .get(&socket)
                .unwrap()
                .remote_address()
                .unwrap(),
            "127.0.0.1:53".parse().unwrap()
        );
    }

    /// Records the `WorkloadItem::id()` it's bound under — the same accessor
    /// `DynamicConfig` (`wasi:config/store`) keys its per-component config
    /// store by — instead of actually serving a capability. Standing in for
    /// any id-keyed native so this test isn't coupled to `DynamicConfig`'s
    /// internals.
    #[derive(Default)]
    struct IdRecordingPlugin {
        seen_id: Mutex<Option<String>>,
    }

    #[async_trait]
    impl HostPlugin for IdRecordingPlugin {
        fn id(&self) -> &'static str {
            "id-recording-test-plugin"
        }

        fn world(&self) -> WitWorld {
            WitWorld {
                imports: HashSet::from([WitInterface::from("test:probe/marker@0.1.0")]),
                exports: HashSet::new(),
            }
        }

        async fn on_workload_item_bind<'a>(
            &self,
            item: &mut WorkloadItem<'a>,
            _interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            *self.seen_id.lock().unwrap() = Some(item.id().to_string());
            Ok(())
        }
    }

    /// Claims `url` for the operator, as the multiplexed builtins do, and
    /// records the config it was bound with.
    #[derive(Default)]
    struct HostOwnedUrlPlugin {
        seen_config: Mutex<Option<crate::wit::Config>>,
    }

    #[async_trait]
    impl HostPlugin for HostOwnedUrlPlugin {
        fn id(&self) -> &'static str {
            "host-owned-url-test-plugin"
        }

        fn world(&self) -> WitWorld {
            WitWorld {
                imports: HashSet::from([WitInterface::from("test:probe/marker@0.1.0")]),
                exports: HashSet::new(),
            }
        }

        fn binding_schema(&self) -> crate::plugin::BindingSchema {
            crate::plugin::BindingSchema::with_host_owned_keys(["url"])
        }

        async fn on_workload_item_bind<'a>(
            &self,
            _item: &mut WorkloadItem<'a>,
            interfaces: WitInterfaces<'_>,
        ) -> anyhow::Result<()> {
            *self.seen_config.lock().unwrap() = interfaces.iter().next().map(|i| i.config.clone());
            Ok(())
        }
    }

    /// `wasmcloud:secrets/store@2.1.0` under `label` (`None` for plain).
    fn secrets_store(label: Option<&str>) -> WitInterface {
        let mut wit = WitInterface::from("wasmcloud:secrets/store@2.1.0");
        wit.name = label.map(str::to_string);
        wit
    }

    /// A world importing `wasmcloud:secrets/store` under each of `labels`.
    fn importing(labels: &[Option<&str>]) -> WitWorld {
        WitWorld {
            imports: labels.iter().map(|l| secrets_store(*l)).collect(),
            exports: HashSet::new(),
        }
    }

    fn labels(world: &WitWorld, served: &str) -> Vec<Option<Arc<str>>> {
        import_labels(world, &WitInterface::from(served))
            .into_iter()
            .collect()
    }

    /// The linker instances a served interface is defined under: the
    /// interface's own name for a plain import, and the label for an
    /// `(implements ..)` one, because that is what the component model names
    /// it by. Only what the component imports is wired.
    #[test]
    fn an_import_wires_the_instance_it_is_named_by() {
        const STORE: &str = "wasmcloud:secrets/store@2.1.0";
        let restricted = || Some(Arc::from("restricted"));
        for (case, imports, served, expected) in [
            ("plain", &[None][..], STORE, vec![None]),
            ("labeled", &[Some("restricted")], STORE, vec![restricted()]),
            (
                "both, the unnamed instance first",
                &[None, Some("restricted")],
                STORE,
                vec![None, restricted()],
            ),
            (
                "an interface the component does not import",
                &[Some("restricted")],
                "wasmcloud:secrets/reveal@2.1.0",
                vec![],
            ),
            ("another package", &[None], "acme:kv/store@0.1.0", vec![]),
        ] {
            assert_eq!(labels(&importing(imports), served), expected, "{case}");
        }
    }

    /// A label equal to the plugin id is plugin-id routing, so its *binding*
    /// reads as unnamed. The linker instance keeps the label: [`import_labels`]
    /// is never told the plugin id.
    #[test]
    fn a_label_equal_to_the_plugin_id_binds_as_unnamed() {
        assert_eq!(binding_of("k8s-secrets", Some("k8s-secrets")), None);
        assert_eq!(
            binding_of("k8s-secrets", Some("restricted")),
            Some("restricted")
        );
    }

    /// The plain instance is defined under the plugin's own version and
    /// wasmtime resolves a compatible import against it, so a patch-level
    /// skew between plugin and component must still wire.
    #[test]
    fn a_compatible_version_still_wires() {
        assert_eq!(
            labels(&importing(&[None]), "wasmcloud:secrets/store@2.1.3"),
            vec![None]
        );
        assert!(labels(&importing(&[None]), "wasmcloud:secrets/store@3.0.0").is_empty());
        assert!(labels(&importing(&[None]), "wasmcloud:secrets/store@2.1.0-rc.1").is_empty());
        let v = |s: &str| semver::Version::parse(s).unwrap();
        assert!(versions_compatible(Some(&v("0.2.0")), Some(&v("0.2.1"))));
        assert!(!versions_compatible(Some(&v("0.2.0")), Some(&v("0.3.0"))));
        assert!(!versions_compatible(
            Some(&v("0.2.0-draft")),
            Some(&v("0.2.0"))
        ));
        assert!(versions_compatible(None, Some(&v("0.2.0"))));
    }

    /// Compile `wat` and classify its imports the way plugin construction
    /// does, against a single native serving `test:probe/marker`.
    fn workload_facing(wat: &str, exports: &[ExportedInterface]) -> anyhow::Result<Vec<String>> {
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let engine = Engine::builder().build().expect("failed to build engine");
        let component = Component::new(engine.inner(), &wasm).expect("failed to compile");
        let recorder = Arc::new(IdRecordingPlugin::default());
        let native_plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(recorder.id(), recorder as Arc<dyn HostPlugin>)]);
        Ok(classify_workload_imports(
            "test-plugin",
            &component,
            exports,
            &native_plugins,
            &crate::engine::stream_payload::StreamPayloads::default(),
        )?
        .into_iter()
        .map(|imported| imported.name.to_string())
        .collect())
    }

    /// The `wasmcloud:host/workload-call` import every opted-in plugin
    /// declares, as a WAT line to paste into a test component.
    const DECLARES_WORKLOAD_CALLS: &str =
        r#"(import "wasmcloud:host/workload-call@0.1.4" (instance))"#;

    /// Only an import nothing else can satisfy becomes the workload's to
    /// export. A native serving the interface wins — so introducing a built-in
    /// never silently turns into a call out to a workload — and the WASI base
    /// is already linked.
    #[test]
    fn only_unsatisfiable_imports_are_left_to_a_workload() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "acme:events/handler@0.1.0" (instance))
                (import "test:probe/marker@0.1.0" (instance))
                (import "wasi:clocks/monotonic-clock@0.3.0" (instance))
            )
        "#
        );
        assert_eq!(
            workload_facing(&wat, &[]).expect("classification should succeed"),
            vec!["acme:events/handler@0.1.0"],
            "the native-served and base-WASI imports should not be left to a workload"
        );
    }

    /// A plugin that never says it calls workloads keeps a closed import
    /// surface: an import no native serves is not quietly answered by a
    /// workload export, it stays unresolved for `link_native_imports` to fail
    /// the load on, naming the missing built-in.
    #[test]
    fn a_plugin_that_does_not_declare_workload_calls_demotes_nothing() {
        let wat = r#"
            (component
                (import "acme:events/handler@0.1.0" (instance))
                (import "wasi:keyvalue/store@0.2.0-draft" (instance))
            )
        "#;
        assert!(
            workload_facing(wat, &[])
                .expect("classification should succeed")
                .is_empty(),
            "without the wasmcloud:host/workload-call import nothing may be left to a workload"
        );
    }

    /// A native covering part of a package wins for the part it covers, and
    /// leaves the rest to a workload. Asking about the merged package instead
    /// would find no native covering both and hand the whole package over,
    /// including the half the built-in was serving.
    #[test]
    fn a_partly_native_package_splits_rather_than_demoting_whole() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "test:probe/marker@0.1.0" (instance))
                (import "test:probe/callback@0.1.0" (instance))
            )
        "#
        );
        assert_eq!(
            workload_facing(&wat, &[]).expect("classification should succeed"),
            vec!["test:probe/callback@0.1.0"],
            "the interface the native serves must stay with the native"
        );
    }

    /// An interface the plugin exports itself stays a self-import, routed back
    /// to its own capability channel rather than out to a workload.
    #[test]
    fn a_self_import_is_not_left_to_a_workload() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "acme:events/handler@0.1.0" (instance))
            )
        "#
        );
        let exports = vec![ExportedInterface {
            name: Arc::from("acme:events/handler@0.1.0"),
            wit: WitInterface::from("acme:events/handler@0.1.0"),
            funcs: Vec::new(),
            resources: Vec::new(),
        }];
        assert!(
            workload_facing(&wat, &exports)
                .expect("classification should succeed")
                .is_empty(),
            "an interface the plugin also exports is served by the plugin itself"
        );
    }

    #[test]
    fn a_resource_carrying_import_is_refused() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "acme:events/handler@0.1.0" (instance
                    (export "session" (type (sub resource)))
                ))
            )
        "#
        );
        let err = workload_facing(&wat, &[]).unwrap_err().to_string();
        assert!(
            err.contains("defines resource types"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn an_imported_resource_in_a_signature_is_refused() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "acme:events/types@0.1.0" (instance $types
                    (export "session" (type (sub resource)))
                ))
                (alias export $types "session" (type $session))
                (import "acme:events/handler@0.1.0" (instance
                    (export "notify" (func async (param "s" (own $session)) (result (result (error string)))))
                ))
            )
        "#
        );
        let err = workload_facing(&wat, &[]).unwrap_err().to_string();
        assert!(
            err.contains("defines resource types") || err.contains("cannot cross the boundary"),
            "unexpected error: {err}"
        );
    }

    /// A workload-facing import must be able to say a call failed, because the
    /// host answers a failed call with a value rather than trapping the plugin.
    /// A function with no such result is refused when the plugin loads.
    #[test]
    fn a_workload_facing_import_that_cannot_report_failure_is_refused() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "acme:events/handler@0.1.0" (instance
                    (export "notify" (func async (param "m" string) (result string)))
                ))
            )
        "#
        );
        let err =
            workload_facing(&wat, &[]).expect_err("an import with no error arm should be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("error arm") && msg.contains("call-error"),
            "the error should name the fix, got: {msg}"
        );
    }

    /// `result<_, string>` is accepted, which is what an off-the-shelf interface
    /// like `wasmcloud:messaging/handler` already declares.
    #[test]
    fn a_workload_facing_import_returning_a_string_error_is_accepted() {
        let wat = format!(
            r#"
            (component
                {DECLARES_WORKLOAD_CALLS}
                (import "acme:events/handler@0.1.0" (instance
                    (export "notify" (func async (param "m" string)
                        (result (result string (error string)))))
                ))
            )
        "#
        );
        assert_eq!(
            workload_facing(&wat, &[]).expect("classification should succeed"),
            vec!["acme:events/handler@0.1.0"],
        );
    }

    fn secret_bind_info(value: &str) -> Arc<BindInfo> {
        let workload = UnresolvedWorkload::new(
            "same-workload",
            "test",
            "test",
            None,
            std::iter::empty::<crate::engine::workload::WorkloadComponent>(),
            Vec::new(),
        );
        let mut interface = WitInterface::from("acme:kv/store@0.1.0");
        interface
            .config
            .insert("password", crate::plugin::SecretValue::new(value));
        let interfaces = HashSet::from([interface]);
        Arc::new(bind_info("test", &workload, &WitInterfaces::new(&interfaces), true).unwrap())
    }

    #[test]
    fn binding_secrets_reject_a_stale_generation_for_the_same_workload() {
        let state = idle_state("test");
        let old = secret_bind_info("old-password");
        let current = secret_bind_info("new-password");
        let caller = |info: &BindInfo| {
            CallerIdentity::Workload(WorkloadCaller {
                workload_id: Arc::from("same-workload"),
                component_id: None,
                binding: None,
                network: None,
                bind_generation: Some(info.generation.clone()),
            })
        };
        state
            .bound
            .lock()
            .unwrap()
            .insert(Arc::from("same-workload"), old.clone());
        let read = |caller: &CallerIdentity| {
            bound_secrets_for_caller(&state, Some(caller), "acme", "kv", None, |s| Ok(s.to_vec()))
        };
        assert!(read(&caller(&old)).is_ok());
        let mut expired = caller(&old);
        if let CallerIdentity::Workload(caller) = &mut expired {
            caller.bind_generation = Some(old.generation.for_call(Duration::ZERO));
        }
        assert!(read(&expired).is_err());
        old.generation.revoke();
        assert!(read(&caller(&old)).is_err());
        state
            .bound
            .lock()
            .unwrap()
            .insert(Arc::from("same-workload"), current.clone());
        assert!(read(&caller(&old)).is_err());
        let secrets = read(&caller(&current)).unwrap();
        assert_eq!(secrets.first().unwrap().1.expose(), Some("new-password"));
        let mut unbind = caller(&current);
        if let CallerIdentity::Workload(caller) = &mut unbind {
            caller.bind_generation = None;
        }
        assert!(read(&unbind).is_err());
    }

    #[tokio::test]
    async fn deferred_cleanup_reserves_the_workload_until_unbind_returns() {
        let state = idle_state("test");
        let workload_id = Arc::from("same-workload");
        let (sender, mut jobs) = tokio::sync::mpsc::channel(1);
        state.tx.store(Some(Arc::new(sender)));
        let lease = BindLease::acquire(&state, &workload_id).unwrap();
        let lifecycle = Arc::new(LifecycleFuncs {
            interface: Arc::from("wasmcloud:host/workload-lifecycle@0.1.6"),
            bind: one_func_interface("lifecycle", "on-workload-bind", true)
                .funcs
                .remove(0),
            unbind: one_func_interface("lifecycle", "on-workload-unbind", true)
                .funcs
                .remove(0),
            takes_secrets: true,
        });
        let (reply, pending) = tokio::sync::oneshot::channel();
        let cleanup = spawn_deferred_unbind(
            pending,
            Arc::clone(&workload_id),
            lifecycle,
            Arc::clone(&state),
            lease,
        );
        assert!(BindLease::acquire(&state, &workload_id).is_err());
        assert!(jobs.try_recv().is_err());
        assert!(reply.send(Ok(Vec::new())).is_ok());
        let job = tokio::time::timeout(Duration::from_secs(1), jobs.recv())
            .await
            .unwrap()
            .unwrap();
        let CapabilityJob::Call(call) = job else {
            panic!("expected an unbind");
        };
        assert_eq!(call.func.as_ref(), "on-workload-unbind");
        assert!(BindLease::acquire(&state, &workload_id).is_err());
        assert!(call.reply.send(Ok(Vec::new())).is_ok());
        cleanup.await.unwrap();
        assert!(BindLease::acquire(&state, &workload_id).is_ok());
    }

    #[test]
    fn revoked_bind_is_excluded_from_replay() {
        let state = idle_state("test");
        let info = secret_bind_info("password");
        let lifecycle = LifecycleFuncs {
            interface: Arc::from("lifecycle"),
            bind: one_func_interface("lifecycle", "on-workload-bind", true)
                .funcs
                .remove(0),
            unbind: one_func_interface("lifecycle", "on-workload-unbind", true)
                .funcs
                .remove(0),
            takes_secrets: true,
        };
        state
            .bound
            .lock()
            .unwrap()
            .insert(Arc::from("same-workload"), info.clone());
        assert_eq!(
            replay_snapshot(&state.bound.lock().unwrap(), Some(&lifecycle)).len(),
            1
        );
        info.generation.revoke();
        assert!(replay_snapshot(&state.bound.lock().unwrap(), Some(&lifecycle)).is_empty());
        assert!(
            !info
                .rejection_message("password".to_string())
                .contains("password")
        );
    }

    #[test]
    fn binding_secret_allocation_failure_releases_partial_handles() {
        let engine = Engine::builder().build().unwrap();
        let mut store = Store::new(
            engine.inner(),
            SharedCtx::new(Ctx::builder("test", "test").build()),
        );
        store.data_mut().table.set_max_capacity(1);
        let secrets = vec![
            (
                "first".to_string(),
                crate::plugin::SecretValue::new("first-password"),
            ),
            (
                "second".to_string(),
                crate::plugin::SecretValue::new("second-password"),
            ),
        ];
        let error = binding_secret_handles(&mut store.as_context_mut(), &secrets).unwrap_err();
        assert!(!error.contains("password"));
        assert!(
            store.data_mut().table.push(()).is_ok(),
            "partial handles must be released"
        );
    }

    /// A plugin's own state, with nothing running — enough to install linker
    /// shims, which is all the workload-facing import tests need.
    pub(super) fn idle_state(id: &'static str) -> Arc<ComponentHostPluginState> {
        Arc::new(ComponentHostPluginState {
            id,
            tx: ArcSwapOption::empty(),
            supervisor: Mutex::new(None),
            registry: ArcSwapOption::empty(),
            bound: Mutex::new(BTreeMap::new()),
            binding: Mutex::new(Default::default()),
            poison: Mutex::new(BTreeMap::new()),
            bind_trap_log: Mutex::new(Vec::new()),
            failure_sink: ArcSwapOption::empty(),
            lifecycle_timeout_ms: AtomicU64::new(1_000),
            native_plugins: HashMap::new(),
            workload_calls: WorkloadCalls::new(id, Vec::new()),
            has_caller_identity: false,
        })
    }

    /// The one interface `wat` declares, introspected. Written as an import
    /// because WAT can state an import's type without implementing it, and
    /// introspection produces the same [`ExportedInterface`] either way. The way
    /// to get a real [`Type`] into a test: wasmtime mints them, nothing else can.
    pub(super) fn introspected_interface(wat: &str) -> ExportedInterface {
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let engine = Engine::builder().build().expect("failed to build engine");
        let component = Component::new(engine.inner(), &wasm).expect("failed to compile");
        introspect_imports(&component)
            .expect("introspection should succeed")
            .pop()
            .expect("the WAT should declare one interface")
    }

    pub(super) fn one_func_interface(name: &str, func: &str, is_async: bool) -> ExportedInterface {
        ExportedInterface {
            name: Arc::from(name),
            wit: WitInterface::from(name),
            funcs: vec![ExportedFunc {
                name: Arc::from(func),
                param_tys: Arc::default(),
                result_tys: Arc::default(),
                is_async,
            }],
            resources: Vec::new(),
        }
    }

    /// Async-ness is part of a function's type identity, and introspection is
    /// where the host reads it. Getting it wrong lets a workload-facing import
    /// declared without `async` past its guard, to surface much later as an
    /// unhelpful "type mismatch with async".
    #[test]
    fn introspection_records_a_functions_declared_async_ness() {
        let wat = r#"
            (component
                (import "acme:kv/store@0.1.0" (instance
                    (export "get" (func (param "k" string)))
                ))
            )
        "#;
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let engine = Engine::builder().build().expect("failed to build engine");
        let component = Component::new(engine.inner(), &wasm).expect("failed to compile");

        let ifaces = introspect_imports(&component).expect("introspection should succeed");
        let store = ifaces
            .iter()
            .find(|i| &*i.name == "acme:kv/store@0.1.0")
            .expect("the imported interface should be introspected");
        assert!(
            !store.funcs[0].is_async,
            "a plain `func` must be recorded as sync, or the workload-facing guard lets it through"
        );
    }

    /// Regression test for a synthetic bind component keyed by a fresh random
    /// UUID instead of the plugin's own id: `link_native_imports` builds a
    /// synthetic single-component workload purely to reuse `bind_plugins`'s
    /// matching, but the plugin's own real running store self-identifies as
    /// `id` (`build_plugin_store`). Any native that keys bind-time state by
    /// component id (e.g. `DynamicConfig`'s `wasi:config` store) must see
    /// that same `id` here, or the plugin's own capability calls miss
    /// everything resolved at bind time.
    #[tokio::test]
    async fn link_native_imports_binds_natives_under_the_plugin_id() {
        let plugin_id = "id-recording-test-plugin-instance";
        let wat = r#"
            (component
                (import "test:probe/marker@0.1.0" (instance))
            )
        "#;
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let engine = Engine::builder().build().expect("failed to build engine");
        let component = Component::new(engine.inner(), &wasm).expect("failed to compile");
        let linker = Linker::new(engine.inner());

        let recorder = Arc::new(IdRecordingPlugin::default());
        let native_plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(recorder.id(), Arc::clone(&recorder) as Arc<dyn HostPlugin>)]);
        let config = HashMap::from([("key".to_string(), "value".to_string())]);

        link_native_imports(
            &engine,
            plugin_id,
            &component,
            linker,
            &HashSet::new(),
            &native_plugins,
            &config,
        )
        .await
        .expect("link_native_imports should succeed");

        assert_eq!(
            recorder.seen_id.lock().unwrap().as_deref(),
            Some(plugin_id),
            "native plugin must see the plugin's own id, not a synthetic bind-time UUID"
        );
    }

    /// A plugin entry's `config` is the operator's, so it reaches a native
    /// import even where that native keeps the key from workloads.
    #[tokio::test]
    async fn a_plugins_own_config_sets_keys_a_native_keeps_from_workloads() {
        let wat = r#"
            (component
                (import "test:probe/marker@0.1.0" (instance))
            )
        "#;
        let wasm = wat::parse_str(wat).expect("failed to parse WAT");
        let engine = Engine::builder().build().expect("failed to build engine");
        let component = Component::new(engine.inner(), &wasm).expect("failed to compile");

        let native = Arc::new(HostOwnedUrlPlugin::default());
        let native_plugins: HashMap<&'static str, Arc<dyn HostPlugin>> =
            HashMap::from([(native.id(), Arc::clone(&native) as Arc<dyn HostPlugin>)]);
        let config = HashMap::from([("url".to_string(), "redis://cache:6379".to_string())]);

        link_native_imports(
            &engine,
            "host-owned-url-test-plugin-instance",
            &component,
            Linker::new(engine.inner()),
            &HashSet::new(),
            &native_plugins,
            &config,
        )
        .await
        .expect("the plugin's own config is operator config");

        assert_eq!(
            native.seen_config.lock().unwrap().clone(),
            Some(config.into())
        );
    }

    fn host_path(name: &str, path: &std::path::Path) -> Volume {
        Volume {
            name: name.to_string(),
            volume_type: VolumeType::HostPath(HostPathVolume {
                local_path: path.to_string_lossy().into_owned(),
            }),
        }
    }

    fn mount(name: &str, mount_path: &str, read_only: bool) -> VolumeMount {
        VolumeMount {
            name: name.to_string(),
            mount_path: mount_path.to_string(),
            read_only,
        }
    }

    #[tokio::test]
    async fn plugin_volumes_resolve_to_one_mount_each() {
        let models = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let resolved = resolve_plugin_volumes(
            "vol",
            &[
                host_path("models", models.path()),
                host_path("cache", cache.path()),
            ],
            &[
                mount("models", "/models", true),
                mount("cache", "/cache/", false),
            ],
            &HostPathPolicy::default(),
        )
        .await
        .expect("both volumes resolve")
        .mounts;

        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].mount_path(), "/models");
        assert_eq!(resolved[1].mount_path(), "/cache");
    }

    #[tokio::test]
    async fn a_plugin_volume_mounts_at_two_paths_or_none() {
        let models = tempfile::tempdir().unwrap();
        let unused = tempfile::tempdir().unwrap();
        let resolved = resolve_plugin_volumes(
            "vol",
            &[
                host_path("models", models.path()),
                host_path("unused", unused.path()),
            ],
            &[
                mount("models", "/models", true),
                mount("models", "/rw", false),
            ],
            &HostPathPolicy::default(),
        )
        .await
        .expect("one volume at two paths, and a volume nothing mounts, both resolve")
        .mounts;

        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].mount_path(), "/models");
        assert_eq!(resolved[1].mount_path(), "/rw");
    }

    #[tokio::test]
    async fn plugin_volumes_skip_the_allowlist_but_not_reserved_paths() {
        let scratch = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let meters = Arc::new(crate::host::quota::PolicyMeters::default());
        // No allowed directories, so this policy refuses every workload hostPath.
        let policy = HostPathPolicy::new(
            [],
            [],
            Some(scratch.path().to_path_buf()),
            Some(Arc::clone(&meters)),
        );

        resolve_plugin_volumes(
            "vol",
            &[host_path("data", data.path())],
            &[mount("data", "/data", false)],
            &policy,
        )
        .await
        .expect("the allowlist does not apply to a plugin volume");
        let err = resolve_plugin_volumes(
            "vol",
            &[host_path("scratch", scratch.path())],
            &[mount("scratch", "/scratch", false)],
            &policy,
        )
        .await
        .err()
        .expect("the scratch root is reserved");
        let err = format!("{err:#}");
        assert!(err.contains("reserves"), "{err}");
        assert!(err.contains("'vol'"), "error should name the plugin: {err}");
        // A plugin's config error is not a workload denied by policy.
        assert_eq!(meters.host_path_denied(), 0);
    }

    #[tokio::test]
    async fn plugin_volumes_close_their_directories_to_workloads() {
        let data = tempfile::tempdir().unwrap();
        let inside = data.path().join("inside");
        std::fs::create_dir(&inside).unwrap();
        let unrelated = tempfile::tempdir().unwrap();
        let policy = HostPathPolicy::new(
            [],
            [
                data.path().to_path_buf(),
                std::env::temp_dir(),
                unrelated.path().to_path_buf(),
            ],
            None,
            None,
        );
        // A clone made before the plugin loads, as the engine hands out.
        let workloads = policy.clone();
        workloads
            .open(data.path())
            .expect("nothing is closed before the plugin loads");

        let resolved = resolve_plugin_volumes(
            "vol",
            &[host_path("data", data.path())],
            &[mount("data", "/data", true)],
            &policy,
        )
        .await
        .unwrap();
        for refused in [data.path(), inside.as_path(), &std::env::temp_dir()] {
            let err = workloads
                .open(refused)
                .err()
                .unwrap_or_else(|| panic!("{} should be refused", refused.display()));
            assert!(
                format!("{err:#}").contains("a host plugin mounts"),
                "{err:#}"
            );
        }
        workloads
            .open(unrelated.path())
            .expect("a directory apart from the plugin's is still permitted");

        // A plugin that fails or stops restarting drops its registration; its
        // directories stay closed for the host's life all the same.
        drop(resolved);
        assert!(
            workloads.open(data.path()).is_err(),
            "an unloaded plugin's directories stay closed to workloads"
        );
    }

    #[tokio::test]
    async fn plugin_volumes_no_mount_uses_are_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let used = dir.path().join("used");
        let unused = dir.path().join("unused");
        std::fs::create_dir(&used).unwrap();
        std::fs::create_dir(&unused).unwrap();
        let policy = HostPathPolicy::new([], [dir.path().to_path_buf()], None, None);

        let resolved = resolve_plugin_volumes(
            "vol",
            &[
                host_path("used", &used),
                host_path("unused", &unused),
                host_path("missing", &dir.path().join("missing")),
            ],
            &[mount("used", "/used", true)],
            &policy,
        )
        .await
        .expect("an unmounted volume is not opened, so a missing one is no error");
        assert_eq!(resolved.mounts.len(), 1);
        policy
            .open(&unused)
            .expect("an unmounted volume is not closed to workloads");
        assert!(policy.open(&used).is_err());
    }

    #[tokio::test]
    async fn plugin_volumes_stay_closed_after_the_component_fails_to_load() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let engine = Engine::builder()
            .with_allowed_host_paths([data.path().to_path_buf()])
            .build()?;

        let result = ComponentHostPlugin::builder()
            .id("invalid")
            .wasm(b"invalid WebAssembly")
            .engine(engine.clone())
            .volumes([host_path("data", data.path())].into())
            .volume_mounts([mount("data", "/data", true)].into())
            .build()
            .await;
        assert!(result.is_err(), "invalid WebAssembly must fail to load");
        let err = engine
            .host_paths()
            .open(data.path())
            .expect_err("a plugin volume stays reserved after its plugin fails to load");
        assert!(
            err.to_string().contains("a host plugin mounts"),
            "unexpected error: {err:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn plugin_volumes_refuse_what_cannot_be_preopened() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("weights.gguf");
        std::fs::write(&file, b"not a directory").unwrap();
        let models = || vec![host_path("models", dir.path())];
        let scratch = Volume {
            name: "scratch".to_string(),
            volume_type: VolumeType::EmptyDir(crate::types::EmptyDirVolume {}),
        };

        for (volumes, mounts, expected) in [
            (
                models(),
                vec![mount("models", "models", true)],
                "must be absolute",
            ),
            (
                models(),
                vec![
                    mount("models", "/models", true),
                    mount("models", "/models", false),
                ],
                "two volumeMounts mount at",
            ),
            (
                models(),
                vec![
                    mount("models", "/models", true),
                    mount("models", "/models/", false),
                ],
                "two volumeMounts mount at",
            ),
            (
                models(),
                vec![mount("models", "/a/../models", true)],
                "must not contain",
            ),
            (
                models(),
                vec![mount("weights", "/models", true)],
                "does not declare",
            ),
            (
                vec![
                    host_path("models", dir.path()),
                    host_path("models", dir.path()),
                ],
                vec![],
                "two volumes are named 'models'",
            ),
            (vec![host_path("", dir.path())], vec![], "empty name"),
            (vec![scratch.clone()], vec![], "do not support yet"),
            (
                vec![host_path("models", &dir.path().join("missing"))],
                vec![mount("models", "/models", true)],
                "failed to resolve hostPath volume",
            ),
            (
                vec![host_path("models", &file)],
                vec![mount("models", "/models", true)],
                "failed to open hostPath volume",
            ),
        ] {
            let err = resolve_plugin_volumes("vol", &volumes, &mounts, &HostPathPolicy::default())
                .await
                .err()
                .expect("declaration should be refused");
            let err = format!("{err:#}");
            assert!(err.contains(expected), "expected {expected:?}, got: {err}");
            assert!(err.contains("'vol'"), "error should name the plugin: {err}");
        }
    }

    #[tokio::test]
    async fn plugin_store_gets_its_volumes_each_time_it_is_built() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::builder().build().expect("failed to build engine");
        let resolved = resolve_plugin_volumes(
            "vol",
            &[host_path("models", dir.path())],
            &[mount("models", "/models", true)],
            &HostPathPolicy::default(),
        )
        .await
        .unwrap();
        let mut store_context = PluginStoreContext {
            allowed_hosts: Arc::from([]),
            allowed_ip_name_lookups: Arc::from([]),
            tls_policy: None,
            host_ref: None,
            network: crate::host::ports::NetworkHandle::new(),
            socket_policy: Arc::new(crate::sockets::policy::SocketPolicy::default()),
            volumes: resolved.mounts,
            _volume_registration: Arc::new(resolved.registration),
            delegation_state: None,
        };
        let store = build_plugin_store(&engine, "vol", &HashMap::new(), &store_context);
        assert_eq!(store.data().active_ctx.volume_mounts.len(), 1);

        // The directory was opened at load and the handle kept, so an
        // incarnation started after its path is gone still gets the volume:
        // nothing is opened by path again.
        let gone = dir.path().to_path_buf();
        drop(dir);
        // Windows keeps a folder while a handle to it is open, and the store
        // above holds one.
        if cfg!(not(windows)) {
            assert!(!gone.exists());
        }
        store_context.network = crate::host::ports::NetworkHandle::new();
        let store = build_plugin_store(&engine, "vol", &HashMap::new(), &store_context);
        assert_eq!(store.data().active_ctx.volume_mounts.len(), 1);
    }
}
