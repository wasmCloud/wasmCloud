//! Canonical operations for the store-local component-model error-context table.

use std::sync::Arc;

use tokio::sync::OnceCell;
use wasmtime::component::{
    Accessor, Component, ErrorContext, InstancePre, Linker, Type, TypedFunc, types::ComponentItem,
};
use wasmtime::{AsContextMut, Store};

use crate::engine::ctx::SharedCtx;

#[derive(Clone, Default)]
pub(crate) struct Adapter(Arc<OnceCell<InstancePre<SharedCtx>>>);

#[derive(Clone, Copy)]
pub(crate) struct Operations {
    read: TypedFunc<(ErrorContext,), (String,)>,
    make: TypedFunc<(String,), (ErrorContext,)>,
}

impl Adapter {
    pub(crate) fn for_component(component: &Component) -> Option<Self> {
        let engine = component.engine();
        let uses = |item: ComponentItem| match item {
            ComponentItem::ComponentFunc(f) => {
                f.params().any(|(_, ty)| contains(ty)) || f.results().any(contains)
            }
            _ => false,
        };
        let world = component.component_type();
        world
            .imports(engine)
            .chain(world.exports(engine))
            .any(|(_, item)| match item.ty {
                ComponentItem::ComponentInstance(instance) => {
                    instance.exports(engine).any(|(_, field)| uses(field.ty))
                }
                other => uses(other),
            })
            .then(Self::default)
    }

    pub(crate) async fn install(&self, store: &mut Store<SharedCtx>) -> wasmtime::Result<()> {
        if store.data().error_context.is_some() {
            return Ok(());
        }
        let engine = store.engine().clone();
        let pre = self
            .0
            .get_or_try_init(|| async {
                tokio::task::spawn_blocking(move || {
                    let component = Component::from_binary(
                        &engine,
                        include_bytes!(concat!(env!("OUT_DIR"), "/error_context.wasm")),
                    )?;
                    Linker::new(&engine).instantiate_pre(&component)
                })
                .await
                .map_err(|error| wasmtime::format_err!("error-context compiler stopped: {error}"))?
            })
            .await?;
        let instance = pre.instantiate_async(&mut *store).await?;
        let operations = Operations {
            read: instance.get_typed_func(&mut *store, "read")?,
            make: instance.get_typed_func(&mut *store, "make")?,
        };
        store.data_mut().error_context = Some(operations);
        Ok(())
    }
}

fn contains(ty: Type) -> bool {
    match ty {
        Type::ErrorContext => true,
        Type::Future(f) => f.ty().is_some_and(contains),
        Type::Stream(s) => s.ty().is_some_and(contains),
        Type::Option(o) => contains(o.ty()),
        Type::List(l) => contains(l.ty()),
        Type::FixedLengthList(l) => contains(l.ty()),
        Type::Record(r) => r.fields().any(|f| contains(f.ty)),
        Type::Tuple(t) => t.types().any(contains),
        Type::Variant(v) => v.cases().any(|c| c.ty.is_some_and(contains)),
        Type::Result(r) => r.ok().is_some_and(contains) || r.err().is_some_and(contains),
        Type::Map(m) => contains(m.key()) || contains(m.value()),
        _ => false,
    }
}

impl Operations {
    pub(super) fn in_store(
        mut store: impl AsContextMut<Data = SharedCtx>,
    ) -> wasmtime::Result<Self> {
        store
            .as_context_mut()
            .data()
            .error_context
            .ok_or_else(|| wasmtime::format_err!("missing canonical error-context adapter"))
    }

    pub(super) async fn read(
        self,
        accessor: &Accessor<SharedCtx>,
        value: ErrorContext,
    ) -> wasmtime::Result<String> {
        Ok(self.read.call_concurrent(accessor, (value,)).await?.0)
    }

    pub(super) async fn make(
        self,
        accessor: &Accessor<SharedCtx>,
        message: String,
    ) -> wasmtime::Result<ErrorContext> {
        Ok(self.make.call_concurrent(accessor, (message,)).await?.0)
    }
}

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use super::{relocate::ValFactory, stream_pump::Done};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
};
use wasmtime::{
    StoreContextMut,
    component::{
        Destination, FutureAny, FutureConsumer, FutureProducer, FutureReader, Source, StreamAny,
        StreamConsumer, StreamProducer, StreamReader, StreamResult, Val,
    },
};

pub(crate) type Message = oneshot::Receiver<wasmtime::Result<String>>;

pub(super) fn capture(
    store: StoreContextMut<SharedCtx>,
    value: ErrorContext,
) -> wasmtime::Result<(Message, Done)> {
    let (lease, done) = oneshot::channel::<()>();
    let message = read_with_lease(store, value, lease)?;
    Ok((message, done))
}

fn read_with_lease(
    mut store: StoreContextMut<SharedCtx>,
    value: ErrorContext,
    lease: impl Send + Sync + 'static,
) -> wasmtime::Result<Message> {
    let ops = Operations::in_store(store.as_context_mut())?;
    let (tx, rx) = oneshot::channel();
    store.spawn(async move |access| {
        // Reading also releases the canonical handle in its owning store.
        let result = ops.read(access, value).await;
        let _ = tx.send(result);
        drop(lease);
        Ok(())
    })?;
    Ok(rx)
}

