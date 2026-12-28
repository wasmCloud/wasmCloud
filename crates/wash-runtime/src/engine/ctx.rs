//! Component execution context for wasmtime stores.
//!
//! This module provides the [`Ctx`] type which serves as the store context
//! for wasmtime when executing WebAssembly components. It integrates WASI
//! interfaces, HTTP capabilities, and plugin access into a unified context.

use std::{
    any::Any,
    collections::HashMap,
    ops::{Deref, DerefMut},
    sync::Arc,
};

use wasmtime::component::{Accessor, Instance, Linker, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView};
#[cfg(feature = "wasi-tls")]
use wasmtime_wasi_tls::{WasiTlsCtx, WasiTlsCtxBuilder, WasiTlsCtxView, WasiTlsView};

use crate::host::allowed_hosts::AllowedHost;
use crate::plugin::HostPlugin;

/// The plugins a store can reach, keyed by id. They all implement
/// [`HostPlugin`], but are held as `Arc<dyn Any + Send + Sync>` so
/// [`Ctx::get_plugin`] can downcast to the concrete plugin type.
///
/// Shared: a component's map is cast once and every store built for it holds
/// the same one (see [`CtxBuilder::with_store_plugins`]).
pub(crate) type StorePlugins = HashMap<&'static str, Arc<dyn Any + Send + Sync>>;

/// Cast `plugins` into the map a store reaches them through.
pub(crate) fn store_plugins(
    plugins: &HashMap<&'static str, Arc<dyn HostPlugin + Send + Sync>>,
) -> Arc<StorePlugins> {
    Arc::new(
        plugins
            .iter()
            .map(|(id, plugin)| (*id, Arc::clone(plugin) as Arc<dyn Any + Send + Sync>))
            .collect(),
    )
}

/// The map of a store with no plugins, shared so such a store allocates none.
static NO_PLUGINS: std::sync::LazyLock<Arc<StorePlugins>> = std::sync::LazyLock::new(Arc::default);

/// A shareable, cloneable `wasi:tls` provider. Wraps an `Arc<dyn TlsProvider>`
/// so the same provider can back many per-component contexts without
/// re-creating it, and implements `TlsProvider` directly so it can be boxed
/// and passed to `WasiTlsCtxBuilder::provider`.
#[cfg(feature = "wasi-tls")]
#[derive(Clone)]
pub struct SharedTlsProvider(Arc<dyn wasmtime_wasi_tls::TlsProvider>);

#[cfg(feature = "wasi-tls")]
impl SharedTlsProvider {
    pub fn new(provider: impl wasmtime_wasi_tls::TlsProvider + 'static) -> Self {
        Self(Arc::new(provider))
    }
}

/// Concrete return type of [`wasmtime_wasi_tls::TlsProvider::connect`]. The
/// upstream alias (`BoxFutureTlsStream`) is `pub(crate)`, so we re-declare an
/// equivalent here to keep the impl signature readable.
#[cfg(feature = "wasi-tls")]
pub(crate) type TlsConnectFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<Box<dyn wasmtime_wasi_tls::TlsStream>, wasmtime_wasi_tls::Error>,
            > + Send,
    >,
>;

#[cfg(feature = "wasi-tls")]
impl wasmtime_wasi_tls::TlsProvider for SharedTlsProvider {
    fn connect(
        &self,
        server_name: String,
        transport: Box<dyn wasmtime_wasi_tls::TlsTransport>,
    ) -> TlsConnectFuture {
        self.0.connect(server_name, transport)
    }
}

/// Shared context for linked components
pub struct SharedCtx {
    /// Typed adapters used when this store exchanges stream/future payloads.
    pub stream_payloads: Arc<super::stream_payload::StreamPayloads>,
    /// Current active context
    pub active_ctx: Ctx,
    /// The resource table used to manage resources in the Wasmtime store.
    pub table: wasmtime::component::ResourceTable,
    pub(crate) retired_native_borrows: Vec<super::companion::native_stream::BorrowSlot>,
    /// Streams in `table` that an asynchronous linked call has borrowed.
    pub(crate) shared_native_streams: crate::engine::companion::native_stream::SharedStreams,
    /// Streams in `table` that keep a companion store alive.
    pub(crate) leased_streams: crate::engine::companion::stream_lease::LeasedStreams,
    /// Contexts for linked components
    pub contexts: HashMap<Arc<str>, Ctx>,
    /// Store-owned linked-component instances, keyed by component id.
    /// Dropping the store reclaims the instances without external cleanup.
    pub exporter_instances: HashMap<Arc<str>, Instance>,
    /// Owner of guest resources emitted while an async payload is being pumped.
    pub(crate) payload_owner: Option<crate::engine::companion::PayloadOwner>,
    #[cfg(feature = "host-component-plugins")]
    /// Keeps the service resource-drop queue open between callbacks.
    pub(super) service_resource_endpoint: Option<Arc<super::companion::CompanionEndpoint>>,
    /// Dropping the root store tears down every companion in this group.
    pub(crate) companion_group: Option<crate::engine::companion::CompanionGroupHandle>,
    /// Present only on a *host component plugin* store: the registry of real
    /// resources it has handed out across the bridge. Its presence also marks
    /// this store as the plugin (real) side when relocating `resource` handles —
    /// a caller store leaves it `None` and holds opaque proxies instead. See
    /// [`crate::engine::store::resource_bridge`].
    pub resource_registry: Option<crate::engine::store::resource_bridge::ResourceRegistry>,
    /// The in-flight calls on this store whose dispatchers may abandon them;
    /// read by the store's epoch callback. See [`crate::engine::abandon`].
    pub abandoned: Arc<crate::engine::abandon::AbandonedCalls>,
    /// Guest execution on this store, sampled by the same epoch callback and
    /// reported by [`crate::observability::ExecutionTimeMeter`]. Read its docs
    /// before reading the number: it is a floor, not a total.
    pub executed: Arc<crate::engine::abandon::GuestExecution>,
    /// This store's share of the host's guest memory budget, installed on the
    /// store by [`crate::engine::guest_memory::install_memory_limiter`]. Living
    /// here is what makes the release exact: dropping the store drops this and
    /// hands the bytes back.
    pub memory_limiter: crate::engine::guest_memory::StoreMemoryLimiter,
    /// What [`crate::engine::store_settings::configure_store`] set this store
    /// up with, for the remediation hints to name.
    pub(crate) store_settings: crate::engine::store_settings::StoreSettings,
    /// The active fiber limit inherited by companion stores.
    pub(crate) effective_max_fibers: u32,
    /// Notifies waiters after all other store data is dropped.
    ///
    /// Wasmtime disposes guest fibers and host tasks before dropping store data.
    pub dropped: StoreDropped,
    /// The component this store was built for, which [`Self::active_ctx`]
    /// returns to once no cross-component call is in flight.
    root_component_id: Arc<str>,
    /// Cross-component calls in flight (see [`AccessorActiveCtxGuard`]).
    linked_calls_in_flight: usize,
    /// What a component linked through [`link_denied_egress`] reaches, made
    /// on first use.
    #[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
    denied_egress: Option<Box<DeniedEgress>>,
}

/// Lazily creates a token and cancels it when dropped.
#[derive(Default)]
pub struct StoreDropped(std::sync::OnceLock<tokio_util::sync::CancellationToken>);

impl StoreDropped {
    /// Returns a token canceled when this value drops.
    pub fn token(&self) -> tokio_util::sync::CancellationToken {
        self.0
            .get_or_init(tokio_util::sync::CancellationToken::new)
            .clone()
    }
}

impl Drop for StoreDropped {
    fn drop(&mut self) {
        if let Some(token) = self.0.get() {
            token.cancel();
        }
    }
}

/// Whom a call into a host component plugin is on behalf of, used to
/// partition state per caller.
#[derive(Clone, Debug)]
pub enum CallerIdentity {
    /// The host itself, on no workload's behalf: a
    /// `wasmcloud:host/secret-source` resolve.
    Host,
    /// A workload: one of its capability calls, or a lifecycle hook about it.
    Workload(WorkloadCaller),
}

impl CallerIdentity {
    /// The workload behind the call, or `None` for the host.
    pub fn workload(&self) -> Option<&WorkloadCaller> {
        match self {
            Self::Host => None,
            Self::Workload(caller) => Some(caller),
        }
    }

    /// Whether `self` and `other` act for the same workload. Never for the
    /// host: each host call resolves for a different consumer's bind, so one
    /// must not cancel another.
    pub fn same_principal(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Workload(a), Self::Workload(b)) => a.workload_id == b.workload_id,
            _ => false,
        }
    }
}

/// Revocable authority for one workload bind, shared with its replays.
#[derive(Clone, Debug)]
pub struct BindGeneration {
    id: ulid::Ulid,
    revoked: tokio_util::sync::CancellationToken,
    deadline: Option<tokio::time::Instant>,
}

