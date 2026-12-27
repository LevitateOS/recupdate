//! The manifest, the keys, the signature and the installed release.

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_KEYS_DIR: &str = "/usr/share/levitate/release-keys";
pub const DEFAULT_RELEASE_FILE: &str = "/usr/lib/levitate/release.json";
pub const DEFAULT_CONFIG_FILE: &str = "/etc/recupdate.conf";
pub const CHANNEL_FILE_LIMIT: u64 = 64 * 1024;

/// The settings file, `/etc/recupdate.conf` (or `RECUPDATE_CONFIG`, for tests).
pub fn config_path() -> PathBuf {
    crate::util::env_path("RECUPDATE_CONFIG", DEFAULT_CONFIG_FILE)
}

/// Whether the automatic check runs: `check = on` or `check = off` in the settings file.
/// No file, and a file with no `check` line, is on. Any other line is a fault of this
/// machine and is named with its line number, so a typo cannot silently do nothing.
///
/// `tolerant` makes a file that cannot be read count as on. `check` runs unprivileged and
/// the switch only gates `notice`; a root-only file must not make every check, and every app
/// that runs one, fail. `notice` runs as root and reports the fault (`tolerant` false).
pub fn automatic_check(tolerant: bool) -> Result<bool> {
    let path = config_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(_) if tolerant => return Ok(true),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    let mut automatic = true;
    let mut check_seen = false;
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').with_context(|| {
            format!(
                "{}:{}: \"{line}\" is not a setting; the file takes one line, check = on or \
check = off",
                path.display(),
                number + 1
            )
        })?;
        let value = value.trim();
        match (key.trim(), value) {
            ("check", "on" | "off") => {
                if check_seen {
                    return Err(anyhow::anyhow!(
                        "{}:{}: a second check line; the file takes one line, check = on or \
check = off (comments are whole lines, starting with #)",
                        path.display(),
                        number + 1
                    ));
                }
                check_seen = true;
                automatic = value == "on";
            }
            ("check", _) => {
                return Err(anyhow::anyhow!(
                    "{}:{}: check = {value} is neither on nor off; write check = on, \
check = off, or remove the line",
                    path.display(),
                    number + 1
                ));
            }
            (key, _) => {
                return Err(anyhow::anyhow!(
                    "{}:{}: \"{key}\" is not a setting this recupdate knows; the file takes \
one line, check = on or check = off",
                    path.display(),
                    number + 1
                ));
            }
        }
    }
    Ok(automatic)
}

#[derive(Deserialize, Clone)]
pub struct Archive {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// One category part of the release (`parts-<category>.tar.zst`): the package-cache files the
/// default set's recipes of that category pin. Empty `url` and `sha256` mean not published.
#[derive(Deserialize, Clone)]
pub struct Part {
    pub name: String,
    pub category: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl Part {
    pub fn archive(&self) -> Archive {
        Archive {
            url: self.url.clone(),
            sha256: self.sha256.clone(),
            size: self.size,
        }
    }
}

#[derive(Deserialize, Clone)]
pub struct Manifest {
    pub schema: u32,
    pub os: String,
    pub version: String,
    pub serial: u64,
    #[serde(default)]
    pub date: String,
    pub base: Archive,
    pub boot: Archive,
    pub recipes: Archive,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub parts: Vec<Part>,
    /// Only in the channel copy `channels/<os>/stable.json`: when it was signed and until when
    /// it counts as fresh. Never in a release's own `release.json`.
    #[serde(default)]
    pub channel: Option<crate::trust::ChannelInfo>,
    /// Beside `channel`, never in a release's own `release.json`: the signed app updates for
    /// this release, read by `app_updates` so that a bad one never costs the release check.
    #[serde(default)]
    pub app_updates: Option<serde_json::Value>,
}

impl Manifest {
    pub fn download_bytes(&self) -> u64 {
        self.base.size + self.boot.size + self.recipes.size
    }
}

/// A channel file whose signature, schema, OS and serial have been checked.
pub struct Verified {
    pub manifest: Manifest,
    pub bytes: Vec<u8>,
    pub sig: Vec<u8>,
    /// The channel itself was fetched over plain http (a local or test channel), so its
    /// archives may be too.
    pub plain_http: bool,
    /// "checked" or "unchecked": whether the online list of withdrawn keys was checked;
    /// "no-root-key": no such list can apply to this system.
    pub revocations: &'static str,
    /// The date of the list of withdrawn keys this run used.
    pub list_date: String,
    /// Lists of withdrawn keys that were ignored, and why.
    pub revocation_notes: Vec<String>,
    /// How fresh the channel is (channel files only; `None` for a release's own manifest).
    pub freshness: Option<crate::trust::Freshness>,
    /// What the channel's app updates come to (channel files only; empty otherwise).
    pub app_updates: crate::app_updates::Offer,
}

pub struct OsRelease {
    pub id: String,
    pub name: String,
    /// The support end of this release line (`SUPPORT_END`, `YYYY-MM-DD`),
    /// when the variant declares one.
    pub support_end: Option<String>,
}

pub fn os_release() -> Result<OsRelease> {
    let text = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .context("cannot read /etc/os-release or /usr/lib/os-release")?;
    let field = |key: &str| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            Some(
                value
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_owned(),
            )
        })
    };
    let id = field("ID").context("os-release has no ID")?;
    let name = field("NAME").unwrap_or_else(|| id.clone());
    let support_end = field("SUPPORT_END").filter(|v| !v.is_empty());
    Ok(OsRelease {
        id,
        name,
        support_end,
    })
}

