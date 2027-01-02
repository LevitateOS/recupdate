//! A release's manifest from the channel or a folder, and the installed release. Whether a
//! signature counts is Recipe's `signed` library's answer.

use anyhow::{ensure, Context, Result};
pub use recipe_signed::channel::{is_mismatch, is_rejected, KeyFileFault};
use recipe_signed::channel::{read_local, ChannelRejected, Signed, CHANNEL_FILE_LIMIT};
pub use recipe_signed::{os_release, OsRelease};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_RELEASE_FILE: &str = "/usr/lib/levitate/release.json";
pub const DEFAULT_CONFIG_FILE: &str = "/etc/recupdate.conf";

/// The settings file, `/etc/recupdate.conf` (or `RECUPDATE_CONFIG`, for tests).
pub fn config_path() -> PathBuf {
    crate::util::env_path("RECUPDATE_CONFIG", DEFAULT_CONFIG_FILE)
}

/// Parsed `/etc/recupdate.conf`.
#[derive(Clone, Debug)]
pub struct Config {
    pub automatic: bool,
    pub mirrors: Vec<String>,
}

/// Read `/etc/recupdate.conf` (`check = on | off` and repeatable `mirror = https://...`).
///
/// `tolerant` makes a file that cannot be read count as default (on, no mirrors).
pub fn read_config(tolerant: bool) -> Result<Config> {
    let path = config_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config {
                automatic: true,
                mirrors: Vec::new(),
            });
        }
        Err(_) if tolerant => {
            return Ok(Config {
                automatic: true,
                mirrors: Vec::new(),
            });
        }
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    let allow_http = crate::util::env_source("RECUPDATE_CHANNEL_URL")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|u| u.starts_with("http://"));
    let mut automatic = true;
    let mut check_seen = false;
    let mut mirrors = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| {
            crate::error::refuse(format!(
                "{}:{}: \"{line}\" is not a setting; supported settings are check = on|off and mirror = https://...",
                path.display(),
                number + 1
            ))
        })?;
        let value = value.trim();
        match (key.trim(), value) {
            ("check", "on" | "off") => {
                if check_seen {
                    return Err(crate::error::refuse(format!(
                        "{}:{}: a second check line; the file takes one check line (comments are whole lines, starting with #)",
                        path.display(),
                        number + 1
                    )));
                }
                check_seen = true;
                automatic = value == "on";
            }
            ("check", _) => {
                return Err(crate::error::refuse(format!(
                    "{}:{}: check = {value} is neither on nor off; write check = on, check = off, or remove the line",
                    path.display(),
                    number + 1
                )));
            }
            ("mirror", url) => {
                let trimmed = url.trim_end_matches('/');
                if trimmed.is_empty()
                    || !(trimmed.starts_with("https://")
                        || (allow_http && trimmed.starts_with("http://")))
                {
                    return Err(crate::error::refuse(format!(
                        "{}:{}: mirror = {url} must be an https:// URL",
                        path.display(),
                        number + 1
                    )));
                }
                mirrors.push(trimmed.to_owned());
            }
            (key, _) => {
                return Err(crate::error::refuse(format!(
                    "{}:{}: \"{key}\" is not a setting this recupdate knows; supported settings are check and mirror",
                    path.display(),
                    number + 1
                )));
            }
        }
    }
    Ok(Config { automatic, mirrors })
}

/// Whether the automatic check runs: `check = on` or `check = off` in the settings file.
pub fn automatic_check(tolerant: bool) -> Result<bool> {
    Ok(read_config(tolerant)?.automatic)
}

/// Configured mirror URLs (empty if none or unreadable).
pub fn mirrors() -> Vec<String> {
    read_config(true).map(|c| c.mirrors).unwrap_or_default()
}