impl Default for BindGeneration {
    fn default() -> Self {
        Self {
            id: ulid::Ulid::new(),
            revoked: tokio_util::sync::CancellationToken::new(),
            deadline: None,
        }
    }
}

impl BindGeneration {
    pub fn revoke(&self) {
        self.revoked.cancel();
    }

    pub fn is_active(&self) -> bool {
        !self.revoked.is_cancelled()
            && self
                .deadline
                .is_none_or(|deadline| tokio::time::Instant::now() < deadline)
    }

    pub fn for_call(&self, timeout: std::time::Duration) -> Self {
        Self {
            deadline: Some(tokio::time::Instant::now() + timeout),
            ..self.clone()
        }
    }

    pub fn authorizes(&self, current: &Self) -> bool {
        self.is_active() && current.is_active() && self.id == current.id
    }
}

/// The workload a call into a host component plugin is on behalf of.
///
/// `component_id` is `None` when there is no component behind the call: a
/// `wasmcloud:host/workload-lifecycle` hook is delivered by the host about a
/// whole workload, not on behalf of any one of its items. Encoding that as a
/// real id — an empty string, say — would make the host invent a component that
/// does not exist, and would collide with a genuinely unresolvable caller.
#[derive(Clone, Debug)]
pub struct WorkloadCaller {
    /// Host-captured network authority of the calling component, absent for lifecycle or unattested calls.
    #[cfg_attr(not(feature = "host-component-plugins"), allow(dead_code))]
    pub(crate) network: Option<Arc<crate::host::CallerNetwork>>,
    /// Present only for an on-workload-bind call or its replay.
    pub bind_generation: Option<BindGeneration>,
    pub workload_id: Arc<str>,
    pub component_id: Option<Arc<str>>,
    /// The binding the call arrived on: the `(implements ..)` label the caller
    /// imported the plugin's interface under, which is also the name the
    /// operator declared it by. `None` for a plain import, and for a lifecycle
    /// hook, which is about a whole workload rather than one binding.
    ///
    /// Read by `wasmcloud:host/identity#get-binding-name`, so a plugin serving
    /// two bindings of one workload can pair a call with the configuration that
    /// binding was resolved with.
    pub binding: Option<Arc<str>>,
}

impl SharedCtx {
    pub fn new(context: Ctx) -> Self {
        Self {
            root_component_id: context.component_id.clone(),
            linked_calls_in_flight: 0,
            denied_egress: None,
            active_ctx: context,
            stream_payloads: Arc::default(),
            table: ResourceTable::new(),
            contexts: Default::default(),
            exporter_instances: Default::default(),
            payload_owner: None,
            #[cfg(feature = "host-component-plugins")]
            service_resource_endpoint: None,
            companion_group: None,
            retired_native_borrows: Vec::new(),
            shared_native_streams: Default::default(),
            leased_streams: Default::default(),
            resource_registry: None,
            abandoned: Arc::default(),
            executed: Arc::default(),
            memory_limiter: Default::default(),
            store_settings: Default::default(),
            effective_max_fibers: super::store_settings::DEFAULT_MAX_FIBERS,
            dropped: StoreDropped::default(),
        }
    }

    /// Marks this store as a host-component-plugin store, enabling it to keep
    /// real resources alive as it hands proxies across the bridge.
    pub fn with_resource_registry(mut self) -> Self {
        self.resource_registry = Some(Default::default());
        self
    }

    /// Returns the [`CompanionGroup`](crate::engine::companion::CompanionGroup)
    /// for this store, lazily creating an owned group on the root store.
    pub(crate) fn companion_group(
        &mut self,
    ) -> anyhow::Result<Arc<crate::engine::companion::CompanionGroup>> {
        use crate::engine::companion::{CompanionGroup, CompanionGroupHandle, CompanionGroupOwner};
        match self.companion_group.as_ref() {
            Some(CompanionGroupHandle::Owner(owner)) => Ok(Arc::clone(owner.group())),
            Some(CompanionGroupHandle::Weak(group)) => group
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("companion group has already shut down")),
            None => {
                let group = Arc::new(CompanionGroup::with_max_fibers(self.effective_max_fibers));
                self.companion_group = Some(CompanionGroupHandle::Owner(CompanionGroupOwner::new(
                    Arc::clone(&group),
                )));
                Ok(group)
            }
        }
    }

    /// Draws this store's linear memory from `budget`. Without this the store
    /// is neither charged nor limited.
    pub fn with_guest_memory(
        mut self,
        budget: &Arc<crate::engine::guest_memory::GuestMemoryBudget>,
    ) -> Self {
        self.memory_limiter = budget.limiter();
        self
    }

    pub fn set_active_ctx(&mut self, id: &Arc<str>) -> wasmtime::Result<()> {
        if id == &self.active_ctx.component_id {
            return Ok(());
        }

        if let Some(ctx) = self.contexts.remove(id) {
            let old_ctx = std::mem::replace(&mut self.active_ctx, ctx);
            self.contexts.insert(old_ctx.component_id.clone(), old_ctx);
            Ok(())
        } else {
            Err(wasmtime::format_err!(
                "Context for component {id} not found"
            ))
        }
    }
}

impl SharedCtx {
    /// Point the active context at `id` for a cross-component call, returning
    /// the component to restore when it ends.
    fn enter_linked_call(&mut self, id: &Arc<str>) -> wasmtime::Result<Arc<str>> {
        let previous = self.active_ctx.component_id.clone();
        self.set_active_ctx(id)?;
        self.linked_calls_in_flight += 1;
        Ok(previous)
    }

    /// End a call begun by [`Self::enter_linked_call`]. The last one to end
    /// returns the store to its own component, since interleaved restores can
    /// otherwise leave it on whichever component was saved last.
    fn leave_linked_call(&mut self, previous: &Arc<str>) -> wasmtime::Result<()> {
        self.linked_calls_in_flight = self.linked_calls_in_flight.saturating_sub(1);
        if self.linked_calls_in_flight == 0 {
            let root = self.root_component_id.clone();
            self.set_active_ctx(&root)
        } else {
            self.set_active_ctx(previous)
        }
    }

    /// Whether the active component is certainly the one making a host call.
    ///
    /// Only in a store that holds one component. Once a store links others,
    /// any of their tasks may run while the slot names another: a callee's
    /// task (a stream producer, say) outlives the call that started it, and
    /// with concurrency support even a synchronous linked call lets other
    /// tasks run. So attestation never resumes for such a store.
    pub(crate) fn caller_is_attested(&self) -> bool {
        self.contexts.is_empty()
    }
}

/// RAII guard that points [`SharedCtx::active_ctx`] at a linked component for
/// the duration of a cross-component call, restoring the previous component on
/// drop.
///
/// `func_new_concurrent` allows several of these in flight on one store, and
/// tasks of other components may run while one is, so the single slot need
/// not name the component making a given host call. Callers that key
/// authority on the component read [`SharedCtx::caller_is_attested`] first.
/// The slot also selects the WASI context and `allowed_hosts`, which are
/// therefore per component only while linked calls are sequential.
pub(crate) struct AccessorActiveCtxGuard<'a> {
    accessor: &'a Accessor<SharedCtx>,
    previous_component_id: Arc<str>,
}

impl<'a> AccessorActiveCtxGuard<'a> {
    pub(crate) fn new(accessor: &'a Accessor<SharedCtx>, id: &Arc<str>) -> wasmtime::Result<Self> {
        let previous_component_id =
            accessor.with(|mut access| access.data_mut().enter_linked_call(id))?;

        Ok(Self {
            accessor,
            previous_component_id,
        })
    }
}

impl Drop for AccessorActiveCtxGuard<'_> {
    fn drop(&mut self) {
        let _ = self.accessor.with(|mut access| {
            access
                .data_mut()
                .leave_linked_call(&self.previous_component_id)
        });
    }
}

impl wasmtime::component::HasData for SharedCtx {
    type Data<'a> = ActiveCtx<'a>;
}

pub fn extract_active_ctx(ctx: &mut SharedCtx) -> ActiveCtx<'_> {
    ActiveCtx {
        table: &mut ctx.table,
        ctx: &mut ctx.active_ctx,
    }
}

pub fn extract_sockets(ctx: &mut SharedCtx) -> crate::sockets::WasiSocketsCtxView<'_> {
    crate::sockets::WasiSocketsCtxView {
        ctx: &mut ctx.active_ctx.sockets,
        table: &mut ctx.table,
    }
}

/// A network that reaches nothing: every `wasi:http` request is refused, and
/// sockets have a policy of their own that allows nothing, not even the
/// workload's virtual network, on a private one.
#[derive(Default)]
#[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
struct DeniedEgress {
    http: WasiHttpCtx,
    hooks: DenyAllHttp,
    // The default address check refuses socket creation before allocating an FD.
    sockets: crate::sockets::WasiSocketsCtx,
}

