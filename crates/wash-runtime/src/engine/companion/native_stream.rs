//! Scoped WASI stream borrows, which keep the stream's table entry (and any
//! subscribed pollables) in place for the length of a call.
//!
//! - A synchronous import suspends the lender's store, so [`Lender`] takes the
//!   stream out of its entry and restores it, even if dispatch is cancelled.
//! - An asynchronous import leaves the lender's store running, and it can be
//!   cancelled where no store is at hand to restore into. [`SharedStreams`]
//!   puts the stream behind an [`Owner`] that stays in the entry instead, and
//!   a [`CallLease`] ends the callee's use of it.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Wake, Waker};

use bytes::Bytes;
use futures::future::BoxFuture;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use wasmtime::component::{Resource, ResourceAny, ResourceTable, ResourceTableError, ResourceType};
use wasmtime::{AsContextMut, StoreContextMut};
use wasmtime_wasi::p2::pipe::{ClosedInputStream, ClosedOutputStream};
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{
    DynInputStream, DynOutputStream, InputStream, OutputStream, StreamError, StreamResult,
};

use crate::engine::ctx::SharedCtx;

// All access goes through `pending`. A pending ready future owns the only
// async lock guard. Dropping that future returns the stream synchronously,
// including when cancellation interrupts a blocking read or flush.
pub(super) struct LoanedStream<T> {
    stream: Arc<AsyncMutex<Option<T>>>,
    pending: Mutex<Option<BoxFuture<'static, ()>>>,
    wake: Arc<Readiness>,
}

// Wraps `tokio::sync::Notify` so it can implement `std::task::Wake` for
// polling `Pollable::ready()` on a loaned stream.
#[derive(Default)]
struct Readiness(Notify);

impl Wake for Readiness {
    fn wake(self: Arc<Self>) {
        self.0.notify_waiters();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_waiters();
    }
}

impl<T: Pollable> LoanedStream<T> {
    fn new(stream: T) -> Arc<Self> {
        Arc::new(Self {
            stream: Arc::new(AsyncMutex::new(Some(stream))),
            pending: Mutex::default(),
            wake: Arc::default(),
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> StreamResult<R>) -> StreamResult<R> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.take().is_some() {
            self.wake.0.notify_waiters();
        }
        let mut stream = self.stream.try_lock().map_err(|_| {
            StreamError::Trap(wasmtime::format_err!("stream is still being polled"))
        })?;
        f(stream.as_mut().ok_or(StreamError::Closed)?)
    }

    fn restore(&self, slot: Result<&mut T, ResourceTableError>) -> wasmtime::Result<()> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.take();
        self.wake.0.notify_waiters();
        let stream = self
            .stream
            .try_lock()
            .map_err(|_| wasmtime::format_err!("stream is still being polled during recall"))?
            .take()
            .ok_or_else(|| wasmtime::format_err!("stream already recalled"))?;
        *slot? = stream;
        Ok(())
    }

    /// Take the stream away from every remaining view, which then read it as
    /// closed.
    fn close(&self) -> Option<T> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.take();
        self.wake.0.notify_waiters();
        self.stream.try_lock().ok()?.take()
    }

    /// Wait until the stream is ready, or until `ended` says to stop waiting.
    async fn ready(&self, ended: impl Fn() -> bool + Send) {
        loop {
            let changed = self.wake.0.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if ended() {
                return;
            }
            {
                let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                let future = pending.get_or_insert_with(|| {
                    let stream = self.stream.clone();
                    Box::pin(async move {
                        if let Some(stream) = stream.lock().await.as_mut() {
                            stream.ready().await;
                        }
                    })
                });
                let waker = Waker::from(self.wake.clone());
                if future
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_ready()
                {
                    pending.take();
                    // This poll may have used up the wakeup another view is
                    // waiting for, so have it look for itself.
                    self.wake.0.notify_waiters();
                    return;
                }
            }
            changed.await;
        }
    }
}

/// The callee's view of a lent stream.
pub(super) struct Borrowed<T> {
    loan: Arc<LoanedStream<T>>,
    /// Set once an asynchronous call is over. A synchronous call needs none:
    /// restoring the stream ends the loan.
    ended: Option<Arc<AtomicBool>>,
}

