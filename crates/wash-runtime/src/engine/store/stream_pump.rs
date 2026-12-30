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

use std::any::{Any, TypeId};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::StreamExt as _;
use wasmtime::component::{
    Destination, FutureConsumer, Lift, Lower, ReadBuffer, Source, StreamAny, StreamConsumer,
    StreamProducer, StreamReader, StreamResult, VecBuffer, WriteBuffer,
};
use wasmtime::{AsContextMut as _, StoreContextMut};

/// Default in-flight chunk capacity of the cross-store channel (backpressure).
pub const DEFAULT_CAPACITY: usize = 8;

// Bound both the number of queued chunks and the allocation for one read.
// Individual strings or lists may themselves own more data than this.
const CHUNK_BYTES: usize = 64 * 1024;

struct ReadChunk<T> {
    values: Vec<T>,
    limit: usize,
}

impl<T> ReadChunk<T> {
    fn new(available: usize) -> Self {
        let chunk_limit = (CHUNK_BYTES / size_of::<T>().max(1)).max(1);
        let limit = available.min(chunk_limit);
        Self {
            values: Vec::with_capacity(limit),
            limit,
        }
    }
}

impl<T: Send + Sync + 'static> ReadBuffer<T> for ReadChunk<T> {
    fn remaining_capacity(&self) -> usize {
        // Vec has usize::MAX capacity for zero-sized items such as stream<()>.
        self.limit - self.values.len()
    }

    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        Extend::extend(&mut self.values, items);
    }

    fn move_from(&mut self, input: &mut dyn WriteBuffer<T>, count: usize) {
        self.values.move_from(input, count);
    }
}

/// Destination side: yields chunks pulled from the channel.
pub struct ChannelProducer<T> {
    rx: futures::channel::mpsc::Receiver<Vec<T>>,
    remainder: Option<Box<VecBuffer<T>>>,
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
        let producer = self.get_mut();
        let buffer = match producer.remainder.take() {
            Some(buffer) => buffer,
            None => match producer.rx.poll_next_unpin(cx) {
                Poll::Ready(Some(chunk)) => Box::new(VecBuffer::from(chunk)),
                Poll::Ready(None) => return Poll::Ready(Ok(StreamResult::Dropped)),
                Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
                Poll::Pending => return Poll::Pending,
            },
        };
        if dst.remaining(store)? == Some(0) {
            // A zero-length read asks whether an item is ready. Keep the chunk
            // for the read that follows.
            producer.remainder = Some(buffer);
        } else {
            dst.set_buffer(*buffer);
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }

    fn try_into(
        me: Pin<Box<Self>>,
        buffer: Self::Buffer,
        ty: TypeId,
    ) -> Result<Box<dyn Any>, (Pin<Box<Self>>, Self::Buffer)> {
        if ty != TypeId::of::<Self>() {
            return Err((me, buffer));
        }
        let mut producer = Pin::into_inner(me);
        if !buffer.remaining().is_empty() {
            // This buffer was previously handed to Wasmtime. Any earlier
            // remainder had to be emitted before another chunk could be read.
            debug_assert!(producer.remainder.is_none());
            producer.remainder = Some(Box::new(buffer));
        }
        Ok(producer)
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
        match this.tx.poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(_)) => {
                this.done.finish();
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
        }
        // A zero-length write asks whether there is room, which there now is.
        let available = source.remaining(&mut store)?;
        if available == 0 {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let mut buf = ReadChunk::new(available);
        source.read(&mut store, &mut buf)?;
        if buf.values.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        // `poll_ready` reserved a slot above, so this only fails if the receiver
        // disconnected in between; report the drop instead of losing the chunk
        // silently.
        if this.tx.start_send(buf.values).is_err() {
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
            remainder: None,
            _completion: completion,
        },
        done,
    )
}