#[derive(Default)]
struct DenyAllHttp;

impl WasiHttpHooks for DenyAllHttp {
    fn send_request(
        &mut self,
        request: hyper::Request<wasmtime_wasi_http::WasiBody>,
        _options: Option<wasmtime_wasi_http::RequestOptions>,
        _fut: crate::host::http::RequestIoFuture,
    ) -> crate::host::http::SendFuture {
        crate::host::http::deny_request(request)
    }
}

#[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
fn denied_http(ctx: &mut SharedCtx) -> WasiHttpCtxView<'_> {
    let denied = ctx.denied_egress.get_or_insert_default();
    WasiHttpCtxView {
        ctx: &mut denied.http,
        table: &mut ctx.table,
        hooks: &mut denied.hooks,
    }
}

#[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
fn denied_sockets(ctx: &mut SharedCtx) -> crate::sockets::WasiSocketsCtxView<'_> {
    crate::sockets::WasiSocketsCtxView {
        ctx: &mut ctx.denied_egress.get_or_insert_default().sockets,
        table: &mut ctx.table,
    }
}

/// Redefine `wasi:http` egress (p2 `outgoing-handler`, p3 `client`) and every
/// `wasi:sockets` interface on `linker` to reach nothing. The view is fixed at
/// link time, so it holds whichever component the store's active context
/// names when the call is made.
#[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
pub(crate) fn link_denied_egress(linker: &mut Linker<SharedCtx>) -> anyhow::Result<()> {
    use wasmtime_wasi_http::{
        WasiHttp, p2::bindings::http::outgoing_handler, p3::bindings::http::client,
    };
    linker.allow_shadowing(true);
    let linked = (|| {
        outgoing_handler::add_to_linker::<_, WasiHttp>(linker, denied_http)?;
        client::add_to_linker::<_, WasiHttp>(linker, denied_http)?;
        crate::sockets::add_to_linker_with(linker, denied_sockets)
    })();
    linker.allow_shadowing(false);
    linked
}

pub struct ActiveCtx<'a> {
    pub table: &'a mut wasmtime::component::ResourceTable,
    pub ctx: &'a mut Ctx,
}

impl<'a> Deref for ActiveCtx<'a> {
    type Target = Ctx;

    fn deref(&self) -> &Self::Target {
        self.ctx
    }
}

impl<'a> DerefMut for ActiveCtx<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.ctx
    }
}

/// The context for a component store and linker, providing access to implementations of:
/// - wasi@0.2 interfaces
/// - wasi:http@0.2 interfaces
pub struct Ctx {
    /// Unique UUIDv7 string for this component context.
    pub id: Arc<str>,
    /// Unique identifier shared by all component contexts in the same store.
    pub store_id: Arc<str>,
    /// The unique identifier for the workload component this instance belongs to
    pub component_id: Arc<str>,
    /// The unique identifier for the workload this component belongs to
    pub workload_id: Arc<str>,
    /// The WASI context used to provide WASI functionality to the components using this context.
    pub ctx: WasiCtx,
    /// Directory handles retained from workload validation.
    pub(crate) volume_mounts: Vec<super::volumes::ResolvedVolumeMount>,
    /// The HTTP context used to provide HTTP functionality to the component.
    pub http: WasiHttpCtx,
    /// The sockets context used to provide socket functionality (with loopback support).
    pub sockets: crate::sockets::WasiSocketsCtx,
    /// The TLS Context used to provide TLS over the HTTP functionality to the component.
    #[cfg(feature = "wasi-tls")]
    pub tls: WasiTlsCtx,
    /// Plugin instances stored by string ID for access during component execution.
    /// These all implement the [`HostPlugin`] trait, but they are cast as `Arc<dyn Any + Send + Sync>`
    /// to support downcasting to the specific plugin type in [`Ctx::get_plugin`]
    plugins: Arc<StorePlugins>,
    /// The HTTP hooks for outgoing HTTP requests.
    http_hooks: CtxHttpHooks,
    /// The remediation hints this workload deploy has already logged. Shared
    /// by every component of one deploy (see [`crate::engine::trap_remediation`]).
    pub(crate) trap_hints: Arc<crate::engine::trap_remediation::TrapHints>,
    /// The cumulative metric totals this guest instance has reported.
    #[cfg(feature = "wasi-otel")]
    pub(crate) cumulative_totals: crate::plugin::wasi_otel::CumulativeTotals,
    /// Invocation registry of this component plugin, absent in workload stores.
    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    pub(crate) plugin_callers: Option<Arc<crate::plugin::component_host::ComponentHostPluginState>>,
    /// The TLS trust declared by this plugin's allowedHosts.
    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) plugin_tls: Option<Arc<crate::plugin::PluginTlsPolicy>>,
    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) plugin_network: Option<Arc<crate::plugin::tls::PluginNetwork>>,
}

impl Ctx {
    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    pub(crate) fn delegated_network(&self) -> Option<Arc<crate::host::CallerNetwork>> {
        Some(Arc::new(crate::host::CallerNetwork::new(
            Arc::clone(&self.http_hooks.allowed_hosts),
            self.sockets.socket_addr_check.clone(),
            self.sockets.http_egress_gate.clone()?,
            Arc::clone(self.http_hooks.run_released.as_ref()?),
            crate::host::egress_credential::EgressCaller::new(
                &self.workload_id,
                &self.http_hooks.workload_namespace,
                self.http_hooks.workload_owner.as_ref(),
                Some(&self.component_id),
            ),
            self.http_hooks.http_quota.clone().unwrap_or_else(|| {
                crate::host::quota::default_registry().for_guest(&self.workload_id)
            }),
        )))
    }

    /// Get a plugin by its string ID and downcast to the expected type
    ///
    /// **Panics** if the plugin is not found or does not match the expected type.
    #[allow(clippy::expect_used)] // Infallible accessor by contract; callers needing fallibility use `try_get_plugin`
    pub fn get_plugin<T: HostPlugin + 'static>(&self, plugin_id: &str) -> Arc<T> {
        self.try_get_plugin::<T>(plugin_id)
            .expect("plugin not found")
    }

    /// Get a reference to a plugin by its string ID and downcast to the expected type
    ///
    /// Unlike [`Ctx::get_plugin`], this borrows the plugin from `self` instead of
    /// cloning the `Arc`, allowing callers to return references tied to `&self`.
    ///
    /// **Panics** if the plugin is not found or does not match the expected type.
    #[allow(clippy::expect_used)] // Infallible accessor by contract, mirrors `get_plugin`
    pub fn get_plugin_ref<T: HostPlugin + 'static>(&self, plugin_id: &str) -> &T {
        self.plugins
            .get(plugin_id)
            .expect("plugin not found")
            .downcast_ref::<T>()
            .expect("failed to downcast plugin to expected type")
    }

    /// Get a plugin by its string ID and downcast to the expected type, if it exists
    pub fn try_get_plugin<T: HostPlugin + 'static>(
        &self,
        plugin_id: &str,
    ) -> wasmtime::Result<Arc<T>> {
        self.plugins
            .get(plugin_id)
            .ok_or_else(|| wasmtime::format_err!("plugin {plugin_id} not found"))?
            .clone()
            .downcast::<T>()
            .map_err(|_| {
                wasmtime::format_err!(
                    "failed to downcast plugin to type {}",
                    std::any::type_name::<T>()
                )
            })
    }

    /// Create a new [`CtxBuilder`] to construct a [`Ctx`]
    pub fn builder(
        workload_id: impl Into<Arc<str>>,
        component_id: impl Into<Arc<str>>,
    ) -> CtxBuilder {
        CtxBuilder::new(workload_id, component_id)
    }

    /// This store's link back to the host that built it, for readers that need
    /// to know whether that host is still there; see [`HostLink`].
    pub(crate) fn host_link(&self) -> HostLink {
        self.http_hooks.host.clone()
    }

    /// The handler this store's egress goes through, or why there is none.
    #[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
    pub(crate) fn egress_handler(&self) -> Result<Arc<dyn crate::host::http::HostHandler>, String> {
        self.http_hooks.host.handler()
    }

    /// The namespace this store's egress is attributed to.
    #[cfg_attr(not(feature = "wasm_component_model_implements"), allow(dead_code))]
    pub(crate) fn egress_namespace(&self) -> Arc<str> {
        Arc::clone(&self.http_hooks.workload_namespace)
    }
}

impl std::fmt::Debug for Ctx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx")
            .field("id", &self.id)
            .field("workload_id", &self.workload_id.as_ref())
            .finish()
    }
}

