//! Integration tests for the plugin → workload direction: a host component
//! plugin that *imports* `acme:events/handler`, which no host built-in
//! provides, so the host routes each call to the export of a bound workload.
//!
//! The `events-plugin` component also exports `acme:events/control`, so both
//! ways of choosing a target are drivable from an ordinary request:
//!   - a call with no target handle held goes back to the calling workload;
//!   - a call under a `wasmcloud:host/workload-call` target handle goes to the
//!     workload that handle names, for as long as it is alive;
//!   - `callable` reports the workloads that are up, each with the interfaces
//!     of it the plugin may actually call.

#![cfg(feature = "host-component-plugins")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

use anyhow::Result;

use wash_runtime::host::HostApi;
use wash_runtime::types::{
    Component, LocalResources, Service, Workload, WorkloadStartRequest, WorkloadStopRequest,
};
use wash_runtime::wit::WitInterface;

mod common;
use common::{http_incoming_handler_interface, req, start_host_with_component_plugin_by_host};

const EVENTS_PLUGIN_WASM: &[u8] = include_bytes!("wasm/events_plugin.wasm");
const EVENTS_CALLER_WASM: &[u8] = include_bytes!("wasm/events_caller.wasm");
const EVENTS_SERVICE_WASM: &[u8] = include_bytes!("wasm/events_service.wasm");
const PLUGIN_ID: &str = "acme-events-plugin";

/// The `acme:events` binding: `control` the plugin serves, `handler` the
/// workload serves. One manifest entry covers both directions, since interface
/// matching already looks at a workload's exports as well as its imports.
fn acme_events_interface() -> WitInterface {
    WitInterface {
        namespace: "acme".to_string(),
        package: "events".to_string(),
        interfaces: ["control".to_string(), "handler".to_string()]
            .into_iter()
            .collect(),
        version: Some(semver::Version::parse("0.1.0").unwrap()),
        config: Default::default(),
        name: None,
    }
}

/// An `events-caller` workload with a caller-chosen id (so a test can name it
/// as a dispatch target) and a `tag` it stamps on every callback reply (so a
/// test can tell which workload actually handled one).
fn events_workload(workload_id: &str, host: &str, tag: &str) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: host.to_string(),
            annotations: HashMap::new(),
            service: None,
            components: vec![Component {
                name: "events-caller".to_string(),
                digest: None,
                bytes: bytes::Bytes::from_static(EVENTS_CALLER_WASM),
                local_resources: LocalResources {
                    environment: HashMap::from([("EVENT_TAG".to_string(), tag.to_string())]),
                    ..LocalResources::default()
                },
                pool_size: 1,
                max_invocations: 100,
                max_concurrency: 4,
                ..Default::default()
            }],
            host_interfaces: vec![
                http_incoming_handler_interface(host, None),
                acme_events_interface(),
            ],
            volumes: vec![],
        },
    }
}

/// Neither `workload-lifecycle` hook can call the workload it is about. A
/// workload is callable exactly while it is running, and a hook lands either
/// side of that: still deploying at `on-workload-bind`, already torn down at
/// `on-workload-unbind` — its service aborted and its warm instances dropped
/// before the hook runs. The plugin checks with `target.open` and gets `none`
/// both times.
///
/// The probe record lives in the plugin instance's own memory, so reading it
/// back after the workload has gone is also evidence the plugin never
/// restarted: a hook that called blind would trap, faulting the shared store
/// and clearing this.
#[tokio::test]
async fn test_a_lifecycle_hook_cannot_call_its_workload() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    h.workload_start(events_workload("wl-beta", "beta", "beta"))
        .await?;
    let client = reqwest::Client::new();

    // Beta is callable while it runs, which is what makes the hooks' `none`
    // meaningful rather than just "this plugin can never call anything".
    let (_status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-beta&msg=up").await?;
    assert_eq!(
        body, "beta:dispatch:wl-beta:up",
        "beta is callable while running"
    );

    let (status, body) = req(&client, &addr, "alpha", "/probe?id=wl-beta").await?;
    assert_eq!(status.as_u16(), 200, "/probe should succeed");
    assert_eq!(
        body, "bind:none",
        "a workload is still deploying when its bind hook runs, so it is not callable there"
    );

    h.workload_stop(WorkloadStopRequest {
        workload_id: "wl-beta".to_string(),
    })
    .await?;

    let (status, body) = req(&client, &addr, "alpha", "/probe?id=wl-beta").await?;
    assert_eq!(status.as_u16(), 200, "/probe should succeed");
    assert_eq!(
        body, "bind:none|unbind:none",
        "a workload is already torn down when its unbind hook runs, so it is not callable there \
         either — and the bind record surviving means the plugin did not restart"
    );

    // The plugin is the same live instance, still serving.
    let (status, body) = req(&client, &addr, "alpha", "/echo?msg=alive").await?;
    assert_eq!(status.as_u16(), 200, "the plugin should still be serving");
    assert_eq!(body, "alpha:echo:alive");

    Ok(())
}

