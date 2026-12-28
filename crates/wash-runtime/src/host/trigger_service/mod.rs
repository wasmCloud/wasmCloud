//! TriggerService: a long-lived service instance that co-drives `wasi:cli/run`
//! alongside one or more host-invoked handler exports on a single instance.
//!
//! A wasmCloud service is a long-lived `wasi:cli/run` component. When that same
//! component also exports a host-invoked handler (today `wasi:http/handler@0.3`),
//! the TriggerService runs BOTH on one instance under a single [`Store::run_concurrent`]:
//!
//! - the `cli/run` export drives the service's own long-running work (e.g. a
//!   connection pooler listening on a loopback socket), and
//! - each host-invoked export is served as concurrent per-invocation tasks on
//!   the same instance, so the long-running work and the handlers share the
//!   instance's in-memory state.
//!
//! Each host-invoked export is an [`Ingress`]: the host-side plugin (the HTTP
//! server, ...) pushes invocations into the ingress's channel and the TriggerService
//! serves them via [`Accessor::spawn`]. Adding another host-invoked interface
//! (e.g. a messaging handler) is a new [`Ingress`] variant plus a serve arm —
//! the `cli/run` driving and the single-instance `run_concurrent` are reused.
//! Each ingress kind lives in its own submodule ([`http`], [`messaging`],
//! [`capability`]); this module holds the shared [`Ingress`] enum, the
//! `prepare`/`serve` dispatch, and the [`run_trigger_driver`] loop.
//!
//! The [`Ingress::Guest`] variant is the one that carries no interface of its
//! own: a host plugin dispatching work into the service supplies the call
//! itself, and the ingress only resolves the instance to run it on (see
//! [`crate::engine::dispatch`]). That is what makes a service reachable on an
//! interface the host has never heard of — without it, a service exporting a
//! plugin's interface deploys and then never receives anything, because a
//! service has no per-call instantiation to fall back on.
//!
//! The [`Ingress::Capability`] variant generalizes this to *host component
//! plugins*: instead of HTTP requests or messages, the host pushes cross-store
//! capability calls (a workload importing `acme:kv/store`, `wasi:keyvalue`, ...)
//! as [`CapabilityJob`]s, and the TriggerService serves each on the same long-lived
//! instance — the persistent, concurrent-driven store a host component plugin is
//! built on. Such a plugin need not export `wasi:cli/run`; the TriggerService treats it
//! as optional and simply omits the co-driven run loop when it is absent.

#[cfg(feature = "host-component-plugins")]
use std::collections::BTreeMap;
use std::sync::Arc;

use wasmtime::Store;
#[cfg(feature = "host-component-plugins")]
use wasmtime::component::ComponentExportIndex;
use wasmtime::component::{Accessor, Instance, InstancePre};
use wasmtime::error::Context as _;
use wasmtime_wasi::p3::bindings::Command;
use wasmtime_wasi_http::p3::bindings::Service;

#[cfg(feature = "host-component-plugins")]
use crate::engine::ctx::CallerIdentity;
use crate::engine::ctx::SharedCtx;
use crate::engine::dispatch::{GuestJob, GuestTask, Placement};
use crate::engine::lent_reply::{LentReplies, StoreEnd};
use crate::host::http::ServiceHttpJob;
#[cfg(feature = "host-component-plugins")]
use crate::host::job_registry::JobRegistry;

#[cfg(feature = "host-component-plugins")]
mod capability;
mod http;
mod messaging;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;

#[cfg(feature = "host-component-plugins")]
pub use capability::{
    CapabilityCall, CapabilityFunc, CapabilityJob, LifecycleReplay, SecretSourceCall,
    SecretSourceReply,
};
pub use messaging::{BrokerMessage, MessagingJob};
// The pooled path binds and drives the same handler the service ingress does.
pub(crate) use messaging::{AsyncMessaging, MessagingTask, deliver_message, delivery_ended};

#[cfg(feature = "host-component-plugins")]
pub(crate) use capability::{decode_bind_reply, start_trapped};

