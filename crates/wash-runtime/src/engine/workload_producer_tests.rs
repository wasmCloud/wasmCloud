//! A producer in the caller's store can become ready after its linked callee starts.
use super::*;
use crate::engine::Engine;
use wasmtime::component::{FutureReader, Val};

const CALLER: &str = r#"(component
    (type $value (future u32))
    (import "test:scheduled/reader" (instance $reader
        (export "take" (func (param "value" (future u32)) (result u32)))))
    (alias export $reader "take" (func $take))
    (core func $take (canon lower (func $take)))
    (core module $m
        (import "" "take" (func $take (param i32) (result i32)))
        (func (export "forward") (param i32) (result i32) local.get 0 call $take))
    (core instance $m (instantiate $m (with "" (instance (export "take" (func $take))))))
    (func (export "forward") (param "value" $value) (result u32)
        (canon lift (core func $m "forward"))))"#;

const CALLEE: &str = r#"(component
    (import "entered" (func $entered))
    (core func $entered (canon lower (func $entered)))
    (type $value (future u32))
    (core module $mem (memory (export "memory") 1))
    (core instance $mem (instantiate $mem))
    (core func $read (canon future.read $value (memory (core memory $mem "memory"))))
    (core func $close (canon future.drop-readable $value))
    (core module $m
        (import "" "memory" (memory 1))
        (import "" "entered" (func $entered))
        (import "" "read" (func $read (param i32 i32) (result i32)))
        (import "" "close" (func $close (param i32)))
        (func (export "take") (param $value i32) (result i32)
            call $entered local.get $value i32.const 0 call $read
            if unreachable end
            local.get $value call $close i32.const 0 i32.load))
    (core instance $m (instantiate $m (with "" (instance
        (export "memory" (memory $mem "memory")) (export "entered" (func $entered))
        (export "read" (func $read)) (export "close" (func $close))))))
    (func $take (param "value" $value) (result u32) (canon lift (core func $m "take")))
    (instance $reader (export "take" (func $take)))
    (export "test:scheduled/reader" (instance $reader)))"#;

const WRITER: &str = r#"(component
    (type $value (future u32))
    (core module $mem (memory (export "memory") 1))
    (core instance $mem (instantiate $mem))
    (core func $new (canon future.new $value))
    (core func $write (canon future.write $value async (memory (core memory $mem "memory"))))
    (core func $close (canon future.drop-writable $value))
    (core module $m
        (import "" "memory" (memory 1))
        (import "" "new" (func $new (result i64)))
        (import "" "write" (func $write (param i32 i32) (result i32)))
        (import "" "close" (func $close (param i32)))
        (global $writer (mut i32) (i32.const 0))
        (func (export "open") (result i32) (local $pair i64)
            call $new local.tee $pair i64.const 32 i64.shr_u i32.wrap_i64 global.set $writer
            local.get $pair i32.wrap_i64)
        (func (export "emit") (param i32)
            i32.const 0 local.get 0 i32.store
            global.get $writer i32.const 0 call $write drop)
        (func (export "close") global.get $writer call $close))
    (core instance $m (instantiate $m (with "" (instance
        (export "memory" (memory $mem "memory")) (export "new" (func $new))
        (export "write" (func $write)) (export "close" (func $close))))))
    (func (export "open") (result $value) (canon lift (core func $m "open")))
    (func (export "emit") (param "n" u32) (canon lift (core func $m "emit")))
    (func (export "close") (canon lift (core func $m "close"))))"#;

#[derive(Clone, Copy)]
enum Writer {
    Rust,
    Guest,
}

