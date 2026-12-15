//! Scoped WASI stream borrows for synchronous imports. The lender's store is
//! suspended for the call. Keep the stream's table entry (and any subscribed
//! pollables) in place, and restore the stream even if dispatch is cancelled.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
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
}

struct Borrowed<T>(Arc<LoanedStream<T>>);

#[async_trait::async_trait]
impl<T: Pollable> Pollable for Borrowed<T> {
    async fn ready(&mut self) {
        let loan = &self.0;
        loop {
            let changed = loan.wake.0.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut pending = loan.pending.lock().unwrap_or_else(|e| e.into_inner());
                let future = pending.get_or_insert_with(|| {
                    let stream = loan.stream.clone();
                    Box::pin(async move {
                        if let Some(stream) = stream.lock().await.as_mut() {
                            stream.ready().await;
                        }
                    })
                });
                let waker = Waker::from(loan.wake.clone());
                if future
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_ready()
                {
                    pending.take();
                    return;
                }
            }
            changed.await;
        }
    }
}

impl InputStream for Borrowed<DynInputStream> {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        self.0.with(|s| s.read(size))
    }
    fn skip(&mut self, size: usize) -> StreamResult<usize> {
        self.0.with(|s| s.skip(size))
    }
}

impl OutputStream for Borrowed<DynOutputStream> {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.0.with(|s| s.write(bytes))
    }
    fn flush(&mut self) -> StreamResult<()> {
        self.0.with(|s| s.flush())
    }
    fn check_write(&mut self) -> StreamResult<usize> {
        self.0.with(|s| s.check_write())
    }
}

#[derive(Clone)]
pub(super) enum NativeStream {
    Input(Arc<LoanedStream<DynInputStream>>),
    Output(Arc<LoanedStream<DynOutputStream>>),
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
                        NativeStream::Input(LoanedStream::new(std::mem::replace(
                            stream,
                            Box::new(ClosedInputStream),
                        )))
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
                        NativeStream::Output(LoanedStream::new(std::mem::replace(
                            stream,
                            Box::new(ClosedOutputStream),
                        )))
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
                NativeStream::Input(loan) => {
                    loan.restore(table.get_mut(&Resource::<DynInputStream>::new_borrow(rep)))
                }
                NativeStream::Output(loan) => {
                    loan.restore(table.get_mut(&Resource::<DynOutputStream>::new_borrow(rep)))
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
            (Self::Input(a), Self::Input(b)) => Arc::ptr_eq(a, b),
            (Self::Output(a), Self::Output(b)) => Arc::ptr_eq(a, b),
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
                Self::Input(loan) => table
                    .push(Box::new(Borrowed(loan.clone())) as DynInputStream)?
                    .rep(),
                Self::Output(loan) => table
                    .push(Box::new(Borrowed(loan.clone())) as DynOutputStream)?
                    .rep(),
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
