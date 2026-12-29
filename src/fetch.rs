//! `recupdate fetch`: download and verify the release's files.

use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::release::{Archive, Verified};

pub const DEFAULT_CACHE_DIR: &str = "/var/cache/recupdate";

pub fn cache_dir() -> PathBuf {
    crate::util::env_path("RECUPDATE_CACHE_DIR", DEFAULT_CACHE_DIR)
}

/// How a fetch reports: each archive as it starts (`step`), and its bytes (`progress`).
pub struct Report<'a> {
    pub step: &'a dyn Fn(u32, &str),
    pub progress: &'a dyn Fn(u64, u64),
}

pub fn run(json: bool, reinstall: bool) -> Result<()> {
    match fetch(json, reinstall) {
        Ok(()) => Ok(()),
        Err(error) => {
            if json {
                let line = format!("{error:#}")
                    .lines()
                    .next()
                    .unwrap_or("failed")
                    .to_owned();
                println!("{}", json!({"event":"failed","error":line}));
            }
            Err(error)
        }
    }
}

fn fetch(json: bool, reinstall: bool) -> Result<()> {
    let step = |n: u32, text: &str| {
        if json {
            println!("{}", json!({"event":"step","n":n,"of":4,"text":text}));
        } else {
            eprintln!("[{n}/4] {text}");
        }
    };
    let progress = |done: u64, total: u64| {
        if json {
            println!("{}", json!({"event":"progress","done":done,"total":total}));
        }
    };
    step(1, "Checking the release channel");
    let installed = crate::release::installed()?;
    let state = crate::release::state(&installed);
    let channel = crate::release::load_next(crate::trust::Need::Required, &installed, &state)?;
    // A fetch names a release to install: it must be newer than the installed one, unless
    // that one is only partly installed or the reinstall flag says it is wanted again. The
    // channel itself accepts the installed serial (so `check` can report "up to date");
    // fetch does not.
    {
        let m = &channel.manifest;
        anyhow::ensure!(
            m.serial > installed.serial
                || (m.serial == installed.serial && (reinstall || !state.unfinished.is_empty())),
            "the channel holds {} {} (serial {}), which is not newer than the installed release {} (serial {}); nothing to fetch{}",
            m.os,
            m.version,
            m.serial,
            installed.os,
            installed.serial,
            if reinstall { "" } else { " (pass --reinstall to fetch the installed release again)" },
        );
    }
    if let Some(stale) = channel.freshness.as_ref().and_then(|f| f.stale.as_ref()) {
        // A plain line: recab passes it on in both of its modes.
        if json {
            println!("{}", stale.message);
        } else {
            eprintln!("{}", stale.message);
        }
    }
    let report = Report {
        step: &|n, text| step(n + 1, text),
        progress: &progress,
    };
    let dir = into_cache(&channel, &report)?;
    let m = &channel.manifest;
    if json {
        println!(
            "{}",
            json!({"event":"done","restart_needed":false,"version":m.version,"serial":m.serial})
        );
    } else {
        eprintln!(
            "fetched {} {} (serial {}) into {}",
            m.os,
            m.version,
            m.serial,
            dir.display()
        );
    }
    Ok(())
}

/// Download and verify the verified channel's release into `<cache>/<serial>/`; return that
/// folder. `report.step` is called with 1, 2, 3 for the three archives. Other serial folders
/// are removed afterwards, except the one an interrupted `apply` still needs.
pub fn into_cache(channel: &Verified, report: &Report) -> Result<PathBuf> {
    let m = &channel.manifest;
    let cache = cache_dir();
    let dir = cache.join(m.serial.to_string());
    // Before the folder is made: the download this waits for removes the folders it does not need.
    let _lock = lock_cache()?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;

    let keep = crate::apply::read_intent()
        .ok()
        .flatten()
        .map(|intent| intent.folder);
    // What nothing needs any more goes first: it may hold the room this download needs. The
    // installed release's folder is needed while that release is only partly installed.
    if let Ok(installed) = crate::release::installed() {
        let held = cache.join(installed.serial.to_string());
        let held = (held.join("release.json").exists()
            && !crate::release::state(&installed).unfinished.is_empty())
        .then_some(held);
        remove_releases(&cache, &[Some(&dir), keep.as_ref(), held.as_ref()])?;
    }
    require_room(&cache, &dir, m)?;

    archives(&dir, channel, report)?;

    // The verified manifest and its signature go last: their presence marks a complete fetch.
    crate::util::write_atomic(&dir.join("release.json"), &channel.bytes, 0o644)?;
    crate::util::write_atomic(&dir.join("release.json.sig"), &channel.sig, 0o644)?;

    remove_releases(&cache, &[Some(&dir), keep.as_ref()])?;
    Ok(dir)
}

/// recab's lock (`Target::lock` in tools/recab): its holder writes `<pid> <time> <command>` into it.
const RECAB_LOCK: &str = "/run/lock/recab.lock";