impl<T> Clone for Borrowed<T> {
    fn clone(&self) -> Self {
        Self {
            loan: Arc::clone(&self.loan),
            ended: self.ended.clone(),
        }
    }
}

impl<T: Pollable> Borrowed<T> {
    fn ended(&self) -> bool {
        self.ended
            .as_ref()
            .is_some_and(|ended| ended.load(Ordering::SeqCst))
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> StreamResult<R>) -> StreamResult<R> {
        if self.ended() {
            return Err(StreamError::Closed);
        }
        self.loan.with(f)
    }
}

#[async_trait::async_trait]
impl<T: Pollable> Pollable for Borrowed<T> {
    async fn ready(&mut self) {
        self.loan.ready(|| self.ended()).await;
    }
}

/// The lender's own view of a stream it has lent to an asynchronous call. It
/// takes the stream's place in the table for good, so nothing has to be put
/// back when the call ends or is cancelled.
struct Owner<T: Pollable> {
    view: Borrowed<T>,
    /// Lets [`SharedStreams`] tell whether this view still exists.
    _alive: Arc<()>,
}

impl<T: Pollable> Drop for Owner<T> {
    fn drop(&mut self) {
        // A cancelled callee may keep its view for longer. The stream still
        // closes when its owner drops it.
        drop(self.view.loan.close());
    }
}

#[async_trait::async_trait]
impl<T: Pollable> Pollable for Owner<T> {
    async fn ready(&mut self) {
        self.view.ready().await;
    }
}

#[async_trait::async_trait]
impl InputStream for Owner<DynInputStream> {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        self.view.read(size)
    }
    fn skip(&mut self, size: usize) -> StreamResult<usize> {
        self.view.skip(size)
    }
    async fn cancel(&mut self) {
        if let Some(mut stream) = self.view.loan.close() {
            stream.cancel().await;
        }
    }
}

#[async_trait::async_trait]
impl OutputStream for Owner<DynOutputStream> {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.view.write(bytes)
    }
    fn flush(&mut self) -> StreamResult<()> {
        self.view.flush()
    }
    fn check_write(&mut self) -> StreamResult<usize> {
        self.view.check_write()
    }
    async fn blocking_write_and_flush(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.view.blocking_write_and_flush(bytes).await
    }
    fn write_zeroes(&mut self, count: usize) -> StreamResult<()> {
        self.view.write_zeroes(count)
    }
    async fn cancel(&mut self) {
        if let Some(mut stream) = self.view.loan.close() {
            stream.cancel().await;
        }
    }
}

impl InputStream for Borrowed<DynInputStream> {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        self.with(|s| s.read(size))
    }
    fn skip(&mut self, size: usize) -> StreamResult<usize> {
        self.with(|s| s.skip(size))
    }
}

// The lender and the callee can write at once, from stores on different tasks.
// A permit is only good until the other one writes, so the operations that
// check and then write do both under one lock. A guest that calls `check-write`
// and `write` itself can still lose its permit in between.
#[async_trait::async_trait]
impl OutputStream for Borrowed<DynOutputStream> {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.with(|s| s.write(bytes))
    }
    fn flush(&mut self) -> StreamResult<()> {
        self.with(|s| s.flush())
    }
    fn check_write(&mut self) -> StreamResult<usize> {
        self.with(|s| s.check_write())
    }
    async fn blocking_write_and_flush(&mut self, mut bytes: Bytes) -> StreamResult<()> {
        loop {
            self.ready().await;
            let written = self.with(|stream| {
                let permit = stream.check_write()?;
                if permit == 0 {
                    return Ok(false);
                }
                stream.write(bytes.split_to(bytes.len().min(permit)))?;
                Ok(true)
            })?;
            if !written {
                // The other writer took the permit.
                tokio::task::yield_now().await;
            } else if bytes.is_empty() {
                break;
            }
        }
        // As in the default method, a stream that closes here is not an error.
        let flushed = async {
            self.flush()?;
            loop {
                self.ready().await;
                if self.check_write()? > 0 {
                    return Ok(());
                }
                tokio::task::yield_now().await;
            }
        };
        match flushed.await {
            Err(StreamError::Closed) => Ok(()),
            result => result,
        }
    }
    fn write_zeroes(&mut self, count: usize) -> StreamResult<()> {
        self.with(|stream| stream.write_zeroes(count))
    }
}

