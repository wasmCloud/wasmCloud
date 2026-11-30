use gungraun::{Callgrind, EntryPoint, LibraryBenchmarkConfig, client_requests::callgrind};

pub(crate) const CALLGRIND_ARGS: [&str; 2] = ["instr-atstart=no", "collect-atstart=yes"];

pub(crate) fn config() -> LibraryBenchmarkConfig {
    LibraryBenchmarkConfig::default()
        .tool(Callgrind::with_args(CALLGRIND_ARGS).entry_point(EntryPoint::None))
        .clone()
}

/// Count the whole request, including work on already-running Tokio threads.
/// Function-name toggles also match nested generic futures and only change
/// collection on the calling thread, so use process-wide instrumentation.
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
