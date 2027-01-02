//! Export configuration, parsed from a caller-supplied lookup so tests never
//! touch the process environment.
//!
//! With the default `otlp` target only `JABAR_OTEL_*` variables and the
//! `OTEL_SDK_DISABLED` kill switch are read. `JABAR_OTEL_TARGET=otel-env`
//! instead takes the destination from the standard `OTEL_EXPORTER_OTLP_*`
//! variables, validated as strictly (see `otel_env`). Errors are
//! [`Reason`]s and never carry the rejected input.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use http::{HeaderName, HeaderValue};

use super::exporter::HTTP_TIMEOUT;
use super::{EndpointSource, Reason};

pub const ENABLED: &str = "JABAR_OTEL_ENABLED";
pub const TARGET: &str = "JABAR_OTEL_TARGET";
pub const ENDPOINT: &str = "JABAR_OTEL_ENDPOINT";
pub const HEADERS_FILE: &str = "JABAR_OTEL_HEADERS_FILE";
pub const CA_FILE: &str = "JABAR_OTEL_CA_FILE";
pub const SIGNALS: &str = "JABAR_OTEL_SIGNALS";
pub const TRACE_RATIO: &str = "JABAR_OTEL_TRACE_RATIO";
pub const ENVIRONMENT: &str = "JABAR_OTEL_ENVIRONMENT";
/// Reserved for routing to a named backend. Not implemented: any value fails
/// closed rather than silently sending somewhere unintended.
pub const DESTINATION: &str = "JABAR_OTEL_DESTINATION";
pub const SDK_DISABLED: &str = "OTEL_SDK_DISABLED";
/// Prefix of the standard exporter variables read by `otel-env`.
const OTLP: &str = "OTEL_EXPORTER_OTLP_";
const SAMPLER: &str = "OTEL_TRACES_SAMPLER";
const SAMPLER_ARG: &str = "OTEL_TRACES_SAMPLER_ARG";

const DEFAULT_ENDPOINT: &str = "http://localhost:4318";
const DEFAULT_TRACE_RATIO: f64 = 0.05;
const MAX_HEADERS_FILE_BYTES: u64 = 16 * 1024;
const MAX_HEADERS: usize = 32;
const MAX_CA_FILE_BYTES: u64 = 1024 * 1024;

/// A validated configuration with its secrets loaded.
pub struct Config {
    pub target: Target,
    pub endpoint: Endpoint,
    pub metrics: bool,
    pub traces: bool,
    pub trace_ratio: f64,
    pub environment: Environment,
    pub headers: PerSignal<Headers>,
    /// Per-request timeout, never above [`HTTP_TIMEOUT`].
    pub timeout: PerSignal<Duration>,
    /// DER certificates replacing the default roots, when a CA file is set.
    pub ca: Option<Vec<Vec<u8>>>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("target", &self.target)
            .field("metrics", &self.metrics)
            .field("traces", &self.traces)
            .field("trace_ratio", &self.trace_ratio)
            .field("environment", &self.environment)
            .field("headers", &self.headers)
            .field("timeout", &self.timeout)
            .field("custom_ca", &self.ca.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// `JABAR_OTEL_*` only; every `OTEL_EXPORTER_*` variable is ignored.
    Otlp,
    /// The destination comes from the standard `OTEL_EXPORTER_OTLP_*`.
    OtelEnv,
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Target::Otlp => "otlp",
            Target::OtelEnv => "otel-env",
        }
    }
}

/// A setting the standard variables may give separately per signal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PerSignal<T> {
    pub traces: T,
    pub metrics: T,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Environment {
    Prod,
    Test,
}

impl Environment {
    pub fn as_str(self) -> &'static str {
        match self {
            Environment::Prod => "prod",
            Environment::Test => "test",
        }
    }
}

/// Per-signal OTLP/HTTP URLs.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub traces: String,
    pub metrics: String,
    /// Every enabled signal's URL is HTTPS, so plain HTTP can be refused.
    pub https: bool,
    pub loopback: bool,
    /// Set by `otel-env` only.
    pub source: Option<EndpointSource>,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The URL may identify internal infrastructure; keep it out of logs.
        f.debug_struct("Endpoint").field("https", &self.https).finish_non_exhaustive()
    }
}

/// Extra request headers, usually credentials. Never printed.
#[derive(Clone, Default)]
pub struct Headers(pub Vec<(HeaderName, HeaderValue)>);

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Headers([redacted; {}])", self.0.len())
    }
}

