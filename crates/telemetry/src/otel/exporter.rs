//! The HTTP side of export: one blocking client shared by both signals.
//!
//! The OTLP exporter builds each request itself, and merges headers from
//! `OTEL_EXPORTER_OTLP_*HEADERS` into it. This client therefore ignores the
//! request's URL and headers entirely and sends only the body, to the URL and
//! with the headers [`super::config`] chose, whichever target chose them.
//!
//! It also owns failure handling. The SDK's own retries are disabled; after a
//! failure every request is skipped until a cooldown expires, so a dead
//! collector costs one short timeout per cooldown instead of a retry storm.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use opentelemetry_http::{HttpClient, HttpError, Request, Response};

use super::ExporterStatus;
use super::config::{Config, Headers};

pub const HTTP_TIMEOUT: Duration = Duration::from_millis(1500);
const COOLDOWN_INITIAL: Duration = Duration::from_secs(30);
const COOLDOWN_MAX: Duration = Duration::from_secs(120);
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

/// Bounded error categories, stored as a `u8` so status never locks.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ErrorKind {
    ConnectionRefused = 1,
    Timeout,
    Tls,
    Http429,
    /// Any other 4xx: usually a wrong path, missing or rejected credentials.
    Http4xx,
    Http5xx,
    InvalidResponse,
    QueueFull,
    ShutdownTimeout,
}

impl ErrorKind {
    fn as_str(self) -> &'static str {
        match self {
            ErrorKind::ConnectionRefused => "connection_refused",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Tls => "tls_error",
            ErrorKind::Http429 => "http_429",
            ErrorKind::Http4xx => "http_4xx",
            ErrorKind::Http5xx => "http_5xx",
            ErrorKind::InvalidResponse => "invalid_response",
            ErrorKind::QueueFull => "queue_full",
            ErrorKind::ShutdownTimeout => "shutdown_timeout",
        }
    }

    fn from_u8(v: u8) -> Option<ErrorKind> {
        use ErrorKind::*;
        Some(match v {
            1 => ConnectionRefused,
            2 => Timeout,
            3 => Tls,
            4 => Http429,
            5 => Http4xx,
            6 => Http5xx,
            7 => InvalidResponse,
            8 => QueueFull,
            9 => ShutdownTimeout,
            _ => return None,
        })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Skip {
    Backoff,
    Deadline,
}

const STATE_STARTING: u8 = 0;
const STATE_HEALTHY: u8 = 1;
const STATE_BACKOFF: u8 = 2;
const STATE_STOPPED: u8 = 3;

/// Exporter counters and state. Everything is an atomic: export threads
/// write, status readers read, nobody waits.
#[derive(Debug)]
pub struct Diagnostics {
    epoch: Instant,
    state: AtomicU8,
    exported: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
    last_error: AtomicU8,
    last_error_at: AtomicU64,
    /// Milliseconds since `epoch` before which requests are skipped.
    cooldown_until: AtomicU64,
    /// The current cooldown step in milliseconds; 0 after a success.
    cooldown: AtomicU64,
    /// Milliseconds since `epoch` after which no request starts. `u64::MAX`
    /// until shutdown begins.
    deadline: AtomicU64,
    jitter_seed: AtomicU64,
}

impl Diagnostics {
    pub fn new() -> Diagnostics {
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
        Diagnostics {
            epoch: Instant::now(),
            state: AtomicU8::new(STATE_STARTING),
            exported: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            last_error: AtomicU8::new(0),
            last_error_at: AtomicU64::new(0),
            cooldown_until: AtomicU64::new(0),
            cooldown: AtomicU64::new(0),
            deadline: AtomicU64::new(u64::MAX),
            jitter_seed: AtomicU64::new(seed | 1),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    pub fn status(&self) -> ExporterStatus {
        let at = self.last_error_at.load(Ordering::Relaxed);
        ExporterStatus {
            state: match self.state.load(Ordering::Relaxed) {
                STATE_HEALTHY => "healthy",
                STATE_BACKOFF => "backoff",
                STATE_STOPPED => "stopped",
                _ => "starting",
            },
            exported: self.exported.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            last_error: ErrorKind::from_u8(self.last_error.load(Ordering::Relaxed))
                .map(ErrorKind::as_str),
            last_error_at: (at != 0).then_some(at),
        }
    }

    pub fn note_error(&self, kind: ErrorKind) {
        self.last_error.store(kind as u8, Ordering::Relaxed);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_secs().max(1));
        self.last_error_at.store(now, Ordering::Relaxed);
    }

    pub fn note_dropped(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
    }

    /// Starts the shutdown clock: requests after `budget` are skipped, and
    /// requests before it are cut short to fit.
    pub fn begin_shutdown(&self, budget: Duration) {
        let deadline = self.now_ms().saturating_add(budget.as_millis() as u64);
        self.deadline.fetch_min(deadline, Ordering::Relaxed);
    }

    pub fn shutting_down(&self) -> bool {
        self.deadline.load(Ordering::Relaxed) != u64::MAX
    }

    pub fn stopped(&self) {
        self.state.store(STATE_STOPPED, Ordering::Relaxed);
    }

    /// How long the next request may take, or why it must be skipped.
    fn admit(&self) -> Result<Duration, Skip> {
        let now = self.now_ms();
        let deadline = self.deadline.load(Ordering::Relaxed);
        if now >= deadline {
            return Err(Skip::Deadline);
        }
        // Backoff does not apply to the final flush; only the deadline does.
        if deadline == u64::MAX && now < self.cooldown_until.load(Ordering::Relaxed) {
            return Err(Skip::Backoff);
        }
        Ok(HTTP_TIMEOUT.min(Duration::from_millis(deadline - now)))
    }

    fn set_state(&self, state: u8) {
        let _ = self.state.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |s| {
            (s != STATE_STOPPED).then_some(state)
        });
    }

    fn succeeded(&self) {
        self.exported.fetch_add(1, Ordering::Relaxed);
        self.cooldown.store(0, Ordering::Relaxed);
        self.cooldown_until.store(0, Ordering::Relaxed);
        self.set_state(STATE_HEALTHY);
    }

    fn failed(&self, kind: ErrorKind, retry_after: Option<Duration>) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        self.note_error(kind);
        self.set_state(STATE_BACKOFF);
        // Both signals share one cooldown. Only the first failure of an
        // outage escalates it; another export that was already in flight
        // fails into the same cooldown instead of doubling it.
        let now = self.now_ms();
        let until = self.cooldown_until.load(Ordering::Relaxed);
        if now < until {
            return;
        }
        let step = match self.cooldown.load(Ordering::Relaxed) {
            0 => COOLDOWN_INITIAL,
            ms => (Duration::from_millis(ms) * 2).min(COOLDOWN_MAX),
        };
        // A server-requested delay replaces the backoff, within the same cap.
        let wait = match retry_after {
            Some(d) => d.min(COOLDOWN_MAX),
            None => self.jitter(step),
        };
        let next = now + wait.as_millis() as u64;
        if self
            .cooldown_until
            .compare_exchange(until, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.cooldown.store(step.as_millis() as u64, Ordering::Relaxed);
        }
    }

    /// `d` scaled by a factor in [0.8, 1.2).
    fn jitter(&self, d: Duration) -> Duration {
        // xorshift64; spreading retries only needs to be unpredictable enough
        // that many clients do not line up.
        let mut x = self.jitter_seed.load(Ordering::Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.jitter_seed.store(x, Ordering::Relaxed);
        let permille = 800 + x % 400;
        d * permille as u32 / 1000
    }
}

/// The blocking OTLP/HTTP client. Shared by the trace and metric exporters.
pub struct Transport {
    agent: ureq::Agent,
    diag: Arc<Diagnostics>,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport").finish_non_exhaustive()
    }
}

