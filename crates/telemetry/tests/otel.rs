//! OTLP export against a loopback collector: payloads, privacy, failures and
//! lifecycle. Every payload assertion decodes the protobuf actually sent.
#![cfg(feature = "otel")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use prost::Message as _;
use telemetry::otel::{Pipeline, Reason, config};
use telemetry::{EmptyReason, Failure, Op, Outcome, QueryRecord};

// ---------------------------------------------------------------- collector

#[derive(Clone, Debug)]
struct Captured {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
enum Reply {
    Status(u16, Vec<(&'static str, String)>, Vec<u8>),
    /// Accept the request and never answer.
    Stall,
    /// Answer with bytes that are not HTTP.
    Garbage,
}

/// A minimal HTTP/1.1 collector on 127.0.0.1. One request per connection.
struct Collector {
    url: String,
    seen: Arc<Mutex<Vec<Captured>>>,
    connections: Arc<Mutex<usize>>,
}

impl Collector {
    fn start(replies: Vec<Reply>) -> Collector {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(Mutex::new(0));
        let (seen2, conns2) = (seen.clone(), connections.clone());
        std::thread::spawn(move || {
            let mut n = 0usize;
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                *conns2.lock().unwrap() += 1;
                let reply = replies.get(n).or(replies.last()).cloned().unwrap_or(ok());
                n += 1;
                let seen = seen2.clone();
                std::thread::spawn(move || serve(stream, reply, seen));
            }
        });
        Collector { url, seen, connections }
    }

    fn ok() -> Collector {
        Collector::start(vec![ok()])
    }

    fn requests(&self) -> Vec<Captured> {
        self.seen.lock().unwrap().clone()
    }

    fn connections(&self) -> usize {
        *self.connections.lock().unwrap()
    }
}

fn ok() -> Reply {
    Reply::Status(200, vec![], vec![])
}

fn serve(stream: TcpStream, reply: Reply, seen: Arc<Mutex<Vec<Captured>>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let len = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0; len];
    let _ = reader.read_exact(&mut body);
    seen.lock().unwrap().push(Captured { path, headers, body });
    let mut stream = stream;
    match reply {
        Reply::Status(code, extra, body) => {
            let mut head = format!(
                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
        Reply::Stall => std::thread::sleep(Duration::from_secs(30)),
        Reply::Garbage => {
            let _ = stream.write_all(b"\x00\x01 this is not http\r\n\r\n");
        }
    }
}

// ---------------------------------------------------------------- helpers

fn parse(pairs: &[(&str, &str)]) -> Result<config::Config, Reason> {
    let map: HashMap<String, String> =
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    config::parse(|k| map.get(k).cloned())
}

fn pipeline(endpoint: &str, extra: &[(&str, &str)]) -> Pipeline {
    let mut pairs = vec![
        (config::ENABLED, "1"),
        (config::ENDPOINT, endpoint),
        (config::TRACE_RATIO, "1.0"),
        (config::ENVIRONMENT, "test"),
    ];
    pairs.extend_from_slice(extra);
    Pipeline::start(parse(&pairs).unwrap()).unwrap()
}

fn every_outcome() -> Vec<QueryRecord> {
    let mut outcomes =
        vec![Outcome::answered(3), Outcome::Answered { returned: 2, total: 9 }, Outcome::Cancelled];
    outcomes.extend(EmptyReason::ALL.map(|reason| Outcome::Empty { reason }));
    outcomes.extend(
        [
            Failure::BuildServer,
            Failure::Io,
            Failure::ArchiveDecode,
            Failure::Panic,
            Failure::BadRequest,
            Failure::IndexUnavailable,
            Failure::Internal,
        ]
        .map(|failure| Outcome::Failed { failure }),
    );
    let mut records = Vec::new();
    for (i, op) in Op::ALL.iter().enumerate() {
        for outcome in &outcomes {
            records.push(
                QueryRecord::new(*op, outcome.clone(), Duration::from_micros(500 + i as u64))
                    .stale(i % 2 == 0)
                    .at_revision(7),
            );
        }
    }
    records
}

fn traces(c: &Collector) -> Vec<ExportTraceServiceRequest> {
    c.requests()
        .iter()
        .filter(|r| r.path.ends_with("/v1/traces"))
        .map(|r| ExportTraceServiceRequest::decode(&r.body[..]).unwrap())
        .collect()
}

fn metrics(c: &Collector) -> Vec<ExportMetricsServiceRequest> {
    c.requests()
        .iter()
        .filter(|r| r.path.ends_with("/v1/metrics"))
        .map(|r| ExportMetricsServiceRequest::decode(&r.body[..]).unwrap())
        .collect()
}

fn text(v: &Option<AnyValue>) -> String {
    match v.as_ref().and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::BoolValue(b)) => b.to_string(),
        Some(any_value::Value::DoubleValue(d)) => d.to_string(),
        other => format!("{other:?}"),
    }
}

fn attrs(kvs: &[KeyValue]) -> Vec<(String, String)> {
    let mut v: Vec<_> = kvs.iter().map(|kv| (kv.key.clone(), text(&kv.value))).collect();
    v.sort();
    v
}

fn expected_resource() -> Vec<(String, String)> {
    vec![
        ("deployment.environment.name".into(), "test".into()),
        ("service.name".into(), "jabar-lsp".into()),
        ("service.version".into(), env!("CARGO_PKG_VERSION").into()),
    ]
}

/// Every attribute key and string value that may be exported.
fn allowed(key: &str, value: &str) -> bool {
    match key {
        "jabar.operation" | "jabar.outcome" | "jabar.outcome.reason" | "jabar.freshness" => {
            value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        }
        "jabar.result.count" => value.parse::<i64>().is_ok(),
        "jabar.result.truncated" => value == "true" || value == "false",
        _ => false,
    }
}

// ---------------------------------------------------------------- protocol

#[test]
fn exports_decodable_traces_and_metrics_with_only_the_fixed_resource() {
    let c = Collector::ok();
    let p = pipeline(&format!("{}/base/", c.url), &[]);
    for record in every_outcome() {
        p.record(&record);
    }
    p.shutdown();

    let requests = c.requests();
    assert!(requests.iter().all(|r| r.path == "/base/v1/traces" || r.path == "/base/v1/metrics"));
    for r in &requests {
        assert_eq!(
            r.headers.get("content-type").map(String::as_str),
            Some("application/x-protobuf")
        );
        assert!(!r.headers.contains_key("content-encoding"));
    }

    let traces = traces(&c);
    assert!(!traces.is_empty());
    let mut spans = 0;
    for t in &traces {
        for rs in &t.resource_spans {
            assert_eq!(attrs(&rs.resource.as_ref().unwrap().attributes), expected_resource());
            for ss in &rs.scope_spans {
                for span in &ss.spans {
                    spans += 1;
                    assert_eq!(span.trace_id.len(), 16);
                    assert!(span.trace_id.iter().any(|b| *b != 0));
                    assert_eq!(span.span_id.len(), 8);
                    assert!(span.span_id.iter().any(|b| *b != 0));
                    assert!(span.parent_span_id.is_empty(), "span has a parent");
                    assert!(span.end_time_unix_nano >= span.start_time_unix_nano);
                    assert!(span.events.is_empty() && span.links.is_empty());
                    for (k, v) in attrs(&span.attributes) {
                        assert!(allowed(&k, &v), "unexpected attribute {k}={v}");
                    }
                }
            }
        }
    }
    assert_eq!(spans, every_outcome().len());

    let metrics = metrics(&c);
    assert!(!metrics.is_empty());
    let mut names = Vec::new();
    for m in &metrics {
        for rm in &m.resource_metrics {
            assert_eq!(attrs(&rm.resource.as_ref().unwrap().attributes), expected_resource());
            for sm in &rm.scope_metrics {
                for metric in &sm.metrics {
                    names.push(metric.name.clone());
                    let Some(opentelemetry_proto::tonic::metrics::v1::metric::Data::Histogram(h)) =
                        &metric.data
                    else {
                        panic!("unexpected metric type");
                    };
                    for point in &h.data_points {
                        for (k, v) in attrs(&point.attributes) {
                            assert!(allowed(&k, &v), "unexpected attribute {k}={v}");
                            assert!(
                                !k.starts_with("jabar.result"),
                                "per-request number on a metric"
                            );
                        }
                    }
                }
            }
        }
    }
    assert_eq!(names, vec!["jabar.query.duration".to_owned()]);
    let s = p.status();
    assert_eq!(s.exporter.state, "stopped");
    assert!(s.exporter.exported >= 2);
    assert_eq!(s.exporter.failed, 0);
}

#[test]
fn configured_headers_are_sent_and_never_exported() {
    let c = Collector::ok();
    let dir = tempfile::tempdir().unwrap();
    let headers = dir.path().join("h.json");
    std::fs::write(&headers, r#"{"x-honeycomb-team":"sentinel-credential-7f3a"}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&headers, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let p = pipeline(&c.url, &[(config::HEADERS_FILE, headers.to_str().unwrap())]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    p.shutdown();
    let requests = c.requests();
    assert!(!requests.is_empty());
    for r in &requests {
        assert_eq!(
            r.headers.get("x-honeycomb-team").map(String::as_str),
            Some("sentinel-credential-7f3a")
        );
        assert!(!contains(&r.body, b"sentinel-credential-7f3a"));
    }
    let status = serde_json::to_string(&p.status()).unwrap();
    assert!(!status.contains("sentinel-credential"), "{status}");
    assert!(!status.contains("127.0.0.1"), "{status}");
}

#[test]
fn redirects_are_not_followed() {
    let decoy = Collector::ok();
    let c = Collector::start(vec![Reply::Status(
        307,
        vec![("Location", format!("{}/v1/traces", decoy.url))],
        vec![],
    )]);
    let p = pipeline(&c.url, &[(config::SIGNALS, "traces")]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    p.shutdown();
    assert!(!c.requests().is_empty());
    assert_eq!(decoy.connections(), 0);
    assert_eq!(p.status().exporter.last_error, Some("invalid_response"));
    assert_eq!(p.status().exporter.exported, 0);
}

#[test]
fn partial_success_is_accepted() {
    let body = ExportTraceServiceResponse {
        partial_success: Some(ExportTracePartialSuccess {
            rejected_spans: 1,
            error_message: "sentinel-collector-message".into(),
        }),
    }
    .encode_to_vec();
    let c = Collector::start(vec![Reply::Status(200, vec![], body)]);
    let p = pipeline(&c.url, &[(config::SIGNALS, "traces")]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    p.shutdown();
    let s = p.status();
    assert_eq!(s.exporter.exported, 1);
    assert!(!serde_json::to_string(&s).unwrap().contains("sentinel"));
}

// ---------------------------------------------------------------- failures

fn failing(reply: Reply, expected: &str) {
    let c = Collector::start(vec![reply]);
    let p = pipeline(&c.url, &[(config::SIGNALS, "traces")]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    let started = Instant::now();
    p.shutdown();
    assert!(started.elapsed() < Duration::from_millis(2500), "{:?}", started.elapsed());
    let s = p.status();
    assert_eq!(s.exporter.last_error, Some(expected));
    assert!(s.exporter.last_error_at.is_some());
    assert_eq!(s.exporter.exported, 0);
    assert!(s.exporter.failed >= 1);
    let json = serde_json::to_string(&s).unwrap();
    assert!(!json.contains("127.0.0.1") && !json.contains("http://"), "{json}");
}

#[test]
fn http_429_with_retry_after() {
    failing(Reply::Status(429, vec![("Retry-After", "5".into())], vec![]), "http_429");
}

#[test]
fn http_502_and_503() {
    failing(Reply::Status(502, vec![], b"sentinel upstream detail".to_vec()), "http_5xx");
    failing(Reply::Status(503, vec![], vec![]), "http_5xx");
}

#[test]
fn http_401_403_and_404() {
    for code in [400, 401, 403, 404] {
        failing(Reply::Status(code, vec![], b"sentinel auth detail".to_vec()), "http_4xx");
    }
}

#[test]
fn stalled_collector_times_out() {
    failing(Reply::Stall, "timeout");
}

#[test]
fn invalid_response() {
    failing(Reply::Garbage, "invalid_response");
}

#[test]
fn connection_refused() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let p = pipeline(&format!("http://127.0.0.1:{port}"), &[(config::SIGNALS, "traces")]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    p.shutdown();
    assert_eq!(p.status().exporter.last_error, Some("connection_refused"));
}

#[test]
fn unresolvable_host() {
    let p = pipeline("http://jabar-otel-test.invalid:4318", &[(config::SIGNALS, "traces")]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    let started = Instant::now();
    p.shutdown();
    assert!(started.elapsed() < Duration::from_millis(2500));
    let s = p.status().exporter;
    assert!(matches!(s.last_error, Some("connection_refused" | "timeout")), "{:?}", s.last_error);
}

#[test]
fn tls_to_a_plaintext_server_fails_closed() {
    // A plaintext HTTP server answering a TLS ClientHello.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let https = format!("https://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    let p = pipeline(&https, &[(config::SIGNALS, "traces")]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    p.shutdown();
    assert_eq!(p.status().exporter.last_error, Some("tls_error"));
}

/// An HTTPS collector with a certificate from the checked-in test CA.
fn tls_collector() -> String {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs = CertificateDer::pem_slice_iter(include_bytes!("fixtures/otel-test-server.pem"))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key =
        PrivateKeyDer::from_pem_slice(include_bytes!("fixtures/otel-test-server.key")).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let config = config.clone();
            std::thread::spawn(move || {
                let conn = rustls::ServerConnection::new(config).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, stream);
                let mut buf = [0u8; 65536];
                let mut seen = Vec::new();
                while let Ok(n) = tls.read(&mut buf) {
                    if n == 0 {
                        return;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&seen[..end]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if seen.len() >= end + 4 + len {
                        let _ = tls.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = tls.flush();
                        return;
                    }
                }
            });
        }
    });
    format!("https://localhost:{port}")
}

#[test]
fn custom_ca_is_trusted_and_default_roots_are_not_bypassed() {
    let url = tls_collector();
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, include_str!("fixtures/otel-test-ca.pem")).unwrap();
    let trusted =
        pipeline(&url, &[(config::SIGNALS, "traces"), (config::CA_FILE, ca.to_str().unwrap())]);
    trusted.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    trusted.shutdown();
    assert_eq!(trusted.status().exporter.exported, 1, "{:?}", trusted.status().exporter);

    let untrusted = pipeline(&url, &[(config::SIGNALS, "traces")]);
    untrusted.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    untrusted.shutdown();
    assert_eq!(untrusted.status().exporter.last_error, Some("tls_error"));
}

#[test]
fn a_failed_export_does_not_block_the_next_one() {
    // First request fails; the next (the other signal's final flush) succeeds.
    // A shutdown flush bypasses the cooldown, so both are attempted.
    let c = Collector::start(vec![Reply::Status(503, vec![], vec![]), ok()]);
    let p = pipeline(&c.url, &[]);
    p.record(&QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2)));
    p.shutdown();
    let s = p.status().exporter;
    assert_eq!((s.failed, s.exported), (1, 1), "{s:?}");
    assert_eq!(s.last_error, Some("http_5xx"));
    assert_eq!(c.requests().len(), 2);
}

