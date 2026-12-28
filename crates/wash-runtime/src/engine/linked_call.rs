//! Cross-component dynamic-linker call machinery.
//!
//! When one component in a workload imports a function that another component
//! exports, the linker wires the import to one of the `invoke_*` helpers here.
//! Each call is dispatched, by signature, down one of these paths (see
//! [`LinkedTarget`]):
//!
//! - the **shared-store path** ([`invoke_shared_store_linked_export`]), where
//!   the callee was pre-instantiated into the caller's long-lived store and
//!   handles can cross the boundary by identity,
//! - the **ephemeral path** ([`invoke_ephemeral_linked_export`]), where a
//!   plain-value call runs in a throwaway store built per call, and
//! - the **service path** ([`invoke_service_export`]), where the callee is the
//!   workload's long-lived service and the call is delivered to the instance
//!   already running it rather than to a store of its own. Only a host
//!   component plugin's call reaches this: within a workload, a service is
//!   never a callee.
//!
//! Store creation for both paths is also here: [`ComponentCtxTemplate`] is the
//! cheap recipe for a component's [`Ctx`], [`build_ctx_from_template`] turns one
//! into a [`Ctx`], and [`new_store_from_templates`] / [`new_ephemeral_store`]
//! assemble the store (pre-instantiating the linked components). See
//! [`EphemeralLinkedCall`] for how the ephemeral path is captured at link time.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Weak};

use tokio::sync::RwLock;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, trace};
use wasmtime::component::{
    Accessor, ComponentExportIndex, InstancePre, Val,
    types::{ComponentFunc, Type},
};
use wasmtime::error::Context as _;
use wasmtime::{AsContext, AsContextMut, StoreContextMut};
use wasmtime_wasi::WasiCtxBuilder;

use crate::engine::abandon::AbandonedCallPolicy;
#[cfg(feature = "wasi-tls")]
use crate::engine::ctx::SharedTlsProvider;
use crate::engine::ctx::{AccessorActiveCtxGuard, Ctx, SharedCtx};
use crate::engine::instance_driver::{InstanceJob, LinkedCall, LinkedJob};
use crate::engine::instance_pool::{self, ComponentInstance, InstancePool};
use crate::engine::store::relocate::{self, Relocated};
use crate::engine::store::stream_pump::Done;
use crate::engine::value::{carries_cross_store_handle, lift_results, lower_params};
use crate::engine::volumes::{ResolvedVolumeMount, resolve_component_volume_mounts_in_map};
use crate::engine::workload::{WorkloadComponent, WorkloadMetadata};
use crate::sockets::{self, loopback};

/// A cheap, cloneable recipe for building a component's [`Ctx`].
///
/// Constructing a [`Ctx`] is comparatively expensive (it canonicalizes volume
/// mounts, builds a fresh `WasiCtx`, sockets ctx, etc.), and a single store may
/// need a ctx for the active component *and* for each component linked into it.
/// Rather than re-derive those inputs from [`WorkloadMetadata`] every time, we
/// snapshot the per-component pieces once into this template via
/// [`ComponentCtxTemplate::from_metadata`] and hand it to
/// [`build_ctx_from_template`], which turns it into an actual [`Ctx`] for a
/// given `store_id`.
///
/// Templates drive store creation on both linked-call paths:
/// [`new_store_from_templates`] builds the long-lived request/service store
/// (one active template + the linked templates), and the ephemeral path
/// rebuilds templates per call from metadata inside [`new_ephemeral_store`].
/// The `tls_provider` field is populated (under `wasi-tls`) at the
/// [`EphemeralLinkedCall`] construction site so the ephemeral path doesn't drop
/// TLS support that the request path has.
#[derive(Clone)]
pub(crate) struct ComponentCtxTemplate {
    shared_store_components: std::collections::HashSet<Arc<str>>,
    component_id: Arc<str>,
    workload_id: Arc<str>,
    workload_namespace: Arc<str>,
    workload_owner: Option<crate::types::WorkloadOwner>,
    local_resources: crate::types::LocalResources,
    volume_mounts: Vec<ResolvedVolumeMount>,
    plugins: Option<Arc<crate::engine::ctx::StorePlugins>>,
    loopback: Arc<std::sync::Mutex<loopback::Network>>,
    /// The host-level half of this component's socket policy: enforcement mode,
    /// address ranges, whether host-loopback access is enabled at all, and the
    /// budget. The workload-level half (`allowedHosts`,
    /// `allowedHostLoopbackPorts`) comes from `local_resources` and is layered over
    /// this when the check is built.
    socket_policy: Arc<crate::sockets::policy::SocketPolicy>,
    /// The host-wide guest memory budget this component's stores draw on.
    guest_memory: Arc<crate::engine::guest_memory::GuestMemoryBudget>,
    /// What every store built from this template is configured with.
    store_settings: crate::engine::store_settings::StoreSettings,
    initial_fibers: u32,
    /// The workload deploy's trap hints.
    trap_hints: Arc<crate::engine::trap_remediation::TrapHints>,
    /// The run's teardown flag.
    run_released: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "wasi-tls")]
    tls_provider: Option<SharedTlsProvider>,
}

impl ComponentCtxTemplate {
    fn from_metadata(metadata: &WorkloadMetadata) -> Self {
        Self {
            shared_store_components: metadata.shared_store_components.clone(),
            component_id: metadata.id.clone(),
            workload_id: metadata.workload_id.clone(),
            workload_namespace: Arc::from(metadata.workload_namespace()),
            workload_owner: metadata.workload_owner().cloned(),
            local_resources: metadata.local_resources.clone(),
            volume_mounts: metadata.resolved_volume_mounts.clone(),
            plugins: metadata.store_plugins.clone(),
            loopback: metadata.loopback.clone(),
            socket_policy: metadata.socket_policy.clone(),
            guest_memory: metadata.guest_memory.clone(),
            store_settings: metadata.store_settings,
            initial_fibers: metadata.initial_fibers,
            trap_hints: metadata.trap_hints.clone(),
            run_released: metadata.run_released.clone(),
            #[cfg(feature = "wasi-tls")]
            tls_provider: None,
        }
    }
}

#[cfg(not(feature = "wasi-tls"))]
pub(crate) fn component_ctx_template_from_metadata(
    metadata: &WorkloadMetadata,
) -> ComponentCtxTemplate {
    ComponentCtxTemplate::from_metadata(metadata)
}

#[cfg(feature = "wasi-tls")]
pub(crate) fn component_ctx_template_from_metadata_with_tls(
    metadata: &WorkloadMetadata,
    tls_provider: Option<SharedTlsProvider>,
) -> ComponentCtxTemplate {
    let mut template = ComponentCtxTemplate::from_metadata(metadata);
    template.tls_provider = tls_provider;
    template
}

/// A workload's components, keyed by id.
pub(super) type ComponentMap = RwLock<BTreeMap<Arc<str>, Box<WorkloadComponent>>>;