/// A plugin call that names no target goes back to the workload whose
/// capability call it is serving — the callback shape, where the plugin never
/// has to address anyone.
#[tokio::test]
async fn test_plugin_calls_back_into_its_caller() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/echo?msg=hi").await?;
    assert_eq!(status.as_u16(), 200, "/echo should succeed");
    assert_eq!(
        body, "alpha:echo:hi",
        "the plugin's unaddressed call should reach the calling workload's own handler export"
    );

    Ok(())
}

/// A plugin call under a target handle goes to the workload that handle names,
/// not to the one that called in — the trigger shape, where the plugin picks.
#[tokio::test]
async fn test_plugin_dispatches_to_a_named_workload() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    h.workload_start(events_workload("wl-beta", "beta", "beta"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-beta&msg=hi").await?;
    assert_eq!(status.as_u16(), 200, "/dispatch should succeed");
    assert_eq!(
        body, "beta:dispatch:wl-beta:hi",
        "a named target should override the calling workload, reaching beta from alpha's request"
    );

    // ...and the reverse, so the result cannot be an artifact of which workload
    // happened to deploy last.
    let (status, body) = req(&client, &addr, "beta", "/dispatch?id=wl-alpha&msg=yo").await?;
    assert_eq!(status.as_u16(), 200, "/dispatch should succeed");
    assert_eq!(
        body, "alpha:dispatch:wl-alpha:yo",
        "dispatch should route both ways"
    );

    Ok(())
}

/// A target's scope is its handle's lifetime: a call inside the handle goes to
/// the workload it names, and the next call — after it is dropped — falls back
/// to the caller.
#[tokio::test]
async fn test_target_scope_ends_with_the_handle() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    h.workload_start(events_workload("wl-beta", "beta", "beta"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/nested?id=wl-beta&msg=hi").await?;
    assert_eq!(status.as_u16(), 200, "/nested should succeed");
    assert_eq!(
        body, "beta:inner:hi|alpha:outer:hi",
        "the call inside the handle should reach beta and the one after it should fall back to \
         the calling workload"
    );

    Ok(())
}

/// A workload whose export traps is reported to the plugin as a `call-error`,
/// and the plugin keeps serving.
///
/// This is what the error arm on every workload-facing import buys. Without it
/// the callee's trap propagates out of the host shim and faults the plugin's
/// store — shared by every workload it serves — and a workload that traps every
/// time exhausts the plugin's restart budget in three dispatches, taking every
/// tenant with it. Nothing the plugin could do would help: its own strike
/// counter lives in instance memory, which the fault it would be counting wipes.
#[tokio::test]
async fn test_a_trapping_workload_is_reported_not_fatal() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    // Tagged `poison`, so its `handler.notify` traps instead of answering.
    h.workload_start(events_workload("wl-poison", "poison", "poison"))
        .await?;
    let client = reqwest::Client::new();

    for attempt in 0..4 {
        let (status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-poison&msg=hi").await?;
        assert_eq!(status.as_u16(), 200, "dispatch {attempt} should succeed");
        assert_eq!(
            body, "error:failed",
            "the callee's trap should reach the plugin as the `failed` case, not take it down"
        );
    }

    // Four dispatches is past the plugin's restart budget, so a propagating
    // trap would have given up by now. The plugin is still the same live
    // instance, still serving every other workload.
    let (status, body) = req(&client, &addr, "alpha", "/echo?msg=alive").await?;
    assert_eq!(status.as_u16(), 200, "the plugin should still be serving");
    assert_eq!(body, "alpha:echo:alive");

    // ...and the poison workload is still deployed and still callable: a failed
    // call is the workload's problem to fix, not grounds for the host to evict.
    let (_status, body) = req(&client, &addr, "alpha", "/callable").await?;
    assert!(
        body.contains("wl-poison="),
        "a workload that fails a call stays callable; got: {body}"
    );

    Ok(())
}

/// A `target` binds a workload *and* an interface, so one cannot be opened for
/// an interface that workload does not export.
///
/// `events-plugin` imports two workload-facing interfaces and `events-caller`
/// exports only `handler`, so opening a `metrics` target for it answers `none`
/// — the plugin learns before the call rather than from its failure. That is
/// what makes a held handle proof the call routes: the pairing was checked when
/// it was made.
#[tokio::test]
async fn test_a_target_for_an_unexported_interface_is_refused() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/report?id=wl-alpha&m=x").await?;
    assert_eq!(status.as_u16(), 200, "/report should succeed");
    assert_eq!(
        body, "unroutable:wl-alpha",
        "a workload that does not export the interface yields no target for it"
    );

    let (status, body) = req(&client, &addr, "alpha", "/echo?msg=alive").await?;
    assert_eq!(status.as_u16(), 200, "the plugin should still be serving");
    assert_eq!(body, "alpha:echo:alive");

    Ok(())
}

/// An interface that brings its own error type is answerable too: the host
/// borrows a case of it.
///
/// `acme:events/metrics` declares `metrics-error`, owing nothing to wasmCloud —
/// the shape a `wasi:sockets` or `wasi:http` `error-code` has. Calling it with
/// no target inherits the caller, which does not export `metrics`, so the host
/// has to report `not-exported` through a type that has no such case. It picks
/// `internal-error`: the case whose name means "something we did not
/// enumerate", preferred over `rejected` which appears first.
#[tokio::test]
async fn test_a_failure_is_reported_through_an_interfaces_own_error_type() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/report-inherited?m=x").await?;
    assert_eq!(status.as_u16(), 200, "/report-inherited should succeed");
    assert_eq!(
        body, "metrics-error:internal-error",
        "the host should borrow the case closest to an unenumerated failure"
    );

    let (status, body) = req(&client, &addr, "alpha", "/echo?msg=alive").await?;
    assert_eq!(status.as_u16(), 200, "the plugin should still be serving");
    assert_eq!(body, "alpha:echo:alive");

    Ok(())
}

