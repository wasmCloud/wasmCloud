//! Pumps for payloads described by a guest's component type at runtime.

use super::{
    relocate::{self, Relocated, ValFactory},
    stream_pump::Done,
};
use crate::engine::ctx::SharedCtx;
use futures::{
    StreamExt,
    channel::{mpsc, oneshot},
};
use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, ready},
};
use wasmtime::{
    AsContextMut, StoreContextMut,
    component::{
        Destination, FutureAny, FutureConsumer, FutureProducer, Source, StreamAny, StreamConsumer,
        StreamProducer, StreamResult, Type, Val,
    },
};

type Lease = Arc<oneshot::Sender<()>>;

// Closing either end releases the outer pump. A nested pump keeps its own
// lease until values lifted from this source have also drained.
struct End(Arc<Mutex<Option<Lease>>>);
impl Drop for End {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

struct Consumer {
    tx: mpsc::Sender<Relocated>,
    ty: Type,
    end: End,
}
struct Producer {
    rx: mpsc::Receiver<Relocated>,
    _end: End,
}
fn channel(ty: Type) -> (Consumer, Producer, Done) {
    let (tx, rx) = mpsc::channel(1);
    let (lease, done) = oneshot::channel();
    let end = Arc::new(Mutex::new(Some(Arc::new(lease))));
    (
        Consumer {
            tx,
            ty,
            end: End(end.clone()),
        },
        Producer { rx, _end: End(end) },
        done,
    )
}

impl StreamConsumer<SharedCtx> for Consumer {
    type Item = Val;
    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<SharedCtx>,
        mut source: Source<'_, Val>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.get_mut();
        if source.remaining(&mut store)? == 0 {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match this.tx.poll_ready(cx) {
            Poll::Ready(Err(_)) => return Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Ok(())) => {}
        }
        let lease = this.end.0.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Some(lease) = lease else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        let mut value = None;
        source.read_values(&mut store, &mut value)?;
        let mut dones = Vec::new();
        let item = relocate::extract(
            store.as_context_mut(),
            &value.ok_or_else(|| wasmtime::format_err!("missing stream item"))?,
            &this.ty,
            &mut dones,
        )?;
        if !dones.is_empty() {
            tokio::spawn(async move {
                let _lease = lease;
                for done in dones {
                    let _ = done.await;
                }
            });
        }
        Poll::Ready(Ok(if this.tx.start_send(item).is_ok() {
            StreamResult::Completed
        } else {
            StreamResult::Dropped
        }))
    }
}
impl FutureConsumer<SharedCtx> for Consumer {
    type Item = Val;
    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<SharedCtx>,
        source: Source<'_, Val>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        ready!(StreamConsumer::poll_consume(
            self, cx, store, source, finish
        ))?;
        Poll::Ready(Ok(()))
    }
}
impl FutureProducer<SharedCtx> for Producer {
    type Item = Val;
    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<SharedCtx>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Val>>> {
        match self.rx.poll_next_unpin(cx) {
            Poll::Ready(Some(item)) => Poll::Ready(relocate::inject(store, item).map(Some)),
            Poll::Ready(None) => Poll::Ready(Err(wasmtime::format_err!(
                "future producer dropped before delivering its value"
            ))),
            Poll::Pending if finish => Poll::Ready(Ok(None)),
            Poll::Pending => Poll::Pending,
        }
    }
}
impl StreamProducer<SharedCtx> for Producer {
    type Item = Val;
    type Buffer = Option<Val>;
    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<SharedCtx>,
        mut dst: Destination<'_, Val, Option<Val>>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if dst.remaining(&mut store)? == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.rx.poll_next_unpin(cx) {
            Poll::Ready(Some(item)) => {
                dst.set_buffer(Some(relocate::inject(store, item)?));
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(None) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}
pub(super) fn stream(
    mut store: StoreContextMut<SharedCtx>,
    any: StreamAny,
    ty: &Type,
) -> wasmtime::Result<(ValFactory, Done)> {
    if let Some((factory, drained)) = any.relay_host_values(store.as_context_mut())? {
        let (sender, done) = oneshot::channel();
        tokio::spawn(async move {
            drained.await;
            let _ = sender.send(());
        });
        return Ok((Box::new(move |dst| factory(dst).map(Val::Stream)), done));
    }
    let (consumer, producer, done) = channel(ty.clone());
    any.pipe_typed_values(store, ty.clone(), consumer)?;
    let ty = ty.clone();
    Ok((
        Box::new(move |dst| Ok(Val::Stream(StreamAny::new_values(dst, ty, producer)?))),
        done,
    ))
}
pub(super) fn future(
    mut store: StoreContextMut<SharedCtx>,
    any: FutureAny,
    ty: &Type,
) -> wasmtime::Result<(ValFactory, Done)> {
    if let Some((factory, drained)) = any.relay_host_values(store.as_context_mut())? {
        let (sender, done) = oneshot::channel();
        tokio::spawn(async move {
            drained.await;
            let _ = sender.send(());
        });
        return Ok((Box::new(move |dst| factory(dst).map(Val::Future)), done));
    }
    let (consumer, producer, done) = channel(ty.clone());
    any.pipe_typed_values(store, ty.clone(), consumer)?;
    let ty = ty.clone();
    Ok((
        Box::new(move |dst| Ok(Val::Future(FutureAny::new_values(dst, ty, producer)?))),
        done,
    ))
}