/// Everything needed to spin up a throwaway store for a single cross-component
/// linked call.
///
/// # Where it fits in a cross-component call
///
/// When a component (`active_component_id`) imports a function that another
/// component in the same workload exports, the dynamic linker routes the call
/// to one of two paths, chosen at link time by [`func_is_ephemeral_safe`]:
///
/// - **Shared-store path** — used when the call's signature carries a handle
///   that must keep its identity across the boundary (resource/borrow/stream/
///   future/error-context; see [`carries_cross_store_handle`]). The callee is
///   instantiated once into the caller's long-lived store and reused
///   ([`invoke_shared_store_linked_export`]).
/// - **Ephemeral path** — used when every parameter and result is a *plain
///   value* (no cross-store handle). The call runs in a brand-new store that is
///   instantiated, invoked, and dropped per call
///   ([`invoke_ephemeral_linked_export`]), so its core-instance slots are
///   reclaimed immediately. Plain values copy cleanly across the store
///   boundary, so nothing is lost by not sharing a store.
///
/// This struct is the captured input for that second path. One
/// `Arc<EphemeralLinkedCall>` is built per eligible import during
/// `link_components` and stored on the [`LinkedExportInvocation`]; each call
/// hands it to [`new_ephemeral_store`], which rebuilds the active + linked
/// [`ComponentCtxTemplate`]s from current metadata (`components`),
/// pre-instantiates the linked components into the fresh store, and runs the
/// export. Wrapped in `Arc` so the per-call clone is a pointer bump rather than
/// a deep copy of the engine/handler/component map.
#[derive(Clone)]
pub(crate) struct EphemeralLinkedCall {
    /// The callee, pre-linked and ready to instantiate into whichever store
    /// this call ends up running in.
    pub(crate) pre: InstancePre<SharedCtx>,
    pub(crate) engine: wasmtime::Engine,
    pub(crate) stream_payloads: Arc<super::stream_payload::StreamPayloads>,
    /// See [`crate::host::http::live_handler`] for why this is weak.
    pub(crate) http_handler: crate::host::HostRef,
    /// The meter of the host this call runs on; see
    /// [`crate::engine::abandon::StoreMetering`].
    pub(crate) invocation: crate::observability::InvocationMeter,
    /// Weak because the importer's linker, which holds this call, lives in this
    /// same map: a strong handle would keep a stopped workload's components
    /// alive. Upgraded per call by [`Self::components`].
    pub(crate) components: Weak<ComponentMap>,
    pub(crate) active_component_id: Arc<str>,
    pub(crate) linked_component_ids: Vec<Arc<str>>,
    #[cfg(feature = "wasi-tls")]
    pub(crate) tls_provider: Option<SharedTlsProvider>,
    /// How this call moves its args/results across the store boundary.
    pub(crate) mode: EphemeralCallMode,
}

impl EphemeralLinkedCall {
    /// The workload's component map, or an error once the workload has stopped.
    fn components(&self) -> anyhow::Result<Arc<ComponentMap>> {
        self.components.upgrade().ok_or_else(|| {
            anyhow::anyhow!(
                "linked component '{}' belongs to a workload that has stopped",
                self.active_component_id
            )
        })
    }
}

/// How an ephemeral linked call transfers its args/results across the store
/// boundary, decided by the signature classification at link time.
#[derive(Clone)]
pub(crate) enum EphemeralCallMode {
    /// Handle-free call: params/results are copied directly.
    PlainValue,
    /// The signature carries a bridgeable `stream<T>` or `future<T>`, so
    /// args/results are relocated across the boundary (see [`relocate`]), driven
    /// by these param/result types.
    Relocated {
        param_tys: Arc<[Type]>,
        result_tys: Arc<[Type]>,
    },
}

fn type_is_ephemeral_safe(ty: &Type) -> bool {
    !carries_cross_store_handle(ty)
}

/// Whether every one of `tys` is a plain value, so a call carrying them copies
/// cleanly into an ephemeral store. The type-list form of
/// [`func_is_ephemeral_safe`], for a caller holding params and results
/// separately rather than as one [`ComponentFunc`].
#[cfg(feature = "host-component-plugins")]
pub(crate) fn types_are_ephemeral_safe(tys: &[Type]) -> bool {
    tys.iter().all(type_is_ephemeral_safe)
}

pub(crate) fn func_is_ephemeral_safe(func_ty: &ComponentFunc) -> bool {
    func_ty.params().all(|(_, ty)| type_is_ephemeral_safe(&ty))
        && func_ty.results().all(|ty| type_is_ephemeral_safe(&ty))
}

fn type_is_relocatable(
    ty: &Type,
    payloads: &super::stream_payload::StreamPayloads,
    allow_resources: bool,
) -> bool {
    if !carries_cross_store_handle(ty) {
        return true;
    }
    match ty {
        Type::Own(_) | Type::Borrow(_) => allow_resources,
        Type::Stream(st) => st.ty().is_none_or(|e| payloads.supports(&e)),
        Type::Future(ft) => ft.ty().is_none_or(|e| payloads.supports(&e)),
        Type::List(t) => type_is_relocatable(&t.ty(), payloads, allow_resources),
        Type::FixedLengthList(t) => type_is_relocatable(&t.ty(), payloads, allow_resources),
        Type::Option(t) => type_is_relocatable(&t.ty(), payloads, allow_resources),
        Type::Tuple(t) => t
            .types()
            .all(|t| type_is_relocatable(&t, payloads, allow_resources)),
        Type::Record(t) => t
            .fields()
            .all(|f| type_is_relocatable(&f.ty, payloads, allow_resources)),
        Type::Variant(t) => t.cases().all(|c| {
            c.ty.is_none_or(|t| type_is_relocatable(&t, payloads, allow_resources))
        }),
        Type::Result(t) => {
            t.ok()
                .is_none_or(|t| type_is_relocatable(&t, payloads, allow_resources))
                && t.err()
                    .is_none_or(|t| type_is_relocatable(&t, payloads, allow_resources))
        }
        Type::Map(t) => {
            type_is_relocatable(&t.key(), payloads, allow_resources)
                && type_is_relocatable(&t.value(), payloads, allow_resources)
        }
        // error-context: not relocatable across stores.
        _ => false,
    }
}

/// Whether every param/result of `func_ty` can cross into a companion store:
/// resources as proxies, and streams and futures by relocation.
pub(crate) fn func_is_companion_safe(
    func_ty: &ComponentFunc,
    payloads: &super::stream_payload::StreamPayloads,
) -> bool {
    func_ty
        .params()
        .map(|(_, ty)| ty)
        .chain(func_ty.results())
        .all(|ty| type_is_relocatable(&ty, payloads, true))
}

fn type_is_bridge_safe(ty: &Type, payloads: &super::stream_payload::StreamPayloads) -> bool {
    type_is_relocatable(ty, payloads, false)
}

/// Whether every one of `tys` can cross stores in a plugin callback, either via
/// stream/future relocation or companion/service resource proxying.
#[cfg(feature = "host-component-plugins")]
pub(crate) fn types_are_callback_safe(
    tys: &[Type],
    payloads: &super::stream_payload::StreamPayloads,
) -> bool {
    tys.iter().all(|ty| type_is_relocatable(ty, payloads, true))
}

/// Whether every one of `tys` is [`type_is_bridge_safe`]. The type-list form of
/// [`func_is_bridge_safe`], for a caller holding params and results separately
/// rather than as one [`ComponentFunc`].
pub(crate) fn types_are_bridge_safe(
    tys: &[Type],
    payloads: &super::stream_payload::StreamPayloads,
) -> bool {
    tys.iter().all(|ty| type_is_bridge_safe(ty, payloads))
}

/// Whether every param/result of `func_ty` is [`type_is_bridge_safe`], so a call
/// carrying a `stream<T>`/`future<T>` can still run in an ephemeral store (with
/// relocation) instead of being pinned to the shared store.
pub(crate) fn func_is_bridge_safe(
    func_ty: &ComponentFunc,
    payloads: &super::stream_payload::StreamPayloads,
) -> bool {
    func_ty
        .params()
        .all(|(_, ty)| type_is_bridge_safe(&ty, payloads))
        && func_ty
            .results()
            .all(|ty| type_is_bridge_safe(&ty, payloads))
}

