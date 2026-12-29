//! A warm instance serves several calls at once when the component asks for it.
//!
//! `pool_size` alone gives a component parallelism — N instances on N threads —
//! but each instance still serves one call at a time. For a guest that spends
//! its call awaiting I/O that is the wrong shape: the instance sits idle while
//! queued work falls back to cold stores, so the pool has to be sized to peak
//! concurrency rather than to peak work.
//!
//! `max_concurrency` is the opt-in. It defaults to one, so a component that
//! only asked for `pool_size` behaves exactly as it did before — which matters,
//! because a guest driving its own executor (anything calling `block_on`) would
//! have a second concurrent call try to enter that executor from inside itself.
//!
//! The `http-sleeper` fixture reports the peak number of calls its instance had
//! in flight at once, and that peak is the signal these tests read. Wall clock
//! is deliberately *not*: a request the warm set cannot take is served from a
//! store of its own and runs in parallel anyway, so both configurations finish
//! a burst in about the same time. What differs is where the calls ran, and
//! therefore how much per-instance setup was paid — which the fixture charges
//! once per instance for exactly this reason.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};

use wash_runtime::engine::{Engine, host_memory::HostMemoryBudgets};
use wash_runtime::host::HostApi;
use wash_runtime::types::{
    Component, LocalResources, Workload, WorkloadStartRequest, WorkloadStopRequest,
};

use crate::common;
use common::{
    http_only_host_interfaces, json_u64_field, start_host_with_dev_router,
    start_host_with_dev_router_engine, start_running,
};

const HTTP_SLEEPER_WASM: &[u8] = include_bytes!("wasm/http_sleeper.wasm");

async fn start_sleeper(
    host_header: &'static str,
    pool_size: i32,
    max_concurrency: i32,
) -> Result<(std::net::SocketAddr, impl HostApi)> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(
        &host,
        sleeper_workload(host_header, pool_size, max_concurrency, 0),
    )
    .await?;
    Ok((addr, host))
}

fn sleeper_workload(
    host_header: &str,
    pool_size: i32,
    max_concurrency: i32,
    max_invocations: i32,
) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: uuid::Uuid::new_v4().to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: host_header.to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "sleeper".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(HTTP_SLEEPER_WASM),
                local_resources: LocalResources::default(),
                pool_size,
                max_invocations,
                max_concurrency,
                ..Default::default()
            }],
            host_interfaces: http_only_host_interfaces(host_header),
            volumes: vec![],
        },
    }
}

/// Fire `n` requests at once; return the highest `peak_in_flight` any instance
/// reported.
async fn burst(addr: std::net::SocketAddr, host_header: &'static str, n: usize) -> Result<u64> {
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(64)
        .build()?;
    let mut tasks = Vec::with_capacity(n);
    for _ in 0..n {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            let resp = client
                .get(format!("http://{addr}/"))
                .header("HOST", host_header)
                .send()
                .await?;
            anyhow::ensure!(resp.status().is_success(), "got {}", resp.status());
            Ok::<u64, anyhow::Error>(json_u64_field(&resp.text().await?, "peak_in_flight"))
        }));
    }
    let mut peak = 0;
    for t in tasks {
        peak = peak.max(t.await.context("request task panicked")??);
    }
    Ok(peak)
}

/// The default. One warm instance, `max_concurrency` unset: it takes one call
/// and every other request is served from a store of its own, so no instance
/// ever sees two calls at once and the peak stays at one.
#[tokio::test]
async fn without_max_concurrency_calls_do_not_overlap_on_an_instance() -> Result<()> {
    let (addr, _host) = start_sleeper("conc-off", 1, 1).await?;

    let peak = burst(addr, "conc-off", 4).await?;

    assert_eq!(
        peak, 1,
        "an instance must serve one call at a time unless the component asked for more"
    );
    Ok(())
}

/// The opt-in. One warm instance with `max_concurrency: 8` takes all four
/// calls at once, so the peak reaches four — all of them served by the one
/// instance that had already paid its setup, rather than three of them by
/// fresh stores paying it again.
#[tokio::test]
async fn max_concurrency_overlaps_calls_on_one_instance() -> Result<()> {
    let (addr, _host) = start_sleeper("conc-on", 1, 8).await?;

    let peak = burst(addr, "conc-on", 4).await?;

    assert_eq!(
        peak, 4,
        "all four calls should have been in flight on the one instance at once"
    );
    Ok(())
}

/// One request; returns the body, or the error the host produced.
async fn get(addr: std::net::SocketAddr, host_header: &str, path: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(20))
        .build()?;
    let resp = client
        .get(format!("http://{addr}{path}"))
        .header("HOST", host_header)
        .send()
        .await?;
    anyhow::ensure!(resp.status().is_success(), "status {}", resp.status());
    Ok(resp.text().await?)
}

/// Concurrency composes with `pool_size` rather than replacing it: two
/// instances at two calls each cover the burst, and no instance exceeds its own
/// limit.
#[tokio::test]
async fn concurrency_is_bounded_per_instance() -> Result<()> {
    let (addr, _host) = start_sleeper("conc-bounded", 2, 2).await?;

    let peak = burst(addr, "conc-bounded", 4).await?;

    assert!(
        (1..=2).contains(&peak),
        "no instance may exceed max_concurrency of 2, saw {peak}"
    );
    Ok(())
}

