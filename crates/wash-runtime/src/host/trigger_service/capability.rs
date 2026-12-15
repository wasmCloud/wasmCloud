//! The [`Ingress::Capability`] path: cross-store capability calls a host
//! component plugin serves on its long-lived instance.
//!
//! [`Ingress::Capability`]: super::Ingress::Capability

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use wasmtime::AsContextMut;
use wasmtime::Store;
use wasmtime::component::types::Type;
use wasmtime::component::{Accessor, AccessorTask, ComponentExportIndex, Instance, Val};
use wasmtime::error::Context as _;

use super::InFlightGuard;
use crate::engine::ctx::{CallerIdentity, SharedCtx, WorkloadCaller};
use crate::engine::lent_reply::{LentReplies, LentReply, StoreEnd};
use crate::engine::store::relocate::{self, Relocated};
use crate::host::job_registry::{JobGuard, JobRegistry};
use crate::plugin::component_host::{ResolveFailed, SecretSourceResolve};
use crate::plugin::{SecretRequest, SecretSourceError, SecretValue};

/// One exported capability function the TriggerService should be ready to serve,
/// identified by its interface and function name (e.g. `acme:kv/store@0.1.0` /
/// `get`). Resolved to a [`ComponentExportIndex`] once the instance exists.
#[derive(Clone)]
pub struct CapabilityFunc {
    pub interface: Arc<str>,
    pub func: Arc<str>,
}

/// Work routed to a host component plugin's long-lived instance from a caller
/// store across the bridge.
#[non_exhaustive]
pub enum CapabilityJob {
    /// A capability function call (including resource methods, constructors, and
    /// statics — they are ordinary interface functions).
    Call(CapabilityCall),
    /// A `wasmcloud:host/secret-source` resolve the host makes on its own
    /// behalf.
    SecretSource(SecretSourceCall),
    /// Drop a proxied resource: the caller dropped its proxy, so the real
    /// resource in the plugin store is taken from the registry and destroyed.
    DropResource {
        proxy_id: u64,
        reply: tokio::sync::oneshot::Sender<wasmtime::Result<()>>,
    },
}

/// A single cross-store capability call. The host-side shim (installed on a
/// workload's linker) extracts the call's arguments in the caller store into
/// store-agnostic [`Relocated`] values, sends them here, and awaits the
/// [`Relocated`] results on `reply`. Handle-free values are copied;
/// `stream<T>`/`future<T>`/`resource` handles are relocated across the boundary
/// via [`relocate`].
pub struct CapabilityCall {
    /// Interface of the called function (matches a [`CapabilityFunc::interface`]).
    pub interface: Arc<str>,
    /// Function name within that interface (matches a [`CapabilityFunc::func`]).
    pub func: Arc<str>,
    /// Identity of the calling workload, set on the plugin store while the call
    /// runs so the plugin can partition state per caller.
    pub caller: CallerIdentity,
    /// Call arguments, extracted in the caller store, to be injected into the
    /// plugin store.
    pub args: Vec<Relocated>,
    /// Result types of the called function, used to extract the results in the
    /// plugin store before relocating them back to the caller.
    pub result_tys: Arc<[Type]>,
    /// Carries the call's relocated results (or a trap/routing error) back to
    /// the shim.
    pub reply: tokio::sync::oneshot::Sender<wasmtime::Result<Vec<Relocated>>>,
    /// The abandonment flag of the dispatched call enforcing this job's
    /// deadline (see [`crate::engine::abandon`]). The plugin store is
    /// `WarnThenTrap`, so an abandoned call here is logged at the grace and
    /// only traps the shared store at the escalation.
    pub abandoned: Arc<crate::engine::abandon::AbandonFlag>,
}

/// What a `secret-source` resolve answers: each key's value, or the plugin's
/// `source-error`.
pub type SecretSourceReply = Result<Vec<(String, SecretValue)>, SecretSourceError>;

/// A `secret-source` resolve, made through the typed `resolve` the incarnation
/// checked when it instantiated. Runs as [`CallerIdentity::Host`].
pub struct SecretSourceCall {
    pub request: SecretRequest,
    /// Carries the plugin's answer, or a trap or routing error, back to the
    /// host.
    pub reply: tokio::sync::oneshot::Sender<wasmtime::Result<SecretSourceReply>>,
    /// The abandonment flag of the dispatched call enforcing its deadline, as
    /// on [`CapabilityCall::abandoned`].
    pub abandoned: Arc<crate::engine::abandon::AbandonFlag>,
}