async fn delayed_value(writer: Writer) -> anyhow::Result<()> {
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model_more_async_builtins(true)
        .wasm_component_model_async_stackful(true);
    let engine = Engine::builder()
        .with_config(config)
        .with_pooling_allocator(true)
        .build()?;
    let component = |name: &str, source| -> anyhow::Result<_> {
        Ok(crate::types::Component {
            name: name.into(),
            bytes: wat::parse_str(source)?.into(),
            ..Default::default()
        })
    };
    let mut workload = engine
        .initialize_workload(
            "scheduled",
            crate::types::Workload {
                name: "scheduled".into(),
                namespace: "test".into(),
                components: vec![component("caller", CALLER)?, component("callee", CALLEE)?],
                service: None,
                host_interfaces: vec![],
                volumes: vec![],
                annotations: Default::default(),
                owner: None,
            },
        )
        .await?;
    let caller_id = workload
        .components
        .values()
        .find(|c| c.name() == "caller")
        .context("missing caller")?
        .id()
        .to_owned();
    let (started, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let callee = workload
        .components
        .values_mut()
        .find(|c| c.name() == "callee")
        .context("missing callee")?;
    callee
        .linker()?
        .root()
        .func_wrap("entered", move |_, (): ()| {
            started
                .send(())
                .context("caller stopped waiting for callee")?;
            Ok(())
        })?;
    let resolved = workload
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::detached(),
            &Default::default(),
        )
        .await?;
    let mut store = resolved.new_store(&caller_id).await?;
    let caller = resolved
        .instantiate_pre(&caller_id)
        .await?
        .instantiate_async(&mut store)
        .await?;
    let components = resolved.components();
    let index = components
        .read()
        .await
        .get(caller_id.as_str())
        .and_then(|c| c.metadata().dispatch_export(None, "forward"))
        .context("missing forward dispatch entry")?;
    let forward = caller
        .get_func(&mut store, index)
        .context("missing forward")?;
    let writer_component = Component::new(engine.inner(), wat::parse_str(WRITER)?)?;
    let guest = Linker::new(engine.inner())
        .instantiate_async(&mut store, &writer_component)
        .await?;
    let open = guest.get_typed_func::<(), (FutureReader<u32>,)>(&mut store, "open")?;
    let emit = guest.get_typed_func::<(u32,), ()>(&mut store, "emit")?;
    let close = guest.get_typed_func::<(), ()>(&mut store, "close")?;
    let baseline = engine
        .pool_usage()
        .context("test requires pooling")?
        .component_instances
        .in_use;
    for expected in [42u32, 91] {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let reader = match writer {
            Writer::Rust => FutureReader::new(&mut store, async move {
                receiver
                    .await
                    .map_err(|_| wasmtime::format_err!("producer cancelled"))
            })?,
            Writer::Guest => open.call_async(&mut store, ()).await?.0,
        };
        let input = [Val::Future(reader.try_into_future_any(&mut store)?)];
        let mut output = [Val::Bool(false)];
        let deadline = std::time::Duration::from_secs(5);
        tokio::time::timeout(
            deadline,
            store.run_concurrent(async |accessor| -> wasmtime::Result<()> {
                tokio::try_join!(
                    forward.call_concurrent(accessor, &input, &mut output),
                    async {
                        entered
                            .recv()
                            .await
                            .context("callee stopped before reading")?;
                        match writer {
                            Writer::Rust => sender.send(expected).map_err(|_| {
                                wasmtime::format_err!("reader closed before delivery")
                            })?,
                            Writer::Guest => emit.call_concurrent(accessor, (expected,)).await?,
                        }
                        Ok(())
                    }
                )?;
                Ok(())
            }),
        )
        .await
        .context("linked call stalled while waiting for its producer")???;
        assert_eq!(output, [Val::U32(expected)]);
        if matches!(writer, Writer::Guest) {
            close.call_async(&mut store, ()).await?;
        }
        tokio::time::timeout(deadline, async {
            while engine.pool_usage().unwrap().component_instances.in_use != baseline {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("completed linked call retained its callee")?;
    }
    Ok(())
}

#[tokio::test]
async fn sync_link_reads_a_delayed_rust_future() -> anyhow::Result<()> {
    delayed_value(Writer::Rust).await
}

#[tokio::test]
async fn sync_link_reads_a_delayed_guest_future() -> anyhow::Result<()> {
    delayed_value(Writer::Guest).await
}
