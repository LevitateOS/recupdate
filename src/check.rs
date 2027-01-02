//! `recupdate check` and `recupdate notice`.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;

use crate::release::{Installed, OsRelease, State};
use crate::states::{self, Channel, Computer, Facts};

pub use crate::trust::state_dir;

/// What this computer knows of itself, without the network.
struct Here {
    os: OsRelease,
    installed: Installed,
    state: State,
    /// The daily check is on.
    automatic: bool,
}

/// Days from today until the declared support end, when the os-release
/// declares a real calendar date as `SUPPORT_END` (`YYYY-MM-DD`, month
/// lengths and leap years honoured); `None` when undeclared or invalid —
/// an impossible date such as 2027-02-30 is not a date at all, and
/// `days_from_civil` would silently roll it into March. Only the zero-padded
/// digits of the contract's own rule count: `2027-1-5` and `+2027-01-05` are
/// no dates here (`str::parse` would take the latter and the former).
fn support_days_left(os: &OsRelease) -> Option<i64> {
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
        crate::util::days_from_civil(year, month, day) - crate::util::now_secs().div_euclid(86_400),
    )
}

/// How the declared support end stands today: `"ok"`, `"ending"` (30 days
/// or less left) or `"ended"`; `None` when undeclared or invalid. The
/// policy is in docs/support-policy.md.
fn support_state(os: &OsRelease) -> Option<&'static str> {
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
fn set_support(report: &mut Value, os: &OsRelease) {
    let (end, state) = support_summary(os);
    report["support_end"] = json!(end);
    report["support_state"] = json!(state);
}

/// Local support `(support_end, support_state)` derived from `os-release`.
pub fn support_summary(os: &OsRelease) -> (Option<String>, Option<&'static str>) {
    (
        support_days_left(os).and_then(|_| os.support_end.clone()),
        support_state(os),
    )
}

/// Read `/var/lib/recab/other.json` (read-only, no lock) on A/B installs to report
/// a release already staged in the other root. Returns `None` on mutable installs
/// or when absent/unreadable/mid-overwrite.
pub fn staged_in_other() -> Option<Value> {
    crate::boot::ab_fact().ok()?.as_ref()?;
    let dir = crate::util::env_path("RECAB_STATE_DIR", "/var/lib/recab");
    let text = std::fs::read_to_string(dir.join("other.json")).ok()?;
    let record: Value = serde_json::from_str(&text).ok()?;
    if record["holds"].as_str() != Some("update") || !record["overwriting"].is_null() {
        return None;
    }
    let serial = record["serial"].as_u64()?;
    let slot = record["slot"].as_str()?;
    Some(json!({ "slot": slot, "serial": serial }))
}

/// Whether what runs is from before the installed release: on a system without A/B, the
/// release record was put in place, or its update finished (both set its change time), after
/// this start of the computer (`btime`). `None` on an A/B system, where recab says when to restart, while an apply has
/// not finished, and when either time cannot be read.
pub fn restart_needed() -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    if crate::boot::ab_fact().ok()?.is_some() || !matches!(crate::apply::read_intent(), Ok(None)) {
        return None;
    }
    let placed = std::fs::metadata(crate::release::record_path())
        .ok()?
        .ctime();
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let started: i64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some(placed > started)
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

/// `available` for the installed release while it is only partly installed: installing it once
/// more finishes it. `unfinished` names the packages left, and only what is not in the download
/// folder any more is downloaded again.
fn unfinished(m: &crate::release::Manifest, state: &State) -> Value {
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
    .fold(0u64, |sum, (_, archive)| sum.saturating_add(archive.size));
    json!({
        "version": m.version,
        "serial": m.serial,
        "date": m.date,
        "notes": m.notes,
        "download_bytes": missing,
        "unfinished": state.unfinished,
    })
}

impl Here {
    /// `tolerant` as in [`crate::release::automatic_check`].
    fn read(tolerant: bool) -> Result<Self> {
        let os = crate::release::os_release()?;
        let installed = crate::release::installed()?;
        let automatic = crate::release::automatic_check(tolerant)?;
        let state = crate::release::state(&installed);
        Ok(Self {
            os,
            installed,
            state,
            automatic,
        })
    }

    /// A report that says nothing yet of the channel.
    fn blank(&self) -> Value {
        json!({
            "schema": 1,
            "os": self.os.id,
            "installed": { "version": self.installed.version, "serial": self.installed.serial },
            "available": null,
            "automatic": self.automatic,
            "support_end": support_days_left(&self.os).and_then(|_| self.os.support_end.clone()),
            "support_state": support_state(&self.os),
            "channel": null,
        })
    }

