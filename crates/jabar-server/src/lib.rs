//! The language server: protocol shell, state, and request dispatch.
//!
//! The event loop owns published generations. Workers perform discovery,
//! indexing and cache writes and send their results back for publication.

pub mod analysis;
pub mod bench;
pub mod capabilities;
mod compiler_inputs;
pub mod config;
pub mod documents;
mod freshness;
pub mod handlers;
mod index_cache;
pub mod line_index;
#[cfg(all(
    feature = "otel",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd"
    )
))]
mod otel_signals;
#[cfg(feature = "native-semantic")]
mod semantic;
pub mod server;
mod source;
pub mod uri;

pub use crate::server::{Server, run_server};

use std::io::IsTerminal as _;

use tracing_subscriber::EnvFilter;

/// Sends diagnostics to stderr, since stdout carries the LSP wire protocol and
/// a stray log line there corrupts the session.
///
/// Verbosity comes from `JABAR_LOG` (falling back to `RUST_LOG`), e.g.
/// `JABAR_LOG=jabar_server=debug,telemetry=debug`. The `telemetry` target
/// carries the per-query stream; see that crate's docs on what it may contain.
pub fn init_tracing() {
    let filter = EnvFilter::try_from_env("JABAR_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));

    // Colour only when a human is watching a terminal. An editor collects
    // stderr into a panel that renders none of it, so the escapes arrive as
    // literal `ESC[2m` noise around every field -- which is most of the line.
    let ansi = std::io::stderr().is_terminal();

    // `try_init` rather than `init`: tests and embedders may have set a
    // subscriber already, and failing to log is not worth aborting over.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .with_target(true)
        // Seconds are enough to correlate with an editor action; nanoseconds
        // just made the line longer.
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::new("%H:%M:%S%.3f".to_owned()))
        .try_init();
}

/// Starts OpenTelemetry export for a long-lived process (`jabar --stdio` or
/// the daemon), if compiled in and enabled. Call once, after
/// [`init_tracing`]. Pair with [`stop_telemetry_export`] on every exit path.
///
/// When export is running on Linux, Android, macOS, iOS or FreeBSD, SIGTERM
/// and SIGINT first flush for at most two seconds and then terminate as they
/// would have. Elsewhere they terminate without the flush.
pub fn start_telemetry_export() {
    let status = telemetry::otel::init_from_env();
    // Only the fixed reason code: never the rejected value.
    tracing::info!(
        export = status.export_enabled,
        reason = status.reason.map(telemetry::otel::Reason::as_str),
        "opentelemetry"
    );
    #[cfg(all(
        feature = "otel",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd"
        )
    ))]
    if status.export_enabled {
        otel_signals::install();
    }
}

/// Flushes and stops export within two seconds. A no-op when it never ran.
pub fn stop_telemetry_export() {
    telemetry::otel::shutdown();
}
