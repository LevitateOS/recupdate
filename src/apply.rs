//! `recupdate apply`: install a release on a mutable installation (docs/release-engineering.md
//! §6b and §10). Root only; an A/B installation is refused and pointed at `recab update`.
//!
//! 1. Fetch: the channel's release is downloaded and verified into the cache before any file
//!    changes. Nothing newer than the installed release: nothing to do.
//! 2. The intent record (`<state>/applying.json`) is written, atomically, before the first
//!    change.
//! 3. `recipe --system apply-release <folder>`: Recipe applies the release to `/`.
//! 4. The release's kernel and initramfs become a new default boot entry; the entry the system
//!    booted with stays as the second (see `boot`).
//! 5. The intent record is removed; done, with a restart needed.
//!
//! Run again after an interruption, `apply` reads the intent record and resumes: step 3 again
//! when it had not finished (Recipe resumes its own part), else step 4. A release newer than
//! the recorded one takes its place, from step 3, once it is downloaded.
//!
//! Recipe is found on `PATH` before the update record is written, and step 3 names the path it
//! found. A resume whose remaining step is the boot does not need it. There is no program
//! override: a test that wants another copy puts a folder first on `PATH`.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::release::Manifest;

const STEPS: u32 = 5;
/// The intent record's file name, in the state folder.
const INTENT: &str = "applying.json";
/// One `apply` at a time.
const DEFAULT_LOCK: &str = "/run/lock/recupdate-apply.lock";

fn lock_path() -> PathBuf {
    crate::util::env_path("RECUPDATE_APPLY_LOCK", DEFAULT_LOCK)
}

/// The record of an apply that has begun changing the system.
#[derive(Serialize, Deserialize, Clone)]
pub struct Intent {
    pub schema: u32,
    pub version: String,
    pub serial: u64,
    /// The fetched release folder (`<cache>/<serial>`).
    pub folder: PathBuf,
    /// The step to run next.
    pub step: Step,
    /// The run was `--reinstall`, so its resume is too.
    #[serde(default)]
    pub reinstall: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Step {
    /// Recipe's `apply-release` has not finished.
    ApplyRelease,
    /// Recipe finished; the boot entry is not in place yet.
    Boot,
}

pub fn intent_path() -> PathBuf {
    crate::check::state_dir().join(INTENT)
}

/// The intent record, if an apply was interrupted.
pub fn read_intent() -> Result<Option<Intent>> {
    let path = intent_path();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!(e).context(format!("reading {}", path.display()))),
    };
    let intent: Intent =
        serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))?;
    Ok(Some(intent))
}

fn write_intent(intent: &Intent) -> Result<()> {
    let mut text = serde_json::to_string(intent)?;
    text.push('\n');
    crate::util::write_atomic(&intent_path(), text.as_bytes(), 0o644)
}

fn clear_intent() -> Result<()> {
    let path = intent_path();
    match fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(anyhow!(e).context(format!("removing {}", path.display())))
        }
        Err(_) => Ok(()),
        // Without the folder sync a power cut can bring the record back.
        Ok(()) => crate::util::sync_dir(&crate::check::state_dir()),
    }
}

