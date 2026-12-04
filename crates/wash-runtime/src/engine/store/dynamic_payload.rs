//! Relay one canonical item at a time. Each store drives its own guest calls.

use super::{
    payload_codegen,
    relocate::{self, Relocated},
    stream_pump::Done,
};
use crate::engine::ctx::SharedCtx;
use futures::channel::oneshot;
use std::sync::Arc;
use tokio::sync::mpsc;
use wasmtime::error::Context as _;
use wasmtime::{
    AsContextMut, StoreContextMut,
    component::{
        Accessor, Component, ComponentExportIndex, Func, FutureReader, Instance, Linker, Type, Val,
    },
};

#[derive(Clone)]
pub(crate) struct Codec {
    payload: Type,
    declared: Type,
    stream: bool,
    shape: Arc<std::sync::OnceLock<String>>,
    adopt: Func,
    open: Func,
    read: Func,
    write: Func,
    close_reader: Func,
    close_writer: Func,
    watch: Func,
}

/// Instantiate a workload component in the caller's store and bind its
/// canonical payload operations before its first dispatched call.
pub async fn instantiate_for_dispatch(
    pre: &wasmtime::component::InstancePre<SharedCtx>,
    store: &mut wasmtime::Store<SharedCtx>,
) -> wasmtime::Result<Instance> {
    let instance = pre.instantiate_async(&mut *store).await?;
    bind(&mut *store, instance)?;
    Ok(instance)
}

// Generated typed bindings keep their precomputed export indices private.
// Reuse them directly on the ordinary WASI path.
macro_rules! instantiate_bindings {
    ($pre:expr,$store:expr,$bindings:ty) => {{
        async {
            let pre = &$pre;
            let store = &mut *$store;
            if pre
                .instance_pre()
                .component()
                .get_export_index(None, "wasmcloud-payload-codec0")
                .is_some()
            {
                let instance =
                    $crate::engine::instantiate_for_dispatch(pre.instance_pre(), store).await?;
                <$bindings>::new(store, &instance)
            } else {
                pre.instantiate_async(store).await
            }
        }
    }};
}
pub(crate) use instantiate_bindings;

pub(crate) fn bind(
    mut store: impl AsContextMut<Data = SharedCtx>,
    instance: Instance,
) -> wasmtime::Result<()> {
    let mut store = store.as_context_mut();
    for i in 0.. {
        let Some(interface) =
            instance.get_export_index(&mut store, None, &payload_codegen::interface(i))
        else {
            break;
        };
        let codec = Codec::new(store.as_context_mut(), instance, Some(&interface))?;
        store.data_mut().payload_codecs.push(codec);
    }
    Ok(())
}

impl Codec {
    fn new(
        mut store: StoreContextMut<SharedCtx>,
        instance: Instance,
        interface: Option<&ComponentExportIndex>,
    ) -> wasmtime::Result<Self> {
        let input = instance
            .get_export_index(&mut store, interface, "input")
            .context("missing canonical input helper")?;
        let output = instance
            .get_export_index(&mut store, interface, "output")
            .context("missing canonical output helper")?;
        let mut func = |interface: &ComponentExportIndex, name: &str| -> wasmtime::Result<Func> {
            let index = instance
                .get_export_index(&mut store, Some(interface), name)
                .with_context(|| format!("missing canonical operation {name}"))?;
            instance
                .get_func(&mut store, index)
                .context("invalid canonical operation")
        };
        let adopt = func(&input, "adopt")?;
        let open = func(&output, "open")?;
        let read = func(&input, "read")?;
        let write = func(&output, "write")?;
        let close_reader = func(&input, "close-reader")?;
        let close_writer = func(&output, "close-writer")?;
        let watch = func(&output, "watch")?;
        let payload_of =
            |func: wasmtime::component::types::ComponentFunc| -> wasmtime::Result<(bool, Type)> {
                let (stream, payload) = match func.params().next().map(|(_, t)| t) {
                    Some(Type::Stream(s)) => (true, s.ty()),
                    Some(Type::Future(f)) => (false, f.ty()),
                    _ => wasmtime::bail!("invalid canonical adopt signature"),
                };
                Ok((stream, payload.context("missing canonical payload type")?))
            };
        let (stream, payload) = payload_of(adopt.ty(&store))?;
        let pre = instance.instance_pre(&store);
        let Some((wasmtime::component::types::ComponentItem::ComponentFunc(declared), _)) =
            pre.component().get_export(Some(&input), "adopt")
        else {
            wasmtime::bail!("missing canonical type declaration")
        };
        let (_, declared) = payload_of(declared)?;
        Ok(Self {
            payload,
            declared,
            stream,
            shape: Arc::default(),
            adopt,
            open,
            read,
            write,
            close_reader,
            close_writer,
            watch,
        })
    }
}

