//! `recupdate apply`: install a release on a mutable installation (docs/release-engineering.md
//! §6b and §10). Root only; an A/B installation is refused and pointed at `recab update`.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use crate::error::{self, ErrorClass};
use crate::release::Manifest;

const STEPS: u32 = 5;
const INTENT: &str = "applying.json";
const DEFAULT_LOCK: &str = "/run/lock/recupdate-apply.lock";
const ROOT_MIN_HEADROOM: u64 = 256 * 1024 * 1024;
const TAIL_MISMATCH_MARKER: &str = "RECUPDATE_TAIL_MISMATCH";

fn lock_path() -> PathBuf {
    crate::util::env_path("RECUPDATE_APPLY_LOCK", DEFAULT_LOCK)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Intent {
    pub schema: u32,
    pub version: String,
    pub serial: u64,
    pub folder: PathBuf,
    pub step: Step,
    #[serde(default)]
    pub reinstall: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Step {
    ApplyRelease,
    Boot,
}

pub fn intent_path() -> PathBuf {
    crate::check::state_dir().join(INTENT)
}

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
        Ok(()) => crate::util::sync_dir(&crate::check::state_dir()),
    }
}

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

    fn note(self, text: &str) {
        if self.json {
            println!("{}", json!({"event":"note","text":text}));
        } else {
            println!("  {text}");
        }
    }

    fn sub(self, text: &str) {
        if !self.json {
            println!("  {text}");
        }
    }

    fn stale(self, channel: &crate::release::Verified) {
        if let Some(stale) = channel.freshness.as_ref().and_then(|f| f.stale.as_ref()) {
            self.note(&stale.message);
        }
    }

    fn progress(self, done: u64, total: u64, phase: &str) {
        if self.json {
            println!(
                "{}",
                json!({"event":"progress","done":done,"total":total,"phase":phase,"source":"recupdate"})
            );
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

    fn failed(self, err: &anyhow::Error) {
        if self.json {
            println!("{}", error::failed_json(err));
        }
    }
}

pub fn run(
    json: bool,
    dry_run: bool,
    reinstall: bool,
    allow_initramfs_without_unlock: bool,
) -> Result<()> {
    let report = Report { json };
    let res = if dry_run {
        plan(json, reinstall, allow_initramfs_without_unlock)
    } else {
        apply(report, reinstall, allow_initramfs_without_unlock)
    };
    match res {
        Ok(()) => Ok(()),
        Err(err) => {
            let err = crate::stop::or_stopped(err);
            report.failed(&err);
            Err(err)
        }
    }
}

fn require_root() -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Err(error::permission("recupdate apply must run as root"));
    }
    Ok(())
}

fn required_root_bytes(manifest: &Manifest) -> u64 {
    ROOT_MIN_HEADROOM.saturating_add(manifest.base.size / 2)
}

fn check_root_room(manifest: &Manifest) -> Result<()> {
    let need = required_root_bytes(manifest);
    let free = recboot::esp::free_bytes(Path::new("/"))?;
    if free < need {
        return Err(error::refuse(format!(
            "the root filesystem (/) needs at least {} MiB free to apply {} {}, but has {} MiB free; free space and run `recupdate apply` again",
            need.div_ceil(1024 * 1024),
            manifest.os,
            manifest.version,
            free / (1024 * 1024)
        )));
    }
    Ok(())
}

