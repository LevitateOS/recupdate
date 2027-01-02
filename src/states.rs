//! The one state of this computer and the one state of the release channel, for every front end
//! (`check --json` and `available.json`: `computer_state`, `channel_state`). `docs/states.md` has
//! the two tables: the first row that fits wins, and [`computer`] and [`channel`] are those rows
//! in that order. Nothing is saved: a state is worked out from the facts each time, also when a
//! report on disk carries the word. No match here has a rest arm, so a state without a sentence
//! does not compile.

use serde::Serialize;
use serde_json::Value;

use crate::apply::{Intent, Step};
use crate::release::{Installed, State};

/// Where the installed release of this computer stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Computer {
    /// `recupdate apply` runs now.
    Installing,
    /// An apply stopped before all files were in, or its record cannot be read.
    CutOffFiles,
    /// An apply stopped after the files and before the boot entry.
    CutOffBoot,
    /// The base is of the installed release, and packages are still of the one before.
    PartlyInstalled,
    /// On a mutable install, the system booted an older kernel entry than the installed release's.
    FallbackKernel,
    /// What runs is from before the installed release.
    RestartDue,
    Settled,
}

/// What came of looking for a newer release the last time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// It answered, and the answer does not count (`channel.error`).
    Refused,
    /// The last look got no answer to judge. What was known before stays in `available`.
    NotReached,
    /// Nobody has looked.
    NotChecked,
    Newer,
    NothingNewer,
}

/// An apply that began changing this computer and has not ended.
pub enum Begun {
    No,
    Recorded(Intent),
    /// Its record is there and cannot be read; `recupdate apply` says what is wrong with it.
    Unreadable,
}

/// What the state of the computer follows from, but for what Recipe says.
pub struct Facts {
    pub running: bool,
    pub begun: Begun,
    pub restart_needed: Option<bool>,
    /// Boot entry name when a mutable install booted an older kernel than the installed release.
    pub fallback_kernel: Option<String>,
}

impl Facts {
    pub fn read() -> Self {
        // Asked before and after the record is read: an apply that starts or ends meanwhile then
        // never looks like one that was cut off.
        let before = crate::apply::running();
        let begun = match crate::apply::read_intent() {
            Ok(None) => Begun::No,
            Ok(Some(intent)) => Begun::Recorded(intent),
            Err(_) => Begun::Unreadable,
        };
        let running = before || crate::apply::running();
        let fallback_kernel = if matches!(begun, Begun::No) && !running {
            crate::release::installed()
                .ok()
                .and_then(|inst| crate::boot::fallback_kernel(&inst))
        } else {
            None
        };
        Self {
            running,
            restart_needed: matches!(begun, Begun::No)
                .then(crate::check::restart_needed)
                .flatten(),
            fallback_kernel,
            begun,
        }
    }
}

/// The rows of "This computer".
pub fn computer(facts: &Facts, installed: &Installed, state: &State) -> Computer {
    if facts.running {
        return Computer::Installing;
    }
    match &facts.begun {
        Begun::Unreadable => return Computer::CutOffFiles,
        Begun::Recorded(intent) => {
            // Recipe can have finished just before the record said so; `apply` goes on from there.
            let files_in = intent.step == Step::Boot
                || (!intent.reinstall
                    && installed.serial == intent.serial
                    && state.answered()
                    && state.complete);
            return if files_in {
                Computer::CutOffBoot
            } else {
                Computer::CutOffFiles
            };
        }
        Begun::No => {}
    }
    if !state.unfinished.is_empty() {
        return Computer::PartlyInstalled;
    }
    if facts.fallback_kernel.is_some() {
        return Computer::FallbackKernel;
    }
    if facts.restart_needed == Some(true) {
        return Computer::RestartDue;
    }
    Computer::Settled
}

/// The rows of "The channel", from a report whose `installed` and `available` are up to date.
pub fn channel(report: &Value, installed: &Installed) -> Channel {
    if report["channel"]["error"].is_string() {
        Channel::Refused
    } else if !report["attempted_at"].is_null() {
        Channel::NotReached
    } else if !report["channel"].is_object() {
        Channel::NotChecked
    } else if newer(report, installed).is_some() {
        Channel::Newer
    } else {
        Channel::NothingNewer
    }
}

/// The serial of the newer release a report knows of. It also stands beside
/// [`Channel::NotReached`]: an earlier look found it.
pub fn newer(report: &Value, installed: &Installed) -> Option<u64> {
    report["available"]["serial"]
        .as_u64()
        .filter(|serial| *serial > installed.serial)
}

pub const RESTART: &str = "The system was updated after this computer started: restart it, so that the updated kernel and services run.";

