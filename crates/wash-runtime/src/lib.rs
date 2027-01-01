#![cfg_attr(coverage_nightly, recursion_limit = "256")]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]
#![cfg_attr(all(test, coverage_nightly), allow(unstable_features))]
#![doc = include_str!("../README.md")]

// These optional dependencies are consumed by the benchmark executables.
#[cfg(feature = "bench-mimalloc")]
use mimalloc as _;
#[cfg(all(feature = "bench-jemalloc", not(target_env = "msvc")))]
use tikv_jemallocator as _;

pub mod cache;
/// Catching what a test logs, so it can assert on the lines.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod captured_logs;
pub mod duration;
pub mod engine;
/// Setting a named environment variable in a test without racing the others.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod env_guard;
pub mod host;
pub mod ids;
#[cfg(any(feature = "washlet", feature = "wasmcloud-nats"))]
mod nats_credentials;
#[cfg(all(
    test,
    any(feature = "washlet", feature = "wasm_component_model_implements")
))]
mod nats_test;
pub mod observability;
pub mod plugin;
pub mod sockets;
mod timeouts;
pub mod types;
pub mod wit;

#[cfg(feature = "oci")]
pub mod component_source;
pub mod config_source;

#[cfg(feature = "oci")]
pub mod oci;

#[cfg(feature = "washlet")]
pub mod washlet;

// Re-export wasmtime for convenience
pub use wasmtime;

/// Install the process-level rustls [`CryptoProvider`](rustls::crypto::CryptoProvider).
///
/// wasmCloud standardizes on `aws-lc-rs`. Safe to call any number of times from
/// any number of threads. The install happens at most once per process. If
/// another crate already installed a provider we leave it in place.
///
/// Called automatically by [`host::http::Ingress::new`] and
/// [`host::http::Ingress::new_with_tls`]; call it directly from binaries
/// that touch TLS before constructing an `Ingress` (for example, CLIs that
/// connect to a TLS NATS cluster during startup).
pub fn init_crypto() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        if rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .is_err()
        {
            tracing::warn!(
                "a rustls CryptoProvider was already installed; \
                 wasmCloud standardizes on aws-lc-rs — check dependencies if this is unexpected"
            );
        }
    });
}
