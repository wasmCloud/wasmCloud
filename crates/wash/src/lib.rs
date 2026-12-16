#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]
#![cfg_attr(all(test, coverage_nightly), allow(unstable_features))]
#![doc = include_str!("../README.md")]
#![recursion_limit = "512"]

/// The current version of the wash package, set at build time
pub const CARGO_PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Command line interface implementations for wash
pub mod cli;
/// Configuration management for wash
pub mod config;
mod http_client;
/// Component inspection and analysis
pub mod inspect;
/// Create new wash projects
pub mod new;
mod project_paths;
/// Manage WebAssembly Interface Types (WIT) for wash components
pub(crate) mod wit;
/// Resolve workload-level env, secrets, and config from project configuration
pub mod workload;