/// A `wasmcloud:host/workload-lifecycle` bind a fresh plugin incarnation must
/// complete before serving capability calls: the replay performed for every
/// workload still bound, so the incarnation's per-workload state exists before
/// any of those workloads' queued calls run.
pub struct LifecycleReplay {
    /// Instance name of the plugin's lifecycle export.
    pub interface: Arc<str>,
    /// The bind function's name within that interface.
    pub func: Arc<str>,
    /// The workload the bind concerns (its id, with no component id).
    pub caller: WorkloadCaller,
    /// Guest errors may quote revealed binding secrets.
    pub redact_errors: bool,
    /// The `workload-info` argument (handle-free).
    pub args: Vec<Relocated>,
    /// The bind function's result types.
    pub result_tys: Arc<[Type]>,
}

/// Interpret the reply of an `on-workload-bind` call (`result<_, string>`):
/// `Ok(())` when the guest accepted the bind, `Err(msg)` when it rejected it.
/// Any other reply shape is a contract violation surfaced as a `wasmtime`
/// error.
pub(crate) fn decode_bind_reply(results: &[Relocated]) -> wasmtime::Result<Result<(), String>> {
    match results {
        [Relocated::Val(Val::Result(Ok(_)))] => Ok(Ok(())),
        [Relocated::Val(Val::Result(Err(Some(payload))))] => match payload.as_ref() {
            Val::String(msg) => Ok(Err(msg.clone())),
            other => {
                wasmtime::bail!("on-workload-bind error payload is not a string: {other:?}")
            }
        },
        [Relocated::Val(Val::Result(Err(None)))] => Ok(Err(String::new())),
        other => wasmtime::bail!(
            "on-workload-bind returned an unexpected reply shape ({} values)",
            other.len()
        ),
    }
}

/// Hard ceiling on capability-call tasks in flight on one plugin instance at
/// once, counting re-entrant hops (each hop of an `A -> plugin -> ... -> A`
/// chain is a live task suspended awaiting the next). A call that would exceed
/// it is rejected with a trap rather than spawned.
///
/// This is the single concurrency backstop: it bounds both breadth (many
/// concurrent chains) and re-entrant depth (a runaway self-recursion consumes a
/// task per hop and hits the ceiling, surfacing a clear error instead of
/// exhausting memory). It is enforced with a non-blocking atomic counter — never
/// a blocking acquire — so a re-entrant call can never deadlock waiting on a slot
/// held by an ancestor that is itself waiting on the re-entrant call. Unlike a
/// per-store depth counter, an atomic count is exact under concurrent calls.
///
/// This is deliberately not a [`tokio::sync::Semaphore`]: the admission check
/// must REJECT over the ceiling rather than await a permit. A semaphore
/// `acquire().await` would let an ancestor hold a permit while suspended on a
/// re-entrant sub-call that can never acquire one — a self-deadlock. A
/// `try_acquire` semaphore would behave like this counter but carries a waiter
/// queue and fairness machinery we never use, so a plain atomic is lighter.
pub(super) const MAX_INFLIGHT_CAPABILITY_CALLS: usize = 512;

