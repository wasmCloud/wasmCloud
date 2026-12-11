//! A guest issues canonical subtask.cancel against a production workload route.
use super::super::{build_plugin_linker, prepare_plugin, tests::idle_state};
use super::*;
use crate::engine::store::resource_bridge::{ProxyResource, proxy_resource_type};
use crate::engine::{
    Engine, InstancePolicy,
    ctx::Ctx,
    workload::{UnresolvedWorkload, WorkloadComponent},
};
use tokio::sync::{Notify, mpsc, oneshot};
use wasmtime::component::Component;

const IFACE: &str = "test:borrow/handler";
const CALLEE: &str = r#"(component
    (import "token" (type $token (sub resource)))
    (import "hold" (func $hold async (param "value" (borrow $token))))
    (core module $heap (memory (export "memory") 1))
    (core instance $heap (instantiate $heap))
    (alias core export $heap "memory" (core memory $mem))
    (core func $hold (canon lower (func $hold)))
    (core func $drop (canon resource.drop $token))
    (core func $ret (canon task.return (result (result u32 (error string))) (memory $mem)))
    (core module $m
      (import "" "hold" (func $hold (param i32)))
      (import "" "drop" (func $drop (param i32)))
      (import "" "ret" (func $ret (param i32 i32 i32)))
      (func (export "callback") (param i32 i32 i32) (result i32) unreachable)
      (func (export "route") (param i32) (result i32)
        local.get 0 call $hold local.get 0 call $drop
        i32.const 0 i32.const 51 i32.const 0 call $ret i32.const 0))
    (core instance $m (instantiate $m (with "" (instance
      (export "hold" (func $hold)) (export "drop" (func $drop)) (export "ret" (func $ret))))))
    (func $route async (param "value" (borrow $token)) (result (result u32 (error string)))
      (canon lift (core func $m "route") async (callback (core func $m "callback")) (memory $mem)))
    (instance $handler (export "route" (func $route)))
    (export "test:borrow/handler" (instance $handler)))"#;

