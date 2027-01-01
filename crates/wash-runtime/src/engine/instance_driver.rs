//! A warm instance that serves several calls at once.
//!
//! A pooled instance is otherwise checked out for one call at a time: the
//! caller takes it from the pool, owns its store for the call, and returns it
//! afterwards. A call the warm set cannot take is still served — from a store
//! of its own — so what reuse loses there is not throughput but everything the
//! warm instance had already built: its connection pool, its authenticated
//! session, whatever it set up on first use. A guest that spends its call
//! awaiting I/O is exactly the guest with that kind of state, so a pool has to
//! be sized to peak *concurrency* to keep any of it, rather than to peak work.
//!
//! A driver removes that. An inbound HTTP request, an inbound message, a call
//! from another component in the workload and a plugin's delivery are all
//! [`InstanceJob`]s, so a component reached several ways shares one warm set
//! rather than keeping one per trigger. It owns its store for good and runs one
//! long-lived [`wasmtime::Store::run_concurrent`], taking calls off a channel
//! and [`Accessor::spawn`]ing each as a concurrent task on the same instance.
//! That is what the host already does for a service (see
//! [`crate::host::trigger_service`]) — this is the same driver, one per warm
//! instance rather than one per workload, with admission control in front.
//!
//! Two limits bound it:
//!
//!  * `max_concurrency` caps the calls one instance has in flight. It defaults
//!    to one, so a component that only asked for `pool_size` behaves exactly as
//!    it did before. Raising it is safe only for a guest that *yields* while it
//!    waits; a guest driving its own executor (anything calling `block_on`)
//!    would have a second call try to enter that executor from inside itself.
//!  * `max_invocations` stops the driver admitting once it has served that
//!    many, after which it drains and its store drops. A call that times out
//!    or fails in the host mid-call retires the instance the same way: the
//!    guest work cannot be cancelled from the host, so draining and dropping
//!    the store is what ends it. So does the pool's idle sweep, through
//!    [`InstanceDriver::retire`], when the component's traffic no longer
//!    needs this many instances.
//!
//! A retired instance ends its own run loop as soon as its last call finishes,
//! rather than waiting for the pool to notice. That matters for the timed-out
//! call: dropping the store is what ends the guest work it left running, so it
//! must not wait on traffic that may never come.
//!
//! The cost of sharing an instance is that a guest trap takes the whole store
//! with it, so every call in flight on that instance fails rather than just
//! one. That is bounded by `max_concurrency`, and by `1/pool_size` of the pool.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use wasmtime::component::{Accessor, ComponentExportIndex, Instance, Val};
use wasmtime::error::Context as _;
use wasmtime_wasi_http::p3::bindings::Service;

use crate::engine::ctx::SharedCtx;
use crate::engine::dispatch::{GuestJob, GuestTask, Placement};
use crate::engine::instance_pool::ComponentInstance;
use crate::engine::lent_reply::{LentReplies, LentReply, StoreEnd};
use crate::host::http::ServiceHttpJob;
use crate::host::trigger_service::{HttpTask, delivery_ended, request_ended};

/// A plain-value call from another component in the workload, routed to this
/// one's instance, and where its answer goes.
pub(crate) struct LinkedJob {
    pub(crate) call: LinkedCall,
    pub(crate) reply: tokio::sync::oneshot::Sender<wasmtime::Result<Vec<Val>>>,
}

/// A linked call. Handle-free by construction (that is what puts it on this
/// path), so its arguments and results cross a channel as plain data.
pub(crate) struct LinkedCall {
    pub(crate) func_idx: ComponentExportIndex,
    pub(crate) params: Vec<Val>,
    pub(crate) results_len: usize,
    pub(crate) import_name: Arc<str>,
    pub(crate) export_name: Arc<str>,
    /// The abandonment flag of the dispatched call enforcing this job's
    /// deadline (see [`crate::engine::abandon`]).
    pub(crate) abandoned: Arc<crate::engine::abandon::AbandonFlag>,
    /// What this call is measured under, built where the link is prepared —
    /// the manifest identity a linked call needs is not reachable from here.
    pub(crate) attributes: Arc<[opentelemetry::KeyValue]>,
}