#[test]
fn a_full_span_queue_drops_and_counts() {
    let c = Collector::start(vec![Reply::Stall]);
    let p = pipeline(&c.url, &[(config::SIGNALS, "traces")]);
    let record = QueryRecord::new(Op::Hover, Outcome::answered(1), Duration::from_millis(2));
    let started = Instant::now();
    for _ in 0..6000 {
        p.record(&record);
    }
    // Recording never waits on the network.
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    let s = p.status().exporter;
    assert!(s.dropped >= 6000 - 2048 - 256, "{s:?}");
    assert_eq!(s.last_error, Some("queue_full"));
    let started = Instant::now();
    p.shutdown();
    assert!(started.elapsed() < Duration::from_millis(2500), "{:?}", started.elapsed());
}

// ---------------------------------------------------------------- lifecycle

#[test]
fn shutdown_during_a_stalled_export_is_bounded_and_idempotent() {
    let c = Collector::start(vec![Reply::Stall]);
    let p = pipeline(&c.url, &[]);
    for record in every_outcome() {
        p.record(&record);
    }
    let started = Instant::now();
    p.shutdown();
    let first = started.elapsed();
    assert!(first <= Duration::from_millis(2200), "{first:?}");
    p.shutdown();
    assert!(started.elapsed() - first < Duration::from_millis(50));
    assert_eq!(p.status().exporter.state, "stopped");
    let started = Instant::now();
    drop(p);
    assert!(started.elapsed() < Duration::from_millis(50));
}

