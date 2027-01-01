//! Optional OpenTelemetry export of query timings.
//!
//! Compiled only with the `otel` feature and, even then, inert until
//! `JABAR_OTEL_ENABLED=1`. Standard `OTEL_*` variables never turn it on.
//! `OTEL_SDK_DISABLED=true` is always a kill switch; the exporter variables
//! are read only with `JABAR_OTEL_TARGET=otel-env` (see [`config`]).
//!
//! What may leave the process is fixed by [`attributes`]: an operation name, an
//! outcome, a freshness flag, a result count and a duration, all drawn from
//! enums in this crate. No path, symbol, query text or error message is ever
//! attached. The exporter status reported to clients carries only counters and
//! a bounded error category — never a URL, host or header.

use serde::Serialize;

#[cfg(feature = "otel")]
mod attributes;
#[cfg(feature = "otel")]
pub mod config;
#[cfg(feature = "otel")]
mod exporter;
#[cfg(feature = "otel")]
mod pipeline;

#[cfg(feature = "otel")]
pub use pipeline::Pipeline;

/// Why export is off, or `None` in [`Status::reason`] when it is on.
///
/// The string forms are stable; they are the only configuration diagnostics
/// ever reported, so they must never embed the rejected input.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    FeatureNotCompiled,
    Disabled,
    SdkDisabled,
    InvalidEnabled,
    InvalidEndpoint,
    InvalidTraceRatio,
    InvalidSignals,
    InvalidEnvironment,
    InvalidCaFile,
    InvalidHeadersFile,
    UnsupportedTarget,
    WorkspacesProfileUnavailable,
    /// `otel-env` found no `OTEL_EXPORTER_OTLP_*ENDPOINT` for a signal.
    OtelEnvEndpointMissing,
    /// `otel-env` combined with `JABAR_OTEL_ENDPOINT`, `JABAR_OTEL_HEADERS_FILE`,
    /// or a CA set both ways.
    OtelEnvConflict,
    UnsupportedProtocol,
    UnsupportedCompression,
    UnsupportedClientCertificate,
    InvalidTimeout,
    InvalidSampler,
    /// `OTEL_EXPORTER_OTLP_*HEADERS` could not be parsed or validated.
    InvalidHeaders,
    /// The SDK could not be built. Should not happen with a valid config.
    ExporterUnavailable,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::FeatureNotCompiled => "feature_not_compiled",
            Reason::Disabled => "disabled",
            Reason::SdkDisabled => "sdk_disabled",
            Reason::InvalidEnabled => "invalid_enabled",
            Reason::InvalidEndpoint => "invalid_endpoint",
            Reason::InvalidTraceRatio => "invalid_trace_ratio",
            Reason::InvalidSignals => "invalid_signals",
            Reason::InvalidEnvironment => "invalid_environment",
            Reason::InvalidCaFile => "invalid_ca_file",
            Reason::InvalidHeadersFile => "invalid_headers_file",
            Reason::UnsupportedTarget => "unsupported_target",
            Reason::WorkspacesProfileUnavailable => "workspaces_profile_unavailable",
            Reason::OtelEnvEndpointMissing => "otel_env_endpoint_missing",
            Reason::OtelEnvConflict => "otel_env_conflict",
            Reason::UnsupportedProtocol => "unsupported_protocol",
            Reason::UnsupportedCompression => "unsupported_compression",
            Reason::UnsupportedClientCertificate => "unsupported_client_certificate",
            Reason::InvalidTimeout => "invalid_timeout",
            Reason::InvalidSampler => "invalid_sampler",
            Reason::InvalidHeaders => "invalid_headers",
            Reason::ExporterUnavailable => "exporter_unavailable",
        }
    }

    /// Whether this reason means the user asked for export and got it wrong,
    /// as opposed to not asking.
    pub fn is_invalid_configuration(self) -> bool {
        !matches!(self, Reason::FeatureNotCompiled | Reason::Disabled | Reason::SdkDisabled)
    }
}

impl Serialize for Reason {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// The `telemetry` object in `jabar/status`.
///
/// Built from atomics and an immutable summary, so it answers during startup,
/// during export failures and with no network, without taking a lock.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub compiled: bool,
    /// `JABAR_OTEL_ENABLED` asked for export.
    pub enabled: bool,
    /// Export is actually running.
    pub export_enabled: bool,
    pub configuration_valid: bool,
    pub reason: Option<Reason>,
    /// `otlp` or `otel-env`.
    pub target: Option<&'static str>,
    /// With `otel-env`: per signal, whether its URL came from the
    /// signal-specific variable or the generic one. Never the URL itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_source: Option<EndpointSource>,
    /// Whether any extra request headers are configured. Never their values.
    pub headers_configured: bool,
    pub protocol: Option<&'static str>,
    pub environment: Option<&'static str>,
    pub metrics_enabled: bool,
    pub traces_enabled: bool,
    pub trace_ratio: Option<f64>,
    pub exporter: ExporterStatus,
}

