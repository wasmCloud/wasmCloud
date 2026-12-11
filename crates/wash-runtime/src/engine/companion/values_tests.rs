use super::*;
use crate::engine::ctx::Ctx;
use crate::engine::store::stream_pump;
use wasmtime::component::{Component, FutureReader, types::ComponentItem};

type TestStore = wasmtime::Store<SharedCtx>;

async fn error_context_fixture(
    store: &mut TestStore,
) -> anyhow::Result<wasmtime::component::Instance> {
    let engine = store.engine();
    let component = Component::new(
        engine,
        wat::parse_str(include_str!("../store/error_context.wat"))?,
    )?;
    Ok(wasmtime::component::Linker::new(engine)
        .instantiate_async(store, &component)
        .await?)
}

// A copied source index could otherwise resolve to a valid destination message
// if both stores allocated their first error-context at the same index.
async fn seed_destination(store: &mut TestStore, payload: &str) -> anyhow::Result<()> {
    if payload == "error-context" {
        let guest = error_context_fixture(store).await?;
        let make = guest.get_typed_func::<(String,), (wasmtime::component::ErrorContext,)>(
            &mut *store,
            "make",
        )?;
        make.call_async(store, ("unrelated destination message".into(),))
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn companion_futures_transfer_in_both_directions() -> anyhow::Result<()> {
    future_roundtrip(
        "u32",
        async |_| Ok(42u32),
        async |_, value| {
            assert_eq!(value, 42);
            Ok(())
        },
    )
    .await?;
    future_roundtrip(
        "error-context",
        async |store| {
            let guest = error_context_fixture(store).await?;
            let make = guest.get_typed_func::<(String,), (wasmtime::component::ErrorContext,)>(
                &mut *store,
                "make",
            )?;
            Ok(make.call_async(store, ("async 🦀".into(),)).await?.0)
        },
        async |store, value| {
            let guest = error_context_fixture(store).await?;
            let read = guest.get_typed_func::<(wasmtime::component::ErrorContext,), (String,)>(
                &mut *store,
                "read",
            )?;
            assert_eq!(read.call_async(store, (value,)).await?.0, "async 🦀");
            Ok(())
        },
    )
    .await
}

async fn future_roundtrip<T>(
    payload: &str,
    make: impl AsyncFn(&mut TestStore) -> anyhow::Result<T>,
    check: impl AsyncFn(&mut TestStore, T) -> anyhow::Result<()>,
) -> anyhow::Result<()>
where
    T: wasmtime::component::Lift + wasmtime::component::Lower + Send + Sync + 'static,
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
        if payload == "error-context" {
            let adapter = crate::engine::store::error_context::Adapter::default();
            adapter.install(&mut source).await?;
            adapter.install(&mut destination).await?;
        }
        seed_destination(&mut destination, payload).await?;
        let value = make(&mut source).await?;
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
            CapturedResources::default().extract_val(&mut source.as_context_mut(), &value, &ty)?
        };
        let mut transfers = PreparedArguments::default();
        let value = if returning {
            inject_result_val(&mut destination.as_context_mut(), transferred)?
        } else {
            inject_param_into_callee(
                &mut destination.as_context_mut(),
                &callee_id,
                &resources,
                transferred,
                &mut transfers,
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
        check(&mut destination, destination_result??).await?;
    }
    Ok(())
}

#[tokio::test]
async fn error_context_and_unit_stream_payloads_cross_stores() -> anyhow::Result<()> {
    use wasmtime::component::ErrorContext;
    stream_roundtrip(
        "error-context",
        async |store| {
            let guest = error_context_fixture(store).await?;
            let make = guest.get_typed_func::<(String,), (ErrorContext,)>(&mut *store, "make")?;
            let mut values = Vec::new();
            for message in ["", "stream 🦀"] {
                values.push(make.call_async(&mut *store, (message.into(),)).await?.0);
            }
            Ok(values)
        },
        async |store, values| {
            let guest = error_context_fixture(store).await?;
            let read = guest.get_typed_func::<(ErrorContext,), (String,)>(&mut *store, "read")?;
            let mut messages = Vec::new();
            for value in values {
                messages.push(read.call_async(&mut *store, (value,)).await?.0);
            }
            assert_eq!(messages, ["", "stream 🦀"]);
            Ok(())
        },
    )
    .await?;
    stream_roundtrip(
        "",
        async |_| Ok(vec![(), ()]),
        async |_, values| {
            assert_eq!(values, [(), ()]);
            Ok(())
        },
    )
    .await
}

async fn stream_roundtrip<T>(
    payload: &str,
    make: impl AsyncFn(&mut TestStore) -> anyhow::Result<Vec<T>>,
    check: impl AsyncFn(&mut TestStore, Vec<T>) -> anyhow::Result<()>,
) -> anyhow::Result<()>
where
    T: wasmtime::component::Lift + wasmtime::component::Lower + Send + Sync + Unpin + 'static,
{
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use wasmtime::component::{Source, StreamConsumer, StreamReader, StreamResult};

    struct Collect<T> {
        values: Vec<T>,
        sender: Option<futures::channel::oneshot::Sender<Vec<T>>>,
    }
    impl<T> Drop for Collect<T> {
        fn drop(&mut self) {
            if let Some(sender) = self.sender.take() {
                let _ = sender.send(std::mem::take(&mut self.values));
            }
        }
    }
    impl<T: wasmtime::component::Lift + Send + Sync + Unpin + 'static> StreamConsumer<SharedCtx>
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
            let this = self.get_mut();
            this.values.reserve(source.remaining(&mut store)?);
            source.read(&mut store, &mut this.values)?;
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
    if payload == "error-context" {
        let adapter = crate::engine::store::error_context::Adapter::default();
        adapter.install(&mut source).await?;
        adapter.install(&mut destination).await?;
    }
    seed_destination(&mut destination, payload).await?;
    let values = make(&mut source).await?;
    let reader = StreamReader::new(&mut source, values)?;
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
    StreamReader::<T>::try_from_stream_any(stream)?.pipe(
        &mut destination,
        Collect {
            values: Vec::new(),
            sender: Some(sender),
        },
    )?;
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
    check(&mut destination, destination_result??).await
}

/// The service stays live between calls. The resource destructor reports to
/// the host so losing the entire callee store cannot masquerade as cleanup.
#[tokio::test]
async fn service_reuses_its_store_after_callee_success_failure_and_cancellation()
-> anyhow::Result<()> {
    use wasmtime::component::Linker;
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model_async(true)
        .wasm_component_model_async_stackful(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        wat::parse_str(
            r#"(component
        (import "notify-drop" (func $notify (param "rep" u32)))
        (import "paused" (func $paused async))
        (core func $pause (canon lower (func $paused)))
        (core func $return (canon task.return))
        (core func $drop (canon lower (func $notify)))
        (type $token (resource (rep i32) (dtor (core func $drop))))
        (export $t "token" (type $token))
        (core func $new (canon resource.new $token))
        (core func $release (canon resource.drop $token))
        (func (export "release") (param "token" (own $t)) (canon lift (core func $release)))
        (func (export "make") (param "rep" u32) (result (own $t))
            (canon lift (core func $new)))
        (core module $m
            (import "" "pause" (func $pause))
            (import "" "return" (func $return))
            (func (export "consume") (param i32 i32) unreachable)
            (func (export "trap") (param i32) unreachable)
            (func (export "hold") (param i32) call $pause call $return))
        (core instance $m (instantiate $m (with "" (instance
            (export "pause" (func $pause)) (export "return" (func $return))))))
        (func (export "hold") async (param "token" (borrow $t))
            (canon lift (core func $m "hold") async))
        (func (export "trap") (param "token" (own $t)) (canon lift (core func $m "trap")))
        (func (export "consume") (param "first" (own $t)) (param "second" (own $t))
            (canon lift (core func $m "consume"))))"#,
        )?,
    )?;
    let (destructor, mut drops) = mpsc::unbounded_channel();
    let mut linker = Linker::<SharedCtx>::new(&engine);
    linker
        .root()
        .func_wrap("notify-drop", move |_, (rep,): (u32,)| {
            destructor
                .send(rep)
                .expect("test is listening for guest drops");
            Ok(())
        })?;
    let (entered, mut paused) = mpsc::unbounded_channel();
    linker
        .root()
        .func_new_concurrent("paused", move |_, _, _, _| {
            let entered = entered.clone();
            Box::pin(async move {
                let (resume, resumed) = oneshot::channel::<()>();
                entered.send(resume).expect("test is waiting for the call");
                resumed.await.context("guest was never resumed")?;
                Ok(())
            })
        })?;
    let make = component.get_export_index(None, "make").unwrap();
    let context = |id| SharedCtx::new(Ctx::builder("test", id).build());
    let mut service = wasmtime::Store::new(&engine, context("service"));
    let group = service.data_mut().companion_group()?;
    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Success,
        ArgumentFailure,
        GuestTrap,
        CancelledBeforeEntry,
        CancelledInGuest,
        AbandonedInGuest,
    }
    let deadline = std::time::Duration::from_secs(5);
    // A successful resource round trip after each failure proves the original
    // service store can dispatch to a fresh incarnation of the same callee.
    for (sequence, outcome) in [
        Outcome::Success,
        Outcome::ArgumentFailure,
        Outcome::Success,
        Outcome::GuestTrap,
        Outcome::Success,
        Outcome::CancelledBeforeEntry,
        Outcome::Success,
        Outcome::CancelledInGuest,
        Outcome::Success,
        Outcome::AbandonedInGuest,
        Outcome::Success,
    ]
    .into_iter()
    .enumerate()
    {
        let rep = u32::try_from(sequence)?;
        let mut store = wasmtime::Store::new(&engine, context("callee"));
        let (lifetime, released) = oneshot::channel::<()>();
        store.data_mut().table.push(lifetime)?;
        let instance = linker.instantiate_async(&mut store, &component).await?;
        let result_types: Arc<[Type]> = instance
            .get_func(&mut store, make)
            .unwrap()
            .ty(&store)
            .results()
            .collect::<Vec<_>>()
            .into();
        let callee = CompanionEndpoint::start(store, instance, Arc::from("callee"), Weak::new());
        let weak = Arc::downgrade(&callee);
        group
            .companions
            .lock()
            .await
            .insert(Arc::from("callee"), weak.clone());
        let (reply, response) = oneshot::channel();
        callee
            .tx
            .send(CompanionCommand::Call(CompanionCallCommand {
                flag: None,
                func_idx: make,
                import_name: Arc::from("test"),
                export_name: Arc::from("make"),
                args: vec![CompanionVal::Plain(Val::U32(rep))],
                result_tys: result_types.clone(),
                reply,
            }))
            .ok()
            .context("callee stopped before constructor")?;
        let token = response
            .await??
            .pop()
            .context("constructor returned no token")?;
        let (export, args, transferred_owner) = if matches!(
            outcome,
            Outcome::CancelledInGuest | Outcome::AbandonedInGuest
        ) {
            let CompanionVal::OwnResource(guard) = token else {
                panic!("expected owned token")
            };
            let entry = guard.0.as_ref().unwrap().clone();
            let borrow = entry.acquire_borrow()?;
            (
                "hold",
                vec![CompanionVal::BorrowResource(entry, borrow)],
                Some(guard),
            )
        } else {
            let token = inject_result_val(&mut service.as_context_mut(), token)?;
            let mut captured = CapturedResources::capture(
                &mut service.as_context_mut(),
                std::slice::from_ref(&token),
            )?;
            let token =
                captured.extract_val(&mut service.as_context_mut(), &token, &result_types[0])?;
            if matches!(outcome, Outcome::ArgumentFailure) {
                // The second owner has the same component ID but belongs to another
                // incarnation. Preparing it must roll back the first transfer.
                let (tx, _commands) = mpsc::unbounded_channel();
                let stale = CompanionResourceEntry::new(Arc::from("callee"), 1, test_endpoint(tx));
                let stale = CompanionVal::OwnResource(OwnedEntryGuard::new(Arc::new(stale)));
                ("consume", vec![token, stale], None)
            } else if matches!(outcome, Outcome::GuestTrap) {
                ("trap", vec![token], None)
            } else {
                ("release", vec![token], None)
            }
        };
        let (reply, response) = oneshot::channel();
        callee
            .tx
            .send(CompanionCommand::Call(CompanionCallCommand {
                flag: None,
                func_idx: component.get_export_index(None, export).unwrap(),
                import_name: Arc::from("test"),
                export_name: Arc::from(export),
                args,
                result_tys: Arc::from([]),
                reply,
            }))
            .ok()
            .context("callee stopped before dispatch")?;
        let mut lease = Some(callee);
        if matches!(
            outcome,
            Outcome::CancelledInGuest | Outcome::AbandonedInGuest
        ) {
            let resume = timeout(deadline, paused.recv())
                .await?
                .context("guest did not enter")?;
            drop(transferred_owner);
            assert!(
                drops.try_recv().is_err(),
                "borrow allowed a premature destructor"
            );
            drop(response);
            drop(lease.take());
            tokio::task::yield_now().await;
            assert!(drops.try_recv().is_err(), "guest still holds the borrow");
            if matches!(outcome, Outcome::AbandonedInGuest) {
                // The guest cannot execute its destructor while it holds a
                // borrow forever. Tearing down the abandoned store releases
                // the host resource and cancels the suspended host import.
                let budget = crate::timeouts::abandoned_call_grace() + deadline;
                assert!(
                    timeout(budget, released)
                        .await
                        .context("abandoned store retained")?
                        .is_err()
                );
                assert!(resume.send(()).is_err());
                assert!(weak.upgrade().is_none());
                assert!(group.existing("callee").await.is_none());
                continue;
            }
            resume
                .send(())
                .expect("in-flight guest was lost on caller cancellation");
        } else if matches!(outcome, Outcome::CancelledBeforeEntry) {
            // The current-thread executor cannot begin this queued call until
            // after the receiver has closed.
            drop(response);
            drop(lease.take());
        } else if matches!(outcome, Outcome::Success) {
            assert!(timeout(deadline, response).await???.is_empty());
        } else if matches!(outcome, Outcome::GuestTrap) {
            let endpoint = lease.as_ref().expect("caller owns its active callee");
            let error = timeout(deadline, endpoint.receive_reply(response))
                .await?
                .err()
                .context("guest trap returned success")?;
            assert!(format!("{error:#}").contains("unreachable"), "{error:#}");
        } else {
            let error = timeout(deadline, response)
                .await??
                .err()
                .context("stale resource was accepted")?;
            assert!(
                format!("{error:#}").contains("previous store incarnation"),
                "{error:#}"
            );
        }
        drop(lease);
        // A trapping guest has already taken ownership and cannot run its
        // remaining destructors. Store teardown releases its resource table.
        if !matches!(outcome, Outcome::GuestTrap) {
            assert_eq!(
                timeout(deadline, drops.recv())
                    .await
                    .with_context(|| format!("guest destructor did not run after {outcome:?}"))?,
                Some(rep)
            );
        }
        timeout(deadline, async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("idle callee retained after ownership cleanup")?;
        assert!(
            timeout(deadline, released).await?.is_err(),
            "store outlived the call"
        );
        assert!(group.existing("callee").await.is_none());
        assert!(drops.try_recv().is_err(), "duplicate resource destructor");
    }
    Ok(())
}