pub struct Installed {
    pub os: String,
    pub version: String,
    pub serial: u64,
}

/// The record of the installed release, which Recipe writes into the base it installs.
pub fn record_path() -> PathBuf {
    crate::util::env_path("RECUPDATE_RELEASE_FILE", DEFAULT_RELEASE_FILE)
}

pub fn installed() -> Result<Installed> {
    let path = record_path();
    let text = fs::read_to_string(&path).with_context(|| {
        format!(
            "cannot read the installed release record {}",
            path.display()
        )
    })?;
    #[derive(Deserialize)]
    struct Record {
        os: String,
        version: String,
        serial: u64,
    }
    let record: Record = serde_json::from_str(&text)
        .with_context(|| format!("{} is not a release manifest", path.display()))?;
    Ok(Installed {
        os: record.os,
        version: record.version,
        serial: record.serial,
    })
}

pub fn channel_url(os_id: &str) -> String {
    crate::util::env_source("RECUPDATE_CHANNEL_URL").and_then(|v| v.into_string().ok()).unwrap_or_else(|| {
        format!("https://raw.githubusercontent.com/LevitateOS/releases/main/channels/{os_id}/stable.json")
    })
}

/// Marks the error of a release key file that exists but cannot be used: a fault of this
/// machine, unlike a missing key folder or channel.
#[derive(Debug)]
pub struct KeyFileFault;

impl std::fmt::Display for KeyFileFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a release key file is damaged")
    }
}

/// Marks a channel that was downloaded and refused: its signature, a withdrawn signer, its
/// schema, its OS or its serial. `notice` reports it; being offline is not this.
#[derive(Debug)]
pub struct ChannelRejected;

impl std::fmt::Display for ChannelRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the channel was refused")
    }
}

/// Whether no release key fits the signature.
pub fn is_mismatch(error: &anyhow::Error) -> bool {
    error.downcast_ref::<crate::trust::NoKeyFits>().is_some()
}

pub fn is_rejected(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ChannelRejected>().is_some()
}

/// Download the channel file and its `.sig`, verify the signature over the exact bytes, then
/// parse and check schema, OS and serial; then judge how fresh it is (a warning only). The
/// online list of withdrawn keys is checked as `need` says.
pub fn load_channel(need: crate::trust::Need) -> Result<Verified> {
    let os = os_release()?;
    let installed = installed()?;
    let trust = crate::trust::load(need)?;
    let url = channel_url(&os.id);
    let sig_url = format!("{url}.sig");
    let download = || -> Result<(Vec<u8>, Vec<u8>)> {
        Ok((
            crate::net::get_bounded(&url, CHANNEL_FILE_LIMIT)?,
            crate::net::get_bounded(&sig_url, CHANNEL_FILE_LIMIT)?,
        ))
    };
    let check = |(bytes, sig_text): &(Vec<u8>, Vec<u8>)| {
        verify(&trust, &os, bytes, sig_text, &url, &sig_url)
    };
    // The two files are served from a cache of their own each: right after a release is
    // published one can be new and the other still old. Both once more then.
    let mut files = download()?;
    let mut checked = check(&files);
    if checked.as_ref().is_err_and(is_mismatch) {
        files = download()?;
        checked = check(&files);
    }
    let (manifest, signer) = checked
        .map_err(|error| {
            if is_mismatch(&error) {
                error.context(
                    "a release published in the last few minutes can cause this, so try again shortly",
                )
            } else {
                error
            }
        })
        .context(ChannelRejected)?;
    let (bytes, sig_text) = files;
    if let Some(name) = manifest.channel.as_ref().and_then(|c| c.name.as_deref()) {
        if name != "stable" {
            return Err(anyhow::anyhow!("{url} is the channel {name:?}, not stable; refusing it")
                .context(ChannelRejected));
        }
    }
    if manifest.serial < installed.serial {
        return Err(anyhow::anyhow!(
            "the channel's serial {} is lower than the installed serial {}; refusing it",
            manifest.serial,
            installed.serial
        )
        .context(ChannelRejected));
    }
    let freshness = crate::trust::freshness(&os.id, manifest.channel.as_ref(), &signer, &trust);
    let app_updates = crate::app_updates::offer(&trust, &installed, &manifest, &signer);
    Ok(Verified {
        plain_http: url.starts_with("http://"),
        manifest,
        bytes,
        sig: sig_text,
        revocations: trust.revocations(),
        list_date: trust.list_date.clone(),
        revocation_notes: trust.notes.clone(),
        freshness: Some(freshness),
        app_updates,
    })
}

