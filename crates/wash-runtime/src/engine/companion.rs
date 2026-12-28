//! On-demand companion stores and cross-store resource proxies for linked calls.
//!
//! When a linked callee exports a plain (non-`async`) WIT function whose
//! signature carries store-bound handles (such as a guest resource constructor,
//! a sync resource method, or a sync function taking `own<T>`/`borrow<T>`),
//! Wasmtime requires registering the import with `func_new_async` and forbids
//! re-entering the caller's store event loop from inside that host callback.
//!
//! To satisfy both that constraint and scale-to-zero isolation:
//!
//! - Callees without synchronous handle-bearing imports use ephemeral stores
//!   for plain-value linked calls, dropped after each call.
//! - Callees with handle-bearing sync imports or resource-bearing async imports run in a companion store,
//!   created lazily on first use in a [`CompanionGroup`] owned by the root
//!   caller's [`SharedCtx`]. Dropping the root store drops the group and tears
//!   down every companion store immediately.
//! - A callee whose imported functions would otherwise be split between an
//!   ephemeral store and the caller's store also runs in a companion, retained
//!   for the life of the root store so that its calls share one instance.
//! - Guest resources owned by a companion store stay in that store; other
//!   stores hold host [`CompanionResource`] proxies whose borrows defer drops
//!   until every in-flight call finishes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{mpsc, oneshot, watch};
#[cfg(test)]
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use tracing::trace;
use wasmtime::component::{
    Accessor, ComponentExportIndex, Resource, ResourceAny, ResourceType, Val, types::Type,
};
use wasmtime::error::Context as _;
use wasmtime::{AsContextMut, StoreContextMut};

use crate::engine::abandon::{AbandonFlag, DispatchedCall, rearm_for_call};
use crate::engine::ctx::SharedCtx;
use crate::engine::linked_call::{
    EphemeralLinkedCall, LinkedExportInvocation, linked_attributes, new_ephemeral_store,
};
use crate::engine::value::carries_cross_store_handle;

pub(crate) mod native_stream;
#[cfg(feature = "host-component-plugins")]
pub(super) mod service;
pub(crate) mod stream_lease;
mod values;
pub(crate) use values::CapturedResources;
#[cfg(feature = "host-component-plugins")]
pub(crate) use values::drop_unrouted_handles;
use values::{extract_callee_results, inject_param_into_callee, inject_results};

/// Link-time target recipe for a call routed into a companion store.
pub(crate) struct CompanionTarget {
    pub(crate) callback_group: Option<Weak<CompanionGroup>>,
    pub(crate) call: Arc<EphemeralLinkedCall>,
    pub(crate) param_tys: Arc<[Type]>,
    pub(crate) result_tys: Arc<[Type]>,
    /// Keep the companion for as long as the root store, not only while a call
    /// or handle needs it, so state set by one call is there for the next.
    pub(crate) retain: bool,
}

/// Ownership of a [`CompanionGroup`] attached to a store's [`SharedCtx`].
pub(crate) enum CompanionGroupHandle {
    /// Owned by the root caller store; dropping it shuts down all companions.
    Owner(CompanionGroupOwner),
    /// Held by companion stores so nested companion-to-companion calls join the
    /// same group without forming an `Arc` cycle.
    Weak(Weak<CompanionGroup>),
}

/// The root store's hold on its group.
///
/// Teardown belongs to this handle rather than to the last `Arc`: a companion
/// blocked in a nested call holds the group for as long as that call runs.
pub(crate) struct CompanionGroupOwner(Arc<CompanionGroup>);

impl CompanionGroupOwner {
    pub(crate) fn new(group: Arc<CompanionGroup>) -> Self {
        Self(group)
    }

    pub(crate) fn group(&self) -> &Arc<CompanionGroup> {
        &self.0
    }
}

impl Drop for CompanionGroupOwner {
    fn drop(&mut self) {
        self.0.shut_down();
    }
}

/// Companion directory. Active calls and exported handles own endpoints; the
/// directory itself owns only those a [`CompanionTarget`] asks it to retain.
pub(crate) struct CompanionGroup {
    inherited_max_fibers: u32,
    directory: Mutex<Directory>,
    starts: tokio::sync::Mutex<HashMap<Arc<str>, Weak<tokio::sync::Mutex<()>>>>,
}

#[derive(Default)]
struct Directory {
    companions: HashMap<Arc<str>, Weak<CompanionEndpoint>>,
    retained: HashMap<Arc<str>, Arc<CompanionEndpoint>>,
    /// The root store is gone, so no companion may start or be reached.
    closed: bool,
}

/// The endpoint's store has ended, and the command was dropped.
#[derive(Debug)]
struct EndpointClosed;

/// Where an endpoint's commands go.
///
/// A trait object, because everything that reaches an endpoint has to prove it
/// is `Send`, and through a named sender that proof would descend into every
/// value a command can carry. Crates using the runtime would then exceed the
/// compiler's default recursion limit.
trait CommandSink: Send + Sync {
    fn send(&self, command: CompanionCommand) -> Result<(), EndpointClosed>;
    fn is_closed(&self) -> bool;
}

impl CommandSink for mpsc::UnboundedSender<CompanionCommand> {
    fn send(&self, command: CompanionCommand) -> Result<(), EndpointClosed> {
        Self::send(self, command).map_err(|_| EndpointClosed)
    }

    fn is_closed(&self) -> bool {
        Self::is_closed(self)
    }
}