    /// The report of a channel that answered and is accepted (section 10), or of the installed
    /// release from the download folder when it did not answer.
    fn answered(&self, channel: &crate::release::Verified) -> Value {
        let m = &channel.manifest;
        let mut report = self.blank();
        report["available"] = if m.serial > self.installed.serial {
            json!({
                "version": m.version,
                "serial": m.serial,
                "date": m.date,
                "notes": m.notes,
                "download_bytes": m.download_bytes(),
                "unfinished": [],
            })
        } else if !self.state.unfinished.is_empty() {
            unfinished(m, &self.state)
        } else {
            Value::Null
        };
        report["checked_at"] = json!(crate::util::now_rfc3339());
        match &channel.freshness {
            Some(freshness) => report["channel"] = freshness.to_json(),
            None => report["attempted_at"] = report["checked_at"].clone(),
        }
        report["revocations"] = json!(channel.revocations);
        report["revocation_list"] =
            json!({ "date": channel.list_date, "notes": channel.revocation_notes });
        report
    }

    /// The report of a check that failed: of a channel that was downloaded and refused, no
    /// `available` and the one-line reason in `channel.error`; else what was known before, with
    /// the time of this attempt.
    fn failed(&self, error: &anyhow::Error) -> Value {
        if crate::release::is_rejected(error) {
            let mut report = self.blank();
            report["checked_at"] = json!(crate::util::now_rfc3339());
            report["channel"] = json!({ "error": format!("{error:#}").replace('\n', " ") });
            report["revocations"] = json!("unchecked");
            return report;
        }
        let mut report = self.known();
        report["attempted_at"] = json!(crate::util::now_rfc3339());
        report
    }

    /// The report without asking the channel: the kept one, brought up to date.
    fn known(&self) -> Value {
        let mut report = read_kept().unwrap_or_else(|| self.blank());
        report["automatic"] = json!(self.automatic);
        self.bring_up_to_date(&mut report);
        report
    }

