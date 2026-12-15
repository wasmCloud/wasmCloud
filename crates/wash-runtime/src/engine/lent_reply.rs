//! Replies held outside a long-lived store's `run_concurrent`.
//!
//! A guest trap ends [`wasmtime::Store::run_concurrent`] with every task still
//! on the store, never to run again, along with any reply sender moved into
//! one. Whoever was waiting learns only that the call went away, once the store
//! drops. A driver that serves many calls on one store lends each call its
//! reply from a [`LentReplies`] it keeps outside the store, and answers what is
//! still lent with the trap.
//!
//! A driver that stops serving cleanly has the same problem: its
//! `run_concurrent` returns with calls still on the store, and dropping the
//! store would drop their replies. It answers what is still lent too.

use std::any::Any;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;

/// A reply still lent, of whatever type its call answers with.
trait Lent: Send {
    /// The `Option<oneshot::Sender<R>>` this holds, for its call to take.
    fn reply(&mut self) -> &mut dyn Any;

    /// Answer the reply with what ended its store.
    fn end(self: Box<Self>, end: StoreEnd<'_>);
}

/// Why a store ended with a call's reply still lent.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StoreEnd<'a> {
    /// The guest trapped, and the store can never run the call again.
    Faulted(&'a wasmtime::Error),
    /// The driver stopped serving, and drops the store with the call on it.
    Stopped,
}

impl StoreEnd<'_> {
    /// The answer for a caller allowed to hear the cause: `store` faulted, and
    /// why, or stopped.
    pub(crate) fn describe(self, store: &str) -> String {
        match self {
            StoreEnd::Faulted(err) => format!("{store} faulted: {err:#}"),
            StoreEnd::Stopped => format!("{store} stopped before answering the call"),
        }
    }

    /// The answer for a caller that must not hear the cause, because the store
    /// it faulted is not the caller's own. The cause stays in the host log.
    pub(crate) fn summarize(self, store: &str) -> String {
        match self {
            StoreEnd::Faulted(_) => format!("{store} faulted; the host log has the cause"),
            StoreEnd::Stopped => format!("{store} stopped before answering the call"),
        }
    }
}

struct Pending<R, F> {
    reply: Option<oneshot::Sender<R>>,
    on_end: F,
}

