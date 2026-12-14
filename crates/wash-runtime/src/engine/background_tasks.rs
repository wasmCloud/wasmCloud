//! Keeping a one-shot store alive for the work its guest left running.
//!
//! A component-model task may keep running after it has returned its result:
//! a guest can answer a request and then finish work it started, such as a
//! goroutine that calls another component or writes to a database. That work
//! only makes progress while something drives the store's event loop.
//!
//! A pooled instance and a service have a long-lived `run_concurrent`, so their
//! guests' background work keeps running. A store built for one call (a cold
//! HTTP request, an ephemeral linked call) used to be dropped as soon as the
//! call's result was handed over, which ended the background work at its next
//! await. A call the guest had started into another component was dropped with
//! it, before that component could finish or answer.
//!
//! [`finish_background_tasks`] is the step between handing over the result and
//! dropping such a store: it keeps the store's event loop running until the
//! guest has no task left in it (wasmtime's "interesting" tasks, which today
//! are all of them), bounded by [`crate::timeouts::background_task`].

use std::sync::Arc;

use wasmtime::component::Accessor;

use crate::engine::abandon::AbandonFlag;
use crate::engine::ctx::SharedCtx;

/// Drive the store behind `accessor` until its guest has no tasks left, or
/// until [`crate::timeouts::background_task`] passes.
///
/// Call this inside the store's `run_concurrent`, after the call it was built
/// for has been answered, and only on a store that serves that one call: it
/// waits for *every* task in the store, which on a shared store would be other
/// callers' work too. It returns at once for a guest with nothing left running.
///
/// `abandoned` is the store's registered abandonment flag. It is armed once
/// the bound passes, from a timer off the store, so a guest that stops
/// yielding in its background work is still ended by the epoch callback (see
/// [`crate::engine::abandon`]); the `timeout` here is a future on the store and
/// cannot fire against such a guest.
///
/// Returns whether the guest finished within the bound.
pub(crate) async fn finish_background_tasks(
    accessor: &Accessor<SharedCtx>,
    abandoned: &Arc<AbandonFlag>,
    what: &'static str,
) -> bool {
    let bound = crate::timeouts::background_task();
    // Cancelled when this returns, so a guest that finishes in time is never
    // flagged.
    let _bound_timer = Arc::clone(abandoned).arm_after(bound);
    let idle = std::future::poll_fn(|cx| accessor.poll_no_interesting_tasks(cx));
    match tokio::time::timeout(bound, idle).await {
        Ok(()) => true,
        Err(_) => {
            tracing::warn!(
                store = what,
                bound = ?bound,
                "guest work still running after its call was answered outlived the background \
                 task bound; dropping its store ends it (WASH_BACKGROUND_TASK_TIMEOUT_SECS)"
            );
            false
        }
    }
}