/// Copy a component's manifest environment into a WASI CLI context.
///
/// Shared by the store template and [`crate::engine::command`], which rebuilds
/// the CLI context to give one invocation its own arguments and streams and
/// must end up with the same variables.
pub(crate) fn apply_environment(
    builder: &mut WasiCtxBuilder,
    environment: &std::collections::HashMap<String, String>,
) {
    let pairs = environment
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    builder.envs(&pairs);
}

/// `wasi:random/random` drawn from the calling thread's generator.
///
/// A WASI context left to its default boxes a ChaCha generator of its own, a
/// few hundred bytes held for as long as the store lives, which a warm
/// instance does indefinitely. `rand`'s thread generator is the same kind of
/// cryptographically secure generator, seeded from the OS and reseeded as it
/// goes, so sharing it gives the guest the same guarantee for no per-store
/// state.
struct ThreadRandom;

impl rand::TryRng for ThreadRandom {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        rand::rng().try_next_u32()
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        rand::rng().try_next_u64()
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        rand::rng().try_fill_bytes(dst)
    }
}

impl rand::TryCryptoRng for ThreadRandom {}

async fn build_ctx_from_template(
    template: &ComponentCtxTemplate,
    http_handler: &crate::host::HostRef,
    all_volume_mounts: &[ResolvedVolumeMount],
    store_id: &Arc<str>,
    is_service: bool,
) -> anyhow::Result<Ctx> {
    let mut wasi_ctx_builder = WasiCtxBuilder::new();
    apply_environment(&mut wasi_ctx_builder, &template.local_resources.environment);
    wasi_ctx_builder
        .inherit_stdout()
        .inherit_stderr()
        .secure_random(ThreadRandom);

    let kind = if is_service {
        sockets::policy::GuestKind::Service
    } else {
        sockets::policy::GuestKind::Component
    };
    // Keyed on the workload, not the component: a workload's components share
    // one allowance, the same way they share one virtual network.
    let policy = Arc::new(template.socket_policy.for_guest(
        kind,
        &template.workload_id,
        Arc::clone(&template.local_resources.allowed_hosts),
        Arc::clone(&template.local_resources.allowed_host_loopback_ports),
    ));
    let sockets_ctx = sockets::WasiSocketsCtx::for_store(
        policy,
        Arc::clone(&template.loopback),
        Arc::clone(&template.local_resources.allowed_ip_name_lookups),
    );

    let mut ctx_builder = Ctx::builder(template.workload_id.clone(), template.component_id.clone())
        .with_host(http_handler)
        .with_store_id(Arc::clone(store_id))
        .with_wasi_ctx(wasi_ctx_builder.build())
        .with_sockets(sockets_ctx)
        .with_allowed_hosts(template.local_resources.allowed_hosts.clone())
        .with_run_released(Arc::clone(&template.run_released))
        .with_workload_owner(
            Arc::clone(&template.workload_namespace),
            template.workload_owner.clone(),
        );

    if let Some(plugins) = &template.plugins {
        ctx_builder = ctx_builder.with_store_plugins(Arc::clone(plugins));
    }

    #[cfg(feature = "wasi-tls")]
    if let Some(provider) = template.tls_provider.clone() {
        ctx_builder = ctx_builder.with_tls_provider(provider);
    }

    let mut ctx = ctx_builder.build();
    ctx.volume_mounts = all_volume_mounts.to_vec();
    ctx.trap_hints = Arc::clone(&template.trap_hints);
    Ok(ctx)
}

pub(crate) fn shared_store_links(
    active: &ComponentCtxTemplate,
    linked: &[ComponentCtxTemplate],
) -> std::collections::HashSet<Arc<str>> {
    let mut shared = active.shared_store_components.clone();
    loop {
        let previous = shared.len();
        for template in linked {
            if shared.contains(&template.component_id) {
                shared.extend(template.shared_store_components.iter().cloned());
            }
        }
        if shared.len() == previous {
            return shared;
        }
    }
}

pub(crate) async fn new_store_from_templates(
    engine: &wasmtime::Engine,
    stream_payloads: &Arc<super::stream_payload::StreamPayloads>,
    http_handler: &crate::host::HostRef,
    active: &ComponentCtxTemplate,
    linked: &[ComponentCtxTemplate],
    linked_instances: &[(Arc<str>, InstancePre<SharedCtx>)],
    is_service: bool,
) -> anyhow::Result<wasmtime::Store<SharedCtx>> {
    let store_id: Arc<str> = crate::ids::now_v7().to_string().into();
    let all_volume_mounts = std::iter::once(active)
        .chain(linked.iter())
        .flat_map(|template| template.volume_mounts.clone())
        .collect::<Vec<_>>();
    let active_ctx = build_ctx_from_template(
        active,
        http_handler,
        &all_volume_mounts,
        &store_id,
        is_service,
    )
    .await?;
    let mut shared_ctx = SharedCtx::new(active_ctx).with_guest_memory(&active.guest_memory);
    shared_ctx.stream_payloads = Arc::clone(stream_payloads);

    for linked in linked {
        let linked_ctx =
            build_ctx_from_template(linked, http_handler, &all_volume_mounts, &store_id, false)
                .await?;
        shared_ctx
            .contexts
            .insert(linked.component_id.clone(), linked_ctx);
    }

    let mut store = wasmtime::Store::new(engine, shared_ctx);
    // Trap for every store built here, services included: trapping a service
    // means a supervisor restart, which beats carrying a wedged call forever.
    crate::engine::store_settings::configure_store(
        &mut store,
        active.store_settings,
        AbandonedCallPolicy::Trap,
    );
    super::store_settings::apply_fiber_budget(&mut store, active.initial_fibers);

    let active_id = active.component_id.clone();
    for (linked_id, linked_pre) in linked_instances {
        store.data_mut().set_active_ctx(linked_id)?;
        let instantiate_result = linked_pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| crate::engine::pool_usage::explain_instantiate_failure(store.data(), e));
        store.data_mut().set_active_ctx(&active_id)?;
        // Context rather than a new error, so the pool refusal and its remedy
        // stay in the chain underneath.
        let instance = instantiate_result
            .with_context(|| format!("failed to instantiate linked component '{linked_id}'"))?;

        store
            .data_mut()
            .exporter_instances
            .insert(linked_id.clone(), instance);
    }

    Ok(store)
}

/// The callee's warm-instance pool, or `None` when this store must not be
/// parked — see [`instance_pool::poolable`], which also accounts for the linked
/// components instantiated into the same store.
///
/// Read from the component map per call rather than captured at link time, so
/// a component whose entry is replaced does not keep serving from a pool that
/// belongs to the old entry.
async fn callee_instance_pool(call: &EphemeralLinkedCall) -> Option<Arc<InstancePool>> {
    let components = call.components().ok()?;
    let components = components.read().await;
    let linked: HashSet<Arc<str>> = call.linked_component_ids.iter().cloned().collect();
    instance_pool::poolable(&components, &call.active_component_id, &linked)
}

