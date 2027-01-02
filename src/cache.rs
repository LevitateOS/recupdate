//! `recupdate cache status|clean`: inspect and safely prune downloaded release
//! folders in `/var/cache/recupdate`.

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize)]
struct Entry {
    serial: u64,
    path: String,
    bytes: u64,
    files: Vec<String>,
    status: &'static str,
    removable: bool,
}

#[derive(Serialize)]
struct StatusReport {
    schema: u32,
    cache_dir: String,
    total_bytes: u64,
    free_bytes: u64,
    recab_busy: bool,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
struct CleanReport {
    schema: u32,
    cache_dir: String,
    removed_serials: Vec<u64>,
    kept_serials: Vec<u64>,
    freed_bytes: u64,
}

fn dir_bytes_and_files(dir: &Path) -> (u64, Vec<String>) {
    let mut bytes = 0u64;
    let mut files = Vec::new();
    let Ok(read) = fs::read_dir(dir) else {
        return (0, files);
    };
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if let Ok(meta) = item.metadata() {
            if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                files.push(name);
            } else if meta.is_dir() {
                let (sub, _) = dir_bytes_and_files(&item.path());
                bytes = bytes.saturating_add(sub);
                files.push(format!("{name}/"));
            }
        }
    }
    files.sort();
    (bytes, files)
}

fn protected_serials() -> (Option<PathBuf>, Option<u64>) {
    let intent_dir = crate::apply::read_intent()
        .ok()
        .flatten()
        .map(|intent| intent.folder);
    let incomplete_installed = crate::release::installed().ok().and_then(|inst| {
        (!crate::release::state(&inst).unfinished.is_empty()).then_some(inst.serial)
    });
    (intent_dir, incomplete_installed)
}

fn collect_entries(cache: &Path) -> Vec<(u64, PathBuf, Entry)> {
    let (intent_dir, incomplete_installed) = protected_serials();
    let installed_serial = crate::release::installed().ok().map(|i| i.serial);
    let mut out = Vec::new();
    let Ok(read) = fs::read_dir(cache) else {
        return out;
    };
    for item in read.flatten() {
        let name = item.file_name();
        let Some(text) = name.to_str() else { continue };
        let Ok(serial) = text.parse::<u64>() else {
            continue;
        };
        let path = item.path();
        if !path.is_dir() {
            continue;
        }
        let (bytes, files) = dir_bytes_and_files(&path);
        let is_intent = intent_dir.as_deref() == Some(path.as_path());
        let is_incomplete = incomplete_installed == Some(serial);
        let is_installed = installed_serial == Some(serial);
        let (status, removable) = if is_intent {
            ("interrupted_apply", false)
        } else if is_incomplete {
            ("partly_installed", false)
        } else if is_installed {
            ("installed", true)
        } else {
            ("cached", true)
        };
        out.push((
            serial,
            path.clone(),
            Entry {
                serial,
                path: path.display().to_string(),
                bytes,
                files,
                status,
                removable,
            },
        ));
    }
    out.sort_by_key(|(serial, _, _)| *serial);
    out
}

pub fn status(json: bool) -> Result<()> {
    let cache = crate::fetch::cache_dir();
    let items = collect_entries(&cache);
    let total_bytes = items.iter().fold(0u64, |acc, (_, _, e)| acc.saturating_add(e.bytes));
    let free_bytes = recboot::esp::free_bytes(&cache).unwrap_or(0);
    let recab_busy = crate::fetch::recab_busy_elsewhere();
    let entries: Vec<Entry> = items.into_iter().map(|(_, _, e)| e).collect();
    if json {
        let report = StatusReport {
            schema: 1,
            cache_dir: cache.display().to_string(),
            total_bytes,
            free_bytes,
            recab_busy,
            entries,
        };
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    println!(
        "Cache: {} ({} MiB used, {} MiB free)",
        cache.display(),
        total_bytes / (1024 * 1024),
        free_bytes / (1024 * 1024)
    );
    if recab_busy {
        println!("recab is currently using the cache.");
    }
    if entries.is_empty() {
        println!("No cached release folders.");
        return Ok(());
    }
    for e in entries {
        println!(
            "  serial {}: {} MiB [{}] ({})",
            e.serial,
            e.bytes / (1024 * 1024),
            e.status,
            if e.removable { "removable" } else { "kept" }
        );
    }
    Ok(())
}

pub fn clean(json: bool) -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Err(crate::error::permission("recupdate cache clean must run as root"));
    }
    let cache = crate::fetch::cache_dir();
    if !cache.exists() {
        if json {
            println!(
                "{}",
                serde_json::to_string(&CleanReport {
                    schema: 1,
                    cache_dir: cache.display().to_string(),
                    removed_serials: Vec::new(),
                    kept_serials: Vec::new(),
                    freed_bytes: 0,
                })?
            );
        } else {
            println!("Cache is empty ({}).", cache.display());
        }
        return Ok(());
    }
    let _lock = crate::fetch::lock_cache()?;
    if crate::fetch::recab_busy_elsewhere() {
        return Err(crate::error::refuse(
            "another program (recab) holds its lock and may be reading the release cache; wait for it to finish and run `recupdate cache clean` again",
        ));
    }
    let items = collect_entries(&cache);
    let mut removed_serials = Vec::new();
    let mut kept_serials = Vec::new();
    let mut freed_bytes = 0u64;
    let protected: HashSet<u64> = items
        .iter()
        .filter(|(_, _, e)| !e.removable)
        .map(|(s, _, _)| *s)
        .collect();
    for (serial, path, entry) in items {
        if protected.contains(&serial) {
            kept_serials.push(serial);
            continue;
        }
        fs::remove_dir_all(&path)
            .with_context(|| format!("removing {}", path.display()))?;
        removed_serials.push(serial);
        freed_bytes = freed_bytes.saturating_add(entry.bytes);
    }
    if json {
        println!(
            "{}",
            serde_json::to_string(&CleanReport {
                schema: 1,
                cache_dir: cache.display().to_string(),
                removed_serials,
                kept_serials,
                freed_bytes,
            })?
        );
    } else {
        println!(
            "Removed {} folder(s), freed {} MiB.",
            removed_serials.len(),
            freed_bytes / (1024 * 1024)
        );
        if !kept_serials.is_empty() {
            println!(
                "Kept serial(s) still in use: {}",
                kept_serials
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    Ok(())
}