pub(super) struct CompanionEndpoint {
    tx: Box<dyn CommandSink>,
    task: Option<AbortOnDropHandle<()>>,
    failure: Option<watch::Receiver<Option<CompanionFailure>>>,
    /// Guest work queued on or running in the store; see [`StoreWork`].
    in_flight: Arc<AtomicUsize>,
    deployment: Weak<super::linked_call::ComponentMap>,
}

/// Why a companion store ended, told to every caller still waiting on it.
#[derive(Clone)]
struct CompanionFailure {
    message: String,
    /// The status of a `wasi:cli/exit`, kept only when a single call or
    /// destructor was in flight, since otherwise a call could read another's
    /// exit as its answer. A task a call leaves running after it returns is not
    /// counted, as on a pooled instance.
    exit: Option<i32>,
}

impl CompanionFailure {
    fn new(error: &wasmtime::Error, in_flight: usize) -> Self {
        let exit = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<wasmtime_wasi::I32Exit>())
            .filter(|_| in_flight == 1)
            .map(|exit| exit.0);
        Self {
            message: format!("{error:#}"),
            exit,
        }
    }

    fn to_error(&self) -> wasmtime::Error {
        match self.exit {
            Some(status) => wasmtime_wasi::I32Exit(status).into(),
            None => wasmtime::format_err!("{}", self.message),
        }
    }
}

/// Counts one piece of guest work on a companion store until it finishes.
struct StoreWork(Arc<AtomicUsize>);

impl StoreWork {
    fn begin(in_flight: &Arc<AtomicUsize>) -> Self {
        in_flight.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(in_flight))
    }
}

