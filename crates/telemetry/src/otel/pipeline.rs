//! Wiring: SDK providers around the [`Transport`], and the bounded shutdown.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use opentelemetry::metrics::{Histogram, MeterProvider as _};
use opentelemetry::trace::{
    Span as _, SpanKind, Status as SpanStatus, Tracer as _, TracerProvider as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::{Protocol, RetryPolicy, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracer, SdkTracerProvider, Span, SpanData,
    SpanExporter, SpanLimits, SpanProcessor,
};

use super::config::Config;
use super::exporter::{Diagnostics, ErrorKind, SignalClient, Transport};
use super::{Reason, Status, attributes};
use crate::{Outcome, QueryRecord};

const SPAN_QUEUE: usize = 2048;
const SPAN_BATCH: usize = 256;
const SPAN_DELAY: Duration = Duration::from_secs(5);
const METRIC_INTERVAL: Duration = Duration::from_secs(60);
const SHUTDOWN_BUDGET: Duration = Duration::from_millis(2000);
/// Spans carry at most a handful of static attributes, so 2048 queued spans
/// stay far below the 8 MiB memory budget; the limits make that a bound
/// rather than an observation.
const SPAN_ATTRIBUTES: u32 = 8;
/// A larger encoded batch is refused by the SDK before it reaches the transport.
const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;
const SCOPE: &str = "jabar-lsp";

/// Seconds, following the OpenTelemetry convention for durations.
const DURATION_BUCKETS: [f64; 14] =
    [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0];

/// A running export pipeline. Production code holds one in a process-wide
/// static; tests build their own.
pub struct Pipeline {
    summary: Status,
    diag: Arc<Diagnostics>,
    tracer: Option<SdkTracer>,
    duration: Option<Histogram<f64>>,
    providers: Mutex<Option<(Option<SdkTracerProvider>, Option<SdkMeterProvider>)>>,
}

impl Pipeline {
    /// Builds the providers. Spawns the SDK's worker threads; opens no
    /// connection until the first export.
    pub fn start(config: Config) -> Result<Pipeline, Reason> {
        let diag = Arc::new(Diagnostics::new());
        let transport = Arc::new(Transport::new(&config, diag.clone()));
        let resource = Resource::builder_empty()
            .with_attributes([
                KeyValue::new("service.name", "jabar-lsp"),
                KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
                KeyValue::new("deployment.environment.name", config.environment.as_str()),
            ])
            .build();

        let tracer_provider = if config.traces {
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_http_client(SignalClient {
                    transport: transport.clone(),
                    url: config.endpoint.traces.as_str().into(),
                    headers: Arc::new(config.headers.traces.clone()),
                    timeout: config.timeout.traces,
                })
                .with_endpoint(config.endpoint.traces.clone())
                .with_protocol(Protocol::HttpBinary)
                .with_timeout(config.timeout.traces)
                .with_retry_policy(RetryPolicy::disabled())
                .with_max_request_body_size(MAX_REQUEST_BODY_BYTES)
                .build()
                .map_err(|_| Reason::ExporterUnavailable)?;
            // The gate admits at most SPAN_QUEUE spans that have not reached the
            // exporter, and the SDK's span channel only ever holds a subset of
            // those, so the channel cannot fill. The headroom makes that hold
            // with margin; control messages use a separate channel.
            let pending = Arc::new(AtomicUsize::new(0));
            let batch =
                BatchSpanProcessor::builder(Counted { inner: exporter, pending: pending.clone() })
                    .with_batch_config(
                        BatchConfigBuilder::default()
                            .with_max_queue_size(SPAN_QUEUE + SPAN_BATCH)
                            .with_max_export_batch_size(SPAN_BATCH)
                            .with_scheduled_delay(SPAN_DELAY)
                            .build(),
                    )
                    .build();
            Some(
                SdkTracerProvider::builder()
                    .with_span_processor(Gate { inner: batch, pending, diag: diag.clone() })
                    .with_sampler(Sampler::TraceIdRatioBased(config.trace_ratio))
                    .with_span_limits(SpanLimits {
                        max_events_per_span: 0,
                        max_attributes_per_span: SPAN_ATTRIBUTES,
                        max_links_per_span: 0,
                        max_attributes_per_event: 0,
                        max_attributes_per_link: 0,
                    })
                    .with_resource(resource.clone())
                    .build(),
            )
        } else {
            None
        };

        let meter_provider = if config.metrics {
            let exporter = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_http_client(SignalClient {
                    transport: transport.clone(),
                    url: config.endpoint.metrics.as_str().into(),
                    headers: Arc::new(config.headers.metrics.clone()),
                    timeout: config.timeout.metrics,
                })
                .with_endpoint(config.endpoint.metrics.clone())
                .with_protocol(Protocol::HttpBinary)
                .with_timeout(config.timeout.metrics)
                .with_retry_policy(RetryPolicy::disabled())
                .with_max_request_body_size(MAX_REQUEST_BODY_BYTES)
                .with_temporality(Temporality::Cumulative)
                .build()
                .map_err(|_| Reason::ExporterUnavailable)?;
            let reader = PeriodicReader::builder(exporter).with_interval(METRIC_INTERVAL).build();
            Some(SdkMeterProvider::builder().with_reader(reader).with_resource(resource).build())
        } else {
            None
        };

        let tracer = tracer_provider.as_ref().map(|p| p.tracer(SCOPE));
        let duration = meter_provider.as_ref().map(|p| {
            p.meter(SCOPE)
                .f64_histogram("jabar.query.duration")
                .with_unit("s")
                .with_description("Duration of navigation and indexing operations.")
                .with_boundaries(DURATION_BUCKETS.to_vec())
                .build()
        });
        let summary = Status {
            compiled: true,
            enabled: true,
            export_enabled: true,
            configuration_valid: true,
            reason: None,
            target: Some(config.target.as_str()),
            endpoint_source: config.endpoint.source,
            headers_configured: (config.traces && !config.headers.traces.0.is_empty())
                || (config.metrics && !config.headers.metrics.0.is_empty()),
            protocol: Some("http/protobuf"),
            environment: Some(config.environment.as_str()),
            metrics_enabled: config.metrics,
            traces_enabled: config.traces,
            trace_ratio: config.traces.then_some(config.trace_ratio),
            exporter: diag.status(),
        };
        Ok(Pipeline {
            summary,
            diag,
            tracer,
            duration,
            providers: Mutex::new(Some((tracer_provider, meter_provider))),
        })
    }

    pub fn status(&self) -> Status {
        Status { exporter: self.diag.status(), ..self.summary.clone() }
    }

    /// Records one operation as a histogram sample and, if sampled, a span.
    /// Never blocks on the network; a full span queue drops the span.
    /// Ignored once shutdown has begun.
    pub fn record(&self, record: &QueryRecord) {
        if self.diag.shutting_down() {
            return;
        }
        if let Some(duration) = &self.duration {
            duration.record(record.duration.as_secs_f64(), &attributes::common(record));
        }
        if let Some(tracer) = &self.tracer {
            let end = SystemTime::now();
            let start = end.checked_sub(record.duration).unwrap_or(end);
            // An empty context: a span never joins a trace inherited from the
            // environment or from a client.
            let mut span = tracer
                .span_builder(attributes::operation(record.op))
                .with_kind(SpanKind::Internal)
                .with_start_time(start)
                .with_attributes(attributes::span(record))
                .start_with_context(tracer, &Context::new());
            if matches!(record.outcome, Outcome::Failed { .. }) {
                span.set_status(SpanStatus::error(""));
            }
            span.end_with_timestamp(end);
        }
    }

    /// Flushes and stops both providers within two seconds, never longer.
    ///
    /// The SDK's own shutdown waits are longer than that, so it runs on a
    /// separate thread that is abandoned at the deadline; the transport
    /// refuses to start requests after it, so the thread finishes shortly
    /// after even then. Idempotent: a concurrent second caller (a signal
    /// arriving during an orderly exit) waits for the first to finish, so the
    /// flush is never cut short by the other path.
    pub fn shutdown(&self) {
        let mut providers = self.providers.lock().unwrap_or_else(|e| e.into_inner());
        let Some((tracer, meter)) = providers.take() else {
            return;
        };
        self.diag.begin_shutdown(SHUTDOWN_BUDGET);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let spawned =
            std::thread::Builder::new().name("jabar-otel-shutdown".into()).spawn(move || {
                if let Some(tracer) = tracer {
                    let _ = tracer.shutdown_with_timeout(SHUTDOWN_BUDGET);
                }
                if let Some(meter) = meter {
                    let _ = meter.shutdown_with_timeout(SHUTDOWN_BUDGET);
                }
                let _ = done_tx.send(());
            });
        let finished = spawned.is_ok() && done_rx.recv_timeout(SHUTDOWN_BUDGET).is_ok();
        if !finished {
            self.diag.note_error(ErrorKind::ShutdownTimeout);
        }
        self.diag.stopped();
    }
}

/// Counts spans between the processor and the exporter, so [`Gate`] knows
/// how many are queued.
#[derive(Debug)]
struct Counted<E> {
    inner: E,
    pending: Arc<AtomicUsize>,
}

impl<E: SpanExporter> SpanExporter for Counted<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.pending.fetch_sub(batch.len(), Ordering::Relaxed);
        self.inner.export(batch).await
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

/// Refuses spans once [`SPAN_QUEUE`] are waiting, and counts the refusals;
/// the batch processor would drop them too, but silently.
#[derive(Debug)]
struct Gate {
    inner: BatchSpanProcessor,
    pending: Arc<AtomicUsize>,
    diag: Arc<Diagnostics>,
}

impl SpanProcessor for Gate {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        self.inner.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        if self.pending.fetch_add(1, Ordering::Relaxed) >= SPAN_QUEUE {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            self.diag.note_dropped(1);
            self.diag.note_error(ErrorKind::QueueFull);
            return;
        }
        self.inner.on_end(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

impl Drop for Pipeline {
    /// Bounded like [`Pipeline::shutdown`], so dropping never hangs.
    fn drop(&mut self) {
        self.shutdown();
    }
}
