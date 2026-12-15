//! # WASI OpenTelemetry Plugin
//! This module implements an OpenTelemetry plugin for the wasmCloud runtime,
//! providing the `wasi:otel@0.2.0-rc.2` interfaces.

mod convert;
mod ids;
mod series;
mod value;

pub use convert::otel_span_context_to_wit;
use convert::{
    SpanParts, convert_datetime, convert_span_kind, convert_wasi_log_record,
    extract_counter_values, extract_gauge_values, extract_span_parts, summarize_resource_metrics,
    summarize_span_data, wasi_span_parent_context, wit_span_context_to_otel,
};
use ids::{GuestIdGenerator, with_guest_ids};
use series::{InstrumentKind, MetricSeries};

use anyhow::{Context as _, bail};
use opentelemetry::logs::{Logger, LoggerProvider};
use opentelemetry::trace::Span as _;

use opentelemetry::Key;
use opentelemetry::trace::SpanContext;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{BatchLogProcessor, LogExporter, SdkLoggerProvider};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::trace::{SdkTracerProvider, SpanExporter, SpanLimits};
use opentelemetry_semantic_conventions::resource::SERVICE_NAME;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};

use crate::engine::ctx::{ActiveCtx, SharedCtx, extract_active_ctx};
use crate::plugin::{HostPlugin, WitInterfaces, WorkloadItem, WorkloadTracker};
use crate::wit::{WitInterface, WitWorld};

pub(crate) const WASI_OTEL_ID: &str = "wasi-otel";

/// How long the host waits for a metrics flush before giving up on it.
const METRICS_FLUSH_BUDGET: Duration = Duration::from_secs(5);

/// How long after a guest's metrics export the host flushes it. Exports within
/// that time share the one flush.
const METRICS_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

mod bindings {
    wasmtime::component::bindgen!({
        world: "otel",
        imports: { default: async | trappable },
    });
}

use bindings::wasi::otel::tracing::{SpanContext as WitSpanContext, TraceFlags as WitTraceFlags};

/// Configuration for the [`WasiOtel`] plugin.
///
/// Construct via [`WasiOtelConfig::builder`] (or [`Default::default`]) to
/// stay forward-compatible with new fields.
///
/// # Examples
///
/// ```
/// use wash_runtime::plugin::wasi_otel::WasiOtelConfig;
///
/// let cfg = WasiOtelConfig::builder()
///     .service_name("my-service")
///     .build();
/// assert_eq!(cfg.service_name.as_deref(), Some("my-service"));
/// ```
#[derive(Clone, Debug, bon::Builder)]
#[non_exhaustive]
pub struct WasiOtelConfig {
    /// `service.name` resource attribute attached to all exported spans,
    /// metrics, and logs. When unset, the environment names the service, as it
    /// does for the host's own telemetry: `service.name` in
    /// `OTEL_RESOURCE_ATTRIBUTES`, else `OTEL_SERVICE_NAME`. With neither, it is
    /// the plugin id (`wasi-otel`).
    #[builder(into)]
    pub service_name: Option<String>,
}

impl Default for WasiOtelConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

/// Per-component context tracking
#[allow(dead_code)]
struct ComponentContext {
    component_id: String,
    workload_name: String,
    /// Current span context for this component's execution
    current_span_context: Option<SpanContext>,
}

/// One running total a guest instance reports.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CumulativeSeries {
    scope: String,
    name: String,
    attributes: Vec<(String, String)>,
}

/// How many series one guest instance can have the host remember. The guest
/// picks the names and attributes, so a guest could otherwise grow this forever.
const MAX_CUMULATIVE_SERIES: usize = 4_096;

/// How many bytes of series names and attributes one guest instance can have
/// the host remember. The series limit alone leaves each key's size unbounded.
const MAX_CUMULATIVE_BYTES: usize = 1 << 20;

impl CumulativeSeries {
    fn bytes(&self) -> usize {
        self.scope.len()
            + self.name.len()
            + self
                .attributes
                .iter()
                .map(|(key, value)| key.len() + value.len())
                .sum::<usize>()
    }
}