#[test]
fn a_concurrent_second_shutdown_waits_for_the_first() {
    // A signal arriving while an orderly exit is flushing must not cut the
    // flush short: the second caller returns only when the first is done.
    let c = Collector::start(vec![Reply::Stall]);
    let p = Arc::new(pipeline(&c.url, &[(config::SIGNALS, "traces")]));
    p.record(&every_outcome()[0]);
    let started = Instant::now();
    let first = {
        let p = p.clone();
        std::thread::spawn(move || {
            p.shutdown();
            started.elapsed()
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    p.shutdown();
    let second = started.elapsed();
    let first = first.join().unwrap();
    assert!(second + Duration::from_millis(20) >= first, "{second:?} < {first:?}");
    assert!(second >= Duration::from_millis(1400) && second <= Duration::from_millis(2300));
    assert_eq!(p.status().exporter.state, "stopped");
}

#[test]
fn recording_after_shutdown_is_a_no_op() {
    let c = Collector::ok();
    let p = pipeline(&c.url, &[]);
    p.shutdown();
    let sent = c.requests().len();
    for _ in 0..3000 {
        p.record(&every_outcome()[0]);
    }
    std::thread::sleep(Duration::from_millis(100));
    let s = p.status().exporter;
    assert_eq!((s.state, s.dropped, s.failed), ("stopped", 0, 0));
    assert_eq!(c.requests().len(), sent);
}

#[test]
fn dropping_an_unstopped_pipeline_is_bounded() {
    let c = Collector::start(vec![Reply::Stall]);
    let p = pipeline(&c.url, &[]);
    p.record(&every_outcome()[0]);
    let started = Instant::now();
    drop(p);
    assert!(started.elapsed() <= Duration::from_millis(2200), "{:?}", started.elapsed());
}

#[test]
fn status_before_any_export_is_not_healthy() {
    let c = Collector::ok();
    let p = pipeline(&c.url, &[]);
    let s = p.status();
    assert!(s.export_enabled && s.configuration_valid && s.reason.is_none());
    assert_eq!(s.exporter.state, "starting");
    assert_eq!(
        (s.target, s.protocol, s.environment),
        (Some("otlp"), Some("http/protobuf"), Some("test"))
    );
    assert_eq!(s.trace_ratio, Some(1.0));
    assert!(!s.headers_configured && s.endpoint_source.is_none());
    assert!(!serde_json::to_string(&s).unwrap().contains("endpointSource"));
    // Building the pipeline opens no connection.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(c.connections(), 0);
}

#[test]
fn otel_env_status_names_sources_never_urls_or_headers() {
    let c = Collector::ok();
    let traces = format!("{}/t", c.url);
    let p = Pipeline::start(
        parse(&[
            (config::ENABLED, "1"),
            (config::TARGET, "otel-env"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &c.url),
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &traces),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key=sentinel-otel-header-secret"),
        ])
        .unwrap(),
    )
    .unwrap();
    let json = serde_json::to_value(p.status()).unwrap();
    assert_eq!(json["target"], "otel-env");
    assert_eq!(json["protocol"], "http/protobuf");
    assert_eq!(
        json["endpointSource"],
        serde_json::json!({"traces": "signal", "metrics": "generic"})
    );
    assert_eq!(json["headersConfigured"], true);
    let text = json.to_string();
    assert!(!text.contains("127.0.0.1") && !text.contains("sentinel"), "{text}");
    p.shutdown();
}

#[test]
fn disabled_configuration_builds_nothing() {
    let c = Collector::ok();
    for pairs in [
        vec![(config::ENDPOINT, c.url.as_str())],
        vec![(config::ENABLED, "0"), (config::ENDPOINT, c.url.as_str())],
        vec![
            (config::ENABLED, "1"),
            (config::SDK_DISABLED, "true"),
            (config::ENDPOINT, c.url.as_str()),
        ],
        vec![("OTEL_EXPORTER_OTLP_ENDPOINT", c.url.as_str())],
    ] {
        assert!(parse(&pairs).is_err());
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(c.connections(), 0);
}

// ---------------------------------------------------------------- privacy

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Values that must never appear in an export. The child process below puts
/// each of them somewhere a careless exporter would pick it up.
const SENTINELS: &[&str] = &[
    "sentinel-path/src/main/java/com/example/SecretService.java",
    "com.example.SecretService",
    "SecretService#computeSecret",
    "sentinel-query-text",
    "sentinel-error-message",
    "sentinel-env-value",
    "sentinel-otel-header-secret",
    "sentinel-service-name",
    "sentinel-resource-attr",
    "4bf92f3577b34da6a3ce929d0e0e4736",
];

const CHILD: &str = "JABAR_OTEL_TEST_CHILD_COLLECTOR";
/// When set, the child expects export to be refused with this reason.
const CHILD_EXPECT: &str = "JABAR_OTEL_TEST_CHILD_EXPECT";

/// Runs the real process-wide path — `init_from_env`, `Telemetry::record`,
/// `shutdown` — in a child process whose environment sets every standard
/// OpenTelemetry variable to something that conflicts with the Jabar
/// configuration. The parent's environment is never modified.
#[test]
fn standard_otel_environment_is_ignored() {
    let c = Collector::ok();
    let decoy = Collector::ok();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "process_wide_child", "--nocapture", "--test-threads=1"])
        .env(CHILD, &c.url)
        .env("JABAR_OTEL_ENABLED", "1")
        .env("JABAR_OTEL_ENDPOINT", &c.url)
        .env("JABAR_OTEL_TRACE_RATIO", "1.0")
        .env("JABAR_OTEL_ENVIRONMENT", "test")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &decoy.url)
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", format!("{}/v1/traces", decoy.url))
        .env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", format!("{}/v1/metrics", decoy.url))
        .env("OTEL_EXPORTER_OTLP_HEADERS", "authorization=sentinel-otel-header-secret")
        .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-trace=sentinel-otel-header-secret")
        .env("OTEL_EXPORTER_OTLP_METRICS_HEADERS", "x-metric=sentinel-otel-header-secret")
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
        .env("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip")
        .env("OTEL_EXPORTER_OTLP_TIMEOUT", "1")
        .env("OTEL_SERVICE_NAME", "sentinel-service-name")
        .env("OTEL_RESOURCE_ATTRIBUTES", "host.name=sentinel-resource-attr,path=sentinel-env-value")
        .env("OTEL_TRACES_SAMPLER", "always_off")
        .env("OTEL_TRACES_SAMPLER_ARG", "0")
        .env("OTEL_BSP_MAX_QUEUE_SIZE", "1")
        .env("OTEL_METRIC_EXPORT_INTERVAL", "1")
        .env("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT", "0")
        .env("TRACEPARENT", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
        .env("TRACESTATE", "vendor=sentinel-env-value")
        .env("HTTPS_PROXY", &decoy.url)
        .env("HTTP_PROXY", &decoy.url)
        .env("ALL_PROXY", &decoy.url)
        .env_remove("OTEL_SDK_DISABLED")
        .status()
        .unwrap();
    assert!(status.success());

    assert_eq!(decoy.connections(), 0, "inherited endpoint or proxy was used");
    let requests = c.requests();
    assert!(requests.iter().any(|r| r.path == "/v1/traces"));
    assert!(requests.iter().any(|r| r.path == "/v1/metrics"));
    for r in &requests {
        for (k, v) in &r.headers {
            assert!(!v.contains("sentinel"), "inherited header {k}");
        }
        assert!(
            !["authorization", "x-trace", "x-metric"].iter().any(|h| r.headers.contains_key(*h))
        );
        assert!(!r.headers.contains_key("content-encoding"), "inherited compression");
        for s in SENTINELS {
            assert!(!contains(&r.body, s.as_bytes()), "payload contains {s}");
        }
    }
    let spans: Vec<_> = traces(&c)
        .into_iter()
        .flat_map(|t| t.resource_spans)
        .inspect(|rs| {
            assert_eq!(attrs(&rs.resource.as_ref().unwrap().attributes), expected_resource())
        })
        .flat_map(|rs| rs.scope_spans)
        .flat_map(|ss| ss.spans)
        .collect();
    // always_off was ignored: the configured ratio of 1.0 applies.
    assert_eq!(spans.len(), every_outcome().len());
    for span in &spans {
        assert!(span.parent_span_id.is_empty());
        assert_ne!(hex(&span.trace_id), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert!(span.trace_state.is_empty());
        assert!(!span.attributes.is_empty(), "inherited span limits");
    }
    for m in metrics(&c) {
        for rm in m.resource_metrics {
            assert_eq!(attrs(&rm.resource.unwrap().attributes), expected_resource());
        }
    }
}

/// A child running [`process_wide_child`], with nothing telemetry-related
/// inherited from this process and the decoys a careless exporter would
/// follow: process-start trace context, service identity and proxies.
fn otel_env_child(decoy: &Collector, env: &[(&str, String)]) -> std::process::ExitStatus {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "process_wide_child", "--nocapture", "--test-threads=1"]);
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if key.starts_with("OTEL_") || key.starts_with("JABAR_OTEL_") || key.ends_with("_PROXY") {
            command.env_remove(&*key);
        }
    }
    command
        .env(CHILD, "1")
        .env("JABAR_OTEL_ENABLED", "1")
        .env("JABAR_OTEL_TARGET", "otel-env")
        .env("JABAR_OTEL_TRACE_RATIO", "1.0")
        .env("JABAR_OTEL_ENVIRONMENT", "test")
        .env("OTEL_SERVICE_NAME", "sentinel-service-name")
        .env("OTEL_RESOURCE_ATTRIBUTES", "host.name=sentinel-resource-attr,path=sentinel-env-value")
        .env("TRACEPARENT", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
        .env("TRACESTATE", "vendor=sentinel-env-value")
        .env("HTTPS_PROXY", &decoy.url)
        .env("HTTP_PROXY", &decoy.url)
        .env("ALL_PROXY", &decoy.url)
        .env("NO_PROXY", "")
        // Would sample nothing, but the explicit JABAR ratio takes precedence.
        .env("OTEL_TRACES_SAMPLER", "always_off");
    for (key, value) in env {
        command.env(key, value);
    }
    command.status().unwrap()
}

