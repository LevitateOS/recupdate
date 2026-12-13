//! `recupdate check` and `recupdate notice`.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;

pub const DEFAULT_STATE_DIR: &str = "/var/lib/recupdate";

pub fn state_dir() -> PathBuf {
    crate::util::env_path("RECUPDATE_STATE_DIR", DEFAULT_STATE_DIR)
}

/// The answer of one check, in the JSON shape of section 10.
pub fn report() -> Result<Value> {
    let os = crate::release::os_release()?;
    let installed = crate::release::installed()?;
    // `check` runs unprivileged: an unreadable settings file counts as on (it only gates
    // `notice`, which runs as root and reports the fault).
    let automatic = crate::release::automatic_check(true)?;
    let channel = crate::release::load_channel(crate::trust::Need::BestEffort)?;
    Ok(build_report(&os, &installed, &channel, automatic))
}

/// How the declared support end (`SUPPORT_END`) stands today: `"ok"`, `"ending"`
/// (30 days or less left) or `"ended"`; `None` when the variant declares none
/// or the date is not `YYYY-MM-DD`. The policy is in docs/support-policy.md.
fn support_state(os: &crate::release::OsRelease) -> Option<&'static str> {
    let end = os.support_end.as_deref()?;
    let mut parts = end.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let left = crate::util::days_from_civil(year, month, day)
        - crate::util::now_secs().div_euclid(86_400);
    Some(if left < 0 {
        "ended"
    } else if left <= 30 {
        "ending"
    } else {
        "ok"
    })
}

/// The report of section 10 from the three things a check reads, and whether the automatic
/// check is on.
fn build_report(
    os: &crate::release::OsRelease,
    installed: &crate::release::Installed,
    channel: &crate::release::Verified,
    automatic: bool,
) -> Value {
    let m = &channel.manifest;
    let available = if m.serial > installed.serial {
        json!({
            "version": m.version,
            "serial": m.serial,
            "date": m.date,
            "notes": m.notes,
            "download_bytes": m.download_bytes(),
        })
    } else {
        Value::Null
    };
    // An apply that began changing the system and did not finish (`recupdate apply` finishes
    // it). An unreadable record counts as one: apply reports what is wrong with it.
    let interrupted = match crate::apply::read_intent() {
        Ok(Some(intent)) => json!({ "version": intent.version, "serial": intent.serial }),
        Ok(None) => Value::Null,
        Err(_) => json!({ "version": "", "serial": 0 }),
    };
    json!({
        "schema": 1,
        "os": os.id,
        "installed": { "version": installed.version, "serial": installed.serial },
        "available": available,
        "interrupted": interrupted,
        "automatic": automatic,
        "support_end": os.support_end,
        "support_state": support_state(os),
        "checked_at": crate::util::now_rfc3339(),
        "channel": channel.freshness.as_ref().map(|f| f.to_json()),
        "revocations": channel.revocations,
        "revocation_list": { "date": channel.list_date, "notes": channel.revocation_notes },
    })
}

/// The report of a channel that downloaded and was refused: no `available`, and the one-line
/// reason in `channel.error`.
fn rejected_report(
    os: &crate::release::OsRelease,
    installed: &crate::release::Installed,
    error: &anyhow::Error,
    automatic: bool,
) -> Value {
    let line = format!("{error:#}").replace('\n', " ");
    json!({
        "schema": 1,
        "os": os.id,
        "installed": { "version": installed.version, "serial": installed.serial },
        "available": null,
        "interrupted": null,
        "automatic": automatic,
        "support_end": os.support_end,
        "support_state": support_state(os),
        "checked_at": crate::util::now_rfc3339(),
        "channel": { "error": line },
        "revocations": "unchecked",
    })
}

/// The stale warning's text in a report, if any.
pub fn stale_message(report: &Value) -> Option<&str> {
    report["channel"]["stale"]["message"].as_str()
}