/// Parses and validates the configuration, loading the headers and CA files.
///
/// `Err` is why export stays off: [`Reason::Disabled`] when it was not asked
/// for, and a specific reason when it was asked for but cannot be honoured.
/// Files are opened only after export is known to be wanted.
pub fn parse(var: impl Fn(&str) -> Option<String>) -> Result<Config, Reason> {
    if var(SDK_DISABLED).is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
        return Err(Reason::SdkDisabled);
    }
    match var(ENABLED).as_deref().map(str::trim) {
        None | Some("" | "0" | "false") => return Err(Reason::Disabled),
        Some("1" | "true") => {}
        Some(_) => return Err(Reason::InvalidEnabled),
    }
    if var(DESTINATION).is_some() {
        return Err(Reason::UnsupportedTarget);
    }
    let target = match var(TARGET).as_deref().map(str::trim) {
        None | Some("otlp") => Target::Otlp,
        Some("otel-env") => Target::OtelEnv,
        // A Workspaces collector profile is not available in this release.
        // Fail closed rather than fall back to a default endpoint.
        Some("sfw") => return Err(Reason::WorkspacesProfileUnavailable),
        Some(_) => return Err(Reason::UnsupportedTarget),
    };
    let (metrics, traces) = match var(SIGNALS).as_deref().map(str::trim) {
        None | Some("metrics,traces" | "traces,metrics") => (true, true),
        Some("metrics") => (true, false),
        Some("traces") => (false, true),
        Some(_) => return Err(Reason::InvalidSignals),
    };
    let trace_ratio = match var(TRACE_RATIO) {
        Some(raw) => parse_ratio(&raw).ok_or(Reason::InvalidTraceRatio)?,
        None if target == Target::OtelEnv => otel_sampler(&var)?.unwrap_or(DEFAULT_TRACE_RATIO),
        None => DEFAULT_TRACE_RATIO,
    };
    let environment = match var(ENVIRONMENT).as_deref().map(str::trim) {
        None | Some("prod") => Environment::Prod,
        Some("test") => Environment::Test,
        Some(_) => return Err(Reason::InvalidEnvironment),
    };
    let (endpoint, headers, timeout, ca) = match target {
        Target::Otlp => {
            let endpoint = parse_endpoint(var(ENDPOINT).as_deref().unwrap_or(DEFAULT_ENDPOINT))
                .ok_or(Reason::InvalidEndpoint)?;
            let headers = match var(HEADERS_FILE) {
                None => Headers::default(),
                Some(path) => {
                    read_headers_file(Path::new(&path)).ok_or(Reason::InvalidHeadersFile)?
                }
            };
            // Credentials never travel in clear text beyond this machine.
            if !headers.0.is_empty() && !endpoint.https && !endpoint.loopback {
                return Err(Reason::InvalidEndpoint);
            }
            let headers = PerSignal { traces: headers.clone(), metrics: headers };
            let timeout = PerSignal { traces: HTTP_TIMEOUT, metrics: HTTP_TIMEOUT };
            (endpoint, headers, timeout, var(CA_FILE))
        }
        Target::OtelEnv => otel_env(&var, traces, metrics)?,
    };
    let ca = match ca {
        None => None,
        Some(path) => Some(read_ca_file(Path::new(&path)).ok_or(Reason::InvalidCaFile)?),
    };
    Ok(Config { target, endpoint, metrics, traces, trace_ratio, environment, headers, timeout, ca })
}

fn parse_ratio(raw: &str) -> Option<f64> {
    raw.trim().parse::<f64>().ok().filter(|r| r.is_finite() && (0.0..=1.0).contains(r))
}

/// The `OTEL_TRACES_SAMPLER` ratio, for `otel-env` without
/// `JABAR_OTEL_TRACE_RATIO`. Spans never have a parent, so the parent-based
/// variant is the same ratio.
fn otel_sampler(var: &impl Fn(&str) -> Option<String>) -> Result<Option<f64>, Reason> {
    let Some(name) = var(SAMPLER) else { return Ok(None) };
    match name.trim() {
        "always_on" => Ok(Some(1.0)),
        "always_off" => Ok(Some(0.0)),
        "traceidratio" | "parentbased_traceidratio" => match var(SAMPLER_ARG) {
            None => Ok(Some(1.0)),
            Some(arg) => parse_ratio(&arg).map(Some).ok_or(Reason::InvalidTraceRatio),
        },
        _ => Err(Reason::InvalidSampler),
    }
}

/// The signal-specific `OTEL_EXPORTER_OTLP_{SIGNAL}_{key}` if set, else the
/// generic `OTEL_EXPORTER_OTLP_{key}`, with which one it was. Blank is unset.
fn otel_var(
    var: &impl Fn(&str) -> Option<String>,
    signal: &str,
    key: &str,
) -> Option<(String, &'static str)> {
    let set = |name: String| var(&name).filter(|v| !v.trim().is_empty());
    set(format!("{OTLP}{signal}_{key}"))
        .map(|v| (v, "signal"))
        .or_else(|| set(format!("{OTLP}{key}")).map(|v| (v, "generic")))
}

type Destination = (Endpoint, PerSignal<Headers>, PerSignal<Duration>, Option<String>);

