use super::*;
use crate::engine::instance_driver::{InstanceDriver, InstanceJob, LinkedCall, LinkedJob};
use crate::engine::instance_pool::ComponentInstance;
use crate::engine::workload::RequestCounter;

#[tokio::test]
async fn a_trigger_service_without_cli_run_is_valid() -> anyhow::Result<()> {
    let runtime = crate::engine::Engine::builder()
        .with_pooling_allocator(false)
        .build()?;
    let engine = runtime.inner();
    let component = wasmtime::component::Component::new(engine, wat::parse_str("(component)")?)?;
    let pre = wasmtime::component::Linker::<SharedCtx>::new(engine).instantiate_pre(&component)?;
    let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("no-run", "no-run").build());
    let mut store = Store::new(engine, data);
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(tx);
    run_trigger_driver(
        &mut store,
        &pre,
        vec![Ingress::Guest(rx)],
        CliRunError::Fatal,
    )
    .await
}

/// The workload supervision fixture with its HTTP and messaging handlers
/// exported, both of which trap, and its `cli/run` returning at once.
fn trapping_service(engine: &wasmtime::Engine) -> anyhow::Result<InstancePre<SharedCtx>> {
    supervision_service(engine, None)
}

/// The supervision fixture, whose `cli/run` awaits the host's `probe`. With
/// `stall_probe` the probe signals it was reached and never answers, so a call
/// to `run` stays in flight.
fn supervision_service(
    engine: &wasmtime::Engine,
    stall_probe: Option<Arc<tokio::sync::Notify>>,
) -> anyhow::Result<InstancePre<SharedCtx>> {
    let wat = include_str!("../../engine/workload_supervision_fixture.wat")
        .replace(
            "HTTP_EXPORT",
            r#"(export "wasi:http/handler@0.3.0" (instance $http))"#,
        )
        .replace(
            "MESSAGING_EXPORT",
            r#"(export "wasmcloud:messaging/handler@0.3.0" (instance $messaging))"#,
        )
        .replace("AFTER_PROBE", "");
    let component = wasmtime::component::Component::new(engine, wat::parse_str(&wat)?)?;
    let mut linker = wasmtime::component::Linker::<SharedCtx>::new(engine);
    wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;
    linker
        .instance("test:supervision/linked@0.1.0")?
        .func_wrap("next", |_, ()| Ok((0_u32,)))?;
    linker
        .instance("test:supervision/probe@0.1.0")?
        .func_wrap_concurrent("probe", move |_, _: (u32, u32)| {
            let stall_probe = stall_probe.clone();
            Box::pin(async move {
                if let Some(parked) = stall_probe {
                    parked.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok((0_u32,))
            })
        })?;
    Ok(linker.instantiate_pre(&component)?)
}

/// Serve `ingress` on a service whose handlers trap, until the store faults.
async fn serve_until_trap(ingress: Ingress) -> anyhow::Result<()> {
    let runtime = crate::engine::Engine::builder()
        .with_pooling_allocator(false)
        .build()?;
    let engine = runtime.inner();
    let pre = trapping_service(engine)?;
    let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("service", "service").build());
    let mut store = Store::new(engine, data);
    let driven = run_trigger_driver(&mut store, &pre, vec![ingress], CliRunError::Logged);
    let fault = tokio::time::timeout(std::time::Duration::from_secs(10), driven)
        .await?
        .expect_err("the handler must trap");
    assert!(format!("{fault:#}").contains("unreachable"), "{fault:#}");
    Ok(())
}

/// A trap ends the store with the request's task still on it, so the request
/// is answered with the fault rather than its reply being dropped. The answer
/// leaves the cause out: the caller may be another workload.
#[tokio::test]
async fn a_service_fault_answers_its_in_flight_http_request() -> anyhow::Result<()> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "in-flight request",
        std::time::Duration::from_secs(5),
    );
    tx.send(ServiceHttpJob {
        req: hyper::Request::builder()
            .uri("http://service.test/")
            .body(wasmtime_wasi_http::WasiBody::default())?,
        resp_tx,
        abandoned: call.flag(),
    })
    .await
    .map_err(|_| anyhow::anyhow!("the channel must take the request"))?;
    serve_until_trap(Ingress::Http(rx)).await?;

    let error = match resp_rx.await {
        Ok(Ok(_)) => anyhow::bail!("a trapping handler must not respond"),
        Ok(Err(error)) => format!("{error:#}"),
        Err(_) => anyhow::bail!("the in-flight request's reply was dropped"),
    };
    assert!(error.contains("the workload's service faulted"), "{error}");
    assert!(!error.contains("unreachable"), "{error}");
    drop(tx);
    Ok(())
}