impl Drop for StoreWork {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl CompanionGroup {
    pub(crate) fn with_max_fibers(inherited_max_fibers: u32) -> Self {
        Self {
            inherited_max_fibers,
            directory: Mutex::default(),
            starts: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn inherited_max_fibers(&self) -> u32 {
        self.inherited_max_fibers
    }

    fn directory(&self) -> std::sync::MutexGuard<'_, Directory> {
        self.directory.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop every companion, including any a nested call is still using.
    fn shut_down(&self) {
        let (companions, retained) = {
            let mut directory = self.directory();
            directory.closed = true;
            (
                std::mem::take(&mut directory.companions),
                std::mem::take(&mut directory.retained),
            )
        };
        for endpoint in companions.values().filter_map(Weak::upgrade) {
            if let Some(task) = &endpoint.task {
                task.abort();
            }
        }
        drop(retained);
    }

    async fn get_or_start(
        self: &Arc<Self>,
        target: &CompanionTarget,
        flag: Arc<AbandonFlag>,
    ) -> wasmtime::Result<Arc<CompanionEndpoint>> {
        let call = &target.call;
        if let Some(endpoint) = self.existing(&call.active_component_id) {
            return Ok(endpoint);
        }
        // Serialize starts of one callee without holding the directory lock:
        // its initializer can call another companion in this group.
        let startup = {
            let mut starts = self.starts.lock().await;
            starts.retain(|_, lock| lock.strong_count() != 0);
            if let Some(startup) = starts
                .get(&call.active_component_id)
                .and_then(Weak::upgrade)
            {
                startup
            } else {
                let startup = Arc::new(tokio::sync::Mutex::new(()));
                starts.insert(call.active_component_id.clone(), Arc::downgrade(&startup));
                startup
            }
        };
        let _startup = startup.lock().await;
        if let Some(endpoint) = self.existing(&call.active_component_id) {
            return Ok(endpoint);
        }
        let mut store = new_ephemeral_store(call)
            .await
            .map_err(|error| wasmtime::format_err!("companion store creation failed: {error:#}"))?;
        super::store_settings::apply_fiber_budget(&mut store, self.inherited_max_fibers);
        store.data_mut().companion_group = Some(CompanionGroupHandle::Weak(Arc::downgrade(self)));
        let _initializing = store.data().abandoned.watch(flag);
        rearm_for_call(&mut store);
        let instance = call
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|error| {
                crate::engine::pool_usage::explain_instantiate_failure(store.data(), error)
            })?;

        let endpoint = CompanionEndpoint::start(
            store,
            instance,
            call.active_component_id.clone(),
            call.components.clone(),
        );
        self.register(&call.active_component_id, &endpoint, target.retain)?;
        Ok(endpoint)
    }

    fn register(
        &self,
        id: &Arc<str>,
        endpoint: &Arc<CompanionEndpoint>,
        retain: bool,
    ) -> wasmtime::Result<()> {
        let mut directory = self.directory();
        wasmtime::ensure!(
            !directory.closed,
            "the store that owns companion '{id}' has stopped"
        );
        directory
            .companions
            .retain(|_, endpoint| endpoint.strong_count() != 0);
        directory
            .companions
            .insert(Arc::clone(id), Arc::downgrade(endpoint));
        let replaced = retain
            .then(|| {
                directory
                    .retained
                    .insert(Arc::clone(id), Arc::clone(endpoint))
            })
            .flatten();
        // Ends the replaced store, which must not happen under the lock.
        drop(directory);
        drop(replaced);
        Ok(())
    }

    fn existing(&self, id: &str) -> Option<Arc<CompanionEndpoint>> {
        self.directory()
            .companions
            .get(id)
            .and_then(Weak::upgrade)
            .filter(|endpoint| !endpoint.tx.is_closed())
    }
}

#[derive(Clone)]
pub(crate) struct PayloadOwner {
    id: Arc<str>,
    endpoint: Weak<CompanionEndpoint>,
    resources: Arc<Mutex<HashMap<u64, ResourceAny>>>,
    sequence: Arc<AtomicU64>,
}

impl PayloadOwner {
    pub(super) fn retain_pumps(
        &self,
        pumps: Vec<super::store::stream_pump::Done>,
    ) -> wasmtime::Result<()> {
        let endpoint = self
            .endpoint
            .upgrade()
            .context("companion retired during argument transfer")?;
        for pump in pumps {
            endpoint.retain_until(pump);
        }
        Ok(())
    }
}

pub(crate) fn take_payload_resource(
    mut store: StoreContextMut<'_, SharedCtx>,
    any: ResourceAny,
    ty: &Type,
) -> wasmtime::Result<super::store::relocate::ValFactory> {
    let value = CapturedResources::default().extract_val(&mut store, &Val::Resource(any), ty)?;
    match value {
        CompanionVal::OwnResource(guard) => {
            Ok(Box::new(move |store| put_payload_resource(store, guard)))
        }
        _ => wasmtime::bail!("async payload resource must be owned"),
    }
}

fn put_payload_resource(
    mut store: StoreContextMut<'_, SharedCtx>,
    guard: OwnedEntryGuard,
) -> wasmtime::Result<Val> {
    let value = CompanionVal::OwnResource(guard);
    if let Some(owner) = store.data().payload_owner.clone() {
        let mut transfers = PreparedArguments::default();
        match values::inject_param_into_callee(
            &mut store,
            &owner.id,
            &owner.resources,
            value,
            &mut transfers,
        ) {
            Ok(value) => {
                transfers.commit(&owner.resources);
                Ok(value)
            }
            Err(error) => {
                transfers.rollback(&mut store)?;
                Err(error)
            }
        }
    } else {
        values::inject_result_val(&mut store, value)
    }
}

impl CompanionEndpoint {
    fn start(
        mut store: wasmtime::Store<SharedCtx>,
        instance: wasmtime::component::Instance,
        callee_id: Arc<str>,
        deployment: Weak<super::linked_call::ComponentMap>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|owner: &Weak<Self>| {
            let owner = owner.clone();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (failure_tx, failure) = watch::channel(None);
            let in_flight = Arc::new(AtomicUsize::new(0));
            let work = Arc::clone(&in_flight);
            let task = AbortOnDropHandle::new(tokio::spawn(async move {
                let owned_resources = Arc::new(Mutex::new(HashMap::new()));
                let next_resource_id = Arc::new(AtomicU64::new(1));
                store.data_mut().payload_owner = Some(PayloadOwner {
                    id: callee_id.clone(),
                    endpoint: owner.clone(),
                    resources: owned_resources.clone(),
                    sequence: next_resource_id.clone(),
                });
                // Borrowed, so that calls still queued when the store faults are
                // counted below rather than dropped with the closure.
                let commands = &mut rx;
                let destructors = Arc::clone(&work);
                let ran = store
                    .run_concurrent(async move |accessor| {
                        while let Some(command) = commands.recv().await {
                            match command {
                                CompanionCommand::Call(command) => {
                                    let resources = Arc::clone(&owned_resources);
                                    let sequence = Arc::clone(&next_resource_id);
                                    let callee_id = callee_id.clone();
                                    let owner = owner.clone();
                                    let _ = accessor.spawn(async move |accessor| {
                                        let _ = run_companion_call(
                                            accessor, instance, &callee_id, &owner, &resources,
                                            &sequence, command,
                                        )
                                        .await;
                                        Ok(())
                                    });
                                }
                                CompanionCommand::DropResource { resource_id, owner } => {
                                    let removed = owned_resources
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner())
                                        .remove(&resource_id);
                                    if let Some(resource) = removed {
                                        // The lease is held outside the store. A
                                        // destructor blocked in a host call would
                                        // block a timeout inside it too.
                                        let (finished, done) = oneshot::channel();
                                        owner.retain_for_destructor(done);
                                        let work = StoreWork::begin(&destructors);
                                        let _ = accessor.spawn(async move |accessor| {
                                            let _finished = finished;
                                            let _work = work;
                                            crate::engine::abandon::drop_resource_bounded(
                                                accessor,
                                                resource,
                                                "companion destructor",
                                            )
                                            .await
                                        });
                                    }
                                }
                            }
                        }
                        Ok::<(), wasmtime::Error>(())
                    })
                    .await;
                // Closed before any caller can hear of a fault, so a call made
                // on hearing it starts a fresh companion instead of queueing
                // here and being told of this fault as its own. A call accepted
                // before this is already counted.
                rx.close();
                if let Err(error) = ran.and_then(std::convert::identity) {
                    crate::engine::trap_remediation::note_guest_fault(store.data(), &error);
                    failure_tx.send_replace(Some(CompanionFailure::new(
                        &error,
                        work.load(Ordering::SeqCst),
                    )));
                }
            }));
            Self {
                tx: Box::new(tx),
                failure: Some(failure),
                task: Some(task),
                in_flight,
                deployment,
            }
        })
    }

    async fn receive_reply(
        &self,
        reply: oneshot::Receiver<wasmtime::Result<Vec<CompanionVal>>>,
    ) -> wasmtime::Result<Vec<CompanionVal>> {
        match reply.await {
            Ok(result) => result,
            Err(_) => {
                // A Wasm trap exits run_concurrent before the spawned call can
                // reply. Every pending caller must see the store's terminal error.
                if let Some(mut failure) = self.failure.clone()
                    && let Ok(reason) = failure.wait_for(Option::is_some).await
                    && let Some(reason) = reason.as_ref()
                {
                    return Err(reason.to_error());
                }
                wasmtime::bail!("companion stopped before replying")
            }
        }
    }

