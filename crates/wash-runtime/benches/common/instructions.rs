#[cfg(unix)]
use gungraun::client_requests::callgrind;
use gungraun::{Callgrind, EntryPoint, LibraryBenchmarkConfig};

pub(crate) const CALLGRIND_ARGS: [&str; 2] = ["instr-atstart=no", "collect-atstart=yes"];

pub(crate) fn config() -> LibraryBenchmarkConfig {
    LibraryBenchmarkConfig::default()
        .tool(Callgrind::with_args(CALLGRIND_ARGS).entry_point(EntryPoint::None))
        .clone()
}

/// Count the whole request, including work on already-running Tokio threads.
/// Function-name toggles also match nested generic futures and only change
/// collection on the calling thread, so use process-wide instrumentation.
#[cfg(unix)]
pub(crate) fn measure<T>(work: impl FnOnce() -> T) -> T {
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            callgrind::stop_instrumentation();
        }
    }

    callgrind::start_instrumentation();
    let _stop = Stop;
    work()
}

// Valgrind is unavailable on Windows, but the benchmarks must still compile.
#[cfg(not(unix))]
pub(crate) fn measure<T>(work: impl FnOnce() -> T) -> T {
    work()
}
