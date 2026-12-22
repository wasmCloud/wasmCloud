//! Per-store registry of cancellable in-flight jobs.
//!
//! Each spawned [`crate::host::trigger_service`] task that serves one invocation is a
//! *job*. Cancellation is **cooperative**: `request-cancel` marks the job and the
//! running guest observes it and unwinds itself — explicitly (polling
//! `is-cancelled`) or implicitly (a streaming guest's next write returns
//! `dropped`). wasmtime cannot hard-cancel a guest `call_concurrent` subtask short
//! of dropping the whole store, so a cooperative mark is the only per-invocation
//! lever that spares the store's other tenants.
//!
//! The registry is TriggerService-scoped (one per plugin incarnation) and `Arc<Mutex>`
//! backed rather than part of `SharedCtx`, so a [`JobGuard`] can clean up when its
//! task's future drops without async store access. A registry belongs to one
//! store, so cross-store isolation is structural; within a store, a job may be
//! cancelled only by a requester from its owner's workload. Job ids are
//! host-minted and opaque, so a guest cannot forge one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use wasmtime::component::{TaskGroupHook, TaskGroupId};

use crate::engine::ctx::{CallerIdentity, WorkloadCaller};

/// Host-minted, opaque identifier for one cancellable job. Unique within a
/// registry (one store incarnation); never reused within that lifetime.
pub type JobId = u64;

struct JobEntry {
    /// The identity that started the job; only a same-workload requester may
    /// cancel it.
    owner: CallerIdentity,
    /// Set by [`JobRegistry::request_cancel`]; the running guest observes it (via
    /// `is-cancelled`) and unwinds cooperatively.
    cancelled: bool,
    ended: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
struct Inner {
    next: JobId,
    jobs: BTreeMap<JobId, JobEntry>,
    /// Maps a running task group to its job and the caller that started it, so a
    /// host import can resolve either from the active task group tracked by
    /// [`TaskGroupHook`].
    by_task: BTreeMap<TaskGroupId, (JobId, CallerIdentity)>,
    /// The task group currently entered on this store's event loop, updated by
    /// [`JobTaskGroupHook`] as Wasmtime switches threads.
    current_group: Option<TaskGroupId>,
    /// Progress of this incarnation's lifecycle-bind replay, for post-fault
    /// attribution. A guest trap short-circuits `run_concurrent` and drops the
    /// serving future before its error handler runs, so a fault cannot be
    /// attributed from the trapping task itself. Instead the serve loop replays
    /// binds serially and records, *before* spawning each one, which workload it
    /// is about to (re)bind; the supervisor reads this after the driver faults —
    /// it survives the store because the registry outlives it (held via
    /// `state.registry`). See [`ReplayProgress`] and [`JobRegistry::replay_progress`].
    replay: ReplayProgress,
}

/// The serial lifecycle-bind replay's progress on one incarnation.
#[derive(Default, Clone)]
pub struct ReplayProgress {
    /// The workload whose bind is currently being replayed, set before the
    /// bind is spawned and cleared when it returns cleanly. If the driver
    /// faults with this still set, that workload's replayed bind is the cause.
    pub current: Option<WorkloadCaller>,
    /// Set once every replayed bind has completed. If the driver faults with
    /// this still `false`, the fault happened during replay (attributable to
    /// `current`); if `true`, it happened while serving and is not a replay's
    /// fault.
    pub completed: bool,
}

/// Registry of the cancellable jobs on one store incarnation. See the module
/// docs for the isolation and cancellation model.
pub struct JobRegistry(Mutex<Inner>);

impl JobRegistry {
    /// A fresh, empty registry behind an `Arc` for sharing between the serve loop
    /// and the host cancel/identity imports. Job ids start at 1 so `0` is a
    /// reserved "no current job" sentinel for `current-job`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Inner {
            next: 1,
            ..Default::default()
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Admit a job for `owner`, returning its id. Called in the serve loop as the
    /// task is spawned; a [`JobGuard`] built with the id retires it on drop.
    pub fn admit(&self, owner: CallerIdentity) -> JobId {
        self.admit_scoped(owner, tokio_util::sync::CancellationToken::new())
    }

    pub(crate) fn admit_scoped(
        &self,
        owner: CallerIdentity,
        ended: tokio_util::sync::CancellationToken,
    ) -> JobId {
        let mut inner = self.lock();
        let job = inner.next;
        inner.next = inner.next.wrapping_add(1);
        inner.jobs.insert(
            job,
            JobEntry {
                owner,
                cancelled: false,
                ended,
            },
        );
        job
    }

    /// Bind the task group a job runs under, recording the caller so the identity
    /// and cancel imports can resolve the job/caller from the active task group.
    /// Called through [`JobGuard::set_task`] so the binding is cleaned on drop.
    fn bind_task(&self, task: TaskGroupId, job: JobId, caller: CallerIdentity) {
        self.lock().by_task.insert(task, (job, caller));
    }

    /// The task group currently entered on the store, or `None` when no guest
    /// task group is active.
    pub fn current_task_group(&self) -> Option<TaskGroupId> {
        self.lock().current_group
    }

