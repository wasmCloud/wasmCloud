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
//! - Guest resources owned by a companion store stay in that store; other
//!   stores hold host [`CompanionResource`] proxies whose borrows defer drops
//!   until every in-flight call finishes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use tracing::trace;
use wasmtime::component::{
    Accessor, ComponentExportIndex, Resource, ResourceAny, ResourceType, Val, types::Type,
};
use wasmtime::error::Context as _;
use wasmtime::{AsContextMut, StoreContextMut};

use crate::engine::ctx::SharedCtx;
use crate::engine::linked_call::{
    EphemeralLinkedCall, LinkedExportInvocation, new_ephemeral_store,
};
use crate::engine::value::carries_cross_store_handle;

#[cfg(feature = "host-component-plugins")]
pub(super) mod service;
mod values;
use values::{extract_callee_results, extract_params, inject_param_into_callee, inject_results};

/// Link-time target recipe for a call routed into a companion store.
pub(crate) struct CompanionTarget {
    pub(crate) callback_group: Option<Weak<CompanionGroup>>,
    pub(crate) call: Arc<EphemeralLinkedCall>,
    pub(crate) param_tys: Arc<[Type]>,
    pub(crate) result_tys: Arc<[Type]>,
}

/// Ownership of a [`CompanionGroup`] attached to a store's [`SharedCtx`].
pub(crate) enum CompanionGroupHandle {
    /// Owned by the root caller store; dropping it shuts down all companions.
    Owner(Arc<CompanionGroup>),
    /// Held by companion stores so nested companion-to-companion calls join the
    /// same group without forming an `Arc` cycle.
    Weak(Weak<CompanionGroup>),
}

/// Companion directory. Only active calls and exported handles own endpoints.
pub(crate) struct CompanionGroup {
    companions: tokio::sync::Mutex<HashMap<Arc<str>, Weak<CompanionEndpoint>>>,
    starts: tokio::sync::Mutex<HashMap<Arc<str>, Weak<tokio::sync::Mutex<()>>>>,
}

pub(super) struct CompanionEndpoint {
    tx: mpsc::UnboundedSender<CompanionCommand>,
    task: Option<AbortOnDropHandle<()>>,
    deployment: Weak<super::linked_call::ComponentMap>,
}

impl Drop for CompanionGroup {
    fn drop(&mut self) {
        for endpoint in self.companions.get_mut().values().filter_map(Weak::upgrade) {
            if let Some(task) = &endpoint.task {
                task.abort();
            }
        }
    }
}

impl CompanionGroup {
    pub(crate) fn new() -> Self {
        Self {
            companions: tokio::sync::Mutex::new(HashMap::new()),
            starts: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn get_or_start(
        self: &Arc<Self>,
        call: &EphemeralLinkedCall,
    ) -> wasmtime::Result<Arc<CompanionEndpoint>> {
        if let Some(endpoint) = self.existing(&call.active_component_id).await {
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
        if let Some(endpoint) = self.existing(&call.active_component_id).await {
            return Ok(endpoint);
        }
        let mut store = new_ephemeral_store(call)
            .await
            .map_err(|error| wasmtime::format_err!("companion store creation failed: {error:#}"))?;
        store.data_mut().companion_group = Some(CompanionGroupHandle::Weak(Arc::downgrade(self)));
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
        let mut companions = self.companions.lock().await;
        companions.retain(|_, endpoint| endpoint.strong_count() != 0);
        companions.insert(call.active_component_id.clone(), Arc::downgrade(&endpoint));
        Ok(endpoint)
    }

    async fn existing(&self, id: &str) -> Option<Arc<CompanionEndpoint>> {
        self.companions
            .lock()
            .await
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
    let value = values::extract_val(&mut store, &Val::Resource(any), ty)?;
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
        values::inject_param_into_callee(
            &mut store,
            &owner.id,
            &owner.resources,
            value,
            &mut Vec::new(),
            &mut Vec::new(),
        )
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
            let task = AbortOnDropHandle::new(tokio::spawn(async move {
                let owned_resources = Arc::new(Mutex::new(HashMap::new()));
                let next_resource_id = Arc::new(AtomicU64::new(1));
                store.data_mut().payload_owner = Some(PayloadOwner {
                    id: callee_id.clone(),
                    endpoint: owner.clone(),
                    resources: owned_resources.clone(),
                    sequence: next_resource_id.clone(),
                });
                let _ = store
                    .run_concurrent(async move |accessor| {
                        while let Some(command) = rx.recv().await {
                            match command {
                                CompanionCommand::Signature(index, reply) => {
                                    let signature = accessor.with(|mut access| {
                                        instance
                                            .get_func(&mut access, index)
                                            .map(|func| func.ty(&access))
                                    });
                                    let _ = reply.send(signature);
                                }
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
                                        let _ = accessor.spawn(async move |accessor| {
                                            let _owner = owner;
                                            resource.resource_drop_concurrent(accessor).await
                                        });
                                    }
                                }
                            }
                        }
                        Ok::<(), wasmtime::Error>(())
                    })
                    .await;
            }));
            Self {
                tx,
                task: Some(task),
                deployment,
            }
        })
    }

    /// A result producer keeps its store alive until consumption or cancellation.
    fn retain_until(self: &Arc<Self>, done: crate::engine::store::stream_pump::Done) {
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            let _owner = owner;
            let _ = done.await;
        });
    }
}

