//! How many metric series the host's meter provider keeps, per workload and in
//! all.
//!
//! The provider is shared by every workload and exports cumulative data, so a
//! series it has seen stays in memory for as long as the provider runs. A guest
//! picks its metric names and attributes, so without a limit one workload
//! could grow that memory forever and crowd out the others.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::hash::{BuildHasher as _, Hash as _, Hasher, RandomState};
use std::sync::{Mutex, PoisonError};

use opentelemetry::KeyValue;

/// How many series one workload can have the provider keep.
pub(super) const MAX_WORKLOAD_SERIES: usize = 2_000;

/// How many bytes of series names and attributes one workload can have the
/// provider keep. The series limit alone leaves each series' size unbounded.
pub(super) const MAX_WORKLOAD_SERIES_BYTES: usize = 4 << 20;

/// How many series all workloads together can have the provider keep. This
/// total never shrinks, because the provider never forgets a series, even
/// after the workload that reported it is gone.
pub(super) const MAX_HOST_SERIES: usize = 50_000;

/// How many bytes of series names and attributes all workloads together can
/// have the provider keep.
pub(super) const MAX_HOST_SERIES_BYTES: usize = 64 << 20;

/// The instrument a series is recorded on. A name can be used by one
/// instrument of each kind, and each is a separate series.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) enum InstrumentKind {
    Gauge,
    Counter,
    UpDownCounter,
}

/// The series the provider keeps, by workload and in all.
#[derive(Debug, Default)]
pub(super) struct MetricSeries {
    /// Randomly keyed, so a guest cannot pick attributes that collide with a
    /// series it already has and slip past the limits.
    hasher: RandomState,
    admitted: Mutex<Admitted>,
}

#[derive(Debug, Default)]
struct Admitted {
    host: Budget,
    workloads: HashMap<String, Budget>,
}

/// A set of series, as hashes, and their size.
#[derive(Debug, Default)]
struct Budget {
    series: HashSet<u64>,
    bytes: usize,
    warned_full: bool,
}

impl Budget {
    fn fits(&self, bytes: usize, max_series: usize, max_bytes: usize) -> bool {
        self.series.len() < max_series && self.bytes.saturating_add(bytes) <= max_bytes
    }

    fn add(&mut self, hash: u64, bytes: usize) {
        if self.series.insert(hash) {
            self.bytes += bytes;
        }
    }

    /// Whether this is the first time the budget was found full.
    fn first_time_full(&mut self) -> bool {
        !std::mem::replace(&mut self.warned_full, true)
    }
}

impl MetricSeries {
    /// Whether `workload` can record on this series: one it already has, or a
    /// new one within its own limits and the host's.
    pub(super) fn admit(
        &self,
        workload: &str,
        kind: InstrumentKind,
        name: &str,
        attributes: &[KeyValue],
    ) -> bool {
        // Hashed before locking, so one guest's large attributes do not hold
        // up other workloads' exports.
        let (hash, bytes) = self.identify(kind, name, attributes);

        let mut admitted = self.lock();
        let Admitted { host, workloads } = &mut *admitted;
        let own = match workloads.get_mut(workload) {
            Some(own) => own,
            None => workloads.entry(workload.to_owned()).or_default(),
        };
        if own.series.contains(&hash) {
            return true;
        }

        // Another workload's identical series is already in the provider, so
        // it costs the host nothing more.
        let fits_host =
            host.series.contains(&hash) || host.fits(bytes, MAX_HOST_SERIES, MAX_HOST_SERIES_BYTES);
        let fits_own = own.fits(bytes, MAX_WORKLOAD_SERIES, MAX_WORKLOAD_SERIES_BYTES);
        if fits_host && fits_own {
            own.add(hash, bytes);
            host.add(hash, bytes);
            return true;
        }

        let metric = || name.chars().take(128).collect::<String>();
        if !fits_own && own.first_time_full() {
            tracing::warn!(
                workload,
                metric = %metric(),
                series_limit = MAX_WORKLOAD_SERIES,
                bytes_limit = MAX_WORKLOAD_SERIES_BYTES,
                "a workload reported too many metric series; dropping its new ones"
            );
        }
        if !fits_host && host.first_time_full() {
            tracing::warn!(
                workload,
                metric = %metric(),
                series_limit = MAX_HOST_SERIES,
                bytes_limit = MAX_HOST_SERIES_BYTES,
                "workloads reported too many metric series in all; dropping new ones"
            );
        }
        false
    }

    /// Forgets a workload that is no longer running. Its series still count
    /// toward the host's total.
    pub(super) fn remove(&self, workload: &str) {
        self.lock().workloads.remove(workload);
    }

