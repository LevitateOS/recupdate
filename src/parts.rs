//! `recupdate fetch-parts`: download the category parts of the release this medium was built
//! from and unpack them into Recipe's offline package cache. Design:
//! docs/release-engineering.md section 11.
//!
//! A part is `parts-<category>.tar.zst`, a tar of package-cache files with paths relative to
//! the recipe cache root, so unpacking it into that folder is the whole install of the part.

use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::fetch::{get_archive, Report};
use crate::net::TeeSha256;
use crate::release::Part;

/// Recipe's offline package cache on the medium: mirrors `install_tools::RECIPE_CACHE_DIR`
/// (tools/recstrap/src/lib.rs), which recupdate does not depend on. Keep the two equal.
pub const DEFAULT_RECIPE_CACHE_DIR: &str = "/usr/share/recipe/cache";

/// Maximum number of parts fetched and unpacked concurrently.
const MAX_CONCURRENT_PARTS: usize = 3;
/// Buffer size for tar entry copies (256 KiB).
const COPY_BUF_SIZE: usize = 256 * 1024;
/// Buffer size for compressed stream reading (512 KiB).
const STREAM_BUF_SIZE: usize = 512 * 1024;

pub struct Args {
    pub json: bool,
    pub categories: Vec<String>,
    pub from: Option<PathBuf>,
    pub list: bool,
}

fn recipe_cache_dir() -> PathBuf {
    crate::util::env_path("RECUPDATE_RECIPE_CACHE_DIR", DEFAULT_RECIPE_CACHE_DIR)
}

pub fn run(args: Args) -> Result<()> {
    let json = args.json;
    match go(args) {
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

/// A name that is one plain file name: it becomes `<name>.tar.zst` and `<name>.done`.
fn check_name(what: &str, name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "the manifest's part {what} {name:?} is not a plain name"
    );
    Ok(())
}

fn sha_ok(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn done_file(dir: &Path, part: &Part) -> PathBuf {
    dir.join(format!("{}.done", part.name))
}

/// The part is unpacked already: its record holds the manifest's hash.
fn is_present(dir: &Path, part: &Part) -> bool {
    sha_ok(&part.sha256)
        && fs::read_to_string(done_file(dir, part))
            .map(|text| text.trim().eq_ignore_ascii_case(&part.sha256))
            .unwrap_or(false)
}

/// A `Read` wrapper that reports byte progress at most every 250 ms.
struct ProgressReader<'a, R> {
    inner: R,
    done: u64,
    total: u64,
    last: Instant,
    on_progress: &'a dyn Fn(u64, u64),
}

impl<'a, R: Read> ProgressReader<'a, R> {
    fn new(inner: R, total: u64, on_progress: &'a dyn Fn(u64, u64)) -> Self {
        Self {
            inner,
            done: 0,
            total,
            last: Instant::now(),
            on_progress,
        }
    }
}

impl<R: Read> Read for ProgressReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.done = self.done.saturating_add(n as u64);
            if self.last.elapsed() >= Duration::from_millis(250) {
                self.last = Instant::now();
                (self.on_progress)(self.done.min(self.total), self.total);
            }
        }
        Ok(n)
    }
}

/// RAII cleanup for a per-part staging directory.
struct StageGuard(PathBuf);

impl Drop for StageGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn go(args: Args) -> Result<()> {
    let json = args.json && !args.list;
    let out_lock = Mutex::new(());
    let release = crate::release::load_medium_release(args.from.as_deref())?;
    let m = &release.manifest;