    /// A result producer keeps its store alive until consumption or cancellation.
    fn retain_until(self: &Arc<Self>, done: crate::engine::store::stream_pump::Done) {
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            let _owner = owner;
            let _ = done.await;
        });
    }

    /// Lease the store to a guest destructor, for no longer than it is allowed
    /// to take. One suspended in a host call that never completes would
    /// otherwise keep the store alive for as long as the root store.
    fn retain_for_destructor(self: &Arc<Self>, done: oneshot::Receiver<()>) {
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            let _owner = owner;
            let limit =
                crate::timeouts::shared_store_call() + crate::timeouts::abandoned_call_grace();
            if tokio::time::timeout(limit, done).await.is_err() {
                tracing::warn!(
                    ?limit,
                    "companion destructor did not finish in time; no longer keeping its store"
                );
            }
        });
    }
}

enum CompanionCommand {
    Call(CompanionCallCommand),
    DropResource {
        resource_id: u64,
        owner: Arc<CompanionEndpoint>,
    },
}

struct CompanionCallCommand {
    // Service calls register with their service dispatcher.
    flag: Option<Arc<AbandonFlag>>,
    func_idx: ComponentExportIndex,
    import_name: Arc<str>,
    export_name: Arc<str>,
    args: Vec<CompanionVal>,
    result_tys: Arc<[Type]>,
    reply: oneshot::Sender<wasmtime::Result<Vec<CompanionVal>>>,
    /// What to record the call as, or `None` when the dispatcher records it.
    attributes: Option<Arc<[opentelemetry::KeyValue]>>,
    /// `None` on a store that is not a companion's own.
    work: Option<StoreWork>,
}

/// Host resource stored in a non-owning store's `ResourceTable` to represent a
/// guest resource owned by a companion store.
pub(crate) struct CompanionResource {
    entry: Arc<CompanionResourceEntry>,
    /// `true` when this table slot represents ownership of the resource;
    /// `false` for temporary borrow slots installed for the duration of a call.
    owned: bool,
}

pub(crate) fn link_resource(
    linker: &mut wasmtime::component::LinkerInstance<'_, SharedCtx>,
    name: &str,
) -> wasmtime::Result<()> {
    linker
        .resource(
            name,
            ResourceType::host::<CompanionResource>(),
            |mut store, rep| {
                store
                    .data_mut()
                    .table
                    .delete(Resource::<CompanionResource>::new_own(rep))?;
                Ok(())
            },
        )
        .map(|_| ())
}

impl CompanionResource {
    fn into_owned_entry(mut self) -> wasmtime::Result<Arc<CompanionResourceEntry>> {
        if !self.owned {
            return Err(wasmtime::format_err!(
                "cannot transfer ownership of a borrowed companion resource"
            ));
        }
        self.owned = false;
        Ok(Arc::clone(&self.entry))
    }
}

impl Drop for CompanionResource {
    fn drop(&mut self) {
        if self.owned {
            self.entry.release_owner();
        }
    }
}

struct CompanionResourceEntry {
    owner_component_id: Arc<str>,
    resource_id: u64,
    owner: Arc<CompanionEndpoint>,
    state: Arc<Mutex<ResourceLifecycle>>,
}

struct ResourceLifecycle {
    active_borrows: usize,
    owner_dropped: bool,
    drop_sent: bool,
}

impl CompanionResourceEntry {
    fn new(owner_component_id: Arc<str>, resource_id: u64, owner: Arc<CompanionEndpoint>) -> Self {
        Self {
            owner_component_id,
            resource_id,
            owner,
            state: Arc::new(Mutex::new(ResourceLifecycle {
                active_borrows: 0,
                owner_dropped: false,
                drop_sent: false,
            })),
        }
    }

    fn acquire_borrow(self: &Arc<Self>) -> wasmtime::Result<BorrowGuard> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.drop_sent {
            return Err(wasmtime::format_err!(
                "companion resource '{}' was already dropped",
                self.resource_id
            ));
        }
        state.active_borrows = state.active_borrows.saturating_add(1);
        Ok(BorrowGuard {
            state: self.state.clone(),
            resource_id: self.resource_id,
            owner: Arc::downgrade(&self.owner),
            lease: Some(self.owner.clone()),
        })
    }

    fn release_owner(&self) {
        let send_drop = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.owner_dropped = true;
            if state.active_borrows == 0 && !state.drop_sent {
                state.drop_sent = true;
                true
            } else {
                false
            }
        };
        if send_drop {
            let _ = self.owner.tx.send(CompanionCommand::DropResource {
                resource_id: self.resource_id,
                owner: Arc::clone(&self.owner),
            });
        }
    }
}

/// Releases an active borrow when dropped and flushes a deferred owner drop if
/// this was the last live borrow.
struct BorrowGuard {
    state: Arc<Mutex<ResourceLifecycle>>,
    resource_id: u64,
    owner: Weak<CompanionEndpoint>,
    lease: Option<Arc<CompanionEndpoint>>,
}

impl Drop for BorrowGuard {
    fn drop(&mut self) {
        let send_drop = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active_borrows = state.active_borrows.saturating_sub(1);
            if state.active_borrows == 0 && state.owner_dropped && !state.drop_sent {
                state.drop_sent = true;
                true
            } else {
                false
            }
        };
        if send_drop && let Some(owner) = self.owner.upgrade() {
            let _ = owner.tx.send(CompanionCommand::DropResource {
                resource_id: self.resource_id,
                owner: Arc::clone(&owner),
            });
        }
    }
}