/// Delete temp files of the intent record left by a dead earlier apply.
fn remove_stale_temps() {
    let prefix = format!(".{INTENT}.tmp-");
    let Ok(entries) = fs::read_dir(crate::check::state_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Human lines on stdout, or the JSON lines of §10.
#[derive(Clone, Copy)]
struct Report {
    json: bool,
}

impl Report {
    fn step(self, n: u32, text: &str) {
        if self.json {
            println!("{}", json!({"event":"step","n":n,"of":STEPS,"text":text}));
        } else {
            println!("Step {n} of {STEPS}: {text}");
        }
    }

    /// A step of something this step runs: indented (text) or left out (JSON).
    fn sub(self, text: &str) {
        if !self.json {
            println!("  {text}");
        }
    }

    /// The stale-channel warning as a plain line (stderr with `--json`, where stdout is the
    /// apps' JSON lines). A warning only: the release is still genuine.
    fn stale(self, channel: &crate::release::Verified) {
        if let Some(stale) = channel.freshness.as_ref().and_then(|f| f.stale.as_ref()) {
            if self.json {
                eprintln!("{}", stale.message);
            } else {
                println!("{}", stale.message);
            }
        }
    }

    fn progress(self, done: u64, total: u64) {
        if self.json {
            println!("{}", json!({"event":"progress","done":done,"total":total}));
        }
    }

    fn done(self, restart_needed: bool, version: &str, serial: u64, text: &str) {
        if self.json {
            println!(
                "{}",
                json!({"event":"done","restart_needed":restart_needed,"version":version,"serial":serial})
            );
        } else {
            println!("{text}");
        }
    }

    fn failed(self, error: &anyhow::Error) {
        if self.json {
            let line = format!("{error:#}").replace('\n', " ");
            println!("{}", json!({"event":"failed","error":line}));
        }
    }
}

pub fn run(json: bool, reinstall: bool, allow_initramfs_without_unlock: bool) -> Result<()> {
    let report = Report { json };
    match apply(report, reinstall, allow_initramfs_without_unlock) {
        Ok(()) => Ok(()),
        Err(error) => {
            report.failed(&error);
            Err(error)
        }
    }
}

/// Hold the apply lock until the returned file is dropped.
fn lock() -> Result<fs::File> {
    use std::os::fd::AsRawFd;
    let path = lock_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let file = crate::util::open_lock_file(&path)?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        anyhow::bail!("another `recupdate apply` is running");
    }
    Ok(file)
}

/// Whether an `apply` runs now: it holds the lock. Read from the kernel's list, because only root
/// may open the lock file and anyone may ask; so nothing is taken that a starting `apply` needs.
pub fn running() -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(file), Ok(locks)) = (fs::metadata(lock_path()), fs::read_to_string("/proc/locks"))
    else {
        return false;
    };
    let id = format!(
        "{:02x}:{:02x}:{}",
        libc::major(file.dev()),
        libc::minor(file.dev()),
        file.ino()
    );
    // `1: FLOCK  ADVISORY  WRITE 4711 00:1a:123 0 EOF`; one that waits has `->` after the number.
    locks.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        matches!(fields[..], [_, "FLOCK", _, "WRITE", _, file, ..] if file == id)
    })
}

/// Download and verify the channel's release into the cache, with nested reporting.
fn fetch(report: Report, channel: &crate::release::Verified) -> Result<PathBuf> {
    with_fetch_report(report, |r| crate::fetch::into_cache(channel, r))
}

fn with_fetch_report<T>(report: Report, run: impl FnOnce(&crate::fetch::Report) -> T) -> T {
    run(&crate::fetch::Report {
        step: &|_, text| report.sub(text),
        progress: &|done, total| report.progress(done, total),
    })
}

/// The channel's release, downloaded, when it is newer than the one an interrupted update is of:
/// it may be the one that fixes what interrupted it.
fn newer_release(report: Report, serial: u64) -> Result<Option<(Manifest, PathBuf)>> {
    let channel = crate::release::load_channel(crate::trust::Need::Required)?;
    if channel.manifest.serial <= serial {
        return Ok(None);
    }
    report.stale(&channel);
    // It starts at step 3, which needs Recipe also when only the boot step was left.
    recipe_path()?;
    report.sub(&format!(
        "{} {} is newer; downloading it instead",
        channel.manifest.os, channel.manifest.version
    ));
    let folder = fetch(report, &channel)?;
    Ok(Some((channel.manifest, folder)))
}

/// The `recipe` that applies a release, by the path found on `PATH`.
fn recipe_path() -> Result<PathBuf> {
    crate::util::which("recipe").ok_or_else(|| {
        anyhow!(
            "recupdate apply needs 'recipe' on PATH (searched: {}). It is part of the base \
system; nothing was changed. Run it from a root shell whose PATH includes /usr/bin.",
            std::env::var_os("PATH")
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
    })
}

fn apply(report: Report, reinstall: bool, allow_initramfs_without_unlock: bool) -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    anyhow::ensure!(
        unsafe { libc::geteuid() } == 0,
        "recupdate apply must run as root"
    );
    crate::boot::require_mutable()?;
    let ended = {
        let _lock = lock()?;
        apply_locked(report, reinstall, allow_initramfs_without_unlock)
    };
    // Whoever watches the kept report hears of the end, whichever it was, once the lock is free.
    refresh_report();
    ended
}

