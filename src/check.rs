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
    let state = crate::release::state(&installed);
    let channel = crate::release::load_next(crate::trust::Need::BestEffort, &installed, &state)?;
    let mut report = build_report(&os, &installed, &state, &channel, automatic);
    // Only in the answer: the kept report names an apply also while it runs, so that the apps
    // offer to finish it when it is cut off.
    if crate::apply::running() {
        report["interrupted"] = Value::Null;
    }
    Ok(report)
}

/// Days from today until the declared support end, when the os-release
/// declares a real calendar date as `SUPPORT_END` (`YYYY-MM-DD`, month
/// lengths and leap years honoured); `None` when undeclared or invalid —
/// an impossible date such as 2027-02-30 is not a date at all, and
/// `days_from_civil` would silently roll it into March. Only the zero-padded
/// digits of the contract's own rule count: `2027-1-5` and `+2027-01-05` are
/// no dates here (`str::parse` would take the latter and the former).
fn support_days_left(os: &crate::release::OsRelease) -> Option<i64> {
    let end = os.support_end.as_deref()?;
    let mut parts = end.split('-');
    let mut number = |width: usize| -> Option<i64> {
        let part = parts.next()?;
        if part.len() != width || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let year = number(4)?;
    let month = number(2)?;
    let day = number(2)?;
    if parts.next().is_some() {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=month_days).contains(&day) {
        return None;
    }
    Some(
        crate::util::days_from_civil(year, month, day)
            - crate::util::now_secs().div_euclid(86_400),
    )
}

/// How the declared support end stands today: `"ok"`, `"ending"` (30 days
/// or less left) or `"ended"`; `None` when undeclared or invalid. The
/// policy is in docs/support-policy.md.
fn support_state(os: &crate::release::OsRelease) -> Option<&'static str> {
    let left = support_days_left(os)?;
    Some(if left < 0 {
        "ended"
    } else if left <= 30 {
        "ending"
    } else {
        "ok"
    })
}

/// Put the support end and state of this computer's os-release into a kept
/// report, replacing what it held: both are local facts (the declared date and
/// today's date), so they stay true without the network or the daily check. An
/// os-release without a valid `SUPPORT_END` leaves them null, never the old values.
fn set_support(report: &mut Value, os: &crate::release::OsRelease) {
    report["support_end"] = json!(support_days_left(os).and_then(|_| os.support_end.clone()));
    report["support_state"] = json!(support_state(os));
}

/// Whether what runs is from before the installed release: on a system without A/B, the
/// release record was put in place, or its update finished (both set its change time), after
/// this start of the computer (`btime`). `None` on an A/B system, where recab says when to restart, while an apply has
/// not finished, and when either time cannot be read.
pub fn restart_needed() -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    if crate::boot::ab_fact().ok()?.is_some() || !interrupted().is_null() {
        return None;
    }
    let placed = std::fs::metadata(crate::release::record_path()).ok()?.ctime();
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let started: i64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some(placed > started)
}

/// What `check` and `notice` say while a restart is due.
fn restart_line(needed: Option<bool>) -> Option<&'static str> {
    (needed == Some(true)).then_some(
        "The system was updated after this computer started: restart it, so that the updated kernel and services run.",
    )
}

/// The support warning line for a support state, if it calls for one.
pub fn support_line(state: Option<&str>, end: &str) -> Option<String> {
    let verb = match state? {
        "ending" => "ends",
        "ended" => "ended",
        _ => return None,
    };
    Some(format!(
        "Support for this release line {verb} on {end}; update to the latest release to stay supported."
    ))
}

/// The support state of this computer's os-release, for readers that have no
/// report to ask (`notify-user`): `None` when os-release cannot be read, else
/// `Some(Some((state, end)))` when a warning is due and `Some(None)` when not.
pub fn local_support() -> Option<Option<(&'static str, String)>> {
    let os = crate::release::os_release().ok()?;
    Some(
        support_state(&os)
            .filter(|s| *s == "ending" || *s == "ended")
            .zip(os.support_end),
    )
}