/// Work an instance can be given. Every shape runs as a concurrent task on the
/// same instance, so a component reached several ways shares one warm set
/// rather than keeping one per way in.
pub(crate) enum InstanceJob {
    /// An inbound HTTP request (`wasi:http/handler@0.3`). Boxed to keep the
    /// variants a similar size; a declined job carries the whole request back.
    Http(Box<ServiceHttpJob>),
    /// A call from another component in the workload.
    Linked(Box<LinkedJob>),
    /// An inbound message (`wasmcloud:messaging/handler@0.3.0`), delivered by
    /// whichever messaging backend the workload bound.
    ///
    /// Only the async `@0.3.0` handler reaches here. Its call takes an
    /// [`Accessor`], so deliveries overlap on one instance up to
    /// `max_concurrency`; the sync `@0.2.0` export holds `&mut Store` for the
    /// length of its call and keeps its per-message store.
    Messaging(Box<crate::host::trigger_service::MessagingJob>),
    /// A call a host plugin dispatched into this component (see
    /// [`crate::engine::dispatch`]).
    ///
    /// The engine routes it like any other job and never looks inside: the
    /// plugin keeps its own payload and makes its own typed call. That is what
    /// lets a delivery carry, say, a NATS message's bytes rather than the one
    /// 48-byte [`Val`] per byte a store-independent lowering would cost.
    ///
    /// Boxed like the others, though it is only a handful of pointers: the
    /// job is what a driver's channel holds, and tokio allocates a channel's
    /// first block of slots up front, so every warm instance pays for 32 jobs
    /// of the largest variant's size whether it ever takes one or not.
    Guest(Box<GuestJob>),
}

impl InstanceJob {
    /// Answer this job, which never ran, with what ended its instance.
    fn fail(self, end: StoreEnd<'_>) {
        match self {
            InstanceJob::Http(job) => {
                let _ = job.resp_tx.send(Err(request_ended(POOLED, end)));
            }
            InstanceJob::Linked(job) => {
                let _ = job
                    .reply
                    .send(Err(wasmtime::format_err!("{}", end.describe(POOLED))));
            }
            InstanceJob::Messaging(job) => {
                let _ = job.result_tx.send(Err(delivery_ended(POOLED, end)));
            }
            InstanceJob::Guest(job) => job.refuse(anyhow::anyhow!(end.describe(POOLED))),
        }
    }
}

/// Times one guest invocation, and records it when dropped.
///
/// Wall clock, which is what a caller waited and what a latency dashboard is
/// asking for. It is exact per call, unlike a delta of the store-wide execution
/// counter, which is only this call's when no other call shared the store —
/// see [`crate::engine::abandon::GuestExecution`], which answers the separate
/// question of how much CPU a workload burned.
///
/// Recording on drop is what makes it cover a call that ends by trapping or
/// timing out — the two an operator most wants, and the two an early return
/// would otherwise skip. `error` names what went wrong for the ones that can
/// say; a call that ends without setting it is recorded as a success.
///
/// Costs nothing on a host that is not metering: the meter is looked up once at
/// the start, and finding none skips the clock as well as the record.
pub(crate) struct InvocationSample {
    /// Both `None` when nothing is measuring this store, which is what a host
    /// metering nothing gives every call on it.
    meter: Option<crate::observability::InvocationMeter>,
    started: Option<std::time::Instant>,
    attributes: Arc<[opentelemetry::KeyValue]>,
    error: Option<&'static str>,
}

impl InvocationSample {
    /// Measure one call on a store, through the meter of the host that built
    /// it. `executed` is the store's own — taken from a process-wide meter
    /// instead, a host metering nothing would record into whichever host in the
    /// process published itself first.
    pub(crate) fn start(
        executed: &crate::engine::abandon::GuestExecution,
        attributes: Arc<[opentelemetry::KeyValue]>,
    ) -> Self {
        // A stamp is only ever set with a recording meter, so its presence is
        // the whole test.
        let meter = executed.metering().map(|m| m.invocation().clone());
        Self {
            started: meter.as_ref().map(|_| std::time::Instant::now()),
            meter,
            attributes,
            error: None,
        }
    }

    /// Mark what went wrong, for a call site that knows. The value is a short
    /// bounded name — `trap`, `timeout` — never anything a caller supplies.
    pub(crate) fn failed(&mut self, error: &'static str) {
        self.error = Some(error);
    }
}

impl Drop for InvocationSample {
    fn drop(&mut self) {
        let (Some(started), Some(meter)) = (self.started, self.meter.as_ref()) else {
            return;
        };
        meter.record(&self.attributes, started.elapsed(), self.error);
    }
}