/// Whether another program than the one that started this holds recab's lock: a `recab update`
/// there may be installing an older release folder. The one that started it needs the new release.
fn recab_busy_elsewhere() -> bool {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let Ok(mut file) = fs::File::open(RECAB_LOCK) else {
        return false;
    };
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return false;
    }
    let mut holder = String::new();
    let _ = file.read_to_string(&mut holder);
    holder.split(' ').next() != Some(&std::os::unix::process::parent_id().to_string())
}

/// Remove the release folders in `cache` but those in `keep`; none while another program holds
/// recab's lock.
fn remove_releases(cache: &Path, keep: &[Option<&PathBuf>]) -> Result<()> {
    if recab_busy_elsewhere() {
        return Ok(());
    }
    for entry in fs::read_dir(cache)?.flatten() {
        let name = entry.file_name();
        let is_serial = name.to_string_lossy().chars().all(|c| c.is_ascii_digit());
        let path = entry.path();
        if is_serial && !keep.contains(&Some(&path)) && path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        }
    }
    Ok(())
}

/// Stop before the download when what is still missing of it does not fit, so that it does not
/// fill the disk and stay there.
fn require_room(cache: &Path, dir: &Path, m: &crate::release::Manifest) -> Result<()> {
    let missing = |dir: &Path, name: &str, size: u64| {
        let length = |file: String| fs::metadata(dir.join(file)).map(|f| f.len()).ok();
        if length(name.to_owned()) == Some(size) {
            0
        } else {
            size.saturating_sub(length(format!("{name}.part")).unwrap_or(0))
        }
    };
    let need = missing(dir, "base.tar.zst", m.base.size)
        .saturating_add(missing(dir, "boot.tar.zst", m.boot.size))
        .saturating_add(missing(dir, "recipes.tar.zst", m.recipes.size));
    let free = recboot::esp::free_bytes(cache)?;
    ensure!(
        need <= free,
        "the download needs {} MiB more, but {} has {} MiB free; free space there and run this \
again",
        need.div_ceil(1024 * 1024),
        cache.display(),
        free / (1024 * 1024)
    );
    Ok(())
}

/// Hold the cache lock until the returned file is dropped: two downloads into it at once would
/// write into one another's partial files. The second waits, then finds the finished files.
pub fn lock_cache() -> Result<fs::File> {
    use std::os::fd::AsRawFd;
    let cache = cache_dir();
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let lock_path = cache.join(".lock");
    let lock = crate::util::open_lock_file(&lock_path)?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!(
            "recupdate: waiting for another download into {}",
            cache.display()
        );
        // SAFETY: as above.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("locking {}", lock_path.display()));
        }
    }
    Ok(lock)
}

/// The release's three archives in `dir`: one that is there with the manifest's SHA-256
/// stays, any other is downloaded.
pub fn archives(dir: &Path, release: &Verified, report: &Report) -> Result<()> {
    let m = &release.manifest;
    (report.step)(1, "Downloading the base");
    get_archive(dir, "base.tar.zst", &m.base, release.plain_http, report)?;
    (report.step)(2, "Downloading the boot files");
    get_archive(dir, "boot.tar.zst", &m.boot, release.plain_http, report)?;
    (report.step)(3, "Downloading the recipes");
    get_archive(
        dir,
        "recipes.tar.zst",
        &m.recipes,
        release.plain_http,
        report,
    )?;
    Ok(())
}

pub fn get_archive(
    dir: &Path,
    name: &str,
    archive: &Archive,
    plain_http: bool,
    report: &Report,
) -> Result<()> {
    ensure!(
        archive.sha256.len() == 64 && archive.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "the manifest's sha256 for {name} is not a SHA-256"
    );
    let want = archive.sha256.to_ascii_lowercase();
    let file = dir.join(name);
    if fs::metadata(&file)
        .map(|m| m.len() == archive.size)
        .unwrap_or(false)
        && crate::net::sha256_file(&file)? == want
    {
        (report.progress)(archive.size, archive.size);
        return Ok(());
    }
    ensure!(
        archive.url.starts_with("https://") || (plain_http && archive.url.starts_with("http://")),
        "the manifest's address for {name} is not allowed: {} (https is required; http is accepted only when the channel itself is an http:// address)",
        archive.url
    );
    let part = dir.join(format!("{name}.part"));
    loop {
        let resumed = part.exists();
        let got = crate::net::download(&archive.url, &part, archive.size, &mut |done| {
            (report.progress)(done, archive.size)
        })?;
        if got == want {
            break;
        }
        fs::remove_file(&part).with_context(|| format!("removing {}", part.display()))?;
        // The start kept from an earlier run can be damaged (a power loss): once more, whole.
        ensure!(
            resumed,
            "{name} has SHA-256 {got}, the signed manifest says {want}; the download was removed"
        );
    }
    fs::set_permissions(&part, fs::Permissions::from_mode(0o644))?;
    fs::rename(&part, &file).with_context(|| format!("renaming {}", part.display()))?;
    Ok(())
}