impl Transport {
    pub fn new(config: &Config, diag: Arc<Diagnostics>) -> Transport {
        // ring rather than aws-lc-rs keeps the build free of a C toolchain
        // dependency. Its only gap is post-quantum key exchange, which
        // short-lived operational counters do not need.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider);
        if let Some(ca) = &config.ca {
            let certs: Vec<_> =
                ca.iter().map(|der| ureq::tls::Certificate::from_der(der).to_owned()).collect();
            tls = tls.root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
        }
        let agent = ureq::Agent::config_builder()
            .tls_config(tls.build())
            // Proxies come from the environment; ignore them like every other
            // inherited setting. Redirects are never followed.
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .https_only(config.endpoint.https)
            .user_agent("jabar-lsp")
            .timeout_global(Some(HTTP_TIMEOUT))
            .build()
            .new_agent();
        Transport { agent, diag }
    }

    /// Sends one OTLP body to `url`.
    fn post(
        &self,
        url: &str,
        headers: &Headers,
        body: &[u8],
        timeout: Duration,
    ) -> Result<(), (ErrorKind, Option<Duration>)> {
        let mut request = self
            .agent
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .content_type("application/x-protobuf");
        for (name, value) in &headers.0 {
            request = request.header(name, value);
        }
        let mut response = request.send(body).map_err(|e| (classify(&e), None))?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        // Read the body so the connection can be reused, but never keep it:
        // a collector's error text is not ours to log.
        let body = response.body_mut().with_config().limit(MAX_RESPONSE_BYTES).read_to_vec();
        match status {
            200..=299 if body.is_ok() => Ok(()),
            429 => Err((ErrorKind::Http429, retry_after)),
            400..=499 => Err((ErrorKind::Http4xx, None)),
            500..=599 => Err((ErrorKind::Http5xx, retry_after)),
            _ => Err((ErrorKind::InvalidResponse, None)),
        }
    }

    /// Sends one body, taking at most `limit` and never past the deadline.
    fn send(
        &self,
        url: &str,
        headers: &Headers,
        limit: Duration,
        body: &[u8],
    ) -> Result<(), HttpError> {
        let timeout = match self.diag.admit() {
            Ok(timeout) => timeout.min(limit),
            Err(skip) => {
                self.diag.note_dropped(1);
                if skip == Skip::Deadline {
                    self.diag.note_error(ErrorKind::ShutdownTimeout);
                }
                return Err("export skipped".into());
            }
        };
        match self.post(url, headers, body, timeout) {
            Ok(()) => {
                self.diag.succeeded();
                Ok(())
            }
            Err((kind, retry_after)) => {
                self.diag.failed(kind, retry_after);
                Err(kind.as_str().into())
            }
        }
    }
}