/// What an instance's driver handle and the calls running on it share: how many
/// calls are in flight, whether the instance still admits any, and the signal
/// that ends its run loop once a retired instance has drained.
struct DriverState {
    in_flight: AtomicUsize,
    /// Calls spawned onto the store and not yet finished. Unlike `in_flight`,
    /// this leaves out calls admitted but still queued or reserved, which
    /// never reach the store.
    on_store: AtomicUsize,
    /// Set once this instance must take no more calls — its invocation budget
    /// is spent, or a call ended leaving guest state indeterminate.
    retired: AtomicBool,
    /// Signalled when a retired instance's last call finishes, so its run loop
    /// stops there and then. Dropping the store is what ends guest work a
    /// timed-out call left running, and waiting for the pool's next dispatch
    /// would leave that running for as long as traffic stayed away.
    drained: tokio::sync::Notify,
    /// Set by a call whose own task returned the error that faults the store.
    /// Its slot is gone by the time the driver sees the fault, so `on_store`
    /// no longer counts it.
    faulted_by_call: AtomicBool,
}

impl DriverState {
    /// Stop admitting, and end the run loop if there is nothing left to drain.
    fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        // The last call may already have finished, in which case no guard is
        // left to signal on the way out.
        if self.in_flight.load(Ordering::SeqCst) == 0 {
            self.drained.notify_one();
        }
    }
}

/// A pooled call's tether to its instance: holds the call's in-flight slot for
/// as long as the task lives, and can retire the instance when the call ends
/// in a way that leaves guest state indeterminate.
pub(crate) struct PoolSlot {
    state: Arc<DriverState>,
    /// Frees this call's slot when the slot is dropped, however the task ends.
    _in_flight: InFlightGuard,
}

impl PoolSlot {
    fn new(state: &Arc<DriverState>, guard: InFlightGuard) -> Self {
        state.on_store.fetch_add(1, Ordering::SeqCst);
        Self {
            state: Arc::clone(state),
            _in_flight: guard,
        }
    }

    /// Stops admissions and drops the store after active calls drain.
    ///
    /// Wasmtime cannot cancel one `call_concurrent` task, so a wedged task
    /// requires retiring its instance (bytecodealliance/wasmtime#11833).
    pub(crate) fn retire_instance(&self) {
        self.state.retire();
    }

    /// Record that this call's task is about to return the error that faults
    /// the store. Its slot drops before the driver sees the fault, so without
    /// this the driver would count one call fewer on the store and could hand
    /// the fault (an exit, say) to another call as its own.
    pub(crate) fn note_store_fault(&self) {
        self.state.faulted_by_call.store(true, Ordering::SeqCst);
    }
}