fn apply_locked(
    report: Report,
    reinstall: bool,
    allow_initramfs_without_unlock: bool,
) -> Result<()> {
    // Holding the lock, no other apply can own these temp files, so they are leftovers.
    remove_stale_temps();
    // Everything the boot step needs is checked before the first change.
    let boot = crate::boot::prepare()?;

    let unchanged = |error: anyhow::Error| anyhow!("{error:#}; nothing on this system changed");
    let intent = read_intent()?;
    // Recipe applies the release (step 3). A resume whose remaining step is the boot must
    // finish without it; every other run looks it up before the first change, so a missing
    // program fails on a system that has not changed. A boot-only resume that has to fall back
    // to the channel needs it again below.
    let mut recipe = match &intent {
        Some(intent) if intent.step == Step::Boot => None,
        _ => Some(recipe_path()?),
    };
    let resuming = intent.is_some();
    let reinstall = reinstall || intent.as_ref().is_some_and(|intent| intent.reinstall);
    let (manifest, folder, step): (Manifest, PathBuf, Step) = match intent {
        Some(intent) => 'resume: {
            report.step(
                1,
                &format!(
                    "Checking the downloaded release of the interrupted update ({} {})",
                    intent.version, intent.serial
                ),
            );
            let newer = newer_release(report, intent.serial).unwrap_or_else(|error| {
                report.sub(&format!("{error:#}; going on with the downloaded release"));
                None
            });
            if let Some((manifest, folder)) = newer {
                break 'resume (manifest, folder, Step::ApplyRelease);
            }
            match crate::release::load_fetched(&intent.folder).and_then(|release| {
                anyhow::ensure!(
                    release.manifest.serial == intent.serial,
                    "{} holds serial {}, the update record names {}",
                    intent.folder.display(),
                    release.manifest.serial,
                    intent.serial
                );
                // What interrupted the update can have damaged the archives too.
                let _cache = crate::fetch::lock_cache()?;
                with_fetch_report(report, |r| {
                    crate::fetch::archives(&intent.folder, &release, r)
                })?;
                Ok(release.manifest)
            }) {
                Ok(manifest) => (manifest, intent.folder, intent.step),
                Err(error) => {
                    // The interrupted update's files are gone or unusable: continue it with
                    // the channel's release (never older: the channel refuses serials below
                    // the installed one).
                    report.sub(&format!(
                        "{error:#}; downloading the channel's release to finish the update"
                    ));
                    let channel = crate::release::load_channel(crate::trust::Need::Required)
                        .map_err(|e| {
                            anyhow!(
                                "{e:#}; the interrupted update is still recorded in {}, run \
`recupdate apply` again",
                                intent_path().display()
                            )
                        })?;
                    report.stale(&channel);
                    // The fallback downloads the channel's release to finish the update: it
                    // must still be newer than what is installed, or the installed one while
                    // that is not complete (the fresh path refuses anything else). Without this,
                    // a channel that moved back to the installed serial would resume
                    // "successfully" without changing anything.
                    let installed_now = crate::release::installed().map_err(|e| {
                        anyhow!(
                            "{e:#}; the interrupted update is still recorded in {}, run \
`recupdate apply` again",
                            intent_path().display()
                        )
                    })?;
                    let unfinished = channel.manifest.serial == installed_now.serial
                        && !crate::release::state(&installed_now).complete;
                    if channel.manifest.serial <= installed_now.serial && !reinstall && !unfinished
                    {
                        anyhow::bail!(
                            "the channel holds {} {} (serial {}), which is not newer than the installed release {} {} (serial {}); the interrupted update to {} (serial {}) is still recorded in {} (pass --reinstall to apply the installed release again)",
                            channel.manifest.os,
                            channel.manifest.version,
                            channel.manifest.serial,
                            installed_now.os,
                            installed_now.version,
                            installed_now.serial,
                            intent.version,
                            intent.serial,
                            intent_path().display()
                        );
                    }
                    let folder = fetch(report, &channel).map_err(|e| {
                        anyhow!(
                            "{e:#}; the interrupted update is still recorded in {}, run \
`recupdate apply` again",
                            intent_path().display()
                        )
                    })?;
                    (channel.manifest, folder, Step::ApplyRelease)
                }
            }
        }
        None => {
            report.step(1, "Downloading and checking the release");
            let installed = crate::release::installed().map_err(unchanged)?;
            let state = crate::release::state(&installed);
            let channel =
                crate::release::load_next(crate::trust::Need::Required, &installed, &state)
                    .map_err(unchanged)?;
            report.stale(&channel);
            let m = &channel.manifest;
            anyhow::ensure!(
                m.serial >= installed.serial,
                "the channel holds {} {} (serial {}), which is older than the installed release {} (serial {}); refusing it",
                m.os,
                m.version,
                m.serial,
                installed.os,
                installed.serial,
            );
            if m.serial == installed.serial && !reinstall && state.unfinished.is_empty() {
                report.done(
                    false,
                    &installed.version,
                    installed.serial,
                    &format!(
                        "{} {} is up to date; there is nothing to apply.",
                        m.os, installed.version
                    ),
                );
                return Ok(());
            }
            let folder = fetch(report, &channel).map_err(unchanged)?;
            (channel.manifest, folder, Step::ApplyRelease)
        }
    };

    // Recipe can have finished its part just before the interruption, and then refuses the
    // release as installed: only the boot step is left.
    let resumed = resuming && step == Step::ApplyRelease && !reinstall;
    let step = match crate::release::installed() {
        Ok(installed)
            if resumed
                && installed.serial == manifest.serial
                // Without Recipe's answer step 3 runs again, which it can resume.
                && crate::release::read_state(&installed).is_ok_and(|state| state.complete) =>
        {
            recipe = None;
            Step::Boot
        }
        _ => step,
    };
    // A boot-only resume whose files were gone moved back to step 3: it needs Recipe now.
    if step == Step::ApplyRelease && recipe.is_none() {
        recipe = Some(recipe_path()?);
    }

    // What can stop the boot step for this release, while the system's files are as they were.
    if step == Step::ApplyRelease {
        boot.check_release(&folder, &manifest, allow_initramfs_without_unlock)
            .map_err(|error| {
                if resuming {
                    anyhow!(
                        "{error:#}; the interrupted update is still recorded in {}",
                        intent_path().display()
                    )
                } else {
                    unchanged(error)
                }
            })?;
    }

    report.step(2, "Recording the update before changing anything");
    let mut intent = Intent {
        schema: 1,
        version: manifest.version.clone(),
        serial: manifest.serial,
        folder: folder.clone(),
        step,
        reinstall,
    };
    write_intent(&intent).map_err(unchanged)?;
    // So that the apps offer to finish it, should this run be cut off from here on.
    refresh_report();

    let recorded = |error: anyhow::Error| {
        anyhow!(
            "{error:#}; the update is recorded in {}: run `recupdate apply` again to finish it",
            intent_path().display()
        )
    };
    if let Some(recipe) = &recipe {
        report.step(
            3,
            &format!("Applying the release to this system ({})", recipe.display()),
        );
        let mut command = Command::new(recipe);
        command.args(["--system", "apply-release"]).arg(&folder);
        if reinstall {
            command.arg("--reinstall");
        }
        run_child(report, command).map_err(recorded)?;
        intent.step = Step::Boot;
        write_intent(&intent).map_err(recorded)?;
        refresh_report();
    } else {
        report.step(3, "Applying the release to this system (already done)");
    }

    report.step(4, "Installing the new kernel as the default boot entry");
    let installed = crate::boot::prepare()
        .and_then(|boot| boot.install(&folder, &manifest, allow_initramfs_without_unlock))
        .map_err(|error| {
            anyhow!(
                "{error:#}; the release is applied, but the previous kernel stays the default \
boot entry. The update is recorded in {}: run `recupdate apply` again to install the new kernel",
                intent_path().display()
            )
        })?;

    report.step(5, "Removing the update record");
    touch_release_record();
    clear_intent()?;
    refresh_report();
    let boot = match &installed.previous {
        Some(previous) => format!(
            "the boot entry {} is the default, and '{previous}' stays in the boot menu as the previous kernel.",
            installed.entry
        ),
        None => format!("the boot entry {} stays as it is.", installed.entry),
    };
    report.done(
        true,
        &manifest.version,
        manifest.serial,
        &format!(
            "{} {} (serial {}) is installed. Restart to use it: {boot}",
            manifest.os, manifest.version, manifest.serial
        ),
    );
    Ok(())
}