#[cfg(feature = "host-component-plugins")]
use capability::{
    admit_and_spawn_call, admit_and_spawn_secret_source, drain_plugin_resources,
    flush_pending_resource_drops,
};
pub(crate) use http::{HttpTask, request_ended};

/// A host-invoked handler export the TriggerService serves, carrying the receiver end
/// of its delivery channel. The paired sender is handed to the host-side ingress
/// (the HTTP server, the messaging subscriber, ...) so it can deliver
/// invocations to this live instance.
#[non_exhaustive]
pub enum Ingress {
    /// `wasi:http/handler@0.3` — the HTTP server delivers requests here.
    Http(tokio::sync::mpsc::Receiver<ServiceHttpJob>),
    /// `wasmcloud:messaging/handler@0.3.0` — the messaging subscriber delivers
    /// received messages here. Trigger services are p3-only.
    Messaging(tokio::sync::mpsc::Receiver<MessagingJob>),
    /// Work a host plugin dispatched to this service, whatever interface it
    /// exports (see [`crate::engine::dispatch`]). Unlike the ingresses above,
    /// which each name one interface the host knows, this one carries the
    /// plugin's own call and only resolves the instance for it — which is what
    /// lets a service serve an interface the host has never heard of.
    Guest(tokio::sync::mpsc::Receiver<GuestJob>),
    /// Cross-store capability calls for a host component plugin. `funcs` lists
    /// every exported function to resolve up front; `rx` delivers the calls;
    /// `registry` tracks each served call as a cancellable job; `replay` holds
    /// the lifecycle binds this incarnation must complete before serving `rx`
    /// (the per-workload state rebuild after a restart); `secret_source`
    /// names the plugin's `wasmcloud:host/secret-source` export, if any.
    #[cfg(feature = "host-component-plugins")]
    Capability {
        funcs: Vec<CapabilityFunc>,
        rx: tokio::sync::mpsc::Receiver<CapabilityJob>,
        registry: Arc<JobRegistry>,
        replay: Vec<LifecycleReplay>,
        secret_source: Option<Arc<str>>,
    },
}

impl Ingress {
    /// Build this ingress's binding view over the shared instance. Done before
    /// `run_concurrent` (which needs `&mut store`), mirroring the `cli` view.
    fn prepare(
        self,
        store: &mut Store<SharedCtx>,
        instance: &Instance,
    ) -> anyhow::Result<PreparedIngress> {
        match self {
            Ingress::Http(rx) => {
                let service = Service::new(store, instance)
                    .map_err(|e| e.context("service is missing wasi:http/handler export"))?;
                Ok(PreparedIngress::Http {
                    service: Arc::new(service),
                    rx,
                    replies: Arc::default(),
                })
            }
            Ingress::Messaging(rx) => {
                // Bind the typed `@0.3.0` handler view up front; trigger
                // services are p3-only (see `messaging::MESSAGING_HANDLER` for
                // the selection rationale and the dual-export behavior).
                let handler = messaging::bind_handler(store, instance)?;
                Ok(PreparedIngress::Messaging {
                    handler: Arc::new(handler),
                    rx,
                    replies: Arc::default(),
                })
            }
            // Nothing to bind up front: a dispatched call brings its own
            // bindings and resolves them against the instance itself.
            Ingress::Guest(rx) => Ok(PreparedIngress::Guest {
                instance: *instance,
                rx,
                in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                replies: Arc::default(),
            }),
            #[cfg(feature = "host-component-plugins")]
            Ingress::Capability {
                funcs,
                rx,
                registry,
                replay,
                secret_source,
            } => {
                // Resolve every exported capability function to a call index up
                // front (mirroring the messaging arm), so serving a call is a
                // map lookup rather than a per-call export search.
                // Nested by interface so a call resolves its index with borrowed
                // `&str` lookups (`Arc<str>: Borrow<str>`) — no per-call key clone.
                let mut func_map: BTreeMap<Arc<str>, BTreeMap<Arc<str>, ComponentExportIndex>> =
                    BTreeMap::new();
                for group in funcs.chunk_by(|left, right| left.interface == right.interface) {
                    let Some(first) = group.first() else { continue };
                    let interface = &first.interface;
                    let iface = instance
                        .get_export_index(&mut *store, None, interface)
                        .with_context(|| format!("plugin is missing {interface} export"))?;
                    let entries = func_map.entry(Arc::clone(interface)).or_default();
                    for CapabilityFunc { func, .. } in group {
                        let index = instance
                            .get_export_index(&mut *store, Some(&iface), func)
                            .with_context(|| format!("{interface} is missing {func}"))?;
                        entries.insert(Arc::clone(func), index);
                    }
                }
                // Registration already checked the shape against the published
                // WIT, so this only fails if that check and wasmtime disagree.
                let secret_source = secret_source
                    .map(|interface| {
                        crate::plugin::component_host::secret_source_resolve(
                            store, instance, &interface,
                        )
                    })
                    .transpose()?;
                Ok(PreparedIngress::Capability {
                    instance: *instance,
                    func_map,
                    secret_source,
                    rx,
                    registry,
                    replay,
                    in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    replies: Arc::default(),
                })
            }
        }
    }
}