/// The messaging twin of `a_service_fault_answers_its_in_flight_http_request`.
#[tokio::test]
async fn a_service_fault_answers_its_in_flight_message_delivery() -> anyhow::Result<()> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "in-flight delivery",
        std::time::Duration::from_secs(5),
    );
    tx.send(MessagingJob {
        msg: BrokerMessage {
            subject: "in-flight".into(),
            body: vec![],
            reply_to: None,
        },
        result_tx,
        abandoned: call.flag(),
        attributes: Arc::from([]),
    })
    .await
    .map_err(|_| anyhow::anyhow!("the channel must take the delivery"))?;
    serve_until_trap(Ingress::Messaging(rx)).await?;

    let error = result_rx
        .await
        .map_err(|_| anyhow::anyhow!("the in-flight delivery's reply was dropped"))?
        .expect_err("a trapping handler must not succeed");
    assert!(error.contains("the workload's service faulted"), "{error}");
    assert!(error.contains("unreachable"), "{error}");
    drop(tx);
    Ok(())
}

/// Give `job` to a pooled instance of the trapping service. The engine and the
/// driver are returned so they live while the caller waits for the answer.
async fn pool_until_trap(
    job: InstanceJob,
) -> anyhow::Result<(crate::engine::Engine, InstanceDriver)> {
    let runtime = crate::engine::Engine::builder()
        .with_pooling_allocator(false)
        .build()?;
    let engine = runtime.inner();
    let pre = trapping_service(engine)?;
    let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("pooled", "pooled").build());
    let mut store = Store::new(engine, data);
    let instance = pre.instantiate_async(&mut store).await?;
    let driver = InstanceDriver::spawn(ComponentInstance { store, instance }, &job, 1, None)
        .map_err(|_| anyhow::anyhow!("the instance must take the job"))?;
    driver
        .try_send(job)
        .map_err(|_| anyhow::anyhow!("the instance must admit the job"))?;
    Ok((runtime, driver))
}

/// The pooled twin of `a_service_fault_answers_its_in_flight_http_request`.
#[tokio::test]
async fn a_pooled_fault_answers_its_in_flight_http_request() -> anyhow::Result<()> {
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "in-flight pooled request",
        std::time::Duration::from_secs(5),
    );
    let (_runtime, driver) = pool_until_trap(InstanceJob::Http(
        Box::new(ServiceHttpJob {
            req: hyper::Request::builder()
                .uri("http://pooled.test/")
                .body(wasmtime_wasi_http::WasiBody::default())?,
            resp_tx,
            abandoned: call.flag(),
        }),
        None,
    ))
    .await?;

    let answered = tokio::time::timeout(std::time::Duration::from_secs(10), resp_rx).await?;
    let error = match answered {
        Ok(Ok(_)) => anyhow::bail!("a trapping handler must not respond"),
        Ok(Err(error)) => format!("{error:#}"),
        Err(_) => anyhow::bail!("the in-flight request's reply was dropped"),
    };
    assert!(error.contains("pooled instance faulted"), "{error}");
    assert!(!error.contains("unreachable"), "{error}");
    assert!(driver.is_gone(), "the trapped instance must be gone");
    Ok(())
}

/// Pooled driver over a fixture component.
async fn pooled_driver_for_fixture(
    fixture: &str,
    job: &InstanceJob,
) -> anyhow::Result<(crate::engine::Engine, InstanceDriver)> {
    let runtime = crate::engine::Engine::builder()
        .with_pooling_allocator(false)
        .build()?;
    let path = format!("{}/tests/wasm/{fixture}", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(path)?;
    let (component, linker) = runtime.prepare_host_component(&bytes).await?;
    let pre = linker.instantiate_pre(&component)?;
    let engine = runtime.inner();
    let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("pooled", "pooled").build());
    let mut store = Store::new(engine, data);
    store.set_epoch_deadline(u64::MAX / 2);
    let instance = pre.instantiate_async(&mut store).await?;
    let driver = InstanceDriver::spawn(ComponentInstance { store, instance }, job, 1, None)
        .map_err(|_| anyhow::anyhow!("the instance must take the job"))?;
    Ok((runtime, driver))
}