/// Owns an in-transit companion resource; if dropped before being injected into
/// the destination store, releases ownership so the underlying resource does
/// not leak.
struct OwnedEntryGuard(Option<Arc<CompanionResourceEntry>>);

impl OwnedEntryGuard {
    fn new(entry: Arc<CompanionResourceEntry>) -> Self {
        Self(Some(entry))
    }

    fn disarm(mut self) -> Option<Arc<CompanionResourceEntry>> {
        self.0.take()
    }
}

impl Drop for OwnedEntryGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.0.take() {
            entry.release_owner();
        }
    }
}

enum CompanionVal {
    Plain(Val),
    NativeBorrow(native_stream::NativeStream),
    OwnNativeInputStream(stream_lease::OwnedStream<wasmtime_wasi_io::streams::DynInputStream>),
    OwnNativeOutputStream(stream_lease::OwnedStream<wasmtime_wasi_io::streams::DynOutputStream>),
    Relocated(crate::engine::store::relocate::Relocated),
    List(Vec<CompanionVal>),
    FixedLengthList(Vec<CompanionVal>),
    Map(Vec<(CompanionVal, CompanionVal)>),
    Record(Vec<(String, CompanionVal)>),
    Tuple(Vec<CompanionVal>),
    Variant(String, Option<Box<CompanionVal>>),
    Option(Option<Box<CompanionVal>>),
    Result(Result<Option<Box<CompanionVal>>, Option<Box<CompanionVal>>>),
    OwnResource(OwnedEntryGuard),
    BorrowResource(Arc<CompanionResourceEntry>, BorrowGuard),
}

/// Invoke a companion-hosted export from a sync (`func_new_async`) host call.
pub(crate) async fn invoke_companion_sync_export(
    mut store: StoreContextMut<'_, SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
) -> wasmtime::Result<()> {
    let group = store
        .data_mut()
        .companion_group()
        .map_err(|e| wasmtime::format_err!("{e:#}"))?;
    let mut lender = native_stream::Lender::new(store);
    let mut captured = CapturedResources::capture_sync(&mut lender, params)?;
    let output = dispatch_companion(&group, None, inv, target, |types| {
        captured.extract_params(&mut lender.store, params, types)
    })
    .await?;
    inject_results(&mut lender.store, output, results)
}

/// Invoke a companion-hosted export from an async (`func_new_concurrent`) host call.
pub(crate) async fn invoke_companion_async_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
    captured: &mut CapturedResources,
) -> wasmtime::Result<()> {
    let group = if let Some(group) = &target.callback_group {
        group.upgrade().context("callback workload has stopped")?
    } else {
        accessor
            .with(|mut access| access.data_mut().companion_group())
            .map_err(|e| wasmtime::format_err!("{e:#}"))?
    };
    // A plain callback sees the state of outstanding resources. With no live
    // companion it can use the component's normal warm or ephemeral path.
    let active = if target.callback_group.is_some()
        && super::linked_call::types_are_bridge_safe(
            &target.param_tys,
            &target.call.stream_payloads,
        )
        && super::linked_call::types_are_bridge_safe(
            &target.result_tys,
            &target.call.stream_payloads,
        ) {
        match group.existing(&target.call.active_component_id) {
            Some(endpoint) => Some(endpoint),
            None => {
                return super::linked_call::invoke_ephemeral_linked_export(
                    accessor,
                    params,
                    results,
                    inv,
                    &target.call,
                    &mut captured.extracted_handles,
                )
                .await;
            }
        }
    } else {
        None
    };
    let mut out = dispatch_companion(&group, active, inv, target, |types| {
        accessor
            .with(|mut access| captured.extract_params(&mut access.as_context_mut(), params, types))
    })
    .await?;
    values::prepare_values(accessor, &mut out, &target.result_tys).await?;
    accessor.with(|mut access| inject_results(&mut access.as_context_mut(), out, results))
}

async fn dispatch_companion(
    group: &Arc<CompanionGroup>,
    active: Option<Arc<CompanionEndpoint>>,
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
    extract: impl FnOnce(&[Type]) -> wasmtime::Result<Vec<CompanionVal>>,
) -> wasmtime::Result<Vec<CompanionVal>> {
    let deadline = crate::timeouts::ephemeral_call();
    let call = DispatchedCall::new("companion", deadline);
    let flag = call.flag();
    let _timer = flag.clone().arm_after(deadline);
    call.await_reply(async {
        let endpoint = match active {
            Some(endpoint) => endpoint,
            None => group.get_or_start(target, flag.clone()).await?,
        };
        let attributes = linked_attributes(&target.call, inv).await;
        let args = extract(&target.param_tys)?;
        send_companion_call(&endpoint, inv, target, args, attributes, flag).await
    })
    .await
    .with_context(|| {
        format!(
            "companion call {}.{} timed out after {deadline:?}",
            inv.import_name, inv.export_name
        )
    })?
}

async fn send_companion_call(
    endpoint: &Arc<CompanionEndpoint>,
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
    args: Vec<CompanionVal>,
    attributes: Arc<[opentelemetry::KeyValue]>,
    flag: Arc<AbandonFlag>,
) -> wasmtime::Result<Vec<CompanionVal>> {
    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        callee = %inv.plugin_component_id,
        "invoking companion export"
    );
    let (reply, reply_rx) = oneshot::channel();
    endpoint
        .tx
        .send(CompanionCommand::Call(CompanionCallCommand {
            flag: Some(flag),
            func_idx: inv.func_idx,
            import_name: inv.import_name.clone(),
            export_name: inv.export_name.clone(),
            args,
            result_tys: Arc::clone(&target.result_tys),
            reply,
            attributes: Some(attributes),
            work: Some(StoreWork::begin(&endpoint.in_flight)),
        }))
        .map_err(|_| {
            wasmtime::format_err!(
                "companion store for '{}' stopped before accepting {}.{}",
                inv.plugin_component_id,
                inv.import_name,
                inv.export_name
            )
        })?;
    let out = endpoint.receive_reply(reply_rx).await.with_context(|| {
        format!(
            "companion '{}' failed while invoking {}.{}",
            inv.plugin_component_id, inv.import_name, inv.export_name
        )
    })?;
    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        callee = %inv.plugin_component_id,
        "invoked companion export"
    );
    Ok(out)
}