pub(super) async fn restore(
    accessor: &Accessor<SharedCtx>,
    message: &mut Message,
) -> wasmtime::Result<ErrorContext> {
    let text = message
        .await
        .map_err(|_| wasmtime::format_err!("source stopped before reading error context"))??;
    let ops = accessor.with(|mut access| Operations::in_store(&mut access))?;
    ops.make(accessor, text).await
}

struct Consumer {
    messages: mpsc::Sender<Message>,
    lifetime: Arc<oneshot::Sender<()>>,
}

struct Producer {
    messages: mpsc::Receiver<Message>,
    pending: Option<oneshot::Receiver<wasmtime::Result<ErrorContext>>>,
    _cancel: oneshot::Sender<()>,
}

fn channel() -> (Consumer, Producer, Done) {
    let (tx, rx) = mpsc::channel(0);
    let (finished, done) = oneshot::channel();
    let (cancel, cancelled) = oneshot::channel();
    let lifetime = Arc::new(finished);
    let (retired, retirement) = oneshot::channel();
    tokio::spawn(async move {
        // Either endpoint can end a blocked transfer.
        tokio::select! {
            _ = cancelled => {}
            _ = done => {}
        }
        let _ = retired.send(());
    });
    (
        Consumer {
            messages: tx,
            lifetime,
        },
        Producer {
            messages: rx,
            pending: None,
            _cancel: cancel,
        },
        retirement,
    )
}

impl StreamConsumer<SharedCtx> for Consumer {
    type Item = ErrorContext;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<SharedCtx>,
        mut source: Source<'_, ErrorContext>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.get_mut();
        if source.remaining(&mut store)? == 0 {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match this.messages.poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(_)) => return Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
        }
        let mut value = None;
        source.read(&mut store, &mut value)?;
        let value = value.ok_or_else(|| wasmtime::format_err!("missing error-context value"))?;
        let message = read_with_lease(store, value, this.lifetime.clone())?;
        Poll::Ready(Ok(if this.messages.start_send(message).is_ok() {
            StreamResult::Completed
        } else {
            StreamResult::Dropped
        }))
    }
}

impl FutureConsumer<SharedCtx> for Consumer {
    type Item = ErrorContext;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<SharedCtx>,
        source: Source<'_, ErrorContext>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        ready!(StreamConsumer::poll_consume(
            self, cx, store, source, finish
        ))?;
        Poll::Ready(Ok(()))
    }
}

impl Producer {
    fn poll_value(
        &mut self,
        cx: &mut Context<'_>,
        store: StoreContextMut<SharedCtx>,
    ) -> Poll<wasmtime::Result<Option<ErrorContext>>> {
        if self.pending.is_none() {
            let Some(mut message) = ready!(self.messages.poll_next_unpin(cx)) else {
                return Poll::Ready(Ok(None));
            };
            let (tx, rx) = oneshot::channel();
            store.spawn(async move |accessor| {
                let result = restore(accessor, &mut message).await;
                let _ = tx.send(result);
                Ok(())
            })?;
            self.pending = Some(rx);
        }
        let Some(pending) = &mut self.pending else {
            return Poll::Ready(Err(wasmtime::format_err!(
                "missing error-context conversion"
            )));
        };
        let result = ready!(pending.poll_unpin(cx));
        self.pending = None;
        Poll::Ready(
            result
                .map_err(|_| {
                    wasmtime::format_err!("destination stopped while making error context")
                })?
                .map(Some),
        )
    }
}

impl StreamProducer<SharedCtx> for Producer {
    type Item = ErrorContext;
    type Buffer = Option<ErrorContext>;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<SharedCtx>,
        mut dst: Destination<'_, ErrorContext, Option<ErrorContext>>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if dst.remaining(&mut store)? == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.poll_value(cx, store) {
            Poll::Ready(Ok(Some(value))) => {
                dst.set_buffer(Some(value));
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Ok(None)) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl FutureProducer<SharedCtx> for Producer {
    type Item = ErrorContext;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<SharedCtx>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<ErrorContext>>> {
        match self.poll_value(cx, store) {
            Poll::Pending if finish => Poll::Ready(Ok(None)),
            Poll::Ready(Ok(None)) => Poll::Ready(Err(wasmtime::format_err!(
                "source dropped before providing error context"
            ))),
            other => other,
        }
    }
}

pub(super) fn stream(
    store: StoreContextMut<SharedCtx>,
    any: StreamAny,
) -> wasmtime::Result<(ValFactory, Done)> {
    let (consumer, producer, done) = channel();
    StreamReader::<ErrorContext>::try_from_stream_any(any)?.pipe(store, consumer)?;
    Ok((
        Box::new(move |mut dst| {
            let reader = StreamReader::new(dst.as_context_mut(), producer)?;
            reader.try_into_stream_any(dst).map(Val::Stream)
        }),
        done,
    ))
}

pub(super) fn future(
    store: StoreContextMut<SharedCtx>,
    any: FutureAny,
) -> wasmtime::Result<(ValFactory, Done)> {
    let (consumer, producer, done) = channel();
    FutureReader::<ErrorContext>::try_from_future_any(any)?.pipe(store, consumer)?;
    Ok((
        Box::new(move |mut dst| {
            let reader = FutureReader::new(dst.as_context_mut(), producer)?;
            reader.try_into_future_any(dst).map(Val::Future)
        }),
        done,
    ))
}