#[derive(Clone)]
pub(super) enum NativeStream {
    Input(Borrowed<DynInputStream>),
    Output(Borrowed<DynOutputStream>),
}

/// The streams one asynchronous call has lent. Dropping it, with or without a
/// store at hand, ends the callee's use of them.
#[derive(Default)]
pub(super) struct CallLease {
    ended: Arc<AtomicBool>,
    lent: Vec<NativeStream>,
}

impl Drop for CallLease {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
        for stream in &self.lent {
            let wake = match stream {
                NativeStream::Input(view) => &view.loan.wake,
                NativeStream::Output(view) => &view.loan.wake,
            };
            wake.0.notify_waiters();
        }
    }
}

/// A table entry whose stream was put behind an [`Owner`].
struct SharedEntry<T> {
    loan: Weak<LoanedStream<T>>,
    alive: Weak<()>,
    address: usize,
}

/// The entries of one store's table that hold an [`Owner`], by `rep`, so that
/// lending a stream again reuses its loan instead of wrapping it once more.
#[derive(Default)]
pub(crate) struct SharedStreams {
    inputs: HashMap<u32, SharedEntry<DynInputStream>>,
    outputs: HashMap<u32, SharedEntry<DynOutputStream>>,
}

pub(super) fn address_of<T: ?Sized>(stream: &T) -> usize {
    std::ptr::from_ref(stream).cast::<()>().addr()
}

/// Find or create the loan behind the stream in `slot`.
fn share<T: Pollable>(
    entries: &mut HashMap<u32, SharedEntry<T>>,
    rep: u32,
    slot: &mut T,
    closed: T,
    address: fn(&T) -> usize,
    boxed: fn(Owner<T>) -> T,
) -> Arc<LoanedStream<T>> {
    entries.retain(|_, entry| entry.alive.strong_count() != 0);
    // A guest can drop or transfer the stream and have its `rep` reused. While
    // the view is alive nothing else can have its address, so a match means
    // this slot still holds that view.
    if let Some(entry) = entries.get(&rep)
        && entry.address == address(slot)
        && let Some(loan) = entry.loan.upgrade()
    {
        return loan;
    }
    let loan = LoanedStream::new(std::mem::replace(slot, closed));
    let alive = Arc::new(());
    let entry_alive = Arc::downgrade(&alive);
    *slot = boxed(Owner {
        view: Borrowed {
            loan: Arc::clone(&loan),
            ended: None,
        },
        _alive: alive,
    });
    entries.insert(
        rep,
        SharedEntry {
            loan: Arc::downgrade(&loan),
            alive: entry_alive,
            address: address(slot),
        },
    );
    loan
}

impl SharedStreams {
    /// Lend the stream `any` borrows for the length of `lease`, or `None` if it
    /// is not a borrowed WASI 0.2 stream.
    pub(super) fn lend(
        store: &mut StoreContextMut<'_, SharedCtx>,
        any: ResourceAny,
        lease: &mut CallLease,
    ) -> wasmtime::Result<Option<NativeStream>> {
        if any.owned() {
            return Ok(None);
        }
        let ended = Some(Arc::clone(&lease.ended));
        let stream = if any.ty() == ResourceType::host::<DynInputStream>() {
            let res = any.try_into_resource::<DynInputStream>(store.as_context_mut())?;
            let ctx = store.data_mut();
            let slot = ctx.table.get_mut(&res)?;
            let before = address_of(&**slot);
            let loan = share(
                &mut ctx.shared_native_streams.inputs,
                res.rep(),
                slot,
                Box::new(ClosedInputStream),
                |stream| address_of(&**stream),
                |owner| Box::new(owner),
            );
            ctx.leased_streams.rewrapped(before, address_of(&**slot));
            NativeStream::Input(Borrowed { loan, ended })
        } else if any.ty() == ResourceType::host::<DynOutputStream>() {
            let res = any.try_into_resource::<DynOutputStream>(store.as_context_mut())?;
            let ctx = store.data_mut();
            let slot = ctx.table.get_mut(&res)?;
            let before = address_of(&**slot);
            let loan = share(
                &mut ctx.shared_native_streams.outputs,
                res.rep(),
                slot,
                Box::new(ClosedOutputStream),
                |stream| address_of(&**stream),
                |owner| Box::new(owner),
            );
            ctx.leased_streams.rewrapped(before, address_of(&**slot));
            NativeStream::Output(Borrowed { loan, ended })
        } else {
            return Ok(None);
        };
        lease.lent.push(stream.clone());
        Ok(Some(stream))
    }
}