fn plan(json: bool, reinstall: bool, allow_initramfs_without_unlock: bool) -> Result<()> {
    require_root()?;
    crate::boot::require_mutable()?;
    let installed = crate::release::installed()?;
    let state = crate::release::state(&installed);
    let boot = crate::boot::prepare()?;
    let recipe = recipe_path()?;
    let channel = crate::release::load_next(crate::trust::Need::BestEffort, &installed, &state)?;
    let m = &channel.manifest;
    let up_to_date = m.serial == installed.serial && !reinstall && state.unfinished.is_empty();
    let root_need = required_root_bytes(m);
    let root_free = recboot::esp::free_bytes(Path::new("/")).unwrap_or(0);
    let cache_dir = crate::fetch::cache_dir();
    let cache_free = recboot::esp::free_bytes(&cache_dir).unwrap_or(0);
    let esp_free = recboot::esp::free_bytes(boot.esp_path()).unwrap_or(0);
    let mut warnings = Vec::new();
    if let Some(stale) = channel.freshness.as_ref().and_then(|f| f.stale.as_ref()) {
        warnings.push(stale.message.clone());
    }
    if root_free < root_need {
        warnings.push(format!(
            "insufficient space on /: needs {} MiB, {} MiB free",
            root_need.div_ceil(1024 * 1024),
            root_free / (1024 * 1024)
        ));
    }
    let cached_dir = cache_dir.join(m.serial.to_string());
    let boot_checked = if cached_dir.join("boot.tar.zst").is_file() {
        boot.check_release(&cached_dir, m, allow_initramfs_without_unlock, reinstall)?;
        true
    } else {
        false
    };
    let steps = if up_to_date {
        Vec::new()
    } else {
        vec![
            "fetch",
            "record-intent",
            "apply-release",
            "install-boot-entries",
            "clear-intent",
        ]
    };
    if json {
        println!(
            "{}",
            json!({
                "schema": 1,
                "mode": "mutable",
                "up_to_date": up_to_date,
                "reinstall": reinstall,
                "installed": { "os": installed.os, "version": installed.version, "serial": installed.serial },
                "target": { "os": m.os, "version": m.version, "serial": m.serial, "download_bytes": m.download_bytes() },
                "booted_entry": boot.booted_id(),
                "new_entry": format!("{}-{}.conf", m.os.to_ascii_lowercase(), m.serial),
                "safe_entry": format!("{}-{}-safe.conf", m.os.to_ascii_lowercase(), m.serial),
                "recipe": recipe.display().to_string(),
                "space": {
                    "root_required_bytes": root_need,
                    "root_free_bytes": root_free,
                    "cache_free_bytes": cache_free,
                    "esp_free_bytes": esp_free,
                },
                "boot_archive_checked": boot_checked,
                "supports_base_prefix": state.supports_base_prefix,
                "steps": steps,
                "warnings": warnings,
            })
        );
        return Ok(());
    }
    if up_to_date {
        println!("{} {} is up to date; nothing to apply.", m.os, installed.version);
        return Ok(());
    }
    println!(
        "Plan: update {} {} (serial {}) -> {} (serial {})",
        installed.os, installed.version, installed.serial, m.version, m.serial
    );
    println!("  recipe: {}", recipe.display());
    println!("  download: {} MiB", m.download_bytes() / (1024 * 1024));
    println!(
        "  space: / {} MiB free (need {} MiB), cache {} MiB free, /boot {} MiB free",
        root_free / (1024 * 1024),
        root_need.div_ceil(1024 * 1024),
        cache_free / (1024 * 1024),
        esp_free / (1024 * 1024)
    );
    println!("  booted entry: {}", boot.booted_id());
    println!(
        "  new entries: {}-{}.conf and {}-{}-safe.conf",
        m.os.to_ascii_lowercase(),
        m.serial,
        m.os.to_ascii_lowercase(),
        m.serial
    );
    if !boot_checked {
        println!("  note: boot.tar.zst is not cached yet; ESP room and LUKS unlock checks run after fetch.");
    }
    for w in warnings {
        println!("  warning: {w}");
    }
    Ok(())
}

fn lock() -> Result<fs::File> {
    use std::os::fd::AsRawFd;
    let path = lock_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let file = crate::util::open_lock_file(&path)?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(error::refuse("another `recupdate apply` is running"));
    }
    Ok(file)
}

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
    locks.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        matches!(fields[..], [_, "FLOCK", _, "WRITE", _, file, ..] if file == id)
    })
}

fn fetch(report: Report, channel: &crate::release::Verified, full: bool) -> Result<PathBuf> {
    let supports_prefix = crate::release::installed()
        .map(|inst| crate::release::state(&inst).supports_base_prefix)
        .unwrap_or(false);
    with_fetch_report(report, |r| {
        crate::fetch::into_cache_opts(channel, r, supports_prefix, full)
    })
}

fn with_fetch_report<T>(report: Report, run: impl FnOnce(&crate::fetch::Report) -> T) -> T {
    run(&crate::fetch::Report {
        step: &|_, text| report.sub(text),
        progress: &|done, total| report.progress(done, total, "download"),
    })
}