/// The last total each series reported, kept per guest instance on its store,
/// so the totals last exactly as long as the instance reporting them.
#[derive(Debug, Default)]
pub(crate) struct CumulativeTotals {
    series: BTreeMap<CumulativeSeries, ((u64, u32), f64)>,
    bytes: usize,
    warned_full: bool,
}

impl CumulativeTotals {
    /// What to add to the host's instrument for `counter`, whose SDK treats
    /// every `add` as an increment: a delta as it is, a total as its growth.
    /// An up-down total always adds its change, so a restarted series replaces
    /// its old level instead of stacking on it.
    /// `None` for a non-finite value, or a new series past the limits: it has
    /// no remembered total, so adding its total on every export would count it
    /// repeatedly.
    fn increment(&mut self, counter: &convert::CounterValue) -> Option<f64> {
        if !counter.value.is_finite() {
            return None;
        }
        let Some(start) = counter.series_start else {
            return Some(counter.value);
        };
        // Keyed on the decoded values, as the SDK's series are: two encodings
        // of one value must share a total.
        let mut attributes: Vec<(String, String)> = counter
            .attributes
            .iter()
            .map(|kv| (kv.key.to_string(), format!("{:?}", kv.value)))
            .collect();
        attributes.sort();
        let series = CumulativeSeries {
            scope: counter.scope.clone(),
            name: counter.name.clone(),
            attributes,
        };
        let bytes = series.bytes();
        let fits = self.series.len() < MAX_CUMULATIVE_SERIES
            && self.bytes.saturating_add(bytes) <= MAX_CUMULATIVE_BYTES;
        match self.series.entry(series) {
            Entry::Occupied(mut last) => {
                let (last_start, last_total) = last.insert((start, counter.value));
                let growth = counter.value - last_total;
                if counter.is_monotonic && (last_start != start || growth < 0.0) {
                    Some(counter.value)
                } else {
                    Some(growth)
                }
            }
            Entry::Vacant(slot) if fits => {
                slot.insert((start, counter.value));
                self.bytes += bytes;
                Some(counter.value)
            }
            Entry::Vacant(slot) => {
                if !self.warned_full {
                    self.warned_full = true;
                    tracing::warn!(
                        metric = %slot.key().name.chars().take(128).collect::<String>(),
                        series_limit = MAX_CUMULATIVE_SERIES,
                        bytes_limit = MAX_CUMULATIVE_BYTES,
                        "a guest instance reported too many cumulative metric series; dropping new ones"
                    );
                }
                None
            }
        }
    }
}

/// WASI OpenTelemetry Plugin
pub struct WasiOtel {
    config: WasiOtelConfig,
    /// What every provider carries, read from the environment once.
    resource: OnceLock<Resource>,
    tracker: Arc<RwLock<WorkloadTracker<(), ComponentContext>>>,
    /// Meter provider for metrics export
    meter_provider: Arc<RwLock<Option<SdkMeterProvider>>>,
    tracer_provider: Arc<RwLock<Option<SdkTracerProvider>>>,
    logger_provider: Arc<RwLock<Option<SdkLoggerProvider>>>,
    /// Whether a metrics flush is waiting to run.
    flush_scheduled: AtomicBool,
    /// Locked for as long as a metrics flush is running.
    flushing: Arc<Mutex<()>>,
    flush_interval: Duration,
    flush_budget: Duration,
    /// The tracer provider's limits, read from the environment once, so the
    /// host decodes no more of a span than the SDK keeps.
    span_limits: SpanLimits,
    series: MetricSeries,
}

impl Default for WasiOtel {
    fn default() -> Self {
        Self {
            config: WasiOtelConfig::default(),
            resource: OnceLock::new(),
            tracker: Arc::new(RwLock::new(WorkloadTracker::default())),
            meter_provider: Arc::new(RwLock::new(None)),
            tracer_provider: Arc::new(RwLock::new(None)),
            logger_provider: Arc::new(RwLock::new(None)),
            flush_scheduled: AtomicBool::new(false),
            flushing: Arc::default(),
            flush_interval: METRICS_FLUSH_INTERVAL,
            flush_budget: METRICS_FLUSH_BUDGET,
            span_limits: opentelemetry_sdk::trace::Config::default().span_limits,
            series: MetricSeries::default(),
        }
    }
}