/// What a linked call is measured under, or an empty set when nothing will
/// record it.
///
/// The identity is the *callee's*, because it is the callee's guest code the
/// histogram times, and every path that runs that code uses this — pooled or in
/// a store of its own, plain args or relocated ones.
///
/// Nothing records unless the host chose the epoch meter, so on every other
/// host this is a read lock, a `format!` and six allocations per linked call
/// for a value no one reads. An empty set is what a sample that records nothing
/// needs.
pub(crate) async fn linked_attributes(
    call: &EphemeralLinkedCall,
    inv: &LinkedExportInvocation,
) -> Arc<[opentelemetry::KeyValue]> {
    let Some(identity) = callee_identity(call).await else {
        return Arc::from([]);
    };
    identity.attributes(
        "linked",
        &format!("{}#{}", inv.import_name, inv.export_name),
    )
}

pub(crate) async fn new_ephemeral_store(
    call: &EphemeralLinkedCall,
) -> anyhow::Result<wasmtime::Store<SharedCtx>> {
    let mut component_ids = call.linked_component_ids.clone();
    component_ids.push(call.active_component_id.clone());
    component_ids.sort();
    component_ids.dedup();
    let components = call.components()?;
    resolve_component_volume_mounts_in_map(&components, &component_ids).await?;

    // One read-lock scope: `pre_instantiate_ref` needs only read access, so
    // concurrent ephemeral calls don't serialize on a write lock. Nothing is
    // retained past this store.
    #[cfg(feature = "wasi-tls")]
    let template_of = |metadata: &WorkloadMetadata| {
        component_ctx_template_from_metadata_with_tls(metadata, call.tls_provider.clone())
    };
    #[cfg(not(feature = "wasi-tls"))]
    let template_of = component_ctx_template_from_metadata;

    let (active, linked, mut linked_instances) = {
        let components = components.read().await;
        let active = template_of(
            &components
                .get(&call.active_component_id)
                .with_context(|| {
                    format!(
                        "ephemeral linked component '{}' not found",
                        call.active_component_id
                    )
                })?
                .metadata,
        );
        let mut linked = Vec::with_capacity(call.linked_component_ids.len());
        let mut linked_instances = Vec::with_capacity(call.linked_component_ids.len());
        for component_id in &call.linked_component_ids {
            let component = components
                .get(component_id)
                .with_context(|| format!("linked component '{component_id}' not found"))?;
            linked.push(template_of(&component.metadata));
            linked_instances.push((
                component_id.clone(),
                component.pre_instantiate_ref().map_err(|e| {
                    anyhow::anyhow!(
                        "failed to pre-instantiate linked components for ephemeral call: {e}"
                    )
                })?,
            ));
        }
        (active, linked, linked_instances)
    };

    let shared = shared_store_links(&active, &linked);
    linked_instances.retain(|(id, _)| shared.contains(id));
    let store = new_store_from_templates(
        &call.engine,
        &call.stream_payloads,
        &call.http_handler,
        &active,
        &linked,
        &linked_instances,
        false,
    )
    .await?;
    if let Some(identity) = callee_identity(call).await {
        store
            .data()
            .executed
            .set_identity(identity, call.invocation.clone());
    }
    Ok(store)
}

/// The callee's manifest identity, for stamping a store or naming a call.
///
/// `None` when nothing will read it, or when the component has left the map —
/// a call racing a teardown, which is about to fail anyway.
async fn callee_identity(
    call: &EphemeralLinkedCall,
) -> Option<crate::observability::WorkloadIdentity> {
    if !call.invocation.is_enabled() {
        return None;
    }
    let components = call.components().ok()?;
    let components = components.read().await;
    let component = components.get(&call.active_component_id)?;
    Some(crate::observability::WorkloadIdentity::new(
        component.metadata().workload_namespace(),
        component.metadata().workload_name(),
        component.name(),
    ))
}

#[derive(Clone)]
pub(crate) struct LinkedExportInvocation {
    pub(crate) import_name: Arc<str>,
    pub(crate) export_name: Arc<str>,
    pub(crate) plugin_component_id: Arc<str>,
    pub(crate) func_idx: ComponentExportIndex,
    pub(crate) param_tys: Arc<std::sync::OnceLock<Arc<[Type]>>>,
    pub(crate) target: LinkedTarget,
    /// Whether the resolved interface is `wasi:cli/run`. Recorded at link time
    /// from the resolved interface rather than `import_name`, because an
    /// `(implements ..)` import carries its label in `import_name`.
    pub(crate) is_cli_run: bool,
}

/// Where a linked call runs, decided when the import was wired.
#[derive(Clone)]
pub(crate) enum LinkedTarget {
    /// The callee was pre-instantiated into the caller's own store and is
    /// reached through it, so handles keep their identity across the call.
    SharedStore,
    /// The callee gets a store of its own — one of its warm instances, or one
    /// built for this call — and the call's values are copied or relocated into
    /// it.
    Ephemeral(Arc<EphemeralLinkedCall>),
    /// The callee runs in a lazily started companion store scoped to the root
    /// caller's store lifetime so handle-bearing sync calls never re-enter the
    /// caller's event loop.
    Companion(Arc<crate::engine::companion::CompanionTarget>),
    /// The callee is the workload's long-lived service, which is never
    /// instantiated a second time: the call is delivered to the instance
    /// already running (see [`crate::engine::dispatch`]). Only a host component
    /// plugin's call is ever wired this way.
    #[cfg(feature = "host-component-plugins")]
    Service(Arc<ServiceExportCall>),
}

impl LinkedExportInvocation {
    pub(crate) fn for_caller(&self, signature: &ComponentFunc) -> Self {
        let mut invocation = self.clone();
        if let LinkedTarget::Companion(target) = &self.target
            && target
                .param_tys
                .iter()
                .chain(target.result_tys.iter())
                .any(super::value::resource_in_payload)
        {
            invocation.target =
                LinkedTarget::Companion(Arc::new(super::companion::CompanionTarget {
                    call: target.call.clone(),
                    callback_group: target.callback_group.clone(),
                    param_tys: signature.params().map(|(_, ty)| ty).collect(),
                    result_tys: signature.results().collect(),
                    retain: target.retain,
                }));
        }
        #[cfg(feature = "host-component-plugins")]
        if let LinkedTarget::Service(target) = &self.target
            && target
                .param_tys
                .iter()
                .chain(target.result_tys.iter())
                .any(super::value::resource_in_payload)
        {
            invocation.target = LinkedTarget::Service(Arc::new(ServiceExportCall {
                param_tys: signature.params().map(|(_, ty)| ty).collect(),
                result_tys: signature.results().collect(),
                ..(**target).clone()
            }));
        }
        invocation
    }
}

pub(crate) async fn invoke_linked_async_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
) -> wasmtime::Result<()> {
    let mut resources = if matches!(inv.target, LinkedTarget::Companion(_)) {
        accessor.with(|mut access| {
            super::companion::CapturedResources::capture(&mut access.as_context_mut(), params)
        })?
    } else {
        super::companion::CapturedResources::default()
    };
    let result = invoke_captured_export(accessor, params, results, inv, &mut resources).await;
    resources.finish_loans(accessor).await?;
    result
}

pub(crate) async fn invoke_captured_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    captured: &mut super::companion::CapturedResources,
) -> wasmtime::Result<()> {
    match &inv.target {
        // The callee runs in a store of its own, so an exit ends that store
        // alone and is the callee's to report, never the caller's.
        LinkedTarget::Ephemeral(call) => invoke_ephemeral_linked_export(
            accessor,
            params,
            results,
            inv,
            call,
            &mut captured.extracted_handles,
        )
        .await
        .or_else(|e| contain_cli_run_exit(results, inv, e))
        .map_err(confine_callee_exit),
        LinkedTarget::Companion(target) => crate::engine::companion::invoke_companion_async_export(
            accessor, params, results, inv, target, captured,
        )
        .await
        .or_else(|e| contain_cli_run_exit(results, inv, e))
        .map_err(confine_callee_exit),
        #[cfg(feature = "host-component-plugins")]
        LinkedTarget::Service(service_call) => {
            invoke_service_export(accessor, params, results, inv, service_call, captured).await
        }
        // The callee shares the caller's store, so its exit is the store's.
        LinkedTarget::SharedStore => {
            invoke_shared_store_linked_export(accessor, params, results, inv).await
        }
    }
}