/// The `otel-env` destination: endpoint, headers, timeout and CA path from
/// the standard variables, refusing anything this exporter cannot honour
/// exactly as asked rather than ignoring it.
fn otel_env(
    var: &impl Fn(&str) -> Option<String>,
    traces: bool,
    metrics: bool,
) -> Result<Destination, Reason> {
    // One destination, never a mix of the two configurations.
    if var(ENDPOINT).is_some() || var(HEADERS_FILE).is_some() {
        return Err(Reason::OtelEnvConflict);
    }
    for signal in ["", "TRACES_", "METRICS_"] {
        for key in ["CLIENT_CERTIFICATE", "CLIENT_KEY"] {
            if var(&format!("{OTLP}{signal}{key}")).is_some() {
                return Err(Reason::UnsupportedClientCertificate);
            }
        }
    }
    let t = traces.then(|| otel_signal(var, "TRACES", "traces")).transpose()?;
    let m = metrics.then(|| otel_signal(var, "METRICS", "metrics")).transpose()?;
    let enabled = || t.iter().chain(m.iter());
    // One trust store serves both signals.
    let mut cas = enabled().map(|s| s.ca.clone());
    let ca = cas.next().flatten();
    if cas.any(|other| other != ca) {
        return Err(Reason::InvalidCaFile);
    }
    let ca = match (ca, var(CA_FILE)) {
        (Some(_), Some(_)) => return Err(Reason::OtelEnvConflict),
        (ca, jabar) => ca.or(jabar),
    };
    let endpoint = Endpoint {
        https: enabled().all(|s| s.https),
        loopback: enabled().all(|s| s.loopback),
        source: Some(EndpointSource {
            traces: t.as_ref().map(|s| s.source),
            metrics: m.as_ref().map(|s| s.source),
        }),
        traces: t.as_ref().map(|s| s.url.clone()).unwrap_or_default(),
        metrics: m.as_ref().map(|s| s.url.clone()).unwrap_or_default(),
    };
    let (t, m) = (t.unwrap_or_default(), m.unwrap_or_default());
    Ok((
        endpoint,
        PerSignal { traces: t.headers, metrics: m.headers },
        PerSignal { traces: t.timeout, metrics: m.timeout },
        ca,
    ))
}

#[derive(Default)]
struct Signal {
    url: String,
    https: bool,
    loopback: bool,
    source: &'static str,
    headers: Headers,
    timeout: Duration,
    ca: Option<String>,
}

/// One signal's settings. `upper` names its variables, `path` its OTLP path
/// under a generic endpoint.
fn otel_signal(
    var: &impl Fn(&str) -> Option<String>,
    upper: &str,
    path: &str,
) -> Result<Signal, Reason> {
    if otel_var(var, upper, "PROTOCOL").is_some_and(|(p, _)| p.trim() != "http/protobuf") {
        return Err(Reason::UnsupportedProtocol);
    }
    // The SDK's gzip support is not compiled in, and the transport sends the
    // body exactly as encoded; refusing beats an uncompressed surprise.
    if otel_var(var, upper, "COMPRESSION").is_some_and(|(c, _)| c.trim() != "none") {
        return Err(Reason::UnsupportedCompression);
    }
    let (raw, source) = otel_var(var, upper, "ENDPOINT").ok_or(Reason::OtelEnvEndpointMissing)?;
    // Per the OpenTelemetry spec a signal-specific URL is used as is; the
    // generic one is a base under which the signal path is appended.
    let signal_path = (source == "generic").then_some(path);
    let (url, https, loopback) =
        parse_url(raw.trim(), signal_path).ok_or(Reason::InvalidEndpoint)?;
    let timeout = match otel_var(var, upper, "TIMEOUT") {
        None => HTTP_TIMEOUT,
        Some((ms, _)) => match ms.trim().parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms).min(HTTP_TIMEOUT),
            _ => return Err(Reason::InvalidTimeout),
        },
    };
    let mut headers = Headers::default();
    for name in [format!("{OTLP}HEADERS"), format!("{OTLP}{upper}_HEADERS")] {
        for (name, value) in parse_otel_headers(&var(&name).unwrap_or_default())? {
            // Signal-specific headers override generic ones of the same name.
            headers.0.retain(|(n, _)| *n != name);
            headers.0.push((name, value));
        }
    }
    if headers.0.len() > MAX_HEADERS {
        return Err(Reason::InvalidHeaders);
    }
    // Credentials never travel in clear text beyond this machine.
    if !headers.0.is_empty() && !https && !loopback {
        return Err(Reason::InvalidEndpoint);
    }
    let ca = otel_var(var, upper, "CERTIFICATE").map(|(p, _)| p);
    Ok(Signal { url, https, loopback, source, headers, timeout, ca })
}

/// `key=value,key=value` with percent-encoded values, as in the OpenTelemetry
/// spec. Empty entries are skipped; anything else malformed fails.
fn parse_otel_headers(raw: &str) -> Result<Vec<(HeaderName, HeaderValue)>, Reason> {
    let mut headers = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (name, value) = entry.split_once('=').ok_or(Reason::InvalidHeaders)?;
        let value = percent_decode(value.trim()).ok_or(Reason::InvalidHeaders)?;
        headers.push(header(name.trim(), &value).ok_or(Reason::InvalidHeaders)?);
        if headers.len() > MAX_HEADERS {
            return Err(Reason::InvalidHeaders);
        }
    }
    Ok(headers)
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            let hex = std::str::from_utf8(&hex)
                .ok()
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