impl WasiOtel {
    /// Flushes the metrics after [`Self::flush_interval`], unless a flush is
    /// already waiting to. A guest's export does not wait for it, so a slow
    /// collector never holds up a guest.
    fn schedule_flush(self: &Arc<Self>) {
        if self.flush_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }

        let plugin = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(plugin.flush_interval).await;
            // Cleared before flushing, so an export recorded during the flush
            // schedules the next one.
            plugin.flush_scheduled.store(false, Ordering::Release);

            let provider = plugin.meter_provider.read().await.clone();
            let Some(provider) = provider else {
                return;
            };
            if let Err(error) = plugin.flush_metrics(provider).await {
                tracing::warn!(%error, "failed to flush metrics");
            }
        });
    }

    /// Flushes `provider` on a blocking thread, because the flush waits for an
    /// export that needs this runtime to make progress.
    ///
    /// A flush that outlasts the budget cannot be cancelled: it keeps its
    /// thread and the lock until it returns, so later flushes are skipped
    /// instead of blocking more threads.
    async fn flush_metrics(&self, provider: SdkMeterProvider) -> anyhow::Result<()> {
        let Ok(running) = self.flushing.clone().try_lock_owned() else {
            bail!("an earlier flush is still running");
        };
        let flush = tokio::task::spawn_blocking(move || {
            let _running = running;
            provider.force_flush()
        });
        tokio::time::timeout(self.flush_budget, flush)
            .await
            .with_context(|| format!("timed out after {:?}", self.flush_budget))??
            .context("the exporter failed")
    }

    /// Flushes and shuts down the providers, waiting at most `budget`.
    async fn shut_down_providers(&self, budget: Duration) {
        let tracer_provider = self.tracer_provider.write().await.take();
        let logger_provider = self.logger_provider.write().await.take();
        let meter_provider = self.meter_provider.write().await.take();

        // Flushing and shutting down block until the exporters, which need this
        // runtime, are done. Each signal gets its own blocking thread, so one
        // stuck exporter does not keep the others from draining.
        let shutdowns = [
            tracer_provider.map(|provider| {
                tokio::task::spawn_blocking(move || {
                    let _ = provider.shutdown();
                })
            }),
            logger_provider.map(|provider| {
                tokio::task::spawn_blocking(move || {
                    let _ = provider.shutdown();
                })
            }),
            meter_provider.map(|provider| {
                tokio::task::spawn_blocking(move || {
                    let _ = provider.shutdown();
                })
            }),
        ];
        let drained = async {
            for shutdown in shutdowns.into_iter().flatten() {
                if let Err(error) = shutdown.await {
                    tracing::warn!(%error, "failed to shut down an OTel provider");
                }
            }
        };
        if tokio::time::timeout(budget, drained).await.is_err() {
            tracing::warn!(?budget, "timed out shutting down the OTel providers");
        }
    }
}

impl WasiOtel {
    fn resource(&self) -> &Resource {
        self.resource.get_or_init(|| {
            crate::observability::otel::workload_resource(
                self.config.service_name.as_deref(),
                WASI_OTEL_ID,
            )
        })
    }

    /// The instrumentation scope name of the host's tracer and logger.
    fn scope_name(&self) -> String {
        self.config
            .service_name
            .clone()
            .unwrap_or_else(|| WASI_OTEL_ID.to_string())
    }

    fn build_tracer_provider(&self, exporter: impl SpanExporter + 'static) -> SdkTracerProvider {
        SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_id_generator(GuestIdGenerator::default())
            .with_span_limits(self.span_limits)
            .with_resource(self.resource().clone())
            .build()
    }

    fn build_logger_provider(&self, exporter: impl LogExporter + 'static) -> SdkLoggerProvider {
        SdkLoggerProvider::builder()
            .with_log_processor(BatchLogProcessor::builder(exporter).build())
            .with_resource(self.resource().clone())
            .build()
    }

    fn build_meter_provider(&self, exporter: impl PushMetricExporter) -> SdkMeterProvider {
        SdkMeterProvider::builder()
            .with_periodic_exporter(exporter)
            .with_resource(self.resource().clone())
            .build()
    }
}