impl Computer {
    /// What a terminal and the system log say.
    pub fn line(self, facts: &Facts, installed: &Installed, state: &State) -> Option<String> {
        match self {
            Self::Installing => Some(match &facts.begun {
                Begun::Recorded(intent) => format!(
                    "an update to {} (serial {}) is being installed now",
                    intent.version, intent.serial
                ),
                Begun::No | Begun::Unreadable => "an update is being installed now".to_owned(),
            }),
            Self::CutOffFiles => Some(match &facts.begun {
                Begun::Recorded(intent) => format!(
                    "an update to {} (serial {}) was interrupted; run `recupdate apply` as root to finish it",
                    intent.version, intent.serial
                ),
                Begun::No | Begun::Unreadable => {
                    "an update was interrupted; run `recupdate apply` as root to finish it".to_owned()
                }
            }),
            Self::CutOffBoot => Some(format!(
                "the files of {} (serial {}) are installed, but its kernel is not the default yet, so the update is not finished; run `recupdate apply` as root to finish it",
                installed.version, installed.serial
            )),
            Self::PartlyInstalled => Some(format!(
                "{} {} is partly installed; these still have to be updated: {}. Run `{}` as root to finish it",
                installed.os,
                installed.version,
                state.unfinished.join(", "),
                if crate::boot::ab_fact().ok().flatten().is_some() {
                    "recab update"
                } else {
                    "recupdate apply"
                }
            )),
            Self::FallbackKernel => {
                let entry = facts.fallback_kernel.as_deref().unwrap_or("an older entry");
                Some(format!(
                    "the installed release is {} {} (serial {}), but this boot started from '{entry}' instead of its kernel; restart to try the updated kernel, or run `recupdate apply --reinstall` as root to repair it",
                    installed.os, installed.version, installed.serial
                ))
            }
            Self::RestartDue => Some(RESTART.to_owned()),
            Self::Settled => None,
        }
    }

    /// Title and body of the notice at login. `name` is the system's, `app` and `command` what
    /// updates it.
    pub fn notice(
        self,
        name: &str,
        version: &str,
        app: &str,
        command: &str,
    ) -> Option<(String, String)> {
        match self {
            Self::Installing | Self::Settled => None,
            Self::CutOffFiles => Some((
                "An update did not finish".to_owned(),
                format!("Some files of this system are new and some are old. Open {app} to finish the update, or run {command} as root."),
            )),
            Self::CutOffBoot => Some((
                "An update did not finish".to_owned(),
                format!("The files of {name} {version} are installed, but the computer still starts with the kernel from before. Open {app} to finish the update, or run {command} as root."),
            )),
            Self::PartlyInstalled => Some((
                format!("{name} {version} is partly installed"),
                format!("The system itself is updated; the desktop programs still have to be. Open {app} to finish the update, or run {command} as root."),
            )),
            Self::FallbackKernel => Some((
                "Running the previous kernel".to_owned(),
                format!("This computer started with an older kernel entry instead of {name} {version}'s kernel. Restart to try the updated kernel, or run {command} --reinstall as root to repair it."),
            )),
            Self::RestartDue => Some((
                format!("{name} {version} is installed"),
                "Restart the computer, so that the updated kernel and services run.".to_owned(),
            )),
        }
    }

    /// Whether "up to date" may be said when the channel has nothing newer.
    fn whole(self) -> bool {
        match self {
            Self::RestartDue | Self::Settled => true,
            Self::Installing
            | Self::CutOffFiles
            | Self::CutOffBoot
            | Self::PartlyInstalled
            | Self::FallbackKernel => false,
        }
    }
}

impl Channel {
    /// What a terminal says; the daily check says it but for "up to date".
    pub fn line(self, report: &Value, installed: &Installed, computer: Computer) -> Option<String> {
        let release = || {
            newer(report, installed).map(|_| {
                let a = &report["available"];
                format!(
                    "{} {} is available (installed: {}); download {} MiB for the system itself, and the programs that changed while it installs",
                    installed.os,
                    a["version"].as_str().unwrap_or(""),
                    installed.version,
                    a["download_bytes"].as_u64().unwrap_or(0) / (1024 * 1024)
                )
            })
        };
        match self {
            Self::Refused => Some(format!(
                "the update channel was refused, so whether a newer release exists is not known: {}. See {}",
                report["channel"]["error"].as_str().unwrap_or(""),
                crate::trust::channel_help_url()
            )),
            Self::NotReached => Some(format!(
                "the update channel could not be asked the last time ({}){}",
                report["attempted_at"].as_str().unwrap_or(""),
                match release() {
                    Some(line) => format!("; before that: {line}"),
                    None => ", so whether a newer release exists is not known".to_owned(),
                }
            )),
            Self::NotChecked => Some(
                "nothing has looked for a newer release yet; `recupdate check` does".to_owned(),
            ),
            Self::Newer => release(),
            Self::NothingNewer => computer
                .whole()
                .then(|| format!("{} {} is up to date", installed.os, installed.version)),
        }
    }
}
