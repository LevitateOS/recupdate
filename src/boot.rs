//! What `recupdate apply` reads and writes outside Recipe: whether this is a mutable
//! installation, fallback-kernel detection, and the boot step on its EFI system partition.
//!
//! Uses `recboot::entry` for the systemd-boot entry/`loader.conf` grammar and
//! `recboot::boot_archive` for hardened `boot.tar.zst` unpacking, shared with `recab`.

use anyhow::{anyhow, ensure, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error;
use crate::release::{Installed, Manifest};
use recboot::boot_archive::{self, BootFiles};
use recboot::entry::{
    cmdline_root_text, entry_stem, key_value, loader_with_default, Entry, ENTRIES_DIR, INITRD_FILE,
    KERNEL_FILE, LOADER_CONF,
};
use recboot::vars::{Efi, LoaderVar};
use recinit::installed::{IMMUTABLE_CONFIG, IMMUTABLE_OPTION};
use recpart::policy::{ESP_MOUNT, STATE_MOUNT};

/// Prefix for the randomized `0700` staging directory under `/run`.
const BOOT_FILES_PREFIX: &str = "/run/recupdate/boot-files";
const CMDLINE: &str = "/proc/cmdline";
const EFIVARS: &str = "/sys/firmware/efi/efivars";
const VAR_SELECTED: &str = "LoaderEntrySelected";

/// What shows this is an A/B installation, or `None` on a mutable one.
pub fn ab_fact() -> Result<Option<String>> {
    let cmdline = fs::read_to_string(CMDLINE).with_context(|| format!("reading {CMDLINE}"))?;
    let record = PathBuf::from(format!("{STATE_MOUNT}/lib/recab/installation.json"));
    let marker = Path::new("/").join(IMMUTABLE_CONFIG);
    Ok(
        if cmdline.split_whitespace().any(|w| w == IMMUTABLE_OPTION) {
            Some(format!(
                "the kernel command line carries {IMMUTABLE_OPTION}"
            ))
        } else if exists(&record)? {
            Some(format!("{} exists", record.display()))
        } else if exists(&marker)? {
            Some(format!("{} exists", marker.display()))
        } else {
            None
        },
    )
}

/// Refuse an A/B installation, naming `recab update` ([`ab_fact`]).
pub fn require_mutable() -> Result<()> {
    if let Some(fact) = ab_fact()? {
        return Err(error::refuse(format!(
            "this is an A/B installation ({fact}); update it with `recab update`, which installs \
the release into the other root and starts it at the next boot"
        )));
    }
    Ok(())
}

/// Detect whether a mutable installation booted an older kernel entry than the
/// installed release's kernel. Returns `Some(selected_entry_id)` when so.
pub fn fallback_kernel(installed: &Installed) -> Option<String> {
    if ab_fact().ok()?.is_some() {
        return None;
    }
    let selected = get_var(LoaderVar::Selected).ok()??;
    let selected_stem = entry_stem(selected.trim()).to_ascii_lowercase();
    let prefix = installed.os.to_ascii_lowercase();
    let expected = format!("{prefix}-{}", installed.serial);
    let expected_safe = format!("{expected}-safe");
    if selected_stem == expected || selected_stem == expected_safe {
        return None;
    }
    let esp = Path::new(ESP_MOUNT);
    let expected_entry = esp.join(ENTRIES_DIR).join(format!("{expected}.conf"));
    // Fresh install (never updated): `<prefix>.conf` / `<prefix>-safe.conf` is the right entry.
    if !expected_entry.exists() {
        let initial_safe = format!("{prefix}-safe");
        if selected_stem == prefix || selected_stem == initial_safe {
            return None;
        }
        return None;
    }
    // `<prefix>-<serial>.conf` exists, yet this boot started another entry of this OS.
    if is_own_stem(&prefix, &selected_stem) {
        Some(selected)
    } else {
        None
    }
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(anyhow!(e).context(format!("checking {}", path.display()))),
    }
}

fn get_var(var: LoaderVar) -> Result<Option<String>> {
    Efi::system().loader_get(var)
}