/// Turn a callee's `wasi:cli/exit` that [`contain_cli_run_exit`] did not
/// answer into plain text.
///
/// The callee ran in a store of its own, so its exit status belongs to that
/// store. Left typed, an [`I32Exit`] reaching the caller's store would be read
/// as the caller exiting.
///
/// [`I32Exit`]: wasmtime_wasi::I32Exit
fn confine_callee_exit(err: wasmtime::Error) -> wasmtime::Error {
    match err
        .chain()
        .find_map(|e| e.downcast_ref::<wasmtime_wasi::I32Exit>())
    {
        Some(exit) => wasmtime::format_err!("linked callee exited with status {}: {err:#}", exit.0),
        None => err,
    }
}

/// Answer a `wasi:cli/run` call whose callee left through `wasi:cli/exit`
/// instead of returning.
///
/// `exit` is delivered as an error carrying [`I32Exit`], and an error out of a
/// linked call faults the caller's store, so a callee exiting on purpose, even
/// with success, would take down the service or plugin that ran it. `run`'s
/// own `result` already says success or failure, so the status becomes the
/// answer. The number itself has nowhere to go in a bare `result`, so it is
/// logged.
///
/// Only for a callee in a store of its own, which the exit ends: a callee
/// sharing the caller's store leaves that store unusable, so there the exit
/// stays the store's. Only `wasi:cli/run`, too: another interface's result has
/// an error arm the host cannot generally build.
///
/// [`I32Exit`]: wasmtime_wasi::I32Exit
fn contain_cli_run_exit(
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    err: wasmtime::Error,
) -> wasmtime::Result<()> {
    if !inv.is_cli_run {
        return Err(err);
    }
    // The exit is raised deep inside the guest call, so it arrives as the cause
    // of a trap rather than as the error itself.
    let Some(status) = err
        .chain()
        .find_map(|e| e.downcast_ref::<wasmtime_wasi::I32Exit>())
        .map(|e| e.0)
    else {
        return Err(err);
    };
    let [slot] = results else {
        return Err(err);
    };
    debug!(
        status,
        interface = %inv.import_name,
        component = %inv.plugin_component_id,
        "linked wasi:cli/run exited"
    );
    *slot = Val::Result(if status == 0 { Ok(None) } else { Err(None) });
    Ok(())
}

/// Dispatch an ephemeral linked call to either the plain-value copy path or the
/// `stream`-relocating path, by the signature classification recorded at link
/// time.
pub(super) async fn invoke_ephemeral_linked_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    ephemeral_call: &Arc<EphemeralLinkedCall>,
    extracted: &mut usize,
) -> wasmtime::Result<()> {
    match &ephemeral_call.mode {
        EphemeralCallMode::Relocated {
            param_tys,
            result_tys,
        } => {
            invoke_ephemeral_relocated(
                accessor,
                params,
                results,
                inv,
                ephemeral_call,
                (param_tys, result_tys),
                extracted,
            )
            .await
        }
        EphemeralCallMode::PlainValue => {
            invoke_ephemeral_plain(params, results, inv, ephemeral_call).await
        }
    }
}

/// Run a `stream`-carrying async linked call in an ephemeral store, relocating
/// args/results across the boundary (see [`relocate`]).
///
/// Args are extracted in the caller store, so each source stream begins pumping
/// under the caller's long-lived runtime; the call then runs in a throwaway
/// store, where result streams are extracted before the store is torn down.
/// The task outlives the reply to drain result streams. Dropping a consumer
/// closes its pump channel, allowing the task to release the store.
async fn invoke_ephemeral_relocated(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    ephemeral_call: &Arc<EphemeralLinkedCall>,
    types: (&Arc<[Type]>, &Arc<[Type]>),
    extracted: &mut usize,
) -> wasmtime::Result<()> {
    // This path runs guest code like the plain one, so it is measured like it:
    // a signature carrying a `stream` or `future` is not a reason for a call to
    // be missing from the histogram.
    let (param_tys, result_tys) = types;
    let result_tys = Arc::clone(result_tys);
    let attributes = linked_attributes(ephemeral_call, inv).await;
    let args = accessor.with(|mut access| -> wasmtime::Result<_> {
        let mut pumps = Vec::new();
        let args = extract_arguments(
            access.as_context_mut(),
            params,
            param_tys,
            &mut pumps,
            extracted,
        )?;
        // A callee can return an argument reader while its producer still has
        // work to do. Keep a companion caller alive until that reader drains.
        if let Some(owner) = &access.as_context().data().payload_owner {
            owner.retain_pumps(pumps)?;
        }
        Ok(args)
    })?;

    let (ready_tx, ready_rx) =
        futures::channel::oneshot::channel::<wasmtime::Result<Vec<Relocated>>>();
    let ephemeral_call = Arc::clone(ephemeral_call);
    let callee_pre = ephemeral_call.pre.clone();
    let func_idx = inv.func_idx;
    let import_name = inv.import_name.clone();
    let export_name = inv.export_name.clone();

    // Deadline enforced from out here (see `crate::engine::abandon`); the flag
    // travels into the task, which registers it once the store exists.
    let call = crate::engine::abandon::DispatchedCall::new(
        "linked (relocated ephemeral store)",
        crate::timeouts::ephemeral_call(),
    );
    let call_flag = call.flag();

    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        "invoking relocated ephemeral dynamic export"
    );

    // Guard the store-driving task so a caller cancelled BEFORE results are ready
    // (e.g. a client disconnect) aborts the in-flight call and reclaims the
    // ephemeral store's core-instance slots, rather than leaving it to run to its
    // timeout. Once results are handed back the task must outlive this call to
    // drain result streams, so the guard is forgotten (detached) on success.
    let task = AbortOnDropHandle::new(tokio::task::spawn(async move {
        let mut store = match new_ephemeral_store(&ephemeral_call).await {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Err(wasmtime::format_err!("{e:#}")));
                return;
            }
        };
        // Watched for the store's whole run, the post-reply stream drain
        // included.
        let drain_flag = Arc::clone(&call_flag);
        let _abandoned = store.data().abandoned.watch(call_flag);
        let instance =
            match callee_pre.instantiate_async(&mut store).await.map_err(|e| {
                crate::engine::pool_usage::explain_instantiate_failure(store.data(), e)
            }) {
                Ok(i) => i,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
        // Lent to the call rather than moved into it: a trap ends
        // `run_concurrent` before the call can report it, so a failure before
        // the results are handed over is answered below. A trap while they
        // drain only cuts their streams short.
        let mut pending = Some(ready_tx);
        let reply = &mut pending;
        let ran = store
            .run_concurrent(async move |accessor| {
                let (relocated, dones) = async {
                    // get_func + arg injection inside run_concurrent: the store is
                    // in async-required mode after instantiate.
                    let (func, arg_vals, executed) =
                        accessor.with(|mut access| -> wasmtime::Result<_> {
                            let func =
                                instance.get_func(&mut access, func_idx).with_context(|| {
                                    format!(
                                    "function not found for linked import {import_name}.{export_name}"
                                )
                                })?;
                            let mut arg_vals = Vec::with_capacity(args.len());
                            for a in args {
                                arg_vals.push(relocate::inject(access.as_context_mut(), a)?);
                            }
                            let executed = Arc::clone(&access.get().executed);
                            Ok((func, arg_vals, executed))
                        })?;
                    let _sample = crate::engine::instance_driver::InvocationSample::start(
                        &executed, attributes,
                    );
                    let mut results_buf = vec![Val::Bool(false); result_tys.len()];
                    let call_timeout = crate::timeouts::ephemeral_call();
                    timeout(
                        call_timeout,
                        func.call_concurrent(accessor, &arg_vals, &mut results_buf),
                    )
                    .await
                    .map_err(|e| {
                        wasmtime::format_err!("function call timed out after {call_timeout:?}: {e}")
                    })??;
                    // Extract result streams in THIS store before it is dropped.
                    accessor.with(
                        |mut access| -> wasmtime::Result<(Vec<Relocated>, Vec<Done>)> {
                            let mut dones: Vec<Done> = Vec::new();
                            let out = extract_all(
                                access.as_context_mut(),
                                &results_buf,
                                &result_tys,
                                &mut dones,
                            )?;
                            Ok((out, dones))
                        },
                    )
                }
                .await?;

                if let Some(tx) = reply.take() {
                    let _ = tx.send(Ok(relocated));
                }
                // Keep the store alive until result streams drain, but bound
                // it: a consumer that never reads (or never drops) its result
                // stream would otherwise pin this ephemeral store — and its
                // core-instance slots — indefinitely. A transfer still making
                // progress past this bound is truncated when the store drops.
                // The `timeout` below is a future on this store, so it
                // cannot fire if the guest stops yielding mid-drain.
                // This timer runs off-store, and is cancelled when the
                // drain ends.
                let _drain_timer =
                    Arc::clone(&drain_flag).arm_after(crate::timeouts::stream_drain());
                let drain = async {
                    for done in dones {
                        let _ = done.await;
                    }
                };
                if timeout(crate::timeouts::stream_drain(), drain)
                    .await
                    .is_err()
                {
                    trace!("relocated ephemeral store drain timed out; dropping store");
                }
                Ok(())
            })
            .await;
        let failed = match ran {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(e) => {
                crate::engine::trap_remediation::note_guest_fault(store.data(), &e);
                Some(e)
            }
        };
        if let (Some(e), Some(tx)) = (failed, pending.take()) {
            let _ = tx.send(Err(e));
        }
    }));

    let relocated = call
        .await_reply(ready_rx)
        .await
        .ok_or_else(|| wasmtime::format_err!("ephemeral store produced no results in time"))?
        .map_err(|_| wasmtime::format_err!("ephemeral store dropped before producing results"))??;

    // The task drains result streams after the reply, without retaining a join handle.
    detach_after_reply(task);

    // Inject results into the caller store; result-stream producers pull from
    // the still-draining ephemeral store.
    accessor.with(|mut access| inject_results(access.as_context_mut(), relocated, results))?;

    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        "successfully invoked relocated ephemeral dynamic export"
    );

    Ok(())
}

