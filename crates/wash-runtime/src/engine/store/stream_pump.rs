//! Live, **no-buffering** stream pump across the store boundary, generic over
//! the element type.
//!
//! A `stream<T>` is relayed through a **bounded** `futures::channel::mpsc`
//! channel of `Vec<T>` chunks:
//!
//! - Source store: [`ChannelConsumer`] is `pipe`d the source `StreamReader<T>`;
//!   each `poll_consume` waits for channel room (`Sender::poll_ready` —
//!   backpressure) then forwards the available items.
//! - Destination store: [`ChannelProducer`] backs a fresh `StreamReader<T>`;
//!   each `poll_produce` pulls the next chunk from the channel.
//!
//! The bounded channel caps in-flight data and back-pressures the source, so the
//! stream is never fully buffered. The element type is chosen by the caller via
//! the func signature (see [`super::relocate::stream_factory`]).

use std::pin::Pin;
use std::task::{Context, Poll};

use futures::StreamExt as _;
use wasmtime::StoreContextMut;
use wasmtime::component::{
    Destination, FutureConsumer, Lift, Lower, Source, StreamConsumer, StreamProducer, StreamResult,
    VecBuffer,
};

/// Default in-flight chunk capacity of the cross-store channel (backpressure).
pub const DEFAULT_CAPACITY: usize = 8;

/// Destination side: yields chunks pulled from the channel.
pub struct ChannelProducer<T> {
    rx: futures::channel::mpsc::Receiver<Vec<T>>,
    _completion: Completion,
}