fn set_var(var: LoaderVar, value: Option<&str>) -> Result<()> {
    Efi::system().loader_set(var, value)
}

fn mount_at(table: &[target_root::Mount], point: &Path) -> Option<target_root::Mount> {
    table.iter().rev().find(|m| m.mount_point == point).cloned()
}

fn is_rw(mount: &target_root::Mount) -> bool {
    mount.options.split(',').any(|o| o == "rw")
}

/// The ESP and the entry this system booted with, checked before anything changes.
pub struct Boot {
    esp: PathBuf,
    prefix: String,
    name: String,
    booted_id: String,
    booted: Entry,
}

/// What `install` did.
pub struct InstalledBoot {
    /// The new default entry's file name.
    pub entry: String,
    /// The title of the entry that stays as the second; None when replaced in place.
    pub previous: Option<String>,
    /// True when `--reinstall` atomically replaced the currently booted serial's files.
    pub replaced_in_place: bool,
}

pub fn prepare() -> Result<Boot> {
    let os = crate::release::os_release()?;
    let prefix = os.id.to_ascii_lowercase();
    ensure!(
        !prefix.is_empty()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        error::refuse(format!(
            "the os-release ID '{}' cannot name boot entries",
            os.id
        ))
    );
    let table = target_root::mount_table().context("reading the mount table")?;

    let esp = PathBuf::from(ESP_MOUNT);
    let checked = recboot::esp::check(&esp, recboot::esp::Level::Running, false)
        .context("checking the EFI system partition")?;
    for warning in &checked.warnings {
        eprintln!("recupdate: warning: {warning}");
    }
    let mount = mount_at(&table, &checked.partition.mount)
        .ok_or_else(|| error::unavailable(format!("{ESP_MOUNT} is not a mount point")))?;
    if !is_rw(&mount) {
        return Err(error::unavailable(format!(
            "the EFI system partition is mounted read-only at {ESP_MOUNT}; remount it read-write \
(`mount -o remount,rw {ESP_MOUNT}`) and run `recupdate apply` again"
        )));
    }

    if let Err(why) = Efi::system().can_write() {
        return Err(error::unavailable(format!(
            "the firmware's boot variables cannot be written ({why}), so the new kernel could not \
be made the default boot entry; mount efivarfs read-write (`mount -t efivarfs efivarfs \
{EFIVARS}`, or `mount -o remount,rw {EFIVARS}`) and run `recupdate apply` again"
        )));
    }

    let (booted_id, booted) = find_booted(&esp, &prefix)?;
    Ok(Boot {
        esp,
        prefix,
        name: os.name,
        booted_id,
        booted,
    })
}

fn entry_files(esp: &Path) -> Result<Vec<String>> {
    let dir = esp.join(ENTRIES_DIR);
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.to_ascii_lowercase().ends_with(".conf") {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Strip a trailing `-safe` companion suffix, returning the parent stem.
fn parent_stem(stem: &str) -> &str {
    if stem.len() > 5 && stem[stem.len() - 5..].eq_ignore_ascii_case("-safe") {
        &stem[..stem.len() - 5]
    } else {
        stem
    }
}

/// This system's own entry names, as stems: `<prefix>`, `<prefix>-safe`,
/// `<prefix>-<serial>`, and `<prefix>-<serial>-safe`.
fn is_own_stem(prefix: &str, stem: &str) -> bool {
    let base = parent_stem(stem).to_ascii_lowercase();
    base == prefix
        || base
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|serial| !serial.is_empty() && serial.bytes().all(|b| b.is_ascii_digit()))
}

fn read_entry(esp: &Path, name: &str) -> Result<Entry> {
    let path = esp.join(ENTRIES_DIR).join(name);
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Entry::parse(&text))
}