fn newer_release(report: Report, serial: u64) -> Result<Option<(Manifest, PathBuf)>> {
    let channel = crate::release::load_channel(crate::trust::Need::Required)?;
    if channel.manifest.serial <= serial {
        return Ok(None);
    }
    report.stale(&channel);
    recipe_path()?;
    report.sub(&format!(
        "{} {} is newer; downloading it instead",
        channel.manifest.os, channel.manifest.version
    ));
    let folder = fetch(report, &channel, false)?;
    Ok(Some((channel.manifest, folder)))
}

fn recipe_path() -> Result<PathBuf> {
    crate::util::which("recipe").ok_or_else(|| {
        error::refuse(format!(
            "recupdate apply needs 'recipe' on PATH (searched: {}). It is part of the base \
system; nothing was changed. Run it from a root shell whose PATH includes /usr/bin.",
            std::env::var_os("PATH")
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default()
        ))
    })
}

fn scan_recipe_new(dir: &Path, out: &mut BTreeMap<PathBuf, Option<SystemTime>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            scan_recipe_new(&path, out);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".recipe-new"))
        {
            out.insert(path, meta.modified().ok());
        }
    }
}

fn snapshot_recipe_new() -> BTreeMap<PathBuf, Option<SystemTime>> {
    let mut map = BTreeMap::new();
    scan_recipe_new(Path::new("/etc"), &mut map);
    map
}

fn apply(report: Report, reinstall: bool, allow_initramfs_without_unlock: bool) -> Result<()> {
    require_root()?;
    crate::boot::require_mutable()?;
    let ended = {
        let _lock = lock()?;
        apply_locked(report, reinstall, allow_initramfs_without_unlock)
    };
    refresh_report();
    ended
}