/// Validates an `http(s)://host[:port][/base]` URL and derives the OTLP
/// signal paths under its base path.
pub fn parse_endpoint(raw: &str) -> Option<Endpoint> {
    let (traces, https, loopback) = parse_url(raw, Some("traces"))?;
    let (metrics, ..) = parse_url(raw, Some("metrics"))?;
    Some(Endpoint { traces, metrics, https, loopback, source: None })
}

/// Validates an `http(s)://host[:port][/path]` URL. With `signal`, the path
/// is a base and `/v1/{signal}` is appended; without, it is kept exactly.
/// Returns the URL and whether it is HTTPS and loopback.
///
/// Rejected: other schemes, userinfo, queries, fragments, whitespace, control
/// characters and anything `http::Uri` does not accept.
fn parse_url(raw: &str, signal: Option<&str>) -> Option<(String, bool, bool)> {
    if raw.is_empty() || raw.len() > 2048 || !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    if raw.contains(['@', '?', '#', '\\']) {
        return None;
    }
    let (https, rest) = match strip_prefix_ignore_case(raw, "https://") {
        Some(rest) => (true, rest),
        None => (false, strip_prefix_ignore_case(raw, "http://")?),
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host_of(authority)?;
    let scheme = if https { "https" } else { "http" };
    let url = match signal {
        Some(signal) => format!("{scheme}://{authority}{}/v1/{signal}", path.trim_end_matches('/')),
        None if path.is_empty() => format!("{scheme}://{authority}/"),
        None => format!("{scheme}://{authority}{path}"),
    };
    let uri: http::Uri = url.parse().ok()?;
    uri.host()?;
    Some((url, https, is_loopback(host)))
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// The host of `host[:port]` or `[v6][:port]`, with a valid port if any.
fn host_of(authority: &str) -> Option<&str> {
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        host.parse::<std::net::Ipv6Addr>().ok()?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':')?),
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() || (host.contains(':') && !authority.starts_with('[')) {
        return None;
    }
    if let Some(port) = port {
        port.parse::<u16>().ok().filter(|p| *p != 0)?;
    }
    Some(host)
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Opens a file for reading without following a final symlink, and checks
/// the opened descriptor rather than the path, so the file cannot be swapped
/// between the check and the read.
fn open_regular(path: &Path, owner_only: bool) -> Option<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if owner_only && (meta.uid() != euid || meta.mode() & 0o077 != 0) {
            return None;
        }
        Some(file)
    }
    #[cfg(not(unix))]
    {
        // Ownership and mode cannot be checked; refuse credentials rather
        // than trust an unverified file.
        if owner_only {
            return None;
        }
        let file = File::open(path).ok()?;
        file.metadata().ok()?.is_file().then_some(file)
    }
}

fn read_bounded(mut file: File, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut file).take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// Reads a JSON object of header names to string values.
///
/// The file must be a regular file owned by the effective user with no group
/// or other permissions (0600 or stricter), and not a symlink.
pub fn read_headers_file(path: &Path) -> Option<Headers> {
    let bytes = read_bounded(open_regular(path, true)?, MAX_HEADERS_FILE_BYTES)?;
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&bytes).ok()?;
    if map.is_empty() || map.len() > MAX_HEADERS {
        return None;
    }
    let mut headers = Vec::with_capacity(map.len());
    for (name, value) in map {
        headers.push(header(&name, value.as_str()?)?);
    }
    Some(Headers(headers))
}

/// One validated, sensitive header. Shared by both header sources.
fn header(name: &str, value: &str) -> Option<(HeaderName, HeaderValue)> {
    let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    // The exporter owns framing and content negotiation.
    if [
        http::header::HOST,
        http::header::CONTENT_LENGTH,
        http::header::CONTENT_TYPE,
        http::header::CONTENT_ENCODING,
        http::header::TRANSFER_ENCODING,
        http::header::CONNECTION,
    ]
    .contains(&name)
    {
        return None;
    }
    if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let mut value = HeaderValue::from_str(value).ok()?;
    value.set_sensitive(true);
    Some((name, value))
}