fn find_booted(esp: &Path, prefix: &str) -> Result<(String, Entry)> {
    let cmdline = fs::read_to_string(CMDLINE).with_context(|| format!("reading {CMDLINE}"))?;
    let root = cmdline_root_text(&cmdline)
        .ok_or_else(|| error::refuse("the kernel command line has no root="))?
        .to_string();
    let names = entry_files(esp)?;
    let id = match get_var(LoaderVar::Selected)? {
        Some(selected) => {
            let wanted = entry_stem(&selected).to_ascii_lowercase();
            names
                .iter()
                .find(|n| entry_stem(n).to_ascii_lowercase() == wanted)
                .cloned()
                .ok_or_else(|| {
                    error::refuse(format!(
                        "systemd-boot started entry '{selected}', which is not in {}; \
recupdate keeps the entry the system started from as the fallback, so it needs that entry",
                        esp.join(ENTRIES_DIR).display()
                    ))
                })?
        }
        None => {
            let mut matching = Vec::new();
            for name in names.iter().filter(|n| {
                let s = entry_stem(n);
                is_own_stem(prefix, s) && !s.to_ascii_lowercase().ends_with("-safe")
            }) {
                if cmdline_root_text(&read_entry(esp, name)?.options()) == Some(root.as_str()) {
                    matching.push(name.clone());
                }
            }
            match matching.as_slice() {
                [one] => one.clone(),
                [] => {
                    return Err(error::refuse(format!(
                        "no boot entry in {} boots root={root}, the root this system runs from",
                        esp.join(ENTRIES_DIR).display()
                    )));
                }
                more => {
                    return Err(error::refuse(format!(
                        "systemd-boot did not say which entry it started ({VAR_SELECTED} is unset), \
and {} entries boot root={root} ({}); start the system once through systemd-boot and run \
`recupdate apply` again",
                        more.len(),
                        more.join(", ")
                    )));
                }
            }
        }
    };
    let entry = read_entry(esp, &id)?;
    ensure!(
        cmdline_root_text(&entry.options()) == Some(root.as_str()),
        error::refuse(format!(
            "the booted entry {id} names root={}, but the running kernel's is root={root}",
            cmdline_root_text(&entry.options()).unwrap_or("nothing")
        ))
    );
    ensure!(
        entry.values("linux").next().is_some(),
        error::refuse(format!(
            "the booted entry {id} loads no kernel (linux line); recupdate copies its format"
        ))
    );
    Ok((id, entry))
}

fn check_unlock(files: &BootFiles, allow_initramfs_without_unlock: bool) -> Result<()> {
    if root_encrypted()? && !allow_initramfs_without_unlock {
        recinit::installed::check_luks_unlock_initramfs(&files.initrd()).map_err(|err| {
            error::refuse(format!(
                "this release's initramfs cannot unlock the encrypted root ({err}); the system would not boot. Override: --allow-initramfs-without-unlock (for a person who will replace the initramfs before the first boot)"
            ))
        })?;
    }
    Ok(())
}

fn unpack(folder: &Path, manifest: &Manifest) -> Result<BootFiles> {
    let archive = folder.join("boot.tar.zst");
    boot_archive::unpack(&archive, &manifest.boot.sha256, BOOT_FILES_PREFIX).map_err(|err| {
        if recboot::is_refused(&err) {
            error::refuse(format!("{err:#}"))
        } else {
            err
        }
    })
}

fn copy_kernel_and_tailored_initrd(
    files: &BootFiles,
    dir: &Path,
    options: &str,
    atomic_replace: bool,
) -> Result<()> {
    let keymap = options
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("recinit.keymap="))
        .next_back()
        .map(str::to_string)
        .unwrap_or_else(|| recinit::microcode::configured_keymap(Path::new("/")));
    for name in [INITRD_FILE, KERNEL_FILE] {
        let src = files.dir().join(name);
        let dest = dir.join(name);
        let tsuf = crate::util::random_hex8().unwrap_or_else(|_| "0".to_owned());
        if name == INITRD_FILE {
            let tailored = dir.join(format!(
                ".{INITRD_FILE}.tailored-{}-{tsuf}",
                std::process::id()
            ));
            match recinit::microcode::tailor_initramfs_for_host(&src, &tailored, Some(&keymap)) {
                Ok(true) => {
                    target_root::rename_durable(&tailored, &dest)
                        .with_context(|| format!("installing tailored {}", dest.display()))?;
                    continue;
                }
                _ => {
                    let _ = fs::remove_file(&tailored);
                }
            }
        }
        if atomic_replace {
            let tmp = dir.join(format!(".{name}.tmp-{}-{tsuf}", std::process::id()));
            if let Err(err) = target_root::copy_durable(&src, &tmp) {
                let _ = fs::remove_file(&tmp);
                return Err(err.into());
            }
            target_root::rename_durable(&tmp, &dest)
                .with_context(|| format!("replacing {}", dest.display()))?;
        } else {
            target_root::copy_durable(&src, &dest)?;
        }
    }
    target_root::sync_dir(dir)?;
    Ok(())
}

