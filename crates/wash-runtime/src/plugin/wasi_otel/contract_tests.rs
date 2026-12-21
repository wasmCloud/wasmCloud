use super::*;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use bindings::wasi::{
    clocks::wall_clock::Datetime,
    otel::{logs as l, metrics as m, tracing as t, types},
};
use opentelemetry::KeyValue;
use opentelemetry::logs::{AnyValue, Severity};
use opentelemetry::trace::{SpanId, SpanKind, Status};
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::logs::{InMemoryLogExporter, LogBatch, LogExporter};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, Temporality};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData, SpanExporter};
use tokio::sync::Semaphore;
use tracing_subscriber::layer::SubscriberExt as _;

const LINK_SPAN_ID: &str = "1111111111111111";

fn scope() -> types::InstrumentationScope {
    types::InstrumentationScope {
        name: "guest".into(),
        version: None,
        schema_url: None,
        attributes: vec![],
    }
}

fn time() -> Datetime {
    Datetime {
        seconds: 10,
        nanoseconds: 20,
    }
}

fn attributes() -> Vec<types::KeyValue> {
    vec![types::KeyValue {
        key: "route".into(),
        value: "\"/hello\"".into(),
    }]
}

fn span_context() -> t::SpanContext {
    t::SpanContext {
        trace_id: "0123456789abcdef0123456789abcdef".into(),
        span_id: "0123456789abcdef".into(),
        trace_flags: WitTraceFlags::SAMPLED,
        is_remote: false,
        trace_state: vec![],
    }
}

fn span() -> t::SpanData {
    let mut linked = span_context();
    linked.span_id = LINK_SPAN_ID.into();
    t::SpanData {
        span_context: span_context(),
        parent_span_id: "fedcba9876543210".into(),
        span_kind: t::SpanKind::Server,
        name: "request".into(),
        start_time: time(),
        end_time: time(),
        attributes: attributes(),
        events: vec![t::Event {
            name: "ready".into(),
            time: time(),
            attributes: vec![],
        }],
        links: vec![t::Link {
            span_context: linked,
            attributes: vec![],
        }],
        status: t::Status::Ok,
        instrumentation_scope: scope(),
        dropped_attributes: 0,
        dropped_events: 0,
        dropped_links: 0,
    }
}

fn record(severity: Option<u8>) -> l::LogRecord {
    l::LogRecord {
        timestamp: Some(time()),
        observed_timestamp: Some(time()),
        severity_text: Some("ERROR".into()),
        severity_number: severity,
        body: Some("\"hello\"".into()),
        attributes: Some(attributes()),
        event_name: Some("guest-log".into()),
        resource: None,
        instrumentation_scope: Some(scope()),
        trace_id: Some(span_context().trace_id),
        span_id: Some(span_context().span_id),
        trace_flags: Some(WitTraceFlags::SAMPLED),
    }
}

fn metrics() -> m::ResourceMetrics {
    m::ResourceMetrics {
        resource: types::Resource {
            attributes: vec![],
            schema_url: None,
        },
        scope_metrics: vec![m::ScopeMetrics {
            scope: scope(),
            metrics: vec![
                m::Metric {
                    name: "temperature".into(),
                    description: String::new(),
                    unit: String::new(),
                    data: m::MetricData::F64Gauge(m::Gauge {
                        data_points: vec![m::GaugeDataPoint {
                            attributes: attributes(),
                            value: m::MetricNumber::F64(1.5),
                            exemplars: vec![],
                        }],
                        start_time: None,
                        time: time(),
                    }),
                },
                m::Metric {
                    name: "requests".into(),
                    description: String::new(),
                    unit: String::new(),
                    data: m::MetricData::U64Sum(m::Sum {
                        data_points: vec![m::SumDataPoint {
                            attributes: attributes(),
                            value: m::MetricNumber::U64(3),
                            exemplars: vec![],
                        }],
                        start_time: time(),
                        time: time(),
                        temporality: m::Temporality::Cumulative,
                        is_monotonic: true,
                    }),
                },
                m::Metric {
                    name: "in-flight".into(),
                    description: String::new(),
                    unit: String::new(),
                    data: m::MetricData::S64Sum(m::Sum {
                        data_points: vec![m::SumDataPoint {
                            attributes: attributes(),
                            value: m::MetricNumber::S64(-2),
                            exemplars: vec![],
                        }],
                        start_time: time(),
                        time: time(),
                        temporality: m::Temporality::Cumulative,
                        is_monotonic: false,
                    }),
                },
            ],
        }],
    }
}

fn context(plugin: Option<Arc<WasiOtel>>) -> SharedCtx {
    #[cfg(feature = "wasi-tls")]
    crate::init_crypto();
    let mut builder = crate::engine::ctx::Ctx::builder("workload", "component");
    if let Some(plugin) = plugin {
        let plugin: Arc<dyn HostPlugin + Send + Sync> = plugin;
        builder = builder.with_plugins(std::collections::HashMap::from([(WASI_OTEL_ID, plugin)]));
    }
    SharedCtx::new(builder.build())
}

async fn plugin_tracing_to(exporter: impl SpanExporter + 'static) -> Arc<WasiOtel> {
    let plugin = Arc::new(WasiOtel::default());
    *plugin.tracer_provider.write().await = Some(
        SdkTracerProvider::builder()
            .with_id_generator(GuestIdGenerator::default())
            .with_simple_exporter(exporter)
            .build(),
    );
    plugin
}