/// What Recipe says of the installed release (`recipe --system release-state`).
#[derive(Deserialize, Default)]
pub struct State {
    /// The packages still of an earlier release: the base is this release's, they are not.
    pub unfinished: Vec<String>,
    /// Nothing of the release is left to install.
    pub complete: bool,
    /// The installed versions of the programs an app update may change; none from a Recipe that
    /// knows no app updates.
    #[serde(default)]
    pub apps: std::collections::BTreeMap<String, String>,
    schema_version: u32,
    serial: Option<u64>,
}

impl State {
    /// Recipe said it: not what stands in when it could not.
    pub fn answered(&self) -> bool {
        self.serial.is_some()
    }

    pub fn completed() -> Self {
        Self {
            complete: true,
            ..Default::default()
        }
    }
}

/// How much of the installed release the booted root holds. A Recipe that cannot say counts as
/// "complete", with a line on stderr: what needs the answer then works as without it.
pub fn state(installed: &Installed) -> State {
    read_state(installed).unwrap_or_else(|error| {
        eprintln!(
            "recupdate: whether {} is installed as a whole is not known: {error:#}",
            installed.version
        );
        State {
            unfinished: Vec::new(),
            complete: true,
            apps: Default::default(),
            schema_version: 1,
            serial: None,
        }
    })
}

