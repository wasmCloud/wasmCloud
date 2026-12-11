//! Host component plugin that CALLS its workloads rather than only serving
//! them: it imports `acme:events/handler`, which no host built-in provides, so
//! the host routes each call to the export of a bound workload.
//!
//! The exported ops cover the two ways a call finds its workload: `echo` names
//! none and inherits the caller, `dispatch` names one with a
//! `wasmcloud:host/workload-call` target handle, and `nested` shows the
//! handle's lifetime is the scope by calling once inside it and once after.
//!
//! It imports a *second* workload-facing interface, `acme:events/metrics`, that
//! no workload exports, so `callable` has to report per workload which of the
//! two is reachable rather than just naming the workload.
//!
//! It also exports the lifecycle hooks, purely to record what a hook can
//! reach. A workload is callable only while it is running, so neither hook can
//! call the workload it is about — `on-workload-bind` arrives while it is
//! still deploying and `on-workload-unbind` after it has been torn down. The
//! hooks check with `target.open` rather than calling blind, which is the
//! pattern that keeps a plugin from trapping: a workload-exported import has no
//! error result, so a call that cannot be routed takes the plugin's store down
//! with it.

mod bindings {
    #![allow(unsafe_code)]
    wit_bindgen::generate!({ world: "events-plugin", generate_all });
}

use std::collections::BTreeMap;
use std::sync::Mutex;

use bindings::acme::events::{bulk, handler, metrics};
use bindings::exports::acme::events::control::Guest;
use bindings::exports::wasmcloud::host::workload_lifecycle::{
    Guest as LifecycleGuest, WorkloadInfo,
};
use bindings::wasmcloud::host::types::CallError;
use bindings::wasmcloud::host::workload_call::{self, Target};
use wit_bindgen::StreamResult;

/// Workload id -> what each lifecycle hook saw when it tried to open a target
/// for that workload. Instance memory, so it is empty again after a restart.
static PROBE: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// The interfaces this plugin imports for a workload to export, spelled as
/// `callable` reports them. A `target` is opened for one of these, not for a
/// workload alone — the pairing is what makes a handle proof the call routes.
const HANDLER: &str = "acme:events/handler@0.1.0";
const METRICS: &str = "acme:events/metrics@0.1.0";
const BULK: &str = "acme:events/bulk@0.1.0";

/// Bytes per write, and per read on the way back. Small enough that a test
/// payload takes several of each, so a single-chunk transfer cannot pass for a
/// working pump.
const CHUNK: usize = 256;

/// Try to open a target for `id` from inside a hook and append what happened.
fn probe(id: &str, phase: &str) {
    let seen = match Target::open(id, HANDLER) {
        Some(_) => "some",
        None => "none",
    };
    let mut probe = PROBE.lock().unwrap();
    let entry = probe.entry(id.to_string()).or_default();
    if !entry.is_empty() {
        entry.push('|');
    }
    entry.push_str(phase);
    entry.push(':');
    entry.push_str(seen);
}

struct EventsPlugin;

impl LifecycleGuest for EventsPlugin {
    async fn on_workload_bind(workload: WorkloadInfo) -> Result<(), String> {
        probe(&workload.id, "bind");
        Ok(())
    }

    async fn on_workload_unbind(id: String) {
        probe(&id, "unbind");
    }
}

/// Render a failed call the way a plugin would log it, so a test can read which
/// case the host chose. Every one of these is a value the plugin *received* —
/// none of them trapped it.
fn failed(err: CallError) -> String {
    let (case, detail) = match err {
        CallError::NoTarget(detail) => ("no-target", detail),
        CallError::NotRunning(detail) => ("not-running", detail),
        CallError::NotExported(detail) => ("not-exported", detail),
        CallError::Failed(detail) => ("failed", detail),
        // Matched because the host may grow into it; the set is not closed.
        CallError::Other(detail) => ("other", detail),
    };
    let _ = detail;
    format!("error:{case}")
}

/// Render a `metrics` failure. The case is this interface's own, so the host
/// picked the nearest thing it had — which is why the detail, where a case has
/// room for one, is prefixed to say the host produced it.
fn metrics_failure(err: metrics::MetricsError) -> String {
    match err {
        metrics::MetricsError::Rejected(_) => "metrics-error:rejected".to_string(),
        metrics::MetricsError::InternalError(_) => "metrics-error:internal-error".to_string(),
    }
}

/// Call `handler.notify` and flatten either outcome into one string.
async fn notify(message: String) -> String {
    match handler::notify(message).await {
        Ok(reply) => reply,
        Err(err) => failed(err),
    }
}

