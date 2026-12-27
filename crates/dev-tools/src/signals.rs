//! SIGINT/SIGTERM tracking for the streaming relays.
//!
//! A signal handler only stores the signal number in an atomic; the blocking
//! I/O loops poll it between chunks (or on a short `recv_timeout`) and then
//! shut down cleanly, using the same exit codes as the Node scripts
//! (`130` for SIGINT, `143` for SIGTERM).

use std::sync::atomic::{AtomicI32, Ordering};

static PENDING: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn handle(signal: libc::c_int) {
    PENDING.store(signal, Ordering::SeqCst);
}

/// Install handlers for SIGINT and SIGTERM. No-op outside Unix.
#[cfg(unix)]
pub fn install() {
    // SAFETY: `sigaction` with a zeroed mask, no flags and a handler that only
    // performs an atomic store (async-signal-safe) is the standard pattern.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
pub fn install() {}

/// The signal received so far, if any.
pub fn pending() -> Option<i32> {
    match PENDING.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// Conventional shell exit code for a terminating signal.
pub fn exit_code(signal: i32) -> i32 {
    #[cfg(unix)]
    match signal {
        libc::SIGINT => return 130,
        libc::SIGTERM => return 143,
        _ => {}
    }
    let _ = signal;
    1
}