/// Pooled guard survives a disconnect before the head.
#[tokio::test]
async fn pooled_guard_survives_disconnect_before_the_head() -> anyhow::Result<()> {
    let counter = Arc::new(RequestCounter::default());
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = counter
        .try_hold(&released)
        .expect("the workload is not stopping");
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "wedged pooled request",
        std::time::Duration::from_secs(600),
    );
    let job = InstanceJob::Http(
        Box::new(ServiceHttpJob {
            req: hyper::Request::builder()
                .uri("http://pooled.test/wedge")
                .body(wasmtime_wasi_http::WasiBody::default())?,
            resp_tx,
            abandoned: call.flag(),
        }),
        Some(guard),
    );
    let (_runtime, driver) = pooled_driver_for_fixture("http_sleeper.wasm", &job).await?;
    driver
        .try_send(job)
        .map_err(|_| anyhow::anyhow!("the instance must admit the job"))?;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    for _ in 0..10_000 {
        if driver.in_flight() == 1 && counter.in_flight() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(driver.in_flight(), 1, "the wedged call was never admitted");
    assert_eq!(
        counter.in_flight(),
        1,
        "the wedged call never took its hold"
    );

    drop(resp_rx);
    assert_eq!(
        counter.in_flight(),
        1,
        "in-flight hold dropped with the client while the guest was still running"
    );

    drop(driver);
    for _ in 0..10_000 {
        if counter.in_flight() == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(counter.in_flight(), 0, "in-flight hold leaked");
    Ok(())
}

/// Pooled guard outlasts the head until the body is read.
#[tokio::test]
async fn pooled_guard_outlasts_the_head_until_the_body_is_read() -> anyhow::Result<()> {
    use http_body_util::BodyExt as _;

    let counter = Arc::new(RequestCounter::default());
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = counter
        .try_hold(&released)
        .expect("the workload is not stopping");
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "pooled request with a held body",
        std::time::Duration::from_secs(600),
    );
    let job = InstanceJob::Http(
        Box::new(ServiceHttpJob {
            req: hyper::Request::builder()
                .uri("http://pooled.test/")
                .body(wasmtime_wasi_http::WasiBody::default())?,
            resp_tx,
            abandoned: call.flag(),
        }),
        Some(guard),
    );
    let (_runtime, driver) = pooled_driver_for_fixture("http_handler_p3.wasm", &job).await?;
    driver
        .try_send(job)
        .map_err(|_| anyhow::anyhow!("the instance must admit the job"))?;

    let resp = tokio::time::timeout(std::time::Duration::from_secs(10), resp_rx)
        .await?
        .map_err(|_| anyhow::anyhow!("the pooled instance dropped the request"))??;
    assert_eq!(
        counter.in_flight(),
        1,
        "in-flight hold dropped at the response head while delivery was still owed"
    );

    let collected = resp.into_body().collect().await?;
    assert_eq!(collected.to_bytes(), "hello from p3");
    for _ in 0..10_000 {
        if counter.in_flight() == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(counter.in_flight(), 0, "in-flight hold leaked");
    Ok(())
}

/// The pooled twin of `a_service_fault_answers_its_in_flight_message_delivery`.
#[tokio::test]
async fn a_pooled_fault_answers_its_in_flight_message_delivery() -> anyhow::Result<()> {
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "in-flight pooled delivery",
        std::time::Duration::from_secs(5),
    );
    let (_runtime, driver) = pool_until_trap(InstanceJob::Messaging(Box::new(MessagingJob {
        msg: BrokerMessage {
            subject: "in-flight".into(),
            body: vec![],
            reply_to: None,
        },
        result_tx,
        abandoned: call.flag(),
        attributes: Arc::from([]),
    })))
    .await?;

    let error = tokio::time::timeout(std::time::Duration::from_secs(10), result_rx)
        .await?
        .map_err(|_| anyhow::anyhow!("the in-flight delivery's reply was dropped"))?
        .expect_err("a trapping handler must not succeed");
    assert!(error.contains("pooled instance faulted"), "{error}");
    assert!(error.contains("unreachable"), "{error}");
    assert!(driver.is_gone(), "the trapped instance must be gone");
    Ok(())
}