pub(super) struct Lender<'a> {
    pub(super) store: StoreContextMut<'a, SharedCtx>,
    streams: HashMap<u32, NativeStream>,
}

impl<'a> Lender<'a> {
    pub(super) fn new(store: StoreContextMut<'a, SharedCtx>) -> Self {
        Self {
            store,
            streams: HashMap::new(),
        }
    }

    pub(super) fn capture(&mut self, any: ResourceAny) -> wasmtime::Result<Option<NativeStream>> {
        if any.owned() {
            return Ok(None);
        }
        let table = &mut self.streams;
        if any.ty() == ResourceType::host::<DynInputStream>() {
            let res = any.try_into_resource::<DynInputStream>(self.store.as_context_mut())?;
            let stream = self.store.data_mut().table.get_mut(&res)?;
            Ok(Some(
                table
                    .entry(res.rep())
                    .or_insert_with(|| {
                        NativeStream::Input(Borrowed {
                            loan: LoanedStream::new(std::mem::replace(
                                stream,
                                Box::new(ClosedInputStream),
                            )),
                            ended: None,
                        })
                    })
                    .clone(),
            ))
        } else if any.ty() == ResourceType::host::<DynOutputStream>() {
            let res = any.try_into_resource::<DynOutputStream>(self.store.as_context_mut())?;
            let stream = self.store.data_mut().table.get_mut(&res)?;
            Ok(Some(
                table
                    .entry(res.rep())
                    .or_insert_with(|| {
                        NativeStream::Output(Borrowed {
                            loan: LoanedStream::new(std::mem::replace(
                                stream,
                                Box::new(ClosedOutputStream),
                            )),
                            ended: None,
                        })
                    })
                    .clone(),
            ))
        } else {
            Ok(None)
        }
    }
}

impl Drop for Lender<'_> {
    fn drop(&mut self) {
        let table = &mut self.store.data_mut().table;
        for (rep, stream) in self.streams.drain() {
            let result = match stream {
                NativeStream::Input(view) => {
                    view.loan
                        .restore(table.get_mut(&Resource::<DynInputStream>::new_borrow(rep)))
                }
                NativeStream::Output(view) => {
                    view.loan
                        .restore(table.get_mut(&Resource::<DynOutputStream>::new_borrow(rep)))
                }
            };
            if let Err(error) = result {
                tracing::error!(rep, %error,"failed to restore borrowed WASI stream");
            }
        }
    }
}

pub(crate) struct BorrowSlot {
    stream: NativeStream,
    rep: u32,
}

impl NativeStream {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Input(a), Self::Input(b)) => Arc::ptr_eq(&a.loan, &b.loan),
            (Self::Output(a), Self::Output(b)) => Arc::ptr_eq(&a.loan, &b.loan),
            _ => false,
        }
    }

    pub(super) fn install(
        self,
        store: &mut StoreContextMut<'_, SharedCtx>,
        slots: &mut Vec<BorrowSlot>,
    ) -> wasmtime::Result<ResourceAny> {
        let rep = if let Some(slot) = slots.iter().find(|slot| self.same(&slot.stream)) {
            slot.rep
        } else {
            let table = &mut store.data_mut().table;
            let rep = match &self {
                Self::Input(view) => table.push(Box::new(view.clone()) as DynInputStream)?.rep(),
                Self::Output(view) => table.push(Box::new(view.clone()) as DynOutputStream)?.rep(),
            };
            slots.push(BorrowSlot {
                stream: self.clone(),
                rep,
            });
            rep
        };
        match self {
            Self::Input(_) => {
                Resource::<DynInputStream>::new_borrow(rep).try_into_resource_any(store)
            }
            Self::Output(_) => {
                Resource::<DynOutputStream>::new_borrow(rep).try_into_resource_any(store)
            }
        }
    }
}