/// Every f64 point by metric name: `None` for a gauge, `Some(is_monotonic)` for a sum.
fn f64_points(
    exported: &[ResourceMetrics],
) -> BTreeMap<String, (Option<bool>, f64, Vec<KeyValue>)> {
    let mut points = BTreeMap::new();
    for metric in exported
        .iter()
        .flat_map(|resource| resource.scope_metrics())
        .flat_map(|scope| scope.metrics())
    {
        let point = match metric.data() {
            AggregatedMetrics::F64(MetricData::Gauge(gauge)) => gauge
                .data_points()
                .map(|point| (None, point.value(), point.attributes().cloned().collect()))
                .next(),
            AggregatedMetrics::F64(MetricData::Sum(sum)) => sum
                .data_points()
                .map(|point| {
                    (
                        Some(sum.is_monotonic()),
                        point.value(),
                        point.attributes().cloned().collect(),
                    )
                })
                .next(),
            _ => panic!("unexpected aggregation for {}", metric.name()),
        };
        points.insert(metric.name().to_string(), point.expect("a data point"));
    }
    points
}

#[derive(Clone, Debug, Default)]
struct SpanNames(Arc<Mutex<Vec<String>>>);

impl SpanExporter for SpanNames {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let mut names = self.0.lock().unwrap();
        names.extend(batch.into_iter().map(|span| span.name.into_owned()));
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Levels(Arc<Mutex<Vec<tracing::Level>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Levels {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let plugin_module = module_path!().trim_end_matches("::contract_tests");
        if event.metadata().module_path() == Some(plugin_module) {
            self.0.lock().unwrap().push(*event.metadata().level());
        }
    }
}

#[test]
fn the_plugin_declares_every_wasi_otel_interface() {
    let plugin = WasiOtel::default();
    assert_eq!(plugin.id(), WASI_OTEL_ID);
    let world = plugin.world();
    assert!(world.exports.is_empty());
    let imports = world.imports.into_iter().collect::<Vec<_>>();
    assert_eq!(imports.len(), 1);
    assert_eq!(
        (imports[0].namespace.as_str(), imports[0].package.as_str()),
        ("wasi", "otel")
    );
    let mut names = imports[0].interfaces.iter().cloned().collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["logs", "metrics", "tracing", "types"]);
}

#[tokio::test]
async fn unconfigured_signals_are_safe_and_missing_metrics_are_reported() {
    for plugin in [None, Some(Arc::new(WasiOtel::default()))] {
        let present = plugin.is_some();
        let mut shared = context(plugin);
        let mut ctx = extract_active_ctx(&mut shared);
        for severity in [None, Some(9), Some(13), Some(17), Some(24)] {
            l::Host::on_emit(&mut ctx, record(severity)).await.unwrap();
        }
        t::Host::on_start(&mut ctx, span_context()).await.unwrap();
        t::Host::on_end(&mut ctx, span()).await.unwrap();
        assert_eq!(
            m::Host::export(&mut ctx, metrics()).await.unwrap().is_err(),
            present
        );
        let outer = t::Host::outer_span_context(&mut ctx).await.unwrap();
        assert!(outer.trace_id.is_empty());
        assert!(outer.span_id.is_empty());
        assert_eq!(outer.trace_flags, WitTraceFlags::empty());
        assert!(!outer.is_remote);
        assert!(outer.trace_state.is_empty());
    }
}

#[tokio::test]
async fn guest_log_severity_picks_the_host_log_level() {
    use tracing::Level;
    const CHILD: &str = "WASH_TEST_OTEL_LOG_LEVELS";

    // Callsite interest is process-global. Capture events without parallel tests
    // registering the same callsites under a different default subscriber.
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::guest_log_severity_picks_the_host_log_level");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "guest log severity capture failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let levels = Levels::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(levels.clone()));
    let mut shared = context(None);
    let mut ctx = extract_active_ctx(&mut shared);
    for severity in [
        None,
        Some(12),
        Some(13),
        Some(16),
        Some(17),
        Some(24),
        Some(25),
    ] {
        l::Host::on_emit(&mut ctx, record(severity)).await.unwrap();
    }
    assert_eq!(
        *levels.0.lock().unwrap(),
        [
            Level::DEBUG,
            Level::DEBUG,
            Level::WARN,
            Level::WARN,
            Level::ERROR,
            Level::ERROR,
            Level::DEBUG,
        ]
    );
}