    /// Build a [`TaskGroupHook`] that keeps [`Self::current_task_group`] in step
    /// with Wasmtime's active thread on the store.
    pub fn task_group_hook(self: &Arc<Self>) -> impl TaskGroupHook {
        JobTaskGroupHook(Arc::clone(self))
    }

    /// The job currently running under `task`, for `current-job`.
    pub fn job_for_task(&self, task: TaskGroupId) -> Option<JobId> {
        self.lock().by_task.get(&task).map(|(job, _)| *job)
    }

    /// The caller that started the job running under `task`, for the host
    /// identity import.
    pub fn caller_for_task(&self, task: TaskGroupId) -> Option<CallerIdentity> {
        self.lock()
            .by_task
            .get(&task)
            .map(|(_, caller)| caller.clone())
    }

    pub(crate) fn delegation_for_task(
        &self,
        task: TaskGroupId,
    ) -> Option<(JobId, CallerIdentity, tokio_util::sync::CancellationToken)> {
        let inner = self.lock();
        let (job, caller) = inner.by_task.get(&task)?;
        let entry = inner.jobs.get(job)?;
        (!entry.ended.is_cancelled()).then(|| (*job, caller.clone(), entry.ended.clone()))
    }

    /// Ask `job` to cancel on behalf of `requester`; returns whether the request
    /// was accepted (not whether the guest has stopped). Accepted only when the
    /// requester acts for the job owner's workload — the cross-tenant guard; a
    /// host-made job cannot be cancelled this way. The guest observes the mark
    /// and unwinds itself.
    pub fn request_cancel(&self, job: JobId, requester: &CallerIdentity) -> bool {
        let mut inner = self.lock();
        let Some(entry) = inner.jobs.get_mut(&job) else {
            return false;
        };
        if !entry.owner.same_principal(requester) {
            return false;
        }
        entry.cancelled = true;
        entry.ended.cancel();
        true
    }

    /// Whether `job` has been asked to cancel, for the guest's cooperative poll.
    pub fn is_cancelled(&self, job: JobId) -> bool {
        self.lock()
            .jobs
            .get(&job)
            .is_some_and(|entry| entry.cancelled)
    }

    /// Record that `caller`'s bind is about to be replayed. Set before the bind
    /// is spawned so that, if it traps, the fault is attributable to it even
    /// though the trapping task's own error handler never runs.
    pub fn replay_begin(&self, caller: WorkloadCaller) {
        self.lock().replay.current = Some(caller);
    }

    /// Record that the current replayed bind returned cleanly, clearing the
    /// in-flight marker before the next one is replayed.
    pub fn replay_finish(&self) {
        self.lock().replay.current = None;
    }

    /// Record that every replayed bind has completed; a later fault is then a
    /// serving fault, not a replay's.
    pub fn replay_complete(&self) {
        let mut inner = self.lock();
        inner.replay.current = None;
        inner.replay.completed = true;
    }

    /// Snapshot the replay progress, for the supervisor to attribute a fault.
    pub fn replay_progress(&self) -> ReplayProgress {
        self.lock().replay.clone()
    }

    /// Remove a job and its task binding. Called by [`JobGuard`] on drop, so it
    /// runs whether the task completes normally or its future is dropped (e.g. on
    /// store teardown), with no store access required.
    ///
    /// The task binding is removed only if it still points at *this* job: a guest
    /// task id is reused once its task ends, so by the time this job retires a
    /// newer job may already have rebound the same task id. Job ids are unique and
    /// never reused within an incarnation, so this test cannot false-match.
    fn retire(&self, job: JobId, task: Option<TaskGroupId>) {
        let mut inner = self.lock();
        if let Some(entry) = inner.jobs.remove(&job) {
            entry.ended.cancel();
        }
        if let Some(task) = task
            && inner
                .by_task
                .get(&task)
                .is_some_and(|(bound, _)| *bound == job)
        {
            inner.by_task.remove(&task);
        }
    }

    /// Number of live jobs. Test-only leak assertion.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn live_jobs(&self) -> usize {
        self.lock().jobs.len()
    }

    /// Number of live task bindings. Test-only leak assertion.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn live_task_bindings(&self) -> usize {
        self.lock().by_task.len()
    }
}

struct JobTaskGroupHook(Arc<JobRegistry>);

impl TaskGroupHook for JobTaskGroupHook {
    fn handle_start(&mut self, _id: TaskGroupId) -> wasmtime::Result<()> {
        Ok(())
    }

    fn handle_enter(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.0.lock().current_group = Some(id);
        Ok(())
    }

    fn handle_exit(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        let mut inner = self.0.lock();
        if inner.current_group == Some(id) {
            inner.current_group = None;
        }
        Ok(())
    }

    fn handle_finish(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        let mut inner = self.0.lock();
        if inner.current_group == Some(id) {
            inner.current_group = None;
        }
        Ok(())
    }
}