fn classify(error: &ureq::Error) -> ErrorKind {
    match error {
        ureq::Error::Timeout(_) => ErrorKind::Timeout,
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::TlsRequired => ErrorKind::Tls,
        ureq::Error::Io(e) if e.kind() == std::io::ErrorKind::TimedOut => ErrorKind::Timeout,
        ureq::Error::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => ErrorKind::Tls,
        // Refused, unreachable and unresolvable all mean nothing is listening
        // where we were told to send.
        ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            ErrorKind::ConnectionRefused
        }
        _ => ErrorKind::InvalidResponse,
    }
}

/// One signal's view of the shared transport: its URL, headers and timeout.
#[derive(Debug, Clone)]
pub struct SignalClient {
    pub transport: Arc<Transport>,
    pub url: Arc<str>,
    pub headers: Arc<Headers>,
    pub timeout: Duration,
}

#[async_trait::async_trait]
impl HttpClient for SignalClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        // The request's URI and headers are deliberately ignored; see the
        // module docs. This blocks the calling SDK worker thread, which is
        // what the thread-based batch processor and periodic reader expect.
        self.transport.send(&self.url, &self.headers, self.timeout, request.body())?;
        Ok(Response::builder().status(200).body(Bytes::new())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_grows_with_jitter_and_caps() {
        let d = Diagnostics::new();
        assert_eq!(d.status().state, "starting");
        d.failed(ErrorKind::ConnectionRefused, None);
        let first = d.cooldown_until.load(Ordering::Relaxed);
        assert!((24_000..=36_000).contains(&first), "{first}");
        for _ in 0..10 {
            // Each failure after the cooldown expired escalates it.
            d.cooldown_until.store(0, Ordering::Relaxed);
            d.failed(ErrorKind::Http5xx, None);
        }
        assert_eq!(d.cooldown.load(Ordering::Relaxed), 120_000);
        let until = d.cooldown_until.load(Ordering::Relaxed) - d.now_ms();
        assert!(until <= 144_000, "{until}");
        assert_eq!(d.status().state, "backoff");
        assert_eq!(d.status().last_error, Some("http_5xx"));
        assert_eq!(d.admit(), Err(Skip::Backoff));
        d.succeeded();
        assert_eq!(d.status().state, "healthy");
        assert!(d.admit().is_ok());
    }

    #[test]
    fn concurrent_failures_of_one_outage_escalate_once() {
        let d = Diagnostics::new();
        d.failed(ErrorKind::ConnectionRefused, None);
        let until = d.cooldown_until.load(Ordering::Relaxed);
        // The other signal's export, already in flight, fails too.
        d.failed(ErrorKind::ConnectionRefused, None);
        assert_eq!(d.cooldown.load(Ordering::Relaxed), 30_000);
        assert_eq!(d.cooldown_until.load(Ordering::Relaxed), until);
        assert_eq!(d.status().failed, 2);
    }

    #[test]
    fn error_codes_round_trip() {
        use ErrorKind::*;
        for kind in [
            ConnectionRefused,
            Timeout,
            Tls,
            Http429,
            Http4xx,
            Http5xx,
            InvalidResponse,
            QueueFull,
            ShutdownTimeout,
        ] {
            assert_eq!(ErrorKind::from_u8(kind as u8), Some(kind));
        }
        assert_eq!(ErrorKind::from_u8(0), None);
    }

    #[test]
    fn retry_after_is_respected_within_the_cap() {
        let d = Diagnostics::new();
        d.failed(ErrorKind::Http429, Some(Duration::from_secs(3600)));
        assert!(d.cooldown_until.load(Ordering::Relaxed) <= d.now_ms() + 120_000);
        let d = Diagnostics::new();
        d.failed(ErrorKind::Http429, Some(Duration::from_secs(2)));
        assert!(d.cooldown_until.load(Ordering::Relaxed) <= d.now_ms() + 2_000);
    }

    #[test]
    fn shutdown_deadline_bounds_requests() {
        let d = Diagnostics::new();
        d.begin_shutdown(Duration::from_millis(400));
        assert!(d.admit().unwrap() <= Duration::from_millis(400));
        d.begin_shutdown(Duration::ZERO);
        assert_eq!(d.admit(), Err(Skip::Deadline));
        // Backoff does not block the final flush; only the deadline does.
        let d = Diagnostics::new();
        d.failed(ErrorKind::Timeout, None);
        d.begin_shutdown(Duration::from_secs(2));
        assert!(d.admit().is_ok());
    }

    #[test]
    fn stopped_is_final() {
        let d = Diagnostics::new();
        d.stopped();
        d.succeeded();
        d.failed(ErrorKind::Timeout, None);
        assert_eq!(d.status().state, "stopped");
    }
}