#[tokio::test]
async fn plugin_linker_guest_cancel_releases_borrow_and_idle_callee() -> anyhow::Result<()> {
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let engine = Engine::builder()
        .with_pooling_allocator(false)
        .without_max_process_memory()
        .build()?;
    let mut plugin = wasmtime::Store::new(
        engine.inner(),
        SharedCtx::new(Ctx::builder("test", "plugin").build()).with_resource_registry(),
    );
    plugin.set_epoch_deadline(u64::MAX / 2);
    let mut owners = Linker::new(engine.inner());
    let (dropped, mut drops) = mpsc::unbounded_channel();
    owners.root().func_wrap("drop", move |_, (rep,): (u32,)| {
        dropped.send(rep).unwrap();
        Ok(())
    })?;
    let owner_component = Component::new(
        engine.inner(),
        wat::parse_str(
            r#"(component
       (import "drop" (func $drop (param "rep" u32)))
       (core func $drop (canon lower (func $drop)))
       (type $r (resource (rep i32) (dtor (core func $drop))))
       (export $t "token" (type $r))
       (core func $new (canon resource.new $r))
       (func (export "make") (param "rep" u32) (result (own $t)) (canon lift (core func $new))))"#,
        )?,
    )?;
    let owners = owners
        .instantiate_async(&mut plugin, &owner_component)
        .await?;
    let mut result = [Val::Bool(false)];
    owners
        .get_func(&mut plugin, "make")
        .unwrap()
        .call_async(&mut plugin, &[Val::U32(37)], &mut result)
        .await?;
    let [Val::Resource(owner)] = result else {
        unreachable!()
    };

    let wasm = wat::parse_str(include_str!("borrow_callback_test.wat"))?;
    let native_plugins = Default::default();
    let mut prepared = prepare_plugin(&engine, "plugin", &wasm, &native_plugins).await?;
    let mut state = idle_state("plugin");
    Arc::get_mut(&mut state).unwrap().workload_calls =
        WorkloadCalls::new("plugin", prepared.workload_imports);
    prepared
        .base_linker
        .root()
        .resource("token", owner.ty(), |_, _| Ok(()))?;
    let entered = Arc::new(Notify::new());
    let observed = entered.clone();
    prepared
        .base_linker
        .root()
        .func_new_concurrent("entered", move |_, _, _, _| {
            let observed = observed.clone();
            Box::pin(async move {
                observed.notified().await;
                Ok(())
            })
        })?;
    let plugin_pre = build_plugin_linker(
        &engine,
        "plugin",
        &prepared.component,
        prepared.base_linker,
        &prepared.exports,
        &state,
        &native_plugins,
        &Default::default(),
    )
    .await?;
    let instance = plugin_pre.instantiate_async(&mut plugin).await?;
    let run = instance.get_func(&mut plugin, "run").unwrap();

    let callee = Component::new(engine.inner(), wat::parse_str(CALLEE)?)?;
    let mut linker = Linker::<SharedCtx>::new(engine.inner());
    linker
        .root()
        .resource("token", proxy_resource_type(), |_, _| Ok(()))?;
    let (held, mut holds) = mpsc::unbounded_channel();
    linker
        .root()
        .func_new_concurrent("hold", move |accessor, _, args, _| {
            let entered = entered.clone();
            let held = held.clone();
            Box::pin(async move {
                let [Val::Resource(handle)] = args else {
                    unreachable!()
                };
                assert!(!handle.owned());
                let released = accessor.with(|mut access| -> wasmtime::Result<_> {
                    let proxy = handle.try_into_resource::<ProxyResource>(&mut access)?;
                    let id = access.data_mut().table.get(&proxy)?.proxy_id;
                    Ok((id, access.data_mut().dropped.token()))
                })?;
                let (resume, wait) = oneshot::channel::<()>();
                held.send((released, resume)).unwrap();
                entered.notify_one();
                let _ = wait.await;
                Ok(())
            })
        })?;
    let entry = WorkloadComponent::new(
        "workload",
        "workload",
        "test",
        "callee",
        callee,
        linker,
        vec![],
        Default::default(),
        Default::default(),
        InstancePolicy::Ephemeral,
    );
    let id = entry.id().to_string();
    let workload = UnresolvedWorkload::new("workload", "workload", "test", None, [entry], vec![])
        .with_stream_payloads(engine.stream_payloads().clone())
        .resolve(
            None,
            &Default::default(),
            &crate::host::HostRef::detached(),
            &Default::default(),
        )
        .await?;
    state.workload_calls.register(&workload, &id).await?;
    let (generation, route) = state.workload_calls.route_for("workload", IFACE).unwrap();
    state.workload_calls.push_target(
        None,
        TargetFrame {
            rep: 0,
            workload_id: "workload".into(),
            interface: IFACE.into(),
            generation,
            route,
            job: None,
        },
    );
    for cancel in [true, false] {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            plugin.run_concurrent(async |accessor| -> wasmtime::Result<()> {
                let args = [Val::Resource(owner), Val::Bool(cancel)];
                let invoke = run.call_concurrent(accessor, &args, &mut []);
                let observe = async {
                    let ((id, released), resume) = holds.recv().await.unwrap();
                    assert!(!released.is_cancelled());
                    if cancel {
                        released.cancelled().await;
                        assert!(resume.send(()).is_err());
                    } else {
                        accessor.with(|mut access| {
                            assert_eq!(
                                access
                                    .data_mut()
                                    .resource_registry
                                    .as_ref()
                                    .unwrap()
                                    .get(id)
                                    .unwrap()
                                    .ty(),
                                owner.ty()
                            )
                        });
                        resume.send(()).unwrap();
                        released.cancelled().await;
                    }
                    Ok(())
                };
                tokio::try_join!(invoke, observe)?;
                Ok(())
            }),
        )
        .await
        .context("guest callback or callee teardown stalled")???;
        assert!(drops.try_recv().is_err());
        assert!(
            plugin
                .data_mut()
                .resource_registry
                .as_mut()
                .unwrap()
                .drain_all()
                .is_empty()
        );
    }
    owner.resource_drop_async(&mut plugin).await?;
    assert_eq!(drops.try_recv()?, 37);
    Ok(())
}