#[derive(Default)]
struct PreparedArguments {
    readers: Vec<Val>,
    owners: Vec<OwnedEntryGuard>,
    proxies: Vec<ResourceAny>,
    native_input_streams: Vec<ResourceAny>,
    native_output_streams: Vec<ResourceAny>,
    relocated_resources: Vec<ResourceAny>,
    borrows: Vec<BorrowGuard>,
    temporary: Vec<Resource<CompanionResource>>,
    native: Vec<native_stream::BorrowSlot>,
    plugin_slots: Vec<Resource<super::store::resource_bridge::ProxyResource>>,
}

impl PreparedArguments {
    fn commit(&mut self, resources: &Mutex<HashMap<u64, ResourceAny>>) {
        let mut resources = resources.lock().unwrap_or_else(|p| p.into_inner());
        for guard in self.owners.drain(..) {
            if let Some(entry) = guard.disarm() {
                resources.remove(&entry.resource_id);
            }
        }
        self.proxies.clear();
        self.native_input_streams.clear();
        self.native_output_streams.clear();
        self.relocated_resources.clear();
        self.readers.clear();
    }

    fn release_borrow_slots(&mut self, ctx: &mut SharedCtx) {
        for slot in self.plugin_slots.drain(..) {
            let _ = ctx.table.delete(slot);
        }
        ctx.retired_native_borrows.append(&mut self.native);
        native_stream::BorrowSlot::reap(&mut ctx.table, &mut ctx.retired_native_borrows);
    }

    fn rollback(&mut self, store: &mut StoreContextMut<'_, SharedCtx>) -> wasmtime::Result<()> {
        self.release_borrow_slots(store.data_mut());
        for reader in self.readers.drain(..) {
            match reader {
                Val::Stream(mut stream) => stream.close(store.as_context_mut())?,
                Val::Future(mut future) => future.close(store.as_context_mut())?,
                _ => unreachable!(),
            }
        }
        for any in self.proxies.drain(..) {
            let proxy = any.try_into_resource::<CompanionResource>(store.as_context_mut())?;
            store.data_mut().table.delete(proxy)?;
        }
        for any in self.native_input_streams.drain(..) {
            let stream = any.try_into_resource::<wasmtime_wasi_io::streams::DynInputStream>(
                store.as_context_mut(),
            )?;
            store.data_mut().table.delete(stream)?;
        }
        for any in self.native_output_streams.drain(..) {
            let stream = any.try_into_resource::<wasmtime_wasi_io::streams::DynOutputStream>(
                store.as_context_mut(),
            )?;
            store.data_mut().table.delete(stream)?;
        }
        for any in self.relocated_resources.drain(..) {
            if let Ok(proxy) = any
                .try_into_resource::<super::store::resource_bridge::ProxyResource>(
                    store.as_context_mut(),
                )
            {
                store.data_mut().table.delete(proxy)?;
            } else if let Ok(comp) =
                any.try_into_resource::<CompanionResource>(store.as_context_mut())
            {
                store.data_mut().table.delete(comp)?;
            }
        }
        for temp in self.temporary.drain(..) {
            store.data_mut().table.delete(temp)?;
        }
        Ok(())
    }
}

/// Undo a call whose arguments were not handed over, and report `error`.
///
/// A failed undo leaves entries behind in the callee's table. It is logged
/// rather than returned: the caller is waiting to hear why its call failed.
fn reject_call(
    store: &mut StoreContextMut<'_, SharedCtx>,
    transfers: &mut PreparedArguments,
    reply: oneshot::Sender<wasmtime::Result<Vec<CompanionVal>>>,
    error: wasmtime::Error,
) {
    if let Err(rollback) = transfers.rollback(store) {
        tracing::warn!(
            err = %format!("{rollback:#}"),
            "failed to release the arguments of a rejected companion call"
        );
    }
    let _ = reply.send(Err(error));
}

