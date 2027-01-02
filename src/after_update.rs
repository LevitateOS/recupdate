//! `recupdate after-update`: the base-move check, once per release, at boot.
//!
//! An update replaces the whole base. A program the person installed on top of it (any package
//! of Recipe's system receipt other than the base) may need a library the new base no longer
//! has: most of all after a base move, such as AcornOS from Alpine v3.24 to v3.25. The update
//! itself cannot check it: `apply-release` runs in the booted root's Recipe, before the new
//! base runs. So the new base checks itself on its first boot.
//!
//! The job runs at every boot (a systemd unit enabled by a link under `/usr/lib`, an OpenRC
//! script in the `default` runlevel) and does nothing when the serial of the installed release
//! (`/usr/lib/levitate/release.json`) is [`CHECKED_SERIAL`] and the release is complete in this
//! root (`recipe --system release-state`). It first brings the kept
//! report of the last check up to date (`check::refresh`), so that the first login after an
//! update that left packages of the earlier release says so, and then runs
//! `recipe --system check-libraries --json`, which reads files and runs nothing, and writes
//! [`AFTER_UPDATE`]: one entry per package whose programs need a library the root no longer has,
//! with the way forward Recipe gives. The serial is recorded only when the check ran and the
//! release is complete, so a check that could not run is tried again at the next boot, and one
//! of a partly installed release is made again until that is finished. The job never fails the boot: every
//! problem is written into the file and printed, and it exits 0.
//!
//! `recupdate notify-user` shows one notice per entry (`notify::after_update`).

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::process::Command;

/// The serial whose check ran, in the state folder.
pub const CHECKED_SERIAL: &str = "checked-serial";
/// The result of the last check, in the state folder.
pub const AFTER_UPDATE: &str = "after-update.json";

/// One package whose programs need libraries the root no longer has.
#[derive(Serialize, Deserialize, Clone)]
pub struct Entry {
    pub package: String,
    /// The missing libraries (`DT_NEEDED` names), sorted.
    pub libraries: Vec<String>,
    /// The package's files that need them, relative to the root.
    pub files: Vec<String>,
    /// The command that repairs it, as Recipe gives it.
    pub way_forward: String,
}

