//! Shutdown/sleep/idle inhibitor lock during root mutation.
//!
//! Uses `systemd-inhibit` when running under systemd; silently degrades to a
//! no-op on OpenRC, minimal containers, or systems without `systemd-inhibit`.

use std::path::Path;
use std::process::{Child, Command, Stdio};

pub struct Inhibitor {
    child: Option<Child>,
}

impl Inhibitor {
    pub fn acquire(why: &str) -> Self {
        if !Path::new("/run/systemd/system").exists() {
            return Self { child: None };
        }
        let Some(bin) = crate::util::which("systemd-inhibit") else {
            return Self { child: None };
        };
        let child = Command::new(bin)
            .args([
                "--what=shutdown:sleep:idle",
                "--who=recupdate",
                &format!("--why={why}"),
                "--mode=block",
                "cat",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        Self { child }
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
