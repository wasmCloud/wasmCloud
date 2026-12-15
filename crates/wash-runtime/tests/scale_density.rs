//! Exercise the harnessless benchmark's settings and measurement rules as
//! ordinary tests. Importing the module does not run its host-density ramp.
// The coverage nightly's instrumentation overflows the default limit proving
// the spawned `workload_start` future is `Send`.
#![cfg_attr(coverage_nightly, recursion_limit = "256")]
#[allow(dead_code)]
#[path = "../benches/scale_density.rs"]
mod bench;