/// An apply that began changing the system and did not finish (`recupdate apply` finishes it).
/// An unreadable record counts as one: apply reports what is wrong with it.
fn interrupted() -> Value {
    match crate::apply::read_intent() {
        Ok(Some(intent)) => json!({ "version": intent.version, "serial": intent.serial }),
        Ok(None) => Value::Null,
        Err(_) => json!({ "version": "", "serial": 0 }),
    }
}

/// What `check` says of the `interrupted` of a report.
fn interrupted_line(interrupted: &Value) -> Option<String> {
    let i = interrupted.as_object()?;
    Some(format!(
        "an update to {} (serial {}) was interrupted; run `recupdate apply` as root to finish it",
        i["version"].as_str().unwrap_or(""),
        i["serial"].as_u64().unwrap_or(0)
    ))
}

/// `available` for the installed release while it is only partly installed: installing it once
/// more finishes it. `unfinished` names the packages left, and only what is not in the download
/// folder any more is downloaded again.
fn unfinished(m: &crate::release::Manifest, state: &crate::release::State) -> Value {
    let dir = crate::fetch::cache_dir().join(m.serial.to_string());
    let missing = [
        ("base.tar.zst", &m.base),
        ("boot.tar.zst", &m.boot),
        ("recipes.tar.zst", &m.recipes),
    ]
    .iter()
    .filter(|(name, archive)| {
        !std::fs::metadata(dir.join(name)).is_ok_and(|file| file.len() == archive.size)
    })
    .map(|(_, archive)| archive.size)
    .sum::<u64>();
    json!({
        "version": m.version,
        "serial": m.serial,
        "date": m.date,
        "notes": m.notes,
        "download_bytes": missing,
        "unfinished": state.unfinished,
    })
}

/// The report of section 10 from the four things a check reads, and whether the automatic
/// check is on.
fn build_report(
    os: &crate::release::OsRelease,
    installed: &crate::release::Installed,
    state: &crate::release::State,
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
            "unfinished": [],
        })
    } else if !state.unfinished.is_empty() {
        unfinished(m, state)
    } else {
        Value::Null
    };
    json!({
        "schema": 1,
        "os": os.id,
        "installed": { "version": installed.version, "serial": installed.serial },
        "available": available,
        "interrupted": interrupted(),
        "restart_needed": restart_needed(),
        "automatic": automatic,
        "support_end": support_days_left(os).and_then(|_| os.support_end.clone()),
        "support_state": support_state(os),
        "checked_at": crate::util::now_rfc3339(),
        "channel": channel.freshness.as_ref().map(|f| f.to_json()),
        "revocations": channel.revocations,
        "revocation_list": { "date": channel.list_date, "notes": channel.revocation_notes },
        // Without a freshness the channel was not reached: then what is kept here.
        "app_updates": match channel.freshness {
            Some(_) => channel.app_updates.json(state),
            None => crate::app_updates::kept_json(installed, state),
        },
        "app_update_notes": channel.app_updates.notes,
    })
}

/// Bring the kept report up to date with what this computer itself knows, without the network:
/// which release is installed, whether it is complete, and whether an apply was cut off. A
/// newer release the last check found stays. Without a kept report one is made only to say that
/// the installed release is not complete or that an apply has not finished.
pub fn refresh(installed: &crate::release::Installed, state: &crate::release::State) -> Result<()> {
    let path = state_dir().join("available.json");
    let kept = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(Value::is_object);
    let mut report = match kept {
        Some(report) => report,
        None if (state.unfinished.is_empty() && interrupted().is_null()) || path.exists() => {
            return Ok(())
        }
        None => json!({
            "schema": 1,
            "os": installed.os,
            "automatic": crate::release::automatic_check(true)?,
            "checked_at": crate::util::now_rfc3339(),
        }),
    };
    let newer = report["available"]["serial"]
        .as_u64()
        .is_some_and(|serial| serial > installed.serial);
    if !newer {
        let dir = crate::fetch::cache_dir().join(installed.serial.to_string());
        report["available"] = if state.unfinished.is_empty() {
            Value::Null
        } else if let Ok(m) = crate::release::verify_fetched(&dir) {
            unfinished(&m, state)
        } else {
            json!({
                "version": installed.version,
                "serial": installed.serial,
                "date": null,
                "notes": null,
                "download_bytes": 0,
                "unfinished": state.unfinished,
            })
        };
    }
    report["installed"] = json!({ "version": installed.version, "serial": installed.serial });
    report["interrupted"] = interrupted();
    report["restart_needed"] = json!(restart_needed());
    report["app_updates"] = crate::app_updates::kept_json(installed, state);
    // The kept report's support state, refreshed like the installed
    // release: os-release is local, and the line may have ended since
    // this report was written.
    if let Ok(os) = crate::release::os_release() {
        set_support(&mut report, &os);
    }
    write_report(&report)
}