// TODO(#103): Do some cleverness to pull up the WasiCtx based on what component is actively executing
impl WasiView for SharedCtx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.active_ctx.ctx,
            table: &mut self.table,
        }
    }
}

impl wasmtime_wasi_io::IoView for SharedCtx {
    fn table(&mut self) -> &mut wasmtime_wasi::ResourceTable {
        &mut self.table
    }
}

impl WasiHttpView for SharedCtx {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        self.active_ctx.http_hooks.caller_attested = self.caller_is_attested();
        WasiHttpCtxView {
            ctx: &mut self.active_ctx.http,
            table: &mut self.table,
            hooks: &mut self.active_ctx.http_hooks,
        }
    }
}

#[cfg(feature = "wasi-tls")]
impl WasiTlsView for SharedCtx {
    fn tls(&mut self) -> WasiTlsCtxView<'_> {
        WasiTlsCtxView {
            ctx: &mut self.active_ctx.tls,
            table: &mut self.table,
        }
    }
}

/// A store's link back to the host that built it, held weak; see
/// [`CtxBuilder::with_host`].
#[derive(Clone, Default)]
pub(crate) struct HostLink(Option<crate::host::HostRef>);

impl HostLink {
    /// The handler to serve this store's egress with, or why there is none. A
    /// store with no host at all and a store whose host has gone away under it
    /// are different failures, and the guest is told which.
    fn handler(&self) -> Result<Arc<dyn crate::host::http::HostHandler>, String> {
        match &self.0 {
            None => Err("http client not available".to_string()),
            Some(host) if !host.has_handler() => Err("http client not available".to_string()),
            Some(host) => crate::host::http::live_handler(host).map_err(|e| format!("{e:#}")),
        }
    }

    /// Whether the host that built this store is gone, asked of the host's own
    /// lifetime rather than of its handler: an embedder may hold a clone of the
    /// handler long after the host is dropped, and a store that outlived its
    /// host has to be ended either way. A store built without a host answers
    /// `false` — never pointed at one, it can say nothing about one.
    pub(crate) fn host_is_gone(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(crate::host::HostRef::host_is_gone)
    }
}

/// HTTP hooks that delegate outgoing requests to the configured
/// [`HostHandler`](crate::host::http::HostHandler), so custom egress
/// (allowed-hosts policy, alternate transports, etc.) applies to `wasi:http`
/// 0.2 and 0.3 components alike.
struct CtxHttpHooks {
    host: HostLink,
    workload_id: Arc<str>,
    component_id: Arc<str>,
    workload_namespace: Arc<str>,
    workload_owner: Option<crate::types::WorkloadOwner>,
    /// Refreshed each time the store hands out its HTTP view: whether
    /// `component_id` is certainly the caller (see
    /// [`SharedCtx::caller_is_attested`]).
    caller_attested: bool,
    allowed_hosts: Arc<[AllowedHost]>,
    /// Set once this store's run has begun teardown. From then on a later run
    /// may hold the workload id, and with it the id's SVIDs and secrets.
    run_released: Option<Arc<std::sync::atomic::AtomicBool>>,
    socket_addr_check: crate::sockets::SocketAddrCheck,
    http_egress_gate: Option<crate::host::egress_policy::EgressAddressGate>,
    http_quota: Option<crate::host::quota::GuestConnectionQuota>,
    /// Set once this store has reported that its egress cannot be served, so a
    /// guest that keeps calling out does not repeat the warning per call.
    warned_unserved: bool,
    /// Set once this store has explained a refused HTTP loopback request, so
    /// a guest retrying it does not repeat the explanation.
    warned_host_loopback: bool,
    /// The workload's virtual network, which `service.wasmcloud.internal`
    /// dials. The outgoing handler is host-scoped and cannot reach it.
    ///
    /// This is how a component in the workload makes a `wasi:http` request to
    /// its own workload's service, which listens only on this network. Nothing
    /// outside the workload reaches the service this way: other workloads have
    /// their own networks, and the host's real interfaces never route here.
    loopback: Arc<std::sync::Mutex<crate::sockets::loopback::Network>>,
}