enum CompanionCommand {
    Signature(
        ComponentExportIndex,
        oneshot::Sender<Option<wasmtime::component::types::ComponentFunc>>,
    ),
    Call(CompanionCallCommand),
    DropResource {
        resource_id: u64,
        owner: Arc<CompanionEndpoint>,
    },
}

struct CompanionCallCommand {
    func_idx: ComponentExportIndex,
    import_name: Arc<str>,
    export_name: Arc<str>,
    args: Vec<CompanionVal>,
    result_tys: Arc<[Type]>,
    reply: oneshot::Sender<wasmtime::Result<Vec<CompanionVal>>>,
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
    state: Mutex<ResourceLifecycle>,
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
            state: Mutex::new(ResourceLifecycle {
                active_borrows: 0,
                owner_dropped: false,
                drop_sent: false,
            }),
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
        Ok(BorrowGuard(Arc::clone(self)))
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
struct BorrowGuard(Arc<CompanionResourceEntry>);

impl Drop for BorrowGuard {
    fn drop(&mut self) {
        let send_drop = {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active_borrows = state.active_borrows.saturating_sub(1);
            if state.active_borrows == 0 && state.owner_dropped && !state.drop_sent {
                state.drop_sent = true;
                true
            } else {
                false
            }
        };
        if send_drop {
            let _ = self.0.owner.tx.send(CompanionCommand::DropResource {
                resource_id: self.0.resource_id,
                owner: Arc::clone(&self.0.owner),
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

async fn argument_types(
    endpoint: &CompanionEndpoint,
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
) -> wasmtime::Result<Arc<[Type]>> {
    if !target
        .param_tys
        .iter()
        .any(super::value::resource_in_payload)
    {
        return Ok(target.param_tys.clone());
    }
    // A stream's nominal resource type must come from its receiving instance.
    let (tx, rx) = oneshot::channel();
    endpoint
        .tx
        .send(CompanionCommand::Signature(inv.func_idx, tx))
        .map_err(|_| wasmtime::format_err!("companion stopped before type lookup"))?;
    let signature = rx
        .await
        .context("companion stopped during type lookup")?
        .context("missing companion export")?;
    Ok(signature.params().map(|(_, ty)| ty).collect())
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
    let endpoint = group.get_or_start(&target.call).await?;
    let tys = argument_types(&endpoint, inv, target).await?;
    let args = extract_params(&mut store, params, &tys)?;
    let out = send_companion_call(&endpoint, inv, target, args).await?;
    inject_results(&mut store, out, results)
}

/// Invoke a companion-hosted export from an async (`func_new_concurrent`) host call.
pub(crate) async fn invoke_companion_async_export(
    accessor: &Accessor<SharedCtx>,
    params: &[Val],
    results: &mut [Val],
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
) -> wasmtime::Result<()> {
    let group = if let Some(group) = &target.callback_group {
        group.upgrade().context("callback workload has stopped")?
    } else {
        accessor
            .with(|mut access| access.data_mut().companion_group())
            .map_err(|e| wasmtime::format_err!("{e:#}"))?
    };
    let endpoint = group.get_or_start(&target.call).await?;
    let tys = argument_types(&endpoint, inv, target).await?;
    let args =
        accessor.with(|mut access| extract_params(&mut access.as_context_mut(), params, &tys))?;
    let out = send_companion_call(&endpoint, inv, target, args).await?;
    accessor.with(|mut access| inject_results(&mut access.as_context_mut(), out, results))
}

async fn send_companion_call(
    endpoint: &Arc<CompanionEndpoint>,
    inv: &LinkedExportInvocation,
    target: &CompanionTarget,
    args: Vec<CompanionVal>,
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
            func_idx: inv.func_idx,
            import_name: inv.import_name.clone(),
            export_name: inv.export_name.clone(),
            args,
            result_tys: Arc::clone(&target.result_tys),
            reply,
        }))
        .map_err(|_| {
            wasmtime::format_err!(
                "companion store for '{}' stopped before accepting {}.{}",
                inv.plugin_component_id,
                inv.import_name,
                inv.export_name
            )
        })?;
    let call_timeout = crate::timeouts::shared_store_call();
    let out = timeout(call_timeout, reply_rx)
        .await
        .map_err(|e| {
            wasmtime::format_err!(
                "companion call {}.{} timed out after {call_timeout:?}: {e}",
                inv.import_name,
                inv.export_name
            )
        })?
        .map_err(|_| {
            wasmtime::format_err!(
                "companion store for '{}' dropped before replying to {}.{}",
                inv.plugin_component_id,
                inv.import_name,
                inv.export_name
            )
        })??;
    trace!(
        name = %inv.import_name,
        fn_name = %inv.export_name,
        callee = %inv.plugin_component_id,
        "invoked companion export"
    );
    Ok(out)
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
        func_idx,
        import_name,
        export_name,
        args,
        result_tys,
        mut reply,
    } = cmd;

    let mut borrow_guards = Vec::new();
    let mut temp_entries = Vec::new();

    let prepared = accessor.with(|mut access| -> wasmtime::Result<_> {
        let func = instance.get_func(&mut access, func_idx).with_context(|| {
            format!("function not found for companion {import_name}.{export_name}")
        })?;
        let mut arg_vals = Vec::with_capacity(args.len());
        for arg in args {
            arg_vals.push(inject_param_into_callee(
                &mut access.as_context_mut(),
                callee_id,
                owned_resources,
                arg,
                &mut borrow_guards,
                &mut temp_entries,
            )?);
        }
        Ok((func, arg_vals))
    });

    let (func, arg_vals) = match prepared {
        Ok(pair) => pair,
        Err(e) => {
            cleanup_temp_entries(accessor, temp_entries);
            drop(borrow_guards);
            let _ = reply.send(Err(e));
            return Ok(());
        }
    };

    let mut results_buf = vec![Val::Bool(false); result_tys.len()];
    let call_timeout = crate::timeouts::shared_store_call();
    let mut cancelled = false;
    let call_res = tokio::select! {
        result = timeout(
            call_timeout,
            func.call_concurrent(accessor, &arg_vals, &mut results_buf),
        ) => match result {
            Ok(result) => result,
            Err(error) => Err(wasmtime::format_err!(
                "companion function call timed out after {call_timeout:?}: {error}"
            )),
        },
        () = reply.closed() => {
            cancelled = true;
            Err(wasmtime::format_err!("companion caller cancelled"))
        },
    };

    let guest_failure = call_res
        .as_ref()
        .err()
        .filter(|_| !cancelled)
        .map(|error| anyhow::anyhow!("{import_name}.{export_name}: {error:#}"));
    let extracted = accessor.with(|mut access| -> wasmtime::Result<Vec<CompanionVal>> {
        for temp in temp_entries {
            let _ = access.data_mut().table.delete(temp);
        }
        call_res?;
        extract_callee_results(
            &mut access.as_context_mut(),
            callee_id,
            owner,
            owned_resources,
            next_resource_id,
            results_buf,
            &result_tys,
        )
    });

    drop(borrow_guards);
    let _ = reply.send(extracted);
    guest_failure.map_or(Ok(()), Err)
}

fn cleanup_temp_entries(
    accessor: &Accessor<SharedCtx>,
    temp_entries: Vec<Resource<CompanionResource>>,
) {
    if temp_entries.is_empty() {
        return;
    }
    accessor.with(|mut access| {
        for temp in temp_entries {
            let _ = access.data_mut().table.delete(temp);
        }
    });
}

#[cfg(test)]
fn test_endpoint(tx: mpsc::UnboundedSender<CompanionCommand>) -> Arc<CompanionEndpoint> {
    Arc::new(CompanionEndpoint {
        tx,
        task: Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending()))),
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
            tx,
            task: Some(task),
            deployment: Weak::new(),
        });
        group
            .companions
            .lock()
            .await
            .insert(Arc::from("callee"), Arc::downgrade(&endpoint));
        drop(group);
        drop(root);
        timeout(std::time::Duration::from_secs(5), async {
            while released.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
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