/// Payloads carry only the fixed resource and no inherited trace context.
fn assert_isolated(requests: &[Captured]) {
    let mut spans = 0;
    for r in requests {
        for s in SENTINELS {
            assert!(!contains(&r.body, s.as_bytes()), "payload contains {s}");
        }
        if r.path.ends_with("traces") {
            for rs in ExportTraceServiceRequest::decode(&r.body[..]).unwrap().resource_spans {
                assert_eq!(attrs(&rs.resource.unwrap().attributes), expected_resource());
                for span in rs.scope_spans.into_iter().flat_map(|ss| ss.spans) {
                    assert!(span.parent_span_id.is_empty() && span.trace_state.is_empty());
                    assert_ne!(hex(&span.trace_id), "4bf92f3577b34da6a3ce929d0e0e4736");
                    spans += 1;
                }
            }
        } else {
            for rm in ExportMetricsServiceRequest::decode(&r.body[..]).unwrap().resource_metrics {
                assert_eq!(attrs(&rm.resource.unwrap().attributes), expected_resource());
            }
        }
    }
    assert_eq!(spans, every_outcome().len());
}

#[test]
fn otel_env_uses_the_generic_endpoint_and_headers() {
    let c = Collector::ok();
    let decoy = Collector::ok();
    let status = otel_env_child(
        &decoy,
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", format!("{}/base/", c.url)),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf".into()),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key=key%20one,x-shared=generic".into()),
            ("OTEL_EXPORTER_OTLP_METRICS_HEADERS", "x-shared=metric".into()),
        ],
    );
    assert!(status.success());
    assert_eq!(decoy.connections(), 0, "a proxy was used");
    let requests = c.requests();
    let mut paths: Vec<_> = requests.iter().map(|r| r.path.as_str()).collect();
    paths.sort();
    paths.dedup();
    assert_eq!(paths, ["/base/v1/metrics", "/base/v1/traces"]);
    for r in &requests {
        let shared = if r.path.ends_with("metrics") { "metric" } else { "generic" };
        assert_eq!(r.headers.get("x-api-key").map(String::as_str), Some("key one"));
        assert_eq!(r.headers.get("x-shared").map(String::as_str), Some(shared));
    }
    assert_isolated(&requests);
}