/// An [`Ingress`] with its binding view built, ready to serve invocations under
/// `run_concurrent`.
enum PreparedIngress {
    Http {
        service: Arc<Service>,
        rx: tokio::sync::mpsc::Receiver<ServiceHttpJob>,
        /// Replies of the requests in flight, answered with the fault if the
        /// instance traps.
        replies: Arc<LentReplies>,
    },
    Messaging {
        handler: Arc<messaging::AsyncMessaging>,
        rx: tokio::sync::mpsc::Receiver<MessagingJob>,
        /// Replies of the deliveries in flight, answered with the fault if the
        /// instance traps.
        replies: Arc<LentReplies>,
    },
    Guest {
        instance: Instance,
        rx: tokio::sync::mpsc::Receiver<GuestJob>,
        /// Calls this incarnation has in flight, against
        /// [`MAX_INFLIGHT_GUEST_CALLS`]. Fresh per incarnation, like the
        /// channel beside it.
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        /// Replies of the calls in flight, answered with the fault if the
        /// instance traps.
        replies: Arc<LentReplies>,
    },
    #[cfg(feature = "host-component-plugins")]
    Capability {
        instance: Instance,
        func_map: BTreeMap<Arc<str>, BTreeMap<Arc<str>, ComponentExportIndex>>,
        secret_source: Option<crate::plugin::component_host::SecretSourceResolve>,
        rx: tokio::sync::mpsc::Receiver<CapabilityJob>,
        registry: Arc<JobRegistry>,
        /// Lifecycle binds to complete before serving `rx`; drained on the
        /// first `serve` entry (empty on re-entry after a drop flush).
        replay: Vec<LifecycleReplay>,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        /// Replies of the calls in flight, answered with the fault if the
        /// plugin traps.
        replies: Arc<LentReplies>,
    },
}

/// Why a [`PreparedIngress::serve`] loop returned: the channel closed (the
/// workload is stopping) or a proxied resource must be dropped (which needs
/// top-level store access, so the driver steps out of `run_concurrent`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServeOutcome {
    Shutdown,
    #[cfg(feature = "host-component-plugins")]
    FlushDrops,
}

/// What a call to a service names when the service's store ends under it.
const SERVICE: &str = "the workload's service";