impl BorrowSlot {
    // A retained destination pollable still names this slot. Keep it until
    // its last child is dropped, then reclaim it at the next call boundary.
    pub(crate) fn reap(table: &mut ResourceTable, slots: &mut Vec<Self>) {
        slots.retain(|slot| {
            let result = match slot.stream {
                NativeStream::Input(_) => table
                    .delete(Resource::<DynInputStream>::new_own(slot.rep))
                    .map(drop),
                NativeStream::Output(_) => table
                    .delete(Resource::<DynOutputStream>::new_own(slot.rep))
                    .map(drop),
            };
            matches!(result, Err(ResourceTableError::HasChildren))
        });
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::engine::ctx::Ctx;
    use futures::FutureExt as _;
    use wasmtime::Store;
    use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
    use wasmtime_wasi_io::poll::subscribe;

    fn store() -> Store<SharedCtx> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        Store::new(
            &wasmtime::Engine::default(),
            SharedCtx::new(Ctx::builder("workload", "test").build()),
        )
    }

    #[test]
    fn borrowed_streams_use_original_io_and_restore_both_tables() -> wasmtime::Result<()> {
        let mut source = store();
        let mut destination = store();
        let pipe = MemoryOutputPipe::new(4);
        let parent = source.data_mut().table.push(())?;
        let output = source
            .data_mut()
            .table
            .push_child(Box::new(pipe.clone()) as DynOutputStream, &parent)?;
        let input = source
            .data_mut()
            .table
            .push(Box::new(MemoryInputPipe::new(&b"abc"[..])) as DynInputStream)?;
        let child = subscribe(
            &mut source.data_mut().table,
            Resource::<DynOutputStream>::new_borrow(output.rep()),
        )?;
        let mut lender = Lender::new(source.as_context_mut());
        let mut slots = Vec::new();
        let mut seen = None;
        for _ in 0..2 {
            let handle = Resource::<DynOutputStream>::new_borrow(output.rep())
                .try_into_resource_any(&mut lender.store)?;
            let borrowed = lender
                .capture(handle)?
                .unwrap()
                .install(&mut destination.as_context_mut(), &mut slots)?;
            let borrowed = borrowed.try_into_resource::<DynOutputStream>(&mut destination)?;
            if let Some(rep) = seen.replace(borrowed.rep()) {
                assert_eq!(rep, borrowed.rep());
            }
            let writer = destination.data_mut().table.get_mut(&borrowed)?;
            assert!(writer.check_write()? >= 2);
            writer.write(Bytes::from_static(b"ab"))?;
            writer.flush()?;
        }
        let handle = Resource::<DynInputStream>::new_borrow(input.rep())
            .try_into_resource_any(&mut lender.store)?;
        let borrowed = lender
            .capture(handle)?
            .unwrap()
            .install(&mut destination.as_context_mut(), &mut slots)?;
        let reader = borrowed.try_into_resource::<DynInputStream>(&mut destination)?;
        assert_eq!(
            destination.data_mut().table.get_mut(&reader)?.read(2)?,
            b"ab"[..]
        );
        let destination_pollable = subscribe(&mut destination.data_mut().table, reader)?;
        BorrowSlot::reap(&mut destination.data_mut().table, &mut slots);
        assert_eq!(slots.len(), 1);
        drop(lender);
        assert_eq!(pipe.contents(), b"abab"[..]);
        assert_eq!(source.data_mut().table.get_mut(&input)?.read(1)?, b"c"[..]);
        assert_eq!(source.data().table.iter_children(&parent)?.count(), 1);
        assert_eq!(source.data().table.iter_children(&output)?.count(), 1);
        source.data_mut().table.delete(child)?;
        source.data_mut().table.delete(output)?;
        source.data_mut().table.delete(input)?;
        source.data_mut().table.delete(parent)?;
        destination.data_mut().table.delete(destination_pollable)?;
        BorrowSlot::reap(&mut destination.data_mut().table, &mut slots);
        assert!(destination.data().table.is_empty());
        assert!(source.data().table.is_empty());
        Ok(())
    }

    /// Lend `stream` to an asynchronous call and install it in `destination`.
    fn lend(
        source: &mut Store<SharedCtx>,
        destination: &mut Store<SharedCtx>,
        stream: &Resource<DynOutputStream>,
        lease: &mut CallLease,
        slots: &mut Vec<BorrowSlot>,
    ) -> wasmtime::Result<Resource<DynOutputStream>> {
        let handle = Resource::<DynOutputStream>::new_borrow(stream.rep())
            .try_into_resource_any(&mut *source)?;
        SharedStreams::lend(&mut source.as_context_mut(), handle, lease)?
            .unwrap()
            .install(&mut destination.as_context_mut(), slots)?
            .try_into_resource::<DynOutputStream>(destination)
    }

