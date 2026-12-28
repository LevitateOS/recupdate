//! App updates: a program of the release that may also change between two releases, with an
//! update signed like one: Firefox, and each of the system's own programs by itself.
//! Design: docs/release-engineering.md sections 4 and 8 (items 7 and 8).
//!
//! The signed channel file carries them in `app_updates`, for the release it names. One with a
//! `min_serial` is also for the releases from that serial on, so that a computer which has not
//! taken the newest release still gets it; without one it needs the release the channel names.
//! `{"number": N, "apps": [{"name", "app_version", "date", "notes", "files": [{"path", "text"}]}],
//! "more": [...]}`, where the files are the program's recipe and, for one with packages of the
//! distribution, its pins. `more` has the same entries and counts before `apps`. It is what the
//! recupdate and the Recipe of 1.3 cannot take: a program that is a group ([`GROUPS`], with its
//! recipe's own `version`), and a tool that brings more than its programs. 1.3 does not read
//! `more`, so nothing in it can disturb what it does take. `notice` and `app-updates` (root) keep
//! an accepted set in `<state>/app-updates/<serial>/`, where Recipe finds it. Nothing here
//! downloads or installs the program: the person does, with `recipe --system update NAME`.
//!
//! - Only the names in [`NAMES`] count, whatever the signed file says.
//! - `number` only goes up for a release: a lower one, and the same one with other content, is
//!   refused.
//! - A channel that is refused, cannot be reached or carries no `app_updates` changes nothing.
//! - What a key signed that is withdrawn now is dropped, as `trust` does with what it remembers.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::release::{Installed, Manifest, State, Verified};

/// The only programs an app update may change.
/// Recipe has the same list.
pub const NAMES: [&str; 13] = [
    "firefox",
    "firewall",
    "login-screen",
    "rec-apps",
    "recab",
    "recab-gui",
    "recagent",
    "recboot",
    "recipe",
    "recmcp",
    "recupdate",
    "updater-gui",
    "web-console",
];
/// Those that are a group of the release and not a tool of its base. Their package has the
/// version of its recipe, a date, which is not the program's.
const GROUPS: [&str; 5] = ["firefox", "firewall", "login-screen", "rec-apps", "web-console"];
/// The groups with packages of the distribution, whose recipe has a pins file.
const WITH_PINS: [&str; 2] = ["firefox", "firewall"];
/// The record beside the recipe files. Recipe reads it too (`tools/recipe/src/sources.rs`).
const RECORD: &str = "update.json";
/// A recipe file is a few KiB, and the whole channel file is at most 64.
const FILE_LIMIT: usize = 32 * 1024;
/// A program update is installed like a release, so a new one is kept only when the online list of
/// withdrawn keys was checked, or with the override.
const HELD_BACK: &str = "the channel's app updates were not kept: the list of withdrawn release keys could \
not be checked; connect to the network and run `recupdate app-updates` again, or pass \
--skip-revocation-check (or set RECUPDATE_SKIP_REVOCATION_CHECK=1)";

#[derive(Deserialize)]
struct Section {
    number: u64,
    apps: Vec<Value>,
    #[serde(default)]
    more: Vec<Value>,
}

#[derive(Deserialize)]
struct Published {
    name: String,
    app_version: String,
    /// The recipe's version, of a group without a pins file, which has it otherwise.
    #[serde(default)]
    version: Option<String>,
    date: String,
    #[serde(default)]
    notes: String,
    /// The oldest release it runs on, when that is not the one the channel names.
    #[serde(default)]
    min_serial: Option<u64>,
    files: Vec<PublishedFile>,
}

#[derive(Deserialize)]
struct PublishedFile {
    path: String,
    text: String,
}

/// One program of an accepted set, as the record keeps it.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct App {
    name: String,
    /// The program's own version (`162.0.2`).
    app_version: String,
    /// The recipe's version, which Recipe records for what is installed (its pins' `version`).
    version: String,
    date: String,
    notes: String,
    /// File name to SHA-256.
    files: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Record {
    schema: u32,
    os: String,
    /// The release of this computer the set is kept for.
    serial: u64,
    /// The release the channel named; 0 in a record from before this was kept, which is `serial`.
    #[serde(default)]
    channel: u64,
    number: u64,
    /// The release key that signed the channel this came from.
    signer: String,
    apps: Vec<App>,
}

impl Record {
    /// Its place in the order of sets: `number` counts again from 1 with each release.
    fn place(&self) -> (u64, u64) {
        (self.channel.max(self.serial), self.number)
    }
}