#[async_trait::async_trait]
impl HostPlugin for WasiOtel {
    fn id(&self) -> &'static str {
        WASI_OTEL_ID
    }

    fn world(&self) -> WitWorld {
        WitWorld {
            imports: HashSet::from([WitInterface::from(
                "wasi:otel/types,tracing,metrics,logs@0.2.0-rc.2",
            )]),
            ..Default::default()
        }
    }

    async fn start(&self) -> anyhow::Result<()> {
        use crate::observability::otel;

        // TODO: thread per-target endpoints (host vs workload) through `WasiOtelConfig`
        // so platform telemetry and application telemetry can ship to different backends.

        // Per signal, on the same rule the host's own providers follow: a signal
        // with no endpoint configured gets no exporter, rather than a batch
        // processor retrying against the OTLP default for the life of the
        // process. A guest's `wasi:otel` calls for that signal become no-ops,
        // which is what an unconfigured host should do with them.
        //
        // Built through the shared builders, so a workload's telemetry honors
        // `OTEL_EXPORTER_OTLP_PROTOCOL` and reaches the same collector the
        // host's own does.
        let tracer_provider = if otel::otel_traces_enabled() {
            let exporter = otel::build_span_exporter()
                .map_err(|e| anyhow::anyhow!("Failed to create span exporter: {e}"))?;
            Some(self.build_tracer_provider(exporter))
        } else {
            None
        };
        let logger_provider = if otel::otel_logs_enabled() {
            let exporter = otel::build_log_exporter()
                .map_err(|e| anyhow::anyhow!("Failed to create log exporter: {e}"))?;
            Some(self.build_logger_provider(exporter))
        } else {
            None
        };
        let meter_provider = if otel::otel_metrics_enabled() {
            let exporter = otel::build_metric_exporter()
                .map_err(|e| anyhow::anyhow!("Failed to create metric exporter: {e}"))?;
            Some(self.build_meter_provider(exporter))
        } else {
            None
        };

        // Which signals a workload can export, on the same per-signal rule the
        // host's own providers follow. Where each one goes is reported once, by
        // `observability::log_configuration`, for the same endpoints.
        tracing::info!(
            traces = tracer_provider.is_some(),
            logs = logger_provider.is_some(),
            metrics = meter_provider.is_some(),
            "Starting WASI OTel plugin"
        );

        *self.tracer_provider.write().await = tracer_provider;
        *self.logger_provider.write().await = logger_provider;
        *self.meter_provider.write().await = meter_provider;
        self.series.reset();

        tracing::info!("WASI OTel plugin started");
        Ok(())
    }

    async fn on_workload_item_bind<'a>(
        &self,
        component_handle: &mut WorkloadItem<'a>,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        // Add all wasi:otel interfaces to linker
        bindings::wasi::otel::types::add_to_linker::<_, SharedCtx>(
            component_handle.linker()?,
            extract_active_ctx,
        )?;
        bindings::wasi::otel::tracing::add_to_linker::<_, SharedCtx>(
            component_handle.linker()?,
            extract_active_ctx,
        )?;
        bindings::wasi::otel::metrics::add_to_linker::<_, SharedCtx>(
            component_handle.linker()?,
            extract_active_ctx,
        )?;
        bindings::wasi::otel::logs::add_to_linker::<_, SharedCtx>(
            component_handle.linker()?,
            extract_active_ctx,
        )?;

        // Register component context for tracking
        let ctx = ComponentContext {
            component_id: component_handle.id().to_string(),
            workload_name: component_handle.workload_name().to_string(),
            current_span_context: None,
        };

        let WorkloadItem::Component(component_handle) = component_handle else {
            bail!("Service can not be tracked");
        };

        self.tracker
            .write()
            .await
            .add_component(component_handle, ctx);

        tracing::debug!(
            component_id = component_handle.id(),
            "WASI OTel interfaces bound to component"
        );
        Ok(())
    }

    async fn on_workload_unbind(
        &self,
        workload_id: &str,
        _interfaces: WitInterfaces<'_>,
    ) -> anyhow::Result<()> {
        self.tracker
            .write()
            .await
            .remove_workload(workload_id)
            .await;
        self.series.remove(workload_id);
        tracing::debug!(workload_id, "WASI OTel unbound from workload");
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        tracing::info!("Stopping WASI OTel plugin");

        self.shut_down_providers(crate::timeouts::plugin_stop())
            .await;

        tracing::info!("WASI OTel plugin stopped");
        Ok(())
    }
}