    fn write(
        store: &mut Store<SharedCtx>,
        stream: &Resource<DynOutputStream>,
        bytes: &'static [u8],
    ) -> StreamResult<()> {
        let stream = store.data_mut().table.get_mut(stream).unwrap();
        stream.write(Bytes::from_static(bytes))
    }

    #[test]
    fn asynchronous_loans_overlap_and_end_without_a_store() -> wasmtime::Result<()> {
        let mut source = store();
        let mut destination = store();
        let pipe = MemoryOutputPipe::new(16);
        let output = source
            .data_mut()
            .table
            .push(Box::new(pipe.clone()) as DynOutputStream)?;
        let child = subscribe(
            &mut source.data_mut().table,
            Resource::<DynOutputStream>::new_borrow(output.rep()),
        )?;
        let (mut first, mut second) = (CallLease::default(), CallLease::default());
        let mut slots = [Vec::new(), Vec::new()];
        let one = lend(
            &mut source,
            &mut destination,
            &output,
            &mut first,
            &mut slots[0],
        )?;
        let two = lend(
            &mut source,
            &mut destination,
            &output,
            &mut second,
            &mut slots[1],
        )?;
        assert_eq!(source.data().shared_native_streams.outputs.len(), 1);

        write(&mut destination, &one, b"1").unwrap();
        write(&mut destination, &two, b"2").unwrap();
        // The lender's store runs during an asynchronous call.
        write(&mut source, &output, b"s").unwrap();
        // Calls end in any order, and a cancelled one has no store to use.
        drop(first);
        assert!(matches!(
            write(&mut destination, &one, b"x"),
            Err(StreamError::Closed)
        ));
        write(&mut destination, &two, b"2").unwrap();
        drop(second);
        write(&mut source, &output, b"s").unwrap();
        assert_eq!(pipe.contents(), b"12s2s"[..]);

        // Lending again does not wrap the stream again.
        let mut third = CallLease::default();
        let mut more = Vec::new();
        let three = lend(
            &mut source,
            &mut destination,
            &output,
            &mut third,
            &mut more,
        )?;
        assert_eq!(source.data().shared_native_streams.outputs.len(), 1);
        // The owner's drop closes the stream under a view that outlives it.
        source.data_mut().table.delete(child)?;
        let rep = output.rep();
        drop(source.data_mut().table.delete(output)?);
        assert!(matches!(
            write(&mut destination, &three, b"x"),
            Err(StreamError::Closed)
        ));

        // A new stream under the same `rep` is not mistaken for the old one.
        let other = MemoryOutputPipe::new(16);
        let reused = source
            .data_mut()
            .table
            .push(Box::new(other.clone()) as DynOutputStream)?;
        assert_eq!(reused.rep(), rep);
        let mut fourth = CallLease::default();
        let four = lend(
            &mut source,
            &mut destination,
            &reused,
            &mut fourth,
            &mut more,
        )?;
        write(&mut destination, &four, b"new").unwrap();
        assert_eq!(other.contents(), b"new"[..]);
        Ok(())
    }

    /// Permits one write at a time and, like the WASI streams, traps on a write
    /// made without a permit.
    #[derive(Clone, Default)]
    struct OneAtATime(Arc<Mutex<(bool, usize)>>);

    #[async_trait::async_trait]
    impl Pollable for OneAtATime {
        async fn ready(&mut self) {
            tokio::task::yield_now().await;
            self.0.lock().unwrap().0 = false;
        }
    }