/// Admit one capability call under the in-flight ceiling and spawn it as a
/// concurrent task on the shared instance, or send the rejection/routing error
/// on the call's reply. Shared by the serve loop (channel-delivered calls) and
/// the lifecycle bind replay a fresh incarnation performs before serving.
///
/// Admission is a non-blocking reservation (fetch_add + compare): the caller
/// NEVER blocks, so a re-entrant call is always admitted while the store is
/// under the ceiling — no bounded-pool deadlock. A runaway self-recursion
/// consumes a slot per hop and is rejected at the cap.
pub(super) fn admit_and_spawn_call(
    accessor: &Accessor<SharedCtx>,
    instance: Instance,
    func_map: &BTreeMap<Arc<str>, BTreeMap<Arc<str>, ComponentExportIndex>>,
    registry: &Arc<JobRegistry>,
    in_flight: &Arc<AtomicUsize>,
    replies: &Arc<LentReplies>,
    call: CapabilityCall,
) {
    let guard = match admit(in_flight) {
        Ok(guard) => guard,
        Err(e) => {
            let _ = call.reply.send(Err(e));
            return;
        }
    };
    let Some(func_idx) = func_map
        .get(&*call.interface)
        .and_then(|fns| fns.get(&*call.func))
        .copied()
    else {
        let _ = call.reply.send(Err(wasmtime::format_err!(
            "plugin does not export {}/{}",
            call.interface,
            call.func
        )));
        return;
    };
    // Register the call as a cancellable job. The `JobGuard` moves into the
    // task and retires the job on completion or drop. The `Accessor::spawn`
    // handle is not retained: wasmtime cannot hard-cancel the guest subtask,
    // so cancellation is cooperative — `request-cancel` marks the job and the
    // guest unwinds itself.
    let job = registry.admit_scoped(call.caller.clone(), call.abandoned.delegation_token());
    let job_guard = JobGuard::new(Arc::clone(registry), job);
    let CapabilityCall {
        interface,
        func,
        caller,
        args,
        result_tys,
        reply,
        abandoned,
    } = call;
    if let Err(e) = accessor.spawn(CapabilityTask {
        instance,
        func_idx,
        interface,
        func,
        caller,
        args,
        result_tys,
        reply: replies.lend(reply, |end| Err(plugin_ended(end))),
        abandoned,
        in_flight: guard,
        job_guard,
    }) {
        tracing::error!(err = %e, "failed to spawn capability call task");
    }
}

/// What a caller hears when the plugin's store ends under its call. One store
/// serves every workload, and a trap may come from another workload's call, so
/// the cause stays in the host log rather than reaching each caller.
pub(super) fn plugin_ended(end: StoreEnd<'_>) -> wasmtime::Error {
    wasmtime::format_err!("{}", end.summarize("host component plugin"))
}

/// Whether starting a call on the plugin failed in the guest rather than on the
/// host. Starting lowers the arguments into guest memory through the plugin's
/// own allocator and enters the instance, so a trap there (the allocator
/// trapping, or an instance that can no longer be entered) means the plugin
/// may not serve again. Any other start error, such as an argument of the
/// wrong type, is about this call alone.
fn start_trapped(err: &wasmtime::Error) -> bool {
    err.downcast_ref::<wasmtime::Trap>().is_some()
}

/// Take one in-flight slot under [`MAX_INFLIGHT_CAPABILITY_CALLS`], without
/// blocking.
fn admit(in_flight: &Arc<AtomicUsize>) -> wasmtime::Result<InFlightGuard> {
    use std::sync::atomic::Ordering;
    if in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_INFLIGHT_CAPABILITY_CALLS {
        in_flight.fetch_sub(1, Ordering::SeqCst);
        wasmtime::bail!(
            "host component plugin is at its in-flight capability-call \
             ceiling ({MAX_INFLIGHT_CAPABILITY_CALLS}); a call cycle or \
             overload is likely"
        );
    }
    Ok(InFlightGuard::new(Arc::clone(in_flight)))
}

/// [`admit_and_spawn_call`] for a `secret-source` resolve, which the host makes
/// on its own behalf through the typed `resolve`.
pub(super) fn admit_and_spawn_secret_source(
    accessor: &Accessor<SharedCtx>,
    resolve: Option<SecretSourceResolve>,
    registry: &Arc<JobRegistry>,
    in_flight: &Arc<AtomicUsize>,
    replies: &Arc<LentReplies>,
    call: SecretSourceCall,
) {
    let Some(resolve) = resolve else {
        let _ = call.reply.send(Err(wasmtime::format_err!(
            "plugin does not export wasmcloud:host/secret-source"
        )));
        return;
    };
    let guard = match admit(in_flight) {
        Ok(guard) => guard,
        Err(e) => {
            let _ = call.reply.send(Err(e));
            return;
        }
    };
    let job = registry.admit(CallerIdentity::Host);
    let job_guard = JobGuard::new(Arc::clone(registry), job);
    let SecretSourceCall {
        request,
        reply,
        abandoned,
    } = call;
    if let Err(e) = accessor.spawn(SecretSourceTask {
        resolve,
        request,
        reply: replies.lend(reply, |end| Err(plugin_ended(end))),
        abandoned,
        _in_flight: guard,
        job_guard,
    }) {
        tracing::error!(err = %e, "failed to spawn secret-source call task");
    }
}