fn detach_after_reply<T>(task: AbortOnDropHandle<T>) {
    drop(task.detach());
}

/// Run a plain-value async linked call.
///
/// A component that keeps instances warm serves this on one of them, alongside
/// whatever else that instance already has in flight (see
/// [`crate::engine::instance_driver`]). Otherwise — and when every warm
/// instance is busy and the pool is full — the call runs in a store built,
/// invoked and dropped for it alone, so its core-instance slots are reclaimed
/// immediately.
async fn invoke_ephemeral_plain(
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    ephemeral_call: &EphemeralLinkedCall,
) -> wasmtime::Result<()> {
    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        ?params,
        "invoking ephemeral dynamic export"
    );

    let pool = callee_instance_pool(ephemeral_call).await;
    let attributes = linked_attributes(ephemeral_call, inv).await;

    // The params travel into the pooled job. A job the pool declines hands
    // them back, so the cold path below reuses that allocation rather than
    // cloning them a second time.
    let mut declined_params = None;
    // As does an instance built for a pool that then declined the call: the
    // store of its own below is that instance.
    let mut reclaimed = None;

    if let Some(pool) = pool.as_ref() {
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        // Deadline enforced here, in the caller's task, outside the callee's
        // store — where a non-yielding callee cannot block it (see
        // `crate::engine::abandon`).
        let call = crate::engine::abandon::DispatchedCall::new(
            "linked (pooled)",
            crate::timeouts::ephemeral_call(),
        );
        let job = InstanceJob::Linked(Box::new(LinkedJob {
            call: LinkedCall {
                func_idx: inv.func_idx,
                params: params.to_vec(),
                results_len: results.len(),
                import_name: inv.import_name.clone(),
                export_name: inv.export_name.clone(),
                abandoned: call.flag(),
                attributes: Arc::clone(&attributes),
            },
            reply,
        }));
        // The label belongs to store creation alone: a component that will not
        // instantiate fails inside `offer_or_install` too, and reporting that as
        // a store failure points an operator at the wrong thing.
        let outcome = instance_pool::offer_or_install(pool, &ephemeral_call.pre, job, || async {
            new_ephemeral_store(ephemeral_call)
                .await
                .map_err(|e| anyhow::anyhow!("new pooled store creation failed: {e:#}"))
        })
        .await
        .map_err(|e| wasmtime::format_err!("{e:#}"))?;
        match outcome {
            Ok(()) => {
                let vals = call
                    .await_reply(reply_rx)
                    .await
                    .ok_or_else(|| {
                        wasmtime::format_err!("pooled instance produced no reply in time")
                    })?
                    .map_err(|_| wasmtime::format_err!("pooled instance dropped the call"))??;
                write_results(vals, results)?;
                trace!(
                    name = %inv.import_name,
                    fn_name = %inv.export_name,
                    ?results,
                    "invoked ephemeral dynamic export"
                );
                return Ok(());
            }
            // Every warm instance was busy; run it in a store of its own.
            Err(declined) => {
                debug!(
                    name = %inv.import_name,
                    fn_name = %inv.export_name,
                    "warm instances saturated; serving this call from a store of its own"
                );
                reclaimed = declined.instance;
                if let InstanceJob::Linked(job) = declined.job {
                    declined_params = Some(job.call.params);
                }
            }
        }
    }

    let ComponentInstance {
        mut store,
        instance,
    } = match reclaimed {
        Some(built) => built,
        None => {
            let mut store = new_ephemeral_store(ephemeral_call)
                .await
                .map_err(|e| wasmtime::format_err!("new ephemeral store creation failed: {e:#}"))?;
            let instance = ephemeral_call
                .pre
                .instantiate_async(&mut store)
                .await
                .map_err(|e| {
                    crate::engine::pool_usage::explain_instantiate_failure(store.data(), e)
                })?;

            ComponentInstance { store, instance }
        }
    };

    let params_buf = declined_params.unwrap_or_else(|| params.to_vec());
    let mut results_buf = vec![Val::Bool(false); results.len()];
    let call_import_name = inv.import_name.clone();
    let call_export_name = inv.export_name.clone();
    let func_idx = inv.func_idx;

    // Deadline enforced from out here (see `crate::engine::abandon`); the
    // watch guard travels into the task to cover the call for its whole run.
    let call = crate::engine::abandon::DispatchedCall::new(
        "linked (ephemeral store)",
        crate::timeouts::ephemeral_call(),
    );
    let watch_guard = store.data().abandoned.watch(call.flag());

    // The store travels into the task, so a caller cancelled mid-call drops it
    // with the task rather than leaving it running.
    let mut task = AbortOnDropHandle::new(tokio::task::spawn(async move {
        let _abandoned = watch_guard;
        store
            .run_concurrent(async move |accessor| {
                let func = accessor.with(|mut access| -> wasmtime::Result<_> {
                    instance.get_func(&mut access, func_idx).with_context(|| {
                        format!(
                            "function not found for linked import {call_import_name}.{call_export_name}"
                        )
                    })
                })?;
                let executed = accessor.with(|mut access| Arc::clone(&access.get().executed));
                // Started once the export resolves, as on the pooled path: a
                // component that declared no pool is the default, and its calls
                // belong in the same histogram.
                let _sample =
                    crate::engine::instance_driver::InvocationSample::start(&executed, attributes);
                let call_timeout = crate::timeouts::ephemeral_call();
                timeout(
                    call_timeout,
                    func.call_concurrent(accessor, &params_buf, &mut results_buf),
                )
                .await
                .map_err(|e| {
                    wasmtime::format_err!("function call timed out after {call_timeout:?}: {e}")
                })??;
                Ok::<Vec<Val>, wasmtime::Error>(results_buf)
            })
            .await
            .inspect_err(|e| crate::engine::trap_remediation::note_guest_fault(store.data(), e))
            // Keep only `I32Exit` typed so `contain_cli_run_exit` can answer
            // `wasi:cli/run` with the status; flatten every other store fault
            // so a callee's typed trap is not misattributed to the caller.
            .map_err(|e| {
                match e
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<wasmtime_wasi::I32Exit>())
                {
                    Some(exit) => wasmtime_wasi::I32Exit(exit.0).into(),
                    None => wasmtime::format_err!("{e:#}"),
                }
            })
            .and_then(|inner| inner)
    }));
    let vals = call
        .await_reply(&mut task)
        .await
        .ok_or_else(|| wasmtime::format_err!("ephemeral linked call produced no result in time"))?
        .map_err(|e| wasmtime::format_err!("ephemeral linked call task failed: {e}"))??;
    write_results(vals, results)?;

    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        ?results,
        "invoked ephemeral dynamic export"
    );

    Ok(())
}

