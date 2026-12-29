//! Teardown owned by a workload reservation, even after its start or stop is cancelled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use tokio_util::task::TaskTracker;

use super::{Host, HostWorkload, Reservation};
use crate::engine::workload::WorkloadResources;
use crate::host::workload_identity::WorkloadCredentials;

// NOTE: a std lock, formerly a tokio one (the host's workload map). Never hold
// its guard across an `.await`: drop it first, or the worker thread blocks
// under contention.
type Workloads = Arc<std::sync::RwLock<super::WorkloadMap>>;
pub(super) type WorkloadRecoveries = Arc<Mutex<HashMap<String, Arc<WorkloadRecovery>>>>;

/// How long a recovery waits before retrying a failed teardown, doubling each
/// time up to [`RECOVERY_RETRY_MAX`]. Nothing outside the host is obliged to
/// send another stop for a workload it has already been told is stopping, so
/// the host retries on its own until the plugin lets go.
const RECOVERY_RETRY_INITIAL: Duration = Duration::from_millis(250);
const RECOVERY_RETRY_MAX: Duration = Duration::from_secs(30);

/// The ids of every interrupted operation whose teardown is still owed.
pub(super) fn pending_recoveries(cancelled: &WorkloadRecoveries) -> Vec<String> {
    let mut ids: Vec<String> = cancelled
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .keys()
        .cloned()
        .collect();
    ids.sort();
    ids
}

/// Retains an interrupted operation's reservation and resources until teardown succeeds.
pub(super) struct WorkloadRecovery {
    reservation: Reservation,
    cleanup: WorkloadResources,
    serial: tokio::sync::Mutex<()>,
    /// The start answered its caller with a failure before its cleanup
    /// finished, so that failure outlives the cleanup as the workload's `Error`.
    retain_failure: bool,
    identity: Option<WorkloadCredentials>,
    #[cfg(feature = "washlet")]
    _control: Option<Arc<super::HostControlLease>>,
}

impl WorkloadRecovery {
    /// Drop this recovery's bookkeeping, unless a later one replaced it.
    fn forget(&self, workload_id: &str, cancelled: &WorkloadRecoveries) {
        let mut cancelled = cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cancelled
            .get(workload_id)
            .is_some_and(|entry| entry.reservation == self.reservation)
        {
            cancelled.remove(workload_id);
        }
    }

    pub(super) async fn recover(
        &self,
        workload_id: &str,
        workloads: &Workloads,
        cancelled: &WorkloadRecoveries,
    ) -> anyhow::Result<()> {
        let _serial = self.serial.lock().await;
        if cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(workload_id)
            .is_none_or(|entry| entry.reservation != self.reservation)
        {
            return Ok(());
        }
        {
            let mut workloads = workloads
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match workloads.get(workload_id) {
                // Left as it is: the reason is published as the workload's
                // `Error` below, the same as when the start's own cleanup
                // succeeds. A cancelled start reported nothing, and drops the id.
                Some(HostWorkload::Failing(held, _))
                    if *held == self.reservation && self.retain_failure => {}
                Some(
                    HostWorkload::Starting(held)
                    | HostWorkload::Stopping(held)
                    | HostWorkload::Failing(held, _),
                ) if *held == self.reservation => {
                    workloads.insert(workload_id.into(), HostWorkload::Stopping(self.reservation));
                }
                // The id is no longer this start's. Every state a start can be
                // left in carries its reservation, so neither arm is expected;
                // but a recovery left recorded would answer every later stop
                // for this id, including one meant for a workload that has
                // claimed it since.
                None => {
                    self.forget(workload_id, cancelled);
                    return Ok(());
                }
                _ => {
                    self.forget(workload_id, cancelled);
                    anyhow::bail!("interrupted operation no longer owns its workload reservation");
                }
            }
        }
        tokio::time::timeout(
            crate::timeouts::plugin_stop() + crate::timeouts::stop_wait_for_in_flight(),
            self.cleanup.release(workload_id),
        )
        .await
        .context("interrupted workload cleanup timed out")??;
        let mut workloads = workloads
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failure = match workloads.get(workload_id) {
            Some(HostWorkload::Stopping(held)) if *held == self.reservation => None,
            Some(HostWorkload::Failing(held, reason)) if *held == self.reservation => {
                Some(reason.clone())
            }
            _ => return Ok(()),
        };
        // Remove recovery bookkeeping while the ID is still held.
        self.forget(workload_id, cancelled);
        if let Some(identity) = &self.identity {
            identity.release(workload_id);
        }
        match failure {
            Some(reason) => {
                workloads.insert(workload_id.into(), HostWorkload::Error(reason));
            }
            None => {
                workloads.remove(workload_id);
            }
        }
        Ok(())
    }
}