async fn codec(accessor: &Accessor<SharedCtx>, ty: &Type, stream: bool) -> wasmtime::Result<Codec> {
    if let Some(found) = accessor.with(|mut a| {
        a.get()
            .payload_codecs
            .iter()
            .find(|c| {
                c.stream == stream
                    && (payload_codegen::same_payload(&c.payload, ty)
                        || payload_codegen::same_payload(&c.declared, ty))
            })
            .cloned()
    }) {
        return Ok(found);
    }
    let shape = payload_codegen::shape(ty).map_err(wasmtime::Error::from_anyhow)?;
    let find = |ctx: &SharedCtx| -> wasmtime::Result<Option<Codec>> {
        let mut first: Option<Codec> = None;
        for candidate in ctx.payload_codecs.iter().filter(|c| c.stream == stream) {
            let candidate_shape = match candidate.shape.get() {
                Some(shape) => shape,
                None => {
                    let shape = payload_codegen::shape(&candidate.payload)
                        .map_err(wasmtime::Error::from_anyhow)?;
                    candidate.shape.get_or_init(|| shape)
                }
            };
            if candidate_shape == &shape {
                if first
                    .as_ref()
                    .is_some_and(|f| !payload_codegen::same_payload(&f.payload, &candidate.payload))
                {
                    wasmtime::bail!("ambiguous nominal resource in canonical payload");
                }
                first = Some(candidate.clone());
            }
        }
        Ok(first)
    };
    if let Some(found) = accessor.with(|mut a| find(a.get()))? {
        return Ok(found);
    }
    // A native caller has no enclosing guest. Its resource handles are the
    // same host proxies that dispatch installs for guest callers. Real guest
    // resources require the codec composed with their defining component.
    let (engine, native) = accessor.with(|mut a| {
        (
            a.as_context_mut().engine().clone(),
            a.get().payload_owner.is_none() && a.get().resource_registry.is_none(),
        )
    });
    let ty = ty.clone();
    let pre = tokio::task::spawn_blocking(move || -> wasmtime::Result<_> {
        let code = payload_codegen::generate(&ty, stream).map_err(wasmtime::Error::from_anyhow)?;
        let mut linker = Linker::new(&engine);
        if !code.resources.is_empty() && !native {
            wasmtime::bail!("guest resource requires its owning component's canonical adapter")
        }
        for i in 0..code.resources.len() {
            crate::engine::companion::link_resource(&mut linker.root(), &format!("resource{i}"))?;
        }
        linker.instantiate_pre(&Component::from_binary(&engine, &code.bytes)?)
    })
    .await
    .map_err(|e| wasmtime::format_err!("canonical payload compiler stopped: {e}"))??;
    accessor.with(|mut a| {
        if let Some(found) = find(a.get())? {
            return Ok(found);
        }
        let instance = pre.instantiate(&mut a)?;
        let codec = Codec::new(a.as_context_mut(), instance, None)?;
        a.data_mut().payload_codecs.push(codec.clone());
        Ok(codec)
    })
}

pub struct Transfer {
    payload: Type,
    stream: bool,
    items: mpsc::Receiver<wasmtime::Result<Relocated>>,
}

async fn call(accessor: &Accessor<SharedCtx>, func: Func, args: &[Val]) -> wasmtime::Result<Val> {
    let mut result = [Val::Bool(false)];
    func.call_concurrent(accessor, args, &mut result).await?;
    let [value] = result;
    Ok(value)
}

fn progress(val: Val) -> wasmtime::Result<(u32, Vec<Val>)> {
    let Val::Tuple(fields) = val else {
        wasmtime::bail!("invalid canonical transfer result")
    };
    let mut fields = fields.into_iter();
    let (Some(Val::U32(status)), Some(Val::List(items))) = (fields.next(), fields.next()) else {
        wasmtime::bail!("invalid canonical transfer status")
    };
    Ok((status, items))
}

