//! Exercise canonical reads, cancellation and bounded writes across real stores.
use super::Relocated;
use super::{Codec, bind, call, extract, progress};
use crate::engine::ctx::{Ctx, SharedCtx};
use crate::engine::store::payload_codegen;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;
use wasmtime::component::{
    Component, Destination, FutureReader, Linker, StreamProducer, StreamReader, StreamResult, Val,
    VecBuffer,
};
use wasmtime::{AsContextMut, Store, StoreContextMut};

struct Producer {
    next: u32,
    pending: bool,
    read: mpsc::UnboundedSender<u32>,
}

impl StreamProducer<SharedCtx> for Producer {
    type Item = (u32, String);
    type Buffer = VecBuffer<Self::Item>;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        store: StoreContextMut<'_, SharedCtx>,
        mut dest: Destination<'_, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if finish {
            return Poll::Ready(Ok(StreamResult::Cancelled));
        }
        if dest.remaining(store)? != Some(0) {
            self.read.send(self.next).unwrap();
            if self.pending {
                return Poll::Pending;
            }
            dest.set_buffer(VecBuffer::from(vec![(
                self.next,
                format!("item {}", self.next),
            )]));
            self.next += 1;
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

#[tokio::test]
async fn structured_stream_backpressures_and_releases_pending_transfers() -> anyhow::Result<()> {
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config.wasm_component_model_async(true);
    let engine = wasmtime::Engine::new(&config)?;
    let bytes = wat::parse_str(
        r#"(component
        (core module $m (func (export "sink") (param i32)))
        (core instance $m (instantiate $m))
        (func (export "sink") (param "items" (stream (tuple u32 string))) (canon lift (core func $m "sink"))))"#,
    )?;
    let original = Component::new(&engine, &bytes)?;
    let component = Component::new(
        &engine,
        payload_codegen::attach(&original, &bytes, |_| true)?.unwrap(),
    )?;
    let pre = Linker::new(&engine).instantiate_pre(&component)?;
    let store = || {
        Store::new(
            &engine,
            SharedCtx::new(Ctx::builder("test", "relay").build()),
        )
    };
    let mut destination = store();
    let writer_instance = pre.instantiate_async(&mut destination).await?;
    bind(&mut destination, writer_instance)?;
    let consumer = pre.instantiate_async(&mut destination).await?;
    let interface = consumer
        .get_export_index(&mut destination, None, &payload_codegen::interface(0))
        .unwrap();
    let consumer = Codec::new(destination.as_context_mut(), consumer, Some(&interface))?;

    for pending in [false, true] {
        let mut source = store();
        let source_instance = pre.instantiate_async(&mut source).await?;
        bind(&mut source, source_instance)?;
        let ty = source.data().payload_codecs[0].payload.clone();
        let (read, mut reads) = mpsc::unbounded_channel();
        let reader = StreamReader::new(
            &mut source,
            Producer {
                next: 0,
                pending,
                read,
            },
        )?
        .try_into_stream_any(&mut source)?;
        let (Relocated::Payload(transfer), done) =
            extract(source.as_context_mut(), Val::Stream(reader), &ty)?
        else {
            unreachable!()
        };
        let producer =
            tokio::spawn(async move { source.run_concurrent(async |_| done.await).await });
        tokio::time::timeout(
            Duration::from_secs(10),
            destination.run_concurrent(async |accessor| -> wasmtime::Result<()> {
                let factory = transfer.materialize(accessor).await?;
                let reader =
                    accessor.with(|mut a| super::relocate::inject(a.as_context_mut(), factory))?;
                let handle = call(accessor, consumer.adopt, &[reader]).await?;
                assert_eq!(reads.recv().await, Some(0));
                if !pending {
                    assert_eq!(reads.recv().await, Some(1));
                    assert!(
                        tokio::time::timeout(Duration::from_millis(40), reads.recv())
                            .await
                            .is_err()
                    );
                    let cancel = accessor.with(|mut a| {
                        FutureReader::new(&mut a, std::future::pending::<wasmtime::Result<u32>>())?
                            .try_into_future_any(&mut a)
                    })?;
                    let (status, items) = progress(
                        call(
                            accessor,
                            consumer.read,
                            &[handle.clone(), Val::Future(cancel)],
                        )
                        .await?,
                    )?;
                    assert_eq!(status, 0);
                    assert_eq!(
                        items,
                        [Val::Tuple(vec![Val::U32(0), Val::String("item 0".into())])]
                    );
                    assert_eq!(reads.recv().await, Some(2));
                }
                consumer
                    .close_reader
                    .call_concurrent(accessor, &[handle], &mut [])
                    .await?;
                // Keep this receiving store alive and driving its writer while the
                // sender's outstanding guest call cancels and its store retires.
                producer
                    .await
                    .unwrap()?
                    .expect_err("lease ends when the relay releases the sender");
                Ok(())
            }),
        )
        .await???;
    }
    Ok(())
}