#[tokio::test]
async fn guest_telemetry_reaches_providers_with_its_shape_intact() {
    let spans = InMemorySpanExporter::default();
    let logs = InMemoryLogExporter::default();
    let metrics_exporter = InMemoryMetricExporter::default();
    let plugin = plugin_tracing_to(spans.clone()).await;
    *plugin.logger_provider.write().await = Some(
        SdkLoggerProvider::builder()
            .with_simple_exporter(logs.clone())
            .build(),
    );
    *plugin.meter_provider.write().await = Some(
        SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics_exporter.clone()).build())
            .build(),
    );
    let service_name = plugin.scope_name();
    let mut shared = context(Some(plugin.clone()));
    let mut ctx = extract_active_ctx(&mut shared);
    t::Host::on_end(&mut ctx, span()).await.unwrap();
    l::Host::on_emit(&mut ctx, record(Some(17))).await.unwrap();
    m::Host::export(&mut ctx, metrics()).await.unwrap().unwrap();
    flush(&plugin).await;

    let exported = spans.get_finished_spans().unwrap();
    assert_eq!(exported.len(), 1);
    let exported = &exported[0];
    assert_eq!(exported.name, "request");
    assert_eq!(exported.instrumentation_scope.name(), service_name);
    assert_eq!(
        exported.span_context.trace_id().to_string(),
        span_context().trace_id
    );
    assert_eq!(
        exported.span_context.span_id().to_string(),
        span_context().span_id
    );
    assert_eq!(exported.parent_span_id.to_string(), "fedcba9876543210");
    assert_eq!(exported.span_kind, SpanKind::Server);
    assert_eq!(exported.attributes, vec![KeyValue::new("route", "/hello")]);
    assert_eq!(exported.status, Status::Ok);
    assert_eq!(exported.start_time, UNIX_EPOCH + Duration::new(10, 20));
    assert_eq!(exported.end_time, UNIX_EPOCH + Duration::new(10, 20));
    assert_eq!(exported.events.events.len(), 1);
    assert_eq!(exported.events.events[0].name, "ready");
    assert_eq!(exported.links.links.len(), 1);
    assert_eq!(
        exported.links.links[0].span_context.span_id().to_string(),
        LINK_SPAN_ID
    );

    let emitted = logs.get_emitted_logs().unwrap();
    assert_eq!(emitted.len(), 1);
    let log = &emitted[0];
    assert_eq!(log.instrumentation.name(), service_name);
    assert_eq!(log.record.severity_number(), Some(Severity::Error));
    assert_eq!(log.record.severity_text(), Some("ERROR"));
    assert_eq!(log.record.body(), Some(&AnyValue::String("hello".into())));
    let trace = log.record.trace_context().expect("trace context");
    assert_eq!(trace.trace_id.to_string(), span_context().trace_id);
    assert_eq!(trace.span_id.to_string(), span_context().span_id);
    let attributes = log
        .record
        .attributes_iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        attributes.get("route"),
        Some(&AnyValue::String("/hello".into()))
    );
    assert_eq!(
        attributes.get("resource.service.name"),
        plugin
            .resource()
            .get(&"service.name".into())
            .map(|name| AnyValue::String(name.to_string().into()))
            .as_ref()
    );
    assert_eq!(
        attributes.get("instrumentation_scope.name"),
        Some(&AnyValue::String("guest".into()))
    );

    let route = vec![KeyValue::new("route", "/hello")];
    let points = f64_points(&metrics_exporter.get_finished_metrics().unwrap());
    assert_eq!(points["temperature"], (None, 1.5, route.clone()));
    assert_eq!(points["requests"], (Some(true), 3.0, route.clone()));
    assert_eq!(points["in-flight"], (Some(false), -2.0, route));

    plugin.stop().await.unwrap();
    plugin.stop().await.unwrap();
    assert!(plugin.tracer_provider.read().await.is_none());
    assert!(plugin.logger_provider.read().await.is_none());
    assert!(plugin.meter_provider.read().await.is_none());
}

#[tokio::test]
async fn exported_records_carry_typed_values() {
    let spans = InMemorySpanExporter::default();
    let logs = InMemoryLogExporter::default();
    let plugin = plugin_tracing_to(spans.clone()).await;
    *plugin.logger_provider.write().await = Some(
        SdkLoggerProvider::builder()
            .with_simple_exporter(logs.clone())
            .build(),
    );
    let mut shared = context(Some(plugin));
    let mut ctx = extract_active_ctx(&mut shared);

    let typed = || {
        vec![types::KeyValue {
            key: "status".into(),
            value: "200".into(),
        }]
    };
    let mut span = span();
    span.attributes = typed();
    span.events[0].attributes = typed();
    span.links[0].attributes = typed();
    t::Host::on_end(&mut ctx, span).await.unwrap();

    let mut log = record(Some(9));
    log.body = Some(r#"{"status":200}"#.into());
    log.attributes = Some(typed());
    log.resource = Some(types::Resource {
        attributes: typed(),
        schema_url: None,
    });
    l::Host::on_emit(&mut ctx, log).await.unwrap();

    let expected = vec![KeyValue::new("status", 200_i64)];
    let exported = spans.get_finished_spans().unwrap();
    assert_eq!(exported[0].attributes, expected);
    assert_eq!(exported[0].events.events[0].attributes, expected);
    assert_eq!(exported[0].links.links[0].attributes, expected);

    let emitted = logs.get_emitted_logs().unwrap();
    assert_eq!(
        emitted[0].record.body(),
        Some(&AnyValue::Map(Box::new(std::collections::HashMap::from([
            ("status".into(), AnyValue::Int(200))
        ]))))
    );
    assert!(
        emitted[0]
            .record
            .attributes_iter()
            .any(|(key, value)| key.as_str() == "status" && *value == AnyValue::Int(200))
    );
    assert!(
        emitted[0]
            .record
            .attributes_iter()
            .any(|(key, value)| key.as_str() == "resource.status" && *value == AnyValue::Int(200))
    );
}

#[tokio::test]
async fn stop_drains_batched_spans() {
    let names = SpanNames::default();
    let plugin = Arc::new(WasiOtel::default());
    *plugin.tracer_provider.write().await = Some(
        SdkTracerProvider::builder()
            .with_id_generator(GuestIdGenerator::default())
            .with_batch_exporter(names.clone())
            .build(),
    );
    let mut shared = context(Some(plugin.clone()));
    let mut ctx = extract_active_ctx(&mut shared);
    t::Host::on_end(&mut ctx, span()).await.unwrap();
    plugin.stop().await.unwrap();
    assert_eq!(*names.0.lock().unwrap(), ["request"]);
}

/// Exports what `plugin` has recorded, as its scheduled flush would.
async fn flush(plugin: &WasiOtel) {
    let provider = plugin.meter_provider.read().await.clone().unwrap();
    plugin.flush_metrics(provider).await.unwrap();
}

#[tokio::test]
async fn a_failed_flush_is_reported_to_the_host() {
    let plugin = WasiOtel::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(InMemoryMetricExporter::default()).build())
        .build();
    provider.shutdown().unwrap();
    let error = plugin.flush_metrics(provider).await.unwrap_err();
    assert!(
        error.to_string().starts_with("the exporter failed"),
        "{error}"
    );
}