/// Derive candidate URLs for `primary`, adding configured mirrors afterwards.
///
/// Mirror layout:
/// - `.../channels/<rest>` -> `<mirror>/channels/<rest>`
/// - `.../releases/download/<tag>/<file>` -> `<mirror>/releases/<tag>/<file>`
pub fn candidate_urls(primary: &str, mirrors: &[String]) -> Vec<String> {
    let mut urls = vec![primary.to_owned()];
    for mirror in mirrors {
        let base = mirror.trim_end_matches('/');
        let derived = if let Some((_, rest)) = primary.split_once("/channels/") {
            Some(format!("{base}/channels/{rest}"))
        } else if let Some((_, rest)) = primary.split_once("/releases/download/") {
            Some(format!("{base}/releases/{rest}"))
        } else {
            None
        };
        if let Some(u) = derived {
            if !urls.contains(&u) {
                urls.push(u);
            }
        }
    }
    urls
}

#[derive(Deserialize, Clone)]
pub struct BasePrefix {
    pub size: u64,
    pub sha256: String,
}

#[derive(Deserialize, Clone)]
pub struct BaseTail {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Deserialize, Clone)]
pub struct Archive {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    /// Optional first zstd frame of a split `base.tar.zst` (docs/smaller-os-update.md).
    #[serde(default)]
    pub prefix: Option<BasePrefix>,
    /// Optional compiler-image tail file covered by frame 2 of a split `base.tar.zst`.
    #[serde(default)]
    pub tail: Option<BaseTail>,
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
            prefix: None,
            tail: None,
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
}