impl Boot {
    pub fn esp_path(&self) -> &Path {
        &self.esp
    }

    pub fn booted_id(&self) -> &str {
        &self.booted_id
    }

    pub fn booted_title(&self) -> String {
        self.booted
            .title()
            .unwrap_or_else(|| entry_stem(&self.booted_id).to_string())
    }

    fn release_dir_name(&self, manifest: &Manifest) -> String {
        format!("{}-{}", self.prefix, manifest.serial)
    }

    /// The directory and entry name (less `.conf`) of the release's kernel; `None` when the
    /// system already runs that entry and `reinstall` is false.
    fn target_dir(&self, manifest: &Manifest, reinstall: bool) -> Result<(String, bool)> {
        let dir_name = self.release_dir_name(manifest);
        let booted_parent = parent_stem(entry_stem(&self.booted_id));
        let same_entry = booted_parent.eq_ignore_ascii_case(&dir_name);
        if same_entry && reinstall {
            return Ok((dir_name, true));
        }
        if !same_entry && self.booted.dirs().contains(&dir_name.to_ascii_lowercase()) {
            return Err(error::refuse(format!(
                "the booted entry {} loads files from /{dir_name}, which this update would \
replace; refusing to change the files the system runs from",
                self.booted_id
            )));
        }
        Ok((dir_name, false))
    }

    pub fn check_release(
        &self,
        folder: &Path,
        manifest: &Manifest,
        allow_initramfs_without_unlock: bool,
        reinstall: bool,
    ) -> Result<()> {
        let dir_name = self.release_dir_name(manifest);
        let booted_parent = parent_stem(entry_stem(&self.booted_id));
        if booted_parent.eq_ignore_ascii_case(&dir_name) && !reinstall {
            return Ok(());
        }
        let _ = self.target_dir(manifest, reinstall)?;
        let files = unpack(folder, manifest)?;
        check_unlock(&files, allow_initramfs_without_unlock)?;
        let need = files.size()?;
        let free = recboot::esp::free_bytes(&self.esp)?;
        let removable: u64 = self
            .unneeded(&self.still_needed()?)?
            .1
            .iter()
            .map(|path| folder_size(path))
            .sum();
        if need > free + removable {
            return Err(error::refuse(format!(
                "the new kernel and initramfs need {} MiB, but the EFI system partition has {} MiB \
free and {} MiB of older kernels of this system to remove; free space on {ESP_MOUNT}",
                need.div_ceil(1024 * 1024),
                free / (1024 * 1024),
                removable / (1024 * 1024)
            )));
        }
        Ok(())
    }

    fn still_needed(&self) -> Result<Vec<String>> {
        let mut names = vec![parent_stem(entry_stem(&self.booted_id)).to_string()];
        if let Some(default) = get_var(LoaderVar::Default)? {
            names.push(parent_stem(entry_stem(&default)).to_string());
        }
        if let Some(conf) = target_root::read_optional(&self.esp.join(LOADER_CONF))? {
            names.extend(
                conf.lines()
                    .filter_map(key_value)
                    .filter(|(key, _)| *key == "default")
                    .map(|(_, value)| parent_stem(entry_stem(value)).to_string()),
            );
        }
        Ok(names)
    }