/// The report of a channel that downloaded and was refused: no `available`, and the one-line
/// reason in `channel.error`.
fn rejected_report(
    os: &crate::release::OsRelease,
    installed: &crate::release::Installed,
    state: &crate::release::State,
    error: &anyhow::Error,
    automatic: bool,
) -> Value {
    let line = format!("{error:#}").replace('\n', " ");
    json!({
        "schema": 1,
        "os": os.id,
        "installed": { "version": installed.version, "serial": installed.serial },
        "available": null,
        "interrupted": interrupted(),
        "restart_needed": restart_needed(),
        "automatic": automatic,
        "support_end": support_days_left(os).and_then(|_| os.support_end.clone()),
        "support_state": support_state(os),
        "checked_at": crate::util::now_rfc3339(),
        "channel": { "error": line },
        "revocations": "unchecked",
        "app_updates": crate::app_updates::kept_json(installed, state),
    })
}

/// The stale warning's text in a report, if any.
pub fn stale_message(report: &Value) -> Option<&str> {
    report["channel"]["stale"]["message"].as_str()
}

pub fn check(json: bool) -> Result<()> {
    let report = match report() {
        Ok(report) => report,
        Err(error) => {
            // An unreachable channel says nothing about the support line or an interrupted
            // apply, which are decided by this computer alone: say them before the error.
            if !json {
                if let Some(Some((state, end))) = local_support() {
                    if let Some(line) = support_line(Some(state), &end) {
                        println!("{line}");
                    }
                }
                let cut_off = interrupted_line(&interrupted()).filter(|_| !crate::apply::running());
                if let Some(line) = cut_off {
                    println!("{line}");
                }
                if let Some(line) = restart_line(restart_needed()) {
                    println!("{line}");
                }
            }
            return Err(error);
        }
    };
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
        if let Some(line) = support_line(
            report["support_state"].as_str(),
            report["support_end"].as_str().unwrap_or(""),
        ) {
            println!("{line}");
        }
        if report["revocations"] == "unchecked" {
            println!(
                "The list of withdrawn release keys could not be checked online; the list this computer knows ({}) was used.",
                report["revocation_list"]["date"].as_str().unwrap_or("")
            );
        }
        for note in report["revocation_list"]["notes"]
            .as_array()
            .into_iter()
            .flatten()
        {
            eprintln!("recupdate: {}", note.as_str().unwrap_or(""));
        }
        print_app_update_notes(&report);
        if let Some(line) = interrupted_line(&report["interrupted"]) {
            println!("{line}");
        }
        match release_line(&report) {
            Some(line) => println!("{line}"),
            None => println!(
                "{} {} is up to date",
                report["os"].as_str().unwrap_or(""),
                report["installed"]["version"].as_str().unwrap_or("")
            ),
        }
        for line in crate::app_updates::lines(&report) {
            println!("{line}");
        }
        if let Some(line) = restart_line(report["restart_needed"].as_bool()) {
            println!("{line}");
        }
    }
    Ok(())
}