impl PreparedIngress {
    /// Answer the calls this ingress has in flight or queued on a store that
    /// ended: faulted, or stopped serving with calls still on it. The channel
    /// closes first, so a call made on hearing of it is refused rather than
    /// queued on an incarnation that is gone. A second call finds nothing left
    /// to answer.
    fn end(&mut self, end: StoreEnd<'_>) {
        match self {
            PreparedIngress::Http { rx, replies, .. } => {
                rx.close();
                replies.end(end);
                while let Ok(job) = rx.try_recv() {
                    let _ = job.resp_tx.send(Err(request_ended(SERVICE, end)));
                }
            }
            PreparedIngress::Messaging { rx, replies, .. } => {
                rx.close();
                replies.end(end);
                while let Ok(job) = rx.try_recv() {
                    let _ = job.result_tx.send(Err(delivery_ended(SERVICE, end)));
                }
            }
            PreparedIngress::Guest { rx, replies, .. } => {
                rx.close();
                replies.end(end);
                while let Ok(job) = rx.try_recv() {
                    job.refuse(anyhow::anyhow!(end.describe(SERVICE)));
                }
            }
            #[cfg(feature = "host-component-plugins")]
            PreparedIngress::Capability { rx, replies, .. } => {
                rx.close();
                replies.end(end);
                while let Ok(job) = rx.try_recv() {
                    match job {
                        CapabilityJob::Call(call) => {
                            let _ = call.reply.send(Err(capability::plugin_ended(end)));
                        }
                        CapabilityJob::SecretSource(call) => {
                            let _ = call.reply.send(Err(capability::plugin_ended(end)));
                        }
                        CapabilityJob::DropResource { reply, .. } => {
                            let _ = reply.send(Err(capability::plugin_ended(end)));
                        }
                    }
                }
            }
        }
    }

