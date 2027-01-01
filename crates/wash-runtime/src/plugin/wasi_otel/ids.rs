//! Trace and span IDs for guest spans re-emitted through the host SDK.

use std::cell::Cell;

use opentelemetry::trace::{SpanContext, SpanId, TraceId};
use opentelemetry_sdk::trace::{IdGenerator, RandomIdGenerator};

thread_local! {
    static GUEST_IDS: Cell<Option<(TraceId, SpanId)>> = const { Cell::new(None) };
}

/// [`IdGenerator`] that hands the SDK the IDs a guest already assigned to a
/// span, so the exported span keeps them. Outside [`with_guest_ids`] it
/// generates random IDs.
#[derive(Debug, Default)]
pub(super) struct GuestIdGenerator(RandomIdGenerator);

impl IdGenerator for GuestIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        match GUEST_IDS.get() {
            Some((trace_id, _)) => trace_id,
            None => self.0.new_trace_id(),
        }
    }

    fn new_span_id(&self) -> SpanId {
        match GUEST_IDS.get() {
            Some((_, span_id)) => span_id,
            None => self.0.new_span_id(),
        }
    }
}

/// Run `f` with [`GuestIdGenerator`] returning `ctx`'s trace and span IDs on
/// this thread. `f` must start the span synchronously.
pub(super) fn with_guest_ids<R>(ctx: &SpanContext, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<(TraceId, SpanId)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            GUEST_IDS.set(self.0);
        }
    }

    let _restore = Restore(GUEST_IDS.replace(Some((ctx.trace_id(), ctx.span_id()))));
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{TraceFlags, TraceState};

    /// A guest's IDs apply only while its span is built, even if building it
    /// panics. Left set, they would be given to later spans on this thread.
    #[test]
    fn guest_ids_are_cleared_after_use() {
        let (trace_id, span_id) = (TraceId::from(0x1234), SpanId::from(0xabcd));
        let guest = SpanContext::new(
            trace_id,
            span_id,
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        );

        let during = with_guest_ids(&guest, || GUEST_IDS.get());
        assert_eq!(during, Some((trace_id, span_id)));
        assert_eq!(GUEST_IDS.get(), None);

        std::panic::catch_unwind(|| with_guest_ids(&guest, || panic!("building the span failed")))
            .expect_err("the panic propagates");
        assert_eq!(GUEST_IDS.get(), None);
    }
}