/// What `check` says of a report's `available`: a newer release, or the installed one that is
/// only partly installed.
fn release_line(report: &Value) -> Option<String> {
    let a = report["available"].as_object()?;
    let installed = &report["installed"];
    let os = report["os"].as_str().unwrap_or("");
    let version = a["version"].as_str().unwrap_or("");
    Some(if a["serial"] == installed["serial"] {
        format!(
            "{os} {version} is partly installed; these still have to be updated: {}. Run `{}` as root to finish it",
            a["unfinished"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            if crate::boot::ab_fact().ok().flatten().is_some() { "recab update" } else { "recupdate apply" }
        )
    } else {
        format!(
            "{os} {version} is available (installed: {}); download {} MiB for the system itself, and the programs that changed while it installs",
            installed["version"].as_str().unwrap_or(""),
            a["download_bytes"].as_u64().unwrap_or(0) / (1024 * 1024)
        )
    })
}

/// What `notice` says in the system log: what waits for someone to act.
fn log_notice(report: &Value) {
    for line in stale_message(report)
        .map(str::to_string)
        .into_iter()
        .chain(interrupted_line(&report["interrupted"]))
        .chain(release_line(report))
        .chain(crate::app_updates::lines(report))
        .chain(restart_line(report["restart_needed"].as_bool()).map(str::to_string))
    {
        eprintln!("recupdate: {line}");
    }
}

/// The restart line alone, for a `notice` that could not ask the channel.
fn log_restart(report: &Value) {
    if let Some(line) = restart_line(report["restart_needed"].as_bool()) {
        eprintln!("recupdate: {line}");
    }
}

fn print_app_update_notes(report: &Value) {
    for note in report["app_update_notes"].as_array().into_iter().flatten() {
        eprintln!("recupdate: {}", note.as_str().unwrap_or(""));
    }
}

fn write_report(report: &Value) -> Result<()> {
    let mut text = serde_json::to_string(report)?;
    text.push('\n');
    crate::util::write_atomic(&state_dir().join("available.json"), text.as_bytes(), 0o644)
}

/// Check, keep the channel's app updates and write `available.json`, for
/// `recupdate app-updates`: asked for by hand, so the switch of the daily check does not matter
/// and a failed check is an error. Also returns why the channel's app updates were not kept, when
/// they were not.
pub fn check_and_keep() -> Result<(Value, Option<&'static str>)> {
    let os = crate::release::os_release()?;
    let installed = crate::release::installed()?;
    let state = crate::release::state(&installed);
    let automatic = crate::release::automatic_check(false)?;
    let channel = crate::release::load_channel(crate::trust::Need::BestEffort);
    crate::app_updates::forget_withdrawn()?;
    let mut channel = channel?;
    let held = keep(&mut channel, &installed)?;
    let report = build_report(&os, &installed, &state, &channel, automatic);
    print_app_update_notes(&report);
    keep_report(&report, &installed)?;
    let not_kept = channel.app_updates.refused().or(held);
    Ok((report, not_kept))
}

/// Write the report of a check. Its network part can take long enough for an update to finish
/// meanwhile: then the report on disk is brought up to date instead of being replaced by one of
/// the release before.
fn keep_report(report: &Value, installed: &crate::release::Installed) -> Result<()> {
    match crate::release::installed() {
        Ok(now) if now.serial != installed.serial => refresh(&now, &crate::release::state(&now)),
        _ => write_report(report),
    }
}

/// Keep the channel's app updates, and see them as kept in the report that follows. While the
/// online list of withdrawn keys is unchecked a new set is not kept: then returns why.
fn keep(
    channel: &mut crate::release::Verified,
    installed: &crate::release::Installed,
) -> Result<Option<&'static str>> {
    if channel.revocations == "unchecked" && !crate::trust::skips_revocation_check() {
        return Ok(channel.app_updates.hold_back().then_some(
            "the channel's app updates were not kept (see above); what this computer had stays",
        ));
    }
    crate::app_updates::store(channel, installed)?;
    channel.app_updates.stored();
    Ok(None)
}

/// `notice --retry`'s exit code when the channel could not be reached (`EX_TEMPFAIL`).
const UNREACHED: i32 = 75;

