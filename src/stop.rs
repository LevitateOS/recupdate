//! Cooperative cancellation (`--stop-on-stdin-close`) matching `recab`'s
//! contract (`tools/recab/src/stop.rs`): a front end stops a privileged run
//! started through `pkexec` by closing its stdin pipe.
//!
//! When armed, a watcher thread blocks reading stdin (bytes are ignored); EOF
//! or read error sets the stop latch, as do `SIGINT`/`SIGTERM`. Active child
//! processes (`recipe`) registered via [`set_child`] are signalled with
//! `SIGTERM` immediately when the latch trips.

use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::error::{classified, error_class, ErrorClass};

pub const MESSAGE: &str = "stopped: what started it asked it to stop";

static ARMED: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);
static CHILD: AtomicU32 = AtomicU32::new(0);

pub fn is_stopped() -> bool {
    STOPPED.load(Ordering::Relaxed)
}

pub fn stopped() -> anyhow::Error {
    classified(ErrorClass::Stopped, MESSAGE)
}

pub fn or_stopped(err: anyhow::Error) -> anyhow::Error {
    if is_stopped() && error_class(&err).is_none() {
        return classified(ErrorClass::Stopped, format!("{MESSAGE} ({err:#})"));
    }
    err
}

pub fn latch() {
    STOPPED.store(true, Ordering::Relaxed);
    let pid = CHILD.load(Ordering::Relaxed);
    if pid != 0 {
        // SAFETY: kill is async-signal-safe; pid is our own active child.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
}

extern "C" fn interrupt(_signal: libc::c_int) {
    latch();
}

pub fn arm_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: sigaction with zeroed struct and async-signal-safe handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupt as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return;
            }
        }
    }
}

pub fn arm() {
    if ARMED.swap(true, Ordering::Relaxed) {
        return;
    }
    arm_signals();
    let _ = std::thread::Builder::new()
        .name("stop-on-stdin-close".into())
        .spawn(|| {
            let stdin = std::io::stdin();
            let mut buf = [0u8; 256];
            loop {
                match stdin.lock().read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            latch();
        });
}

pub fn set_child(pid: Option<u32>) {
    CHILD.store(pid.unwrap_or(0), Ordering::Relaxed);
}

pub fn check() -> anyhow::Result<()> {
    if is_stopped() {
        return Err(stopped());
    }
    Ok(())
}