#[tokio::test]
async fn failed_nested_argument_drops_foreign_proxy_before_the_callee_retires() -> anyhow::Result<()>
{
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let engine = wasmtime::Engine::default();
    let ctx = SharedCtx::new(Ctx::builder("test", "callee").build());
    let mut store = wasmtime::Store::new(&engine, ctx);
    let (tx, _commands) = mpsc::unbounded_channel();
    let callee = test_endpoint(tx);
    let owner = PayloadOwner {
        id: Arc::from("callee"),
        endpoint: Arc::downgrade(&callee),
        resources: Arc::default(),
        sequence: Arc::new(AtomicU64::new(1)),
    };
    store.data_mut().payload_owner = Some(owner.clone());

    let (drops, mut notifications) = mpsc::unbounded_channel();
    let donor = test_endpoint(drops);
    let donor_lease = Arc::downgrade(&donor);
    let foreign = CompanionResourceEntry::new(Arc::from("donor"), 42, donor);
    let (tx, _stale_commands) = mpsc::unbounded_channel();
    let stale = CompanionResourceEntry::new(owner.id.clone(), 1, test_endpoint(tx));
    let argument = CompanionVal::Tuple(vec![
        CompanionVal::OwnResource(OwnedEntryGuard::new(Arc::new(foreign))),
        CompanionVal::OwnResource(OwnedEntryGuard::new(Arc::new(stale))),
    ]);
    let mut transfers = PreparedArguments::default();
    let error = inject_param_into_callee(
        &mut store.as_context_mut(),
        &owner.id,
        &owner.resources,
        argument,
        &mut transfers,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("previous store incarnation"));
    transfers.rollback(&mut store.as_context_mut())?;
    assert!(
        store.data().table.is_empty(),
        "foreign proxy remained in the live callee"
    );
    assert!(matches!(
        notifications.try_recv()?,
        CompanionCommand::DropResource {
            resource_id: 42,
            ..
        }
    ));
    assert!(donor_lease.upgrade().is_none());
    assert!(notifications.try_recv().is_err());
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
fn borrow_callback_component() -> anyhow::Result<(wasmtime::Engine, Component)> {
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model_async(true)
        .wasm_component_model_async_stackful(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = borrow_forwarder(&engine)?;
    Ok((engine, component))
}

#[cfg(feature = "host-component-plugins")]
fn borrow_forwarder(engine: &wasmtime::Engine) -> anyhow::Result<Component> {
    let component = Component::new(
        engine,
        wat::parse_str(
            r#"(component
        (import "token" (type $token (sub resource)))
        (import "route" (func $route async (param "value" (borrow $token))))
        (core func $route (canon lower (func $route)))
        (core func $drop (canon resource.drop $token))
        (core func $return (canon task.return))
        (core module $m
            (import "" "route" (func $route (param i32)))
            (import "" "drop" (func $drop (param i32)))
            (import "" "return" (func $return))
            (func (export "invoke") (param i32)
                local.get 0 call $route
                local.get 0 call $drop call $return))
        (core instance $m (instantiate $m (with "" (instance
            (export "return" (func $return)) (export "route" (func $route)) (export "drop" (func $drop))))))
        (func (export "invoke") async (param "value" (borrow $token))
            (canon lift (core func $m "invoke") async)))"#,
        )?,
    )?;
    Ok(component)
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn callback_without_a_route_releases_the_lifted_borrow() -> anyhow::Result<()> {
    use wasmtime::component::Linker;
    let (engine, component) = borrow_callback_component()?;
    let mut linker = Linker::<SharedCtx>::new(&engine);
    link_resource(&mut linker.root(), "token")?;
    linker
        .root()
        .func_new_concurrent("route", |accessor, _, args, _| {
            Box::pin(drop_unrouted_handles(accessor, args))
        })?;
    let mut store = wasmtime::Store::new(
        &engine,
        SharedCtx::new(Ctx::builder("test", "plugin").build()),
    );
    let instance = linker.instantiate_async(&mut store, &component).await?;
    let invoke = instance.get_func(&mut store, "invoke").unwrap();
    let (released, mut notifications) = mpsc::unbounded_channel();
    let endpoint = test_endpoint(released);
    let owner = Arc::downgrade(&endpoint);
    let entry = Arc::new(CompanionResourceEntry::new(
        Arc::from("callee"),
        19,
        endpoint,
    ));
    let resource = store
        .data_mut()
        .table
        .push(CompanionResource { entry, owned: true })?
        .try_into_resource_any(&mut store)?;
    for _ in 0..2 {
        store
            .run_concurrent(async |accessor| {
                invoke
                    .call_concurrent(accessor, &[Val::Resource(resource)], &mut [])
                    .await
            })
            .await??;
    }
    let proxy = resource.try_into_resource::<CompanionResource>(&mut store)?;
    store.data_mut().table.delete(proxy)?;
    assert!(matches!(
        notifications.try_recv()?,
        CompanionCommand::DropResource {
            resource_id: 19,
            ..
        }
    ));
    assert!(owner.upgrade().is_none());
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn plugin_borrow_survives_callee_cancellation_and_releases_each_store() -> anyhow::Result<()>
{
    use crate::engine::store::resource_bridge::{ProxyResource, proxy_resource_type};
    let (mut plugin, make, mut drops) = plugin_with_resource_destructor().await?;
    let mut values = [Val::Bool(false)];
    make.call_async(&mut plugin, &[Val::U32(37)], &mut values)
        .await?;
    let [Val::Resource(owner)] = values else {
        unreachable!()
    };
    let engine = plugin.engine().clone();
    let forwarder = borrow_forwarder(&engine)?;
    let (entered, mut entries) = mpsc::unbounded_channel();
    let mut workload_linker = wasmtime::component::Linker::<SharedCtx>::new(&engine);
    workload_linker
        .root()
        .resource("token", proxy_resource_type(), |_, _| Ok(()))?;
    workload_linker
        .root()
        .func_new_concurrent("route", move |accessor, _, args, _| {
            let entered = entered.clone();
            Box::pin(async move {
                let [Val::Resource(handle)] = args else {
                    unreachable!()
                };
                assert!(!handle.owned());
                let id = accessor.with(|mut access| -> wasmtime::Result<_> {
                    let proxy = handle.try_into_resource::<ProxyResource>(&mut access)?;
                    Ok(access.data_mut().table.get(&proxy)?.proxy_id)
                })?;
                let (resume, wait) = oneshot::channel();
                entered.send((id, resume)).unwrap();
                let _ = wait.await;
                Ok(())
            })
        })?;
    let pre = workload_linker.instantiate_pre(&forwarder)?;
    let func_idx = forwarder.get_export_index(None, "invoke").unwrap();
    let (sent, mut pending) = mpsc::unbounded_channel();
    let mut linker = wasmtime::component::Linker::<SharedCtx>::new(&engine);
    linker.root().resource("token", owner.ty(), |_, _| Ok(()))?;
    linker
        .root()
        .func_new_concurrent("route", move |accessor, signature, args, _| {
            let pre = pre.clone();
            let sent = sent.clone();
            Box::pin(async move {
                let mut store = wasmtime::Store::new(
                    pre.engine(),
                    SharedCtx::new(Ctx::builder("test", "callee").build()),
                );
                let released = store.data().dropped.token();
                let instance = pre.instantiate_async(&mut store).await?;
                let callee =
                    CompanionEndpoint::start(store, instance, Arc::from("callee"), Weak::new());
                let (mut captured, args) = accessor.with(|mut access| -> wasmtime::Result<_> {
                    let mut store = access.as_context_mut();
                    let mut captured = CapturedResources::capture(&mut store, args)?;
                    let types = signature.params().map(|(_, ty)| ty).collect::<Vec<_>>();
                    let args = captured.extract_params(&mut store, args, &types)?;
                    Ok((captured, args))
                })?;
                let (reply, response) = oneshot::channel();
                callee
                    .tx
                    .send(CompanionCommand::Call(CompanionCallCommand {
                        flag: None,
                        func_idx,
                        import_name: "test".into(),
                        export_name: "invoke".into(),
                        args,
                        result_tys: Arc::from([]),
                        reply,
                    }))
                    .ok()
                    .context("callee stopped")?;
                let (cancel, cancelled) = oneshot::channel::<()>();
                sent.send((cancel, released)).unwrap();
                tokio::select! {
                    result = response => { result.context("callee lost its reply")??; }
                    Ok(()) = cancelled => {}
                }
                drop(callee);
                captured.finish_loans(accessor).await
            })
        })?;
    let forward = linker.instantiate_async(&mut plugin, &forwarder).await?;
    let invoke = forward.get_func(&mut plugin, "invoke").unwrap();
    for cancel_call in [true, false] {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            plugin.run_concurrent(async |accessor| -> wasmtime::Result<()> {
                let call = async {
                    invoke
                        .call_concurrent(accessor, &[Val::Resource(owner)], &mut [])
                        .await
                };
                let control = async {
                    let (cancel, released) = pending.recv().await.unwrap();
                    let (id, resume) = entries.recv().await.unwrap();
                    accessor.with(|mut access| {
                        let real = access
                            .data_mut()
                            .resource_registry
                            .as_mut()
                            .unwrap()
                            .get(id)
                            .unwrap();
                        assert_eq!(real.ty(), owner.ty());
                        assert!(!real.owned());
                    });
                    assert!(!released.is_cancelled());
                    if cancel_call {
                        cancel.send(()).unwrap();
                        released.cancelled().await;
                        assert!(resume.send(()).is_err());
                    } else {
                        resume.send(()).unwrap();
                        released.cancelled().await;
                    }
                    Ok(())
                };
                tokio::try_join!(call, control)?;
                Ok(())
            }),
        )
        .await???;
        assert!(
            plugin
                .data_mut()
                .resource_registry
                .as_mut()
                .unwrap()
                .drain_all()
                .is_empty()
        );
        assert!(drops.try_recv().is_err());
    }
    owner.resource_drop_async(&mut plugin).await?;
    assert_eq!(drops.try_recv()?, 37);
    assert!(drops.try_recv().is_err());
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
async fn plugin_with_resource_destructor() -> anyhow::Result<(
    wasmtime::Store<SharedCtx>,
    wasmtime::component::Func,
    mpsc::UnboundedReceiver<u32>,
)> {
    use wasmtime::component::Linker;
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model_async(true)
        .wasm_component_model_async_stackful(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        wat::parse_str(
            r#"(component
        (import "dropped" (func $dropped (param "rep" u32)))
        (core func $drop (canon lower (func $dropped)))
        (type $resource (resource (rep i32) (dtor (core func $drop))))
        (export $token "token" (type $resource))
        (core func $make (canon resource.new $resource))
        (func (export "make") (param "rep" u32) (result (own $token))
            (canon lift (core func $make))))"#,
        )?,
    )?;
    let (dtor, drops) = mpsc::unbounded_channel();
    let mut linker = Linker::<SharedCtx>::new(&engine);
    linker
        .root()
        .func_wrap("dropped", move |_, (rep,): (u32,)| {
            dtor.send(rep)
                .expect("test is listening for destructor calls");
            Ok(())
        })?;
    let mut store = wasmtime::Store::new(
        &engine,
        SharedCtx::new(Ctx::builder("test", "plugin").build()).with_resource_registry(),
    );
    let instance = linker.instantiate_async(&mut store, &component).await?;
    let make = instance.get_func(&mut store, "make").unwrap();
    Ok((store, make, drops))
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn cancelled_plugin_transfers_release_the_original_guest_resource() -> anyhow::Result<()> {
    use crate::engine::store::relocate;
    let (mut plugin, make, mut drops) = plugin_with_resource_destructor().await?;
    let ty = make.ty(&plugin).results().next().unwrap();
    for rep in 1..=3 {
        let mut result = [Val::Bool(false)];
        make.call_async(&mut plugin, &[Val::U32(rep)], &mut result)
            .await?;
        let value = relocate::extract(plugin.as_context_mut(), &result[0], &ty, &mut Vec::new())?;
        if rep == 1 {
            // Reply cancelled before the caller receives the result.
            drop(value);
        } else {
            let mut caller = wasmtime::Store::new(
                plugin.engine(),
                SharedCtx::new(Ctx::builder("workload", "caller").build()),
            );
            let value = relocate::inject(caller.as_context_mut(), value)?;
            if rep == 3 {
                // A second call transfers the proxy back but its arguments are discarded.
                drop(relocate::extract(
                    caller.as_context_mut(),
                    &value,
                    &ty,
                    &mut Vec::new(),
                )?);
            }
            // A caller that stops cannot run its guest-side proxy destructor.
            drop(caller);
        }
        let dropped = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            plugin.run_concurrent(async |_| drops.recv().await),
        )
        .await??;
        assert_eq!(dropped, Some(rep));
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
    assert!(drops.try_recv().is_err());
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn rejected_callback_drops_nested_resources_and_closes_readers() -> anyhow::Result<()> {
    use wasmtime::component::StreamReader;
    let (mut store, make, mut drops) = plugin_with_resource_destructor().await?;
    let mut token = [Val::Bool(false)];
    make.call_async(&mut store, &[Val::U32(37)], &mut token)
        .await?;
    let stream = StreamReader::new(&mut store, vec![1u32])?;
    let mut stream = stream.try_into_stream_any(&mut store)?;
    let future = FutureReader::new(&mut store, std::future::pending::<wasmtime::Result<u32>>())?;
    let mut future = future.try_into_future_any(&mut store)?;
    let args = [Val::Record(vec![
        (
            "token".into(),
            Val::Option(Some(Box::new(token[0].clone()))),
        ),
        (
            "async".into(),
            Val::Tuple(vec![
                Val::Future(future.clone()),
                Val::Stream(stream.clone()),
            ]),
        ),
    ])];
    store
        .run_concurrent(async |accessor| drop_unrouted_handles(accessor, &args).await)
        .await??;
    assert_eq!(drops.try_recv()?, 37);
    assert!(drops.try_recv().is_err());
    assert!(stream.close(&mut store).is_err());
    assert!(future.close(&mut store).is_err());
    Ok(())
}

#[tokio::test]
async fn sync_native_stream_borrow_releases_companion_after_return_trap_or_cancel()
-> anyhow::Result<()> {
    use wasmtime::component::Linker;
    use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
    use wasmtime_wasi_io::streams::DynOutputStream;
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();

    let mut config = wasmtime::Config::new();
    config.wasm_component_model_async(true);
    let engine = wasmtime::Engine::new(&config)?;
    let component = Component::new(
        &engine,
        wat::parse_str(
            r#"(component
        (import "stream" (type $s (sub resource)))
        (import "write" (func $write (param "s" (borrow $s)) (param "mode" u32)))
        (core func $write (canon lower (func $write)))
        (core func $drop (canon resource.drop $s))
        (core module $m
            (import "" "write" (func $write (param i32 i32)))
            (import "" "drop" (func $drop (param i32)))
            (func (export "send") (param i32 i32)
                local.get 0 local.get 1 call $write local.get 0 call $drop))
        (core instance $m (instantiate $m (with "" (instance
            (export "write" (func $write)) (export "drop" (func $drop))))))
        (func (export "send") (param "s" (borrow $s)) (param "mode" u32)
            (canon lift (core func $m "send"))))"#,
        )?,
    )?;
    let (entered, mut waiting) = mpsc::unbounded_channel::<()>();
    let (failed, mut failures) = mpsc::unbounded_channel::<()>();
    let mut linker = Linker::<SharedCtx>::new(&engine);
    linker
        .root()
        .resource("stream", ResourceType::host::<DynOutputStream>(), |_, _| {
            Ok(())
        })?;
    linker
        .root()
        .func_new_async("write", move |mut store, _, args, _| {
            let entered = entered.clone();
            let failed = failed.clone();
            Box::new(async move {
                let [Val::Resource(any), Val::U32(mode)] = args else {
                    unreachable!()
                };
                let output = any.try_into_resource::<DynOutputStream>(&mut store)?;
                let writer = store.data_mut().table.get_mut(&output)?;
                assert!(writer.check_write()? > 0);
                writer.write(bytes::Bytes::from_static(b"x"))?;
                writer.flush()?;
                match mode {
                    0 => Ok(()),
                    1 => {
                        failed.send(()).unwrap();
                        wasmtime::bail!("intentional write failure")
                    }
                    _ => {
                        entered.send(()).unwrap();
                        std::future::pending().await
                    }
                }
            })
        })?;
    let context = |id| SharedCtx::new(Ctx::builder("test", id).build());
    let mut service = wasmtime::Store::new(&engine, context("service"));
    let pipe = MemoryOutputPipe::new(32);
    let output = service
        .data_mut()
        .table
        .push(Box::new(pipe.clone()) as DynOutputStream)?;
    let deadline = std::time::Duration::from_secs(5);
    for mode in 0..=2 {
        let mut store = wasmtime::Store::new(&engine, context("callee"));
        let (lifetime, released) = oneshot::channel::<()>();
        store.data_mut().table.push(lifetime)?;
        let instance = linker.instantiate_async(&mut store, &component).await?;
        let func_idx = component.get_export_index(None, "send").unwrap();
        let tys = instance
            .get_func(&mut store, func_idx)
            .unwrap()
            .ty(&store)
            .params()
            .map(|(_, ty)| ty)
            .collect::<Vec<_>>();
        let owner = CompanionEndpoint::start(store, instance, Arc::from("callee"), Weak::new());
        let weak = Arc::downgrade(&owner);
        let borrow = Resource::<DynOutputStream>::new_borrow(output.rep())
            .try_into_resource_any(&mut service)?;
        let args = [Val::Resource(borrow), Val::U32(mode)];
        let mut lender = native_stream::Lender::new(service.as_context_mut());
        let mut captured = CapturedResources::capture_sync(&mut lender, &args)?;
        let args = captured.extract_params(&mut lender.store, &args, &tys)?;
        let (reply, response) = oneshot::channel();
        owner
            .tx
            .send(CompanionCommand::Call(CompanionCallCommand {
                flag: None,
                func_idx,
                import_name: "native".into(),
                export_name: "send".into(),
                args,
                result_tys: Arc::from([]),
                reply,
            }))
            .ok()
            .context("companion closed before call")?;
        match mode {
            0 => {
                timeout(deadline, response).await???;
            }
            1 => {
                timeout(deadline, failures.recv())
                    .await?
                    .context("callee did not reach the failing write")?;
                // Wasmtime can terminate the store event loop on the trap
                // before the command handler gets to forward its reply.
                assert!(!matches!(timeout(deadline, response).await?, Ok(Ok(_))));
            }
            _ => {
                timeout(deadline, waiting.recv())
                    .await?
                    .context("callee stopped before suspension")?;
                drop(response);
            }
        }
        drop(lender);
        drop(owner);
        assert!(timeout(deadline, released).await?.is_err());
        assert!(weak.upgrade().is_none());
        let writer = service.data_mut().table.get_mut(&output)?;
        assert!(writer.check_write()? > 0);
        writer.write(bytes::Bytes::from_static(b"y"))?;
    }
    assert_eq!(pipe.contents(), b"xyxyxy"[..]);
    service.data_mut().table.delete(output)?;
    assert!(service.data().table.is_empty());
    Ok(())
}

#[tokio::test]
async fn nested_error_context_is_rebuilt_without_reusing_a_destination_index() -> anyhow::Result<()>
{
    use crate::engine::store::{error_context::Adapter, relocate};
    use wasmtime::component::ErrorContext;

    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut config = wasmtime::Config::new();
    config
        .wasm_component_model_async(true)
        .wasm_component_model_error_context(true);
    let engine = wasmtime::Engine::new(&config)?;
    let shape = Component::new(
        &engine,
        wat::parse_str(
            r#"(component
        (import "log" (func (param "errors" (list error-context)))))"#,
        )?,
    )?;
    let ComponentItem::ComponentFunc(log) =
        shape.component_type().imports(&engine).next().unwrap().1.ty
    else {
        unreachable!()
    };
    let ty = log.params().next().unwrap().1;
    let adapter = Adapter::for_component(&shape).context("missing error-context adapter")?;
    let mut origin = TestStore::new(
        &engine,
        SharedCtx::new(Ctx::builder("test", "origin").build()),
    );
    let mut dest = TestStore::new(
        &engine,
        SharedCtx::new(Ctx::builder("test", "destination").build()),
    );
    adapter.install(&mut origin).await?;
    adapter.install(&mut dest).await?;
    let src_guest = error_context_fixture(&mut origin).await?;
    let dst_guest = error_context_fixture(&mut dest).await?;
    let src_make = src_guest.get_typed_func::<(String,), (ErrorContext,)>(&mut origin, "make")?;
    let dst_make = dst_guest.get_typed_func::<(String,), (ErrorContext,)>(&mut dest, "make")?;
    let dst_read = dst_guest.get_typed_func::<(ErrorContext,), (String,)>(&mut dest, "read")?;
    let sentinel = dst_make
        .call_async(&mut dest, ("other error".into(),))
        .await?;
    let messages = [String::new(), "α".repeat(65536), "stream 🦀".into()];
    let mut values = Vec::new();
    for text in &messages {
        values.push(
            src_make
                .call_async(&mut origin, (text.clone(),))
                .await?
                .0
                .into_val(),
        );
    }
    let mut dones = Vec::new();
    let mut value =
        relocate::extract(origin.as_context_mut(), &Val::List(values), &ty, &mut dones)?;
    let (read, rebuilt) = timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            origin.run_concurrent(async |_| {
                for done in dones {
                    let _ = done.await;
                }
            }),
            dest.run_concurrent(async |accessor| {
                relocate::prepare(accessor, std::slice::from_mut(&mut value)).await
            })
        )
    })
    .await?;
    read?;
    rebuilt??;
    let Val::List(errors) = relocate::inject(dest.as_context_mut(), value)? else {
        unreachable!()
    };
    assert_eq!(errors.len(), messages.len());
    for (error, text) in errors.into_iter().zip(messages) {
        let error = ErrorContext::from_val(&mut dest, &error)?;
        assert_eq!(dst_read.call_async(&mut dest, (error,)).await?.0, text);
    }
    assert_eq!(
        dst_read.call_async(&mut dest, sentinel).await?.0,
        "other error"
    );
    Ok(())
}