/// A target for a workload that is not callable is reported to the plugin as
/// `none` rather than trapping it. The plugin stays up and keeps serving, which
/// is what makes a `callable`-then-dispatch loop safe against a workload
/// stopping in between — a trap there would take the driver down and spend a
/// supervised restart every time a workload was undeployed.
#[tokio::test]
async fn test_unroutable_target_is_reported_not_trapped() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-gone&msg=hi").await?;
    assert_eq!(status.as_u16(), 200, "an unroutable target is not an error");
    assert_eq!(
        body, "unroutable:wl-gone",
        "the plugin should observe `none` from target.open rather than trapping"
    );

    // The plugin is still the same live instance serving the same store: a
    // restart would have been observable as a failed or slow call here.
    let (status, body) = req(&client, &addr, "alpha", "/echo?msg=still-here").await?;
    assert_eq!(status.as_u16(), 200, "the plugin should still be serving");
    assert_eq!(body, "alpha:echo:still-here");

    // Same again for a workload that WAS callable and then stopped — the race a
    // dispatch loop actually hits.
    h.workload_start(events_workload("wl-beta", "beta", "beta"))
        .await?;
    let (_status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-beta&msg=hi").await?;
    assert_eq!(
        body, "beta:dispatch:wl-beta:hi",
        "beta should be reachable first"
    );
    h.workload_stop(WorkloadStopRequest {
        workload_id: "wl-beta".to_string(),
    })
    .await?;
    let (status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-beta&msg=hi").await?;
    assert_eq!(status.as_u16(), 200, "a stopped target is not an error");
    assert_eq!(
        body, "unroutable:wl-beta",
        "a workload that stopped should read as not callable, not trap the plugin"
    );

    Ok(())
}

/// `callable` reports the workloads that are running and export an interface
/// the plugin imports — appearing when they deploy and going when they stop.
///
/// Each is reported with the interfaces of it that are callable, which is the
/// part a plugin cannot work out for itself. `events-plugin` imports two
/// workload-facing interfaces and `events-caller` exports only `handler`, so
/// `metrics` must be absent from every entry: calling an interface a workload
/// does not export has no error result to return, so the host could only trap
/// and take the shared plugin store down with it.
#[tokio::test]
async fn test_callable_reports_each_workloads_callable_interfaces() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/callable").await?;
    assert_eq!(status.as_u16(), 200, "/callable should succeed");
    assert_eq!(
        body, "wl-alpha=acme:events/handler@0.1.0",
        "the deployed workload is callable on the one interface it exports, and the interface the \
         plugin imports but nothing exports is not reported as callable on it"
    );

    h.workload_start(events_workload("wl-beta", "beta", "beta"))
        .await?;
    let (_status, body) = req(&client, &addr, "alpha", "/callable").await?;
    assert_eq!(
        body, "wl-alpha=acme:events/handler@0.1.0\nwl-beta=acme:events/handler@0.1.0",
        "a second workload should become callable once it is running, sorted by id"
    );

    h.workload_stop(WorkloadStopRequest {
        workload_id: "wl-beta".to_string(),
    })
    .await?;
    let (_status, body) = req(&client, &addr, "alpha", "/callable").await?;
    assert_eq!(
        body, "wl-alpha=acme:events/handler@0.1.0",
        "a stopped workload should no longer be callable"
    );

    Ok(())
}