/// Serves one `secret-source` resolve on the shared plugin instance, as
/// [`CapabilityTask`] does a capability call.
struct SecretSourceTask {
    resolve: SecretSourceResolve,
    request: SecretRequest,
    reply: LentReply<wasmtime::Result<SecretSourceReply>>,
    abandoned: Arc<crate::engine::abandon::AbandonFlag>,
    _in_flight: InFlightGuard,
    job_guard: JobGuard,
}

impl AccessorTask<SharedCtx> for SecretSourceTask {
    async fn run(self, accessor: &Accessor<SharedCtx>) -> wasmtime::Result<()> {
        let SecretSourceTask {
            resolve,
            request,
            reply,
            abandoned,
            _in_flight,
            mut job_guard,
        } = self;
        match resolve
            .call(accessor, request, &mut job_guard, abandoned)
            .await
        {
            Ok(answer) => {
                reply.send(Ok(answer));
                Ok(())
            }
            // See [`start_trapped`]: a trap starting the resolve is answered
            // and faulted as a trap running it is, so the plugin is rebuilt
            // rather than failing every later resolve the same way.
            Err(ResolveFailed::Start(e)) if start_trapped(&e) => {
                reply.send(Err(plugin_ended(StoreEnd::Faulted(&e))));
                Err(e.context("secret-source resolve failed to start"))
            }
            Err(ResolveFailed::Start(e)) => {
                reply.send(Err(e));
                Ok(())
            }
            // The resolve may be any workload's, so its caller hears only that
            // the plugin faulted. The error faults the store, so the plugin is
            // rebuilt rather than left serving on an instance it may no longer
            // be able to enter.
            Err(ResolveFailed::Trapped(e)) => {
                reply.send(Err(plugin_ended(StoreEnd::Faulted(&e))));
                Err(e)
            }
        }
    }
}

/// Serves one cross-store capability call on the shared plugin instance: looks
/// up the resolved export, invokes it via the dynamic concurrent path
/// (`call_concurrent`, so calls interleave rather than taking the store
/// exclusively), and returns the results — or the trap — to the host-side shim.
///
/// A *routing* or host-side error is reported on that call's `reply` only and
/// leaves the store serving other calls. A *guest trap* (panic/unreachable/OOM,
/// or the plugin's allocator trapping as the call starts), however, poisons the
/// wasm store: the call faults the driver, and the
/// plugin is rebuilt under supervision (see [`crate::plugin::component_host`]).
/// Because the plugin is a host-scoped singleton, that restart drops every
/// tenant's in-memory state — the blast radius of the shared-singleton model.
pub(super) struct CapabilityTask {
    instance: Instance,
    func_idx: ComponentExportIndex,
    interface: Arc<str>,
    func: Arc<str>,
    caller: CallerIdentity,
    args: Vec<Relocated>,
    result_tys: Arc<[Type]>,
    reply: LentReply<wasmtime::Result<Vec<Relocated>>>,
    abandoned: Arc<crate::engine::abandon::AbandonFlag>,
    /// Releases this call's in-flight slot when the task completes (or is
    /// dropped, e.g. on cancellation).
    in_flight: InFlightGuard,
    /// Retires this call's registry job (and its task binding) when the call
    /// completes or the task is otherwise dropped (e.g. store teardown). Held
    /// across the `.await` so the retire runs however the task ends.
    job_guard: JobGuard,
}

/// Free every resource whose proxy a caller has dropped since the last flush,
/// using the top-level store access `resource_drop_async` requires (unavailable
/// inside `run_concurrent`). Runs each guest resource destructor.
pub(super) async fn flush_pending_resource_drops(store: &mut Store<SharedCtx>) {
    let pending = store
        .data_mut()
        .resource_registry
        .as_mut()
        .map(crate::engine::store::resource_bridge::ResourceRegistry::take_pending_drops)
        .unwrap_or_default();
    for real in pending {
        if let Err(e) = real.resource_drop_async(&mut *store).await {
            tracing::warn!(err = %e, "failed to drop a proxied resource");
        }
    }
}