impl Drop for PoolSlot {
    fn drop(&mut self) {
        self.state.on_store.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a linked call hears when its pooled instance ends under it.
///
/// A fault is the store's, shared by every call in flight, so the reply
/// carries it as text. The exception is a guest leaving through
/// `wasi:cli/exit`: its status is kept as a typed [`wasmtime_wasi::I32Exit`],
/// so a linked `wasi:cli/run` caller can still read the exit as the run's
/// answer rather than fault its own store on it (see
/// `linked_call::contain_cli_run_exit`).
fn linked_ended(end: StoreEnd<'_>) -> wasmtime::Result<Vec<Val>> {
    let exit = match end {
        StoreEnd::Faulted(err) => err
            .chain()
            .find_map(|e| e.downcast_ref::<wasmtime_wasi::I32Exit>()),
        StoreEnd::Stopped => None,
    };
    match exit {
        Some(exit) => Err(wasmtime_wasi::I32Exit(exit.0).into()),
        None => Err(wasmtime::format_err!("{}", end.describe(POOLED))),
    }
}

/// What a call on a pooled instance names when the instance ends under it.
const POOLED: &str = "pooled instance";

/// Serves one linked call on a shared instance. Uses `call_concurrent`, so
/// calls interleave rather than taking the store in turn.
struct LinkedTask {
    instance: Instance,
    call: LinkedCall,
    reply: LentReply<wasmtime::Result<Vec<Val>>>,
    slot: PoolSlot,
}

impl LinkedTask {
    async fn run(self, accessor: &Accessor<SharedCtx>) -> wasmtime::Result<()> {
        let LinkedTask {
            instance,
            call:
                LinkedCall {
                    func_idx,
                    params,
                    results_len,
                    import_name,
                    export_name,
                    abandoned,
                    attributes,
                },
            reply,
            slot,
        } = self;

        // The epoch deadline measures this call's own execution, so re-arm it
        // here. `watch_until_abandoned` below owns the registration.
        let (calls, executed) = accessor.with(|mut access| {
            crate::engine::abandon::rearm_for_call(&mut access);
            (
                Arc::clone(&access.get().abandoned),
                Arc::clone(&access.get().executed),
            )
        });
        let func = accessor.with(|mut access| {
            instance
                .get_func(&mut access, func_idx)
                .with_context(|| format!("function not found for {import_name}.{export_name}"))
        });
        let func = match func {
            Ok(func) => func,
            Err(e) => {
                reply.send(Err(e));
                return Ok(());
            }
        };
        let _sample = InvocationSample::start(&executed, attributes);

        let mut results = vec![Val::Bool(false); results_len];
        let call_timeout = crate::timeouts::ephemeral_call();
        // This bound ends the caller's wait. Keeping a slow guest out of the
        // epoch callback's reach is `watch_until_abandoned`'s job.
        let outcome = match tokio::time::timeout(
            call_timeout,
            crate::engine::abandon::watch_until_abandoned(
                &calls,
                abandoned,
                func.call_concurrent(accessor, &params, &mut results),
            ),
        )
        .await
        {
            Ok(Ok(())) => Ok(results),
            // A host error mid-call leaves the guest in an indeterminate
            // state; a trap will also fault the whole driver, but retiring
            // here covers the errors that do not.
            Ok(Err(e)) => {
                tracing::warn!(
                    err = ?e,
                    %import_name,
                    %export_name,
                    "pooled call failed in the host; retiring the instance"
                );
                slot.retire_instance();
                Err(e)
            }
            // A guest subtask cannot be cancelled from the host, so the timed
            // out work is still running on this store. Retiring the instance
            // is what ends it: the driver stops admitting, drains, ends its
            // run loop, and the store's teardown takes the stalled work with
            // it.
            Err(e) => {
                tracing::warn!(
                    %import_name,
                    %export_name,
                    timeout = ?call_timeout,
                    "pooled call timed out; retiring the instance to end the stalled guest work"
                );
                slot.retire_instance();
                Err(wasmtime::format_err!(
                    "function call timed out after {call_timeout:?}: {e}"
                ))
            }
        };
        // The caller may have gone; its call still ran to completion, because
        // a guest subtask cannot be cancelled from the host.
        reply.send(outcome);
        Ok(())
    }
}

/// Releases an instance's in-flight slot when the call it admitted ends,
/// however it ends. Held by the task, so a cancelled or trapped call frees its
/// slot just as a completed one does.
pub(crate) struct InFlightGuard(Arc<DriverState>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // `fetch_sub` returns the previous count, so `1` means this was the
        // last call in flight. A retired instance is finished at that point.
        if self.0.in_flight.fetch_sub(1, Ordering::SeqCst) == 1
            && self.0.retired.load(Ordering::SeqCst)
        {
            self.0.drained.notify_one();
        }
    }
}

/// One warm instance, plus the channel its calls arrive on.
pub(crate) struct InstanceDriver {
    tx: tokio::sync::mpsc::Sender<(InstanceJob, InFlightGuard)>,
    state: Arc<DriverState>,
    /// Calls admitted so far, against `max_invocations`.
    admitted: AtomicUsize,
    max_concurrency: usize,
    max_invocations: Option<usize>,
    /// The triggered work this instance can take, so admission never gives it
    /// a job it could only fail.
    accepts: Accepts,
}

/// The typed handler views bound over one instance, built once when its driver
/// starts and reused by every call on it.
///
/// Each is both the probe and the binding: `Service::new` and
/// `AsyncMessaging::new` type-check their export against the live instance and
/// hand back the view. A component reached only by linked calls has neither,
/// which is not an error — it just cannot be given triggered work.
///
/// A set rather than a flag per trigger: the next host-invoked export is a
/// field and a match arm, not a third bool and a third special case in
/// admission.
struct BoundExports {
    http: Option<Arc<Service>>,
    messaging: Option<Arc<crate::host::trigger_service::AsyncMessaging>>,
}

/// Which job kinds an instance will accept — the presence half of
/// [`BoundExports`], split off so admission can answer without the views (and
/// so a test can build one without a store).
#[derive(Clone, Copy)]
struct Accepts {
    http: bool,
    messaging: bool,
}

impl BoundExports {
    fn bind(store: &mut wasmtime::Store<SharedCtx>, instance: &Instance) -> Self {
        Self {
            http: Service::new(&mut *store, instance).ok().map(Arc::new),
            messaging: crate::host::trigger_service::AsyncMessaging::new(&mut *store, instance)
                .ok()
                .map(Arc::new),
        }
    }

