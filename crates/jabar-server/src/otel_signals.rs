//! A bounded telemetry flush on SIGTERM and SIGINT.
//!
//! Installed only while export is running. The handler does one
//! async-signal-safe thing — write the signal number to a pipe — and a
//! normal thread does the rest: flush for at most two seconds, restore the
//! default disposition and re-raise, so the process still dies by the signal
//! and its parent sees the same exit status as before.

use std::fs::File;
use std::io::Read as _;
use std::os::fd::FromRawFd as _;
use std::sync::atomic::{AtomicI32, Ordering};

static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    let fd = WRITE_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = signal as u8;
    // SAFETY: write(2) is async-signal-safe; errno is saved and restored so
    // the interrupted code does not observe a change.
    unsafe {
        let errno = errno_location();
        let saved = *errno;
        libc::write(fd, (&byte as *const u8).cast(), 1);
        *errno = saved;
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

pub(crate) fn install() {
    let mut fds = [-1; 2];
    // SAFETY: `fds` has room for the two descriptors pipe(2) writes.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        // SAFETY: fd was just returned by pipe(2). Close-on-exec keeps the
        // pipe out of build tools the daemon spawns.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: as above. The handler must never block: once the reader has
    // taken the first byte nobody drains the pipe, and a burst of signals
    // would otherwise fill it and stall whichever thread received one.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    // SAFETY: fds[0] is an open descriptor owned by nothing else.
    let mut reader = unsafe { File::from_raw_fd(fds[0]) };
    let spawned = std::thread::Builder::new().name("jabar-otel-signal".into()).spawn(move || {
        let mut byte = [0u8; 1];
        if reader.read_exact(&mut byte).is_err() {
            return;
        }
        let signal = libc::c_int::from(byte[0]);
        // Waits for a shutdown already running on another path, so the flush
        // it started is not cut short by the re-raise below.
        crate::stop_telemetry_export();
        // SAFETY: restoring the default action and raising the signal again
        // is the documented way to terminate "as if" unhandled.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
            libc::_exit(128 + signal);
        }
    });
    if spawned.is_err() {
        // SAFETY: fds[1] is still open and owned here.
        unsafe { libc::close(fds[1]) };
        return;
    }
    WRITE_FD.store(fds[1], Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: a zeroed sigaction is a valid starting point; the handler
        // only performs async-signal-safe operations.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}