/// Renew the change time of the release record, by setting the mode it already has. An update
/// finished after a restart does not write the record again, and `check::restart_needed`
/// compares that time with the start of the computer. A failure is a warning only.
fn touch_release_record() {
    let path = crate::release::record_path();
    if let Err(error) =
        fs::metadata(&path).and_then(|now| fs::set_permissions(&path, now.permissions()))
    {
        eprintln!(
            "recupdate: warning: a restart may not be announced: {}: {error}",
            path.display()
        );
    }
}

/// Bring the kept report of the last check, which the apps and the login notice read, up to
/// date with what is installed and recorded now. A failure is a warning only.
fn refresh_report() {
    if let Err(error) = crate::release::installed()
        .and_then(|now| crate::check::refresh(&now, &crate::release::state(&now)))
    {
        eprintln!("recupdate: warning: the kept report of the last check was not brought up to date: {error:#}");
    }
}

/// Run `command` with its stdout read line by line. A JSON `progress` line is passed through
/// (JSON) or dropped (text); a JSON `step` line is shown indented (text) or dropped (JSON,
/// where recupdate's own steps count); a `failed` line's error names the failure; any other
/// line goes to stdout (text) or stderr (JSON). Stderr is recupdate's; with JSON, where an app
/// reads it, it is passed on by recupdate, so that the command does not stop when the app is
/// gone.
fn run_child(report: Report, mut command: Command) -> Result<()> {
    let shown = format!("{command:?}");
    if report.json {
        command.stderr(Stdio::piped());
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {shown}"))?;
    let stdout = child.stdout.take().context("the child's stdout")?;
    let errors = child
        .stderr
        .take()
        .map(|stderr| std::thread::spawn(|| pass_on(stderr)));
    let mut failure = None;
    for line in BufReader::new(stdout).lines() {
        let line = line.with_context(|| format!("reading the output of {shown}"))?;
        let parsed = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .filter(serde_json::Value::is_object);
        match parsed {
            Some(value) => match value["event"].as_str() {
                Some("progress") => {
                    if report.json {
                        println!("{line}");
                    }
                }
                Some("step") => {
                    if let Some(text) = value["text"].as_str() {
                        report.sub(text);
                    }
                }
                Some("failed") => failure = value["error"].as_str().map(str::to_string),
                _ if report.json => eprintln!("{line}"),
                _ => println!("{line}"),
            },
            None if report.json => eprintln!("{line}"),
            None => println!("{line}"),
        }
    }
    let status = child
        .wait()
        .with_context(|| format!("waiting for {shown}"))?;
    if let Some(errors) = errors {
        let _ = errors.join();
    }
    if status.success() {
        return Ok(());
    }
    Err(anyhow!(match failure {
        Some(error) => format!("{shown} failed: {error}"),
        None => format!("{shown} failed ({status})"),
    }))
}

/// Copy a child's error output to this process's, reading on when nothing takes it any more.
fn pass_on(mut from: impl Read) {
    let mut buffer = [0; 4096];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return,
            Ok(n) => {
                let _ = std::io::stderr().write_all(&buffer[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}