/// A checked set from the channel: its record and the files' texts by name.
#[derive(Clone)]
struct Set {
    record: Record,
    texts: BTreeMap<String, String>,
    /// The programs that came from `more`.
    more: Vec<String>,
}

/// What the app updates of one check come to.
#[derive(Default)]
pub struct Offer {
    /// The channel's set, when it is acceptable for the installed release.
    set: Option<Set>,
    /// The set kept on this computer for the installed release.
    kept: Option<Record>,
    /// What was refused or ignored, and why.
    pub notes: Vec<String>,
    /// The channel carries a set for the installed release and it was refused as a whole.
    refused: bool,
}

fn dir() -> PathBuf {
    crate::check::state_dir().join("app-updates")
}

fn sha256(bytes: &[u8]) -> String {
    crate::util::hex(&Sha256::digest(bytes))
}

/// A word that is shown to a person and compared: short, and nothing but these characters.
fn plain(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+~-".contains(&b))
}

fn check_app(app: Published) -> Result<(App, BTreeMap<String, String>)> {
    let name = app.name;
    ensure!(plain(&app.app_version), "{name} has no usable app_version");
    ensure!(
        app.date.len() == 10 && crate::util::parse_rfc3339(&app.date).is_some(),
        "{name} has no date (YYYY-MM-DD)"
    );
    ensure!(
        app.notes.is_empty()
            || (app.notes.len() <= 512
                && app.notes.starts_with("https://")
                && app.notes.bytes().all(|b| b.is_ascii_graphic())),
        "the notes of {name} are not an https address"
    );
    let pins = WITH_PINS.contains(&name.as_str());
    let kinds: &[&str] = if pins { &["rhai", "pins"] } else { &["rhai"] };
    let wanted: Vec<String> = kinds.iter().map(|kind| format!("{name}.{kind}")).collect();
    let mut texts = BTreeMap::new();
    for file in app.files {
        ensure!(
            wanted.contains(&file.path),
            "{name} brings the file {:?}; only {} are taken",
            file.path,
            wanted.join(" and ")
        );
        ensure!(
            !file.text.trim().is_empty() && file.text.len() <= FILE_LIMIT,
            "{} is empty or larger than {FILE_LIMIT} bytes",
            file.path
        );
        if texts.insert(file.path.clone(), file.text).is_some() {
            bail!("{} is there twice", file.path);
        }
    }
    for file in &wanted {
        ensure!(texts.contains_key(file), "{name} brings no {file}");
    }
    let version = if !GROUPS.contains(&name.as_str()) {
        app.app_version.clone()
    } else if !pins {
        app.version
            .filter(|version| plain(version))
            .with_context(|| format!("{name} has no version of its recipe"))?
    } else {
        texts[&wanted[1]]
            .lines()
            .find_map(|line| line.strip_prefix("version "))
            .map(str::trim)
            .filter(|version| plain(version))
            .with_context(|| format!("{} has no version line", wanted[1]))?
            .to_owned()
    };
    let files = texts
        .iter()
        .map(|(file, text)| (file.clone(), sha256(text.as_bytes())))
        .collect();
    let app = App {
        name,
        app_version: app.app_version,
        version,
        date: app.date,
        notes: app.notes,
        files,
    };
    Ok((app, texts))
}

/// Read the `app_updates` of a verified channel file. All of it counts or nothing does, but
/// for programs that are not in [`NAMES`], which are left out and named in `notes`, and those
/// that need a newer release than `serial`, the installed one, which come with that release.
fn read_set(
    value: &Value,
    m: &Manifest,
    serial: u64,
    signer: &str,
    notes: &mut Vec<String>,
) -> Result<Set> {
    let section: Section =
        serde_json::from_value(value.clone()).context("app_updates cannot be read")?;
    ensure!(section.number > 0, "app_updates has no number");
    let mut set = Set {
        record: Record {
            schema: 1,
            os: m.os.clone(),
            serial,
            channel: m.serial,
            number: section.number,
            signer: signer.to_owned(),
            apps: Vec::new(),
        },
        texts: BTreeMap::new(),
        more: Vec::new(),
    };
    let mut seen = Vec::new();
    let more = section.more.into_iter().map(|value| (true, value));
    for (more, value) in more.chain(section.apps.into_iter().map(|value| (false, value))) {
        let name = value["name"].as_str().context("an app update has no name")?;
        if !NAMES.contains(&name) {
            notes.push(format!(
                "ignored the app update of {name:?}: only {} may change between releases",
                NAMES.join(", ")
            ));
            continue;
        }
        let name = name.to_owned();
        ensure!(!seen.contains(&(more, name.clone())), "{name} is there twice");
        seen.push((more, name.clone()));
        // The one in `more` is the newer; the other is for a system that cannot take it.
        if set.record.apps.iter().any(|app| app.name == name) {
            continue;
        }
        let app: Published =
            serde_json::from_value(value).with_context(|| format!("{name} cannot be read"))?;
        if app.min_serial.unwrap_or(m.serial) > serial {
            continue;
        }
        let (app, texts) = check_app(app)?;
        if more {
            set.more.push(name);
        }
        set.record.apps.push(app);
        set.texts.extend(texts);
    }
    Ok(set)
}