/// A call into an export of the workload's long-lived service, captured when
/// the import was wired.
///
/// The service is never instantiated a second time — it *is* the workload's
/// running instance — so this carries no `InstancePre` and no store recipe, only
/// the ingress the call is delivered over and the types it must be moved across
/// the boundary with. Everything crosses as [`Relocated`], plain values
/// included: a handle-free value relocates as itself, and using one path for
/// both keeps `stream<T>`/`future<T>` working without a second implementation.
#[cfg(feature = "host-component-plugins")]
#[derive(Clone)]
pub(crate) struct ServiceExportCall {
    /// The ingress the running service serves dispatched calls on.
    pub(super) components: Weak<ComponentMap>,
    pub(crate) calls: Arc<crate::engine::dispatch::ServiceCalls>,
    pub(crate) param_tys: Arc<[Type]>,
    pub(crate) result_tys: Arc<[Type]>,
    /// Whether this signature can carry a handle at all. Classified once, here,
    /// because relocation answers it per *value*: `extract` walks a value tree
    /// looking for one before falling back to a clone, and for a signature that
    /// cannot hold one — a batch of records, say — that walk is the whole cost.
    pub(crate) plain: bool,
    /// What calls on this export are measured under, built where the route was
    /// wired: neither the identity nor the operation can change under a
    /// resolved workload, and rebuilding the set per call would allocate a
    /// vector and five strings to arrive at the same answer every time.
    pub(crate) attributes: Arc<[opentelemetry::KeyValue]>,
}

/// Run a call on the workload's service, on the instance already running it.
///
/// Arguments are extracted in the caller's store — so any source-stream pump
/// runs under the caller's own (long-lived) runtime — delivered to the service,
/// and its results injected back here. Neither store is torn down by this call,
/// which is what makes it simpler than the ephemeral path beside it: there is no
/// store lifetime to keep alive while result streams drain.
#[cfg(feature = "host-component-plugins")]
async fn invoke_service_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    service_call: &Arc<ServiceExportCall>,
    captured: &mut super::companion::CapturedResources,
) -> wasmtime::Result<()> {
    if service_call
        .param_tys
        .iter()
        .chain(service_call.result_tys.iter())
        .any(super::value::carries_resource)
    {
        return super::companion::service::invoke(
            accessor,
            params,
            results,
            inv,
            service_call,
            captured,
        )
        .await;
    }
    let args = if service_call.plain {
        // Nothing in this signature can carry a handle, so relocation would
        // walk every value only to clone it. Skip to the clone.
        params.iter().cloned().map(Relocated::Val).collect()
    } else {
        accessor.with(|mut access| {
            // The drain signals belong to pumps running under the caller's
            // store, which outlives this call, so they are dropped rather than
            // awaited.
            extract_arguments(
                access.as_context_mut(),
                params,
                &service_call.param_tys,
                &mut Vec::new(),
                &mut captured.extracted_handles,
            )
        })?
    };

    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        "invoking service export"
    );

    let (reply, reply_rx) = tokio::sync::oneshot::channel();
    let call = ServiceExportTask {
        func_idx: inv.func_idx,
        import_name: inv.import_name.clone(),
        export_name: inv.export_name.clone(),
        operation: Arc::from(format!("{}#{}", inv.import_name, inv.export_name)),
        args,
        result_tys: Arc::clone(&service_call.result_tys),
        plain: service_call.plain,
        reply,
    };
    crate::engine::dispatch::dispatch_to_service(
        &service_call.calls,
        Box::new(call),
        Arc::clone(&service_call.attributes),
    )
    .await
    .map_err(|e| {
        wasmtime::format_err!(
            "{}.{} could not be delivered to the workload's service: {e:#}",
            inv.import_name,
            inv.export_name
        )
    })?;
    // The dispatch above returns once the call has run, and reports a call that
    // did not — so anything waiting here is a success.
    let relocated = reply_rx
        .await
        .map_err(|_| wasmtime::format_err!("the service dropped the call before replying"))?;

    accessor.with(|mut access| inject_results(access.as_context_mut(), relocated, results))?;

    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        "invoked service export"
    );

    Ok(())
}

/// The service side of [`invoke_service_export`]: injects the arguments into the
/// service store, calls the export on the running instance, and relocates the
/// results back out.
///
/// A trap here is reported to the caller as the host's own `Err` — the call did
/// not complete — *and* faults the service store, which the service supervisor
/// restarts. The same outcome an inbound HTTP request that trapped has.
#[cfg(feature = "host-component-plugins")]
struct ServiceExportTask {
    func_idx: ComponentExportIndex,
    import_name: Arc<str>,
    export_name: Arc<str>,
    /// `interface#func`, what this call is named in the host's logs and metrics.
    operation: Arc<str>,
    args: Vec<Relocated>,
    result_tys: Arc<[Type]>,
    /// See [`ServiceExportCall::plain`].
    plain: bool,
    /// The results, when the call completed. A call that did not says so by
    /// returning `Err`, which is what the caller reads instead — so nothing but
    /// a success ever travels here.
    reply: tokio::sync::oneshot::Sender<Vec<Relocated>>,
}

