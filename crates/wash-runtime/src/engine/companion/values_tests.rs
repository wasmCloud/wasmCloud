use super::*;
use crate::engine::ctx::Ctx;
use crate::engine::store::stream_pump;
use wasmtime::component::{Component, FutureReader, types::ComponentItem};

#[tokio::test]
async fn companion_futures_transfer_in_both_directions() -> anyhow::Result<()> {
    future_roundtrip("u32", 42u32).await?;
    future_roundtrip(
        "error-context",
        wasmtime::component::ErrorContext::new("async 🦀"),
    )
    .await
}

async fn future_roundtrip<T>(payload: &str, expected: T) -> anyhow::Result<()>
where
    T: wasmtime::component::Lift
        + wasmtime::component::Lower
        + Send
        + Sync
        + Clone
        + PartialEq
        + std::fmt::Debug
        + 'static,
{
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model(true)
        .wasm_component_model_async(true)
        .wasm_component_model_error_context(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        wat::parse_str(format!(
            r#"(component (type $value (future {payload}))
            (import "f" (func (param "value" $value))))"#
        ))?,
    )?;
    let ComponentItem::ComponentFunc(function) = component
        .component_type()
        .imports(&engine)
        .next()
        .unwrap()
        .1
        .ty
    else {
        unreachable!()
    };
    let ty = function.params().next().unwrap().1;

    for returning in [false, true] {
        let ctx = || SharedCtx::new(Ctx::builder("test", "companion").build());
        let mut source = wasmtime::Store::new(&engine, ctx());
        let mut destination = wasmtime::Store::new(&engine, ctx());
        let value = expected.clone();
        let reader =
            FutureReader::new(&mut source, async move { Ok::<_, wasmtime::Error>(value) })?;
        let value = Val::Future(reader.try_into_future_any(&mut source)?);
        let (tx, _rx) = mpsc::unbounded_channel();
        let endpoint = test_endpoint(tx);
        let owner = Arc::downgrade(&endpoint);
        let resources = Arc::new(Mutex::new(HashMap::new()));
        let sequence = Arc::new(AtomicU64::new(1));
        let callee_id = Arc::from("companion");
        let transferred = if returning {
            extract_callee_results(
                &mut source.as_context_mut(),
                &callee_id,
                &owner,
                &resources,
                &sequence,
                vec![value],
                std::slice::from_ref(&ty),
            )?
            .pop()
            .unwrap()
        } else {
            extract_val(&mut source.as_context_mut(), &value, &ty)?
        };
        let mut borrows = Vec::new();
        let mut temporary = Vec::new();
        let value = if returning {
            inject_result_val(&mut destination.as_context_mut(), transferred)?
        } else {
            inject_param_into_callee(
                &mut destination.as_context_mut(),
                &callee_id,
                &resources,
                transferred,
                &mut borrows,
                &mut temporary,
            )?
        };
        let Val::Future(future) = value else {
            unreachable!()
        };
        let reader = FutureReader::<T>::try_from_future_any(future)?;
        let (sink, received, _done) = stream_pump::future_channel();
        reader.pipe(&mut destination, sink)?;
        let (stop, stopped) = oneshot::channel();
        let (source_result, destination_result) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(
                    source.run_concurrent(async |_| {
                        let _ = stopped.await;
                    }),
                    destination.run_concurrent(async |_| {
                        let value = received.await;
                        let _ = stop.send(());
                        value
                    }),
                )
            })
            .await?;
        source_result?;
        assert_eq!(destination_result??, expected);
    }
    Ok(())
}

#[tokio::test]
async fn error_context_and_unit_stream_payloads_cross_stores() -> anyhow::Result<()> {
    use wasmtime::component::ErrorContext;
    stream_roundtrip(
        "error-context",
        vec![ErrorContext::new(""), ErrorContext::new("stream 🦀")],
    )
    .await?;
    stream_roundtrip("", vec![(), ()]).await
}

async fn stream_roundtrip<T>(payload: &str, expected: Vec<T>) -> anyhow::Result<()>
where
    T: wasmtime::component::Lift
        + wasmtime::component::Lower
        + Clone
        + PartialEq
        + std::fmt::Debug
        + Send
        + Sync
        + Unpin
        + 'static,
{
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use wasmtime::component::{Source, StreamConsumer, StreamReader, StreamResult};

    struct Collect<T>(Option<futures::channel::oneshot::Sender<Vec<T>>>);
    impl<T: wasmtime::component::Lift + Send + Sync + 'static> StreamConsumer<SharedCtx>
        for Collect<T>
    {
        type Item = T;
        fn poll_consume(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            mut store: StoreContextMut<SharedCtx>,
            mut source: Source<'_, T>,
            _finish: bool,
        ) -> Poll<wasmtime::Result<StreamResult>> {
            let mut values = Vec::with_capacity(source.remaining(&mut store)?);
            source.read(&mut store, &mut values)?;
            if !values.is_empty() {
                let _ = self.get_mut().0.take().unwrap().send(values);
            }
            Poll::Ready(Ok(StreamResult::Completed))
        }
    }
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model_async(true)
        .wasm_component_model_error_context(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        wat::parse_str(format!(
            r#"(component (type $stream (stream {payload}))
        (import "f" (func (param "value" $stream))))"#
        ))?,
    )?;
    let ComponentItem::ComponentFunc(function) = component
        .component_type()
        .imports(&engine)
        .next()
        .unwrap()
        .1
        .ty
    else {
        unreachable!()
    };
    let ty = function.params().next().unwrap().1;
    let context = || SharedCtx::new(Ctx::builder("test", "errors").build());
    let mut source = wasmtime::Store::new(&engine, context());
    let mut destination = wasmtime::Store::new(&engine, context());
    let reader = StreamReader::new(&mut source, expected.clone())?;
    let value = Val::Stream(reader.try_into_stream_any(&mut source)?);
    let mut dones = Vec::new();
    let relocated =
        crate::engine::store::relocate::extract(source.as_context_mut(), &value, &ty, &mut dones)?;
    let Val::Stream(stream) =
        crate::engine::store::relocate::inject(destination.as_context_mut(), relocated)?
    else {
        unreachable!()
    };
    let (sender, received) = futures::channel::oneshot::channel();
    StreamReader::<T>::try_from_stream_any(stream)?
        .pipe(&mut destination, Collect(Some(sender)))?;
    let (stop, stopped) = oneshot::channel();
    let (source_result, destination_result) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                source.run_concurrent(async |_| {
                    let _ = stopped.await;
                }),
                destination.run_concurrent(async |_| {
                    let values = received.await;
                    let _ = stop.send(());
                    values
                })
            )
        })
        .await?;
    source_result?;
    assert_eq!(destination_result??, expected);
    Ok(())
}