    fn accepts(&self) -> Accepts {
        Accepts {
            http: self.http.is_some(),
            messaging: self.messaging.is_some(),
        }
    }
}

impl Accepts {
    /// Whether this instance can be given `job` at all.
    ///
    /// A linked call names the export index it resolved against this very
    /// component, and a dispatched call binds its own view when it runs, so
    /// neither is gated here.
    fn takes(self, job: &InstanceJob) -> bool {
        match job {
            InstanceJob::Http(_) => self.http,
            InstanceJob::Messaging(_) => self.messaging,
            InstanceJob::Linked(_) | InstanceJob::Guest(_) => true,
        }
    }
}

impl InstanceDriver {
    /// Build an instantiated store's driver and start it, to serve `job`
    /// first. The caller instantiates, so a component that fails to do so
    /// reports that failure where it can still be returned to whoever asked
    /// for the call.
    ///
    /// An instance that does not export what `job` needs comes straight back
    /// instead: parking it would leave a warm instance that could only ever
    /// refuse this kind of call, and every later one of the kind would spawn
    /// another beside it.
    pub(crate) fn spawn(
        instance: ComponentInstance,
        job: &InstanceJob,
        max_concurrency: usize,
        max_invocations: Option<usize>,
    ) -> Result<Self, ComponentInstance> {
        let ComponentInstance {
            mut store,
            instance,
        } = instance;

        // Built before the run loop so admission knows what this instance can
        // take at all, rather than accepting work it could only drop. The views
        // move into the run loop; admission keeps only their presence.
        let bound = BoundExports::bind(&mut store, &instance);
        let accepts = bound.accepts();
        if !accepts.takes(job) {
            return Err(ComponentInstance { store, instance });
        }
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<(InstanceJob, InFlightGuard)>(max_concurrency.max(1));
        let state = Arc::new(DriverState {
            in_flight: AtomicUsize::new(0),
            on_store: AtomicUsize::new(0),
            retired: AtomicBool::new(false),
            drained: tokio::sync::Notify::new(),
            faulted_by_call: AtomicBool::new(false),
        });
        let task_state = Arc::clone(&state);
        let replies = Arc::new(LentReplies::default());

        tokio::spawn(async move {
            // One `run_concurrent` for the life of the instance. Each call is
            // spawned onto it, so calls overlap instead of taking the store in
            // turn. It returns when the channel closes (the pool dropped the
            // handle), when a retired instance has drained, or when the guest
            // traps.
            let outcome = store
                .run_concurrent(async |accessor| {
                    loop {
                        let (job, guard) = tokio::select! {
                            received = rx.recv() => match received {
                                Some(received) => received,
                                None => break,
                            },
                            // Retired and drained: stopping here drops the
                            // store, which is what ends guest work a
                            // timed-out call left running. The signal can be
                            // stale: `retire` from the idle sweep can store a
                            // permit just before a racing dispatcher admits a
                            // call, so stop only if nothing is in flight now.
                            _ = task_state.drained.notified() => {
                                if task_state.in_flight.load(Ordering::SeqCst) == 0 {
                                    break;
                                }
                                continue;
                            }
                        };
                        // One slot for whichever arm runs: it holds this call's
                        // in-flight guard, so it is moved exactly once and the
                        // arm that declines a job drops it right here.
                        let slot = PoolSlot::new(&task_state, guard);
                        let spawned = match job {
                            InstanceJob::Http(job) => {
                                let ServiceHttpJob {
                                    req,
                                    resp_tx,
                                    abandoned,
                                } = *job;
                                let Some(service) = bound.http.as_ref().map(Arc::clone) else {
                                    // Admission declines HTTP for an instance
                                    // without the export, so this is not
                                    // normally reachable; answer the request
                                    // rather than dropping it if it ever is.
                                    let _ = resp_tx.send(Err(anyhow::anyhow!(
                                        "pooled instance does not export wasi:http/handler"
                                    )));
                                    continue;
                                };
                                let task = HttpTask {
                                    service,
                                    req,
                                    resp_tx: replies
                                        .lend(resp_tx, |end| Err(request_ended(POOLED, end))),
                                    abandoned,
                                    pool_slot: Some(slot),
                                };
                                accessor.spawn(async move |accessor| task.run(accessor).await)
                            }
                            InstanceJob::Messaging(job) => {
                                let crate::host::trigger_service::MessagingJob {
                                    msg,
                                    result_tx,
                                    abandoned,
                                    attributes,
                                } = *job;
                                let Some(handler) = bound.messaging.as_ref().map(Arc::clone) else {
                                    // As with HTTP: admission declines this for
                                    // an instance without the export, so report
                                    // it rather than dropping the delivery if
                                    // it is ever reached.
                                    let _ =
                                        result_tx.send(Err("pooled instance does not export the \
                                         @0.3.0 messaging handler"
                                            .into()));
                                    continue;
                                };
                                let task = crate::host::trigger_service::MessagingTask {
                                    handler,
                                    msg,
                                    result_tx: replies
                                        .lend(result_tx, |end| Err(delivery_ended(POOLED, end))),
                                    abandoned,
                                    attributes,
                                    pool_slot: Some(slot),
                                };
                                accessor.spawn(async move |accessor| task.run(accessor).await)
                            }
                            InstanceJob::Linked(job) => {
                                let LinkedJob { call, reply } = *job;
                                let task = LinkedTask {
                                    instance,
                                    call,
                                    reply: replies.lend(reply, linked_ended),
                                    slot,
                                };
                                accessor.spawn(async move |accessor| task.run(accessor).await)
                            }
                            InstanceJob::Guest(job) => {
                                let task = GuestTask::new(
                                    instance,
                                    *job,
                                    Placement::Pooled(slot),
                                    &replies,
                                    POOLED,
                                );
                                accessor.spawn(async move |accessor| task.run(accessor).await)
                            }
                        };
                        if let Err(e) = spawned {
                            tracing::error!(err = %e, "failed to spawn pooled invocation task");
                        }
                    }
                })
                .await;
            // Gone before any caller hears of a fault, so a call made on
            // hearing it is not admitted here.
            rx.close();
            match outcome {
                // The pool dropped the handle, or a retired instance drained.
                // Either can leave calls on the store, whose replies would
                // drop with it, or admitted calls still in the channel.
                Ok(()) => {
                    replies.end(StoreEnd::Stopped);
                    drop(store);
                    // Sends reserved before close can still arrive.
                    while let Some((job, _guard)) = rx.recv().await {
                        job.fail(StoreEnd::Stopped);
                    }
                }
                Err(e) => {
                    task_state.retire();
                    // Count only the calls running on this store. Sends
                    // reserved before close never reach it, and waiting for
                    // them first would hold every caller's answer hostage to
                    // whoever holds a permit.
                    // A call whose task returned the fault itself has already
                    // answered its reply and released its slot, so the store
                    // held it alone only if no other call is left on it, and
                    // no reply still lent is the faulting call's own.
                    let on_store = task_state.on_store.load(Ordering::SeqCst);
                    let faulted_by_call = task_state.faulted_by_call.load(Ordering::SeqCst);
                    let sole_call = if faulted_by_call {
                        on_store == 0
                    } else {
                        on_store == 1
                    };
                    let sole_in_flight = sole_call && !faulted_by_call;
                    let clean_sole_exit = sole_call
                        && e.chain()
                            .find_map(|cause| cause.downcast_ref::<wasmtime_wasi::I32Exit>())
                            .is_some_and(|exit| exit.0 == 0);
                    if clean_sole_exit {
                        tracing::debug!(
                            err = %format_args!("{e:#}"),
                            "pooled instance exited cleanly"
                        );
                    } else {
                        // The store is poisoned: every call in flight on this
                        // instance died with it, and is answered with the
                        // fault. The pool reaps the handle and the next call
                        // starts a fresh instance.
                        tracing::error!(
                            err = %format_args!("{e:#}"),
                            "pooled instance faulted; its in-flight calls failed"
                        );
                    }
                    crate::engine::trap_remediation::note_guest_fault(store.data(), &e);
                    replies.fault(&e, sole_in_flight);
                    drop(store);
                    // Sends reserved before close can still arrive.
                    while let Some((job, _guard)) = rx.recv().await {
                        job.fail(StoreEnd::Faulted(&e));
                    }
                }
            }
        });

        Ok(Self {
            tx,
            state,
            admitted: AtomicUsize::new(0),
            max_concurrency,
            max_invocations,
            accepts,
        })
    }