#[cfg(feature = "host-component-plugins")]
impl crate::engine::dispatch::GuestCall for ServiceExportTask {
    fn describe(&self) -> &str {
        &self.operation
    }

    fn call<'a>(
        self: Box<Self>,
        accessor: &'a Accessor<SharedCtx>,
        instance: wasmtime::component::Instance,
    ) -> crate::engine::dispatch::GuestCallFuture<'a> {
        Box::pin(async move {
            let ServiceExportTask {
                func_idx,
                import_name,
                export_name,
                args,
                result_tys,
                plain,
                reply,
                ..
            } = *self;

            let prepared = accessor.with(|mut access| -> wasmtime::Result<_> {
                let func = instance.get_func(&mut access, func_idx).with_context(|| {
                    format!("function not found for service export {import_name}.{export_name}")
                })?;
                let mut arg_vals = Vec::with_capacity(args.len());
                for arg in args {
                    arg_vals.push(relocate::inject(access.as_context_mut(), arg)?);
                }
                Ok((func, arg_vals))
            });
            let (func, arg_vals) = match prepared {
                Ok(prepared) => prepared,
                // Reported by returning rather than on `reply`: a call that did
                // not complete is the host's `Err`, and the caller reads that
                // instead of the results channel.
                Err(e) => return Err(anyhow::anyhow!("{e:#}")),
            };

            let mut results = vec![Val::Bool(false); result_tys.len()];
            // Unbounded here: the deadline is the host's, enforced around this
            // call and from the dispatcher's own task, which a non-yielding
            // guest cannot block. A trap is reported to the caller *and* faults
            // the service store, which the supervisor restarts.
            if let Err(e) = func
                .call_concurrent(accessor, &arg_vals, &mut results)
                .await
            {
                return Err(anyhow::anyhow!(
                    "{import_name}.{export_name} trapped: {e:#}"
                ));
            }

            // Extracted in the service store, whose own `run_concurrent` keeps
            // any result-stream pumps running — so the drain signals are dropped
            // here rather than awaited.
            let extracted = if plain {
                Ok(results.into_iter().map(Relocated::Val).collect())
            } else {
                accessor.with(|mut access| {
                    extract_all(
                        access.as_context_mut(),
                        &results,
                        &result_tys,
                        &mut Vec::new(),
                    )
                })
            };
            let _ = reply.send(extracted.map_err(|e| anyhow::anyhow!("{e:#}"))?);
            Ok(None)
        })
    }
}

/// Prepare `vals` to cross a store boundary, appending the drain signal of any
/// stream/future pump it sets up to `dones`.
///
/// Whether those signals are awaited or dropped is the caller's to decide, and
/// it differs by path: a store about to be torn down has to wait for its result
/// streams to drain, while one that goes on running does not.
fn extract_all(
    access: StoreContextMut<'_, SharedCtx>,
    vals: &[Val],
    tys: &[Type],
    dones: &mut Vec<Done>,
) -> wasmtime::Result<Vec<Relocated>> {
    extract_arguments(access, vals, tys, dones, &mut 0)
}

fn extract_arguments(
    mut access: StoreContextMut<'_, SharedCtx>,
    vals: &[Val],
    tys: &[Type],
    dones: &mut Vec<Done>,
    extracted: &mut usize,
) -> wasmtime::Result<Vec<Relocated>> {
    let mut out = Vec::with_capacity(vals.len());
    for (val, ty) in vals.iter().zip(tys.iter()) {
        out.push(relocate::extract_counted(
            access.as_context_mut(),
            val,
            ty,
            dones,
            extracted,
        )?);
    }
    Ok(out)
}

/// Rebuild relocated values in this store and write them into the caller's
/// result slots.
fn inject_results(
    mut access: StoreContextMut<'_, SharedCtx>,
    relocated: Vec<Relocated>,
    results: &mut [Val],
) -> wasmtime::Result<()> {
    for (i, r) in relocated.into_iter().enumerate() {
        let v = relocate::inject(access.as_context_mut(), r)?;
        *results.get_mut(i).context("result index out of bounds")? = v;
    }
    Ok(())
}

/// Copy a call's returned values into the caller's result slots.
fn write_results(vals: Vec<Val>, results: &mut [Val]) -> wasmtime::Result<()> {
    for (i, v) in vals.into_iter().enumerate() {
        *results.get_mut(i).context("result index out of bounds")? = v;
    }
    Ok(())
}

async fn invoke_shared_store_linked_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
) -> wasmtime::Result<()> {
    let _active_ctx = AccessorActiveCtxGuard::new(accessor, &inv.plugin_component_id)?;

    let call: wasmtime::Result<()> = async {
        let (func, lowered) = accessor.with(|mut access| -> wasmtime::Result<_> {
            let instance = access
                .data_mut()
                .exporter_instances
                .get(&inv.plugin_component_id)
                .copied()
                .with_context(|| {
                    format!(
                        "linked component '{}' was not pre-instantiated in this store",
                        inv.plugin_component_id
                    )
                })?;
            let func = instance
                .get_func(&mut access, inv.func_idx)
                .context("function not found")?;
            let tys = inv.param_tys.get_or_init(|| {
                func.ty(access.as_context())
                    .params()
                    .map(|(_, ty)| ty)
                    .collect::<Vec<_>>()
                    .into()
            });
            let lowered = lower_params(&mut access.as_context_mut(), params, tys)?;
            Ok((func, lowered))
        })?;

        trace!(name = %inv.import_name, fn_name = %inv.export_name, "invoking dynamic export");

        let mut results_buf = vec![Val::Bool(false); results.len()];
        // The same limit as a linked call in any other store. It has to be long:
        // the call can last as long as a stream it carries.
        let call_timeout = crate::timeouts::ephemeral_call();
        timeout(
            call_timeout,
            func.call_concurrent(accessor, &lowered.vals, &mut results_buf),
        )
        .await
        .map_err(|e| {
            wasmtime::format_err!("function call timed out after {call_timeout:?}: {e}")
        })??;

        accessor.with(|mut access| -> wasmtime::Result<_> {
            lift_results(&mut access.as_context_mut(), results_buf, results)?;
            lowered.release_identity_borrows(access.as_context_mut())
        })?;

        Ok(())
    }
    .await;

    call?;

    trace!(name = %inv.import_name, fn_name = %inv.export_name, "invoked dynamic export");

    Ok(())
}

pub(crate) async fn invoke_linked_sync_export(
    store: StoreContextMut<'_, SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
) -> wasmtime::Result<()> {
    match &inv.target {
        LinkedTarget::Ephemeral(ephemeral) => {
            invoke_ephemeral_plain(params, results, inv, ephemeral)
                .await
                .or_else(|e| contain_cli_run_exit(results, inv, e))
                .map_err(confine_callee_exit)
        }
        LinkedTarget::Companion(target) => crate::engine::companion::invoke_companion_sync_export(
            store, params, results, inv, target,
        )
        .await
        .or_else(|e| contain_cli_run_exit(results, inv, e))
        .map_err(confine_callee_exit),
        LinkedTarget::SharedStore => Err(wasmtime::format_err!(
            "sync linked call {}.{} carries store-bound handles and requires a companion store",
            inv.import_name,
            inv.export_name
        )),
        #[cfg(feature = "host-component-plugins")]
        LinkedTarget::Service(_) => Err(wasmtime::format_err!(
            "sync linked call {}.{} cannot target a service directly",
            inv.import_name,
            inv.export_name
        )),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "linked_call_contract_tests.rs"]
mod contract_tests;