    /// Serve inbound invocations, spawning one concurrent task per invocation on
    /// the shared instance, until the delivery channel closes ([`Shutdown`]) or a
    /// resource drop needs flushing ([`FlushDrops`]). Takes `&mut self` so the
    /// driver can resume the same channel after stepping out to flush drops.
    ///
    /// [`Shutdown`]: ServeOutcome::Shutdown
    /// [`FlushDrops`]: ServeOutcome::FlushDrops
    async fn serve(&mut self, accessor: &Accessor<SharedCtx>) -> ServeOutcome {
        match self {
            PreparedIngress::Http {
                service,
                rx,
                replies,
            } => {
                while let Some(ServiceHttpJob {
                    req,
                    resp_tx,
                    abandoned,
                }) = rx.recv().await
                {
                    let task = HttpTask {
                        service: Arc::clone(service),
                        req,
                        resp_tx: replies.lend(resp_tx, |end| Err(request_ended(SERVICE, end))),
                        abandoned,
                        pool_slot: None,
                    };
                    if let Err(e) = accessor.spawn(async move |accessor| task.run(accessor).await) {
                        tracing::error!(err = %e, "failed to spawn HTTP invocation task");
                    }
                }
                ServeOutcome::Shutdown
            }
            PreparedIngress::Messaging {
                handler,
                rx,
                replies,
            } => {
                while let Some(MessagingJob {
                    msg,
                    result_tx,
                    abandoned,
                    attributes,
                }) = rx.recv().await
                {
                    let task = MessagingTask {
                        handler: Arc::clone(handler),
                        msg,
                        result_tx: replies.lend(result_tx, |end| Err(delivery_ended(SERVICE, end))),
                        abandoned,
                        attributes,
                        pool_slot: None,
                    };
                    if let Err(e) = accessor.spawn(async move |accessor| task.run(accessor).await) {
                        tracing::error!(err = %e, "failed to spawn messaging invocation task");
                    }
                }
                ServeOutcome::Shutdown
            }
            PreparedIngress::Guest {
                instance,
                rx,
                in_flight,
                replies,
            } => {
                while let Some(job) = rx.recv().await {
                    // Taking a job off the channel and spawning it is what the
                    // queue depth cannot bound: the loop never blocks, so
                    // without this a plugin dispatching from many tasks at once
                    // piles calls onto the one service instance without limit.
                    // Refused rather than awaited, for the reason
                    // `MAX_INFLIGHT_CAPABILITY_CALLS` gives: a dispatched call
                    // may re-enter the service, and a slot held by an ancestor
                    // waiting on it would deadlock.
                    if in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        >= MAX_INFLIGHT_GUEST_CALLS
                    {
                        in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        job.refuse(anyhow::anyhow!(
                            "the workload\'s service is at its in-flight dispatched-call \
                             ceiling ({MAX_INFLIGHT_GUEST_CALLS})"
                        ));
                        continue;
                    }
                    // Services are not pooled and cannot be retired.
                    let task = GuestServeTask {
                        task: GuestTask::new(*instance, job, Placement::Service, replies, SERVICE),
                        in_flight: InFlightGuard::new(Arc::clone(in_flight)),
                    };
                    let spawned = accessor.spawn(async move |accessor| task.run(accessor).await);
                    if let Err(e) = spawned {
                        tracing::error!(err = %e, "failed to spawn dispatched call task");
                    }
                }
                ServeOutcome::Shutdown
            }
            #[cfg(feature = "host-component-plugins")]
            PreparedIngress::Capability {
                instance,
                func_map,
                secret_source,
                rx,
                registry,
                replay,
                in_flight,
                replies,
            } => {
                // Replay lifecycle binds before serving capability calls, and
                // await each one's COMPLETION: a queued call from a rebound
                // workload must never run before that workload's per-workload
                // state has been rebuilt. Outcomes are logged, not fatal — the
                // workloads are already running, so a rejected replay must not
                // take the plugin down with them.
                //
                // Replay is SERIAL, one bind at a time, with the registry marker
                // (`replay_begin`) set before each spawn: a guest bind trap
                // short-circuits `run_concurrent` and drops this serving future
                // mid-await — so `replay_finish`/`replay_complete` never run and
                // the marker is left naming the trapping workload, the only
                // reliable way to attribute the fault (the trapping task's own
                // error handler does not run). The supervisor reads the marker
                // to quarantine a crash-looping bind.
                let replays = std::mem::take(replay);
                for replay in replays {
                    let LifecycleReplay {
                        interface,
                        func,
                        mut caller,
                        args,
                        result_tys,
                        redact_errors,
                    } = replay;
                    if caller
                        .bind_generation
                        .as_ref()
                        .is_some_and(|generation| !generation.is_active())
                    {
                        continue;
                    }
                    caller.bind_generation = caller.bind_generation.map(|generation| {
                        generation.for_call(crate::timeouts::plugin_lifecycle_call())
                    });
                    let workload_id = Arc::clone(&caller.workload_id);
                    registry.replay_begin(caller.clone());
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    // This waiter lives inside the plugin's own store, where a
                    // non-yielding bind would starve its timeout — so the
                    // abandonment deadline is armed from a detached timer.
                    let call = crate::engine::abandon::DispatchedCall::new(
                        "workload-bind replay (plugin)",
                        crate::timeouts::plugin_lifecycle_call(),
                    );
                    let abandoned = call.flag();
                    // Dropped once the outcome is in, cancelling the arming.
                    let _replay_timer = call.arm_on_timer();
                    admit_and_spawn_call(
                        accessor,
                        *instance,
                        func_map,
                        registry,
                        in_flight,
                        replies,
                        CapabilityCall {
                            interface,
                            func,
                            caller: CallerIdentity::Workload(caller),
                            args,
                            result_tys,
                            reply: reply_tx,
                            abandoned,
                        },
                    );
                    await_replay_outcome(workload_id, reply_rx, redact_errors).await;
                    registry.replay_finish();
                }
                registry.replay_complete();

                while let Some(job) = rx.recv().await {
                    match job {
                        CapabilityJob::DropResource { proxy_id, reply } => {
                            // Stage the real resource and step out of
                            // `run_concurrent` so the driver can free it with the
                            // top-level store access `resource_drop_async` needs.
                            accessor.with(|mut access| {
                                if let Some(registry) = access.data_mut().resource_registry.as_mut()
                                {
                                    registry.stage_drop(proxy_id);
                                }
                            });
                            let _ = reply.send(Ok(()));
                            return ServeOutcome::FlushDrops;
                        }
                        CapabilityJob::Call(call) => {
                            admit_and_spawn_call(
                                accessor, *instance, func_map, registry, in_flight, replies, call,
                            );
                        }
                        CapabilityJob::SecretSource(call) => {
                            admit_and_spawn_secret_source(
                                accessor,
                                *secret_source,
                                registry,
                                in_flight,
                                replies,
                                call,
                            );
                        }
                    }
                }
                ServeOutcome::Shutdown
            }
        }
    }
}

