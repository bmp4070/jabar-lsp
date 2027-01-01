//! Export configuration, parsed from a caller-supplied lookup so tests never
//! touch the process environment.
//!
//! Only `JABAR_OTEL_*` variables and the `OTEL_SDK_DISABLED` kill switch are
//! read. Errors are [`Reason`]s and never carry the rejected input.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use http::{HeaderName, HeaderValue};

use super::Reason;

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

const DEFAULT_ENDPOINT: &str = "http://localhost:4318";
const DEFAULT_TRACE_RATIO: f64 = 0.05;
const MAX_HEADERS_FILE_BYTES: u64 = 16 * 1024;
const MAX_HEADERS: usize = 32;
const MAX_CA_FILE_BYTES: u64 = 1024 * 1024;

/// A validated configuration with its secrets loaded.
pub struct Config {
    pub endpoint: Endpoint,
    pub metrics: bool,
    pub traces: bool,
    pub trace_ratio: f64,
    pub environment: Environment,
    pub headers: Headers,
    /// DER certificates replacing the default roots, when a CA file is set.
    pub ca: Option<Vec<Vec<u8>>>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("metrics", &self.metrics)
            .field("traces", &self.traces)
            .field("trace_ratio", &self.trace_ratio)
            .field("environment", &self.environment)
            .field("headers", &self.headers)
            .field("custom_ca", &self.ca.is_some())
            .finish_non_exhaustive()
    }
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
    pub https: bool,
    pub loopback: bool,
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
    match var(TARGET).as_deref().map(str::trim) {
        None | Some("otlp") => {}
        // A Workspaces collector profile is not available in this release.
        // Fail closed rather than fall back to a default endpoint.
        Some("sfw") => return Err(Reason::WorkspacesProfileUnavailable),
        Some(_) => return Err(Reason::UnsupportedTarget),
    }
    let (metrics, traces) = match var(SIGNALS).as_deref().map(str::trim) {
        None | Some("metrics,traces" | "traces,metrics") => (true, true),
        Some("metrics") => (true, false),
        Some("traces") => (false, true),
        Some(_) => return Err(Reason::InvalidSignals),
    };
    let trace_ratio = match var(TRACE_RATIO) {
        None => DEFAULT_TRACE_RATIO,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(r) if r.is_finite() && (0.0..=1.0).contains(&r) => r,
            _ => return Err(Reason::InvalidTraceRatio),
        },
    };
    let environment = match var(ENVIRONMENT).as_deref().map(str::trim) {
        None | Some("prod") => Environment::Prod,
        Some("test") => Environment::Test,
        Some(_) => return Err(Reason::InvalidEnvironment),
    };
    let endpoint = parse_endpoint(var(ENDPOINT).as_deref().unwrap_or(DEFAULT_ENDPOINT))
        .ok_or(Reason::InvalidEndpoint)?;
    let headers = match var(HEADERS_FILE) {
        None => Headers::default(),
        Some(path) => read_headers_file(Path::new(&path)).ok_or(Reason::InvalidHeadersFile)?,
    };
    // Credentials never travel in clear text beyond this machine.
    if !headers.0.is_empty() && !endpoint.https && !endpoint.loopback {
        return Err(Reason::InvalidEndpoint);
    }
    let ca = match var(CA_FILE) {
        None => None,
        Some(path) => Some(read_ca_file(Path::new(&path)).ok_or(Reason::InvalidCaFile)?),
    };
    Ok(Config { endpoint, metrics, traces, trace_ratio, environment, headers, ca })
}

/// Validates an `http(s)://host[:port][/base]` URL and derives the OTLP
/// signal paths under its base path.
///
/// Rejected: other schemes, userinfo, queries, fragments, whitespace, control
/// characters and anything `http::Uri` does not accept.
pub fn parse_endpoint(raw: &str) -> Option<Endpoint> {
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
    let base = path.trim_end_matches('/');
    let scheme = if https { "https" } else { "http" };
    let url = |signal: &str| format!("{scheme}://{authority}{base}/v1/{signal}");
    let (traces, metrics) = (url("traces"), url("metrics"));
    for url in [&traces, &metrics] {
        let uri: http::Uri = url.parse().ok()?;
        uri.host()?;
    }
    Some(Endpoint { traces, metrics, https, loopback: is_loopback(host) })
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
        let value = value.as_str()?;
        if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
            return None;
        }
        let mut value = HeaderValue::from_str(value).ok()?;
        value.set_sensitive(true);
        headers.push((name, value));
    }
    Some(Headers(headers))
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
        assert!(c.headers.0.is_empty() && c.ca.is_none());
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
        assert_eq!(c.headers.0.len(), 1);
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
}