impl<R, F> Lent for Pending<R, F>
where
    R: Send + 'static,
    F: FnOnce(StoreEnd<'_>) -> R + Send,
{
    fn reply(&mut self) -> &mut dyn Any {
        &mut self.reply
    }

    fn end(self: Box<Self>, end: StoreEnd<'_>) {
        if let Some(reply) = self.reply {
            let _ = reply.send((self.on_end)(end));
        }
    }
}

/// The replies of the calls in flight on one store.
#[derive(Default)]
pub(crate) struct LentReplies {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next: u64,
    lent: BTreeMap<u64, Box<dyn Lent>>,
}

impl LentReplies {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold `reply` here until its call answers it, or the store ends and
    /// `on_end` answers it instead. Lent before the call is spawned, since the
    /// store can fault before the call first runs.
    pub(crate) fn lend<R: Send + 'static>(
        self: &Arc<Self>,
        reply: oneshot::Sender<R>,
        on_end: impl FnOnce(StoreEnd<'_>) -> R + Send + 'static,
    ) -> LentReply<R> {
        let mut state = self.lock();
        let key = state.next;
        state.next += 1;
        let pending = Pending {
            reply: Some(reply),
            on_end,
        };
        state.lent.insert(key, Box::new(pending));
        LentReply {
            replies: Some(Arc::clone(self)),
            key,
            reply: PhantomData,
        }
    }

    /// Answer every reply still lent, for a store that faulted with `err`.
    /// Called before the store drops, while its tasks still hold their
    /// [`LentReply`]s.
    ///
    /// A guest leaving through `wasi:cli/exit` faults the store with an
    /// [`I32Exit`] that belongs to the one call that exited. That call can be
    /// named only when it was the store's sole call in flight (`sole_in_flight`
    /// is true and at most one reply is lent); otherwise every reply hears the
    /// exit as text, so no other call reads it as its own.
    ///
    /// [`I32Exit`]: wasmtime_wasi::I32Exit
    pub(crate) fn fault(&self, err: &wasmtime::Error, sole_in_flight: bool) {
        let lent = std::mem::take(&mut self.lock().lent);
        let shared_exit;
        let err = if (!sole_in_flight || lent.len() > 1)
            && err
                .chain()
                .any(|e| e.downcast_ref::<wasmtime_wasi::I32Exit>().is_some())
        {
            shared_exit = wasmtime::format_err!("{err:#}");
            &shared_exit
        } else {
            err
        };
        for pending in lent.into_values() {
            pending.end(StoreEnd::Faulted(err));
        }
    }

    /// Answer every reply still lent with `end`, for a store that can't say
    /// which of its calls was in flight alone: a fault goes through
    /// [`Self::fault`], so an exit is never handed to one call as its own.
    /// Called before the store drops, while its tasks still hold their
    /// [`LentReply`]s.
    pub(crate) fn end(&self, end: StoreEnd<'_>) {
        match end {
            StoreEnd::Faulted(err) => self.fault(err, false),
            StoreEnd::Stopped => {
                let lent = std::mem::take(&mut self.lock().lent);
                for pending in lent.into_values() {
                    pending.end(StoreEnd::Stopped);
                }
            }
        }
    }
}

/// One call's reply, lent from its store's [`LentReplies`]. Dropping it
/// unanswered drops the reply, as dropping its sender would.
pub(crate) struct LentReply<R> {
    replies: Option<Arc<LentReplies>>,
    key: u64,
    reply: PhantomData<fn(R)>,
}

impl<R> LentReply<R> {
    fn take(&mut self) -> Option<Box<dyn Lent>> {
        let replies = self.replies.take()?;
        replies.lock().lent.remove(&self.key)
    }

    /// Answer the call as its store ending with `end` would, unless the store
    /// already has. What a task that sees its store's fault first answers
    /// with, so its answer is the one the driver would give.
    pub(crate) fn end(mut self, end: StoreEnd<'_>) {
        if let Some(lent) = self.take() {
            lent.end(end);
        }
    }

    /// Answer the call, unless its store's fault already has.
    pub(crate) fn send(mut self, value: R)
    where
        R: 'static,
    {
        let reply = self.take().and_then(|mut lent| {
            lent.reply()
                .downcast_mut::<Option<oneshot::Sender<R>>>()?
                .take()
        });
        if let Some(reply) = reply {
            let _ = reply.send(value);
        }
    }
}

impl<R> Drop for LentReply<R> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_fault_answers_only_the_replies_still_lent() {
        let replies = Arc::new(LentReplies::default());
        let (answered_tx, mut answered) = oneshot::channel();
        let (dropped_tx, mut dropped) = oneshot::channel::<&str>();
        let (held_tx, mut held) = oneshot::channel();
        let (other_tx, mut other) = oneshot::channel();
        replies.lend(answered_tx, |_| "faulted").send("returned");
        drop(replies.lend(dropped_tx, |_| "faulted"));
        assert!(replies.lock().lent.is_empty());
        let _held = replies.lend(held_tx, |end| end.describe("store"));
        let _other = replies.lend(other_tx, |_| 7);
        assert_eq!(
            dropped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );

        replies.fault(&wasmtime::format_err!("trap"), false);
        assert_eq!(answered.try_recv(), Ok("returned"));
        assert_eq!(held.try_recv().as_deref(), Ok("store faulted: trap"));
        assert_eq!(other.try_recv(), Ok(7));
    }

    #[test]
    fn a_fault_answers_before_a_late_send() {
        let replies = Arc::new(LentReplies::default());
        let (reply, mut received) = oneshot::channel();
        let lent = replies.lend(reply, |_| "faulted");

        replies.fault(&wasmtime::format_err!("trap"), true);
        lent.send("returned");

        assert_eq!(received.try_recv(), Ok("faulted"));
        assert!(replies.lock().lent.is_empty());
    }

    #[test]
    fn an_exit_is_typed_only_for_the_sole_call_in_flight() {
        let is_exit = |end: StoreEnd<'_>| match end {
            StoreEnd::Faulted(err) => err
                .chain()
                .any(|e| e.downcast_ref::<wasmtime_wasi::I32Exit>().is_some()),
            StoreEnd::Stopped => false,
        };
        let exit = wasmtime::Error::from(wasmtime_wasi::I32Exit(0));

        let replies = Arc::new(LentReplies::default());
        let (sole_tx, mut sole) = oneshot::channel();
        let _sole = replies.lend(sole_tx, is_exit);
        replies.fault(&exit, true);
        assert_eq!(sole.try_recv(), Ok(true), "the sole call exited");

        let replies = Arc::new(LentReplies::default());
        let (shared_tx, mut shared) = oneshot::channel();
        let _shared = replies.lend(shared_tx, is_exit);
        replies.fault(&exit, false);
        assert_eq!(
            shared.try_recv(),
            Ok(false),
            "another non-lent call shared the store, so which call exited is unknown"
        );

        let replies = Arc::new(LentReplies::default());
        let (a_tx, mut a) = oneshot::channel();
        let (b_tx, mut b) = oneshot::channel();
        let _a = replies.lend(a_tx, is_exit);
        let _b = replies.lend(b_tx, is_exit);
        replies.fault(&exit, true);
        assert_eq!(a.try_recv(), Ok(false), "which call exited is unknown");
        assert_eq!(b.try_recv(), Ok(false), "which call exited is unknown");
    }

    #[test]
    fn a_stop_answers_the_replies_still_lent() {
        let replies = Arc::new(LentReplies::default());
        let (answered_tx, mut answered) = oneshot::channel();
        let (held_tx, mut held) = oneshot::channel();
        replies
            .lend(answered_tx, |end| end.describe("store"))
            .send("returned".to_string());
        let _held = replies.lend(held_tx, |end| end.describe("store"));

        replies.end(StoreEnd::Stopped);
        assert_eq!(answered.try_recv().as_deref(), Ok("returned"));
        assert_eq!(
            held.try_recv().as_deref(),
            Ok("store stopped before answering the call")
        );
    }

    #[test]
    fn a_summary_keeps_the_cause_out() {
        let err = wasmtime::format_err!("trap in another workload");
        let summary = StoreEnd::Faulted(&err).summarize("store");
        assert_eq!(summary, "store faulted; the host log has the cause");
        assert_eq!(
            StoreEnd::Stopped.summarize("store"),
            "store stopped before answering the call"
        );
    }
}
