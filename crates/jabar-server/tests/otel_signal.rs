//! SIGTERM with export running: a bounded flush, then death by the signal.
//! Runs the real binary against a loopback collector.
#![cfg(all(feature = "otel", any(target_os = "linux", target_os = "macos")))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Records request paths; answers 200, or never answers when `stall`.
fn collector(stall: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = paths.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let _ = reader.read_exact(&mut vec![0; len]);
                seen.lock().unwrap().push(line.split_whitespace().nth(1).unwrap_or("").into());
                if stall {
                    std::thread::sleep(Duration::from_secs(30));
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            });
        }
    });
    (url, paths)
}

fn send(child: &mut Child, message: Value) {
    let body = message.to_string();
    let stdin = child.stdin.as_mut().unwrap();
    write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stdin.flush().unwrap();
}

fn wait_response(stdout: &mut BufReader<ChildStdout>, id: i64) {
    loop {
        let mut len = 0;
        loop {
            let mut h = String::new();
            assert_ne!(stdout.read_line(&mut h).unwrap(), 0, "server closed stdout");
            if h.trim().is_empty() {
                break;
            }
            if let Some(v) = h.strip_prefix("Content-Length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; len];
        stdout.read_exact(&mut body).unwrap();
        let message: Value = serde_json::from_slice(&body).unwrap();
        if message["id"] == json!(id) {
            return;
        }
    }
}

/// Starts `jabar --stdio` with export on and records one operation.
fn start(url: &str) -> (Child, BufReader<ChildStdout>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_jabar"));
    command
        .arg("--stdio")
        .current_dir(dir.path())
        .env("JABAR_OTEL_ENABLED", "1")
        .env("JABAR_OTEL_ENDPOINT", url)
        .env("JABAR_OTEL_TRACE_RATIO", "1.0")
        .env("JABAR_OTEL_ENVIRONMENT", "test")
        .env_remove("JABAR_OTEL_TARGET")
        .env_remove("OTEL_SDK_DISABLED")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"processId": null, "capabilities": {}, "rootUri": null}}),
    );
    wait_response(&mut stdout, 1);
    send(&mut child, json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
    // Refused for lack of an index, but still recorded as an operation.
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/definition",
               "params": {"textDocument": {"uri": "file:///nowhere/A.java"},
                          "position": {"line": 0, "character": 0}}}),
    );
    wait_response(&mut stdout, 2);
    (child, stdout, dir)
}

fn terminate(child: &Child) {
    // SAFETY: kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) }, 0);
}

fn wait(child: &mut Child, limit: Duration) -> ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            panic!("still running after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sigterm_flushes_then_terminates_by_the_signal() {
    let (url, paths) = collector(false);
    let (mut child, _stdout, _dir) = start(&url);
    let started = Instant::now();
    // A burst: the handler never blocks, and only the first one acts.
    for _ in 0..3 {
        terminate(&child);
    }
    let status = wait(&mut child, Duration::from_secs(5));
    assert!(started.elapsed() < Duration::from_millis(2500), "{:?}", started.elapsed());
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    let paths = paths.lock().unwrap().clone();
    assert!(paths.iter().any(|p| p == "/v1/traces"), "{paths:?}");
    assert!(paths.iter().any(|p| p == "/v1/metrics"), "{paths:?}");
}

#[test]
fn sigterm_during_an_orderly_exit_waits_for_its_flush() {
    let (url, paths) = collector(true);
    let (mut child, _stdout, _dir) = start(&url);
    // End of input: the server exits and starts its own final flush, which
    // stalls against this collector until the two-second budget runs out.
    drop(child.stdin.take());
    let started = Instant::now();
    while paths.lock().unwrap().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(5), "flush never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let flushing = Instant::now();
    terminate(&child);
    wait(&mut child, Duration::from_secs(5));
    // Not cut short by the signal, and still bounded.
    let lived = flushing.elapsed();
    assert!(lived >= Duration::from_millis(1000), "{lived:?}");
    assert!(started.elapsed() < Duration::from_millis(3000), "{:?}", started.elapsed());
}
