//! `recupdate fetch`: download and verify the release's files.

use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::error;
use crate::release::{Archive, BasePrefix, BaseTail, Verified};

pub const DEFAULT_CACHE_DIR: &str = "/var/cache/recupdate";

pub fn cache_dir() -> PathBuf {
    crate::util::env_path("RECUPDATE_CACHE_DIR", DEFAULT_CACHE_DIR)
}

/// How a fetch reports: each archive as it starts (`step`), and its bytes (`progress`).
pub struct Report<'a> {
    pub step: &'a dyn Fn(u32, &str),
    pub progress: &'a dyn Fn(u64, u64),
}

pub fn run(json: bool, reinstall: bool, expected_serial: Option<u64>, full: bool) -> Result<()> {
    match fetch(json, reinstall, expected_serial, full) {
        Ok(()) => Ok(()),
        Err(err) => {
            let err = crate::stop::or_stopped(err);
            if json {
                println!("{}", error::failed_json(&err));
            }
            Err(err)
        }
    }
}

fn fetch(json: bool, reinstall: bool, expected_serial: Option<u64>, full: bool) -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Err(error::permission("recupdate fetch must run as root"));
    }
    let step = |n: u32, text: &str| {
        if json {
            println!("{}", json!({"event":"step","n":n,"of":4,"text":text}));
        } else {
            eprintln!("[{n}/4] {text}");
        }
    };
    let progress = |done: u64, total: u64| {
        if json {
            println!(
                "{}",
                json!({"event":"progress","done":done,"total":total,"phase":"download","source":"recupdate"})
            );
        }
    };
    step(1, "Checking the release channel");
    crate::stop::check()?;
    let installed = crate::release::installed()?;
    let state = crate::release::state(&installed);
    let channel = crate::release::load_next(crate::trust::Need::Required, &installed, &state)?;
    let m = &channel.manifest;
    if let Some(wanted) = expected_serial {
        if m.serial != wanted {
            return Err(error::refuse(format!(
                "the channel holds serial {}, but --serial {wanted} was requested; refusing to fetch a different release",
                m.serial
            )));
        }
    }
    if !(m.serial > installed.serial
        || (m.serial == installed.serial && (reinstall || !state.unfinished.is_empty())))
    {
        return Err(error::refuse(format!(
            "the channel holds {} {} (serial {}), which is not newer than the installed release {} (serial {}); nothing to fetch{}",
            m.os,
            m.version,
            m.serial,
            installed.os,
            installed.serial,
            if reinstall { "" } else { " (pass --reinstall to fetch the installed release again)" },
        )));
    }
    if let Some(stale) = channel.freshness.as_ref().and_then(|f| f.stale.as_ref()) {
        if json {
            println!("{}", json!({"event":"note","text":stale.message}));
        } else {
            eprintln!("{}", stale.message);
        }
    }
    let report = Report {
        step: &|n, text| step(n + 1, text),
        progress: &progress,
    };
    let dir = into_cache_opts(&channel, &report, state.supports_base_prefix, full)?;
    if json {
        println!(
            "{}",
            json!({
                "event":"done",
                "restart_needed":false,
                "version":m.version,
                "serial":m.serial,
                "folder":dir.display().to_string()
            })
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
/// folder. `report.step` is called with 1, 2, 3 for the three archives.
pub fn into_cache_opts(
    channel: &Verified,
    report: &Report,
    supports_base_prefix: bool,
    force_full: bool,
) -> Result<PathBuf> {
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
    let use_prefix = !force_full
        && supports_base_prefix
        && can_skip_tail(&m.base.prefix, &m.base.tail);
    let base_target_size = if use_prefix {
        m.base.prefix.as_ref().map(|p| p.size).unwrap_or(m.base.size)
    } else {
        m.base.size
    };
    require_room(&cache, &dir, m, base_target_size)?;

    archives_opts(&dir, channel, report, use_prefix, force_full)?;

    // The verified manifest and its signature go last: their presence marks a complete fetch.
    crate::util::write_atomic(&dir.join("release.json"), &channel.bytes, 0o644)?;
    crate::util::write_atomic(&dir.join("release.json.sig"), &channel.sig, 0o644)?;

    remove_releases(&cache, &[Some(&dir), keep.as_ref()])?;
    Ok(dir)
}

fn sha_ok(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// True when `base.prefix` and `base.tail` are valid and the running root already holds the
/// exact compiler-image tail file.
fn can_skip_tail(prefix: &Option<BasePrefix>, tail: &Option<BaseTail>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Some(prefix), Some(tail)) = (prefix, tail) else {
        return false;
    };
    if prefix.size == 0 || !sha_ok(&prefix.sha256) || !sha_ok(&tail.sha256) {
        return false;
    }
    let rel = tail.path.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") {
        return false;
    }
    let path = Path::new("/").join(rel);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.is_file()
        || meta.len() != tail.size
        || (meta.mode() & 0o7777) != tail.mode
        || meta.uid() != tail.uid
        || meta.gid() != tail.gid
    {
        return false;
    }
    crate::net::sha256_file(&path)
        .map(|got| got.eq_ignore_ascii_case(&tail.sha256))
        .unwrap_or(false)
}

/// recab's lock (`Target::lock` in tools/recab): its holder writes `<pid> <time> <command>` into it.
const RECAB_LOCK: &str = "/run/lock/recab.lock";

/// Whether another program than the one that started this holds recab's lock: a `recab update`
/// there may be installing an older release folder. The one that started it needs the new release.
pub fn recab_busy_elsewhere() -> bool {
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
fn require_room(
    cache: &Path,
    dir: &Path,
    m: &crate::release::Manifest,
    base_size: u64,
) -> Result<()> {
    let missing = |dir: &Path, name: &str, size: u64| {
        let length = |file: String| fs::metadata(dir.join(file)).map(|f| f.len()).ok();
        if length(name.to_owned()) == Some(size) {
            0
        } else {
            size.saturating_sub(length(format!("{name}.part")).unwrap_or(0))
        }
    };
    let need = missing(dir, "base.tar.zst", base_size)
        .saturating_add(missing(dir, "boot.tar.zst", m.boot.size))
        .saturating_add(missing(dir, "recipes.tar.zst", m.recipes.size));
    let free = recboot::esp::free_bytes(cache)?;
    if need > free {
        return Err(error::refuse(format!(
            "the download needs {} MiB more, but {} has {} MiB free; free space there and run this again",
            need.div_ceil(1024 * 1024),
            cache.display(),
            free / (1024 * 1024)
        )));
    }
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
pub fn archives_opts(
    dir: &Path,
    release: &Verified,
    report: &Report,
    use_prefix: bool,
    force_full: bool,
) -> Result<()> {
    let m = &release.manifest;
    crate::stop::check()?;
    (report.step)(1, "Downloading the base");
    if use_prefix {
        let prefix = m.base.prefix.as_ref().expect("use_prefix implies prefix");
        let prefix_archive = Archive {
            url: m.base.url.clone(),
            sha256: prefix.sha256.clone(),
            size: prefix.size,
            prefix: None,
            tail: None,
        };
        get_archive_range(
            dir,
            "base.tar.zst",
            &prefix_archive,
            release.plain_http,
            true,
            report,
        )?;
    } else {
        // When upgrading a verified prefix download to the full base archive, promote it to
        // `.part` so Range resumes right after the prefix without re-downloading Frame 1.
        if force_full {
            if let Some(prefix) = &m.base.prefix {
                let file = dir.join("base.tar.zst");
                let part = dir.join("base.tar.zst.part");
                if fs::metadata(&file)
                    .map(|meta| meta.len() == prefix.size)
                    .unwrap_or(false)
                    && crate::net::sha256_file(&file)
                        .map(|h| h.eq_ignore_ascii_case(&prefix.sha256))
                        .unwrap_or(false)
                {
                    let _ = fs::rename(&file, &part);
                }
            }
        }
        get_archive(dir, "base.tar.zst", &m.base, release.plain_http, report)?;
    }
    crate::stop::check()?;
    (report.step)(2, "Downloading the boot files");
    get_archive(dir, "boot.tar.zst", &m.boot, release.plain_http, report)?;
    crate::stop::check()?;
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
    get_archive_range(dir, name, archive, plain_http, false, report)
}

pub fn get_archive_range(
    dir: &Path,
    name: &str,
    archive: &Archive,
    plain_http: bool,
    exact_range: bool,
    report: &Report,
) -> Result<()> {
    ensure!(
        sha_ok(&archive.sha256),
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
    let mirrors = crate::release::mirrors();
    let urls = crate::release::candidate_urls(&archive.url, &mirrors);
    for url in &urls {
        ensure!(
            url.starts_with("https://") || (plain_http && url.starts_with("http://")),
            "the manifest's address for {name} is not allowed: {url} (https is required; http is accepted only when the channel itself is an http:// address)"
        );
    }
    let part = dir.join(format!("{name}.part"));
    loop {
        let resumed = part.exists();
        let got = recipe_signed::net::try_mirrors(&urls, |url| {
            crate::net::download_bounded(url, &part, archive.size, exact_range, &mut |done| {
                (report.progress)(done, archive.size)
            })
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