/// Await one replayed bind's completion, bounded by
/// [`crate::timeouts::plugin_lifecycle_call`], and log its outcome. The wait
/// must be bounded: a replayed bind that itself calls one of the plugin's own
/// capabilities (a self-import) cannot complete until replay ends and the
/// channel is served, so an unbounded wait would wedge the incarnation. On
/// expiry the bind keeps running as a concurrent task and finishes once
/// serving starts — only its completes-before-serving guarantee is forfeited.
#[cfg(feature = "host-component-plugins")]
async fn await_replay_outcome(
    workload_id: Arc<str>,
    reply_rx: tokio::sync::oneshot::Receiver<
        wasmtime::Result<Vec<crate::engine::store::relocate::Relocated>>,
    >,
    redact_errors: bool,
) {
    // Only what the guest wrote, or what its trap carries, can quote a
    // revealed secret; the rest is the host's own.
    const WITHHELD: &str = "withheld because the bind carried secrets";
    let reply = tokio::time::timeout(crate::timeouts::plugin_lifecycle_call(), reply_rx).await;
    match reply {
        Ok(Ok(Ok(results))) => match decode_bind_reply(&results) {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => tracing::warn!(
                %workload_id,
                msg = if redact_errors { WITHHELD } else { msg.as_str() },
                "plugin rejected a replayed workload bind"
            ),
            Err(e) => tracing::warn!(
                %workload_id,
                err = %if redact_errors { WITHHELD.to_string() } else { e.to_string() },
                "replayed workload bind returned a malformed reply"
            ),
        },
        Ok(Ok(Err(e))) => tracing::warn!(
            %workload_id,
            err = %if redact_errors { WITHHELD.to_string() } else { e.to_string() },
            "replayed workload bind failed"
        ),
        Ok(Err(_)) => tracing::warn!(
            %workload_id,
            "replayed workload bind reply was dropped"
        ),
        Err(_) => tracing::warn!(
            %workload_id,
            "replayed workload bind did not complete in time; serving anyway"
        ),
    }
}

/// A running service instance co-driving `cli/run` and its host-invoked handler
/// exports on one instance.
pub struct TriggerService {
    /// The driver task: instantiates once and runs cli/run + every ingress
    /// concurrently.
    pub driver: tokio::task::JoinHandle<()>,
}

impl TriggerService {
    /// Instantiate the service once and start driving its `cli/run` export plus
    /// every `ingress` on the same instance under one `run_concurrent`.
    pub fn spawn(
        mut store: Store<SharedCtx>,
        pre: InstancePre<SharedCtx>,
        ingresses: Vec<Ingress>,
    ) -> Self {
        let driver = tokio::spawn(async move {
            // A host component plugin's `cli/run`, where it has one at all, is
            // incidental to the capabilities it serves: an error there is
            // reported, and the plugin goes on serving.
            if let Err(e) =
                run_trigger_driver(&mut store, &pre, ingresses, CliRunError::Logged).await
            {
                tracing::error!(err = %format_args!("{e:#}"), "trigger service driver faulted");
            }
        });

        TriggerService { driver }
    }
}

/// Drive a trigger service on `store` to completion: instantiate `pre`, then
/// co-drive `cli/run` (optional) with every ingress under `run_concurrent`,
/// serving until each ingress channel closes (clean exit, `Ok`) or the store
/// faults (`Err`, e.g. a guest trap). Each incarnation needs a fresh store.
pub(crate) async fn run_trigger_driver(
    store: &mut Store<SharedCtx>,
    pre: &InstancePre<SharedCtx>,
    ingresses: Vec<Ingress>,
    cli_run_error: CliRunError,
) -> anyhow::Result<()> {
    PreparedTriggerDriver::instantiate(store, pre, ingresses)
        .await?
        .run(store, cli_run_error)
        .await
}

