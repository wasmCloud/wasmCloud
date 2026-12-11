//! Bound the number of outstanding nested payload batches per outer reader.
use super::stream_pump::{DEFAULT_CAPACITY, Done};
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
};
use std::{
    sync::Arc,
    task::{Context, Poll},
};

type Batch = (Arc<oneshot::Sender<()>>, Vec<Done>);

#[derive(Default)]
pub(super) struct NestedDrains(Option<mpsc::Sender<Batch>>);

impl NestedDrains {
    pub(super) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.0 {
            Some(tx) => tx.poll_ready(cx).map(|_| ()),
            None => Poll::Ready(()),
        }
    }

    pub(super) fn track(&mut self, lease: &Arc<oneshot::Sender<()>>, dones: Vec<Done>) {
        if dones.is_empty() {
            return;
        }
        let tx = self.0.get_or_insert_with(|| {
            // The single sender has one reserved slot. Stop reading the outer
            // stream when that slot and all active batches are occupied.
            let (tx, rx) = mpsc::channel::<Batch>(0);
            tokio::spawn(
                rx.for_each_concurrent(DEFAULT_CAPACITY, |(lease, dones)| async move {
                    let _ = tokio::time::timeout(crate::timeouts::stream_drain(), async {
                        for done in dones {
                            let _ = done.await;
                        }
                    })
                    .await;
                    drop(lease);
                }),
            );
            tx
        });
        // The caller obtains readiness before extracting the item.
        let _ = tx.start_send((Arc::clone(lease), dones));
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn stalled_nested_batches_release_capacity_and_their_store_lease() {
        let mut drains = NestedDrains::default();
        let (lease, released) = oneshot::channel();
        let lease = Arc::new(lease);
        let mut held = Vec::new();
        for _ in 0..=DEFAULT_CAPACITY {
            futures::future::poll_fn(|cx| drains.poll_ready(cx)).await;
            let (end, done) = oneshot::channel();
            held.push(end);
            drains.track(&lease, vec![done]);
        }
        assert!(futures::poll!(futures::future::poll_fn(|cx| drains.poll_ready(cx))).is_pending());
        drop(lease);
        let deadline = crate::timeouts::stream_drain();
        tokio::time::advance(deadline).await;
        futures::future::poll_fn(|cx| drains.poll_ready(cx)).await;
        tokio::time::timeout(deadline * 2, released)
            .await
            .unwrap()
            .unwrap_err();
        assert!(held.iter().all(oneshot::Sender::is_canceled));
    }

    #[tokio::test]
    async fn idle_collector_releases_its_store_and_bounds_pending_batches() {
        let mut drains = NestedDrains::default();
        let (lease, released) = oneshot::channel();
        let lease = Arc::new(lease);
        let mut ends = Vec::new();
        for _ in 0..=DEFAULT_CAPACITY {
            futures::future::poll_fn(|cx| drains.poll_ready(cx)).await;
            let (end, done) = oneshot::channel();
            ends.push(end);
            drains.track(&lease, vec![done]);
        }
        assert!(futures::poll!(futures::future::poll_fn(|cx| drains.poll_ready(cx))).is_pending());
        // Drain an active batch to admit the queued batch.
        ends.remove(0);
        futures::future::poll_fn(|cx| drains.poll_ready(cx)).await;
        drop(lease);
        drop(ends);
        tokio::time::timeout(std::time::Duration::from_secs(1), released)
            .await
            .unwrap()
            .unwrap_err();
        drop(drains);
    }
}