/// An exporter whose transport, like OTLP's, only progresses while the runtime
/// it was built on does. Each export adds a permit to `started`, then waits for
/// one from `release`, and fails if `failing` is set by then.
#[derive(Clone, Debug)]
struct RuntimeBoundExporter {
    runtime: tokio::runtime::Handle,
    started: Arc<Semaphore>,
    release: Arc<Semaphore>,
    failing: Arc<AtomicBool>,
}

impl RuntimeBoundExporter {
    async fn send(&self) -> OTelSdkResult {
        let (started, release) = (self.started.clone(), self.release.clone());
        let sent = self.runtime.spawn(async move {
            started.add_permits(1);
            release.acquire().await.unwrap().forget();
        });
        sent.await
            .map_err(|error| OTelSdkError::InternalFailure(error.to_string()))?;
        if self.failing.load(Ordering::SeqCst) {
            return Err(OTelSdkError::InternalFailure("rejected".into()));
        }
        Ok(())
    }
}

impl SpanExporter for RuntimeBoundExporter {
    async fn export(&self, _batch: Vec<SpanData>) -> OTelSdkResult {
        self.send().await
    }
}

impl LogExporter for RuntimeBoundExporter {
    async fn export(&self, _batch: LogBatch<'_>) -> OTelSdkResult {
        self.send().await
    }
}

impl PushMetricExporter for RuntimeBoundExporter {
    async fn export(&self, _metrics: &ResourceMetrics) -> OTelSdkResult {
        self.send().await
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

/// A plugin exporting metrics through the current runtime.
async fn runtime_bound_plugin() -> (Arc<WasiOtel>, RuntimeBoundExporter) {
    let exporter = RuntimeBoundExporter {
        runtime: tokio::runtime::Handle::current(),
        started: Arc::new(Semaphore::new(0)),
        release: Arc::new(Semaphore::new(0)),
        failing: Arc::default(),
    };
    let plugin = Arc::new(WasiOtel::default());
    *plugin.meter_provider.write().await = Some(
        SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build(),
    );
    (plugin, exporter)
}

/// Runs `test` on a runtime with a single worker. The watchdog is outside that
/// runtime, because a blocked worker can keep Tokio's timers from firing.
fn on_one_worker(test: impl Future<Output = ()> + Send + 'static) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let test = runtime.spawn(async move {
        test.await;
        done.send(()).unwrap();
    });

    let outcome = finished.recv_timeout(Duration::from_secs(20));
    if outcome == Err(std::sync::mpsc::RecvTimeoutError::Disconnected) {
        let panic = runtime.block_on(test).unwrap_err().into_panic();
        runtime.shutdown_background();
        std::panic::resume_unwind(panic);
    }
    // Dropping the runtime would wait forever for a blocked worker.
    runtime.shutdown_background();
    outcome.expect("the runtime deadlocked");
}

/// `plugin`, flushing `interval` after an export and waiting at most `budget`.
fn flushing_after(plugin: Arc<WasiOtel>, interval: Duration, budget: Duration) -> Arc<WasiOtel> {
    let mut plugin = Arc::into_inner(plugin).unwrap();
    plugin.flush_interval = interval;
    plugin.flush_budget = budget;
    Arc::new(plugin)
}

async fn export_metrics(plugin: Arc<WasiOtel>) -> Result<(), String> {
    let mut shared = context(Some(plugin));
    let mut ctx = extract_active_ctx(&mut shared);
    m::Host::export(&mut ctx, metrics()).await.unwrap()
}

#[test]
fn a_metrics_flush_leaves_the_runtime_running() {
    on_one_worker(async {
        let (plugin, exporter) = runtime_bound_plugin().await;
        let plugin = flushing_after(plugin, Duration::ZERO, METRICS_FLUSH_BUDGET);
        export_metrics(plugin.clone()).await.unwrap();

        exporter.started.acquire().await.unwrap().forget();
        tokio::spawn(async {}).await.unwrap();
        assert!(plugin.flushing.try_lock().is_err());
        assert!(plugin.meter_provider.try_write().is_ok());

        exporter.release.add_permits(1);
        drop(plugin.flushing.lock().await);
    });
}

#[test]
fn exports_return_at_once_and_share_one_flush() {
    on_one_worker(async {
        let interval = Duration::from_millis(200);
        let (plugin, exporter) = runtime_bound_plugin().await;
        let plugin = flushing_after(plugin, interval, METRICS_FLUSH_BUDGET);
        // Each export returns while the exporter would block it.
        for _ in 0..3 {
            export_metrics(plugin.clone()).await.unwrap();
        }
        assert_eq!(exporter.started.available_permits(), 0);

        exporter.started.acquire().await.unwrap().forget();
        exporter.release.add_permits(1);
        drop(plugin.flushing.lock().await);
        tokio::time::sleep(interval * 2).await;
        assert_eq!(exporter.started.available_permits(), 0);

        export_metrics(plugin.clone()).await.unwrap();
        exporter.started.acquire().await.unwrap().forget();
        exporter.release.add_permits(1);
    });
}

#[test]
fn stuck_flushes_time_out_without_stacking_up() {
    on_one_worker(async {
        let (plugin, exporter) = runtime_bound_plugin().await;
        let plugin = flushing_after(
            plugin,
            Duration::from_secs(3600),
            Duration::from_millis(200),
        );
        export_metrics(plugin.clone()).await.unwrap();
        let provider = plugin.meter_provider.read().await.clone().unwrap();

        let error = plugin.flush_metrics(provider.clone()).await.unwrap_err();
        assert!(error.to_string().starts_with("timed out"), "{error}");
        let error = plugin.flush_metrics(provider.clone()).await.unwrap_err();
        assert!(error.to_string().contains("still running"), "{error}");

        // Only the first flush reached the exporter. Once it is released, the
        // next flush does too.
        exporter.release.add_permits(10);
        drop(plugin.flushing.lock().await);
        plugin.flush_metrics(provider).await.unwrap();
        assert_eq!(exporter.started.available_permits(), 2);
    });
}