#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn failed_callback_releases_only_untransferred_handles() -> anyhow::Result<()> {
    use wasmtime::component::StreamReader;
    let (mut store, make, mut drops) = plugin_with_resource_destructor().await?;
    let token_ty = make.ty(&store).results().next().unwrap();
    for partial in [false, true] {
        let mut token = [Val::Bool(false)];
        let rep = u32::from(partial);
        make.call_async(&mut store, &[Val::U32(rep)], &mut token)
            .await?;
        let borrow = Resource::<u32>::new_borrow(7).try_into_resource_any(&mut store)?;
        let mut stream =
            StreamReader::new(&mut store, vec![1u32])?.try_into_stream_any(&mut store)?;
        let mut future =
            FutureReader::new(&mut store, std::future::pending::<wasmtime::Result<u32>>())?
                .try_into_future_any(&mut store)?;
        let args = [
            token[0].clone(),
            Val::Resource(borrow),
            Val::Tuple(vec![
                Val::Stream(stream.clone()),
                Val::Future(future.clone()),
            ]),
        ];
        let mut captured = CapturedResources::capture(&mut store.as_context_mut(), &args)?;
        if partial {
            let err = captured
                .extract_params(
                    &mut store.as_context_mut(),
                    &[args[0].clone(), Val::Tuple(vec![])],
                    &[token_ty.clone(), Type::Borrow(borrow.ty())],
                )
                .err()
                .unwrap();
            assert!(
                err.to_string()
                    .contains("unsupported handle type across companion boundary")
            );
            assert_eq!(captured.extracted_handles, 1);
        }
        store
            .run_concurrent(async |accessor| captured.release_remaining(accessor, &args).await)
            .await??;
        let dropped = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.run_concurrent(async |_| drops.recv().await),
        )
        .await??;
        assert_eq!(dropped, Some(rep));
        assert!(drops.try_recv().is_err());
        assert!(
            store
                .data_mut()
                .resource_registry
                .as_mut()
                .unwrap()
                .drain_all()
                .is_empty()
        );
        assert!(stream.close(&mut store).is_err());
        assert!(future.close(&mut store).is_err());
    }
    Ok(())
}
