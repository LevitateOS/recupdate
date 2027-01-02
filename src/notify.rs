//! `recupdate notify-user`: one desktop notification per new serial per user, one per state of this
//! computer that waits for the person (`states::Computer::notice`), one per new channel warning (a stale channel or a refused one), and one per program the after-update
//! check of a new release found broken (`recupdate after-update`). Then `recipe notify-user` tells of
//! program updates.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::release::State;
use crate::states::{self, Begun, Computer, Facts};

fn memory_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("recupdate")
}

fn memory_file() -> PathBuf {
    memory_dir().join("last-notified")
}

/// The last channel warning this user was shown (its reason, or the refusal's text).
fn warning_memory_file() -> PathBuf {
    memory_dir().join("last-warning")
}

/// The last support warning this user was shown, remembered separately
/// from the channel warning: a broken channel must not suppress the
/// support notice (that is exactly when "update to stay supported"
/// matters), and flipping between the two must not re-notify either.
fn support_memory_file() -> PathBuf {
    memory_dir().join("last-support-warning")
}

/// Show `title`/`body` unless `memory` already holds `key`.
fn notify_once(memory: &PathBuf, key: &str, title: &str, body: &str) -> Result<()> {
    if fs::read_to_string(memory).ok().as_deref().map(str::trim) == Some(key) {
        return Ok(());
    }
    send(title, body)?;
    fs::create_dir_all(memory_dir())?;
    fs::write(memory, format!("{key}\n"))
        .with_context(|| format!("writing {}", memory.display()))?;
    Ok(())
}

/// One notification per new stale reason or channel error in the report,
/// and independently one when the release line's support is ending or
/// has ended.
fn warn(report: &serde_json::Value) -> Result<()> {
    let channel = &report["channel"];
    if let Some(error) = channel["error"].as_str() {
        notify_once(
            &warning_memory_file(),
            &format!("error: {error}"),
            "The update channel could not be verified",
            &format!(
                "{error}. Updates are not shown until this is solved; see {}",
                crate::trust::channel_help_url()
            ),
        )?;
    } else if let Some(reason) = channel["stale"]["reason"].as_str() {
        notify_once(
            &warning_memory_file(),
            &format!("stale: {reason}"),
            "The update channel is out of date",
            channel["stale"]["message"].as_str().unwrap_or(reason),
        )?;
    }
    // The support state is a local fact (os-release and today's date): read here, not from
    // the report, which may be old, from a machine that is offline, or not written at all.
    // The report's own state is the fallback when os-release cannot be read.
    let local = crate::check::local_support().unwrap_or_else(|| {
        let state = report["support_state"]
            .as_str()
            .filter(|state| *state == "ending" || *state == "ended")?;
        let state = if state == "ending" { "ending" } else { "ended" };
        Some((
            state,
            report["support_end"].as_str().unwrap_or("").to_owned(),
        ))
    });
    if let Some((state, end)) = local {
        let end = end.as_str();
        let (title, verb) = if state == "ending" {
            ("Support for this release line is ending", "ends")
        } else {
            ("Support for this release line has ended", "ended")
        };
        notify_once(
            &support_memory_file(),
            &format!("support: {state}:{end}"),
            title,
            &format!(
                "Support for this release line {verb} on {end}. Update to the latest release to stay supported."
            ),
        )?;
    }
    Ok(())
}

/// Quote a string as a GVariant text literal.
fn gv(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The serial whose after-update notices this user was shown.
fn after_update_memory_file() -> PathBuf {
    memory_dir().join("after-update-notified")
}

/// One notification per entry of the after-update check of a release this user has not seen
/// (`recupdate after-update`): a program that needs a library the new base no longer has. Only
/// a report of the installed serial is shown, and the release counts as seen only when at least
/// one notification was shown.
fn after_update() -> Result<()> {
    let Some(report) = crate::after_update::read_report() else {
        return Ok(());
    };
    // A report left from an earlier release (the check of this one has not run yet) is not shown.
    // Nor is one of a release that is only partly installed: finishing it installs the programs
    // again, and the check is made again then.
    if report.entries.is_empty()
        || !crate::after_update::is_checked(report.serial)
        || report.serial != crate::release::installed()?.serial
    {
        return Ok(());
    }
    let memory = after_update_memory_file();
    if fs::read_to_string(&memory)
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        == Some(report.serial)
    {
        return Ok(());
    }
    let mut shown = 0;
    for entry in &report.entries {
        match send(
            &format!("'{}' needs attention after the update", entry.package),
            &entry.message(),
        ) {
            Ok(()) => shown += 1,
            Err(error) => eprintln!(
                "recupdate: notify-user: the notice for '{}' was not shown: {error:#}",
                entry.package
            ),
        }
    }
    // Nothing shown (no notification service in this session): the next session tries again.
    if shown == 0 {
        return Ok(());
    }
    fs::create_dir_all(memory_dir())?;
    fs::write(&memory, format!("{}\n", report.serial))
        .with_context(|| format!("writing {}", memory.display()))?;
    Ok(())
}

pub fn run() -> Result<()> {
    let own = releases();
    // Program updates are Recipe's to tell of, whatever became of these.
    if let Some(recipe) = crate::util::which("recipe") {
        match Command::new(recipe).arg("notify-user").status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("recupdate: notify-user: Recipe's notice of program updates ended with {status}")
            }
            Err(error) => {
                eprintln!("recupdate: notify-user: Recipe's notice was not started: {error}")
            }
        }
    }
    own
}