/// A plugin with one signal, holding something its shutdown has to export
/// through the current runtime.
async fn pending_signal(signal: &str) -> (Arc<WasiOtel>, RuntimeBoundExporter) {
    let (plugin, exporter) = runtime_bound_plugin().await;
    if signal == "metrics" {
        use opentelemetry::metrics::MeterProvider as _;
        let provider = plugin.meter_provider.read().await;
        let meter = provider.as_ref().unwrap().meter("test");
        meter.u64_counter("requests").build().add(1, &[]);
        drop(provider);
        return (plugin, exporter);
    }

    *plugin.meter_provider.write().await = None;
    let mut shared = context(Some(plugin.clone()));
    let mut ctx = extract_active_ctx(&mut shared);
    if signal == "traces" {
        *plugin.tracer_provider.write().await = Some(
            SdkTracerProvider::builder()
                .with_id_generator(GuestIdGenerator::default())
                .with_batch_exporter(exporter.clone())
                .build(),
        );
        t::Host::on_end(&mut ctx, span()).await.unwrap();
    } else {
        *plugin.logger_provider.write().await = Some(
            SdkLoggerProvider::builder()
                .with_batch_exporter(exporter.clone())
                .build(),
        );
        l::Host::on_emit(&mut ctx, record(Some(9))).await.unwrap();
    }
    (plugin, exporter)
}

#[test]
fn stopping_leaves_the_runtime_running() {
    on_one_worker(async {
        for signal in ["traces", "logs", "metrics"] {
            let (plugin, exporter) = pending_signal(signal).await;
            let stop = tokio::spawn(async move { plugin.stop().await.unwrap() });
            exporter.started.acquire().await.unwrap().forget();
            assert!(!stop.is_finished(), "{signal}");

            exporter.release.add_permits(1);
            stop.await.unwrap();
        }
    });
}

#[test]
fn shutdown_gives_up_on_a_stuck_exporter() {
    on_one_worker(async {
        let (plugin, _exporter) = pending_signal("traces").await;
        let started = std::time::Instant::now();
        plugin.shut_down_providers(Duration::from_millis(100)).await;
        // Well short of the SDK's own timeouts.
        assert!(started.elapsed() < Duration::from_secs(4));
    });
}

#[tokio::test]
async fn root_spans_have_no_parent_and_unsampled_spans_are_dropped() {
    let spans = InMemorySpanExporter::default();
    let plugin = plugin_tracing_to(spans.clone()).await;
    let mut shared = context(Some(plugin));
    let mut ctx = extract_active_ctx(&mut shared);

    let mut root = span();
    root.parent_span_id = "0000000000000000".into();
    t::Host::on_end(&mut ctx, root).await.unwrap();
    let exported = spans.get_finished_spans().unwrap();
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].parent_span_id, SpanId::INVALID);
    assert_eq!(
        exported[0].span_context.span_id().to_string(),
        span_context().span_id
    );

    spans.reset();
    let mut unsampled = span();
    unsampled.span_context.trace_flags = WitTraceFlags::empty();
    t::Host::on_end(&mut ctx, unsampled).await.unwrap();
    assert!(spans.get_finished_spans().unwrap().is_empty());
}

#[tokio::test]
async fn outer_context_preserves_the_callers_trace_identity() {
    use opentelemetry::trace::TraceContextExt;
    let mut shared = context(None);
    let mut ctx = extract_active_ctx(&mut shared);
    let mut expected = span_context();
    expected.is_remote = true;
    expected.trace_state = vec![("vendor".into(), "state".into())];
    let context =
        opentelemetry::Context::new().with_remote_span_context(wit_span_context_to_otel(&expected));
    let _guard = context.attach();
    let actual = t::Host::outer_span_context(&mut ctx).await.unwrap();
    assert_eq!(actual.trace_id, expected.trace_id);
    assert_eq!(actual.span_id, expected.span_id);
    assert_eq!(actual.trace_flags, WitTraceFlags::SAMPLED);
    assert!(actual.is_remote);
    assert_eq!(actual.trace_state, expected.trace_state);
}

fn sums(
    temporality: m::Temporality,
    start_seconds: u64,
    requests: u64,
    in_flight: i64,
) -> m::ResourceMetrics {
    let sum =
        |name: &str, value: m::MetricNumber, is_monotonic: bool, data: fn(m::Sum) -> _| m::Metric {
            name: name.into(),
            description: String::new(),
            unit: String::new(),
            data: data(m::Sum {
                data_points: vec![m::SumDataPoint {
                    attributes: attributes(),
                    value,
                    exemplars: vec![],
                }],
                start_time: Datetime {
                    seconds: start_seconds,
                    nanoseconds: 0,
                },
                time: time(),
                temporality,
                is_monotonic,
            }),
        };
    m::ResourceMetrics {
        resource: types::Resource {
            attributes: vec![],
            schema_url: None,
        },
        scope_metrics: vec![m::ScopeMetrics {
            scope: scope(),
            metrics: vec![
                sum(
                    "requests",
                    m::MetricNumber::U64(requests),
                    true,
                    m::MetricData::U64Sum,
                ),
                sum(
                    "in-flight",
                    m::MetricNumber::S64(in_flight),
                    false,
                    m::MetricData::S64Sum,
                ),
            ],
        }],
    }
}

/// A plugin exporting to the returned in-memory exporter.
async fn metering_plugin() -> (Arc<WasiOtel>, InMemoryMetricExporter) {
    let exporter = InMemoryMetricExporter::default();
    let plugin = Arc::new(WasiOtel::default());
    *plugin.meter_provider.write().await = Some(
        SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build(),
    );
    (plugin, exporter)
}