impl<T, D> StreamProducer<D> for ChannelProducer<T>
where
    T: Lower + Send + Sync + 'static,
{
    type Item = T;
    type Buffer = VecBuffer<T>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<'a, D>,
        mut dst: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if dst.remaining(store)? == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.get_mut().rx.poll_next_unpin(cx) {
            Poll::Ready(Some(chunk)) => {
                dst.set_buffer(VecBuffer::from(chunk));
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(None) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Source side: forwards source items into the channel, back-pressuring when
/// full. Fires `done` once the source ends, so a caller can know the pump has
/// drained (e.g. an ephemeral store that must outlive a result stream).
pub struct ChannelConsumer<T> {
    tx: futures::channel::mpsc::Sender<Vec<T>>,
    done: Completion,
}

#[derive(Clone)]
pub(super) struct Completion(
    std::sync::Arc<std::sync::Mutex<Option<futures::channel::oneshot::Sender<()>>>>,
);
impl Completion {
    fn new() -> (Self, Done) {
        let (sender, done) = futures::channel::oneshot::channel();
        (
            Self(std::sync::Arc::new(std::sync::Mutex::new(Some(sender)))),
            done,
        )
    }
    fn finish(&self) {
        if let Some(sender) = self.0.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = sender.send(());
        }
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        self.finish();
    }
}

impl<T, D: 'static> StreamConsumer<D> for ChannelConsumer<T>
where
    T: Lift + Send + Sync + 'static,
{
    type Item = T;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.get_mut();
        let available = source.remaining(&mut store)?;
        if available == 0 {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match this.tx.poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(_)) => {
                this.done.finish();
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
        }
        let mut buf: Vec<T> = Vec::with_capacity(available);
        source.read(&mut store, &mut buf)?;
        if buf.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        // `poll_ready` reserved a slot above, so this only fails if the receiver
        // disconnected in between; report the drop instead of losing the chunk
        // silently.
        if this.tx.start_send(buf).is_err() {
            this.done.finish();
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// Signals when the source has drained or the destination has dropped its reader.
pub type Done = futures::channel::oneshot::Receiver<()>;

/// Create a connected consumer/producer pair over a bounded channel, plus a
/// [`Done`] that fires when the source drains.
pub fn channel<T>(capacity: usize) -> (ChannelConsumer<T>, ChannelProducer<T>, Done) {
    let (tx, rx) = futures::channel::mpsc::channel(capacity);
    let (completion, done) = Completion::new();
    (
        ChannelConsumer {
            tx,
            done: completion.clone(),
        },
        ChannelProducer {
            rx,
            _completion: completion,
        },
        done,
    )
}

/// Source side of a `future<T>` pump: forwards the source future's single value
/// over a oneshot, then fires `done`. The destination future is built from the
/// paired receiver (an `async move { rx.await }` is a [`wasmtime::component::FutureProducer`]
/// via the blanket impl), so no producer struct is needed.
pub struct FutureSink<T> {
    tx: Option<futures::channel::oneshot::Sender<T>>,
    done: Completion,
}

impl<T, D: 'static> FutureConsumer<D> for FutureSink<T>
where
    T: Lift + Send + Sync + 'static,
{
    type Item = T;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let this = self.get_mut();
        if source.remaining(&mut store)? == 0 {
            // `finish` means the read was cancelled before a value arrived.
            if finish {
                this.done.finish();
                return Poll::Ready(Ok(()));
            }
            // A future write always presents its single value when the consumer
            // is polled (`remaining() >= 1`), so this branch is unreachable.
            // Returning a bare `Poll::Pending` here would register no waker and
            // hang the guest's write; fail loudly instead if that ever changes.
            this.done.finish();
            return Poll::Ready(Err(wasmtime::format_err!(
                "future bridge: consumer polled with no value available"
            )));
        }
        let mut buf: Vec<T> = Vec::with_capacity(1);
        source.read(&mut store, &mut buf)?;
        if let Some(v) = buf.into_iter().next()
            && let Some(tx) = this.tx.take()
        {
            let _ = tx.send(v);
        }
        this.done.finish();
        Poll::Ready(Ok(()))
    }
}

impl<T> FutureSink<T> {
    pub(super) fn completion(&self) -> Completion {
        self.done.clone()
    }
}

/// Create a [`FutureSink`] (source side) paired with the receiver the
/// destination future awaits, plus a [`Done`] that fires once the value has been
/// forwarded (or the sink is dropped).
pub fn future_channel<T>() -> (FutureSink<T>, futures::channel::oneshot::Receiver<T>, Done) {
    let (tx, rx) = futures::channel::oneshot::channel();
    let (done, done_rx) = Completion::new();
    (FutureSink { tx: Some(tx), done }, rx, done_rx)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use wasmtime::component::StreamReader;

    struct CountingProducer {
        next: u32,
        polls: mpsc::UnboundedSender<u32>,
    }

    impl StreamProducer<()> for CountingProducer {
        type Item = u32;
        type Buffer = VecBuffer<u32>;

        fn poll_produce(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            mut dest: Destination<'_, u32, VecBuffer<u32>>,
            _finish: bool,
        ) -> Poll<wasmtime::Result<StreamResult>> {
            if self.next == 4 {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
            if dest.remaining(store)? != Some(0) {
                self.polls.send(self.next).unwrap();
                dest.set_buffer(VecBuffer::from(vec![self.next]));
                self.next += 1;
            }
            Poll::Ready(Ok(StreamResult::Completed))
        }
    }

    #[tokio::test]
    async fn slow_reader_stalls_the_source_and_drop_releases_it() -> anyhow::Result<()> {
        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config)?;
        let mut store = wasmtime::Store::new(&engine, ());
        let (polls, mut observed) = mpsc::unbounded_channel();
        let reader = StreamReader::new(&mut store, CountingProducer { next: 0, polls })?;
        let (consumer, mut producer, done) = channel(1);
        reader.pipe(&mut store, consumer)?;
        let source = tokio::spawn(async move { store.run_concurrent(async |_| done.await).await });
        let deadline = Duration::from_secs(5);
        // futures-mpsc reserves one slot per sender in addition to capacity.
        // Wasmtime may already have requested the next item from the source.
        assert_eq!(
            tokio::time::timeout(deadline, observed.recv()).await?,
            Some(0)
        );
        assert_eq!(
            tokio::time::timeout(deadline, observed.recv()).await?,
            Some(1)
        );
        let mut progress = 2;
        while let Ok(Some(value)) =
            tokio::time::timeout(Duration::from_millis(50), observed.recv()).await
        {
            assert_eq!(value, progress);
            progress += 1;
            assert!(progress <= 3, "producer advanced past the bounded channel");
        }
        assert_eq!(producer.rx.next().await, Some(vec![0]));
        assert_eq!(
            tokio::time::timeout(deadline, observed.recv()).await?,
            Some(progress)
        );
        drop(producer);
        tokio::time::timeout(deadline, source).await????;
        Ok(())
    }
}