/// Run the check and write `available.json`; the background job of the daily timer.
///
/// `check = off` in `/etc/recupdate.conf` (`RECUPDATE_CONFIG` names another file) ends it
/// before any network access: one line on stderr, exit 0, and the last report is kept with
/// `"automatic": false`; its `support_end` and `support_state` are worked out again from
/// os-release and today's date (a local fact,
/// true without any check). A report that cannot be read is left as it is, and a line on
/// stderr names the file and the fix.
///
/// With `retry`, when the network or the server could not be reached, the job ends with
/// [`UNREACHED`], so that the timer's unit and the periodic job, which ask for it, try again soon
/// instead of a day later. Without it, the exit code is 0.
///
/// A check that could not be made is a normal outcome for a background job: the machine is
/// offline, the channel does not exist yet (404), the system has no release record or no
/// release key. It prints one line to stderr, keeps the old `available.json` (setting its
/// `automatic` again, recording the time of the attempt in its `attempted_at` and working out
/// its `support_end` and `support_state` again, as with `check = off`) and, but for the
/// network, exits 0, so the timer's unit does not count as failed. A channel that downloads and is refused (signature, withdrawn key, schema, OS,
/// serial) is not that: `available.json` then carries `"channel": {"error": "<one line>"}`,
/// which `notify-user` turns into a notification, and the job still exits 0. A fault of this
/// machine exits 1: unreadable `/etc/os-release`, a release record that exists but is
/// damaged, a damaged release key file, a state folder that cannot be written.
pub fn notice(retry: bool) -> Result<()> {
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
        // Needs no network: what a key withdrawn since signed is dropped all the same.
        if let Err(error) = crate::app_updates::forget_withdrawn() {
            eprintln!("recupdate: the kept app updates were not checked: {error:#}");
        }
        if let Some(mut old) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(Value::is_object)
        {
            old["automatic"] = json!(false);
            if let Ok(installed) = release::installed() {
                old["app_updates"] =
                    crate::app_updates::kept_json(&installed, &release::state(&installed));
            }
            old["restart_needed"] = json!(restart_needed());
            log_restart(&old);
            if let Ok(os) = release::os_release() {
                set_support(&mut old, &os);
            }
            write_report(&old)?;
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
    let state = release::state(&installed);
    let mut channel = release::load_next(crate::trust::Need::BestEffort, &installed, &state);
    // The background job can wait until a release published just now is served whole, before it
    // reports the channel as refused.
    if retry && channel.as_ref().is_err_and(release::is_mismatch) {
        std::thread::sleep(std::time::Duration::from_secs(6 * 60));
        channel = release::load_next(crate::trust::Need::BestEffort, &installed, &state);
    }
    // Nothing about app updates keeps the release check from being reported.
    if let Err(error) = crate::app_updates::forget_withdrawn() {
        eprintln!("recupdate: the kept app updates were not checked: {error:#}");
    }
    let mut unreached = false;
    let report = match channel {
        Ok(mut channel) => {
            // Only the release downloaded before comes without a freshness: the channel was
            // not reached.
            unreached = channel.freshness.is_none();
            if let Err(error) = keep(&mut channel, &installed) {
                eprintln!("recupdate: the channel's app updates were not kept: {error:#}");
            }
            let report = build_report(&os, &installed, &state, &channel, automatic);
            print_app_update_notes(&report);
            log_notice(&report);
            report
        }
        Err(error) => {
            if error.downcast_ref::<KeyFileFault>().is_some() {
                return Err(error);
            }
            if release::is_rejected(&error) {
                eprintln!("recupdate: the update channel was refused: {error:#}");
                let report = rejected_report(&os, &installed, &state, &error, automatic);
                log_restart(&report);
                report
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
                    old["app_updates"] = crate::app_updates::kept_json(&installed, &state);
                    old["restart_needed"] = json!(restart_needed());
                    log_restart(&old);
                    set_support(&mut old, &os);
                    crate::trust::mark_expired(&mut old["channel"]);
                    if let Some(message) = stale_message(&old) {
                        eprintln!("recupdate: {message}");
                    }
                    write_report(&old)?;
                }
                if retry
                    && matches!(
                        crate::net::net_error(&error),
                        Some(crate::net::NetError::Transport { .. })
                    )
                {
                    std::process::exit(UNREACHED);
                }
                return Ok(());
            }
        }
    };
    keep_report(&report, &installed)?;
    if retry && unreached {
        std::process::exit(UNREACHED);
    }
    Ok(())
}