    /// Calls in flight on this instance right now.
    pub(crate) fn in_flight(&self) -> usize {
        self.state.in_flight.load(Ordering::SeqCst)
    }

    /// Whether this instance has served its last call and is only draining.
    pub(crate) fn is_retired(&self) -> bool {
        self.state.retired.load(Ordering::SeqCst)
    }

    /// Stop this instance admitting calls, from outside the calls running on
    /// it: it drains what it already took, ends its run loop and drops its
    /// store. What the pool's idle sweep uses to give back an instance the
    /// component's traffic stopped needing (see
    /// [`crate::engine::instance_pool::InstancePool::sweep`]).
    pub(crate) fn retire(&self) {
        self.state.retire();
    }

    /// Whether the driver's task has gone (the guest trapped, or the instance
    /// retired and drained), in which case the handle is dead and should be
    /// reaped.
    pub(crate) fn is_gone(&self) -> bool {
        self.tx.is_closed()
    }

    /// Claim a slot on this instance, or `None` when it is full, retired or
    /// gone. A plain compare-and-swap rather than a semaphore: admission has to
    /// be non-blocking so a saturated instance falls through to the next one
    /// instead of making the caller wait.
    pub(crate) fn try_admit(&self) -> Option<InFlightGuard> {
        if self.is_retired() || self.is_gone() {
            return None;
        }
        let claimed = self
            .state
            .in_flight
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max_concurrency).then_some(n + 1)
            })
            .is_ok();
        if !claimed {
            return None;
        }
        let guard = InFlightGuard(Arc::clone(&self.state));

        // Count the call against this instance's budget. Admission past the
        // limit is refused, not just noted: racing callers can all get here
        // before any of them marks the instance retired, and `try_update`
        // is what keeps the budget exact under that race. The instance then
        // drains what it admitted rather than being dropped mid-call the way
        // a checked-out store could be.
        if let Some(limit) = self.max_invocations {
            match self
                .admitted
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    (n < limit).then_some(n + 1)
                }) {
                Ok(previous) => {
                    if previous + 1 >= limit {
                        self.state.retire();
                    }
                }
                // Budget already spent by racing admissions. Dropping the
                // guard frees the slot this call claimed.
                Err(_) => {
                    self.state.retire();
                    return None;
                }
            }
        }
        Some(guard)
    }

    /// A driver with no store behind it, for exercising admission alone. The
    /// receiver stands in for the run loop: kept alive so the channel is open,
    /// never drained.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn stub(
        max_concurrency: usize,
        max_invocations: Option<usize>,
    ) -> (
        Self,
        tokio::sync::mpsc::Receiver<(InstanceJob, InFlightGuard)>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(max_concurrency.max(1));
        (
            Self {
                tx,
                state: Arc::new(DriverState {
                    in_flight: AtomicUsize::new(0),
                    on_store: AtomicUsize::new(0),
                    retired: AtomicBool::new(false),
                    drained: tokio::sync::Notify::new(),
                    faulted_by_call: AtomicBool::new(false),
                }),
                admitted: AtomicUsize::new(0),
                max_concurrency,
                max_invocations,
                accepts: Accepts {
                    http: true,
                    messaging: true,
                },
            },
            rx,
        )
    }

    /// Hand a call to this instance. Returns the job again if the instance
    /// could not take it, so the caller can try elsewhere. Boxed because the
    /// refusal carries the whole request back.
    pub(crate) fn try_send(&self, job: InstanceJob) -> Result<(), InstanceJob> {
        // An instance without the export a job needs can only fail it.
        // Declining sends the job to a store of its own, where the binding is
        // built per call and its error reaches whoever is waiting.
        if !self.accepts.takes(&job) {
            return Err(job);
        }
        let Some(guard) = self.try_admit() else {
            return Err(job);
        };
        // Capacity equals `max_concurrency` and admission already claimed a
        // slot, so this only fails if the driver task has gone.
        self.tx.try_send((job, guard)).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full((job, _))
            | tokio::sync::mpsc::error::TrySendError::Closed((job, _)) => job,
        })
    }

    /// A call's slot on this instance, as the run loop hands one to a task.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn slot_for_test(&self) -> PoolSlot {
        let guard = self.try_admit().expect("call must be admitted");
        PoolSlot::new(&self.state, guard)
    }

    /// Whether a call's task has noted that it returned the store's fault.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn faulted_by_call(&self) -> bool {
        self.state.faulted_by_call.load(Ordering::SeqCst)
    }

    /// Pause a send after admission and capacity reservation.
    #[cfg(test)]
    pub(crate) fn reserve_send_for_test(&self) -> impl FnOnce(InstanceJob) + '_ {
        let guard = self.try_admit().expect("call must be admitted");
        let permit = self.tx.try_reserve().expect("channel must have capacity");
        move |job| permit.send((job, guard))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    /// The invocation budget is exact: once `max_invocations` calls have been
    /// admitted the instance refuses more — even though the refused caller had
    /// already claimed (and must release) a concurrency slot — and stays
    /// refused after every in-flight call completes.
    #[test]
    fn invocation_budget_is_exact() {
        let (driver, _rx) = InstanceDriver::stub(8, Some(2));

        let first = driver.try_admit().expect("first call is within budget");
        let second = driver.try_admit().expect("second call spends the budget");
        assert!(driver.is_retired(), "spending the budget retires");
        assert!(
            driver.try_admit().is_none(),
            "a third admission must be refused, not merely noted"
        );
        assert_eq!(
            driver.in_flight(),
            2,
            "the refused admission must have released its claimed slot"
        );

        drop(first);
        drop(second);
        assert!(
            driver.try_admit().is_none(),
            "a drained retired instance still admits nothing"
        );
    }

    /// The budget refuses over-admission even when callers race: `try_update`
    /// consumes the budget atomically, so exactly `max_invocations` admissions
    /// can ever succeed no matter how the threads interleave. (The sequential
    /// test above cannot distinguish this from bumping a counter after the
    /// fact; this one can.)
    #[test]
    fn invocation_budget_holds_under_racing_admissions() {
        let (driver, _rx) = InstanceDriver::stub(64, Some(16));
        let driver = Arc::new(driver);

        let admitted: usize = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    let driver = Arc::clone(&driver);
                    scope.spawn(move || {
                        // Hold the guards so slots stay claimed: the budget,
                        // not the concurrency cap, must be what refuses.
                        let mut guards = Vec::new();
                        while let Some(guard) = driver.try_admit() {
                            guards.push(guard);
                        }
                        guards.len()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().expect("admission thread panicked"))
                .sum()
        });

        assert_eq!(admitted, 16, "the budget must be exact under contention");
    }

    /// `max_concurrency` caps in-flight calls, and a completed call frees its
    /// slot for the next.
    #[test]
    fn concurrency_slots_are_reclaimed() {
        let (driver, _rx) = InstanceDriver::stub(2, None);

        let a = driver.try_admit().expect("first slot");
        let _b = driver.try_admit().expect("second slot");
        assert!(driver.try_admit().is_none(), "at capacity");

        drop(a);
        assert!(
            driver.try_admit().is_some(),
            "a finished call's slot serves the next"
        );
    }

    /// A retired instance ends its run loop as soon as its last call finishes,
    /// not whenever the pool next happens to look at it. Dropping the store is
    /// what ends guest work a timed-out call left running, so it cannot wait
    /// on traffic that may never arrive.
    #[tokio::test]
    async fn a_retired_instance_signals_its_run_loop_once_drained() {
        let (driver, _rx) = InstanceDriver::stub(4, Some(1));
        let guard = driver.try_admit().expect("first call is within budget");
        assert!(driver.is_retired(), "spending the budget retires");

        let state = Arc::clone(&driver.state);
        let poll = std::time::Duration::from_millis(50);
        assert!(
            tokio::time::timeout(poll, state.drained.notified())
                .await
                .is_err(),
            "a retired instance with a call still running has not drained"
        );

        drop(guard);
        tokio::time::timeout(poll, state.drained.notified())
            .await
            .expect("the last call finishing must end the run loop");
    }

    /// Retiring an instance that is already idle still ends its run loop:
    /// there is no in-flight guard left to signal on the way out.
    #[tokio::test]
    async fn retiring_an_idle_instance_signals_its_run_loop() {
        let (driver, _rx) = InstanceDriver::stub(4, None);
        driver.state.retire();

        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            driver.state.drained.notified(),
        )
        .await
        .expect("an idle instance is drained the moment it retires");
    }
}