async fn run_companion_call(
    accessor: &Accessor<SharedCtx>,
    instance: wasmtime::component::Instance,
    callee_id: &Arc<str>,
    owner: &Weak<CompanionEndpoint>,
    owned_resources: &Arc<Mutex<HashMap<u64, ResourceAny>>>,
    next_resource_id: &Arc<AtomicU64>,
    cmd: CompanionCallCommand,
) -> anyhow::Result<()> {
    let CompanionCallCommand {
        flag,
        func_idx,
        import_name,
        export_name,
        mut args,
        result_tys,
        mut reply,
        attributes,
        work: _work,
    } = cmd;

    let mut registration = flag.map(|flag| {
        accessor.with(|mut access| {
            rearm_for_call(&mut access);
            access.as_context_mut().data().abandoned.watch(flag)
        })
    });
    if reply.is_closed() {
        return Ok(());
    }
    let Some((func, signature)) = accessor.with(|mut access| {
        instance
            .get_func(&mut access, func_idx)
            .map(|f| (f, f.ty(&access)))
    }) else {
        let _ = reply.send(Err(wasmtime::format_err!(
            "function not found for companion {import_name}.{export_name}"
        )));
        return Ok(());
    };
    let params: Vec<_> = signature.params().map(|(_, ty)| ty).collect();
    if let Err(error) = values::prepare_values(accessor, &mut args, &params).await {
        let _ = reply.send(Err(error));
        return Ok(());
    }
    let mut transfers = PreparedArguments::default();

    let prepared = accessor.with(|mut access| -> wasmtime::Result<_> {
        let mut arg_vals = Vec::with_capacity(args.len());
        for arg in args {
            arg_vals.push(inject_param_into_callee(
                &mut access.as_context_mut(),
                callee_id,
                owned_resources,
                arg,
                &mut transfers,
            )?);
        }
        Ok((func, arg_vals))
    });

    let (func, arg_vals) = match prepared {
        Ok(pair) => pair,
        Err(e) => {
            accessor.with(|mut a| reject_call(&mut a.as_context_mut(), &mut transfers, reply, e));
            return Ok(());
        }
    };

    if reply.is_closed() {
        let cancelled = wasmtime::format_err!("caller cancelled {import_name}.{export_name}");
        accessor
            .with(|mut a| reject_call(&mut a.as_context_mut(), &mut transfers, reply, cancelled));
        return Ok(());
    }
    let _sample = attributes.map(|attributes| {
        let executed = accessor.with(|mut access| Arc::clone(&access.get().executed));
        crate::engine::instance_driver::InvocationSample::start(&executed, attributes)
    });
    transfers.commit(owned_resources);
    let mut results_buf = vec![Val::Bool(false); result_tys.len()];
    // The dispatcher owns the reply deadline. Dropping Wasmtime's call future
    // leaves its guest task running, so borrows and temporary table entries
    // must remain valid until the guest returns or the store is torn down.
    let call_res = {
        let call = func.call_concurrent(accessor, &arg_vals, &mut results_buf);
        tokio::pin!(call);
        tokio::select! {
            result = &mut call => result,
            () = async {
                reply.closed().await;
                tokio::time::sleep(crate::timeouts::abandoned_call_grace()).await;
            } => {
                // The guest is still yielding, so it is slow and not stuck. Stop
                // watching it, or a store that serves other calls would be
                // trapped once this one had run for long enough.
                registration.take();
                // A suspended guest may never return. Its own borrow must not
                // be the last thing keeping its store alive. Other stores and
                // external resource owners keep their independent leases.
                for guard in &mut transfers.borrows {
                    if Weak::ptr_eq(&guard.owner, owner) {
                        guard.lease.take();
                    }
                }
                call.await
            }
        }
    };
    let guest_failure = call_res
        .as_ref()
        .err()
        .filter(|_| !reply.is_closed())
        .map(|error| anyhow::anyhow!("{import_name}.{export_name}: {error:#}"));
    let extracted = accessor.with(|mut access| -> wasmtime::Result<Vec<CompanionVal>> {
        transfers.release_borrow_slots(access.data_mut());
        for temp in transfers.temporary.drain(..) {
            let _ = access.data_mut().table.delete(temp);
        }
        call_res?;
        let concrete_types;
        let result_tys = if result_tys.iter().any(super::value::resource_in_payload) {
            concrete_types = signature.results().collect::<Vec<_>>();
            concrete_types.as_slice()
        } else {
            result_tys.as_ref()
        };
        extract_callee_results(
            &mut access.as_context_mut(),
            callee_id,
            owner,
            owned_resources,
            next_resource_id,
            results_buf,
            result_tys,
        )
    });

    drop(transfers.borrows);
    let _ = reply.send(extracted);
    guest_failure.map_or(Ok(()), Err)
}