/// What there is to tell of system releases.
fn releases() -> Result<()> {
    // One failed notification must not stop the others: log it and carry on.
    if let Err(error) = after_update() {
        eprintln!("recupdate: notify-user: the after-update notices were not shown: {error:#}");
    }
    let path = crate::check::state_dir().join("available.json");
    let report: serde_json::Value = match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(report) => report,
            Err(error) => {
                // The support warning does not depend on the report: show it, then fail as before.
                if let Err(e) = warn(&serde_json::Value::Null) {
                    eprintln!("recupdate: notify-user: the channel warning was not shown: {e:#}");
                }
                return Err(error).with_context(|| format!("{} is not JSON", path.display()));
            }
        },
        Err(_) => serde_json::Value::Null, // no check has run yet
    };
    if let Err(error) = warn(&report) {
        eprintln!("recupdate: notify-user: the channel warning was not shown: {error:#}");
    }
    let name = crate::release::os_release()
        .map(|o| o.name)
        .unwrap_or_else(|_| "The system".into());
    // The A/B marker decides, never whether /usr/bin/recab exists: every base carries it.
    let (app, command) = if crate::boot::ab_fact().ok().flatten().is_some() {
        ("the Recab app", "recab update")
    } else {
        ("the updater", "recupdate apply")
    };
    let installed = crate::release::installed()?;
    let state = if crate::after_update::is_checked_matching_receipt(installed.serial) {
        State::completed(installed.serial)
    } else {
        crate::release::state(&installed)
    };
    // Worked out here, not read from the report: that may be from before the last start, and the
    // boot job that brings it up to date may still run when the first person logs in.
    let facts = Facts::read();
    let computer = states::computer(&facts, &installed, &state);
    let newer =
        states::newer(&report, &installed).filter(|serial| match (computer, &facts.begun) {
            // Not news while it is being installed, or when finishing the update brings it.
            (Computer::Installing, _) => false,
            (_, Begun::Recorded(intent)) => *serial > intent.serial,
            (_, Begun::No | Begun::Unreadable) => true,
        });
    let begun = match &facts.begun {
        Begun::Recorded(intent) => intent.serial,
        Begun::No | Begun::Unreadable => installed.serial,
    };
    // Where this user's memory of it is; a release told of as new is told of again when it is
    // partly installed.
    let (memory, key) = match computer {
        Computer::Installing | Computer::Settled => ("", String::new()),
        Computer::CutOffFiles => ("last-cut-off", format!("{begun} files")),
        Computer::CutOffBoot => ("last-cut-off", format!("{begun} boot")),
        Computer::PartlyInstalled => ("last-notified", format!("{} unfinished", installed.serial)),
        Computer::FallbackKernel => (
            "last-fallback",
            format!(
                "{} {}",
                installed.serial,
                facts.fallback_kernel.as_deref().unwrap_or("")
            ),
        ),
        Computer::RestartDue => ("last-restart", installed.serial.to_string()),
    };
    // Installing the newer release finishes a partly installed one too.
    let told_by_newer = computer == Computer::PartlyInstalled && newer.is_some();
    let notice = computer
        .notice(&name, &installed.version, app, command)
        .filter(|_| !told_by_newer);
    if let Some((title, body)) = notice {
        if let Err(error) = notify_once(&memory_dir().join(memory), &key, &title, &body) {
            eprintln!("recupdate: notify-user: the notice \"{title}\" was not shown: {error:#}");
        }
    }
    if let Some(serial) = newer {
        // Suppress duplicate "available" notice when A/B already staged this serial (or newer).
        let staged_serial = crate::check::staged_in_other()
            .and_then(|v| v["serial"].as_u64())
            .or_else(|| report["staged_in_other"]["serial"].as_u64());
        if staged_serial.is_some_and(|s| s >= serial) {
            return Ok(());
        }
        let version = report["available"]["version"].as_str().unwrap_or("");
        notify_once(
            &memory_file(),
            &serial.to_string(),
            &format!("{name} {version} is available"),
            &format!("Open {app} to update."),
        )?;
    }
    Ok(())
}

fn send(title: &str, body: &str) -> Result<()> {
    // At a login the desktop may not show notifications yet: try again for a while.
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let mut command = if crate::util::which("notify-send").is_some() {
            let mut command = Command::new("notify-send");
            command.args([
                "-a",
                "recupdate",
                "-i",
                "system-software-update",
                title,
                body,
            ]);
            command
        } else if crate::util::which("gdbus").is_some() {
            let mut command = Command::new("gdbus");
            command.args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.Notifications",
                "--object-path",
                "/org/freedesktop/Notifications",
                "--method",
                "org.freedesktop.Notifications.Notify",
                "recupdate",
                "0",
                "system-software-update",
                &gv(title),
                &gv(body),
                "[]",
                "{}",
                "-1",
            ]);
            command
        } else {
            bail!("neither notify-send nor gdbus is installed; cannot show the notification");
        };
        let output = command
            .output()
            .context("running the notification program")?;
        if output.status.success() {
            return Ok(());
        }
        if Instant::now() >= end {
            bail!(
                "the notification program failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