/// Transfers an unfinished workload operation to tracked cleanup when its future is dropped.
pub(crate) struct WorkloadCleanupGuard {
    workload_id: String,
    reservation: Reservation,
    workloads: Workloads,
    cancelled: WorkloadRecoveries,
    tasks: TaskTracker,
    cleanup: WorkloadResources,
    armed: bool,
    retain_failure: bool,
    identity: Option<WorkloadCredentials>,
    #[cfg(feature = "washlet")]
    control: Option<Arc<super::HostControlLease>>,
}

impl WorkloadCleanupGuard {
    pub(super) fn new(host: &Host, workload_id: &str, reservation: Reservation) -> Self {
        Self {
            workload_id: workload_id.into(),
            reservation,
            workloads: Arc::clone(&host.workloads),
            cancelled: Arc::clone(&host.workload_recoveries),
            tasks: host.workload_cleanup_tasks.clone(),
            cleanup: WorkloadResources::default(),
            armed: true,
            retain_failure: false,
            identity: host.workload_credentials.clone(),
            #[cfg(feature = "washlet")]
            control: host
                .control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .upgrade(),
        }
    }

    pub(crate) fn cleanup(&self) -> WorkloadResources {
        self.cleanup.clone()
    }

    pub(super) fn with_cleanup(mut self, cleanup: WorkloadResources) -> Self {
        self.cleanup = cleanup;
        self
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// The start is answering its caller with cleanup still owed. A failure
    /// it reports then stays the workload's `Error` once recovery finishes,
    /// rather than being dropped with the id as a cancelled start's is.
    pub(crate) fn retain_failure(&mut self) {
        self.retain_failure = true;
    }
}

impl Drop for WorkloadCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let workload_id = self.workload_id.clone();
        let workloads = Arc::clone(&self.workloads);
        if let Some(identity) = &self.identity {
            // Under the lock, so the identity is still this start's.
            let slots = workloads
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(
                HostWorkload::Starting(held)
                | HostWorkload::Stopping(held)
                | HostWorkload::Failing(held, _),
            ) = slots.get(&workload_id)
                && *held == self.reservation
            {
                identity.revoke(&workload_id);
            }
        }
        let cancelled = Arc::clone(&self.cancelled);
        let recovery = Arc::new(WorkloadRecovery {
            reservation: self.reservation,
            cleanup: self.cleanup.clone(),
            serial: tokio::sync::Mutex::new(()),
            retain_failure: self.retain_failure,
            identity: self.identity.take(),
            #[cfg(feature = "washlet")]
            _control: self.control.take(),
        });
        cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(workload_id.clone(), Arc::clone(&recovery));
        // Spawning needs a runtime, and panicking here would do so inside a
        // destructor. The recovery is already recorded, so a start dropped off
        // the runtime is still cleaned up by a stop.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!(
                workload_id,
                "workload operation dropped outside the runtime; a workload stop is required to clean it up"
            );
            return;
        };
        // Track cleanup before the cancelled command can be joined. Retried
        // until it succeeds or the host stops: `recover` returns `Ok` once the
        // recovery is no longer recorded, whether it finished or `Host::stop`
        // cleared it, and a workload stop can retry it sooner.
        self.tasks.spawn_on(
            async move {
                let mut backoff = RECOVERY_RETRY_INITIAL;
                while let Err(error) = recovery.recover(&workload_id, &workloads, &cancelled).await
                {
                    tracing::warn!(
                        workload_id,
                        %error,
                        retry_in = ?backoff,
                        "interrupted workload cleanup failed; retrying"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(RECOVERY_RETRY_MAX);
                }
            },
            &runtime,
        );
    }
}