impl Entry {
    /// The line a person reads.
    pub fn message(&self) -> String {
        let libraries = match self.libraries.as_slice() {
            [] => "a library".to_owned(),
            [one] => one.clone(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        };
        format!(
            "After this release, '{}' needs {libraries}, which the system no longer has. Way forward: {}",
            self.package, self.way_forward
        )
    }
}

/// [`AFTER_UPDATE`].
#[derive(Serialize, Deserialize)]
pub struct Report {
    pub schema: u32,
    /// The release this check is for.
    pub serial: u64,
    pub version: String,
    pub checked_at: String,
    pub entries: Vec<Entry>,
    /// Why the check could not run (then `entries` is empty and it runs again at the next boot).
    pub error: Option<String>,
}

/// The output of `recipe --system check-libraries --json`.
#[derive(Deserialize)]
struct CheckLibraries {
    schema_version: u32,
    broken: Vec<Broken>,
}

#[derive(Deserialize)]
struct Broken {
    package: String,
    file: String,
    missing: Vec<String>,
    way_forward: String,
}

pub fn run() -> Result<()> {
    if let Err(error) = check() {
        eprintln!("recupdate after-update: {error:#}");
    }
    Ok(())
}

const RECEIPT_PATH: &str = "/usr/lib/recipe/system.json";

/// Stamp of the system receipt (`dev:ino:len:mtime_sec:mtime_nsec`) so boots
/// and logins can confirm `/usr/lib/recipe/system.json` is unchanged in one
/// `stat()` instead of spawning `recipe --system release-state`.
fn receipt_stamp() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(RECEIPT_PATH).ok()?;
    Some(format!(
        "{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

/// Whether the release of this serial is complete and its check ran ([`CHECKED_SERIAL`]).
/// Accepts both the new `<serial> <receipt_stamp>` format and the legacy `<serial>` format.
pub fn is_checked(serial: u64) -> bool {
    let Ok(text) = fs::read_to_string(crate::check::state_dir().join(CHECKED_SERIAL)) else {
        return false;
    };
    let mut parts = text.split_whitespace();
    let Some(saved_serial) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    if saved_serial != serial {
        return false;
    }
    match parts.next() {
        Some(saved_stamp) => receipt_stamp().as_deref() == Some(saved_stamp),
        None => true,
    }
}

/// Fast path for `after-update` and `notify-user`: true when `checked-serial`
/// matches both `serial` and the current receipt's `stat()` identity.
pub fn is_checked_matching_receipt(serial: u64) -> bool {
    let Ok(text) = fs::read_to_string(crate::check::state_dir().join(CHECKED_SERIAL)) else {
        return false;
    };
    let mut parts = text.split_whitespace();
    let Some(saved_serial) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let Some(saved_stamp) = parts.next() else {
        return false;
    };
    saved_serial == serial && receipt_stamp().as_deref() == Some(saved_stamp)
}

fn check() -> Result<()> {
    let installed = crate::release::installed()?;
    if is_checked_matching_receipt(installed.serial) {
        return Ok(());
    }
    // From before the state is read, so a change while this runs counts as one after it.
    let stamp = receipt_stamp();
    let state = crate::release::state(&installed);
    let complete = state.unfinished.is_empty();
    if state.answered() && state.complete {
        remove_downloads(installed.serial);
    }
    // The other root of an A/B pair can hold the same release and be complete while this one
    // is not, and the state folder is theirs both.
    if complete && is_checked(installed.serial) {
        return Ok(());
    }
    let dir = crate::check::state_dir();
    let checked = dir.join(CHECKED_SERIAL);
    if let Err(error) = crate::check::refresh(&installed, &state) {
        eprintln!("recupdate after-update: the kept report of the last check was not brought up to date: {error:#}");
    }
    let (entries, error) = match check_libraries() {
        Ok(entries) => (entries, None),
        Err(error) => (
            Vec::new(),
            Some(format!("the library check could not run: {error:#}")),
        ),
    };
    let report = Report {
        schema: 1,
        serial: installed.serial,
        version: installed.version,
        checked_at: crate::util::now_rfc3339(),
        entries,
        error,
    };
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut text = serde_json::to_vec_pretty(&report)?;
    text.push(b'\n');
    crate::util::write_atomic(&dir.join(AFTER_UPDATE), &text, 0o644)?;
    if let Some(error) = &report.error {
        bail!("{error}; it runs again at the next boot");
    }
    if complete {
        // No stamp for a release with something left to finish other than a package (an
        // interrupted apply, a cache): then Recipe is asked at every login, which says so.
        let body = match stamp.filter(|_| state.complete) {
            Some(stamp) => format!("{} {stamp}\n", report.serial),
            None => format!("{}\n", report.serial),
        };
        crate::util::write_atomic(&checked, body.as_bytes(), 0o644)?;
    } else if checked.exists() {
        fs::remove_file(&checked).with_context(|| format!("removing {}", checked.display()))?;
    }
    for entry in &report.entries {
        println!("{}", entry.message());
    }
    Ok(())
}

/// Remove the archives the installed release was downloaded as: it is installed as a whole, so
/// nothing reads them again. An update still recorded keeps them. Acquires the cache lock and
/// leaves the cache untouched if recab holds its lock.
fn remove_downloads(serial: u64) {
    if !matches!(crate::apply::read_intent(), Ok(None)) {
        return;
    }
    let Ok(_lock) = crate::fetch::lock_cache() else {
        return;
    };
    if crate::fetch::recab_busy_elsewhere() {
        return;
    }
    let dir = crate::fetch::cache_dir().join(serial.to_string());
    if !dir.is_dir() {
        return;
    }
    for name in [
        "base.tar.zst",
        "boot.tar.zst",
        "recipes.tar.zst",
        "release.json",
        "release.json.sig",
    ] {
        let path = dir.join(name);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                eprintln!(
                    "recupdate after-update: could not remove {}: {error}",
                    path.display()
                );
            }
            _ => {}
        }
    }
    // Remove the folder itself once emptied (ignore if partial or extra files remain).
    let _ = fs::remove_dir(&dir);
}

/// `recupdate report [--json]`: print the after-update library report, fallback-kernel state,
/// and release support status.
pub fn report(json: bool) -> Result<()> {
    let installed = crate::release::installed().ok();
    let os = crate::release::os_release().ok();
    let fallback_kernel = installed.as_ref().and_then(crate::boot::fallback_kernel);
    let after = read_report();
    let (support_end, support_state) = match os.as_ref() {
        Some(os) => {
            let local = crate::check::support_summary(os);
            (local.0, local.1)
        }
        None => (None, None),
    };
    if json {
        let out = serde_json::json!({
            "schema": 1,
            "installed": installed.as_ref().map(|i| serde_json::json!({
                "os": i.os,
                "version": i.version,
                "serial": i.serial,
            })),
            "fallback_kernel": fallback_kernel,
            "support_end": support_end,
            "support_state": support_state,
            "after_update": after,
        });
        println!("{}", serde_json::to_string(&out)?);
        return Ok(());
    }
    if let Some(inst) = &installed {
        println!("Installed: {} {} (serial {})", inst.os, inst.version, inst.serial);
    }
    if let Some(entry) = &fallback_kernel {
        println!(
            "Fallback kernel: booted from '{entry}' instead of the installed release's kernel."
        );
    }
    if let (Some(state), Some(end)) = (support_state, support_end.as_deref()) {
        if let Some(line) = crate::check::support_line(Some(state), end) {
            println!("{line}");
        } else {
            println!("Support: {state} (until {end})");
        }
    }
    match after {
        None => println!("After-update library check: no report recorded yet."),
        Some(report) => {
            println!(
                "After-update library check (serial {}, version {}, {}):",
                report.serial, report.version, report.checked_at
            );
            if let Some(err) = &report.error {
                println!("  error: {err}");
            } else if report.entries.is_empty() {
                println!("  no missing libraries found.");
            } else {
                for entry in &report.entries {
                    println!("  - {}", entry.message());
                }
            }
        }
    }
    Ok(())
}

/// Runs Recipe's library check on the booted root and groups its findings by package.
fn check_libraries() -> Result<Vec<Entry>> {
    let recipe = crate::util::which("recipe").context("'recipe' is not on PATH")?;
    let output = Command::new(&recipe)
        .args(["--system", "check-libraries", "--json"])
        .output()
        .with_context(|| format!("running {}", recipe.display()))?;
    ensure!(
        output.status.success(),
        "{} --system check-libraries --json failed ({}): {}",
        recipe.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let parsed: CheckLibraries = serde_json::from_slice(&output.stdout)
        .context("recipe --system check-libraries --json printed no report this recupdate reads")?;
    ensure!(
        parsed.schema_version == 1,
        "recipe --system check-libraries printed schema {}, this recupdate reads schema 1",
        parsed.schema_version
    );
    let mut entries: Vec<Entry> = Vec::new();
    for broken in parsed.broken {
        let entry = match entries.iter_mut().find(|e| e.package == broken.package) {
            Some(entry) => entry,
            None => {
                entries.push(Entry {
                    package: broken.package.clone(),
                    libraries: Vec::new(),
                    files: Vec::new(),
                    way_forward: broken.way_forward.clone(),
                });
                entries.last_mut().expect("just pushed")
            }
        };
        entry.files.push(broken.file);
        entry.libraries.extend(broken.missing);
        entry.libraries.sort();
        entry.libraries.dedup();
    }
    Ok(entries)
}

/// The last report, when a check has written one.
pub fn read_report() -> Option<Report> {
    let path = crate::check::state_dir().join(AFTER_UPDATE);
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}