    /// Forgets every series, for a new provider.
    pub(super) fn reset(&self) {
        *self.lock() = Admitted::default();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Admitted> {
        self.admitted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A series' hash and size. Attributes are taken in key order, as the SDK
    /// does, and each value by its `Debug` text, as cumulative totals are.
    fn identify(&self, kind: InstrumentKind, name: &str, attributes: &[KeyValue]) -> (u64, usize) {
        let mut sorted: Vec<&KeyValue> = attributes.iter().collect();
        sorted.sort_by(|left, right| left.key.cmp(&right.key));

        let mut hasher = self.hasher.build_hasher();
        kind.hash(&mut hasher);
        name.hash(&mut hasher);
        let mut bytes = name.len();
        for attribute in sorted {
            attribute.key.hash(&mut hasher);
            let mut value = HashingWriter {
                hasher: &mut hasher,
                bytes: 0,
            };
            // Writing to a hasher cannot fail.
            let _ = write!(value, "{:?}", attribute.value);
            bytes += attribute.key.as_str().len() + value.bytes;
        }
        (hasher.finish(), bytes)
    }
}

/// Feeds formatted text to a hasher, counting its bytes, without allocating.
struct HashingWriter<'a, H> {
    hasher: &'a mut H,
    bytes: usize,
}

impl<H: Hasher> fmt::Write for HashingWriter<'_, H> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.hasher.write(text.as_bytes());
        self.bytes += text.len();
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    const WORKLOAD: &str = "workload";

    fn gauge(series: &MetricSeries, workload: &str, name: &str) -> bool {
        series.admit(workload, InstrumentKind::Gauge, name, &[])
    }

    #[test]
    fn a_workload_stops_adding_series_at_the_limit() {
        let series = MetricSeries::default();
        for index in 0..MAX_WORKLOAD_SERIES {
            assert!(gauge(&series, WORKLOAD, &format!("m{index}")));
        }

        assert!(!gauge(&series, WORKLOAD, "late"));
        assert!(gauge(&series, WORKLOAD, "m0"));
        assert!(gauge(&series, "other", "late"));
    }

    #[test]
    fn a_workload_stops_adding_series_past_the_byte_limit() {
        let series = MetricSeries::default();
        let big = |tag: char| tag.to_string().repeat(MAX_WORKLOAD_SERIES_BYTES / 2);

        assert!(gauge(&series, WORKLOAD, &big('a')));
        assert!(gauge(&series, WORKLOAD, &big('b')));
        assert!(!gauge(&series, WORKLOAD, &big('c')));
        assert!(gauge(&series, WORKLOAD, &big('a')));
    }

    #[test]
    fn series_are_told_apart_by_kind_and_attributes_but_not_their_order() {
        let series = MetricSeries::default();
        let first = [KeyValue::new("a", 1), KeyValue::new("b", "x")];
        let reordered = [KeyValue::new("b", "x"), KeyValue::new("a", 1)];
        series.admit(WORKLOAD, InstrumentKind::Counter, "requests", &first);
        series.admit(WORKLOAD, InstrumentKind::Counter, "requests", &reordered);
        assert_eq!(series.lock().workloads[WORKLOAD].series.len(), 1);

        series.admit(WORKLOAD, InstrumentKind::Gauge, "requests", &first);
        series.admit(
            WORKLOAD,
            InstrumentKind::Counter,
            "requests",
            &[KeyValue::new("a", 2)],
        );
        assert_eq!(series.lock().workloads[WORKLOAD].series.len(), 3);
    }

    #[test]
    fn a_removed_workload_starts_again_but_its_series_still_count_for_the_host() {
        let series = MetricSeries::default();
        for index in 0..MAX_WORKLOAD_SERIES {
            gauge(&series, WORKLOAD, &format!("m{index}"));
        }
        series.remove(WORKLOAD);
        assert!(gauge(&series, WORKLOAD, "late"));
        assert_eq!(series.lock().host.series.len(), MAX_WORKLOAD_SERIES + 1);
    }

    #[test]
    fn workloads_together_stop_adding_series_at_the_host_limit() {
        let series = MetricSeries::default();
        for index in 0..MAX_HOST_SERIES {
            let workload = format!("w{}", index / MAX_WORKLOAD_SERIES);
            assert!(gauge(&series, &workload, &format!("m{index}")));
        }

        assert!(!gauge(&series, "fresh", "late"));
        // A series the provider already keeps costs the host nothing more.
        assert!(gauge(&series, "fresh", "m0"));
    }
}
