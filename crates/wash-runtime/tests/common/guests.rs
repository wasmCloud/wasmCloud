//! Guest components written in WAT that more than one test shares, or that are
//! too long to read inline.

#![allow(dead_code)]
#![allow(clippy::unwrap_used)]

use std::sync::LazyLock;

/// Assemble a WAT file from `guests/` once per test binary.
macro_rules! guest {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        pub fn $name() -> &'static [u8] {
            static WASM: LazyLock<Vec<u8>> = LazyLock::new(|| {
                wat::parse_str(include_str!(concat!("guests/", stringify!($name), ".wat"))).unwrap()
            });
            &WASM
        }
    };
}

guest! {
    /// The sibling `ephemeral-caller-p3` calls. `run(n)` answers `2n + 1`, and
    /// `run(0)` spins forever. `calls()` counts its own calls on the instance.
    ephemeral_callee
}
guest! {
    /// The sibling `broker-client-p3` calls: `wait(ms, held)` returns after `ms`.
    broker_slow
}
guest! {
    /// A service exporting both `wasmcloud:messaging/handler` revisions, each
    /// failing with its own marker (`v2` or `v3`).
    messaging_dual_handler
}
guest! {
    /// Handles each message by requesting the subject `gate` with its body, and
    /// returns once that is answered. Serves as a component or as a service.
    messaging_gate
}
guest! {
    /// Prints a line to stderr on each `wasmcloud:example/cron` call.
    cron_component
}
guest! {
    /// A service that prints a line to stderr, then calls
    /// `wasmcloud:example/cron` every 50 ms.
    cron_service
}