/// The record kept for the release of this serial, if there is a usable one.
fn kept(serial: u64) -> Option<Record> {
    let path = dir().join(serial.to_string()).join(RECORD);
    let record: Record = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (record.schema == 1 && record.serial == serial).then_some(record)
}

/// Why `set` may not take the place of `kept`; `Ok` also when it is the same. Under one number
/// the content is one, but the recupdate that kept it may have been one that does not read `more`:
/// what is there may be added to the set, or be newer than in it. From a newer release than this
/// computer's, the set may also lack a kept program: one that [`carry`] added and could not again.
fn follows(set: &Set, kept: Option<&Record>) -> Result<()> {
    let Some(kept) = kept else { return Ok(()) };
    let Set { record: set, more, .. } = set;
    ensure!(
        set.place() >= kept.place(),
        "refused the channel's app updates: their number {} (release {}) is lower than {} (release {}), which this computer had before",
        set.number,
        set.place().0,
        kept.number,
        kept.place().0
    );
    ensure!(
        set.place() > kept.place()
            || kept.apps.iter().all(|had| {
                set.apps.iter().any(|app| {
                    app == had
                        || (app.name == had.name
                            && more.contains(&app.name)
                            && newer(&app.version, &had.version))
                }) || (set.channel > set.serial
                    && !set.apps.iter().any(|app| app.name == had.name))
            }),
        "refused the channel's app updates: number {} is here already with other content",
        set.number
    );
    Ok(())
}

/// Add the programs of `kept` that `set` does not name, with their files as they are on disk. One
/// whose files are not what the record says is left out.
fn carry(set: &mut Set, kept: &Record) {
    let folder = dir().join(kept.serial.to_string());
    for app in &kept.apps {
        if set.record.apps.iter().any(|new| new.name == app.name) {
            continue;
        }
        let texts: Option<Vec<(String, String)>> = app
            .files
            .iter()
            .map(|(file, sha)| {
                let text = fs::read_to_string(folder.join(file)).ok()?;
                (sha256(text.as_bytes()) == *sha).then(|| (file.clone(), text))
            })
            .collect();
        if let Some(texts) = texts {
            set.record.apps.push(app.clone());
            set.texts.extend(texts);
        }
    }
}

/// What a verified channel offers `installed`. Reads only.
pub fn offer(
    trust: &crate::trust::Trust,
    installed: &Installed,
    m: &Manifest,
    signer: &str,
) -> Offer {
    let mut offer = Offer {
        kept: kept(installed.serial).filter(|kept| !trust.is_withdrawn(&kept.signer)),
        ..Offer::default()
    };
    let Some(value) = m.app_updates.as_ref().filter(|_| m.serial >= installed.serial) else {
        return offer;
    };
    let set = read_set(value, m, installed.serial, signer, &mut offer.notes)
        .context("refused the channel's app updates")
        .map(|mut set| {
            // A newer release has emptied the lists: what was published for this one since does
            // not take away what is kept and still waits to be installed.
            if m.serial > installed.serial && !set.record.apps.is_empty() {
                if let Some(kept) = offer.kept.as_ref().filter(|kept| kept.signer == signer) {
                    carry(&mut set, kept);
                }
            }
            set
        })
        .and_then(|set| follows(&set, offer.kept.as_ref()).map(|()| set));
    match set {
        // Nothing for this older release: what is kept for it stays.
        Ok(set) if m.serial > installed.serial && set.record.apps.is_empty() => {}
        Ok(set) => offer.set = Some(set),
        Err(error) => {
            offer.refused = true;
            offer.notes.push(format!("{error:#}"));
        }
    }
    offer
}

/// Compared number by number (`2026.12.21` over `2026.12.9`).
fn newer(offered: &str, installed: &str) -> bool {
    let numbers = |version: &str| -> Vec<u64> {
        version
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|part| part.parse().ok())
            .collect()
    };
    numbers(offered) > numbers(installed)
}