/// Bound exports and ingresses for one service incarnation.
pub(crate) struct PreparedTriggerDriver {
    command: Option<Command>,
    ingresses: Vec<PreparedIngress>,
}

impl PreparedTriggerDriver {
    pub(crate) async fn instantiate(
        store: &mut Store<SharedCtx>,
        pre: &InstancePre<SharedCtx>,
        ingresses: Vec<Ingress>,
    ) -> anyhow::Result<Self> {
        // Wasmtime 51 caps a store at 64 simultaneously-live fibers by default.
        // A long-lived service or host component plugin can serve up to
        // `MAX_INFLIGHT_GUEST_CALLS` (512) concurrent calls alongside HTTP,
        // messaging, and `wasi:cli/run`, so give the store enough fiber budget
        // for its concurrency ceiling.
        crate::engine::store_settings::apply_fiber_budget(store, SERVICE_FIBERS);
        #[cfg(feature = "host-component-plugins")]
        for ingress in &ingresses {
            if let Ingress::Capability { registry, .. } = ingress {
                store.task_group_hook(registry.task_group_hook());
                break;
            }
        }
        let instance = pre
            .instantiate_async(&mut *store)
            .await
            .map_err(|e| crate::engine::pool_usage::explain_instantiate_failure(store.data(), e))
            .context("failed to instantiate trigger service")?;
        let command = if instance
            .get_export_index(&mut *store, None, "wasi:cli/run@0.3.0")
            .is_some()
        {
            Some(
                Command::new(&mut *store, &instance)
                    .context("failed to bind the service's wasi:cli/run export")?,
            )
        } else {
            None
        };
        // Build each ingress's binding view before entering run_concurrent.
        let mut prepared = Vec::with_capacity(ingresses.len());
        for ingress in ingresses {
            prepared.push(
                ingress
                    .prepare(&mut *store, &instance)
                    .map_err(|e| e.context("failed to prepare trigger service ingress"))?,
            );
        }

        Ok(Self {
            command,
            ingresses: prepared,
        })
    }

    pub(crate) async fn run(
        self,
        store: &mut Store<SharedCtx>,
        cli_run_error: CliRunError,
    ) -> anyhow::Result<()> {
        let Self {
            mut command,
            ingresses,
        } = self;
        // Answers the calls still on the store however this driver stops
        // serving: returning cleanly, or being dropped mid-serve because the
        // workload's teardown or a plugin's stop aborted its supervisor. It
        // drops before the caller drops the store, while the store's tasks
        // still hold their replies. After a fault it finds nothing left.
        let mut prepared = StopOnDrop(ingresses);
        // Proxy drops need top-level store access. Re-enter after flushing them;
        // in-flight guest tasks stay on the store.
        let mut serve_again = true;
        while serve_again {
            let outcomes = store
                .run_concurrent(async |accessor| {
                    // Spawn the cli/run co-driver once (first entry only).
                    if let Some(command) = command.take() {
                        let task = RunTask {
                            command,
                            on_error: cli_run_error,
                        };
                        if let Err(e) =
                            accessor.spawn(async move |accessor| task.run(accessor).await)
                        {
                            tracing::error!(err = %e, "failed to spawn cli/run co-driver task");
                        }
                    }
                    // Capability stores have one ingress, so proxy drops can flush
                    // without waiting for other ingress channels to close.
                    futures::future::join_all(prepared.0.iter_mut().map(|p| p.serve(accessor)))
                        .await
                })
                .await
                .inspect_err(|e| {
                    crate::engine::trap_remediation::note_guest_fault(store.data(), e);
                    for ingress in prepared.0.iter_mut() {
                        ingress.end(StoreEnd::Faulted(e));
                    }
                })
                .context("trigger service driver exited")?;
            // Closed channels end the driver; proxy drops only pause it.
            #[cfg(feature = "host-component-plugins")]
            {
                flush_pending_resource_drops(&mut *store).await;
                serve_again = outcomes.contains(&ServeOutcome::FlushDrops);
            }
            #[cfg(not(feature = "host-component-plugins"))]
            {
                let _ = outcomes;
                serve_again = false;
            }
        }
        // Teardown: drop every resource the plugin still owns.
        #[cfg(feature = "host-component-plugins")]
        drain_plugin_resources(&mut *store).await;
        // Every channel has closed, but calls can still be on the store, and
        // the caller drops it next: dropping `prepared` answers them first.
        Ok(())
    }
}