// OTel Logs
impl<'a> bindings::wasi::otel::logs::Host for ActiveCtx<'a> {
    async fn on_emit(
        &mut self,
        data: bindings::wasi::otel::logs::LogRecord,
    ) -> wasmtime::Result<()> {
        // Guest warnings and errors stay visible in the host log even with no
        // OTel logs exporter; lower severities are per-request noise. The
        // ranges match the severity mapping in `convert_wasi_log_record`.
        match data.severity_number {
            Some(17..=24) => tracing::error!(?data, "emitting log record"),
            Some(13..=16) => tracing::warn!(?data, "emitting log record"),
            _ => tracing::debug!(?data, "emitting log record"),
        }
        if let Ok(plugin) = self.ctx.try_get_plugin::<WasiOtel>(WASI_OTEL_ID) {
            let provider = plugin.logger_provider.read().await;

            if let Some(ref provider) = *provider {
                let logger = provider.logger(plugin.scope_name());
                let mut otel_record = logger.create_log_record();
                let service_name = plugin
                    .resource()
                    .get(&Key::from_static_str(SERVICE_NAME))
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                convert_wasi_log_record(data, &mut otel_record, service_name);
                logger.emit(otel_record);
            }
        }
        Ok(())
    }
}

// OTel Metrics
impl<'a> bindings::wasi::otel::metrics::Host for ActiveCtx<'a> {
    async fn export(
        &mut self,
        resource_metrics: bindings::wasi::otel::metrics::ResourceMetrics,
    ) -> wasmtime::Result<Result<(), bindings::wasi::otel::metrics::Error>> {
        if let Ok(plugin) = self.ctx.try_get_plugin::<WasiOtel>(WASI_OTEL_ID) {
            // The summary formats a string per metric, so it is built only when
            // something will print it; this runs on every guest export.
            if tracing::enabled!(tracing::Level::DEBUG) {
                let summary = summarize_resource_metrics(&resource_metrics);
                tracing::debug!(
                    total_scopes = summary.total_scopes,
                    total_metrics = summary.total_metrics,
                    metric_names = ?summary.metric_names,
                    "Processing WASI resource metrics"
                );
            }

            let provider = plugin.meter_provider.read().await.clone();
            if let Some(provider) = provider {
                use opentelemetry::metrics::MeterProvider;
                let meter = provider.meter("wasi-otel");

                let workload = &*self.ctx.workload_id;

                // Record gauge values
                for (name, value, attrs) in extract_gauge_values(&resource_metrics) {
                    if plugin
                        .series
                        .admit(workload, InstrumentKind::Gauge, &name, &attrs)
                    {
                        meter.f64_gauge(name).build().record(value, &attrs);
                    }
                }

                // Record counter values
                for counter in extract_counter_values(&resource_metrics) {
                    let kind = if counter.is_monotonic {
                        InstrumentKind::Counter
                    } else {
                        InstrumentKind::UpDownCounter
                    };
                    if !plugin
                        .series
                        .admit(workload, kind, &counter.name, &counter.attributes)
                    {
                        continue;
                    }
                    let Some(increment) = self.ctx.cumulative_totals.increment(&counter) else {
                        continue;
                    };
                    if counter.is_monotonic {
                        let instrument = meter.f64_counter(counter.name).build();
                        instrument.add(increment, &counter.attributes);
                    } else {
                        let instrument = meter.f64_up_down_counter(counter.name).build();
                        instrument.add(increment, &counter.attributes);
                    }
                }

                plugin.schedule_flush();

                tracing::debug!(
                    total_metrics = resource_metrics
                        .scope_metrics
                        .iter()
                        .map(|scope| scope.metrics.len())
                        .sum::<usize>(),
                    "Successfully processed WASI metrics"
                );
            } else {
                tracing::warn!("Meter provider not initialized");
                return Ok(Err("Meter provider not initialized".to_string()));
            }
        }

        Ok(Ok(()))
    }
}