impl Manifest {
    pub fn download_bytes(&self) -> u64 {
        self.base
            .size
            .saturating_add(self.boot.size)
            .saturating_add(self.recipes.size)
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
}

impl Verified {
    fn new(
        manifest: Manifest,
        signed: Signed,
        trust: &crate::trust::Trust,
        plain_http: bool,
        freshness: Option<crate::trust::Freshness>,
    ) -> Self {
        Self {
            manifest,
            bytes: signed.bytes,
            sig: signed.sig,
            plain_http,
            revocations: trust.revocations(),
            list_date: trust.list_date.clone(),
            revocation_notes: trust.notes.clone(),
            freshness,
        }
    }
}

#[derive(Clone)]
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

/// Result of loading the channel (possibly conditional on `ETag`).
pub enum ChannelOutcome {
    NotModified,
    Verified(Box<Verified>),
}

/// Download the channel file and its `.sig` (trying configured mirrors), verify the signature
/// over the exact bytes, then parse and check schema, OS and serial; then judge how fresh it
/// is (a warning only).
pub fn load_channel(need: crate::trust::Need) -> Result<Verified> {
    match load_channel_conditional(need, None)? {
        ChannelOutcome::Verified(v) => Ok(*v),
        ChannelOutcome::NotModified => unreachable!("no etag was sent"),
    }
}

/// Like [`load_channel`], optionally sending `If-None-Match` (`(url, etag)`).
/// Returns `(outcome, optional (url, new_etag))`.
pub fn load_channel_conditional(
    need: crate::trust::Need,
    etag: Option<(&str, &str)>,
) -> Result<ChannelOutcome> {
    Ok(load_channel_with_etag(need, etag)?.0)
}

pub fn load_channel_with_etag(
    need: crate::trust::Need,
    etag: Option<(&str, &str)>,
) -> Result<(ChannelOutcome, Option<(String, String)>)> {
    let os = os_release()?;
    let installed = installed()?;
    let trust = crate::trust::load(need)?;
    let url = channel_url(&os.id);
    let urls = candidate_urls(&url, &mirrors());
    let (signed, used_url, got_etag) =
        match recipe_signed::channel::fetch_conditional(&trust, &urls, CHANNEL_FILE_LIMIT, etag)? {
            recipe_signed::channel::ConditionalSigned::NotModified { .. } => {
                return Ok((ChannelOutcome::NotModified, None));
            }
            recipe_signed::channel::ConditionalSigned::Signed {
                signed,
                url: used_url,
                etag,
            } => (signed, used_url, etag),
        };
    let manifest = parse(&os, &signed.bytes, &used_url).context(ChannelRejected)?;
    if let Some(name) = manifest.channel.as_ref().and_then(|c| c.name.as_deref()) {
        if name != "stable" {
            return Err(
                anyhow::anyhow!("{used_url} is the channel {name:?}, not stable; refusing it")
                    .context(ChannelRejected),
            );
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
    let freshness =
        crate::trust::freshness(&os.id, manifest.channel.as_ref(), &signed.signer, &trust);
    let saved_etag = got_etag.map(|e| (used_url.clone(), e));
    Ok((
        ChannelOutcome::Verified(Box::new(Verified::new(
            manifest,
            signed,
            &trust,
            used_url.starts_with("http://"),
            Some(freshness),
        ))),
        saved_etag,
    ))
}

/// What Recipe says of the installed release (`recipe --system release-state`).
#[derive(Deserialize, Default, Clone)]
pub struct State {
    /// The packages still of an earlier release: the base is this release's, they are not.
    pub unfinished: Vec<String>,
    /// Nothing of the release is left to install.
    pub complete: bool,
    /// True when the installed Recipe supports two-frame prefix `base.tar.zst` apply.
    #[serde(default)]
    pub supports_base_prefix: bool,
    schema_version: u32,
    serial: Option<u64>,
}

impl State {
    /// Recipe said it: not what stands in when it could not.
    pub fn answered(&self) -> bool {
        self.serial.is_some()
    }

    /// What Recipe said of the release `serial` before, when nothing has changed since.
    pub fn completed(serial: u64) -> Self {
        Self {
            complete: true,
            serial: Some(serial),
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
            supports_base_prefix: false,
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
    let (signed, what, plain_http) = match from {
        Some(dir) => (
            verify_folder(&trust, dir)?,
            dir.join("release.json").display().to_string(),
            false,
        ),
        None => {
            let base = release_base_url(&os.id, installed.serial);
            let url = format!("{base}release.json");
            let sig_url = format!("{url}.sig");
            let bytes = recipe_signed::net::get_bounded(&url, CHANNEL_FILE_LIMIT)?;
            let sig = recipe_signed::net::get_bounded(&sig_url, CHANNEL_FILE_LIMIT)?;
            let signer = trust.verify(&bytes, &sig, &url, &sig_url)?;
            (
                Signed { bytes, sig, signer },
                url,
                base.starts_with("http://"),
            )
        }
    };
    let manifest = parse(&os, &signed.bytes, &what)?;
    eprintln!("recupdate: {}", trust.list_line());
    ensure!(
        manifest.serial == installed.serial,
        "{what} is serial {}, this medium was built from serial {}; refusing it",
        manifest.serial,
        installed.serial
    );
    Ok(Verified::new(manifest, signed, &trust, plain_http, None))
}

/// `release.json` of the folder `dir`, its signature by `release.json.sig` checked.
fn verify_folder(trust: &crate::trust::Trust, dir: &Path) -> Result<Signed> {
    let path = dir.join("release.json");
    let sig_path = dir.join("release.json.sig");
    let bytes = read_local(&path, "release.json")?;
    let sig = read_local(&sig_path, "release.json.sig")?;
    let signer = trust.verify(
        &bytes,
        &sig,
        &path.display().to_string(),
        &sig_path.display().to_string(),
    )?;
    Ok(Signed { bytes, sig, signer })
}

/// Read a manifest whose signature was checked, and check its schema and OS. `what` names it in
/// messages.
fn parse(os: &OsRelease, bytes: &[u8], what: &str) -> Result<Manifest> {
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
    Ok(manifest)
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
    let signed = verify_folder(&trust, dir)?;
    let manifest = parse(
        &os,
        &signed.bytes,
        &dir.join("release.json").display().to_string(),
    )?;
    eprintln!("recupdate: {}", trust.list_line());
    Ok(Verified::new(manifest, signed, &trust, false, None))
}