    /// Put what this computer itself knows into a kept report: which release is installed, whether
    /// it is complete, its support, and whether the channel's date has passed. A newer release the
    /// last check found stays.
    fn bring_up_to_date(&self, report: &mut Value) {
        let (installed, state) = (&self.installed, &self.state);
        if states::newer(report, installed).is_none() {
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
        set_support(report, &self.os);
        crate::trust::mark_expired(&mut report["channel"]);
        if let Some(report) = report.as_object_mut() {
            // Recipe's, not this program's: from a recupdate before 0.5.0.
            report.remove("app_updates");
            report.remove("app_update_notes");
        }
    }

    /// Put the two words into a report, with the facts of this computer they follow from.
    ///
    /// The report on disk (`kept`) cannot know when a running apply ends, so it says what is true
    /// when that is cut off: a power cut leaves the right word behind. Whoever wants to know now
    /// asks `check --offline`.
    fn say_states(&self, report: &mut Value, kept: bool) -> (Facts, Computer, Channel) {
        let mut facts = Facts::read();
        if kept {
            facts.running = false;
        }
        let computer = states::computer(&facts, &self.installed, &self.state);
        let channel = states::channel(report, &self.installed);
        report["computer_state"] = json!(computer);
        report["channel_state"] = json!(channel);
        report["interrupted"] = match &facts.begun {
            _ if facts.running => Value::Null,
            states::Begun::No => Value::Null,
            states::Begun::Recorded(intent) => {
                json!({ "version": intent.version, "serial": intent.serial })
            }
            states::Begun::Unreadable => json!({ "version": "", "serial": 0 }),
        };
        report["restart_needed"] = json!(facts.restart_needed);
        report["fallback_kernel"] = json!(facts.fallback_kernel);
        report["staged_in_other"] = staged_in_other().unwrap_or(Value::Null);
        report["packages_known"] = json!(self.state.answered());
        (facts, computer, channel)
    }

    /// What `check` and `notice` say of this computer. The restart also stands beside a state
    /// that matters more.
    fn computer_lines(&self, facts: &Facts, computer: Computer) -> Vec<String> {
        let restart = (facts.restart_needed == Some(true) && computer != Computer::RestartDue)
            .then(|| states::RESTART.to_owned());
        computer
            .line(facts, &self.installed, &self.state)
            .into_iter()
            .chain(restart)
            .collect()
    }

    /// Say in the system log what waits for someone to act, then keep the report.
    fn log_and_keep(&self, mut report: Value) -> Result<()> {
        let (facts, computer, channel) = self.say_states(&mut report, false);
        let release = match channel {
            Channel::Newer => channel.line(&report, &self.installed, computer),
            // The reason was said when it happened.
            Channel::Refused | Channel::NotReached | Channel::NotChecked => None,
            Channel::NothingNewer => None,
        };
        for line in stale_message(&report)
            .map(str::to_owned)
            .into_iter()
            .chain(self.computer_lines(&facts, computer))
            .chain(release)
        {
            eprintln!("recupdate: {line}");
        }
        // The check's network part can take long enough for an update to finish meanwhile: then
        // the report on disk is brought up to date, not replaced by one of the release before.
        match crate::release::installed() {
            Ok(now) if now.serial != self.installed.serial => {
                let state = crate::release::state(&now);
                refresh(&now, &state)
            }
            _ => {
                self.say_states(&mut report, true);
                write_report(&report)
            }
        }
    }
}

fn report_path() -> PathBuf {
    state_dir().join("available.json")
}

/// The report of the last check, when there is one that can be read.
fn read_kept() -> Option<Value> {
    std::fs::read(report_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(Value::is_object)
}

/// Bring the kept report up to date without the network. Without one it is made only to say that
/// the installed release is not complete or that an apply has not finished; one that cannot be
/// read stays as it is.
pub fn refresh(installed: &Installed, state: &State) -> Result<()> {
    let kept = read_kept();
    if kept.is_none()
        && (report_path().exists()
            || (state.unfinished.is_empty() && matches!(crate::apply::read_intent(), Ok(None))))
    {
        return Ok(());
    }
    let here = Here {
        os: crate::release::os_release()?,
        installed: installed.clone(),
        state: state.clone(),
        automatic: match &kept {
            // The switch is the daily job's to report.
            Some(report) => report["automatic"] != false,
            None => crate::release::automatic_check(true)?,
        },
    };
    let mut report = here.known();
    here.say_states(&mut report, true);
    write_report(&report)
}

/// The stale warning's text in a report, if any.
pub fn stale_message(report: &Value) -> Option<&str> {
    report["channel"]["stale"]["message"].as_str()
}

/// `recupdate check`: ask the channel, or with `offline` nobody, and say how things stand. A
/// check that failed says it too, and then ends with the error.
pub fn check(json: bool, offline: bool) -> Result<()> {
    let here = Here::read(true).inspect_err(|_| {
        // The support line is decided by os-release alone.
        if let Some(Some((state, end))) = local_support().filter(|_| !json) {
            if let Some(line) = support_line(Some(state), &end) {
                println!("{line}");
            }
        }
    })?;
    let (mut report, failure) = if offline {
        (here.known(), None)
    } else {
        match crate::release::load_next(
            crate::trust::Need::BestEffort,
            &here.installed,
            &here.state,
        ) {
            Ok(channel) => (here.answered(&channel), None),
            Err(error) => (here.failed(&error), Some(error)),
        }
    };
    let (facts, computer, channel) = here.say_states(&mut report, false);
    if json {
        println!("{}", serde_json::to_string(&report)?);
        return failure.map_or(Ok(()), Err);
    }
    if let Some(line) = support_line(
        report["support_state"].as_str(),
        report["support_end"].as_str().unwrap_or(""),
    ) {
        println!("{line}");
    }
    for line in here.computer_lines(&facts, computer) {
        println!("{line}");
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if !here.automatic {
        println!(
            "Automatic checks are off ({}: check = off).",
            crate::release::config_path().display()
        );
    }
    if let Some(message) = stale_message(&report) {
        println!("{message}");
    }
    if report["revocations"] == "unchecked" && channel != Channel::Refused {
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
    if let Some(line) = channel.line(&report, &here.installed, computer) {
        println!("{line}");
    }
    if let (Some(avail_serial), Some(staged_serial), Some(slot)) = (
        states::newer(&report, &here.installed),
        report["staged_in_other"]["serial"].as_u64(),
        report["staged_in_other"]["slot"].as_str(),
    ) {
        if staged_serial >= avail_serial {
            let ver = report["available"]["version"].as_str().unwrap_or("");
            println!(
                "Release {ver} (serial {avail_serial}) is already installed in root {slot}; restart to use it."
            );
        }
    }
    Ok(())
}

fn etag_path() -> PathBuf {
    state_dir().join("channel-etag.json")
}

fn read_etag() -> Option<(String, String)> {
    let text = std::fs::read_to_string(etag_path()).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    Some((
        value["url"].as_str()?.to_owned(),
        value["etag"].as_str()?.to_owned(),
    ))
}

fn write_etag(url: &str, etag: &str) {
    let mut text = json!({ "url": url, "etag": etag }).to_string();
    text.push('\n');
    let _ = crate::util::write_atomic(&etag_path(), text.as_bytes(), 0o644);
}

fn write_report(report: &Value) -> Result<()> {
    let mut text = serde_json::to_string(report)?;
    text.push('\n');
    crate::util::write_atomic(&report_path(), text.as_bytes(), 0o644)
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
    use crate::release;
    if !release::automatic_check(false)? {
        // No network at all: the switch is read before anything else. The last report stays
        // for what it still says, but it no longer describes a check that will run again.
        eprintln!(
            "recupdate: automatic checks are off ({}: check = off)",
            release::config_path().display()
        );
        let path = report_path();
        if read_kept().is_some() {
            // Without a release record there is nothing to bring up to date.
            if let Ok(here) = Here::read(false) {
                here.log_and_keep(here.known())?;
            }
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
    release::os_release()?;
    let own = look(retry);
    // The same daily job looks for program updates, which are Recipe's; what this one found
    // changes nothing about them.
    let programs = refresh_programs();
    let unreached = own? || programs;
    if retry && unreached {
        std::process::exit(UNREACHED);
    }
    Ok(())
}

/// Start `recipe refresh system`; whether nothing answered it. Where Recipe is not installed
/// there are no program updates.
fn refresh_programs() -> bool {
    let Some(recipe) = crate::util::which("recipe") else {
        return false;
    };
    let status = std::process::Command::new(recipe)
        .args(["refresh", "system"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => false,
        Ok(status) => {
            eprintln!("recupdate: Recipe's look for program updates ended with {status}");
            status.code() == Some(UNREACHED)
        }
        Err(error) => {
            eprintln!("recupdate: could not start Recipe's look for program updates: {error}");
            false
        }
    }
}

/// Look for a newer system release and write the report; whether nothing answered.
fn look(retry: bool) -> Result<bool> {
    use crate::release::{self, KeyFileFault};
    let here = match Here::read(false) {
        Ok(here) => here,
        Err(error) => {
            let missing = error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound);
            if missing {
                eprintln!("recupdate: no update check: {error:#}");
                return Ok(false);
            }
            return Err(error);
        }
    };
    let saved_etag = if read_kept().is_some() {
        read_etag()
    } else {
        None
    };
    let etag_ref = saved_etag
        .as_ref()
        .map(|(url, etag)| (url.as_str(), etag.as_str()));
    let fetched = if here.state.unfinished.is_empty() {
        match release::load_channel_with_etag(crate::trust::Need::BestEffort, etag_ref) {
            Ok((release::ChannelOutcome::NotModified, _)) => {
                let mut report = here.known();
                report["checked_at"] = json!(crate::util::now_rfc3339());
                report.as_object_mut().map(|m| m.remove("attempted_at"));
                here.log_and_keep(report)?;
                return Ok(false);
            }
            Ok((release::ChannelOutcome::Verified(channel), new_etag)) => {
                if let Some((url, etag)) = new_etag {
                    write_etag(&url, &etag);
                }
                Ok(*channel)
            }
            Err(err) => Err(err),
        }
    } else {
        release::load_next(crate::trust::Need::BestEffort, &here.installed, &here.state)
    };
    let unreached = match fetched {
        Ok(channel) => {
            here.log_and_keep(here.answered(&channel))?;
            // Only the release downloaded before comes without a freshness.
            channel.freshness.is_none()
        }
        Err(error) if error.downcast_ref::<KeyFileFault>().is_some() => return Err(error),
        Err(error) if retry && release::is_mismatch(&error) => {
            // Do not block this process for 6 minutes; exit 75 so systemd/OpenRC retries soon.
            eprintln!("recupdate: channel signature mismatch (may be mid-publish): {error:#}; retrying later");
            true
        }
        Err(error) if release::is_rejected(&error) => {
            eprintln!("recupdate: the update channel was refused: {error:#}");
            here.log_and_keep(here.failed(&error))?;
            false
        }
        Err(error) => {
            eprintln!("recupdate: could not check for an update: {error:#}");
            // Offline or no channel yet: the old report stays, brought up to date and with the
            // time of the attempt; one that cannot be read stays as it is.
            if read_kept().is_some() {
                here.log_and_keep(here.failed(&error))?;
            }
            matches!(
                recipe_signed::net::net_error(&error),
                Some(recipe_signed::net::NetError::Transport { .. })
            )
        }
    };
    Ok(unreached)
}