/// The instruments' `(requests, in-flight)` totals after the latest export.
fn latest_totals(exporter: &InMemoryMetricExporter) -> (f64, f64) {
    let finished = exporter.get_finished_metrics().unwrap();
    let points = f64_points(&finished[finished.len() - 1..]);
    (points["requests"].1, points["in-flight"].1)
}

/// The instruments' totals after each export in `exports`, in order, all from
/// one guest instance.
async fn totals_after(exports: Vec<m::ResourceMetrics>) -> Vec<(f64, f64)> {
    let (plugin, exporter) = metering_plugin().await;
    let mut shared = context(Some(plugin.clone()));
    let mut ctx = extract_active_ctx(&mut shared);
    let mut totals = Vec::new();
    for export in exports {
        m::Host::export(&mut ctx, export).await.unwrap().unwrap();
        flush(&plugin).await;
        totals.push(latest_totals(&exporter));
    }
    totals
}

#[tokio::test]
async fn repeated_cumulative_exports_add_only_their_growth() {
    use m::Temporality::Cumulative;
    let totals = totals_after(vec![
        sums(Cumulative, 1, 3, -2),
        sums(Cumulative, 1, 3, -2),
        sums(Cumulative, 1, 5, -1),
    ])
    .await;
    assert_eq!(totals, [(3.0, -2.0), (3.0, -2.0), (5.0, -1.0)]);
}

#[tokio::test]
async fn instances_sharing_a_start_time_count_separately() {
    use m::Temporality::Cumulative;
    let (plugin, exporter) = metering_plugin().await;
    let mut instances = [context(Some(plugin.clone())), context(Some(plugin.clone()))];
    let mut totals = Vec::new();
    for (instance, requests) in [(0, 3), (1, 2), (0, 4)] {
        let mut ctx = extract_active_ctx(&mut instances[instance]);
        m::Host::export(&mut ctx, sums(Cumulative, 1, requests, 1))
            .await
            .unwrap()
            .unwrap();
        flush(&plugin).await;
        totals.push(latest_totals(&exporter));
    }
    assert_eq!(totals, [(3.0, 1.0), (5.0, 2.0), (6.0, 2.0)]);
}

/// A restarted counter adds its new total; a restarted up-down counter
/// replaces its old level rather than stacking on it.
#[tokio::test]
async fn a_new_start_time_begins_a_new_total() {
    use m::Temporality::Cumulative;
    let totals = totals_after(vec![
        sums(Cumulative, 1, 3, 3),
        sums(Cumulative, 2, 1, 1),
        sums(Cumulative, 2, 2, 2),
    ])
    .await;
    assert_eq!(totals, [(3.0, 3.0), (4.0, 1.0), (5.0, 2.0)]);
}

#[tokio::test]
async fn a_monotonic_total_that_falls_restarted_from_zero() {
    use m::Temporality::Cumulative;
    let totals = totals_after(vec![sums(Cumulative, 1, 5, 0), sums(Cumulative, 1, 2, 0)]).await;
    assert_eq!(totals, [(5.0, 0.0), (7.0, 0.0)]);
}

#[tokio::test]
async fn delta_exports_add_every_value() {
    let totals = totals_after(vec![
        sums(m::Temporality::Delta, 1, 3, -2),
        sums(m::Temporality::Delta, 1, 3, -2),
    ])
    .await;
    assert_eq!(totals, [(3.0, -2.0), (6.0, -4.0)]);
}

#[tokio::test]
async fn low_memory_counters_are_deltas_and_up_down_counters_are_totals() {
    let totals = totals_after(vec![
        sums(m::Temporality::LowMemory, 1, 3, -2),
        sums(m::Temporality::LowMemory, 1, 3, -1),
    ])
    .await;
    assert_eq!(totals, [(3.0, -2.0), (6.0, -1.0)]);
}