#[test]
fn otel_env_signal_endpoints_are_used_exactly() {
    let c = Collector::ok();
    let decoy = Collector::ok();
    let status = otel_env_child(
        &decoy,
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", decoy.url.clone()),
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", format!("{}/custom/traces", c.url)),
            ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", format!("{}/custom/metrics", c.url)),
        ],
    );
    assert!(status.success());
    assert_eq!(decoy.connections(), 0, "the generic endpoint or a proxy was used");
    let requests = c.requests();
    assert!(requests.iter().all(|r| r.path.starts_with("/custom/")), "{requests:?}");
    assert!(requests.iter().any(|r| r.path == "/custom/traces"));
    assert!(requests.iter().any(|r| r.path == "/custom/metrics"));
    assert_isolated(&requests);
}

#[test]
fn otel_env_rejects_a_jabar_endpoint_or_headers_file() {
    let c = Collector::ok();
    let decoy = Collector::ok();
    for (key, value) in [
        ("JABAR_OTEL_ENDPOINT", c.url.clone()),
        ("JABAR_OTEL_HEADERS_FILE", "/nonexistent/headers.json".into()),
    ] {
        let status = otel_env_child(
            &decoy,
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", c.url.clone()),
                (key, value),
                (CHILD_EXPECT, "otel_env_conflict".into()),
            ],
        );
        assert!(status.success(), "{key}");
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!((c.connections(), decoy.connections()), (0, 0));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn process_wide_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let status = telemetry::otel::init_from_env();
    if let Some(reason) = std::env::var_os(CHILD_EXPECT) {
        assert!(!status.export_enabled && !status.configuration_valid, "{status:?}");
        assert_eq!(status.reason.map(Reason::as_str), reason.to_str());
        telemetry::Telemetry::new().record(every_outcome().remove(0));
        telemetry::otel::shutdown();
        return;
    }
    assert!(status.export_enabled, "{status:?}");
    assert!(telemetry::otel::is_active());
    let t = telemetry::Telemetry::new();
    for record in every_outcome() {
        t.record(record);
    }
    // The in-process health summary still works alongside export.
    assert!(!t.health().to_json().is_empty());
    telemetry::otel::shutdown();
    assert_eq!(telemetry::otel::status().exporter.state, "stopped");
}