/// A trap poisons the store it runs in, so it takes down the calls sharing that
/// instance. What must *not* happen is the pool going with it: the faulted
/// instance is reaped and the next call is served by a fresh one.
///
/// This is the cost of sharing an instance, and the reason `max_concurrency`
/// bounds how much of it a single trap can reach.
#[tokio::test]
async fn a_trap_retires_its_instance_and_the_pool_recovers() -> Result<()> {
    let (addr, _host) = start_sleeper("conc-trap", 2, 4).await?;

    // Warm an instance and confirm it serves.
    get(addr, "conc-trap", "/").await?;

    // Poison one. The request itself must fail rather than hang.
    let trapped = get(addr, "conc-trap", "/trap").await;
    assert!(
        trapped.is_err(),
        "a trapping request must fail, not succeed"
    );

    // The pool keeps serving: the faulted instance is reaped and the next call
    // lands on a live or fresh one.
    for i in 0..4 {
        get(addr, "conc-trap", "/")
            .await
            .with_context(|| format!("request {i} after the trap should still be served"))?;
    }
    Ok(())
}

/// A client that goes away mid-request must not disturb the calls sharing its
/// instance. Before instances were shared this was free -- the request owned
/// its store and dropping it hurt nobody. Now it has to be checked.
///
/// `served` counts one instance's requests, so it says every call here was on
/// the same instance, abandoned one included, and that it was never replaced.
#[tokio::test]
async fn a_disconnected_client_leaves_its_siblings_alone() -> Result<()> {
    let (addr, _host) = start_sleeper("conc-drop", 1, 8).await?;
    let served = async |path: &str| -> Result<u64> {
        Ok(json_u64_field(
            &get(addr, "conc-drop", path).await?,
            "served",
        ))
    };
    assert_eq!(served("/").await?, 1, "the warm-up call");

    // The call to abandon runs for far longer than anything below waits on it.
    let abandoned = tokio::spawn(async move { get(addr, "conc-drop", "/slow?ms=60000").await });
    // Each poll is served too, so a count that skips one is the abandoned call
    // having reached the guest.
    let mut last = 1;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let now = served("/").await?;
            if now == last + 2 {
                last = now;
                return Ok::<_, anyhow::Error>(());
            }
            anyhow::ensure!(now == last + 1, "served went {last} -> {now}");
            last = now;
        }
    })
    .await
    .context("the call to abandon never reached the instance")??;

    // A sibling in flight on the same instance across the disconnect.
    let sibling = async {
        served("/slow?ms=500")
            .await
            .context("a sibling call must survive a client disconnecting")
    };
    let disconnect = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!abandoned.is_finished(), "nothing was left to abandon");
        abandoned.abort();
    };
    let (sibling, ()) = tokio::join!(sibling, disconnect);
    assert_eq!(sibling?, last + 1, "the sibling must share the instance");

    assert_eq!(
        served("/").await?,
        last + 2,
        "the same instance must keep serving after a client disconnect"
    );
    Ok(())
}

/// `max_invocations` and `max_concurrency` compose: an instance admits up to
/// its invocation budget, drains what it took, and is replaced. The replacement
/// counts its own requests from one, where the retired instance had reached
/// four.
#[tokio::test]
async fn max_invocations_retires_a_concurrent_instance() -> Result<()> {
    let (addr, host) = start_host_with_dev_router("127.0.0.1:0").await?;
    start_running(&host, sleeper_workload("conc-retire", 1, 4, 4)).await?;
    let served = async |path: &str| -> Result<u64> {
        Ok(json_u64_field(
            &get(addr, "conc-retire", path).await?,
            "served",
        ))
    };

    // Warmed first, so all three calls after it go to the one warm instance.
    assert_eq!(served("/").await?, 1, "the warm-up call");

    // The last of these spends the budget while the others are in flight.
    let mut burst = futures::future::try_join_all((0..3).map(|_| served("/slow?ms=200"))).await?;
    burst.sort_unstable();
    assert_eq!(
        burst,
        [2, 3, 4],
        "the instance must finish every call it admitted within its budget"
    );

    assert_eq!(
        served("/").await?,
        1,
        "the instance had spent its budget, so a fresh one must serve this"
    );
    Ok(())
}

/// Stopping a workload has to take its warm instances with it. Each one owns a
/// store and a task that outlive any single call, so nothing else would.
///
/// The router withdraws the route on a stop, so whether the address still
/// answers says nothing about the instances. The engine's own count does.
#[tokio::test]
async fn stopping_a_workload_shuts_down_its_warm_instances() -> Result<()> {
    let engine = Engine::builder()
        .with_host_memory(
            HostMemoryBudgets::resolve(Some(1 << 30), None, Some(64), None)
                .map_err(anyhow::Error::msg)?,
        )
        .build()?;
    let (addr, host) = start_host_with_dev_router_engine("127.0.0.1:0", engine.clone()).await?;
    let in_use = || -> Result<u64> {
        let usage = engine.pool_usage().context("the engine is not pooling")?;
        Ok(usage.core_instances.in_use)
    };
    let baseline = in_use()?;

    let workload = sleeper_workload("conc-stop", 2, 4, 0);
    let workload_id = workload.workload_id.clone();
    start_running(&host, workload).await?;
    burst(addr, "conc-stop", 4).await?;
    assert!(
        in_use()? > baseline,
        "the workload must be holding a warm instance for the stop to release"
    );

    // Stopping must complete rather than hang on the live drivers...
    tokio::time::timeout(
        Duration::from_secs(30),
        host.workload_stop(WorkloadStopRequest { workload_id }),
    )
    .await
    .context("workload stop should not hang on warm instances")?
    .context("workload stop should succeed")?;

    // ...and their stores must go. Each driver drops its own, after the stop.
    let released = tokio::time::timeout(Duration::from_secs(20), async {
        while in_use()? > baseline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    match released {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "{} core instances are still in use after the stop, {baseline} before the start",
            in_use()?
        ),
    }
}
