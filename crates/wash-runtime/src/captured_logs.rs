//! Catching what a test logs, so it can assert on the lines.
//!
//! [`capture`] installs a subscriber for the current thread that writes every
//! formatted span and event at or above a level into a [`CapturedLogs`], for
//! as long as the returned guard is held. [`CapturedLogs::text`] reads back
//! everything caught so far.

use std::sync::{Arc, Mutex};

/// Writes everything every span and event formats.
#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    /// Everything caught so far.
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// Starts catching what this thread logs at `level` and above; it is caught
/// for as long as the returned guard is held.
pub(crate) fn capture(level: tracing::Level) -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    // A callsite another test already saw under a different subscriber keeps
    // its cached interest until this is rebuilt.
    tracing::callsite::rebuild_interest_cache();
    (logs, guard)
}