/// `send`, refused at any poll once `released` is set. A request accepted
/// just before teardown connects later, and by then a new run may hold the
/// workload id and its SVID.
fn until_released(
    send: crate::host::http::SendFuture,
    released: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> crate::host::http::SendFuture {
    let Some(released) = released else {
        return send;
    };
    let mut send = Box::into_pin(send);
    Box::new(std::future::poll_fn(move |cx| {
        if released.load(std::sync::atomic::Ordering::SeqCst) {
            return std::task::Poll::Ready(Err(wasmtime_wasi_http::Error::HttpRequestDenied));
        }
        send.as_mut().poll(cx)
    }))
}

impl WasiHttpHooks for CtxHttpHooks {
    fn send_request(
        &mut self,
        request: hyper::Request<wasmtime_wasi_http::WasiBody>,
        options: Option<wasmtime_wasi_http::RequestOptions>,
        fut: crate::host::http::RequestIoFuture,
    ) -> crate::host::http::SendFuture {
        if self
            .run_released
            .as_ref()
            .is_some_and(|released| released.load(std::sync::atomic::Ordering::SeqCst))
        {
            tracing::debug!(
                workload_id = %self.workload_id,
                "refused an outgoing request from a workload run that has begun teardown"
            );
            return crate::host::http::deny_request(request);
        }
        // The workload's own service is answered here, inside its virtual
        // network, and never reaches the outgoing handler. It needs an
        // `allowedHosts` entry that names it; `*` grants the internet only.
        if let Some(target) = crate::host::loopback_http::service_target(request.uri()) {
            if !self
                .allowed_hosts
                .iter()
                .any(|entry| entry.grants_service(request.uri()))
            {
                tracing::debug!(
                    workload_id = %self.workload_id,
                    "refused an HTTP request to service.wasmcloud.internal: list it in \
                     `allowedHosts`; `*` does not grant the workload's own service"
                );
                return crate::host::http::deny_request(request);
            }
            // A service name must never fall through to DNS, even when the
            // virtual transport cannot speak the requested protocol.
            if request.uri().scheme() != Some(&http::uri::Scheme::HTTP) {
                return crate::host::http::refuse_request(
                    request,
                    wasmtime_wasi_http::Error::HttpProtocolError,
                );
            }
            let allowed = self
                .socket_addr_check
                .check(target, crate::sockets::SocketAddrUse::TcpConnect);
            if !matches!(allowed, Ok(route) if route.plane == crate::sockets::Plane::Virtual && route.addr == target)
            {
                return crate::host::http::deny_request(request);
            }
            let quota = self.http_quota.get_or_insert_with(|| {
                crate::host::quota::default_registry().for_guest(&self.workload_id)
            });
            let Some(slot) = quota.try_acquire_outbound_http() else {
                return crate::host::http::refuse_request(
                    request,
                    wasmtime_wasi_http::Error::ConnectionLimitReached,
                );
            };
            return until_released(
                Box::new(crate::host::loopback_http::send(
                    Arc::clone(&self.loopback),
                    target,
                    request,
                    options,
                    slot,
                )),
                self.run_released.clone(),
            );
        }
        // This grant belongs to wasi:http only. Raw socket loopback stays on
        // the virtual network and the host sentinel still needs its port grant.
        if let Some(host) = request.uri().host()
            && let Some(addrs) = crate::host::http_client::http_loopback_addrs(
                host,
                request.uri().port_u16().unwrap_or_else(|| {
                    crate::host::allowed_hosts::default_port(
                        request.uri().scheme_str().unwrap_or("http"),
                    )
                    .unwrap_or(80)
                }),
            )
            && (!self
                .allowed_hosts
                .iter()
                .any(|entry| entry.grants_http_loopback(request.uri()))
                || self.http_egress_gate.as_ref().is_none_or(|gate| {
                    addrs
                        .iter()
                        .any(|addr| gate.check_host_loopback(*addr).is_err())
                }))
        {
            if !self.warned_host_loopback {
                self.warned_host_loopback = true;
                tracing::warn!(
                    workload_id = %self.workload_id,
                    host,
                    scheme = request.uri().scheme_str().unwrap_or("http"),
                    port = ?request.uri().port_u16(),
                    "refused an HTTP loopback request: explicitly list this HTTP(S) host and port \
                     in `allowedHosts` and enable `wash host --allow-host-loopback`; wildcard \
                     entries do not grant host loopback and host-owned ports are never granted"
                );
            }
            return crate::host::http::deny_request(request);
        }
        // Check the active component on every request, before a pooled socket
        // can be reused by another component in the same workload. The socket
        // policy owns both halves of the grant and the host's reservations.
        //
        // The TCP port grant authorizes host access. HTTP must also satisfy
        // allowedHosts, including any scheme restriction on that endpoint.
        let granted_hosts;
        let mut allowed_hosts: &[AllowedHost] = &self.allowed_hosts;
        if let Some(host) = request.uri().host()
            && let Some(target) = crate::host::http_client::host_loopback_addr(
                host,
                request.uri().port_u16().unwrap_or_else(|| {
                    crate::host::allowed_hosts::default_port(
                        request.uri().scheme_str().unwrap_or("http"),
                    )
                    .unwrap_or(80)
                }),
            )
        {
            let sentinel = std::net::SocketAddr::new(
                crate::sockets::internal_names::HOST_SENTINEL.into(),
                target.port(),
            );
            let allowed = self
                .socket_addr_check
                .check(sentinel, crate::sockets::SocketAddrUse::TcpConnect);
            if !matches!(allowed, Ok(allowed) if allowed.plane == crate::sockets::Plane::Host && allowed.addr == target)
            {
                if !self.warned_host_loopback {
                    self.warned_host_loopback = true;
                    tracing::warn!(
                        workload_id = %self.workload_id,
                        port = target.port(),
                        "refused an HTTP request to host.wasmcloud.internal: the host must allow \
                         host loopback (`wash host --allow-host-loopback`, or \
                         `networking.allowHostLoopback` in the chart) and the component must \
                         list this TCP port in `allowedHostLoopbackPorts`; a port the host \
                         itself listens on is never granted"
                    );
                }
                return crate::host::http::deny_request(request);
            }
            if crate::host::http::check_allowed_hosts(&request, &self.allowed_hosts).is_err() {
                if !self.warned_host_loopback {
                    self.warned_host_loopback = true;
                    tracing::warn!(
                        workload_id = %self.workload_id,
                        host,
                        port = target.port(),
                        "refused an HTTP host-loopback request: allowedHosts must permit its \
                         scheme, host and port in addition to the TCP loopback grant"
                    );
                }
                return crate::host::http::deny_request(request);
            }
            // Custom handlers receive only the URL authorized for this call,
            // with no authority to change its scheme, host, or effective port.
            if let Some(granted) = self
                .allowed_hosts
                .iter()
                .find(|entry| entry.is_scoped_http_grant(request.uri()))
            {
                allowed_hosts = std::slice::from_ref(granted);
            } else {
                let Some(scheme @ ("http" | "https")) = request.uri().scheme_str() else {
                    return crate::host::http::deny_request(request);
                };
                let Ok(granted) =
                    format!("{scheme}://{host}:{}", target.port()).parse::<AllowedHost>()
                else {
                    return crate::host::http::deny_request(request);
                };
                granted_hosts = [granted];
                allowed_hosts = &granted_hosts;
            }
        }
        match self.host.handler() {
            Ok(handler) => until_released(
                handler.egress().outgoing_request_from(
                    crate::host::egress_credential::EgressCaller::new(
                        &self.workload_id,
                        &self.workload_namespace,
                        self.workload_owner.as_ref(),
                        Some(&*self.component_id)
                            .filter(|id| self.caller_attested && !id.is_empty()),
                    ),
                    request,
                    options,
                    fut,
                    allowed_hosts,
                ),
                self.run_released.clone(),
            ),
            Err(message) => {
                // The hook cannot trap, so the guest gets a handleable error
                // and the host gets told once. A guest left calling out to a
                // host that is gone is ended by the store's epoch deadline
                // instead; see [`crate::engine::abandon::arm_epoch_deadline`].
                if !self.warned_unserved {
                    self.warned_unserved = true;
                    tracing::warn!(
                        workload_id = %self.workload_id,
                        %message,
                        "a component called out over HTTP with no handler to serve it"
                    );
                }
                Box::new(
                    async move { Err(wasmtime_wasi_http::Error::InternalError(Some(message))) },
                )
            }
        }
    }
}

/// Helper struct to build a [`Ctx`] with a builder pattern
pub struct CtxBuilder {
    id: Arc<str>,
    /// `None` until set: a fresh id is minted at build only for a store that
    /// was not given one, rather than minted here and thrown away.
    store_id: Option<Arc<str>>,
    workload_id: Arc<str>,
    component_id: Arc<str>,
    workload_namespace: Arc<str>,
    workload_owner: Option<crate::types::WorkloadOwner>,
    ctx: Option<WasiCtx>,
    sockets: Option<crate::sockets::WasiSocketsCtx>,
    plugins: HashMap<&'static str, Arc<dyn HostPlugin + Send + Sync>>,
    /// Plugins cast once and shared with other stores; see
    /// [`Self::with_store_plugins`].
    store_plugins: Option<Arc<StorePlugins>>,
    http_handler: Option<crate::host::HostRef>,
    allowed_hosts: Arc<[AllowedHost]>,
    run_released: Option<Arc<std::sync::atomic::AtomicBool>>,
    plugin_tls: Option<Arc<crate::plugin::PluginTlsPolicy>>,
    plugin_network: Option<Arc<crate::plugin::tls::PluginNetwork>>,
    egress_caller: Option<Arc<str>>,
    /// TLS provider override for `wasi:tls` client connections.
    #[cfg(feature = "wasi-tls")]
    tls_provider: Option<SharedTlsProvider>,
}

impl CtxBuilder {
    pub fn new(workload_id: impl Into<Arc<str>>, component_id: impl Into<Arc<str>>) -> Self {
        Self {
            id: crate::ids::now_v7().to_string().into(),
            store_id: None,
            component_id: component_id.into(),
            workload_id: workload_id.into(),
            workload_namespace: Arc::from(""),
            workload_owner: None,
            ctx: None,
            sockets: None,
            http_handler: None,
            plugins: HashMap::new(),
            store_plugins: None,
            allowed_hosts: Default::default(),
            run_released: None,
            plugin_tls: None,
            plugin_network: None,
            egress_caller: None,
            #[cfg(feature = "wasi-tls")]
            tls_provider: None,
        }
    }

    /// Override the TLS provider used for `wasi:tls` client connections.
    ///
    /// Use this to plug in an alternative TLS backend, install a custom root
    /// certificate store (corporate CAs, certificate pinning), or integrate
    /// with HSM-backed key material.
    #[cfg(feature = "wasi-tls")]
    pub fn with_tls_provider(mut self, provider: SharedTlsProvider) -> Self {
        self.tls_provider = Some(provider);
        self
    }

    /// Share `store_id` with the other component contexts in the same store.
    pub(crate) fn with_store_id(mut self, store_id: Arc<str>) -> Self {
        self.store_id = Some(store_id);
        self
    }

    /// Set a custom [WasiCtx]
    pub fn with_wasi_ctx(mut self, ctx: WasiCtx) -> Self {
        self.ctx = Some(ctx);
        self
    }

    pub fn with_sockets(mut self, sockets: crate::sockets::WasiSocketsCtx) -> Self {
        self.sockets = Some(sockets);
        self
    }

    /// Point this store back at the host that built it: its outgoing HTTP goes
    /// through that host's handler, and it is ended if that host is torn down
    /// while it still runs (see
    /// [`crate::engine::abandon::arm_epoch_deadline`]).
    ///
    /// Weak, and taken weak: building a store must not depend on the host
    /// still being there, because a store is built on paths — a message
    /// delivery, a service restart — that have nothing to do with egress. Only
    /// an actual outbound call needs a live handler, and the hooks report it
    /// per call. See [`crate::host::http::live_handler`].
    pub fn with_host(mut self, host: &crate::host::HostRef) -> Self {
        self.http_handler = Some(host.clone());
        self
    }

    pub fn with_plugins(
        mut self,
        plugins: HashMap<&'static str, Arc<dyn HostPlugin + Send + Sync>>,
    ) -> Self {
        self.plugins.extend(plugins);
        self
    }

    /// Reach the plugins in `plugins`, a map shared with other stores rather
    /// than copied into this one. Plugins added with [`Self::with_plugins`]
    /// as well are layered over it, in a map of this store's own.
    pub(crate) fn with_store_plugins(mut self, plugins: Arc<StorePlugins>) -> Self {
        self.store_plugins = Some(plugins);
        self
    }

    pub fn with_allowed_hosts(mut self, allowed_hosts: Arc<[AllowedHost]>) -> Self {
        self.allowed_hosts = allowed_hosts;
        self
    }

    /// Refuse every outgoing HTTP request once `released` is set: the run
    /// this store belongs to has begun teardown.
    pub(crate) fn with_run_released(
        mut self,
        released: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.run_released = Some(released);
        self
    }

    /// The workload's namespace and owner, which its egress is attributed to
    /// and its grants are matched by.
    pub fn with_workload_owner(
        mut self,
        namespace: Arc<str>,
        owner: Option<crate::types::WorkloadOwner>,
    ) -> Self {
        self.workload_namespace = namespace;
        self.workload_owner = owner;
        self
    }
    /// The TLS trust a host component plugin's grant declared.
    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) fn with_plugin_tls(
        mut self,
        plugin_tls: Option<Arc<crate::plugin::PluginTlsPolicy>>,
    ) -> Self {
        self.plugin_tls = plugin_tls;
        self
    }

    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) fn with_plugin_network(
        mut self,
        network: crate::plugin::tls::PluginNetwork,
    ) -> Self {
        self.plugin_network = Some(Arc::new(network));
        self
    }

    /// The id outgoing HTTP from this context is sent as, when it is not the
    /// workload id — a host component plugin's own caller id.
    #[cfg_attr(
        not(all(feature = "host-component-plugins", feature = "oci")),
        allow(dead_code)
    )]
    pub(crate) fn with_egress_caller(mut self, caller: impl Into<Arc<str>>) -> Self {
        self.egress_caller = Some(caller.into());
        self
    }

    pub fn build(self) -> Ctx {
        let plugins = match (self.store_plugins, self.plugins.is_empty()) {
            (Some(shared), true) => shared,
            (None, true) => Arc::clone(&NO_PLUGINS),
            (shared, false) => {
                let mut plugins = shared.map(|shared| (*shared).clone()).unwrap_or_default();
                plugins.extend(
                    self.plugins
                        .into_iter()
                        .map(|(k, v)| (k, v as Arc<dyn Any + Send + Sync>)),
                );
                Arc::new(plugins)
            }
        };

        let mut sockets = self.sockets.unwrap_or_default();
        let http_hooks = CtxHttpHooks {
            host: HostLink(self.http_handler),
            workload_id: self
                .egress_caller
                .unwrap_or_else(|| self.workload_id.clone()),
            component_id: self.component_id.clone(),
            workload_namespace: self.workload_namespace,
            workload_owner: self.workload_owner,
            caller_attested: true,
            allowed_hosts: self.allowed_hosts,
            run_released: self.run_released,
            socket_addr_check: sockets.socket_addr_check.clone(),
            http_egress_gate: sockets.http_egress_gate.clone(),
            http_quota: sockets.http_quota.take(),
            warned_unserved: false,
            warned_host_loopback: false,
            loopback: Arc::clone(&sockets.loopback),
        };

        Ctx {
            id: self.id,
            store_id: self
                .store_id
                .unwrap_or_else(|| crate::ids::now_v7().to_string().into()),
            ctx: self.ctx.unwrap_or_else(|| {
                WasiCtxBuilder::new()
                    .args(&["main.wasm"])
                    .inherit_stderr()
                    .build()
            }),
            workload_id: self.workload_id,
            component_id: self.component_id,
            volume_mounts: Vec::new(),
            http: WasiHttpCtx::new(),
            sockets,
            #[cfg(feature = "wasi-tls")]
            tls: {
                // Without an embedder-supplied provider, use wash-runtime's
                // own rustls provider rather than wasmtime-wasi-tls' default,
                // which would need its ring-backed `rustls` feature.
                let builder = WasiTlsCtxBuilder::new();
                match self.tls_provider {
                    Some(provider) => builder.provider(Box::new(provider)),
                    None => builder.provider(Box::new(super::tls::DefaultTlsProvider::default())),
                }
                .build()
            },
            plugins,
            http_hooks,
            trap_hints: Arc::default(),
            #[cfg(feature = "wasi-otel")]
            cumulative_totals: Default::default(),
            #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
            plugin_callers: None,
            plugin_tls: self.plugin_tls,
            plugin_network: self.plugin_network,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn service_http_checks_policy_protocol_and_quota() -> anyhow::Result<()> {
        use crate::host::quota::{GuestConnectionQuota, QuotaLimits};
        use crate::sockets::{WasiSocketsCtx, policy::SocketPolicy};
        use wasmtime_wasi_http::Error;

        setup();
        let quota = GuestConnectionQuota::new(
            QuotaLimits {
                outbound_http: 1,
                ..Default::default()
            },
            None,
        );
        let _held = quota.try_acquire_outbound_http().unwrap();
        for (sealed, scheme) in [(true, "http"), (false, "https"), (false, "http")] {
            let policy = Arc::new(SocketPolicy {
                no_virtual_connect: sealed,
                quota: Some(quota.clone()),
                ..Default::default()
            });
            let sockets = WasiSocketsCtx::for_store(policy, Arc::default(), Arc::default());
            let mut ctx = Ctx::builder("workload", "component")
                .with_sockets(sockets)
                .with_allowed_hosts(Arc::from(["api.svc.wasmcloud.internal".parse()?]))
                .build();
            let request = hyper::Request::get(format!("{scheme}://api.svc.wasmcloud.internal/"))
                .body(wasmtime_wasi_http::WasiBody::default())?;
            let result = Box::into_pin(ctx.http_hooks.send_request(
                request,
                None,
                Box::new(async { Ok(()) }),
            ))
            .await;
            assert!(
                matches!(
                    (sealed, scheme, result),
                    (true, _, Err(Error::HttpRequestDenied))
                        | (_, "https", Err(Error::HttpProtocolError))
                        | (false, "http", Err(Error::ConnectionLimitReached))
                ),
                "sealed={sealed}, scheme={scheme}"
            );
        }
        Ok(())
    }

    /// Components in one workload share an HTTP pool, but never port grants.
    /// A permitted request reaches the missing-handler error in this test;
    /// a refused one must stop at the hook before dispatch.
    #[tokio::test]
    async fn http_host_loopback_checks_each_components_socket_grant() -> anyhow::Result<()> {
        use crate::host::allowed_loopback::AllowedLoopbackPort;
        use crate::host::declared_port::Protocol;
        use crate::host::ports::{PortOwner, PortTable};
        use crate::sockets::policy::SocketPolicy;

        setup();
        let table = PortTable::new();
        let _owned = table.reserve(
            Protocol::Tcp,
            "127.0.0.1:8000".parse()?,
            PortOwner::Host("ingress".into()),
        )?;
        for (enabled, ports, uri, permitted) in [
            (
                false,
                vec![AllowedLoopbackPort::tcp(3000)],
                "http://host.wasmcloud.internal:3000/",
                false,
            ),
            (true, vec![], "http://host.wasmcloud.internal:3000/", false),
            (
                true,
                vec![AllowedLoopbackPort::udp(3000)],
                "http://host.wasmcloud.internal:3000/",
                false,
            ),
            (
                true,
                vec![AllowedLoopbackPort::tcp(3001)],
                "http://host.wasmcloud.internal:3000/",
                false,
            ),
            (
                true,
                vec![AllowedLoopbackPort::tcp(3000)],
                "http://host.wasmcloud.internal:3000/",
                true,
            ),
            (
                true,
                vec![AllowedLoopbackPort::tcp(3000)],
                "http://HOST.WASMCLOUD.INTERNAL.:3000/",
                true,
            ),
            (
                true,
                vec![AllowedLoopbackPort::tcp(80)],
                "http://host.wasmcloud.internal/",
                true,
            ),
            (
                true,
                vec![AllowedLoopbackPort::tcp(443)],
                "https://host.wasmcloud.internal/",
                true,
            ),
            (
                true,
                vec![AllowedLoopbackPort::tcp(8000)],
                "http://host.wasmcloud.internal:8000/",
                false,
            ),
        ] {
            let policy = Arc::new(SocketPolicy {
                host_loopback_enabled: enabled,
                host_loopback: ports.into(),
                host_owned_ports: Some(Arc::clone(&table)),
                ..Default::default()
            });
            let sockets =
                crate::sockets::WasiSocketsCtx::for_store(policy, Arc::default(), Arc::default());
            let mut ctx = Ctx::builder("same-workload", "component")
                .with_sockets(sockets)
                .with_allowed_hosts(Arc::from([AllowedHost::Any]))
                .build();
            let request = hyper::Request::builder()
                .uri(uri)
                .body(wasmtime_wasi_http::WasiBody::default())?;
            let result = Box::into_pin(ctx.http_hooks.send_request(
                request,
                None,
                Box::new(async { Ok(()) }),
            ))
            .await;
            if permitted {
                assert!(
                    matches!(result, Err(wasmtime_wasi_http::Error::InternalError(_))),
                    "{uri}: expected dispatch to the missing handler"
                );
            } else {
                assert!(
                    matches!(result, Err(wasmtime_wasi_http::Error::HttpRequestDenied)),
                    "{uri}: expected the port grant to refuse dispatch"
                );
            }
        }
        Ok(())
    }

    /// Guest code still running after its run began teardown cannot egress,
    /// so it cannot act with the credentials of a later run under its id.
    #[tokio::test]
    async fn a_released_run_cannot_egress() -> anyhow::Result<()> {
        setup();
        let recorder = Arc::new(LoopbackGrantRecorder::default());
        let host = crate::host::HostBuilder::new()
            .with_http_handler(Arc::new(LoopbackGrantHost(Arc::clone(&recorder))))
            .build()?;
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut ctx = Ctx::builder("reused-workload", "component")
            .with_allowed_hosts(Arc::from([AllowedHost::Any]))
            .with_run_released(Arc::clone(&released))
            .with_host(&host.host_ref())
            .build();
        let send = |ctx: &mut Ctx| {
            let request = hyper::Request::builder()
                .uri("https://example.com/")
                .body(wasmtime_wasi_http::WasiBody::default())
                .unwrap();
            Box::into_pin(
                ctx.http_hooks
                    .send_request(request, None, Box::new(async { Ok(()) })),
            )
        };

        let result = send(&mut ctx).await;
        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::InternalError(_))
        ));
        assert_eq!(recorder.0.lock().unwrap().len(), 1);

        released.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = send(&mut ctx).await;
        assert!(matches!(
            result,
            Err(wasmtime_wasi_http::Error::HttpRequestDenied)
        ));
        assert_eq!(
            recorder.0.lock().unwrap().len(),
            1,
            "a released run's request must not reach the handler"
        );
        Ok(())
    }

    /// A request accepted before teardown is refused at its next poll after
    /// it, before it can connect with whatever credentials the id holds then.
    #[test]
    fn an_accepted_request_is_refused_once_its_run_is_released() {
        use futures::FutureExt as _;
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut send = Box::into_pin(until_released(
            Box::new(std::future::pending()),
            Some(Arc::clone(&released)),
        ));
        assert!((&mut send).now_or_never().is_none());

        released.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            send.now_or_never(),
            Some(Err(wasmtime_wasi_http::Error::HttpRequestDenied))
        ));
    }

    #[derive(Default)]
    struct LoopbackGrantRecorder(std::sync::Mutex<Vec<Vec<AllowedHost>>>);

    struct LoopbackGrantHost(Arc<LoopbackGrantRecorder>);

    #[async_trait::async_trait]
    impl crate::host::http::HostHandler for LoopbackGrantHost {
        fn egress(&self) -> &dyn crate::host::http::HostEgress {
            self.0.as_ref()
        }

        async fn start(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn port(&self) -> u16 {
            0
        }
        async fn on_workload_resolved(
            &self,
            _: &crate::engine::workload::ResolvedWorkload,
            _: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn on_workload_unbind(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    impl crate::host::http::HostEgress for LoopbackGrantRecorder {
        fn install_egress_gate(&self, _: crate::host::egress_policy::EgressAddressGate) {}

        fn install_workload_credentials(
            &self,
            _: crate::host::workload_identity::WorkloadCredentials,
        ) {
        }

        fn sends_brokered_requests(&self) -> bool {
            false
        }

        fn allow_brokered_request(
            &self,
            caller: crate::host::egress_credential::EgressCaller<'_>,
            call: crate::host::http::BrokeredCall<'_>,
            request: &hyper::Request<wasmtime_wasi_http::WasiBody>,
        ) -> anyhow::Result<()> {
            crate::host::http::HostEgress::allow_brokered_request(
                &crate::host::http::NullServer {},
                caller,
                call,
                request,
            )
        }

        fn outgoing_request_from(
            &self,
            caller: crate::host::egress_credential::EgressCaller<'_>,
            request: hyper::Request<wasmtime_wasi_http::WasiBody>,
            options: Option<wasmtime_wasi_http::RequestOptions>,
            fut: crate::host::http::RequestIoFuture,
            allowed_hosts: &[AllowedHost],
        ) -> crate::host::http::SendFuture {
            crate::host::http::outgoing_request_without_credentials(
                self,
                caller,
                request,
                options,
                fut,
                allowed_hosts,
            )
        }

        fn outgoing_request(
            &self,
            _: &str,
            _: hyper::Request<wasmtime_wasi_http::WasiBody>,
            _: Option<wasmtime_wasi_http::RequestOptions>,
            _: crate::host::http::RequestIoFuture,
            allowed_hosts: &[AllowedHost],
        ) -> crate::host::http::SendFuture {
            self.0.lock().unwrap().push(allowed_hosts.to_vec());
            Box::new(async {
                Err(wasmtime_wasi_http::Error::InternalError(Some(
                    "recorded request".into(),
                )))
            })
        }
    }

    #[tokio::test]
    async fn host_loopback_preserves_http_policy_and_passes_only_an_exact_grant()
    -> anyhow::Result<()> {
        use crate::host::allowed_loopback::AllowedLoopbackPort;
        use crate::sockets::policy::SocketPolicy;

        setup();
        let policy = Arc::new(SocketPolicy {
            host_loopback_enabled: true,
            host_loopback: [80, 443, 3000, 3001]
                .into_iter()
                .map(AllowedLoopbackPort::tcp)
                .collect(),
            ..Default::default()
        });
        let recorder = Arc::new(LoopbackGrantRecorder::default());
        let engine = crate::engine::Engine::builder()
            .with_socket_policy(Arc::clone(&policy))
            .build()?;
        let host = crate::host::HostBuilder::new()
            .with_engine(engine)
            .with_http_handler(Arc::new(LoopbackGrantHost(Arc::clone(&recorder))))
            .build()?;
        for (entry, uri, permitted) in [
            (
                Some("https://host.wasmcloud.internal:3000"),
                "http://host.wasmcloud.internal:3000/",
                false,
            ),
            (
                Some("https://host.wasmcloud.internal:3000"),
                "https://host.wasmcloud.internal:3000/",
                true,
            ),
            (
                Some("http://host.wasmcloud.internal:3000"),
                "https://host.wasmcloud.internal:3000/",
                false,
            ),
            (
                Some("https://host.wasmcloud.internal:3000"),
                "https://host.wasmcloud.internal:3001/",
                false,
            ),
            (
                Some("https://host.wasmcloud.internal"),
                "https://HOST.WASMCLOUD.INTERNAL./",
                true,
            ),
            (
                Some("https://host.wasmcloud.internal"),
                "https://host.wasmcloud.internal:443/",
                true,
            ),
            (
                Some("https://host.wasmcloud.internal"),
                "https://host.wasmcloud.internal:3000/",
                false,
            ),
            (
                Some("host.wasmcloud.internal:80"),
                "http://host.wasmcloud.internal/",
                true,
            ),
            (Some("*"), "http://host.wasmcloud.internal:3000/", true),
            (
                Some("http://user:password@host.wasmcloud.internal:3000"),
                "http://host.wasmcloud.internal:3000/",
                true,
            ),
            (
                Some(
                    "*,http://host.wasmcloud.internal:3001,https://host.wasmcloud.internal:3000,http://host.wasmcloud.internal:3000",
                ),
                "http://host.wasmcloud.internal:3000/",
                true,
            ),
            (None, "http://host.wasmcloud.internal:3000/", false),
        ] {
            let allowed_hosts = entry
                .into_iter()
                .flat_map(|entry| entry.split(','))
                .map(str::parse::<AllowedHost>)
                .collect::<Result<_, _>>()?;
            let sockets = crate::sockets::WasiSocketsCtx::for_store(
                Arc::clone(&policy),
                Arc::default(),
                Arc::default(),
            );
            let mut ctx = Ctx::builder("shared-workload", "component")
                .with_sockets(sockets)
                .with_allowed_hosts(allowed_hosts)
                .with_host(&host.host_ref())
                .build();
            let before = recorder.0.lock().unwrap().len();
            let request = hyper::Request::builder()
                .uri(uri)
                .body(wasmtime_wasi_http::WasiBody::default())?;
            let result = Box::into_pin(ctx.http_hooks.send_request(
                request,
                None,
                Box::new(async { Ok(()) }),
            ))
            .await;
            let records = recorder.0.lock().unwrap();
            if !permitted {
                assert!(
                    matches!(result, Err(wasmtime_wasi_http::Error::HttpRequestDenied)),
                    "{entry:?}: {uri}"
                );
                assert_eq!(
                    records.len(),
                    before,
                    "a denied request must not reach the custom handler"
                );
                continue;
            }
            assert!(
                matches!(result, Err(wasmtime_wasi_http::Error::InternalError(_))),
                "{uri}"
            );
            let grant = records.last().unwrap();
            assert_eq!(grant.len(), 1);
            let AllowedHost::Url(url) = &grant[0] else {
                panic!("the handler must receive an endpoint URL grant");
            };
            assert!(url.username().is_empty());
            assert!(url.password().is_none());
            assert_eq!(url.path(), "/");
            assert!(url.query().is_none());
            assert!(url.fragment().is_none());
            let uri: hyper::Uri = uri.parse()?;
            assert!(
                grant[0].matches(&uri),
                "the scoped grant must match the original request"
            );
            let scheme = uri.scheme_str().unwrap();
            let host = uri.host().unwrap();
            let port = uri
                .port_u16()
                .or_else(|| crate::host::allowed_hosts::default_port(scheme))
                .unwrap();
            for forbidden in [
                format!("{scheme}://example.com:{port}/"),
                format!("{scheme}://{host}:{}/", port + 1),
                format!(
                    "{}://{host}:{port}/",
                    if scheme == "https" { "http" } else { "https" }
                ),
            ] {
                assert!(
                    !grant[0].matches(&forbidden.parse()?),
                    "the custom handler must not be granted {forbidden}"
                );
            }
        }
        Ok(())
    }

    fn setup() {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
    }

    #[tokio::test]
    async fn explicit_http_loopback_grants_do_not_grant_host_sockets() -> anyhow::Result<()> {
        use crate::sockets::{Plane, SocketAddrUse, WasiSocketsCtx, policy::SocketPolicy};

        setup();
        for (enabled, entries) in [
            (true, vec!["http://localhost:3000"]),
            (false, vec!["http://localhost:3000"]),
            (true, vec!["*"]),
            (true, vec![]),
        ] {
            let allowed_hosts: Arc<[AllowedHost]> =
                entries.iter().map(|entry| entry.parse().unwrap()).collect();
            let policy = Arc::new(SocketPolicy {
                host_loopback_enabled: enabled,
                allowed_hosts: Arc::clone(&allowed_hosts),
                ..Default::default()
            });
            let sockets = WasiSocketsCtx::for_store(policy, Arc::default(), Arc::default());
            for addr in ["127.0.0.1:3000", "[::1]:3000", "[::ffff:127.0.0.1]:3000"] {
                assert_eq!(
                    sockets
                        .socket_addr_check
                        .check(addr.parse()?, SocketAddrUse::TcpConnect)?
                        .plane,
                    Plane::Virtual
                );
            }
            assert!(
                sockets
                    .socket_addr_check
                    .check("127.255.255.254:3000".parse()?, SocketAddrUse::TcpConnect)
                    .is_err()
            );

            let mut ctx = Ctx::builder("shared-workload", "component")
                .with_allowed_hosts(allowed_hosts)
                .with_sockets(sockets)
                .build();
            let request = hyper::Request::builder()
                .uri("http://localhost:3000/")
                .body(wasmtime_wasi_http::WasiBody::default())?;
            let result = Box::into_pin(ctx.http_hooks.send_request(
                request,
                None,
                Box::new(async { Ok(()) }),
            ))
            .await;
            if enabled && entries == ["http://localhost:3000"] {
                assert!(matches!(
                    result,
                    Err(wasmtime_wasi_http::Error::InternalError(_))
                ));
            } else {
                assert!(matches!(
                    result,
                    Err(wasmtime_wasi_http::Error::HttpRequestDenied)
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn denied_egress_refuses_creation_before_a_socket_is_allocated() {
        use crate::sockets::SocketAddrUse::{TcpCreate, UdpCreate};
        let egress = DeniedEgress::default();
        for reason in [TcpCreate, UdpCreate] {
            assert!(
                egress
                    .sockets
                    .socket_addr_check
                    .check("0.0.0.0:0".parse().unwrap(), reason)
                    .is_err()
            );
        }
    }

    #[test]
    fn ctx_builder_sets_ids() {
        setup();
        let ctx = Ctx::builder("wk-1", "comp-1").build();
        assert_eq!(ctx.workload_id.as_ref(), "wk-1");
        assert_eq!(ctx.component_id.as_ref(), "comp-1");
    }

    #[test]
    fn ctx_builder_generates_uuid_id() {
        setup();
        let ctx = Ctx::builder("wk", "comp").build();
        // id and store_id should be valid UUID v7 strings
        let id = uuid::Uuid::parse_str(&ctx.id).expect("id is a UUID");
        let store_id = uuid::Uuid::parse_str(&ctx.store_id).expect("store_id is a UUID");
        assert_eq!(id.get_version_num(), 7);
        assert_eq!(store_id.get_version_num(), 7);
    }

    #[test]
    fn ctx_builder_uses_default_wasi_ctx_when_none_provided() {
        setup();
        // Should not panic — proves default WasiCtx is created
        let _ctx = Ctx::builder("wk", "comp").build();
    }

    #[test]
    fn shared_ctx_new_sets_active_ctx() {
        setup();
        let ctx = Ctx::builder("wk", "comp-a").build();
        let shared = SharedCtx::new(ctx);
        assert_eq!(shared.active_ctx.component_id.as_ref(), "comp-a");
        assert!(shared.contexts.is_empty());
    }

    #[test]
    fn set_active_ctx_swaps_context() {
        setup();
        let ctx_a = Ctx::builder("wk", "comp-a").build();
        let ctx_b = Ctx::builder("wk", "comp-b").build();
        let comp_b_id: Arc<str> = Arc::from("comp-b");

        let mut shared = SharedCtx::new(ctx_a);
        shared.contexts.insert(comp_b_id.clone(), ctx_b);

        shared.set_active_ctx(&comp_b_id).unwrap();
        assert_eq!(shared.active_ctx.component_id.as_ref(), "comp-b");
        // The old context should now be in the map
        assert!(
            shared
                .contexts
                .contains_key(&Arc::from("comp-a") as &Arc<str>)
        );
    }

    #[test]
    fn set_active_ctx_returns_error_for_unknown_id() {
        setup();
        let ctx = Ctx::builder("wk", "comp-a").build();
        let mut shared = SharedCtx::new(ctx);
        let unknown: Arc<str> = Arc::from("nonexistent");
        let result = shared.set_active_ctx(&unknown);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    /// A sets B; C (concurrent) saves B and sets D; A restores A; C restores B.
    /// Restoring by the last save would leave the store on B with nothing in
    /// flight.
    #[test]
    fn interleaved_linked_calls_return_the_store_to_its_own_component() {
        setup();
        let mut shared = SharedCtx::new(Ctx::builder("wk", "comp-a").build());
        for id in ["comp-b", "comp-d"] {
            shared
                .contexts
                .insert(Arc::from(id), Ctx::builder("wk", id).build());
        }
        let (b, d): (Arc<str>, Arc<str>) = (Arc::from("comp-b"), Arc::from("comp-d"));

        let first = shared.enter_linked_call(&b).unwrap();
        let second = shared.enter_linked_call(&d).unwrap();
        assert_eq!(second.as_ref(), "comp-b");
        shared.leave_linked_call(&first).unwrap();
        shared.leave_linked_call(&second).unwrap();

        assert_eq!(shared.active_ctx.component_id.as_ref(), "comp-a");
    }

    /// A callee's task can outlive the call that started it, so a store that
    /// links components never attests one, before, during or after a call.
    #[test]
    fn a_store_that_links_components_never_attests_one() {
        setup();
        let mut single = SharedCtx::new(Ctx::builder("wk", "comp-a").build());
        let _ = single.http();
        assert!(single.active_ctx.http_hooks.caller_attested);

        let mut shared = SharedCtx::new(Ctx::builder("wk", "comp-a").build());
        shared
            .contexts
            .insert(Arc::from("comp-b"), Ctx::builder("wk", "comp-b").build());
        let b: Arc<str> = Arc::from("comp-b");
        let _ = shared.http();
        assert!(!shared.active_ctx.http_hooks.caller_attested, "before");
        let previous = shared.enter_linked_call(&b).unwrap();
        let _ = shared.http();
        assert!(!shared.active_ctx.http_hooks.caller_attested, "during");
        shared.leave_linked_call(&previous).unwrap();
        let _ = shared.http();
        assert!(
            !shared.active_ctx.http_hooks.caller_attested,
            "after the call returned, while its task may still run"
        );
    }

    #[test]
    fn set_active_ctx_is_noop_when_already_active() {
        setup();
        let ctx = Ctx::builder("wk", "comp-a").build();
        let mut shared = SharedCtx::new(ctx);
        let comp_a: Arc<str> = Arc::from("comp-a");
        // Should succeed and be a no-op
        shared.set_active_ctx(&comp_a).unwrap();
        assert_eq!(shared.active_ctx.component_id.as_ref(), "comp-a");
        assert!(shared.contexts.is_empty());
    }

    /// A store an embedder built for itself must never be ended by
    /// [`crate::engine::abandon::arm_epoch_deadline`]'s host check: it was
    /// never pointed at a host, so it can say nothing about one. The host side
    /// of this contract is
    /// `a_store_sees_its_host_go_away_though_a_handler_clone_remains`.
    #[test]
    fn a_store_built_without_a_host_reports_none_gone() {
        setup();
        assert!(
            !Ctx::builder("wk", "comp")
                .build()
                .host_link()
                .host_is_gone(),
            "a store with no host must not report one gone"
        );
    }
}