pub fn check(json: bool) -> Result<()> {
    let report = report()?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        if report["automatic"] == false {
            println!(
                "Automatic checks are off ({}: check = off); this check was asked for.",
                crate::release::config_path().display()
            );
        }
        if let Some(message) = stale_message(&report) {
            println!("{message}");
        }
        match report["support_state"].as_str() {
            Some("ending") => println!(
                "Support for this release line ends on {}; update to the latest release to stay supported.",
                report["support_end"].as_str().unwrap_or("")
            ),
            Some("ended") => println!(
                "Support for this release line ended on {}; update to the latest release to stay supported.",
                report["support_end"].as_str().unwrap_or("")
            ),
            _ => {}
        }
        if report["revocations"] == "unchecked" {
            println!(
                "The list of withdrawn release keys could not be checked online; the list this computer knows ({}) was used.",
                report["revocation_list"]["date"].as_str().unwrap_or("")
            );
        }
        for note in report["revocation_list"]["notes"].as_array().into_iter().flatten() {
            eprintln!("recupdate: {}", note.as_str().unwrap_or(""));
        }
        let installed = &report["installed"];
        if let Some(i) = report["interrupted"].as_object() {
            println!(
                "an update to {} (serial {}) was interrupted; run `recupdate apply` as root to finish it",
                i["version"].as_str().unwrap_or(""),
                i["serial"].as_u64().unwrap_or(0)
            );
        }
        match report["available"].as_object() {
            Some(a) => println!(
                "{} {} is available (installed: {}); download {} MiB",
                report["os"].as_str().unwrap_or(""),
                a["version"].as_str().unwrap_or(""),
                installed["version"].as_str().unwrap_or(""),
                a["download_bytes"].as_u64().unwrap_or(0) / (1024 * 1024)
            ),
            None => println!(
                "{} {} is up to date",
                report["os"].as_str().unwrap_or(""),
                installed["version"].as_str().unwrap_or("")
            ),
        }
    }
    Ok(())
}

/// Run the check and write `available.json`; the background job of the daily timer.
///
/// `check = off` in `/etc/recupdate.conf` (`RECUPDATE_CONFIG` names another file) ends it
/// before any network access: one line on stderr, exit 0, and the last report is kept with
/// `"automatic": false`. A report that cannot be read is left as it is, and a line on stderr
/// names the file and the fix.
///
/// A check that could not be made is a normal outcome for a background job: the machine is
/// offline, the channel does not exist yet (404), the system has no release record or no
/// release key. It prints one line to stderr, keeps the old `available.json` (setting its
/// `automatic` again and recording the time of the attempt in its `attempted_at`) and exits 0,
/// so the timer's unit does not count as failed. A channel that downloads and is refused (signature, withdrawn key, schema, OS,
/// serial) is not that: `available.json` then carries `"channel": {"error": "<one line>"}`,
/// which `notify-user` turns into a notification, and the job still exits 0. A fault of this
/// machine exits 1: unreadable `/etc/os-release`, a release record that exists but is
/// damaged, a damaged release key file, a state folder that cannot be written.
pub fn notice() -> Result<()> {
    use crate::release::{self, KeyFileFault};
    let automatic = release::automatic_check(false)?;
    let path = state_dir().join("available.json");
    if !automatic {
        // No network at all: the switch is read before anything else. The last report stays
        // for what it still says, but it no longer describes a check that will run again.
        eprintln!(
            "recupdate: automatic checks are off ({}: check = off)",
            release::config_path().display()
        );
        if let Some(mut old) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(Value::is_object)
        {
            old["automatic"] = json!(false);
            let mut text = serde_json::to_string(&old)?;
            text.push('\n');
            crate::util::write_atomic(&path, text.as_bytes(), 0o644)?;
        } else if path.exists() {
            // A damaged or unfinished file stays as it is (nothing here can say what it was),
            // but it is said: silence would leave the apps reading it for ever.
            eprintln!(
                "recupdate: {} is left as it is: it cannot be read as a report; remove it (`rm {}`); while `check = off` nothing writes a new report (the apps say nothing has checked); remove the `check = off` line and run `recupdate notice` to write one",
                path.display(),
                path.display()
            );
        }
        return Ok(());
    }
    let os = release::os_release()?;
    let installed = match release::installed() {
        Ok(installed) => installed,
        Err(error) => {
            let missing = error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound);
            if missing {
                eprintln!("recupdate: no update check: {error:#}");
                return Ok(());
            }
            return Err(error);
        }
    };
    let report = match release::load_channel(crate::trust::Need::BestEffort) {
        Ok(channel) => build_report(&os, &installed, &channel, automatic),
        Err(error) => {
            if error.downcast_ref::<KeyFileFault>().is_some() {
                return Err(error);
            }
            if release::is_rejected(&error) {
                eprintln!("recupdate: the update channel was refused: {error:#}");
                rejected_report(&os, &installed, &error, automatic)
            } else {
                eprintln!("recupdate: could not check for an update: {error:#}");
                // Offline or no channel yet: the old report stays; only the attempt is noted.
                // Its `automatic` is set again too: a "false" left by an earlier `check = off`
                // would otherwise outlive the line it came from.
                if let Some(mut old) = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .filter(Value::is_object)
                {
                    old["automatic"] = json!(automatic);
                    old["attempted_at"] = json!(crate::util::now_rfc3339());
                    let mut text = serde_json::to_string(&old)?;
                    text.push('\n');
                    crate::util::write_atomic(&path, text.as_bytes(), 0o644)?;
                }
                return Ok(());
            }
        }
    };
    let mut text = serde_json::to_string(&report)?;
    text.push('\n');
    crate::util::write_atomic(&path, text.as_bytes(), 0o644)
}
