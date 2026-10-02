//! Process-local diagnostics; logging settings never affect dataset identity.

use std::{io::IsTerminal, time::Instant};

use opentelemetry::{KeyValue, trace::TracerProvider};
use opentelemetry_otlp::{Protocol, WithExportConfig};
use opentelemetry_sdk::{Resource, metrics::SdkMeterProvider, trace::SdkTracerProvider};
use tracing::{Span, level_filters::LevelFilter};
use tracing_opentelemetry::MetricsLayer;
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::{FilterExt, filter_fn},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

const METRICS_TARGET: &str = "uhr_preprocessor::metrics";

/// Own the SDK providers so short-lived commands flush before returning an exit code.
pub struct TelemetryGuard {
    traces: Option<SdkTracerProvider>,
    metrics: Option<SdkMeterProvider>,
}

impl TelemetryGuard {
    pub fn shutdown(self) {
        if let Some(provider) = self.traces
            && let Err(error) = provider.shutdown()
        {
            tracing::warn!(stage = "telemetry", error_code = "TRACE_EXPORT_FAILED", %error,
                "trace exporter shutdown failed");
        }
        if let Some(provider) = self.metrics
            && let Err(error) = provider.shutdown()
        {
            tracing::warn!(stage = "telemetry", error_code = "METRIC_EXPORT_FAILED", %error,
                "metric exporter shutdown failed");
        }
    }
}

fn export_enabled(signal: &str) -> bool {
    if std::env::var("OTEL_SDK_DISABLED").is_ok_and(|value| value.eq_ignore_ascii_case("true"))
        || std::env::var(format!("OTEL_{signal}_EXPORTER"))
            .is_ok_and(|value| value.eq_ignore_ascii_case("none"))
    {
        return false;
    }
    std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || std::env::var_os(format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")).is_some()
}

/// Install the CLI's subscriber. Library users install their own subscriber.
pub fn init() -> (TelemetryGuard, Vec<(&'static str, String)>) {
    let mut warnings = Vec::new();
    let parsed = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .try_from_env();
    let filter = match parsed {
        Ok(filter) => filter,
        Err(error) if std::env::var_os("RUST_LOG").is_some() => {
            warnings.push(("LOG_FILTER_INVALID", error.to_string()));
            EnvFilter::new("info")
        }
        Err(_) => EnvFilter::new("info"),
    };
    let resource = Resource::builder()
        .with_service_name(env!("CARGO_PKG_NAME"))
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build();
    let traces = if export_enabled("TRACES") {
        match opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .build()
        {
            Ok(exporter) => Some(
                SdkTracerProvider::builder()
                    .with_resource(resource.clone())
                    .with_batch_exporter(exporter)
                    .build(),
            ),
            Err(error) => {
                warnings.push(("TRACE_EXPORT_INIT_FAILED", error.to_string()));
                None
            }
        }
    } else {
        None
    };
    let metrics = if export_enabled("METRICS") {
        match opentelemetry_otlp::MetricExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .build()
        {
            Ok(exporter) => Some(
                SdkMeterProvider::builder()
                    .with_resource(resource)
                    .with_periodic_exporter(exporter)
                    .build(),
            ),
            Err(error) => {
                warnings.push(("METRIC_EXPORT_INIT_FAILED", error.to_string()));
                None
            }
        }
    } else {
        None
    };
    let trace_layer = traces.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer(env!("CARGO_PKG_NAME")))
            .with_filter(filter_fn(|metadata| {
                metadata.target().starts_with("uhr_preprocessor")
                    && metadata.target() != METRICS_TARGET
                    && *metadata.level() <= tracing::Level::INFO
            }))
    });
    let metric_layer = metrics
        .as_ref()
        .map(|provider| MetricsLayer::new(provider.clone()));
    let console = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_filter(filter.and(filter_fn(|metadata| metadata.target() != METRICS_TARGET)));
    tracing_subscriber::registry()
        .with(console)
        .with(trace_layer)
        .with(metric_layer)
        .init();
    (TelemetryGuard { traces, metrics }, warnings)
}

/// Tracing events are aggregated and exported by the OpenTelemetry MetricsLayer.
pub(crate) fn work_item(stage: &'static str, outcome: &'static str) {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.work.items" = 1u64,stage,outcome });
    if !matches!(outcome, "accepted" | "planned" | "COMPLETED") {
        tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
            "monotonic_counter.uhr.rejections" = 1u64,stage,reason=outcome });
    }
}