    fn write_entries(&self, dir_name: &str, manifest: &Manifest, options: &str) -> Result<(String, String)> {
        let entry_name = format!("{dir_name}.conf");
        let safe_name = format!("{dir_name}-safe.conf");
        let entries_dir = self.esp.join(ENTRIES_DIR);
        let normal_text = format!(
            "title {} {}\nsort-key {}\nlinux /{dir_name}/{KERNEL_FILE}\ninitrd /{dir_name}/{INITRD_FILE}\noptions {options}\n",
            self.name, manifest.version, self.prefix,
        );
        let safe_entry = Entry::parse(&normal_text).as_safe(
            &format!("{} {} (safe graphics)", self.name, manifest.version),
            &format!("{}-safe", self.prefix),
        );
        target_root::write_durable(
            &entries_dir.join(&entry_name),
            normal_text.as_bytes(),
            Some(0o644),
        )
        .with_context(|| format!("writing {}", entries_dir.join(&entry_name).display()))?;
        target_root::write_durable(
            &entries_dir.join(&safe_name),
            safe_entry.render().as_bytes(),
            Some(0o644),
        )
        .with_context(|| format!("writing {}", entries_dir.join(&safe_name).display()))?;
        target_root::sync_dir(&entries_dir)?;
        Ok((entry_name, safe_name))
    }

    pub fn install(
        &self,
        folder: &Path,
        manifest: &Manifest,
        allow_initramfs_without_unlock: bool,
        reinstall: bool,
    ) -> Result<InstalledBoot> {
        let dir_name = self.release_dir_name(manifest);
        let booted_parent = parent_stem(entry_stem(&self.booted_id));
        if booted_parent.eq_ignore_ascii_case(&dir_name) && !reinstall {
            return Ok(InstalledBoot {
                entry: self.booted_id.clone(),
                previous: None,
                replaced_in_place: false,
            });
        }
        let (dir_name, replace_in_place) = self.target_dir(manifest, reinstall)?;
        let files = unpack(folder, manifest)?;
        check_unlock(&files, allow_initramfs_without_unlock)?;

        let options = self.booted.options();
        let dir = self.esp.join(&dir_name);

        if replace_in_place {
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            copy_kernel_and_tailored_initrd(&files, &dir, &options, true)?;
            drop(files);
            let (entry_name, _) = self.write_entries(&dir_name, manifest, &options)?;
            self.make_default(&entry_name)?;
            return Ok(InstalledBoot {
                entry: entry_name,
                previous: None,
                replaced_in_place: true,
            });
        }

        let entry_path = self.esp.join(ENTRIES_DIR).join(format!("{dir_name}.conf"));
        let safe_path = self
            .esp
            .join(ENTRIES_DIR)
            .join(format!("{dir_name}-safe.conf"));
        if recboot::esp::free_bytes(&self.esp)? < files.size()? {
            self.prune(&self.still_needed()?);
        }
        let written = (|| -> Result<String> {
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            copy_kernel_and_tailored_initrd(&files, &dir, &options, false)?;
            let (entry_name, _) = self.write_entries(&dir_name, manifest, &options)?;
            self.make_default(&entry_name)?;
            Ok(entry_name)
        })();
        drop(files);
        let entry_name = match written {
            Ok(name) => name,
            Err(error) => {
                let _ = fs::remove_file(&entry_path);
                let _ = fs::remove_file(&safe_path);
                let _ = fs::remove_dir_all(&dir);
                return Err(error.context(format!(
                    "the new kernel was not installed; {} stays the default boot entry",
                    self.booted_id
                )));
            }
        };
        self.prune(&[
            entry_stem(&entry_name).to_string(),
            parent_stem(entry_stem(&self.booted_id)).to_string(),
        ]);
        Ok(InstalledBoot {
            entry: entry_name,
            previous: Some(self.booted_title()),
            replaced_in_place: false,
        })
    }