// OTel Tracing
impl<'a> bindings::wasi::otel::tracing::Host for ActiveCtx<'a> {
    async fn on_start(
        &mut self,
        span_context: bindings::wasi::otel::tracing::SpanContext,
    ) -> wasmtime::Result<()> {
        // Log the span start - the actual span is managed by the guest
        tracing::debug!(
            trace_id = %span_context.trace_id,
            span_id = %span_context.span_id,
            is_remote = span_context.is_remote,
            "WASI span started"
        );
        Ok(())
    }

    async fn on_end(
        &mut self,
        span_data: bindings::wasi::otel::tracing::SpanData,
    ) -> wasmtime::Result<()> {
        if let Ok(plugin) = self.ctx.try_get_plugin::<WasiOtel>(WASI_OTEL_ID) {
            // The summary clones the span's names and IDs, so it is built only
            // when something will print it; this runs on every guest span.
            if tracing::enabled!(tracing::Level::DEBUG) {
                let summary = summarize_span_data(&span_data);
                tracing::debug!(
                    name = %summary.name,
                    trace_id = %summary.trace_id,
                    span_id = %summary.span_id,
                    parent_span_id = %summary.parent_span_id,
                    kind = %summary.kind,
                    status = %summary.status,
                    attribute_count = summary.attribute_count,
                    event_count = summary.event_count,
                    link_count = summary.link_count,
                    "Processing WASI span end"
                );
            }

            let provider_guard = plugin.tracer_provider.read().await;
            if let Some(ref provider) = *provider_guard {
                use opentelemetry::trace::{SpanBuilder, Tracer, TracerProvider};

                let tracer = provider.tracer(plugin.scope_name());

                // Build a span with the data from WASI, preserving the guest's own
                // trace/span IDs and parent linkage instead of letting the SDK mint
                // fresh IDs and fall back to whatever host span is ambient.
                let wasi_span_context = wit_span_context_to_otel(&span_data.span_context);
                let parent_cx = wasi_span_parent_context(&span_data);
                let span_kind = convert_span_kind(span_data.span_kind);
                let SpanParts {
                    name,
                    status,
                    attributes,
                    events,
                    links,
                } = extract_span_parts(&span_data, &plugin.span_limits);

                // Create a span builder with the WASI span data
                let mut builder = SpanBuilder::from_name(name)
                    .with_kind(span_kind)
                    .with_attributes(attributes)
                    .with_links(links);

                // Set start time
                builder = builder.with_start_time(convert_datetime(&span_data.start_time));

                // Start the span, parented according to the guest's own nesting
                let mut span = with_guest_ids(&wasi_span_context, || {
                    tracer.build_with_context(builder, &parent_cx)
                });

                // Add events to the span
                for (event_name, _event_time, event_attrs) in events {
                    span.add_event(event_name, event_attrs);
                }

                // Set status
                span.set_status(status);

                // End the span with the end time from WASI
                span.end_with_timestamp(convert_datetime(&span_data.end_time));

                tracing::debug!(
                    name = %span_data.name,
                    trace_id = %span_data.span_context.trace_id,
                    "Successfully exported WASI span"
                );
            } else {
                tracing::warn!("Tracer provider not initialized");
            }
        }
        Ok(())
    }

    async fn outer_span_context(&mut self) -> wasmtime::Result<WitSpanContext> {
        // Try to get the current span context from the OpenTelemetry context
        use opentelemetry::trace::TraceContextExt;
        let current_context = opentelemetry::Context::current();
        let span_context = current_context.span().span_context().clone();

        if span_context.is_valid() {
            tracing::debug!(
                trace_id = %format!("{:032x}", span_context.trace_id()),
                span_id = %format!("{:016x}", span_context.span_id()),
                "Returning outer span context"
            );
            Ok(otel_span_context_to_wit(&span_context))
        } else {
            tracing::debug!("No valid outer span context available");
            Ok(WitSpanContext {
                trace_id: String::new(),
                span_id: String::new(),
                trace_flags: WitTraceFlags::empty(),
                is_remote: false,
                trace_state: vec![],
            })
        }
    }
}

impl<'a> bindings::wasi::otel::types::Host for ActiveCtx<'a> {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod contract_tests;