pub(crate) fn gdal_read_error(message: String) -> String {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.gdal.read_errors" = 1u64 });
    message
}

/// Decoded RasterIO payload, including repeat reads and dtype conversion. This
/// is not compressed TIFF or physical device I/O; the SDK aggregates increments.
pub(crate) fn raster_read<T: gdal::raster::GdalType + Copy>(buffer: &gdal::raster::Buffer<T>) {
    let bytes = (buffer.data().len() as u64).saturating_mul(std::mem::size_of::<T>() as u64);
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.raster.decoded_read_bytes" = bytes });
}
pub(crate) fn raster_write<T: gdal::raster::GdalType + Copy>(buffer: &gdal::raster::Buffer<T>) {
    let bytes = (buffer.data().len() as u64).saturating_mul(std::mem::size_of::<T>() as u64);
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.raster.decoded_write_bytes" = bytes });
}

pub fn command_metrics(command: &'static str, outcome: &'static str, duration_seconds: f64) {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.commands" = 1u64,
        "histogram.uhr.command.duration_seconds" = duration_seconds,
        command, outcome });
}

pub(crate) fn pipeline_sample(inflight_bytes: usize, outstanding_chunks: usize) {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "gauge.uhr.pipeline.inflight_bytes" = inflight_bytes as u64,
        "gauge.uhr.pipeline.outstanding_chunks" = outstanding_chunks as u64,
        "histogram.uhr.pipeline.admitted_bytes" = inflight_bytes as u64,
        "histogram.uhr.pipeline.admitted_chunks" = outstanding_chunks as u64 });
    tracing::debug!(inflight_bytes, outstanding_chunks, "pipeline admission");
}

pub(crate) fn pipeline_budget(capacity: usize, budget: usize, row_limit: usize) {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "gauge.uhr.pipeline.capacity_bytes" = capacity as u64,
        "gauge.uhr.pipeline.memory_budget_bytes" = budget as u64,
        "gauge.uhr.manifest.row_limit" = row_limit as u64 });
}

pub(crate) fn pipeline_wait(queue: &'static str, seconds: f64) {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "histogram.uhr.pipeline.wait_seconds" = seconds, queue });
}

pub(crate) fn patch_reused() {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.patch.reused" = 1u64 });
}

pub(crate) fn patch_attempt(outcome: &'static str) {
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "monotonic_counter.uhr.patch.attempts" = 1u64, outcome });
}

pub(crate) fn manifest_sample(
    rows: usize,
    row_bytes: usize,
    arrow_bytes: usize,
    encoder_bytes: usize,
) {
    let buffered_bytes = row_bytes
        .saturating_add(arrow_bytes)
        .saturating_add(encoder_bytes);
    tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
        "gauge.uhr.manifest.buffered_rows" = rows as u64,
        "gauge.uhr.manifest.buffered_bytes" = buffered_bytes as u64,
        "histogram.uhr.manifest.sampled_rows" = rows as u64,
        "histogram.uhr.manifest.sampled_bytes" = buffered_bytes as u64 });
}

/// Run a stage with bounded diagnostics and report failure before its span closes.
pub fn stage<T>(
    name: &'static str,
    error_code: &'static str,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    // Context must survive WARN/ERROR filters; span levels do not emit events.
    let span = tracing::error_span!("stage", stage = name);
    span.in_scope(|| {
        let started = Instant::now();
        tracing::info!("stage started");
        let result = action();
        let elapsed = started.elapsed();
        tracing::event!(target: METRICS_TARGET, tracing::Level::INFO, {
            "monotonic_counter.uhr.stages" = 1u64,
            "histogram.uhr.stage.duration_seconds" = elapsed.as_secs_f64(),
            stage = name, outcome = if result.is_ok() { "success" } else { "error" } });
        let elapsed_ms = elapsed.as_millis() as u64;
        match &result {
            Ok(_) => tracing::info!(elapsed_ms, "stage completed"),
            Err(error) => tracing::error!(error_code, %error, elapsed_ms, "stage failed"),
        }
        result
    })
}

/// Keep scene/patch fields attached to errors returned by a scoped operation.
pub(crate) fn context<T>(
    span: Span,
    error_code: &'static str,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    span.in_scope(|| {
        let result = action();
        if let Err(error) = &result {
            tracing::error!(error_code, %error, "operation failed");
        }
        result
    })
}