fn apply_locked(
    report: Report,
    reinstall: bool,
    allow_initramfs_without_unlock: bool,
) -> Result<()> {
    remove_stale_temps();
    let boot = crate::boot::prepare()?;

    let unchanged = |err: anyhow::Error| {
        let err = crate::stop::or_stopped(err);
        if error::error_class(&err).is_some() {
            err
        } else {
            error::refuse(format!("{err:#}; nothing on this system changed"))
        }
    };
    let intent = read_intent()?;
    let mut recipe = match &intent {
        Some(intent) if intent.step == Step::Boot => None,
        _ => Some(recipe_path()?),
    };
    let resuming = intent.is_some();
    let reinstall = reinstall || intent.as_ref().is_some_and(|intent| intent.reinstall);
    let mut channel_for_retry: Option<crate::release::Verified> = None;

    let (manifest, folder, step): (Manifest, PathBuf, Step) = match intent {
        Some(intent) => 'resume: {
            report.step(
                1,
                &format!(
                    "Checking the downloaded release of the interrupted update ({} {})",
                    intent.version, intent.serial
                ),
            );
            crate::stop::check()?;
            let newer = newer_release(report, intent.serial).unwrap_or_else(|err| {
                report.sub(&format!("{err:#}; going on with the downloaded release"));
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
                let _cache = crate::fetch::lock_cache()?;
                let use_prefix = release.manifest.base.prefix.as_ref().is_some_and(|p| {
                    fs::metadata(intent.folder.join("base.tar.zst"))
                        .map(|m| m.len() == p.size)
                        .unwrap_or(false)
                });
                with_fetch_report(report, |r| {
                    crate::fetch::archives_opts(&intent.folder, &release, r, use_prefix, false)
                })?;
                Ok(release)
            }) {
                Ok(release) => {
                    let manifest = release.manifest.clone();
                    channel_for_retry = Some(release);
                    (manifest, intent.folder, intent.step)
                }
                Err(err) => {
                    report.sub(&format!(
                        "{err:#}; downloading the channel's release to finish the update"
                    ));
                    let channel = crate::release::load_channel(crate::trust::Need::Required)
                        .map_err(|e| {
                            error::partial(format!(
                                "{e:#}; the interrupted update is still recorded in {}, run \
`recupdate apply` again",
                                intent_path().display()
                            ))
                        })?;
                    report.stale(&channel);
                    let installed_now = crate::release::installed().map_err(|e| {
                        error::partial(format!(
                            "{e:#}; the interrupted update is still recorded in {}, run \
`recupdate apply` again",
                            intent_path().display()
                        ))
                    })?;
                    let unfinished = channel.manifest.serial == installed_now.serial
                        && !crate::release::state(&installed_now).complete;
                    if channel.manifest.serial <= installed_now.serial && !reinstall && !unfinished
                    {
                        return Err(error::refuse(format!(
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
                        )));
                    }
                    let folder = fetch(report, &channel, false).map_err(|e| {
                        error::partial(format!(
                            "{e:#}; the interrupted update is still recorded in {}, run \
`recupdate apply` again",
                            intent_path().display()
                        ))
                    })?;
                    let manifest = channel.manifest.clone();
                    channel_for_retry = Some(channel);
                    (manifest, folder, Step::ApplyRelease)
                }
            }
        }
        None => {
            report.step(1, "Downloading and checking the release");
            crate::stop::check()?;
            let installed = crate::release::installed().map_err(unchanged)?;
            let state = crate::release::state(&installed);
            let channel =
                crate::release::load_next(crate::trust::Need::Required, &installed, &state)
                    .map_err(unchanged)?;
            report.stale(&channel);
            let m = &channel.manifest;
            if m.serial < installed.serial {
                return Err(error::refuse(format!(
                    "the channel holds {} {} (serial {}), which is older than the installed release {} (serial {}); refusing it",
                    m.os, m.version, m.serial, installed.os, installed.serial,
                )));
            }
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
            check_root_room(m).map_err(unchanged)?;
            let folder = fetch(report, &channel, false).map_err(unchanged)?;
            let manifest = channel.manifest.clone();
            channel_for_retry = Some(channel);
            (manifest, folder, Step::ApplyRelease)
        }
    };

    let resumed = resuming && step == Step::ApplyRelease && !reinstall;
    let step = match crate::release::installed() {
        Ok(installed)
            if resumed
                && installed.serial == manifest.serial
                && crate::release::read_state(&installed).is_ok_and(|state| state.complete) =>
        {
            recipe = None;
            Step::Boot
        }
        _ => step,
    };
    if step == Step::ApplyRelease && recipe.is_none() {
        recipe = Some(recipe_path()?);
    }

    if step == Step::ApplyRelease {
        check_root_room(&manifest).map_err(|err| {
            if resuming {
                error::partial(format!(
                    "{err:#}; the interrupted update is still recorded in {}",
                    intent_path().display()
                ))
            } else {
                unchanged(err)
            }
        })?;
        boot.check_release(&folder, &manifest, allow_initramfs_without_unlock, reinstall)
            .map_err(|err| {
                if resuming {
                    error::partial(format!(
                        "{err:#}; the interrupted update is still recorded in {}",
                        intent_path().display()
                    ))
                } else {
                    unchanged(err)
                }
            })?;
    }

    crate::stop::check()?;
    // Hold shutdown/sleep/idle inhibitor across steps 2–5.
    let _inhibit = crate::inhibit::Inhibitor::acquire(&format!(
        "Installing {} {} (serial {})",
        manifest.os, manifest.version, manifest.serial
    ));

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
    refresh_report();

    let recorded = |err: anyhow::Error| {
        let err = crate::stop::or_stopped(err);
        if error::error_class(&err) == Some(ErrorClass::Stopped) {
            return err;
        }
        error::partial(format!(
            "{err:#}; the update is recorded in {}: run `recupdate apply` again to finish it",
            intent_path().display()
        ))
    };

    if let Some(recipe) = &recipe {
        crate::stop::check()?;
        let before_new = snapshot_recipe_new();
        report.step(
            3,
            &format!("Applying the release to this system ({})", recipe.display()),
        );
        let run_recipe = || {
            let mut command = Command::new(recipe);
            command.args(["--system", "apply-release"]).arg(&folder);
            if reinstall {
                command.arg("--reinstall");
            }
            run_child(report, command)
        };
        if let Err(err) = run_recipe() {
            if is_tail_mismatch(&err) {
                report.note(
                    "The local compiler image no longer matches the release tail; downloading the rest of base.tar.zst and retrying.",
                );
                let retry_channel = match &channel_for_retry {
                    Some(c) => Ok(c),
                    None => Err(anyhow!("no channel metadata for full-base retry")),
                };
                if let Ok(channel) = retry_channel {
                    fetch(report, channel, true).map_err(recorded)?;
                    run_recipe().map_err(recorded)?;
                } else {
                    return Err(recorded(err));
                }
            } else {
                return Err(recorded(err));
            }
        }
        let after_new = snapshot_recipe_new();
        let added: Vec<String> = after_new
            .iter()
            .filter(|(path, mtime)| before_new.get(*path) != Some(*mtime))
            .map(|(path, _)| path.display().to_string())
            .collect();
        if !added.is_empty() {
            report.note(&format!(
                "Kept your edited /etc files and wrote {} new default file(s): {}. Compare and adopt changes you want, then remove the .recipe-new files.",
                added.len(),
                added.join(", ")
            ));
        }
        intent.step = Step::Boot;
        write_intent(&intent).map_err(recorded)?;
        refresh_report();
    } else {
        report.step(3, "Applying the release to this system (already done)");
    }

    // Atomic boot swap + intent clear: no stop check inside steps 4-5.
    report.step(4, "Installing the new kernel as the default boot entry");
    let installed = crate::boot::prepare()
        .and_then(|boot| boot.install(&folder, &manifest, allow_initramfs_without_unlock, reinstall))
        .map_err(|err| {
            error::partial(format!(
                "{err:#}; the release is applied, but the previous kernel stays the default \
boot entry. The update is recorded in {}: run `recupdate apply` again to install the new kernel",
                intent_path().display()
            ))
        })?;

    report.step(5, "Removing the update record");
    touch_release_record();
    clear_intent()?;
    refresh_report();
    let boot = match (&installed.previous, installed.replaced_in_place) {
        (_, true) => format!(
            "the boot entry {} was replaced in place.",
            installed.entry
        ),
        (Some(previous), false) => format!(
            "the boot entry {} is the default, and '{previous}' stays in the boot menu as the previous kernel.",
            installed.entry
        ),
        (None, false) => format!("the boot entry {} stays as it is.", installed.entry),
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

fn is_tail_mismatch(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains(TAIL_MISMATCH_MARKER)
}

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

fn refresh_report() {
    if let Err(error) = crate::release::installed()
        .and_then(|now| crate::check::refresh(&now, &crate::release::state(&now)))
    {
        eprintln!("recupdate: warning: the kept report of the last check was not brought up to date: {error:#}");
    }
}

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
    crate::stop::set_child(Some(child.id()));
    let stdout = child.stdout.take().context("the child's stdout")?;
    let errors = child
        .stderr
        .take()
        .map(|stderr| std::thread::spawn(|| pass_on(stderr)));
    let read: Result<(Option<String>, bool)> = (|| {
        let mut failure = None;
        let mut tail_mismatch = false;
        for line in BufReader::new(stdout).lines() {
            let line = line.with_context(|| format!("reading the output of {shown}"))?;
            if line.contains(TAIL_MISMATCH_MARKER) {
                tail_mismatch = true;
            }
            let parsed = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .filter(serde_json::Value::is_object);
            match parsed {
                Some(mut value) => match value["event"].as_str() {
                    Some("progress") => {
                        if report.json {
                            if let Some(obj) = value.as_object_mut() {
                                obj.entry("phase").or_insert_with(|| json!("apply"));
                                obj.entry("source").or_insert_with(|| json!("recipe"));
                            }
                            println!("{}", serde_json::to_string(&value).unwrap_or(line));
                        }
                    }
                    Some("step") => {
                        if let Some(text) = value["text"].as_str() {
                            report.sub(text);
                        }
                    }
                    Some("failed") => {
                        if value["class"].as_str() == Some("tail_mismatch") {
                            tail_mismatch = true;
                        }
                        failure = value["error"].as_str().map(str::to_string);
                    }
                    _ if report.json => eprintln!("{line}"),
                    _ => println!("{line}"),
                },
                None if report.json => eprintln!("{line}"),
                None => println!("{line}"),
            }
        }
        Ok((failure, tail_mismatch))
    })();
    crate::stop::set_child(None);
    let (failure, tail_mismatch) = read?;
    crate::stop::check()?;
    let status = child
        .wait()
        .with_context(|| format!("waiting for {shown}"))?;
    if let Some(errors) = errors {
        let _ = errors.join();
    }
    if status.success() {
        return Ok(());
    }
    let marker = if tail_mismatch {
        format!(" {TAIL_MISMATCH_MARKER}")
    } else {
        String::new()
    };
    Err(anyhow!(match failure {
        Some(error) => format!("{shown} failed{marker}: {error}"),
        None => format!("{shown} failed ({status}){marker}"),
    }))
}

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