/// One plugin store serves every workload, so a fault one workload's call
/// causes must not carry its cause to another workload's call.
#[cfg(feature = "host-component-plugins")]
#[tokio::test]
async fn a_plugin_fault_keeps_its_cause_from_other_workloads() -> anyhow::Result<()> {
    use crate::engine::abandon::DispatchedCall;
    use crate::engine::ctx::WorkloadCaller;

    const PLUGIN: &str = r#"(component
        (core module $m (func (export "trap") unreachable))
        (core instance $i (instantiate $m))
        (func $trap (canon lift (core func $i "trap")))
        (instance $plugin (export "trap" (func $trap)))
        (export "plugin" (instance $plugin)))"#;
    let runtime = crate::engine::Engine::builder()
        .with_pooling_allocator(false)
        .build()?;
    let engine = runtime.inner();
    let component = wasmtime::component::Component::new(engine, wat::parse_str(PLUGIN)?)?;
    let pre = wasmtime::component::Linker::<SharedCtx>::new(engine).instantiate_pre(&component)?;
    let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("plugin", "plugin").build());
    let mut store = Store::new(engine, data);
    let caller = |workload: &str| WorkloadCaller {
        workload_id: workload.into(),
        component_id: None,
        binding: None,
        network: None,
        bind_generation: None,
    };

    // Workload B's call waits in the channel while workload A's replayed
    // bind traps, which ends the store before the channel is read.
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (reply, queued) = tokio::sync::oneshot::channel();
    let call = DispatchedCall::new("queued capability call", std::time::Duration::from_secs(5));
    tx.send(CapabilityJob::Call(CapabilityCall {
        interface: "plugin".into(),
        func: "trap".into(),
        caller: CallerIdentity::Workload(caller("workload-b")),
        args: vec![],
        result_tys: Arc::from([]),
        reply,
        abandoned: call.flag(),
    }))
    .await
    .map_err(|_| anyhow::anyhow!("the channel must take the call"))?;
    let ingress = Ingress::Capability {
        funcs: vec![CapabilityFunc {
            interface: "plugin".into(),
            func: "trap".into(),
        }],
        rx,
        registry: JobRegistry::new(),
        replay: vec![LifecycleReplay {
            interface: "plugin".into(),
            func: "trap".into(),
            caller: caller("workload-a"),
            args: vec![],
            result_tys: Arc::from([]),
            redact_errors: false,
        }],
        secret_source: None,
    };
    let driven = run_trigger_driver(&mut store, &pre, vec![ingress], CliRunError::Logged);
    let fault = tokio::time::timeout(std::time::Duration::from_secs(10), driven)
        .await?
        .expect_err("the replayed bind must trap");
    assert!(format!("{fault:#}").contains("unreachable"), "{fault:#}");

    let error = match queued.await? {
        Ok(_) => anyhow::bail!("the queued call must not run"),
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains("host component plugin faulted"), "{error}");
    assert!(!error.contains("unreachable"), "{error}");
    drop(tx);
    Ok(())
}

/// A pooled instance whose handle the pool drops stops serving with a call
/// still running on its store, parked on a host function that never returns.
/// The call is answered with the stop rather than its reply dropping with the
/// store.
#[tokio::test]
async fn a_stopped_pooled_instance_answers_its_in_flight_call() -> anyhow::Result<()> {
    let runtime = crate::engine::Engine::builder()
        .with_pooling_allocator(false)
        .build()?;
    let engine = runtime.inner();
    let parked = Arc::new(tokio::sync::Notify::new());
    let pre = supervision_service(engine, Some(Arc::clone(&parked)))?;
    let data = SharedCtx::new(crate::engine::ctx::Ctx::builder("pooled", "pooled").build());
    let mut store = Store::new(engine, data);
    let instance = pre.instantiate_async(&mut store).await?;
    let cli = instance
        .get_export_index(&mut store, None, "wasi:cli/run@0.3.0")
        .context("the fixture exports wasi:cli/run")?;
    let run = instance
        .get_export_index(&mut store, Some(&cli), "run")
        .context("the fixture exports run")?;

    let (reply, answer) = tokio::sync::oneshot::channel();
    let call = crate::engine::abandon::DispatchedCall::new(
        "stalled pooled call",
        std::time::Duration::from_secs(30),
    );
    let job = InstanceJob::Linked(Box::new(LinkedJob {
        call: LinkedCall {
            func_idx: run,
            params: vec![],
            results_len: 1,
            import_name: "wasi:cli/run@0.3.0".into(),
            export_name: "run".into(),
            abandoned: call.flag(),
            attributes: Arc::from([]),
        },
        reply,
    }));
    let driver = InstanceDriver::spawn(ComponentInstance { store, instance }, &job, 1, None)
        .map_err(|_| anyhow::anyhow!("the instance must take the job"))?;
    driver
        .try_send(job)
        .map_err(|_| anyhow::anyhow!("the instance must admit the job"))?;
    // Drop the handle only once the call is running on the store, parked on
    // `probe`, so the stop has a call in flight to answer rather than one
    // still queued.
    tokio::time::timeout(std::time::Duration::from_secs(10), parked.notified())
        .await
        .context("the linked call must reach probe")?;
    drop(driver);

    let error = tokio::time::timeout(std::time::Duration::from_secs(10), answer)
        .await?
        .map_err(|_| anyhow::anyhow!("the in-flight call's reply was dropped"))?
        .expect_err("a stalled call must not succeed");
    let error = format!("{error:#}");
    assert!(
        error.contains("pooled instance stopped before answering the call"),
        "{error}"
    );
    Ok(())
}