    for part in &m.parts {
        check_name("name", &part.name)?;
        check_name("category", &part.category)?;
    }
    for wanted in &args.categories {
        ensure!(
            m.parts.iter().any(|p| &p.category == wanted),
            "the release has no part for the category {wanted}; its categories are: {}",
            m.parts
                .iter()
                .map(|p| p.category.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let wanted: Vec<&Part> = m
        .parts
        .iter()
        .filter(|p| args.categories.is_empty() || args.categories.contains(&p.category))
        .collect();

    let dir = crate::fetch::cache_dir()
        .join("parts")
        .join(m.serial.to_string());

    if args.list {
        let parts: Vec<_> = wanted
            .iter()
            .map(|p| {
                json!({"name":p.name,"category":p.category,"size":p.size,"present":is_present(&dir,p)})
            })
            .collect();
        println!("{}", json!({"parts": parts}));
        return Ok(());
    }

    let total_steps = 1 + wanted.len() as u32;
    let emit_step = |n: u32, text: &str| {
        let _g = out_lock.lock().unwrap_or_else(|e| e.into_inner());
        if json {
            println!("{}", json!({"event":"step","n":n,"of":total_steps,"text":text}));
        } else if !args.list {
            eprintln!("[{n}/{total_steps}] {text}");
        }
    };
    let emit_progress = |done: u64, total: u64| {
        if json {
            let _g = out_lock.lock().unwrap_or_else(|e| e.into_inner());
            println!("{}", json!({"event":"progress","done":done,"total":total}));
        }
    };

    emit_step(1, "Verified the release's signed manifest");
    let recipe_cache = recipe_cache_dir();
    fs::create_dir_all(&recipe_cache)
        .with_context(|| format!("creating {}", recipe_cache.display()))?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

    let mut pending: Vec<(u32, &Part)> = Vec::new();
    let total_all_bytes: u64 = wanted.iter().map(|p| p.size).sum();
    let agg_done_bytes = AtomicU64::new(0);
    for (i, part) in wanted.iter().enumerate() {
        let n = i as u32 + 2;
        if is_present(&dir, part) {
            emit_step(
                n,
                &format!("The {} part is already unpacked", part.category),
            );
            let done = agg_done_bytes
                .fetch_add(part.size, Ordering::Relaxed)
                .saturating_add(part.size);
            emit_progress(done, total_all_bytes);
        } else {
            pending.push((n, part));
        }
    }

    if !pending.is_empty() {
        let merge_lock = Mutex::new(HashSet::<PathBuf>::new());
        let workers = pending.len().min(MAX_CONCURRENT_PARTS);
        let next_idx = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let from_dir = args.from.as_deref();
        let plain_http = release.plain_http;
        let last_reported_done = AtomicU64::new(agg_done_bytes.load(Ordering::Relaxed));

        std::thread::scope(|s| {
            for _ in 0..workers {
                let pending = &pending;
                let dir = &dir;
                let recipe_cache = &recipe_cache;
                let next_idx = &next_idx;
                let failed = &failed;
                let first_err = &first_err;
                let merge_lock = &merge_lock;
                let emit_step = &emit_step;
                let emit_progress = &emit_progress;
                let agg_done_bytes = &agg_done_bytes;
                let last_reported_done = &last_reported_done;
                s.spawn(move || {
                    while !failed.load(Ordering::Relaxed) {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= pending.len() {
                            break;
                        }
                        let (n, part) = pending[idx];
                        let reported_for_part = AtomicU64::new(0);
                        let part_progress = |done: u64, _total: u64| {
                            let clamped = done.min(part.size);
                            let prev = reported_for_part.swap(clamped, Ordering::Relaxed);
                            let delta = clamped.saturating_sub(prev);
                            if delta > 0 {
                                let agg = agg_done_bytes
                                    .fetch_add(delta, Ordering::Relaxed)
                                    .saturating_add(delta)
                                    .min(total_all_bytes);
                                let prev_out = last_reported_done.fetch_max(agg, Ordering::Relaxed);
                                if agg >= prev_out {
                                    emit_progress(agg, total_all_bytes);
                                }
                            }
                        };
                        if let Err(err) = fetch_and_unpack_part(
                            n,
                            part,
                            from_dir,
                            dir,
                            recipe_cache,
                            plain_http,
                            emit_step,
                            &part_progress,
                            merge_lock,
                        ) {
                            failed.store(true, Ordering::Relaxed);
                            let mut guard = first_err.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.is_none() {
                                *guard = Some(err);
                            }
                            break;
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
    }

    if json {
        println!(
            "{}",
            json!({"event":"done","restart_needed":false,"version":m.version,"serial":m.serial})
        );
    } else {
        eprintln!(
            "the parts of {} {} (serial {}) are in {}",
            m.os,
            m.version,
            m.serial,
            recipe_cache.display()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fetch_and_unpack_part(
    n: u32,
    part: &Part,
    from_dir: Option<&Path>,
    dir: &Path,
    recipe_cache: &Path,
    plain_http: bool,
    emit_step: &dyn Fn(u32, &str),
    emit_progress: &dyn Fn(u64, u64),
    merge_lock: &Mutex<HashSet<PathBuf>>,
) -> Result<()> {
    emit_step(n, &format!("Fetching the {} part", part.category));
    ensure!(
        sha_ok(&part.sha256) && !part.url.is_empty(),
        "the manifest does not publish the part {} (no address or SHA-256 yet)",
        part.name
    );
    let want = part.sha256.to_ascii_lowercase();
    let file_name = format!("{}.tar.zst", part.name);

    // Stage into a per-part directory on the same filesystem as `recipe_cache`
    // so we can stream-verify the archive's SHA-256 before committing anything
    // into the cache, then rename into place in O(1).
    let stage_dir = recipe_cache.join(format!(".part-stage-{}", part.name));
    let _ = fs::remove_dir_all(&stage_dir);
    fs::create_dir_all(&stage_dir)
        .with_context(|| format!("creating {}", stage_dir.display()))?;
    let _stage_guard = StageGuard(stage_dir.clone());

    match from_dir {
        Some(from) => {
            let path = from.join(&file_name);
            let meta = fs::metadata(&path).with_context(|| {
                format!(
                    "cannot read {} (the folder must hold {file_name})",
                    path.display()
                )
            })?;
            ensure!(
                meta.is_file() && meta.len() == part.size,
                "{} is {} bytes, the signed manifest says {}",
                path.display(),
                meta.len(),
                part.size
            );
            let file =
                fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            let prog = ProgressReader::new(file, part.size, emit_progress);
            let (got, read_bytes) = unpack_stream(
                prog,
                &path.display().to_string(),
                Some(part.size),
                &stage_dir,
            )?;
            ensure!(
                read_bytes == part.size,
                "{} is {read_bytes} bytes, the signed manifest says {}",
                path.display(),
                part.size
            );
            ensure!(
                got == want,
                "{} has SHA-256 {got}, the signed manifest says {want}",
                path.display()
            );
            emit_progress(part.size, part.size);
        }
        None => {
            let cached_archive = dir.join(&file_name);
            let partial_archive = dir.join(format!("{file_name}.part"));
            if cached_archive.exists() || partial_archive.exists() {
                // Resume or reuse an existing local download via `get_archive`.
                let report = Report {
                    step: &|_, _| {},
                    progress: emit_progress,
                };
                get_archive(dir, &file_name, &part.archive(), plain_http, &report)?;
                let file = fs::File::open(&cached_archive)
                    .with_context(|| format!("opening {}", cached_archive.display()))?;
                let (got, _) = unpack_stream(
                    file,
                    &cached_archive.display().to_string(),
                    Some(part.size),
                    &stage_dir,
                )?;
                ensure!(
                    got == want,
                    "{} has SHA-256 {got}, the signed manifest says {want}",
                    cached_archive.display()
                );
                let _ = fs::remove_file(&cached_archive);
            } else {
                // Stream directly from HTTP -> TeeSha256 -> zstd -> tar -> stage_dir,
                // avoiding writing and re-reading the compressed archive on disk.
                ensure!(
                    part.url.starts_with("https://")
                        || (plain_http && part.url.starts_with("http://")),
                    "the manifest's address for {file_name} is not allowed: {} (https is required; http is accepted only when the channel itself is an http:// address)",
                    part.url
                );
                let stream = crate::net::open_stream(&part.url)?;
                let prog = ProgressReader::new(stream, part.size, emit_progress);
                let (got, read_bytes) = unpack_stream(prog, &part.url, Some(part.size), &stage_dir)?;
                ensure!(
                    read_bytes == part.size,
                    "{} ended after {read_bytes} of {} bytes",
                    part.url,
                    part.size
                );
                ensure!(
                    got == want,
                    "{file_name} has SHA-256 {got}, the signed manifest says {want}"
                );
                emit_progress(part.size, part.size);
            }
        }
    }

    // Verified: merge staged files into `recipe_cache` via O(1) rename.
    {
        let mut known_dirs = merge_lock.lock().unwrap_or_else(|e| e.into_inner());
        merge_staged(&stage_dir, recipe_cache, &mut known_dirs)?;
    }

    // The record goes after the unpacking: its presence says the whole part is in place.
    crate::util::write_atomic(&done_file(dir, part), want.as_bytes(), 0o644)?;
    Ok(())
}

/// Move all entries from `stage_dir` into `dest` on the same filesystem.
fn merge_staged(stage_dir: &Path, dest: &Path, known_dirs: &mut HashSet<PathBuf>) -> Result<()> {
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let src_dir = if rel_dir.as_os_str().is_empty() {
            stage_dir.to_path_buf()
        } else {
            stage_dir.join(&rel_dir)
        };
        for entry in fs::read_dir(&src_dir)
            .with_context(|| format!("reading staged folder {}", src_dir.display()))?
        {
            let entry = entry.with_context(|| format!("reading {}", src_dir.display()))?;
            let rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_dir.join(entry.file_name())
            };
            let src_path = entry.path();
            let meta = fs::symlink_metadata(&src_path)
                .with_context(|| format!("stat {}", src_path.display()))?;
            if meta.is_dir() {
                make_dirs(dest, &rel, known_dirs)?;
                stack.push(rel);
            } else {
                let parent = rel.parent().unwrap_or(Path::new(""));
                let folder = make_dirs(dest, parent, known_dirs)?;
                let target = folder.join(rel.file_name().context("staged entry has no name")?);
                match fs::symlink_metadata(&target) {
                    Ok(m) if m.is_dir() => bail!(
                        "{} is a folder where a part holds a file",
                        target.display()
                    ),
                    Ok(_) => fs::remove_file(&target)
                        .with_context(|| format!("replacing {}", target.display()))?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
                }
                fs::rename(&src_path, &target).with_context(|| {
                    format!("moving {} to {}", src_path.display(), target.display())
                })?;
            }
        }
    }
    Ok(())
}

/// The archive path as a clean relative path, or `None` when it is absolute, climbs out with
/// `..`, or names nothing. `.` components are dropped.
fn clean_relative(path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

/// Create the folders of `rel` under `root` one at a time, refusing any that exists as a
/// symbolic link (never followed), memoizing verified directories in `known`, and return the
/// full path.
fn make_dirs(root: &Path, rel: &Path, known: &mut HashSet<PathBuf>) -> Result<PathBuf> {
    if rel.as_os_str().is_empty() {
        return Ok(root.to_path_buf());
    }
    let full = root.join(rel);
    if known.contains(&full) {
        return Ok(full);
    }
    let mut path = root.to_path_buf();
    for component in rel.components() {
        path.push(component);
        if known.contains(&path) {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                known.insert(path.clone());
            }
            Ok(_) => bail!(
                "{} exists and is not a folder; the part would be written through it",
                path.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                known.insert(path.clone());
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(path)
}

/// Whether a symbolic link at `at` pointing to `target` stays inside the archive's root:
/// relative, and never above the root when resolved from `at`'s folder.
fn link_stays_inside(at: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth = at.components().count() as i64 - 1;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth -= 1,
            Component::CurDir => {}
            _ => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

fn copy_buffered<R: Read, W: Write>(reader: &mut R, writer: &mut W, buf: &mut [u8]) -> io::Result<u64> {
    let mut total = 0u64;
    loop {
        let n = reader.read(buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok(total)
}

/// Stream-unpack a `.tar.zst` reader into `dest` while computing its SHA-256 and byte count.
fn unpack_stream<R: Read>(
    reader: R,
    source_label: &str,
    max_bytes: Option<u64>,
    dest: &Path,
) -> Result<(String, u64)> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let tee = TeeSha256::new(reader, max_bytes);
    let decoder =
        zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(STREAM_BUF_SIZE, tee))
            .with_context(|| format!("reading {source_label}"))?;
    let mut tar = tar::Archive::new(decoder);
    let mut known_dirs = HashSet::new();
    let mut copy_buf = vec![0u8; COPY_BUF_SIZE];

    for entry in tar
        .entries()
        .with_context(|| format!("reading {source_label}"))?
    {
        let mut entry = entry.with_context(|| format!("reading {source_label}"))?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
            continue;
        }
        let raw = entry.path()?.into_owned();
        let Some(rel) = clean_relative(&raw) else {
            if kind.is_dir() && clean_relative(&raw.join("x")).is_some() {
                continue; // the root folder itself ("./")
            }
            bail!(
                "{source_label} holds the path {:?}, which is absolute or leaves the cache folder; part archives hold paths relative to it",
                raw
            );
        };
        if kind.is_dir() {
            make_dirs(dest, &rel, &mut known_dirs)?;
            continue;
        }
        let parent = rel.parent().unwrap_or(Path::new(""));
        let folder = make_dirs(dest, parent, &mut known_dirs)?;
        let target = folder.join(rel.file_name().context("entry has no name")?);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => bail!(
                "{} is a folder where {source_label} holds a file",
                target.display()
            ),
            Ok(_) => fs::remove_file(&target)
                .with_context(|| format!("replacing {}", target.display()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
        }
        if kind.is_file() {
            let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&target)
                .with_context(|| format!("creating {}", target.display()))?;
            let size = entry.header().size()?;
            let copied = copy_buffered(&mut entry, &mut out, &mut copy_buf).with_context(|| {
                format!("unpacking {} from {source_label}", rel.display())
            })?;
            ensure!(
                copied == size,
                "{source_label} ends inside {}",
                rel.display()
            );
        } else if kind.is_symlink() {
            let link = entry
                .link_name()?
                .context("a link entry has no target")?
                .into_owned();
            ensure!(
                link_stays_inside(&rel, &link),
                "{source_label} holds the link {} -> {}, which points outside the cache folder",
                rel.display(),
                link.display()
            );
            std::os::unix::fs::symlink(&link, &target)
                .with_context(|| format!("creating {}", target.display()))?;
        } else {
            bail!(
                "{source_label} holds {} of a kind part archives do not carry (files, folders and links only)",
                rel.display()
            );
        }
    }

    let tee = tar.into_inner().finish().into_inner();
    tee.drain_and_finish()
        .with_context(|| format!("finishing stream for {source_label}"))
}