/// The `handler` half of `acme:events` alone: a workload whose SERVICE exports
/// it imports nothing else of the package, so its manifest entry names only
/// what the service's own world has.
fn acme_events_handler_interface() -> WitInterface {
    WitInterface {
        namespace: "acme".to_string(),
        package: "events".to_string(),
        interfaces: ["handler".to_string()].into_iter().collect(),
        version: Some(semver::Version::parse("0.1.0").unwrap()),
        config: Default::default(),
        name: None,
    }
}

/// A workload whose only item is a SERVICE exporting `acme:events/handler`.
fn events_service_workload(workload_id: &str, tag: &str) -> WorkloadStartRequest {
    WorkloadStartRequest {
        workload_id: workload_id.to_string(),
        workload: Workload {
            owner: None,
            plugin_secrets: Vec::new(),
            namespace: "test".to_string(),
            name: workload_id.to_string(),
            annotations: HashMap::new(),
            service: Some(Service {
                digest: None,
                bytes: bytes::Bytes::from_static(EVENTS_SERVICE_WASM),
                local_resources: LocalResources {
                    environment: HashMap::from([("EVENT_TAG".to_string(), tag.to_string())]),
                    ..LocalResources::default()
                },
                max_restarts: 0,
            }),
            components: vec![],
            host_interfaces: vec![acme_events_handler_interface()],
            volumes: vec![],
        },
    }
}