/// The programs of `record` this computer has installed in an older version. Which it has is
/// Recipe's answer (`State::apps`); a program it does not have is not offered as an update.
fn pending<'a>(record: Option<&'a Record>, state: &'a State) -> impl Iterator<Item = &'a App> {
    record
        .into_iter()
        .flat_map(|record| &record.apps)
        .filter(|app| {
            state
                .apps
                .get(&app.name)
                .is_some_and(|installed| newer(&app.version, installed))
        })
}

fn listed(record: Option<&Record>, state: &State, stored: bool) -> Value {
    pending(record, state)
        .map(|app| {
            json!({
                "name": app.name,
                "app_version": app.app_version,
                "date": app.date,
                "notes": app.notes,
                "stored": stored,
            })
        })
        .collect()
}

impl Offer {
    /// `app_updates` of a check's report. `stored` says whether Recipe can install it already,
    /// or `recupdate app-updates` has to keep it first.
    pub fn json(&self, state: &State) -> Value {
        let same = |set: &Set| {
            self.kept.as_ref().is_some_and(|kept| {
                kept.place() == set.record.place() && kept.apps == set.record.apps
            })
        };
        match &self.set {
            Some(set) => listed(Some(&set.record), state, same(set)),
            None => listed(self.kept.as_ref(), state, true),
        }
    }

    /// Why the channel's set was refused as a whole.
    pub fn refused(&self) -> Option<&'static str> {
        self.refused
            .then_some("the channel's app updates were refused; what this computer had stays")
    }

    /// Leave the channel's set unkept; the one kept before stays. Says so, and returns true,
    /// when the channel's is another one.
    pub fn hold_back(&mut self) -> bool {
        let Some(set) = &self.set else { return false };
        let new = !set.record.apps.is_empty()
            && !self.kept.as_ref().is_some_and(|kept| {
                kept.place() == set.record.place() && kept.apps == set.record.apps
            });
        if new {
            self.notes.push(HELD_BACK.to_owned());
        }
        new
    }

    /// [`store`] kept the channel's set.
    pub fn stored(&mut self) {
        if let Some(set) = &self.set {
            self.kept = Some(set.record.clone());
        }
    }
}

/// `app_updates` for a report made without the channel: what is kept here and not installed.
pub fn kept_json(installed: &Installed, state: &State) -> Value {
    listed(kept(installed.serial).as_ref(), state, true)
}

/// The name a person knows a program by.
fn title(name: &str) -> &str {
    match name {
        "firefox" => "Firefox",
        "recab-gui" => "The Recab app",
        "updater-gui" => "The Updater app",
        "rec-apps" => "The Recipe app (with Recdirstat)",
        "web-console" => "The web console (recweb)",
        "login-screen" => "The login screen (reclogin)",
        "firewall" => "The firewall (recfirewall)",
        name => name,
    }
}

/// Whether app updates were kept back when release `serial` was installed.
pub fn has_kept(serial: u64) -> bool {
    kept(serial).is_some()
}

/// `(key, title, body)` of a notification for each kept update that is not installed.
pub fn notices(installed: &Installed, state: &State) -> Vec<(String, String, String)> {
    pending(kept(installed.serial).as_ref(), state)
        .map(|app| {
            let text = format!("{} {}", title(&app.name), app.app_version);
            (
                format!("{} {}", app.name, app.version),
                format!("{text} is available"),
                format!(
                    "Update it by itself in the Recipe app, or run recipe --system update {} as root.",
                    app.name
                ),
            )
        })
        .collect()
}

/// The lines `check` prints for the report's app updates.
pub fn lines(report: &Value) -> Vec<String> {
    report["app_updates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|app| {
            let name = app["name"].as_str().unwrap_or("");
            // The Recipe app shows an update only once it is kept.
            let (first, app_too) = if app["stored"] == true {
                ("", ", or use the Recipe app")
            } else {
                ("recupdate app-updates && ", "")
            };
            format!(
                "{} {} is available for this release ({}); run `{first}recipe --system update {name}` as root{app_too}",
                title(name),
                app["app_version"].as_str().unwrap_or(""),
                app["date"].as_str().unwrap_or(""),
            )
        })
        .collect()
}