/// Pass an existing channel through the caller without making its store poll
/// a second pump. A synchronous import holds that store until the callee
/// replies. A fresh guest or third-party producer still needs a source pump.
pub(super) fn relay_stream<T, D>(
    mut store: StoreContextMut<'_, D>,
    any: StreamAny,
) -> wasmtime::Result<(ChannelProducer<T>, Done)>
where
    T: Lift + Lower + Send + Sync + 'static,
    D: 'static,
{
    let reader = StreamReader::<T>::try_from_stream_any(any)?;
    // try_into panics on a stale or foreign reader. Re-erasing it checks
    // ownership in this store before attempting to take the producer.
    let live = reader.try_into_stream_any(store.as_context_mut())?;
    let reader = StreamReader::<T>::try_from_stream_any(live)?;
    match reader.try_into::<ChannelProducer<T>>(store.as_context_mut()) {
        Ok(producer) => {
            let (released, done) = futures::channel::oneshot::channel();
            let _ = released.send(());
            Ok((producer, done))
        }
        Err(reader) => {
            let (consumer, producer, done) = channel(DEFAULT_CAPACITY);
            reader.pipe(store, consumer)?;
            Ok((producer, done))
        }
    }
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
        let mut value = None;
        source.read(&mut store, &mut value)?;
        if let Some(v) = value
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

    #[tokio::test]
    async fn sync_import_forwards_live_stream_without_polling_the_caller() -> anyhow::Result<()> {
        use wasmtime::component::{Component, Linker, Val};

        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config)?;
        let component = Component::new(
            &engine,
            wat::parse_str(
                r#"(component
            (type $s (stream u32))
            (import "consume" (func $consume (param "s" $s) (result u32)))
            (core func $consume (canon lower (func $consume)))
            (core module $m (import "" "consume" (func $f (param i32) (result i32)))
                (func (export "forward") (param i32) (result i32) local.get 0 call $f))
            (core instance $m (instantiate $m (with "" (instance (export "consume" (func $consume))))))
            (func (export "forward") (param "s" $s) (result u32) (canon lift (core func $m "forward"))))"#,
            )?,
        )?;
        let (entered, mut ready) = mpsc::unbounded_channel();
        let mut linker = Linker::<()>::new(&engine);
        linker
            .root()
            .func_new_async("consume", move |mut caller, _, args, result| {
                let entered = entered.clone();
                Box::new(async move {
                    let [Val::Stream(stream)] = args else {
                        unreachable!()
                    };
                    let (producer, intermediate_done) =
                        relay_stream::<u32, _>(caller.as_context_mut(), stream.clone())?;
                    let mut destination = wasmtime::Store::new(caller.engine(), ());
                    let reader = StreamReader::new(&mut destination, producer)?;
                    let (sink, mut delivered, _) = channel(0);
                    reader.pipe(&mut destination, sink)?;
                    entered.send(()).unwrap();
                    let chunk = destination
                        .run_concurrent(async |_| delivered.rx.next().await)
                        .await?
                        .unwrap();
                    assert_eq!(chunk.len(), 1);
                    intermediate_done.await.unwrap();
                    result[0] = Val::U32(chunk[0]);
                    Ok(())
                })
            })?;
        let mut service = wasmtime::Store::new(&engine, ());
        let instance = linker.instantiate_async(&mut service, &component).await?;
        let func = instance.get_func(&mut service, "forward").unwrap();
        let (mut upstream, producer, drained) = channel::<u32>(0);
        let reader =
            StreamReader::new(&mut service, producer)?.try_into_stream_any(&mut service)?;
        let args = [Val::Stream(reader)];
        let mut results = [Val::Bool(false)];
        let (called, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(func.call_async(&mut service, &args, &mut results), async {
                ready.recv().await.unwrap();
                upstream.tx.try_send(vec![42]).unwrap();
            })
        })
        .await?;
        called?;
        assert_eq!(results, [Val::U32(42)]);
        tokio::time::timeout(Duration::from_secs(5), drained).await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_zero_length_read_reports_whether_an_item_is_ready() -> anyhow::Result<()> {
        use wasmtime::component::{Component, Linker, Val};

        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config)?;
        // Returns the status of a zero-length read if it blocked, and otherwise
        // that of a one-item read above the item itself.
        let component = Component::new(
            &engine,
            wat::parse_str(
                r#"(component
            (type $s (stream u8))
            (core module $memory (memory (export "memory") 1))
            (core instance $memory (instantiate $memory))
            (core func $read (canon stream.read $s async
                (memory (core memory $memory "memory"))))
            (core module $m
                (import "" "memory" (memory 1))
                (import "" "read" (func $read (param i32 i32 i32) (result i32)))
                (func (export "probe") (param $s i32) (result i32)
                    (local $status i32)
                    (local.set $status
                        (call $read (local.get $s) (i32.const 0) (i32.const 0)))
                    (if (i32.eq (local.get $status) (i32.const -1))
                        (then (return (local.get $status))))
                    (local.set $status
                        (call $read (local.get $s) (i32.const 0) (i32.const 1)))
                    (i32.or
                        (i32.shl (local.get $status) (i32.const 8))
                        (i32.load8_u (i32.const 0)))))
            (core instance $m (instantiate $m (with "" (instance
                (export "memory" (memory $memory "memory"))
                (export "read" (func $read))))))
            (func (export "probe") (param "s" $s) (result u32)
                (canon lift (core func $m "probe"))))"#,
            )?,
        )?;
        const BLOCKED: u32 = u32::MAX;
        const ONE_ITEM_COMPLETED: u32 = 1 << 4;
        for (chunk, expected) in [
            (None, BLOCKED),
            (Some(42u8), (ONE_ITEM_COMPLETED << 8) | 42),
        ] {
            let mut store = wasmtime::Store::new(&engine, ());
            let instance = Linker::<()>::new(&engine)
                .instantiate_async(&mut store, &component)
                .await?;
            let probe = instance.get_func(&mut store, "probe").unwrap();
            let (mut upstream, producer, _drained) = channel::<u8>(1);
            if let Some(item) = chunk {
                upstream.tx.try_send(vec![item])?;
            }
            let reader =
                StreamReader::new(&mut store, producer)?.try_into_stream_any(&mut store)?;
            let mut results = [Val::Bool(false)];
            probe
                .call_async(&mut store, &[Val::Stream(reader)], &mut results)
                .await?;
            assert_eq!(results, [Val::U32(expected)], "chunk: {chunk:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_large_write_is_split_even_for_zero_sized_items() -> anyhow::Result<()> {
        async fn chunks<T>(values: Vec<T>, expected: &[usize]) -> anyhow::Result<()>
        where
            T: Lift + Lower + Clone + std::fmt::Debug + PartialEq + Unpin + 'static,
        {
            let mut config = wasmtime::Config::new();
            config.wasm_component_model_async(true);
            let engine = wasmtime::Engine::new(&config)?;
            let mut store = wasmtime::Store::new(&engine, ());
            let (sink, mut dest, done) = channel::<T>(0);
            StreamReader::new(&mut store, values.clone())?.pipe(&mut store, sink)?;
            tokio::time::timeout(
                Duration::from_secs(5),
                store.run_concurrent(async |_| {
                    let mut remaining = values.as_slice();
                    for &size in expected {
                        let (chunk, tail) = remaining.split_at(size);
                        assert_eq!(dest.rx.next().await.as_deref(), Some(chunk));
                        remaining = tail;
                    }
                    assert!(remaining.is_empty());
                    assert!(dest.rx.next().await.is_none());
                    done.await
                }),
            )
            .await???;
            Ok(())
        }
        let words = CHUNK_BYTES / size_of::<u32>();
        chunks((0..u32::try_from(words + 3)?).collect(), &[words, 3]).await?;
        chunks(vec![(); CHUNK_BYTES + 3], &[CHUNK_BYTES, 3]).await
    }

    #[test]
    fn detaching_twice_preserves_partly_read_chunk() {
        let (_upstream, producer, _drained) = channel::<u32>(1);
        let mut buffer = VecBuffer::from(vec![11, 22, 33]);
        buffer.skip(1);
        let detach = |producer, buffer| {
            let erased = <ChannelProducer<u32> as StreamProducer<()>>::try_into(
                Box::pin(producer),
                buffer,
                TypeId::of::<ChannelProducer<u32>>(),
            )
            .ok()
            .expect("channel producer supports forwarding");
            *erased.downcast::<ChannelProducer<u32>>().unwrap()
        };
        let producer = detach(producer, buffer);
        let producer = detach(producer, VecBuffer::default());
        assert_eq!(producer.remainder.unwrap().remaining(), &[22, 33]);
    }
}