/// A plugin can call a workload whose exporting item is its long-lived SERVICE
/// rather than a component, and the call lands on the instance already running
/// — the only place a service's accumulated state lives.
///
/// The reply counts the calls that instance has served, so the second call
/// answering `2` is what separates "reached the running service" from "quietly
/// instantiated a second copy of it".
#[tokio::test]
async fn test_plugin_dispatches_to_a_service() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    h.workload_start(events_service_workload("wl-svc", "svc"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-svc&msg=one").await?;
    assert_eq!(status.as_u16(), 200, "/dispatch should succeed");
    assert_eq!(
        body, "svc:dispatch:wl-svc:one:1",
        "a target naming a service-only workload should reach its service's handler export"
    );

    let (_status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-svc&msg=two").await?;
    assert_eq!(
        body, "svc:dispatch:wl-svc:two:2",
        "the second call should be served by the same running instance, not a fresh one"
    );

    // A service is callable exactly while it runs, as a component is.
    h.workload_stop(WorkloadStopRequest {
        workload_id: "wl-svc".to_string(),
    })
    .await?;
    let (_status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-svc&msg=gone").await?;
    assert_eq!(
        body, "unroutable:wl-svc",
        "a stopped service should no longer be callable"
    );

    Ok(())
}

/// A `stream<u8>` crosses into a running service and back out of it.
///
/// `handler.notify` carries only plain values, which the host copies; `bulk`
/// carries a stream each way, which it cannot — the host pumps it between two
/// stores that both go on running, neither built for this call nor dropped
/// after it. `absorb` is the argument direction (opened in the plugin's store,
/// read in the service's) and `emit` the result direction (opened in the
/// service's store and drained in the plugin's *after* the call returned), so
/// between them every relocation site on this path is exercised.
///
/// The byte counts are what carry the assertion: several chunks each way, so a
/// pump that delivered only its first would be caught.
#[tokio::test]
async fn test_a_stream_crosses_into_a_running_service() -> Result<()> {
    let (addr, h) =
        start_host_with_component_plugin_by_host("127.0.0.1:0", PLUGIN_ID, EVENTS_PLUGIN_WASM)
            .await?;
    h.workload_start(events_workload("wl-alpha", "alpha", "alpha"))
        .await?;
    h.workload_start(events_service_workload("wl-svc", "svc"))
        .await?;
    let client = reqwest::Client::new();

    let (status, body) = req(&client, &addr, "alpha", "/bulk-absorb?id=wl-svc&n=1000").await?;
    assert_eq!(status.as_u16(), 200, "/bulk-absorb should succeed");
    assert_eq!(
        body, "absorbed:1000",
        "every byte the plugin wrote should reach the running service"
    );

    let (status, body) = req(&client, &addr, "alpha", "/bulk-emit?id=wl-svc&n=1000").await?;
    assert_eq!(status.as_u16(), 200, "/bulk-emit should succeed");
    assert_eq!(
        body, "emitted:1000",
        "every byte the service wrote should reach the plugin, after the call returned"
    );

    // The service is still serving both interfaces afterwards: a relocated call
    // leaves its store running, unlike the ephemeral path's, which is dropped
    // once its result streams drain.
    let (_status, body) = req(&client, &addr, "alpha", "/dispatch?id=wl-svc&msg=after").await?;
    assert_eq!(
        body, "svc:dispatch:wl-svc:after:1",
        "the service should still answer plain calls once the streams are done"
    );

    Ok(())
}

#[tokio::test]
async fn callback_resources_return_to_their_owner_and_release_idle_components() -> Result<()> {
    use wash_runtime::engine::Engine;
    use wash_runtime::host::http::DynamicRouter;
    let engine = Engine::builder().with_pooling_allocator(true).build()?;
    let (addr, host) = common::start_host_with_component_plugin_router(
        engine.clone(),
        "127.0.0.1:0",
        DynamicRouter::default(),
        PLUGIN_ID,
        EVENTS_PLUGIN_WASM,
        None,
        Default::default(),
    )
    .await?;
    for id in ["caller", "callee"] {
        let mut request = events_workload(id, id, id);
        request.workload.components[0].pool_size = 0;
        host.workload_start(request).await?;
    }
    host.workload_start(events_service_workload("service", "service"))
        .await?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let mut service_drops = 0;
    for target in ["callee", "service", "callee", "service"] {
        let (status, body) =
            req(&client, &addr, "caller", &format!("/resource?id={target}")).await?;
        assert_eq!((status.as_u16(), body.as_str()), (200, "42"), "{target}");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while engine.pool_usage().unwrap().component_instances.in_use != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "expected just the plugin and service after {target}: {:?}",
                engine.pool_usage()
            )
        })?;
        if target == "service" {
            service_drops += 2;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let (status, body) = req(
                        &client,
                        &addr,
                        "caller",
                        "/dispatch?id=service&msg=session-drops",
                    )
                    .await?;
                    anyhow::ensure!(
                        status.is_success(),
                        "could not read service destructor count: {body}"
                    );
                    if body == service_drops.to_string() {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
        }
    }
    Ok(())
}