/// RAII cleanup for one job: retires the job (and its task binding) from the
/// registry on drop. Because a dropped task future skips any cleanup written as a
/// trailing statement after an `.await`, the retire lives here instead, running
/// on normal completion and on drop alike without needing store access.
pub struct JobGuard {
    registry: Arc<JobRegistry>,
    job: JobId,
    task: Option<TaskGroupId>,
}

impl JobGuard {
    /// Guard an admitted `job`. The task group id is attached later via
    /// [`Self::set_task`] once the guest call starts.
    pub fn new(registry: Arc<JobRegistry>, job: JobId) -> Self {
        Self {
            registry,
            job,
            task: None,
        }
    }

    /// Record the task group the job runs under once the call has started,
    /// binding it (and the `caller`) in the registry so `current-job`,
    /// `is-cancelled`, and the identity import resolve, and so drop cleans the
    /// binding.
    pub fn set_task(&mut self, task: TaskGroupId, caller: CallerIdentity) {
        self.task = Some(task);
        self.registry.bind_task(task, self.job, caller);
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.registry.retire(self.job, self.task);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn caller(workload: &str, component: &str) -> CallerIdentity {
        CallerIdentity::Workload(WorkloadCaller {
            network: None,
            bind_generation: None,
            workload_id: Arc::from(workload),
            component_id: Some(Arc::from(component)),
            binding: None,
        })
    }

    #[cfg(all(feature = "host-component-plugins", feature = "oci"))]
    #[tokio::test]
    async fn abandoning_the_dispatcher_ends_delegation_without_retiring_the_guest() {
        let registry = JobRegistry::new();
        let call = crate::engine::abandon::DispatchedCall::new(
            "delegated test",
            std::time::Duration::from_secs(60),
        );
        let ended = call.flag().delegation_token();
        let job = registry.admit_scoped(caller("caller", "component"), ended.clone());
        let guard = JobGuard::new(registry.clone(), job);
        drop(call);
        ended.cancelled().await;
        assert_eq!(
            registry.live_jobs(),
            1,
            "the shared store may keep serving the abandoned job"
        );
        drop(guard);
        assert_eq!(registry.live_jobs(), 0);
    }

    #[test]
    fn delegation_ends_on_cancel_completion_and_store_teardown() {
        let registry = JobRegistry::new();
        let owner = caller("caller", "component");
        let job = registry.admit(owner.clone());
        let ended = registry.lock().jobs[&job].ended.clone();
        assert!(!registry.request_cancel(job, &caller("other", "component")));
        assert!(!ended.is_cancelled());
        assert!(registry.request_cancel(job, &owner));
        assert!(ended.is_cancelled());
        drop(JobGuard::new(registry.clone(), job));

        let next = registry.admit(owner);
        let next_ended = registry.lock().jobs[&next].ended.clone();
        assert_ne!(job, next);
        assert!(!next_ended.is_cancelled());
        drop(JobGuard::new(registry.clone(), next));
        assert!(next_ended.is_cancelled());
        assert_eq!(registry.live_jobs(), 0);
    }

    #[test]
    fn cancel_is_authorized_by_workload() {
        let reg = JobRegistry::new();
        let job = reg.admit(caller("wl-a", "comp-a"));
        assert!(!reg.is_cancelled(job));

        // A different workload cannot cancel — the cross-tenant guard.
        assert!(!reg.request_cancel(job, &caller("wl-b", "comp-b")));
        assert!(
            !reg.is_cancelled(job),
            "an unauthorized cancel has no effect"
        );

        // The owning workload can — a different component within it still counts,
        // since authorization is by workload, not component.
        assert!(reg.request_cancel(job, &caller("wl-a", "comp-other")));
        assert!(reg.is_cancelled(job), "an authorized cancel marks the job");
    }

    #[test]
    fn host_and_workload_jobs_cannot_cancel_each_other() {
        let reg = JobRegistry::new();
        let host_job = reg.admit(CallerIdentity::Host);
        assert!(!reg.request_cancel(host_job, &caller("wl-a", "comp-a")));
        let workload_job = reg.admit(caller("wl-a", "comp-a"));
        assert!(!reg.request_cancel(workload_job, &CallerIdentity::Host));
        // Two resolves for different consumers both run as the host.
        assert!(!reg.request_cancel(host_job, &CallerIdentity::Host));
    }

    #[test]
    fn cancel_unknown_job_is_false() {
        let reg = JobRegistry::new();
        assert!(!reg.request_cancel(999, &caller("wl-a", "comp-a")));
        assert!(!reg.is_cancelled(999));
    }

    #[test]
    fn guard_retires_job_on_drop() {
        let reg = JobRegistry::new();
        let job = reg.admit(caller("wl-a", "comp-a"));
        assert_eq!(reg.live_jobs(), 1);
        {
            let _guard = JobGuard::new(Arc::clone(&reg), job);
            assert_eq!(reg.live_jobs(), 1, "job stays live while its guard is held");
        }
        // Drop ran retire. The task-bound path (`set_task`) needs a real
        // `TaskGroupId` and is exercised by the integration tests.
        assert_eq!(reg.live_jobs(), 0, "guard drop retires the job");
    }
}