impl Guest for EventsPlugin {
    async fn resource_roundtrip(id: String) -> Result<u32, String> {
        let _target =
            Target::open(&id, HANDLER).ok_or_else(|| "missing handler target".to_string())?;
        let first = handler::issue(19).await.map_err(failed)?;
        let second = handler::issue(23).await.map_err(failed)?;
        // A plain getter must see the same instance that issued these handles.
        let issued = handler::notify("last-issued".into()).await.map_err(failed)?;
        assert_eq!(issued, "23");
        // A target for a different deployment must not resolve this handle.
        {
            let _other = Target::open("caller", HANDLER).ok_or("missing other handler")?;
            if first.read().await.is_ok() {
                return Err("another workload accepted the session".into());
            }
        }
        let value = first.read().await.map_err(failed)?;
        drop(first);
        let (writer, reader) = bindings::wit_future::new(|| None);
        wit_bindgen::spawn_local(async move {
            let _ = writer.write(Some(second)).await;
        });
        Ok(value + handler::redeem(reader).await.map_err(failed)?)
    }

    /// No target handle is held, so the host sends this to the workload whose
    /// `control` call is running — the plugin calling back into its own caller.
    async fn echo(message: String) -> String {
        notify(format!("echo:{message}")).await
    }

    /// The handle names the workload for as long as it is alive, so this
    /// reaches `id` even though the calling workload is someone else. `open`
    /// answering `none` is the ordinary way a dispatch loop learns a workload
    /// went away, and a call it did make coming back `Err` is the other — both
    /// are values, neither takes the plugin down.
    async fn dispatch(id: String, message: String) -> String {
        let Some(target) = Target::open(&id, HANDLER) else {
            return format!("unroutable:{id}");
        };
        // Read the handle back rather than reuse `id`, so the reply carries the
        // workload the *host* thinks this call is scoped to.
        let named = target.get_workload_id();
        notify(format!("dispatch:{named}:{message}")).await
    }

    /// Held only for the inner block, so the second call falls back to the
    /// caller — the difference a scoped handle is supposed to make.
    async fn nested(id: String, message: String) -> String {
        let targeted = match Target::open(&id, HANDLER) {
            Some(_target) => notify(format!("inner:{message}")).await,
            None => format!("unroutable:{id}"),
        };
        let untargeted = notify(format!("outer:{message}")).await;
        format!("{targeted}|{untargeted}")
    }

    /// Flatten the map the host hands back so an HTTP test can read it. The
    /// interfaces are what make it worth a map: this plugin imports two, and a
    /// workload exporting only one must be reported that way.
    async fn callable() -> Vec<String> {
        workload_call::callable()
            .into_iter()
            .map(|(id, interfaces)| format!("{id}={}", interfaces.join(",")))
            .collect()
    }

    /// Calls `metrics` on a workload that does not export it, which the host
    /// answers with `not-exported` rather than a trap. Also what makes the
    /// plugin genuinely import a second workload-facing interface.
    async fn report(id: String, measurement: String) -> String {
        let Some(_target) = Target::open(&id, METRICS) else {
            // No workload exports `metrics`, so this is where a plugin finds
            // out — before the call, not from its failure.
            return format!("unroutable:{id}");
        };
        match metrics::report(measurement).await {
            Ok(reply) => reply,
            Err(err) => metrics_failure(err),
        }
    }

    /// No handle, so this inherits the caller — which does not export `metrics`.
    /// The host reports that through `metrics`'s own error type, having no case
    /// of its own to use.
    async fn report_inherited(measurement: String) -> String {
        match metrics::report(measurement).await {
            Ok(reply) => reply,
            Err(err) => metrics_failure(err),
        }
    }

    /// Opens a stream in THIS store and hands it to the callee, so the host has
    /// to pump it across: the bytes are produced here, in the plugin, and read
    /// there, in whatever store serves the call.
    async fn bulk_absorb(id: String, bytes: u64) -> String {
        let Some(_target) = Target::open(&id, BULK) else {
            return format!("unroutable:{id}");
        };
        let (mut tx, rx) = bindings::wit_stream::new();
        wit_bindgen::spawn_local(async move {
            let chunk = vec![b'x'; CHUNK];
            let mut written: u64 = 0;
            while written < bytes {
                let n = ((bytes - written) as usize).min(chunk.len());
                tx.write_all(chunk[..n].to_vec()).await;
                written += n as u64;
            }
            drop(tx);
        });
        match bulk::absorb(rx).await {
            Ok(counted) => format!("absorbed:{counted}"),
            Err(err) => failed(err),
        }
    }

    /// Drains a stream the callee opened, which is the other direction: the
    /// bytes are produced in its store and read here, after the call returned.
    async fn bulk_emit(id: String, count: u64) -> String {
        let Some(_target) = Target::open(&id, BULK) else {
            return format!("unroutable:{id}");
        };
        let mut data = match bulk::emit(count).await {
            Ok(data) => data,
            Err(err) => return failed(err),
        };
        let mut total: u64 = 0;
        loop {
            let (result, chunk) = data.read(Vec::with_capacity(CHUNK)).await;
            total += chunk.len() as u64;
            if matches!(result, StreamResult::Dropped) {
                break;
            }
        }
        format!("emitted:{total}")
    }

    async fn lifecycle_probe(id: String) -> String {
        PROBE.lock().unwrap().get(&id).cloned().unwrap_or_default()
    }
}

bindings::export!(EventsPlugin with_types_in bindings);