pub(super) fn extract(
    store: StoreContextMut<SharedCtx>,
    reader: Val,
    ty: &Type,
) -> wasmtime::Result<(Relocated, Done)> {
    let stream = matches!(reader, Val::Stream(_));
    let payload = ty.clone();
    let (tx, items) = mpsc::channel(1);
    let (lifetime, done) = oneshot::channel::<()>();
    store.spawn(async move |accessor| {
        let lifetime = Arc::new(lifetime);
        let codec = match codec(accessor, &payload, stream).await {
            Ok(codec) => codec,
            Err(error) => {
                crate::engine::companion::drop_unrouted_handles(accessor, &[reader]).await?;
                let _ = tx.send(Err(error)).await;
                return Ok(());
            }
        };
        let args = [reader];
        let handle = call(accessor, codec.adopt, &args).await?;
        let handle = [handle];
        let result = async {
            while let Ok(permit) = tx.reserve().await {
                let closed = tx.clone();
                let cancel = accessor.with(|mut a| -> wasmtime::Result<Val> {
                    let cancel = FutureReader::new(&mut a, async move {
                        closed.closed().await;
                        Ok::<_, wasmtime::Error>(0u32)
                    })?;
                    Ok(Val::Future(cancel.try_into_future_any(&mut a)?))
                })?;
                let value = call(accessor, codec.read, &[handle[0].clone(), cancel]).await?;
                let (status, items) = progress(value)?;
                if let Some(item) = items.into_iter().next() {
                    let mut dones = Vec::new();
                    let value = accessor.with(|mut a| {
                        relocate::extract(a.as_context_mut(), &item, &codec.payload, &mut dones)
                    })?;
                    if !dones.is_empty() {
                        let lease = lifetime.clone();
                        tokio::spawn(async move {
                            for done in dones {
                                let _ = done.await;
                            }
                            drop(lease);
                        });
                    }
                    permit.send(Ok(value));
                }
                if !stream || status != 0 {
                    break;
                }
            }
            Ok::<_, wasmtime::Error>(())
        }
        .await;
        codec
            .close_reader
            .call_concurrent(accessor, &handle, &mut [])
            .await?;
        if let Err(error) = result {
            let _ = tx.send(Err(error)).await;
        }
        Ok(())
    })?;
    Ok((
        Relocated::Payload(Transfer {
            payload: ty.clone(),
            stream,
            items,
        }),
        done,
    ))
}

impl Transfer {
    pub(super) fn bind_destination(&mut self, ty: Type) {
        self.payload = ty;
    }

    pub(super) fn materialize(
        mut self,
        accessor: &Accessor<SharedCtx>,
    ) -> futures::future::BoxFuture<'_, wasmtime::Result<Relocated>> {
        Box::pin(async move {
            let codec = codec(accessor, &self.payload, self.stream).await?;
            let Val::Tuple(ends) = call(accessor, codec.open, &[]).await? else {
                wasmtime::bail!("invalid canonical channel pair")
            };
            let mut ends = ends.into_iter();
            let writer = ends.next().context("missing canonical writer")?;
            let reader = ends.next().context("missing canonical reader")?;
            let stream = self.stream;
            let (commit, committed) = oneshot::channel::<()>();
            let pending_reader = reader.clone();
            accessor.spawn(async move |accessor| {
                let transfer = async {
                    if committed.await.is_err() {
                        return crate::engine::companion::drop_unrouted_handles(
                            accessor,
                            &[pending_reader],
                        )
                        .await;
                    }
                    loop {
                        let (signal, tick) = oneshot::channel();
                        let tick = accessor.with(|mut a| -> wasmtime::Result<Val> {
                            let tick = FutureReader::new(&mut a, async move {
                                let _ = tick.await;
                                Ok::<_, wasmtime::Error>(0u32)
                            })?;
                            Ok(Val::Future(tick.try_into_future_any(&mut a)?))
                        })?;
                        let args = [writer.clone(), tick];
                        let watch = call(accessor, codec.watch, &args);
                        tokio::pin!(watch);
                        let item = tokio::select! {
                            biased;
                            status=&mut watch=>{
                                status?;
                                break;
                            }
                            item=self.items.recv()=>item,
                        };
                        let _ = signal.send(());
                        if watch.await? == Val::U32(1) {
                            break;
                        }
                        let Some(item) = item else { break };
                        let mut item = item?;
                        relocate::prepare_typed(accessor, &mut item, &codec.payload).await?;
                        let val =
                            accessor.with(|mut a| relocate::inject(a.as_context_mut(), item))?;
                        let written = call(
                            accessor,
                            codec.write,
                            &[writer.clone(), Val::List(vec![val])],
                        )
                        .await?;
                        let (status, returned) = progress(written)?;
                        if !returned.is_empty() {
                            crate::engine::companion::drop_unrouted_handles(accessor, &returned)
                                .await?;
                        }
                        if !self.stream || status != 0 {
                            break;
                        }
                    }
                    Ok::<_, wasmtime::Error>(())
                }
                .await;
                let closed = codec
                    .close_writer
                    .call_concurrent(accessor, &[writer], &mut [])
                    .await;
                transfer.and(closed)
            })?;
            let factory: relocate::ValFactory = Box::new(move |_| {
                commit.send(()).map_err(|_| {
                    wasmtime::format_err!("canonical writer stopped before dispatch")
                })?;
                Ok(reader)
            });
            Ok(if stream {
                Relocated::Stream(factory)
            } else {
                Relocated::Future(factory)
            })
        })
    }
}

#[cfg(test)]
#[path = "dynamic_payload_tests.rs"]
mod tests;
