//! Stopping a NATS subscriber without losing the messages it already holds.
//!
//! A message the server has handed to one member of a queue group is never
//! offered to another, so a stop first unsubscribes, which sends new messages
//! to the other members, and then lets what is left be handled.

use std::pin::{Pin, pin};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_nats::{Message, Subscriber};
use futures::FutureExt as _;
use futures::stream::{Peekable, SelectAll, StreamExt as _};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::warn;

/// How long the client may take to accept an unsubscribe, and an empty stream
/// then to end. Both are within a server round trip unless the connection is
/// down.
const UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a cancelled subscriber loop has to count what it drops. Shorter
/// than the grace the host gives a plugin past the drain timeout.
const CANCEL_GRACE: Duration = Duration::from_millis(500);

/// The stop of one component's subscriber loop and of the deliveries it made.
#[derive(Clone)]
pub(super) struct Drain {
    /// Asks the loop to unsubscribe and finish what it holds.
    pub(super) stop: CancellationToken,
    /// Ends the loop where it is.
    cancel: CancellationToken,
    /// The subscriber loop.
    pub(super) subscriber: TaskTracker,
    /// Deliveries running apart from the loop.
    pub(super) deliveries: TaskTracker,
    /// Set by the first stop, so that one resumed after being cancelled does
    /// not start the wait over.
    deadline: Arc<OnceLock<Instant>>,
}

impl Drain {
    pub(super) fn new(cancel: CancellationToken) -> Self {
        let drain = Self {
            stop: CancellationToken::new(),
            cancel,
            subscriber: TaskTracker::new(),
            deliveries: TaskTracker::new(),
            deadline: Arc::default(),
        };
        // A closed tracker still takes tasks; closing is what lets a wait end.
        drain.subscriber.close();
        drain.deliveries.close();
        drain
    }

    /// Unsubscribe, then wait until every message already received is handled,
    /// or `limit` has passed since the first call.
    pub(super) async fn run(&self, component_id: &str, limit: Duration) {
        let deadline = *self.deadline.get_or_init(|| Instant::now() + limit);
        self.stop.cancel();

        let handled = async {
            self.subscriber.wait().await;
            self.deliveries.wait().await;
        };
        if tokio::time::timeout_at(deadline, handled).await.is_ok() {
            return;
        }

        self.cancel.cancel();
        let _ = tokio::time::timeout(CANCEL_GRACE, self.subscriber.wait()).await;
        let running = self.deliveries.len();
        if running > 0 {
            warn!(
                component_id,
                running,
                ?limit,
                "messages are still being handled at the stop deadline; stopping anyway"
            );
        }
    }
}

/// The messages of one component's subscriptions.
pub(super) struct Intake {
    messages: Peekable<SelectAll<Subscriber>>,
    stop: CancellationToken,
    unsubscribed: bool,
    /// Whether the last message returned by [`Self::next`] is unhandled.
    holding: bool,
}

impl Intake {
    pub(super) fn new(subscriptions: Vec<Subscriber>, stop: CancellationToken) -> Self {
        Self {
            messages: futures::stream::select_all(subscriptions).peekable(),
            stop,
            unsubscribed: false,
            holding: false,
        }
    }

    /// Whether the component is stopping, so that the messages are meant to end.
    pub(super) fn stopping(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// The next message, or `None` once the subscriptions have ended.
    /// Cancel-safe.
    pub(super) async fn next(&mut self) -> Option<Message> {
        if !self.unsubscribed {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => {}
                message = self.messages.next() => {
                    self.holding = message.is_some();
                    return message;
                }
            }
            self.unsubscribe().await;
        }

        let message = tokio::time::timeout(UNSUBSCRIBE_TIMEOUT, self.messages.next())
            .await
            .ok()
            .flatten();
        self.holding = message.is_some();
        message
    }

    /// The last message returned by [`Self::next`] needs nothing more from the
    /// loop.
    pub(super) fn settle(&mut self) {
        self.holding = false;
    }

    /// Run `work` to its end, unsubscribing meanwhile if the component is asked
    /// to stop.
    pub(super) async fn during<F: Future>(&mut self, work: F) -> F::Output {
        let mut work = pin!(work);
        if !self.unsubscribed {
            tokio::select! {
                biased;
                output = &mut work => return output,
                _ = self.stop.cancelled() => {}
            }
            self.unsubscribe().await;
        }
        work.await
    }

    /// Resolves once the component is stopping and has no message left, and
    /// never while it has one. Cancel-safe.
    pub(super) async fn drained(&mut self) {
        self.stop.cancelled().await;
        self.unsubscribe().await;
        let next = Pin::new(&mut self.messages).peek();
        if let Ok(Some(_)) = tokio::time::timeout(UNSUBSCRIBE_TIMEOUT, next).await {
            std::future::pending().await
        }
    }

    /// Ask the server for no more messages. Those it already sent are still
    /// received, and the stream ends after them.
    ///
    /// On a busy connection the client can forget the subscription before the
    /// server has processed this, and then drops what was on the wire:
    /// <https://github.com/nats-io/nats.rs/issues/1675>.
    async fn unsubscribe(&mut self) {
        if self.unsubscribed {
            return;
        }
        let subscriptions = self.messages.get_mut().iter_mut();
        let unsubscribe = async {
            for subscription in subscriptions {
                // Fails only once the client is gone, which ends the stream too.
                let _ = subscription.drain().await;
            }
        };
        // A client that is reconnecting can leave this waiting. Dropping the
        // subscriptions, once the messages are handled, unsubscribes as well.
        let _ = tokio::time::timeout(UNSUBSCRIBE_TIMEOUT, unsubscribe).await;
        self.unsubscribed = true;
    }

    /// How many messages were received and not handled.
    pub(super) async fn unhandled(mut self) -> usize {
        let held = usize::from(self.holding);
        // Unconstrained, because a task that has used up its budget finds a
        // full buffer empty.
        let buffered = tokio::task::unconstrained(async {
            let mut buffered = 0;
            while let Some(Some(_)) = self.messages.next().now_or_never() {
                buffered += 1;
            }
            buffered
        })
        .await;
        held + buffered
    }
}