/// Drop every resource the plugin still owns, on store teardown, so nothing
/// leaks when the plugin stops or restarts.
pub(super) async fn drain_plugin_resources(store: &mut Store<SharedCtx>) {
    let all = store
        .data_mut()
        .resource_registry
        .as_mut()
        .map(crate::engine::store::resource_bridge::ResourceRegistry::drain_all)
        .unwrap_or_default();
    for real in all {
        if let Err(e) = real.resource_drop_async(&mut *store).await {
            tracing::warn!(err = %e, "failed to drop a proxied resource on teardown");
        }
    }
}

impl AccessorTask<SharedCtx> for CapabilityTask {
    async fn run(self, accessor: &Accessor<SharedCtx>) -> wasmtime::Result<()> {
        let CapabilityTask {
            instance,
            func_idx,
            interface,
            func,
            caller,
            args,
            result_tys,
            reply,
            abandoned,
            in_flight: _in_flight,
            mut job_guard,
        } = self;

        // The epoch deadline measures this call's own execution, so re-arm it
        // here. `watch_until_abandoned` below owns the registration.
        let calls = accessor.with(|mut access| {
            crate::engine::abandon::rearm_for_call(&mut access);
            Arc::clone(&access.get().abandoned)
        });

        // Look up the export and inject the relocated arguments — in one discrete
        // sync block, never holding the borrow across the await below.
        let prepared = accessor.with(|mut access| -> wasmtime::Result<_> {
            let func_handle = instance
                .get_func(&mut access, func_idx)
                .with_context(|| format!("capability function {interface}/{func} not found"))?;
            let mut arg_vals = Vec::with_capacity(args.len());
            for arg in args {
                arg_vals.push(relocate::inject(access.as_context_mut(), arg)?);
            }
            Ok((func_handle, arg_vals))
        });
        let (func_handle, arg_vals) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                reply.send(Err(e));
                return Ok(());
            }
        };

        // Start the call so we can read the guest task it runs under, then bind
        // that task to this job (recording the caller). The identity and cancel
        // imports resolve the caller/job by walking their async call stack back to
        // this root task. The binding lives in the `JobGuard`, so it is retired
        // when the call completes or the task is dropped, without store access.
        let mut results = vec![Val::Bool(false); result_tys.len()];
        let started = accessor.with(|mut access| -> wasmtime::Result<_> {
            let call = func_handle.start_call_concurrent(
                access.as_context_mut(),
                &arg_vals,
                &mut results,
            )?;
            let task_id = call.task();
            Ok((call, task_id))
        });
        let (call, task_id) = match started {
            Ok(started) => started,
            // See [`start_trapped`]: the plugin is rebuilt rather than failing
            // every later call the same way.
            Err(e) if start_trapped(&e) => {
                reply.send(Err(plugin_ended(StoreEnd::Faulted(&e))));
                return Err(e.context(format!(
                    "capability call {interface}/{func} failed to start"
                )));
            }
            Err(e) => {
                reply.send(Err(e));
                return Ok(());
            }
        };
        job_guard.set_task(task_id, caller);
        // Runs to completion however long it takes, because callers here need
        // the result even after giving up. A `wasmcloud:host/workload-lifecycle`
        // bind is uncancellable, and an over-budget one has its deploy failed
        // while the host defers a rollback unbind until the hook completes, so
        // ending the wait early would strand whatever it provisions
        // (`test_bind_timeout_defers_rollback_unbind`). This bounds only how
        // long the call stays visible to the epoch callback, whose trap would
        // take the singleton every tenant shares.
        let call_result = crate::engine::abandon::watch_until_abandoned(
            &calls,
            abandoned,
            func_handle.finish_call_concurrent(accessor, call),
        )
        .await;
        if let Err(e) = call_result {
            reply.send(Err(
                e.context(format!("capability call {interface}/{func} trapped"))
            ));
            return Ok(());
        }

        // Extract the results in the plugin store. Any result `stream`/`future`
        // pumps keep running under this persistent store's `run_concurrent`, so
        // their drain signals (`dones`) are dropped here rather than awaited.
        let extracted = accessor.with(|mut access| -> wasmtime::Result<Vec<Relocated>> {
            let mut dones = Vec::new();
            let mut out = Vec::with_capacity(results.len());
            for (val, ty) in results.iter().zip(result_tys.iter()) {
                out.push(relocate::extract(
                    access.as_context_mut(),
                    val,
                    ty,
                    &mut dones,
                )?);
            }
            Ok(out)
        });
        reply.send(extracted);
        Ok(())
    }
}
