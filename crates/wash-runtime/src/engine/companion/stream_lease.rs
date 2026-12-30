//! Owned WASI 0.2 streams that leave the companion store that produced them.
//!
//! Such a stream can depend on its store: on a task the store drives, or on a
//! table entry whose drop closes it. Whoever holds the stream therefore holds
//! a lease on the store, as the pump of a WASIp3 stream does.
//!
//! The lease ends when the stream is dropped. It also ends when the stream is
//! handed back to its own store, which would otherwise keep itself alive.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;
use wasmtime::component::{Resource, ResourceTableError};
use wasmtime::error::Context as _;
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{
    DynInputStream, DynOutputStream, InputStream, OutputStream, StreamResult,
};

use super::CompanionEndpoint;
use crate::engine::ctx::SharedCtx;

/// The store a stream depends on, or nothing while the stream is in it.
pub(super) struct StoreLease(Mutex<Option<Arc<CompanionEndpoint>>>);

impl StoreLease {
    fn replace(&self, owner: Option<Arc<CompanionEndpoint>>) {
        let previous = {
            let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, owner)
        };
        // May end the store, which must not happen under the lock.
        drop(previous);
    }

    fn is_held(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn is_for(&self, endpoint: &Arc<CompanionEndpoint>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, endpoint))
    }
}

/// A stream together with its lease. Fields drop in order, so the stream goes
/// before the store it depends on.
struct Leased<T> {
    stream: T,
    _lease: Arc<StoreLease>,
}

#[async_trait::async_trait]
impl<T: Pollable> Pollable for Leased<T> {
    async fn ready(&mut self) {
        self.stream.ready().await;
    }
}

#[async_trait::async_trait]
impl InputStream for Leased<DynInputStream> {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        self.stream.read(size)
    }
    async fn blocking_read(&mut self, size: usize) -> StreamResult<Bytes> {
        self.stream.blocking_read(size).await
    }
    fn skip(&mut self, count: usize) -> StreamResult<usize> {
        self.stream.skip(count)
    }
    async fn blocking_skip(&mut self, count: usize) -> StreamResult<usize> {
        self.stream.blocking_skip(count).await
    }
    async fn cancel(&mut self) {
        self.stream.cancel().await;
    }
}

#[async_trait::async_trait]
impl OutputStream for Leased<DynOutputStream> {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> StreamResult<()> {
        self.stream.flush()
    }
    fn check_write(&mut self) -> StreamResult<usize> {
        self.stream.check_write()
    }
    async fn blocking_write_and_flush(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.stream.blocking_write_and_flush(bytes).await
    }
    fn write_zeroes(&mut self, count: usize) -> StreamResult<()> {
        self.stream.write_zeroes(count)
    }
    async fn write_ready(&mut self) -> StreamResult<usize> {
        self.stream.write_ready().await
    }
    async fn cancel(&mut self) {
        self.stream.cancel().await;
    }
}

/// The leased streams in one store's table, by the address of the boxed stream.
///
/// A table entry is a `dyn` stream, so its lease cannot be read back from it.
/// Only the [`Leased`] box, and an [`OwnedStream`] carrying that box, own its
/// lease: while the lease can be upgraded, the box exists and nothing else can
/// have its address.
#[derive(Default)]
pub(crate) struct LeasedStreams(HashMap<usize, Weak<StoreLease>>);

impl LeasedStreams {
    fn find(&self, address: usize) -> Option<Arc<StoreLease>> {
        self.0.get(&address)?.upgrade()
    }

    fn insert(&mut self, address: usize, lease: &Arc<StoreLease>) {
        self.0.retain(|_, lease| lease.strong_count() != 0);
        self.0.insert(address, Arc::downgrade(lease));
    }

    /// Follow a stream that was put inside another box in the same table.
    pub(super) fn rewrapped(&mut self, from: usize, to: usize) {
        if from != to
            && let Some(lease) = self.0.remove(&from)
        {
            self.0.insert(to, lease);
        }
    }
}

/// A WASI 0.2 stream type, as a table holds it.
pub(super) trait NativeStreamBox: Pollable + Sized {
    fn address(&self) -> usize;
    fn leased(self, lease: Arc<StoreLease>) -> Self;
}

macro_rules! native_stream_box {
    ($($stream:ty),*) => {$(
        impl NativeStreamBox for $stream {
            fn address(&self) -> usize {
                super::native_stream::address_of(&**self)
            }
            fn leased(self, lease: Arc<StoreLease>) -> Self {
                Box::new(Leased {
                    stream: self,
                    _lease: lease,
                })
            }
        }
    )*};
}
native_stream_box!(DynInputStream, DynOutputStream);

/// An owned stream on its way from one store to another.
pub(super) struct OwnedStream<T> {
    stream: T,
    lease: Option<Arc<StoreLease>>,
}

impl<T: NativeStreamBox> OwnedStream<T> {
    /// Take a stream out of its table, leasing the companion it leaves unless
    /// it already depends on another one.
    pub(super) fn take(ctx: &mut SharedCtx, stream: Resource<T>) -> wasmtime::Result<Self> {
        let mut stream = ctx.table.delete(stream).map_err(|error| match error {
            ResourceTableError::HasChildren => wasmtime::format_err!(
                "cannot pass an owned stream to another component while a resource \
                 obtained from it, such as a pollable, is still held"
            ),
            error => wasmtime::Error::from(error).context("owned native stream not found in table"),
        })?;
        let mut lease = ctx.leased_streams.find(stream.address());
        if let Some(endpoint) = own_endpoint(ctx) {
            match &lease {
                Some(lease) if lease.is_held() => {}
                Some(lease) => lease.replace(Some(endpoint)),
                None => {
                    let new = Arc::new(StoreLease(Mutex::new(Some(endpoint))));
                    stream = stream.leased(Arc::clone(&new));
                    lease = Some(new);
                }
            }
        }
        Ok(Self { stream, lease })
    }

    pub(super) fn install(self, ctx: &mut SharedCtx) -> wasmtime::Result<Resource<T>> {
        if let Some(lease) = &self.lease {
            if own_endpoint(ctx).is_some_and(|endpoint| lease.is_for(&endpoint)) {
                lease.replace(None);
            }
            ctx.leased_streams.insert(self.stream.address(), lease);
        }
        ctx.table
            .push(self.stream)
            .context("failed to push native stream into table")
    }
}

/// The endpoint of the store `ctx` belongs to, if it is a companion.
fn own_endpoint(ctx: &SharedCtx) -> Option<Arc<CompanionEndpoint>> {
    ctx.payload_owner.as_ref()?.endpoint.upgrade()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::engine::ctx::Ctx;
    use wasmtime_wasi::p2::pipe::MemoryInputPipe;

    #[test]
    fn a_stream_with_a_live_pollable_says_why_it_cannot_move() -> wasmtime::Result<()> {
        #[cfg(feature = "wasi-tls")]
        crate::init_crypto();
        let mut ctx = SharedCtx::new(Ctx::builder("test", "caller").build());
        let stream: DynInputStream = Box::new(MemoryInputPipe::new(&b"x"[..]));
        let stream = ctx.table.push(stream)?;
        let borrow = Resource::<DynInputStream>::new_borrow(stream.rep());
        let _pollable = wasmtime_wasi_io::poll::subscribe(&mut ctx.table, borrow)?;
        let Err(error) = OwnedStream::take(&mut ctx, stream) else {
            panic!("a stream left its table while a pollable depended on it");
        };
        assert!(format!("{error:#}").contains("pollable"), "{error:#}");
        Ok(())
    }
}
