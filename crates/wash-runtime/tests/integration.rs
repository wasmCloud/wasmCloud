//! wash-runtime's integration tests, one module per file.
//!
//! They share one binary so the runtime is linked once. Tests that change
//! process-wide state or re-run their own executable are separate targets;
//! see `[[test]]` in `Cargo.toml`.

// The coverage nightly's instrumentation overflows the default limit proving
// large spawned futures `Send`.
#![cfg_attr(coverage_nightly, recursion_limit = "256")]

mod common;

mod integration_blobstore_async_multiplexed;
mod integration_blobstore_custom_backend;
mod integration_blobstore_default_p3;
mod integration_blobstore_implements_p3;
mod integration_blobstore_s3;
mod integration_broker_p3;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_cli_run_invoke;
mod integration_cli_run_plugin;
mod integration_command;
mod integration_companion_calls;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_companion_idle;
mod integration_component_host_plugin;
mod integration_component_plugin_implements;
mod integration_component_plugin_lifecycle;
mod integration_component_plugin_secret_source;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_cross_store_bridge;
mod integration_custom_cache;
mod integration_density_pool;
mod integration_guest_implements_routing;
#[cfg(all(feature = "wasi-config", feature = "wasi-logging"))]
mod integration_guest_memory_budget;
mod integration_host_plugin_loader;
#[cfg(all(feature = "wasi-config", feature = "wasi-logging"))]
mod integration_http_allowed_hosts;
#[cfg(feature = "wasi-blobstore")]
mod integration_http_blobstore;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_http_counter;
#[cfg(all(feature = "wasi-config", feature = "wasi-logging"))]
mod integration_http_egress_credential;
#[cfg(all(feature = "wasi-config", feature = "wasi-logging"))]
mod integration_http_egress_pooling;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_http_ip_name_lookup;
#[cfg(all(feature = "wasi-config", feature = "wasi-logging"))]
mod integration_http_local_routing;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_http_tls;
mod integration_http_webgpu;
mod integration_ingress_release;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_instance_concurrency;
#[cfg(all(feature = "wasi-config", feature = "wasi-keyvalue"))]
mod integration_inter_component_call;
mod integration_internal_zone;
mod integration_keyvalue_aba_implements_p3;
mod integration_keyvalue_async_coexistence;
mod integration_keyvalue_coexistence;
mod integration_keyvalue_default_p3;
mod integration_keyvalue_egress;
mod integration_keyvalue_implements;
mod integration_keyvalue_multiplexed;
mod integration_keyvalue_redis_interop;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_loopback_service_restart;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_messaging_async;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_messaging_concurrency;
mod integration_messaging_multiplexed;
#[cfg(feature = "wasi-config")]
mod integration_multi_component_config;
#[cfg(feature = "wasi-blobstore")]
mod integration_nats_blobstore;
mod integration_nats_messaging;
mod integration_nats_messaging_fault;
#[cfg(feature = "wasmcloud-nats")]
mod integration_nats_plugin;
mod integration_oci_cache;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p2_borrow_passing;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p2_p3_matrix;
mod integration_p2_udp_progress;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p3_borrow_passing;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p3_ephemeral;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p3_loopback_service;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p3_resources;
mod integration_p3_sockets;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_p3_streams;
mod integration_plain_default_route;
mod integration_plugin_bound_ambiguity;
mod integration_plugin_calls_workload;
mod integration_plugin_dispatch;
mod integration_plugin_http_egress;
mod integration_plugin_imports_native;
mod integration_plugin_published_port;
mod integration_plugin_tls;
mod integration_plugin_volumes;
mod integration_postgres_async;
mod integration_postgres_implements;
mod integration_postgres_multiplexed;
mod integration_postgres_streaming;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_router_dev;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_router_dynamic;
mod integration_scratch_volumes;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_secrets_plugin;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_service_http;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_service_no_cli_run;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_socket_name_grant;
mod integration_start_off_runtime;
mod integration_structured_payloads;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_thundering_herd;
mod integration_tls_socket;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_trigger_service_messaging;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_warm_instances;
mod integration_washlet_api;
mod integration_wasi_override_versions;
mod integration_wasi_overrides;
#[cfg(all(
    feature = "wasi-blobstore",
    feature = "wasi-config",
    feature = "wasi-keyvalue",
    feature = "wasi-logging"
))]
mod integration_wasip3;
mod integration_workload_published_port;

/// With `autotests = false`, a file under `tests/` is built only as a module
/// above or as a `[[test]]` target in `Cargo.toml`. Catch one that is neither,
/// which would otherwise never compile or run.
#[test]
fn every_test_file_belongs_to_a_target() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = std::fs::read_to_string(dir.join("tests/integration.rs")).unwrap();
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    let mut built: Vec<&str> = root
        .lines()
        .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        .collect();
    built.extend(manifest.split("[[test]]").skip(1).filter_map(|target| {
        target
            .lines()
            .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
    }));
    let mut unbuilt = Vec::new();
    for entry in std::fs::read_dir(dir.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "rs") {
            let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
            if !built.contains(&stem.as_str()) {
                unbuilt.push(stem);
            }
        }
    }
    assert!(
        unbuilt.is_empty(),
        "add each to tests/integration.rs or to a [[test]] in Cargo.toml: {unbuilt:?}"
    );
}
