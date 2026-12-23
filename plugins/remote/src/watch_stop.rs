//! Ends the artifact watcher on SIGTERM or SIGINT, also while it waits for a host that says nothing.
//!
//! The signal ends the watcher's ssh session, so a blocked read or write returns at once. It goes to
//! that one process and not to the watcher's process group: a proxy command of the shared
//! ControlMaster connection stays in the group, and every open remote pane depends on it.

use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static SESSION: AtomicI32 = AtomicI32::new(NO_SESSION);

const NO_SESSION: libc::pid_t = 0;

extern "C" fn stop(_signal: libc::c_int) {
    REQUESTED.store(true, Ordering::SeqCst);
    terminate_session();
}

fn terminate_session() {
    let session = SESSION.load(Ordering::SeqCst);
    if session != NO_SESSION {
        // SAFETY: `kill` is async-signal-safe, and `release` forgets a session before it is reaped,
        // so this is still the watcher's own child.
        unsafe { libc::kill(session, libc::SIGTERM) };
    }
}

pub fn install_signal_handlers() {
    // SAFETY: a zeroed `sigaction` is valid, and the handler only touches atomics and calls `kill`.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = stop as *const () as usize;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// From now on a stop ends `session` too, also one that was requested while it started.
pub fn hold(session: &Child) {
    SESSION.store(session.id() as libc::pid_t, Ordering::SeqCst);
    if requested() {
        terminate_session();
    }
}

/// Forgets the session. Call it before reaping the process, when its pid can be given to another.
pub fn release() {
    SESSION.store(NO_SESSION, Ordering::SeqCst);
}