#[cfg(test)]
fn test_endpoint(tx: mpsc::UnboundedSender<CompanionCommand>) -> Arc<CompanionEndpoint> {
    Arc::new(CompanionEndpoint {
        tx: Box::new(tx),
        task: Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending()))),
        failure: None,
        in_flight: Arc::default(),
        deployment: Weak::new(),
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn root_store_drop_aborts_its_companions() {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let mut root = SharedCtx::new(crate::engine::ctx::Ctx::builder("test", "root").build());
        let group = root.companion_group().unwrap();
        let held = Arc::new(());
        let released = Arc::downgrade(&held);
        let (tx, _rx) = mpsc::unbounded_channel();
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
        }));
        let endpoint = Arc::new(CompanionEndpoint {
            tx: Box::new(tx),
            task: Some(task),
            failure: None,
            in_flight: Arc::default(),
            deployment: Weak::new(),
        });
        group
            .register(&Arc::from("callee"), &endpoint, false)
            .unwrap();
        // Held throughout, as by a companion blocked in a nested call.
        let nested = Arc::clone(&group);
        drop(group);
        drop(root);
        timeout(std::time::Duration::from_secs(5), async {
            while released.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(nested.existing("callee").is_none());
        assert!(
            nested
                .register(&Arc::from("callee"), &endpoint, false)
                .is_err(),
            "a companion that finishes starting late must not join a closed group"
        );
    }

    #[tokio::test]
    async fn retained_companions_live_as_long_as_the_root_store() {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let mut root = SharedCtx::new(crate::engine::ctx::Ctx::builder("test", "root").build());
        let group = root.companion_group().unwrap();
        for retain in [false, true] {
            let (tx, _rx) = mpsc::unbounded_channel();
            let endpoint = test_endpoint(tx);
            let id = Arc::from(if retain { "retained" } else { "leased" });
            group.register(&id, &endpoint, retain).unwrap();
            let weak = Arc::downgrade(&endpoint);
            drop(endpoint);
            assert_eq!(weak.upgrade().is_some(), retain);
            if retain {
                drop(std::mem::replace(
                    &mut root,
                    SharedCtx::new(crate::engine::ctx::Ctx::builder("test", "next").build()),
                ));
                assert!(weak.upgrade().is_none());
            }
        }
    }

    #[test]
    fn an_exit_is_typed_only_for_the_sole_work_in_flight() {
        let exit = wasmtime::Error::from(wasmtime_wasi::I32Exit(0)).context("guest frame");
        let status = |in_flight| {
            CompanionFailure::new(&exit, in_flight)
                .to_error()
                .downcast_ref::<wasmtime_wasi::I32Exit>()
                .map(|exit| exit.0)
        };
        assert_eq!(status(1), Some(0));
        assert_eq!(status(2), None);
        let trap = wasmtime::Error::from(wasmtime::Trap::UnreachableCodeReached);
        assert!(
            CompanionFailure::new(&trap, 1)
                .to_error()
                .downcast_ref::<wasmtime::Trap>()
                .is_none(),
            "a callee's trap must not be read as the caller's"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_destructor_releases_its_store() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let endpoint = test_endpoint(tx);
        let weak = Arc::downgrade(&endpoint);
        let (_finished, done) = oneshot::channel();
        endpoint.retain_for_destructor(done);
        drop(endpoint);
        tokio::time::sleep(crate::timeouts::shared_store_call()).await;
        assert!(weak.upgrade().is_some(), "the destructor is still in time");
        tokio::time::sleep(crate::timeouts::abandoned_call_grace() * 2).await;
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn a_failed_rollback_does_not_hide_the_call_error() {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let mut store = wasmtime::Store::new(
            &wasmtime::Engine::default(),
            SharedCtx::new(crate::engine::ctx::Ctx::builder("test", "callee").build()),
        );
        let mut transfers = PreparedArguments {
            temporary: vec![Resource::new_own(u32::MAX)],
            ..Default::default()
        };
        assert!(transfers.rollback(&mut store.as_context_mut()).is_err());
        transfers.temporary = vec![Resource::new_own(u32::MAX)];
        let (reply, response) = oneshot::channel();
        reject_call(
            &mut store.as_context_mut(),
            &mut transfers,
            reply,
            wasmtime::format_err!("stale argument"),
        );
        let Err(error) = response.await.unwrap() else {
            panic!("a rejected call succeeded");
        };
        assert_eq!(error.to_string(), "stale argument");
    }

    #[tokio::test]
    async fn result_pump_leases_end_on_completion_or_cancellation() {
        for complete in [false, true] {
            let (tx, _rx) = mpsc::unbounded_channel();
            let endpoint = test_endpoint(tx);
            let weak = Arc::downgrade(&endpoint);
            let (finished, done) = futures::channel::oneshot::channel();
            endpoint.retain_until(done);
            drop(endpoint);
            assert!(weak.upgrade().is_some());
            if complete {
                finished.send(()).unwrap();
            } else {
                drop(finished);
            }
            timeout(std::time::Duration::from_secs(5), async {
                while weak.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn owner_drop_waits_for_active_borrows() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let entry = Arc::new(CompanionResourceEntry::new(
            Arc::from("producer"),
            7,
            test_endpoint(tx),
        ));

        let b1 = entry.acquire_borrow().unwrap();
        let b2 = entry.acquire_borrow().unwrap();

        entry.release_owner();
        assert!(
            rx.try_recv().is_err(),
            "drop must be deferred while borrows are live"
        );

        drop(b1);
        assert!(
            rx.try_recv().is_err(),
            "drop must remain deferred while one borrow is still live"
        );

        drop(b2);
        match rx.try_recv().unwrap() {
            CompanionCommand::DropResource { resource_id, .. } => assert_eq!(resource_id, 7),
            _ => panic!("expected DropResource"),
        }
        assert!(
            entry.acquire_borrow().is_err(),
            "borrowing after drop_sent must fail"
        );
    }

    #[tokio::test]
    async fn dropped_in_transit_owned_guard_releases_resource() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let entry = Arc::new(CompanionResourceEntry::new(
            Arc::from("producer"),
            11,
            test_endpoint(tx),
        ));
        let guard = OwnedEntryGuard::new(entry);
        drop(guard);
        match rx.try_recv().unwrap() {
            CompanionCommand::DropResource { resource_id, .. } => assert_eq!(resource_id, 11),
            _ => panic!("expected DropResource"),
        }
    }

    #[tokio::test]
    async fn dropping_proxy_releases_resource() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let proxy = CompanionResource {
            entry: Arc::new(CompanionResourceEntry::new(
                Arc::from("producer"),
                17,
                test_endpoint(tx),
            )),
            owned: true,
        };
        drop(proxy);
        assert!(matches!(
            rx.try_recv().unwrap(),
            CompanionCommand::DropResource {
                resource_id: 17,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn disarmed_owned_guard_does_not_drop_on_transfer() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let entry = Arc::new(CompanionResourceEntry::new(
            Arc::from("producer"),
            13,
            test_endpoint(tx),
        ));
        let guard = OwnedEntryGuard::new(entry);
        let entry = guard.disarm().unwrap();
        assert!(rx.try_recv().is_err());
        entry.release_owner();
        match rx.try_recv().unwrap() {
            CompanionCommand::DropResource { resource_id, .. } => assert_eq!(resource_id, 13),
            _ => panic!("expected DropResource"),
        }
    }
}