#[test]
fn encodings_of_one_attribute_value_share_a_total() {
    let counter = |encoded: &str, value| convert::CounterValue {
        scope: "scope".into(),
        name: "requests".into(),
        value,
        is_monotonic: true,
        attributes: vec![
            value::AttributeDecoder::default()
                .attribute("ratio", encoded)
                .unwrap(),
        ],
        series_start: Some((1, 0)),
    };
    let mut totals = CumulativeTotals::default();
    assert_eq!(totals.increment(&counter("1.0", 2.0)), Some(2.0));
    assert_eq!(totals.increment(&counter("1.00", 5.0)), Some(3.0));
    assert_eq!(totals.increment(&counter(r#""1.0""#, 5.0)), Some(5.0));
}

#[tokio::test]
async fn metric_attributes_are_exported_with_their_types() {
    let (plugin, exporter) = metering_plugin().await;
    let mut shared = context(Some(plugin.clone()));
    let mut ctx = extract_active_ctx(&mut shared);

    let mut export = metrics();
    for metric in &mut export.scope_metrics[0].metrics {
        let attributes = match &mut metric.data {
            m::MetricData::F64Gauge(gauge) => &mut gauge.data_points[0].attributes,
            m::MetricData::U64Sum(sum) | m::MetricData::S64Sum(sum) => {
                &mut sum.data_points[0].attributes
            }
            _ => panic!("unexpected metric data"),
        };
        attributes[0].value = "200".into();
    }
    m::Host::export(&mut ctx, export).await.unwrap().unwrap();
    flush(&plugin).await;

    let points = f64_points(&exporter.get_finished_metrics().unwrap());
    let expected = vec![KeyValue::new("route", 200_i64)];
    for name in ["temperature", "requests", "in-flight"] {
        assert_eq!(points[name].2, expected, "{name}");
    }
}

#[test]
fn an_instance_stops_tracking_new_series_at_the_limit() {
    let counter = |name: String, value| convert::CounterValue {
        scope: "scope".into(),
        name,
        value,
        is_monotonic: true,
        attributes: vec![],
        series_start: Some((1, 0)),
    };
    let mut totals = CumulativeTotals::default();
    for index in 0..MAX_CUMULATIVE_SERIES {
        assert_eq!(
            totals.increment(&counter(format!("m{index}"), 1.0)),
            Some(1.0)
        );
    }
    assert_eq!(totals.increment(&counter("late".into(), 1.0)), None);
    assert_eq!(totals.increment(&counter("late".into(), 2.0)), None);
    assert_eq!(totals.increment(&counter("m0".into(), 3.0)), Some(2.0));
}

#[test]
fn an_instance_stops_tracking_new_series_past_the_byte_limit() {
    let counter = |name: String, value| convert::CounterValue {
        scope: String::new(),
        name,
        value,
        is_monotonic: true,
        attributes: vec![],
        series_start: Some((1, 0)),
    };
    let mut totals = CumulativeTotals::default();
    let big = |tag: char| tag.to_string().repeat(MAX_CUMULATIVE_BYTES / 2);
    assert_eq!(totals.increment(&counter(big('a'), 1.0)), Some(1.0));
    assert_eq!(totals.increment(&counter(big('b'), 1.0)), Some(1.0));
    assert_eq!(totals.increment(&counter(big('c'), 1.0)), None);
    assert_eq!(totals.increment(&counter(big('a'), 4.0)), Some(3.0));
}

#[test]
fn non_finite_values_are_dropped_and_leave_the_total_intact() {
    let counter = |value| convert::CounterValue {
        scope: "scope".into(),
        name: "requests".into(),
        value,
        is_monotonic: true,
        attributes: vec![],
        series_start: Some((1, 0)),
    };
    let mut totals = CumulativeTotals::default();
    assert_eq!(totals.increment(&counter(2.0)), Some(2.0));
    assert_eq!(totals.increment(&counter(f64::NAN)), None);
    assert_eq!(totals.increment(&counter(f64::INFINITY)), None);
    assert_eq!(totals.increment(&counter(5.0)), Some(3.0));
}

#[tokio::test]
async fn spans_keep_what_their_limits_allow_and_count_the_rest() {
    let spans = InMemorySpanExporter::default();
    let plugin = plugin_tracing_to(spans.clone()).await;
    let limits = plugin.span_limits;
    let mut shared = context(Some(plugin));
    let mut ctx = extract_active_ctx(&mut shared);

    let numbered = |count: u32| {
        (0..count)
            .map(|index| types::KeyValue {
                key: format!("k{index}"),
                value: index.to_string(),
            })
            .collect::<Vec<_>>()
    };
    let mut span = span();
    span.attributes = numbered(limits.max_attributes_per_span + 2);
    let event = t::Event {
        name: "ready".into(),
        time: time(),
        attributes: numbered(limits.max_attributes_per_event + 1),
    };
    span.events = vec![event; limits.max_events_per_span as usize + 3];
    let mut link = span.links[0].clone();
    link.attributes = numbered(limits.max_attributes_per_link + 1);
    let mut invalid = link.clone();
    invalid.span_context.span_id = "0000000000000000".into();
    span.links = vec![link; limits.max_links_per_span as usize + 4];
    // The SDK discards a link to an invalid span context without counting it.
    span.links.insert(0, invalid);
    t::Host::on_end(&mut ctx, span).await.unwrap();

    let exported = &spans.get_finished_spans().unwrap()[0];
    assert_eq!(
        exported.attributes,
        numbered_values(limits.max_attributes_per_span)
    );
    assert_eq!(exported.dropped_attributes_count, 2);

    assert_eq!(
        exported.events.events.len(),
        limits.max_events_per_span as usize
    );
    assert_eq!(exported.events.dropped_count, 3);
    let event = &exported.events.events[0];
    assert_eq!(
        event.attributes,
        numbered_values(limits.max_attributes_per_event)
    );
    assert_eq!(event.dropped_attributes_count, 1);

    assert_eq!(
        exported.links.links.len(),
        limits.max_links_per_span as usize
    );
    assert_eq!(exported.links.dropped_count, 4);
    let link = &exported.links.links[0];
    assert_eq!(link.span_context.span_id().to_string(), LINK_SPAN_ID);
    assert_eq!(
        link.attributes,
        numbered_values(limits.max_attributes_per_link)
    );
    assert_eq!(link.dropped_attributes_count, 1);
}

#[tokio::test]
async fn a_spans_text_shares_one_budget_led_by_its_name_and_status() {
    let spans = InMemorySpanExporter::default();
    let plugin = plugin_tracing_to(spans.clone()).await;
    let mut shared = context(Some(plugin));
    let mut ctx = extract_active_ctx(&mut shared);

    let huge = "x".repeat(1 << 20);
    let mut span = span();
    span.name = huge.clone();
    span.status = t::Status::Error(huge.clone());
    span.events[0].name = huge.clone();
    span.attributes[0].value = format!("\"{huge}\"");
    t::Host::on_end(&mut ctx, span).await.unwrap();

    let exported = &spans.get_finished_spans().unwrap()[0];
    let name = exported.name.len();
    assert!(0 < name && name < huge.len(), "{name}");
    let Status::Error { description } = &exported.status else {
        panic!("{:?}", exported.status);
    };
    // The name took the whole budget, leaving nothing for the rest.
    assert!(description.is_empty());
    assert!(exported.events.events[0].name.is_empty());
    assert!(exported.attributes.is_empty());
}

/// The first `count` of the attributes `k0 = 0`, `k1 = 1`, ...
fn numbered_values(count: u32) -> Vec<KeyValue> {
    (0..count)
        .map(|index| KeyValue::new(format!("k{index}"), i64::from(index)))
        .collect()
}

#[tokio::test]
async fn a_workload_records_no_more_series_than_its_limit() {
    let (plugin, exporter) = metering_plugin().await;
    let mut shared = context(Some(plugin.clone()));
    let mut ctx = extract_active_ctx(&mut shared);

    let mut export = metrics();
    let template = export.scope_metrics[0].metrics[0].clone();
    export.scope_metrics[0].metrics = (0..=series::MAX_WORKLOAD_SERIES)
        .map(|index| m::Metric {
            name: format!("gauge{index}"),
            ..template.clone()
        })
        .collect();
    m::Host::export(&mut ctx, export).await.unwrap().unwrap();
    flush(&plugin).await;

    let points = f64_points(&exporter.get_finished_metrics().unwrap());
    assert_eq!(points.len(), series::MAX_WORKLOAD_SERIES);
    assert!(!points.contains_key(&format!("gauge{}", series::MAX_WORKLOAD_SERIES)));
}

/// Keeps the resource its provider hands it.
#[derive(Clone, Debug, Default)]
struct SpanResource(Arc<Mutex<Option<Resource>>>);

impl SpanExporter for SpanResource {
    async fn export(&self, _: Vec<SpanData>) -> OTelSdkResult {
        Ok(())
    }

    fn set_resource(&mut self, resource: &Resource) {
        *self.0.lock().unwrap() = Some(resource.clone());
    }
}

/// The resource each signal exports, in the order traces, logs, metrics, with
/// the environment set to `vars`.
fn exported_resources(plugin: Arc<WasiOtel>, vars: [(&str, Option<&str>); 2]) -> [Resource; 3] {
    let spans = SpanResource::default();
    let logs = InMemoryLogExporter::default();
    let metrics_exporter = InMemoryMetricExporter::default();
    let runtime = tokio::runtime::Runtime::new().unwrap();

    crate::env_guard::with_vars(vars, || {
        runtime.block_on(async {
            *plugin.tracer_provider.write().await =
                Some(plugin.build_tracer_provider(spans.clone()));
            *plugin.logger_provider.write().await =
                Some(plugin.build_logger_provider(logs.clone()));
            *plugin.meter_provider.write().await =
                Some(plugin.build_meter_provider(metrics_exporter.clone()));
        })
    });

    runtime.block_on(async {
        let mut shared = context(Some(plugin.clone()));
        let mut ctx = extract_active_ctx(&mut shared);
        let mut log = record(Some(9));
        log.resource = Some(types::Resource {
            attributes: vec![
                types::KeyValue {
                    key: "service.name".into(),
                    value: r#""impostor""#.into(),
                },
                types::KeyValue {
                    key: "region".into(),
                    value: r#""eu""#.into(),
                },
            ],
            schema_url: None,
        });
        log.attributes = Some(vec![types::KeyValue {
            key: "resource.service.name".into(),
            value: r#""impostor""#.into(),
        }]);
        l::Host::on_emit(&mut ctx, log).await.unwrap();
        m::Host::export(&mut ctx, metrics()).await.unwrap().unwrap();
        flush(&plugin).await;
    });
    let tracer = runtime.block_on(plugin.tracer_provider.read()).clone();
    tracer.unwrap().force_flush().unwrap();
    let logger = runtime.block_on(plugin.logger_provider.read()).clone();
    logger.unwrap().force_flush().unwrap();

    let emitted = logs.get_emitted_logs().unwrap();
    let service_name = emitted[0]
        .resource
        .get(&"service.name".into())
        .unwrap()
        .to_string();
    let attributes = emitted[0]
        .record
        .attributes_iter()
        .filter(|(key, _)| key.as_str().starts_with("resource."))
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        attributes,
        [
            (
                "resource.service.name".to_string(),
                AnyValue::String(service_name.into())
            ),
            ("resource.region".to_string(), AnyValue::String("eu".into())),
        ]
    );

    let span_resource = spans.0.lock().unwrap().clone().unwrap();
    let log_resource = emitted[0].resource.clone().into_owned();
    let metric_resource = metrics_exporter.get_finished_metrics().unwrap()[0]
        .resource()
        .clone();
    runtime.block_on(plugin.stop()).unwrap();

    [span_resource, log_resource, metric_resource]
}

#[test]
fn every_signal_carries_the_environments_resource() {
    let configured = || {
        Arc::new(WasiOtel {
            config: WasiOtelConfig::builder().service_name("configured").build(),
            ..Default::default()
        })
    };
    let unconfigured = || Arc::new(WasiOtel::default());

    for (plugin, service_name, attributes, expected) in [
        (unconfigured(), None, "example.app.id=123", "wasi-otel"),
        (
            unconfigured(),
            Some("from-env"),
            "example.app.id=123",
            "from-env",
        ),
        (
            unconfigured(),
            None,
            "example.app.id=123,service.name=from-attributes",
            "from-attributes",
        ),
        // The SDK reads the attributes after `OTEL_SERVICE_NAME`, as for the
        // host's own resource.
        (
            unconfigured(),
            Some("from-env"),
            "example.app.id=123,service.name=from-attributes",
            "from-attributes",
        ),
        (
            configured(),
            Some("from-env"),
            "example.app.id=123,service.name=from-attributes",
            "configured",
        ),
    ] {
        let resources = exported_resources(
            plugin,
            [
                ("OTEL_SERVICE_NAME", service_name),
                ("OTEL_RESOURCE_ATTRIBUTES", Some(attributes)),
            ],
        );
        for resource in resources {
            let get = |key: &'static str| resource.get(&key.into()).map(|value| value.to_string());
            assert_eq!(get("service.name").as_deref(), Some(expected));
            assert_eq!(get("example.app.id").as_deref(), Some("123"));
        }
    }
}