/// `signal` or `generic` for each enabled signal.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EndpointSource {
    pub traces: Option<&'static str>,
    pub metrics: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExporterStatus {
    /// `disabled`, `starting` (no attempt has succeeded yet), `healthy`,
    /// `backoff` (failing; requests are skipped until the cooldown ends) or
    /// `stopped`.
    pub state: &'static str,
    /// Export requests the collector accepted.
    pub exported: u64,
    /// Spans refused because the queue was full, plus export requests skipped
    /// during backoff or after the shutdown deadline.
    pub dropped: u64,
    /// Export requests that were attempted and failed.
    pub failed: u64,
    /// One of `connection_refused`, `timeout`, `tls_error`, `http_429`,
    /// `http_4xx`, `http_5xx`, `invalid_response`, `queue_full`,
    /// `shutdown_timeout`.
    pub last_error: Option<&'static str>,
    /// Unix seconds of `last_error`.
    pub last_error_at: Option<u64>,
}

impl Status {
    /// Export is off for `reason`.
    pub fn off(reason: Reason) -> Status {
        Status {
            compiled: cfg!(feature = "otel"),
            enabled: reason.is_invalid_configuration(),
            export_enabled: false,
            configuration_valid: !reason.is_invalid_configuration(),
            reason: Some(reason),
            target: None,
            endpoint_source: None,
            headers_configured: false,
            protocol: None,
            environment: None,
            metrics_enabled: false,
            traces_enabled: false,
            trace_ratio: None,
            exporter: ExporterStatus {
                state: "disabled",
                exported: 0,
                dropped: 0,
                failed: 0,
                last_error: None,
                last_error_at: None,
            },
        }
    }
}

#[cfg(feature = "otel")]
static GLOBAL: std::sync::OnceLock<Result<Pipeline, Reason>> = std::sync::OnceLock::new();

/// Starts export for this process from its environment, at most once.
///
/// Call from the two long-lived processes only: `jabar --stdio` and the
/// daemon. Never fails: a bad configuration leaves export off and says why in
/// [`status`].
pub fn init_from_env() -> Status {
    #[cfg(feature = "otel")]
    {
        let result = GLOBAL.get_or_init(|| {
            let config = config::parse(|key| std::env::var(key).ok())?;
            Pipeline::start(config)
        });
        match result {
            Ok(pipeline) => pipeline.status(),
            Err(reason) => Status::off(*reason),
        }
    }
    #[cfg(not(feature = "otel"))]
    status()
}

/// Whether export is running in this process.
pub fn is_active() -> bool {
    #[cfg(feature = "otel")]
    return matches!(GLOBAL.get(), Some(Ok(_)));
    #[cfg(not(feature = "otel"))]
    false
}

/// The current telemetry status. Lock-free.
pub fn status() -> Status {
    #[cfg(feature = "otel")]
    return match GLOBAL.get() {
        Some(Ok(pipeline)) => pipeline.status(),
        Some(Err(reason)) => Status::off(*reason),
        // Not initialised in this process: a CLI invocation, a worker, or a
        // process that has not reached `init_from_env` yet.
        None => Status::off(Reason::Disabled),
    };
    #[cfg(not(feature = "otel"))]
    Status::off(Reason::FeatureNotCompiled)
}

/// Flushes and stops export, waiting at most two seconds in total. Safe to
/// call more than once and when export never started.
pub fn shutdown() {
    #[cfg(feature = "otel")]
    if let Some(Ok(pipeline)) = GLOBAL.get() {
        pipeline.shutdown();
    }
}

/// Records one completed operation. A no-op unless export is running.
#[inline]
pub(crate) fn record(record: &crate::QueryRecord) {
    #[cfg(feature = "otel")]
    if let Some(Ok(pipeline)) = GLOBAL.get() {
        pipeline.record(record);
    }
    #[cfg(not(feature = "otel"))]
    let _ = record;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_status_never_claims_a_healthy_exporter() {
        let status = Status::off(Reason::Disabled);
        assert!(!status.export_enabled);
        assert!(status.configuration_valid);
        assert_eq!(status.exporter.state, "disabled");
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["reason"], "disabled");
        assert_eq!(json["exporter"]["lastError"], serde_json::Value::Null);
    }

    #[test]
    fn invalid_configuration_is_reported_as_enabled_but_invalid() {
        let status = Status::off(Reason::InvalidEndpoint);
        assert!(status.enabled);
        assert!(!status.configuration_valid);
        assert!(!status.export_enabled);
    }

    #[cfg(not(feature = "otel"))]
    #[test]
    fn without_the_feature_nothing_is_compiled() {
        assert_eq!(status().reason, Some(Reason::FeatureNotCompiled));
        assert!(!status().compiled);
        assert!(!is_active());
    }
}