/// Drop every kept set whose signer is withdrawn now. The lists on disk decide: a check that
/// reached the published list has remembered it already.
pub fn forget_withdrawn() -> Result<()> {
    let Ok(entries) = fs::read_dir(dir()) else {
        return Ok(());
    };
    let trust = crate::trust::load(crate::trust::Need::Offline)?;
    for entry in entries.flatten() {
        let Some(record) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(kept)
        else {
            continue;
        };
        if trust.is_withdrawn(&record.signer) {
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("removing {}", entry.path().display()))?;
            let names: Vec<&str> = record.apps.iter().map(|app| app.name.as_str()).collect();
            eprintln!(
                "recupdate: dropped the app updates kept for serial {}: the release key {} that signed them was withdrawn. \
                 A program already installed from them stays ({}): `recipe --system install NAME` puts the release's own back for {}, \
                 and a tool of the base stays until its next update or system release",
                record.serial,
                record.signer,
                names.join(", "),
                GROUPS.join(", ")
            );
        }
    }
    Ok(())
}

/// Keep the channel's set for Recipe, in place of the one kept before (root).
pub fn store(channel: &Verified, installed: &Installed) -> Result<()> {
    let Some(set) = &channel.app_updates.set else {
        return Ok(());
    };
    let dir = dir();
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    // Recipe uses nothing here that others than root can change, whatever the umask was.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    // One writer at a time, so that a lower number never lands on a higher one.
    let lock_path = dir.join(".lock");
    let lock = crate::util::open_lock_file(&lock_path)?;
    // SAFETY: the descriptor is open for as long as the call takes.
    ensure!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0,
        "cannot lock {}: {}",
        lock_path.display(),
        std::io::Error::last_os_error()
    );
    let place = dir.join(set.record.serial.to_string());
    let kept = kept(set.record.serial);
    follows(set, kept.as_ref())?;
    let intact = kept.as_ref().is_some_and(|kept| {
        kept.place() == set.record.place()
            && kept.signer == set.record.signer
            && kept.apps == set.record.apps
            && kept.apps.iter().flat_map(|app| &app.files).all(|(file, sha)| {
                fs::read(place.join(file)).is_ok_and(|bytes| sha256(&bytes) == *sha)
            })
    });
    if !intact {
        let fresh = dir.join(format!(".{}.new", set.record.serial));
        let _ = fs::remove_dir_all(&fresh);
        fs::create_dir(&fresh).with_context(|| format!("creating {}", fresh.display()))?;
        fs::set_permissions(&fresh, fs::Permissions::from_mode(0o755))?;
        for (file, text) in &set.texts {
            crate::util::write_atomic(&fresh.join(file), text.as_bytes(), 0o644)?;
        }
        let mut record = serde_json::to_vec_pretty(&set.record)?;
        record.push(b'\n');
        crate::util::write_atomic(&fresh.join(RECORD), &record, 0o644)?;
        replace(&fresh, &place)?;
        // What was there before, when the two changed places.
        let _ = fs::remove_dir_all(&fresh);
        crate::util::sync_dir(&dir)?;
    }
    // A mutable installation has the one root, so nothing needs the sets of earlier releases. The
    // other root of an A/B installation may still be of one.
    if crate::boot::ab_fact().is_ok_and(|fact| fact.is_none()) {
        for entry in fs::read_dir(&dir)?.flatten() {
            let serial: Option<u64> = entry.file_name().to_str().and_then(|n| n.parse().ok());
            if serial.is_some_and(|serial| serial < installed.serial) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

/// Put the folder `fresh` at `place` in one step: the two change places when `place` exists, so
/// that a power cut leaves the old set or the new one.
fn replace(fresh: &Path, place: &Path) -> Result<()> {
    if fs::symlink_metadata(place).is_err() {
        return fs::rename(fresh, place).with_context(|| format!("creating {}", place.display()));
    }
    let from = CString::new(fresh.as_os_str().as_bytes())?;
    let to = CString::new(place.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that live through the call.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if done != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("replacing {}", place.display()));
    }
    Ok(())
}

/// `recupdate app-updates`: check now and keep what the channel has for the installed release.
pub fn run(json: bool) -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "recupdate app-updates must run as root"
    );
    let (report, not_kept) = crate::check::check_and_keep()?;
    let text = json!({
        "schema": 1,
        "installed": report["installed"],
        "app_updates": report["app_updates"],
        "app_update_notes": report["app_update_notes"],
    });
    if json {
        println!("{text}");
    } else {
        let lines = lines(&report);
        let newer = report["available"]["serial"].as_u64() > report["installed"]["serial"].as_u64();
        if lines.is_empty() && not_kept.is_none() {
            println!(
                "{}",
                if newer {
                    "No app update for this release that is not installed already; a newer system release is available and brings its own"
                } else {
                    "No app update that is not installed already"
                }
            );
        }
        for line in lines {
            println!("{line}");
        }
    }
    match not_kept {
        Some(why) => bail!("{why}"),
        None => Ok(()),
    }
}