/// A driver's ingresses, which answer every call still in flight or queued
/// with [`StoreEnd::Stopped`] when dropped, for a store the driver stopped
/// serving with calls on it.
struct StopOnDrop(Vec<PreparedIngress>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        for ingress in &mut self.0 {
            ingress.end(StoreEnd::Stopped);
        }
    }
}

/// What a `wasi:cli/run` that returns an error does to the incarnation running
/// it. The caller states this rather than the driver inferring it, because what
/// it turns on is whether the workload asked for this run loop to be supervised
/// — not which ingresses happen to be attached.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliRunError {
    /// End the incarnation, leaving the restart decision to the supervisor.
    /// What a service gets when `cli/run` is the work it was deployed to do.
    Fatal,
    /// Report it and keep serving. What a service whose handlers are the point
    /// gets, and what a host component plugin's incidental `cli/run` gets.
    Logged,
}

/// Releases one in-flight slot when the call holding it ends, however it ends —
/// normally, by trapping, or by being dropped.
///
/// Backs both non-blocking admission ceilings on a long-lived instance:
/// [`MAX_INFLIGHT_GUEST_CALLS`] on a service, and the capability-call ceiling on
/// a host component plugin's store. See the latter for why a plain atomic
/// rather than a [`tokio::sync::Semaphore`].
pub(super) struct InFlightGuard(Arc<std::sync::atomic::AtomicUsize>);

impl InFlightGuard {
    pub(super) fn new(counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self(counter)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// How many plugin-dispatched calls a service serves at once.
///
/// A service has no `maxConcurrency` of its own — it is one instance, sized by
/// the workload rather than by a pool — so this is the only ceiling on what a
/// push-mode plugin can pile onto it. Matched to the capability ingress's
/// ceiling, which bounds the other unbounded ingress on the same instance for
/// the same reason, and enforced the same way: a non-blocking reservation that
/// *refuses* over the ceiling, never an awaited permit, so a dispatched call
/// that re-enters the service cannot deadlock on a slot its own ancestor holds.
pub(crate) const MAX_INFLIGHT_GUEST_CALLS: usize = 512;

/// Budget for dispatched calls alongside HTTP, messaging and the service entry point.
pub(crate) const SERVICE_FIBERS: u32 = (MAX_INFLIGHT_GUEST_CALLS * 2) as u32;

/// Serves one dispatched call and gives its in-flight slot back, however it
/// ends.
struct GuestServeTask {
    task: GuestTask,
    in_flight: InFlightGuard,
}

impl GuestServeTask {
    async fn run(self, accessor: &Accessor<SharedCtx>) -> wasmtime::Result<()> {
        let GuestServeTask { task, in_flight } = self;
        let outcome = task.run(accessor).await;
        drop(in_flight);
        outcome
    }
}

/// Drives the service's `wasi:cli/run` export (its long-running work).
struct RunTask {
    command: Command,
    on_error: CliRunError,
}

impl RunTask {
    async fn run(self, accessor: &Accessor<SharedCtx>) -> wasmtime::Result<()> {
        match self.command.wasi_cli_run().call_run(accessor).await {
            Ok(Ok(())) => tracing::info!("service cli/run exited successfully"),
            Ok(Err(())) => {
                tracing::error!("service cli/run exited with error");
                // Returning the error faults `run_concurrent`, which is what
                // ends the incarnation and hands the restart decision over.
                if self.on_error == CliRunError::Fatal {
                    return Err(wasmtime::format_err!("service cli/run exited with error"));
                }
            }
            Err(e) => tracing::error!(err = %format_args!("{e:#}"), "service cli/run trapped"),
        }
        Ok(())
    }
}