/// Reads a PEM bundle, returning its certificates as DER.
pub fn read_ca_file(path: &Path) -> Option<Vec<Vec<u8>>> {
    let bytes = read_bounded(open_regular(path, false)?, MAX_CA_FILE_BYTES)?;
    let mut certs = Vec::new();
    for item in ureq::tls::parse_pem(&bytes) {
        if let ureq::tls::PemItem::Certificate(cert) = item.ok()? {
            certs.push(cert.der().to_vec());
        }
    }
    (!certs.is_empty()).then_some(certs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn parse_with(pairs: &[(&str, &str)]) -> Result<Config, Reason> {
        let map: HashMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        parse(|k| map.get(k).cloned())
    }

    fn enabled(extra: &[(&str, &str)]) -> Result<Config, Reason> {
        let mut pairs = vec![(ENABLED, "1")];
        pairs.extend_from_slice(extra);
        parse_with(&pairs)
    }

    #[test]
    fn disabled_by_default_and_by_false_values() {
        assert_eq!(parse_with(&[]).unwrap_err(), Reason::Disabled);
        for v in ["0", "false", ""] {
            assert_eq!(parse_with(&[(ENABLED, v)]).unwrap_err(), Reason::Disabled);
        }
        for v in ["yes", "TRUE", "2", "on"] {
            assert_eq!(parse_with(&[(ENABLED, v)]).unwrap_err(), Reason::InvalidEnabled);
        }
    }

    #[test]
    fn standard_otel_variables_never_enable_export() {
        let err = parse_with(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1"),
            ("OTEL_TRACES_EXPORTER", "otlp"),
            ("OTEL_METRICS_EXPORTER", "otlp"),
            ("OTEL_SDK_DISABLED", "false"),
            ("OTEL_SERVICE_NAME", "x"),
        ])
        .unwrap_err();
        assert_eq!(err, Reason::Disabled);
    }

    #[test]
    fn sdk_kill_switch_wins_over_enabled() {
        assert_eq!(enabled(&[(SDK_DISABLED, "true")]).unwrap_err(), Reason::SdkDisabled);
        assert_eq!(enabled(&[(SDK_DISABLED, "TRUE")]).unwrap_err(), Reason::SdkDisabled);
        assert!(enabled(&[(SDK_DISABLED, "false")]).is_ok());
    }

    #[test]
    fn defaults() {
        let c = enabled(&[]).unwrap();
        assert_eq!(c.endpoint.traces, "http://localhost:4318/v1/traces");
        assert_eq!(c.endpoint.metrics, "http://localhost:4318/v1/metrics");
        assert!(c.metrics && c.traces);
        assert_eq!(c.trace_ratio, 0.05);
        assert_eq!(c.environment, Environment::Prod);
        assert!(c.headers.traces.0.is_empty() && c.headers.metrics.0.is_empty() && c.ca.is_none());
        assert_eq!(c.target, Target::Otlp);
        assert_eq!(c.timeout.traces, HTTP_TIMEOUT);
    }

    #[test]
    fn targets() {
        assert!(enabled(&[(TARGET, "otlp")]).is_ok());
        assert_eq!(enabled(&[(TARGET, "sfw")]).unwrap_err(), Reason::WorkspacesProfileUnavailable);
        assert_eq!(enabled(&[(TARGET, "grpc")]).unwrap_err(), Reason::UnsupportedTarget);
        assert_eq!(enabled(&[(DESTINATION, "honeycomb")]).unwrap_err(), Reason::UnsupportedTarget);
    }

    #[test]
    fn signals_ratio_and_environment() {
        let c = enabled(&[(SIGNALS, "metrics")]).unwrap();
        assert!(c.metrics && !c.traces);
        let c = enabled(&[(SIGNALS, "traces")]).unwrap();
        assert!(!c.metrics && c.traces);
        for bad in ["logs", "metrics,logs", "", "metrics,"] {
            assert_eq!(enabled(&[(SIGNALS, bad)]).unwrap_err(), Reason::InvalidSignals);
        }
        assert_eq!(enabled(&[(TRACE_RATIO, "1")]).unwrap().trace_ratio, 1.0);
        assert_eq!(enabled(&[(TRACE_RATIO, "0.0")]).unwrap().trace_ratio, 0.0);
        for bad in ["NaN", "inf", "-0.1", "1.01", "x", ""] {
            assert_eq!(enabled(&[(TRACE_RATIO, bad)]).unwrap_err(), Reason::InvalidTraceRatio);
        }
        assert_eq!(enabled(&[(ENVIRONMENT, "test")]).unwrap().environment, Environment::Test);
        assert_eq!(enabled(&[(ENVIRONMENT, "dev")]).unwrap_err(), Reason::InvalidEnvironment);
    }

    #[test]
    fn endpoint_paths_keep_the_base_and_normalise_the_slash() {
        let e = parse_endpoint("https://collector.example:4318/otlp/").unwrap();
        assert_eq!(e.traces, "https://collector.example:4318/otlp/v1/traces");
        assert_eq!(e.metrics, "https://collector.example:4318/otlp/v1/metrics");
        assert!(e.https && !e.loopback);
        let e = parse_endpoint("HTTP://127.0.0.1:4318").unwrap();
        assert_eq!(e.traces, "http://127.0.0.1:4318/v1/traces");
        assert!(e.loopback);
        assert!(parse_endpoint("http://[::1]:4318/").unwrap().loopback);
        assert!(parse_endpoint("http://localhost").unwrap().loopback);
    }

    #[test]
    fn endpoint_rejections() {
        for bad in [
            "",
            "collector:4318",
            "ftp://h/",
            "file:///tmp/x",
            "http://",
            "http:///path",
            "http://user:pw@h/",
            "http://h/?q=1",
            "http://h/#f",
            "http://h:0/",
            "http://h:99999/",
            "http://h:port/",
            "http://h /",
            "http://h/\n",
            "http://[::1/",
            "http://[::1]x/",
        ] {
            assert!(parse_endpoint(bad).is_none(), "accepted {bad:?}");
            assert_eq!(enabled(&[(ENDPOINT, bad)]).unwrap_err(), Reason::InvalidEndpoint);
        }
    }

    #[cfg(unix)]
    fn secret_file(dir: &Path, body: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("headers.json");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn headers_file_is_loaded_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let p = secret_file(dir.path(), r#"{"x-api-key":"sentinel-secret-1"}"#, 0o600);
        let c = enabled(&[
            (ENDPOINT, "https://collector.example"),
            (HEADERS_FILE, p.to_str().unwrap()),
        ])
        .unwrap();
        assert_eq!((c.headers.traces.0.len(), c.headers.metrics.0.len()), (1, 1));
        let debug = format!("{c:?}");
        assert!(!debug.contains("sentinel-secret-1"), "{debug}");
        assert!(!debug.contains("collector.example"), "{debug}");
    }

    #[cfg(unix)]
    #[test]
    fn credentials_require_https_off_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let p = secret_file(dir.path(), r#"{"x-api-key":"k"}"#, 0o600);
        let p = p.to_str().unwrap();
        assert_eq!(
            enabled(&[(ENDPOINT, "http://collector.example"), (HEADERS_FILE, p)]).unwrap_err(),
            Reason::InvalidEndpoint
        );
        assert!(enabled(&[(ENDPOINT, "http://127.0.0.1:4318"), (HEADERS_FILE, p)]).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn headers_file_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, u32)] = &[
            (r#"{"x-api-key":"k"}"#, 0o644),
            (r#"{"x-api-key":"k"}"#, 0o640),
            (r#"{"Host":"evil"}"#, 0o600),
            (r#"{"content-length":"1"}"#, 0o600),
            (r#"{"bad name":"v"}"#, 0o600),
            (r#"{"x":"a\nb"}"#, 0o600),
            (r#"{"x":"a\u0000b"}"#, 0o600),
            (r#"{"x":1}"#, 0o600),
            (r#"{}"#, 0o600),
            (r#"["x"]"#, 0o600),
            ("not json", 0o600),
        ];
        for (body, mode) in cases {
            let p = secret_file(dir.path(), body, *mode);
            assert_eq!(
                enabled(&[(HEADERS_FILE, p.to_str().unwrap())]).unwrap_err(),
                Reason::InvalidHeadersFile,
                "accepted {body:?} mode {mode:o}"
            );
        }
        let big = format!(r#"{{"x":"{}"}}"#, "a".repeat(MAX_HEADERS_FILE_BYTES as usize));
        let p = secret_file(dir.path(), &big, 0o600);
        assert!(read_headers_file(&p).is_none());
        assert!(read_headers_file(&dir.path().join("missing")).is_none());
        assert!(read_headers_file(dir.path()).is_none(), "directory accepted");
    }

    #[cfg(unix)]
    #[test]
    fn headers_file_symlink_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let real = secret_file(dir.path(), r#"{"x-api-key":"k"}"#, 0o600);
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_headers_file(&real).is_some());
        assert!(read_headers_file(&link).is_none());
    }

    #[test]
    fn ca_file_must_hold_a_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("ca.pem");
        std::fs::write(&good, include_str!("../../tests/fixtures/otel-test-ca.pem")).unwrap();
        assert_eq!(read_ca_file(&good).unwrap().len(), 1);
        let bad = dir.path().join("bad.pem");
        std::fs::write(&bad, "not a certificate").unwrap();
        assert_eq!(
            enabled(&[(CA_FILE, bad.to_str().unwrap())]).unwrap_err(),
            Reason::InvalidCaFile
        );
        assert_eq!(
            enabled(&[(CA_FILE, dir.path().join("missing").to_str().unwrap())]).unwrap_err(),
            Reason::InvalidCaFile
        );
    }

    #[test]
    fn disabled_mode_loads_no_files() {
        // A headers file that would be rejected proves it was never opened.
        assert_eq!(
            parse_with(&[(HEADERS_FILE, "/nonexistent/h.json"), (CA_FILE, "/nonexistent/ca")])
                .unwrap_err(),
            Reason::Disabled
        );
    }

    fn otel_env(extra: &[(&str, &str)]) -> Result<Config, Reason> {
        let mut pairs = vec![(ENABLED, "1"), (TARGET, "otel-env")];
        pairs.extend_from_slice(extra);
        parse_with(&pairs)
    }

    const GENERIC: (&str, &str) =
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector.example/base/");

    #[test]
    fn otel_env_generic_endpoint_gets_signal_paths() {
        let c = otel_env(&[GENERIC]).unwrap();
        assert_eq!(c.target, Target::OtelEnv);
        assert_eq!(c.endpoint.traces, "https://collector.example/base/v1/traces");
        assert_eq!(c.endpoint.metrics, "https://collector.example/base/v1/metrics");
        assert!(c.endpoint.https);
        let source = c.endpoint.source.unwrap();
        assert_eq!((source.traces, source.metrics), (Some("generic"), Some("generic")));
        assert_eq!(c.timeout, PerSignal { traces: HTTP_TIMEOUT, metrics: HTTP_TIMEOUT });
    }

    #[test]
    fn otel_env_signal_endpoint_is_used_exactly() {
        let c = otel_env(&[
            GENERIC,
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://127.0.0.1:4318/custom/traces"),
        ])
        .unwrap();
        assert_eq!(c.endpoint.traces, "http://127.0.0.1:4318/custom/traces");
        assert_eq!(c.endpoint.metrics, "https://collector.example/base/v1/metrics");
        let source = c.endpoint.source.unwrap();
        assert_eq!((source.traces, source.metrics), (Some("signal"), Some("generic")));
        // Not every URL is HTTPS, so plain HTTP cannot be refused wholesale.
        assert!(!c.endpoint.https);
        let c = otel_env(&[
            (SIGNALS, "metrics"),
            ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "https://h:4318"),
        ])
        .unwrap();
        assert_eq!(c.endpoint.metrics, "https://h:4318/");
        assert_eq!(c.endpoint.source.unwrap().traces, None);
    }

    #[test]
    fn otel_env_missing_endpoint_fails_closed() {
        assert_eq!(otel_env(&[]).unwrap_err(), Reason::OtelEnvEndpointMissing);
        // The JABAR endpoint and the localhost default are never used instead.
        assert_eq!(
            otel_env(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://127.0.0.1:1/t")])
                .unwrap_err(),
            Reason::OtelEnvEndpointMissing
        );
        assert_eq!(
            otel_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "  ")]).unwrap_err(),
            Reason::OtelEnvEndpointMissing
        );
        assert_eq!(
            otel_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "ftp://h")]).unwrap_err(),
            Reason::InvalidEndpoint
        );
    }

    #[test]
    fn otel_env_rejects_jabar_destination_settings() {
        for extra in [(ENDPOINT, "http://127.0.0.1:4318"), (HEADERS_FILE, "/nonexistent/h.json")] {
            assert_eq!(otel_env(&[GENERIC, extra]).unwrap_err(), Reason::OtelEnvConflict);
        }
    }

    #[test]
    fn otel_env_headers_are_decoded_merged_and_redacted() {
        let c = otel_env(&[
            GENERIC,
            ("OTEL_EXPORTER_OTLP_HEADERS", " x-api-key = sentinel%20one%2C , ,x-shared=generic,"),
            ("OTEL_EXPORTER_OTLP_METRICS_HEADERS", "X-Shared=metric"),
        ])
        .unwrap();
        let get = |h: &Headers, n: &str| {
            h.0.iter().find(|(k, _)| k == n).map(|(_, v)| v.to_str().unwrap().to_owned())
        };
        assert_eq!(get(&c.headers.traces, "x-api-key").as_deref(), Some("sentinel one,"));
        assert_eq!(get(&c.headers.traces, "x-shared").as_deref(), Some("generic"));
        assert_eq!(get(&c.headers.metrics, "x-shared").as_deref(), Some("metric"));
        assert_eq!(c.headers.metrics.0.len(), 2);
        assert!(c.headers.traces.0.iter().all(|(_, v)| v.is_sensitive()));
        assert!(!format!("{c:?}").contains("sentinel"));
    }

    #[test]
    fn otel_env_header_rejections() {
        for bad in [
            "novalue",
            "bad name=v",
            "x=",
            "=v",
            "host=evil",
            "content-length=1",
            "x=%0a",
            "x=%zz",
            "x=%4",
            "x=%ff",
        ] {
            assert_eq!(
                otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_HEADERS", bad)]).unwrap_err(),
                Reason::InvalidHeaders,
                "accepted {bad:?}"
            );
        }
        let many: Vec<String> = (0..=MAX_HEADERS).map(|i| format!("x-{i}=v")).collect();
        assert_eq!(
            otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_HEADERS", &many.join(","))]).unwrap_err(),
            Reason::InvalidHeaders
        );
        assert!(otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_HEADERS", " , ")]).is_ok());
    }

    #[test]
    fn otel_env_headers_require_https_off_loopback() {
        let headers = ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-api-key=k");
        assert_eq!(
            otel_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector.example"), headers])
                .unwrap_err(),
            Reason::InvalidEndpoint
        );
        assert!(otel_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://[::1]:4318"), headers]).is_ok());
        // Checked per signal: an HTTPS traces URL does not cover plain metrics.
        assert_eq!(
            otel_env(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector.example"),
                ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "https://collector.example/t"),
                ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key=k"),
            ])
            .unwrap_err(),
            Reason::InvalidEndpoint
        );
    }

    #[test]
    fn otel_env_protocol_compression_and_client_certificates() {
        for ok in [
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_EXPORTER_OTLP_COMPRESSION", "none"),
        ] {
            assert!(otel_env(&[GENERIC, ok]).is_ok());
        }
        for (key, value, reason) in [
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc", Reason::UnsupportedProtocol),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json", Reason::UnsupportedProtocol),
            ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "grpc", Reason::UnsupportedProtocol),
            ("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip", Reason::UnsupportedCompression),
            ("OTEL_EXPORTER_OTLP_TRACES_COMPRESSION", "gzip", Reason::UnsupportedCompression),
            ("OTEL_EXPORTER_OTLP_CLIENT_KEY", "/k", Reason::UnsupportedClientCertificate),
            (
                "OTEL_EXPORTER_OTLP_TRACES_CLIENT_CERTIFICATE",
                "/c",
                Reason::UnsupportedClientCertificate,
            ),
        ] {
            assert_eq!(otel_env(&[GENERIC, (key, value)]).unwrap_err(), reason, "{key}={value}");
        }
        // A per-signal value overrides the generic one.
        assert!(
            otel_env(&[
                GENERIC,
                ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
                ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/protobuf"),
                ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "http/protobuf"),
            ])
            .is_ok()
        );
        // A disabled signal's settings are not consulted.
        assert!(
            otel_env(&[
                GENERIC,
                (SIGNALS, "traces"),
                ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "grpc")
            ])
            .is_ok()
        );
    }

    #[test]
    fn otel_env_timeouts_are_clamped() {
        let c = otel_env(&[
            GENERIC,
            ("OTEL_EXPORTER_OTLP_TIMEOUT", "10000"),
            ("OTEL_EXPORTER_OTLP_METRICS_TIMEOUT", "250"),
        ])
        .unwrap();
        assert_eq!(c.timeout.traces, HTTP_TIMEOUT);
        assert_eq!(c.timeout.metrics, Duration::from_millis(250));
        for bad in ["0", "-1", "1.5", "10s", "x"] {
            assert_eq!(
                otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_TIMEOUT", bad)]).unwrap_err(),
                Reason::InvalidTimeout,
                "accepted {bad:?}"
            );
        }
    }

    #[test]
    fn otel_env_sampler_is_a_fallback_for_the_jabar_ratio() {
        let ratio = |extra: &[(&str, &str)]| {
            let mut pairs = vec![GENERIC];
            pairs.extend_from_slice(extra);
            otel_env(&pairs).map(|c| c.trace_ratio)
        };
        assert_eq!(ratio(&[]), Ok(DEFAULT_TRACE_RATIO));
        assert_eq!(ratio(&[(SAMPLER, "always_on")]), Ok(1.0));
        assert_eq!(ratio(&[(SAMPLER, "always_off")]), Ok(0.0));
        assert_eq!(ratio(&[(SAMPLER, "traceidratio")]), Ok(1.0));
        assert_eq!(
            ratio(&[(SAMPLER, "parentbased_traceidratio"), (SAMPLER_ARG, "0.25")]),
            Ok(0.25)
        );
        assert_eq!(
            ratio(&[(SAMPLER, "traceidratio"), (SAMPLER_ARG, "2")]),
            Err(Reason::InvalidTraceRatio)
        );
        for bad in ["parentbased_always_on", "jaeger_remote", "xray"] {
            assert_eq!(ratio(&[(SAMPLER, bad)]), Err(Reason::InvalidSampler));
        }
        // An explicit JABAR ratio wins, and the sampler is then not read.
        assert_eq!(ratio(&[(TRACE_RATIO, "0.5"), (SAMPLER, "always_on")]), Ok(0.5));
        assert_eq!(ratio(&[(TRACE_RATIO, "0.5"), (SAMPLER, "xray")]), Ok(0.5));
        // The default target never reads it.
        assert_eq!(enabled(&[(SAMPLER, "always_on")]).unwrap().trace_ratio, DEFAULT_TRACE_RATIO);
    }

    #[test]
    fn otel_env_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, include_str!("../../tests/fixtures/otel-test-ca.pem")).unwrap();
        let ca = ca.to_str().unwrap();
        let c = otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_CERTIFICATE", ca)]).unwrap();
        assert_eq!(c.ca.unwrap().len(), 1);
        assert!(otel_env(&[GENERIC, (CA_FILE, ca)]).unwrap().ca.is_some());
        assert_eq!(
            otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_CERTIFICATE", ca), (CA_FILE, ca)])
                .unwrap_err(),
            Reason::OtelEnvConflict
        );
        // One trust store serves both signals.
        assert_eq!(
            otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE", ca)]).unwrap_err(),
            Reason::InvalidCaFile
        );
        assert_eq!(
            otel_env(&[GENERIC, ("OTEL_EXPORTER_OTLP_CERTIFICATE", "/nonexistent/ca")])
                .unwrap_err(),
            Reason::InvalidCaFile
        );
    }
}