pub fn read_state(installed: &Installed) -> Result<State> {
    let recipe = crate::util::which("recipe").context("'recipe' is not on PATH")?;
    let output = std::process::Command::new(&recipe)
        .args(["--system", "release-state", "--json"])
        .output()
        .with_context(|| format!("running {}", recipe.display()))?;
    ensure!(
        output.status.success(),
        "{} --system release-state --json failed ({}): {}",
        recipe.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let state: State = serde_json::from_slice(&output.stdout)
        .context("recipe --system release-state --json printed no state this recupdate reads")?;
    ensure!(
        state.schema_version == 1 && state.serial == Some(installed.serial),
        "recipe --system release-state speaks of another release or schema"
    );
    Ok(state)
}

/// The release to install next: the channel's. While the installed one is only partly
/// installed and the channel cannot be reached, it is the installed one from the folder an
/// earlier `fetch` left, verified against the keys again, so that finishing it needs no
/// channel. A channel that was reached and refused stays refused.
pub fn load_next(
    need: crate::trust::Need,
    installed: &Installed,
    state: &State,
) -> Result<Verified> {
    load_channel(need).or_else(|error| {
        if state.unfinished.is_empty() || is_rejected(&error) {
            return Err(error);
        }
        let dir = crate::fetch::cache_dir().join(installed.serial.to_string());
        let fetched = load_fetched(&dir).and_then(|fetched| {
            ensure!(
                fetched.manifest.serial == installed.serial,
                "{} holds another release",
                dir.display()
            );
            Ok(fetched)
        });
        match fetched {
            Ok(fetched) => {
                eprintln!(
                    "recupdate: {error:#}; going on with {}, which was downloaded before",
                    fetched.manifest.version
                );
                Ok(fetched)
            }
            Err(_) => Err(error),
        }
    })
}

/// The base address of one release's own assets: `RECUPDATE_RELEASE_BASE_URL` (a local test
/// channel), else the GitHub release `<os>-<serial>` of LevitateOS/releases. Always ends in `/`.
pub fn release_base_url(os_id: &str, serial: u64) -> String {
    let mut base = crate::util::env_source("RECUPDATE_RELEASE_BASE_URL")
        .and_then(|v| v.into_string().ok())
        .unwrap_or_else(|| {
            format!("https://github.com/LevitateOS/releases/releases/download/{os_id}-{serial}/")
        });
    if !base.ends_with('/') {
        base.push('/');
    }
    base
}

/// The manifest of the release this medium was built from (never the channel pointer, which
/// may already name a newer one): `release.json` and its `.sig` from the release's own assets,
/// or from the folder `from`, verified against the keys; `os` must be this system's and
/// `serial` exactly the medium's.
pub fn load_medium_release(from: Option<&Path>) -> Result<Verified> {
    let os = os_release()?;
    // Offline (`--from`, the installer's `--parts-from`) the floor and the remembered list
    // decide; over the network the online list is tried and its failure is not an error.
    let need = if from.is_some() {
        crate::trust::Need::Offline
    } else {
        crate::trust::Need::BestEffort
    };
    let installed = installed()?;
    ensure!(
        installed.os == os.id,
        "the installed release record is for {}, this system is {}",
        installed.os,
        os.id
    );
    let trust = crate::trust::load(need)?;
    let (bytes, sig_text, what, sig_what, plain_http) = match from {
        Some(dir) => {
            let read = |name: &str| -> Result<(Vec<u8>, String)> {
                let path = dir.join(name);
                Ok((read_local(&path, name)?, path.display().to_string()))
            };
            let (bytes, what) = read("release.json")?;
            let (sig, sig_what) = read("release.json.sig")?;
            (bytes, sig, what, sig_what, false)
        }
        None => {
            let base = release_base_url(&os.id, installed.serial);
            let url = format!("{base}release.json");
            let sig_url = format!("{url}.sig");
            let bytes = crate::net::get_bounded(&url, CHANNEL_FILE_LIMIT)?;
            let sig = crate::net::get_bounded(&sig_url, CHANNEL_FILE_LIMIT)?;
            (bytes, sig, url, sig_url, base.starts_with("http://"))
        }
    };
    let (manifest, _) = verify(&trust, &os, &bytes, &sig_text, &what, &sig_what)?;
    eprintln!("recupdate: {}", trust.list_line());
    ensure!(
        manifest.serial == installed.serial,
        "{what} is serial {}, this medium was built from serial {}; refusing it",
        manifest.serial,
        installed.serial
    );
    Ok(Verified {
        plain_http,
        manifest,
        bytes,
        sig: sig_text,
        revocations: trust.revocations(),
        list_date: trust.list_date.clone(),
        revocation_notes: trust.notes.clone(),
        freshness: None,
        app_updates: Default::default(),
    })
}

/// Check a manifest's signature over its exact bytes against the trusted keys that are not
/// withdrawn, then parse it and check its schema and OS. `what` and `sig_what` name the two
/// files in messages. Returns the manifest and the signer's name.
fn verify(
    trust: &crate::trust::Trust,
    os: &OsRelease,
    bytes: &[u8],
    sig_text: &[u8],
    what: &str,
    sig_what: &str,
) -> Result<(Manifest, String)> {
    let signer = trust.verify(bytes, sig_text, what, sig_what)?;
    let manifest: Manifest = serde_json::from_slice(bytes)
        .with_context(|| format!("{what} is not a release manifest"))?;
    ensure!(
        manifest.schema == 1,
        "{what} has schema {}, this recupdate understands schema 1",
        manifest.schema
    );
    ensure!(
        manifest.os == os.id,
        "the release is for {}, this system is {}",
        manifest.os,
        os.id
    );
    Ok((manifest, signer))
}

/// A release's manifest or signature from a folder: `name`'s file, read only up to
/// [`CHANNEL_FILE_LIMIT`].
fn read_local(path: &Path, name: &str) -> Result<Vec<u8>> {
    let meta = fs::metadata(path)
        .with_context(|| format!("cannot read {} (the folder must hold {name})", path.display()))?;
    ensure!(
        meta.is_file() && meta.len() <= CHANNEL_FILE_LIMIT,
        "{} is not a file of at most {CHANNEL_FILE_LIMIT} bytes",
        path.display()
    );
    fs::read(path).with_context(|| format!("reading {}", path.display()))
}

/// The manifest of a release `fetch` left in `dir`, its signature checked again against the
/// trusted keys (an interrupted `apply` resumes from such a folder). No serial check: by then Recipe
/// may already have written this release as the installed one.
pub fn verify_fetched(dir: &Path) -> Result<Manifest> {
    load_fetched(dir).map(|fetched| fetched.manifest)
}

pub fn load_fetched(dir: &Path) -> Result<Verified> {
    let os = os_release()?;
    // A resume needs no network: the floor and the remembered list decide.
    let trust = crate::trust::load(crate::trust::Need::Offline)?;
    let path = dir.join("release.json");
    let sig_path = dir.join("release.json.sig");
    let bytes = read_local(&path, "release.json")?;
    let sig_text = read_local(&sig_path, "release.json.sig")?;
    let (manifest, _) = verify(
        &trust,
        &os,
        &bytes,
        &sig_text,
        &path.display().to_string(),
        &sig_path.display().to_string(),
    )?;
    eprintln!("recupdate: {}", trust.list_line());
    Ok(Verified {
        plain_http: false,
        manifest,
        bytes,
        sig: sig_text,
        revocations: trust.revocations(),
        list_date: trust.list_date.clone(),
        revocation_notes: trust.notes.clone(),
        freshness: None,
        app_updates: Default::default(),
    })
}