    fn make_default(&self, id: &str) -> Result<()> {
        let conf = self.esp.join(LOADER_CONF);
        let before = target_root::read_optional(&conf)?;
        target_root::write_durable(
            &conf,
            loader_with_default(before.as_deref(), id).as_bytes(),
            None,
        )
        .with_context(|| format!("writing {}", conf.display()))?;
        if let Err(error) = set_var(LoaderVar::Default, Some(id)) {
            let _ = match &before {
                Some(text) => target_root::write_durable(&conf, text.as_bytes(), None),
                None => fs::remove_file(&conf),
            };
            return Err(error.context("setting systemd-boot's default entry"));
        }
        if get_var(LoaderVar::OneShot).ok().flatten().is_some() {
            if let Err(error) = set_var(LoaderVar::OneShot, None) {
                eprintln!("recupdate: warning: could not clear LoaderEntryOneShot: {error:#}");
            }
        }
        Ok(())
    }

    /// This system's entries whose parent stem is not in `keep`, and this system's
    /// entry directories no remaining entry loads from.
    fn unneeded(&self, keep: &[String]) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut entries = Vec::new();
        let mut unread = false;
        let mut used: Vec<String> = self.booted.dirs();
        for name in entry_files(&self.esp)? {
            let stem_val = entry_stem(&name);
            let parent = parent_stem(stem_val);
            let kept = keep
                .iter()
                .any(|k| k.eq_ignore_ascii_case(parent) || k.eq_ignore_ascii_case(stem_val));
            if is_own_stem(&self.prefix, stem_val) && !kept {
                entries.push(self.esp.join(ENTRIES_DIR).join(&name));
            } else {
                match read_entry(&self.esp, &name) {
                    Ok(entry) => used.extend(entry.dirs()),
                    Err(error) => {
                        eprintln!("recupdate: warning: older kernel directories stay: {error:#}");
                        unread = true;
                    }
                }
            }
        }
        if unread {
            return Ok((entries, Vec::new()));
        }
        let dirs = fs::read_dir(&self.esp)
            .with_context(|| format!("reading {}", self.esp.display()))?
            .flatten()
            .filter(|dir| {
                let name = dir.file_name().to_string_lossy().into_owned();
                is_own_stem(&self.prefix, &name)
                    && !name.to_ascii_lowercase().ends_with("-safe")
                    && dir.path().is_dir()
                    && !used.contains(&name.to_ascii_lowercase())
            })
            .map(|dir| dir.path())
            .collect();
        Ok((entries, dirs))
    }

    fn prune(&self, keep: &[String]) {
        let warn = |what: String, error: anyhow::Error| {
            eprintln!("recupdate: warning: could not remove {what}: {error:#}");
        };
        let (entries, dirs) = match self.unneeded(keep) {
            Ok(unneeded) => unneeded,
            Err(error) => return warn("older kernels".into(), error),
        };
        for path in entries {
            if let Err(error) = fs::remove_file(&path) {
                warn(path.display().to_string(), error.into());
            }
        }
        let _ = target_root::sync_dir(&self.esp.join(ENTRIES_DIR));
        for path in dirs {
            if let Err(error) = fs::remove_dir_all(&path) {
                warn(path.display().to_string(), error.into());
            }
        }
        let _ = target_root::sync_dir(&self.esp);
    }
}

fn folder_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .sum()
}

fn root_encrypted() -> Result<bool> {
    let cmdline = fs::read_to_string(CMDLINE).with_context(|| format!("reading {CMDLINE}"))?;
    let root = cmdline_root_text(&cmdline)
        .ok_or_else(|| error::refuse("the kernel command line has no root="))?
        .to_string();
    if root.starts_with("/dev/mapper/") {
        return Ok(true);
    }
    let device = if let Some(path) = root.strip_prefix("/dev/") {
        PathBuf::from(format!("/dev/{path}"))
    } else if let Some((tag, value)) = root.split_once('=') {
        target_root::device_with_tag(&tag.to_ascii_uppercase(), value)?
            .ok_or_else(|| error::refuse(format!("no device matches root={root}")))?
    } else {
        return Err(error::refuse(format!(
            "unsupported root={root} (PARTUUID=, UUID=, LABEL= or /dev/...)"
        )));
    };
    Ok(target_root::blkid_tag(&device, "TYPE")?.is_some_and(|kind| kind == "crypto_LUKS"))
}