    impl OutputStream for OneAtATime {
        fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
            let mut state = self.0.lock().unwrap();
            if std::mem::replace(&mut state.0, true) {
                return Err(StreamError::trap("write not permitted while flush pending"));
            }
            state.1 += bytes.len();
            Ok(())
        }
        fn flush(&mut self) -> StreamResult<()> {
            Ok(())
        }
        fn check_write(&mut self) -> StreamResult<usize> {
            Ok(usize::from(!self.0.lock().unwrap().0))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_lender_and_the_callee_can_write_at_once() -> wasmtime::Result<()> {
        let mut source = store();
        let mut destination = store();
        let sink = OneAtATime::default();
        let output = source
            .data_mut()
            .table
            .push(Box::new(sink.clone()) as DynOutputStream)?;
        let mut lease = CallLease::default();
        let mut slots = Vec::new();
        let lent = lend(
            &mut source,
            &mut destination,
            &output,
            &mut lease,
            &mut slots,
        )?;
        let writers = [(source, output), (destination, lent)].map(|(mut store, stream)| {
            tokio::spawn(async move {
                let view = store.data_mut().table.get_mut(&stream).unwrap();
                for _ in 0..200 {
                    view.blocking_write_and_flush(Bytes::from_static(b"abc"))
                        .await
                        .unwrap();
                }
                store
            })
        });
        // Dropping the lender's store closes the stream, so whichever writer
        // finishes first has to keep its store until the other is done.
        let mut stores = Vec::new();
        for writer in writers {
            stores.push(
                tokio::time::timeout(std::time::Duration::from_secs(10), writer)
                    .await
                    .unwrap()?,
            );
        }
        assert_eq!(sink.0.lock().unwrap().1, 2 * 200 * 3);
        Ok(())
    }

    #[tokio::test]
    async fn ending_an_asynchronous_loan_wakes_only_the_callee() -> wasmtime::Result<()> {
        let mut source = store();
        let mut destination = store();
        let stream = source
            .data_mut()
            .table
            .push(Box::new(Blocked) as DynOutputStream)?;
        let mut lease = CallLease::default();
        let mut slots = Vec::new();
        let lent = lend(
            &mut source,
            &mut destination,
            &stream,
            &mut lease,
            &mut slots,
        )?;
        let mut callee = destination.data_mut().table.get_mut(&lent)?.ready();
        let mut caller = source.data_mut().table.get_mut(&stream)?.ready();
        assert!(callee.as_mut().now_or_never().is_none());
        assert!(caller.as_mut().now_or_never().is_none());
        drop(lease);
        tokio::time::timeout(std::time::Duration::from_secs(2), callee)
            .await
            .unwrap();
        assert!(caller.as_mut().now_or_never().is_none());
        Ok(())
    }

    struct Blocked;
    #[async_trait::async_trait]
    impl Pollable for Blocked {
        async fn ready(&mut self) {
            std::future::pending().await
        }
    }
    impl OutputStream for Blocked {
        fn write(&mut self, _: Bytes) -> StreamResult<()> {
            unreachable!()
        }
        fn flush(&mut self) -> StreamResult<()> {
            Ok(())
        }
        fn check_write(&mut self) -> StreamResult<usize> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn cancelling_a_loan_wakes_the_waiter_and_restores_the_lender() -> wasmtime::Result<()> {
        let mut source = store();
        let mut destination = store();
        let stream = source
            .data_mut()
            .table
            .push(Box::new(Blocked) as DynOutputStream)?;
        let handle = Resource::<DynOutputStream>::new_borrow(stream.rep())
            .try_into_resource_any(&mut source)?;
        let mut lender = Lender::new(source.as_context_mut());
        let mut slots = Vec::new();
        let borrowed = lender
            .capture(handle)?
            .unwrap()
            .install(&mut destination.as_context_mut(), &mut slots)?;
        let borrowed = borrowed.try_into_resource::<DynOutputStream>(&mut destination)?;
        let writer = destination.data_mut().table.get_mut(&borrowed)?;
        assert_eq!(writer.check_write()?, 0);
        {
            let mut ready = writer.ready();
            assert!(ready.as_mut().now_or_never().is_none());
            drop(lender);
            tokio::time::timeout(std::time::Duration::from_secs(2), ready)
                .await
                .unwrap();
        }
        assert!(matches!(writer.check_write(), Err(StreamError::Closed)));
        assert_eq!(source.data_mut().table.get_mut(&stream)?.check_write()?, 0);
        source.data_mut().table.delete(stream)?;
        BorrowSlot::reap(&mut destination.data_mut().table, &mut slots);
        assert!(source.data().table.is_empty());
        assert!(destination.data().table.is_empty());
        Ok(())
    }
}
