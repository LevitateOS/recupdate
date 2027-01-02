//! recupdate: finds, checks, fetches and installs system releases. Updates of single programs are
//! Recipe's.
//! Design: docs/release-engineering.md (sections 5 and 10).

// std's println! and eprintln! panic when nothing reads the line any more (a closed window or
// pipe), which would stop an update half way. These write and go on. Before the modules, so
// that they hold in all of them.
macro_rules! println {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($line)*);
    }};
}
macro_rules! eprintln {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}

mod after_update;
mod apply;
mod boot;
mod cache;
mod check;
mod error;
mod fetch;
mod inhibit;
mod net;
mod notify;
mod parts;
mod release;
mod states;
mod stop;
mod util;

use clap::{Parser, Subcommand};
use recipe_signed::trust;

#[derive(Parser)]
#[command(
    name = "recupdate",
    version,
    about = "Checks the signed release channel and fetches releases"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Go on when the online list of withdrawn release keys cannot be checked, with the list
    /// this computer last saw (also RECUPDATE_SKIP_REVOCATION_CHECK=1).
    #[arg(long, global = true)]
    skip_revocation_check: bool,
    /// Accept signatures of this one withdrawn release key, with a warning on every use (also
    /// RECUPDATE_TRUST_REVOKED_KEY=NAME).
    #[arg(long, global = true, value_name = "NAME")]
    trust_revoked_key: Option<String>,
    /// Stop cleanly at the next safe point when stdin closes or SIGINT/SIGTERM arrives
    /// (for front ends invoking recupdate through pkexec; valid on fetch, apply and
    /// fetch-parts with --json).
    #[arg(long, global = true)]
    stop_on_stdin_close: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fetch the channel file, verify it, and say whether a newer release exists (no privileges).
    Check {
        #[arg(long)]
        json: bool,
        /// Ask nobody: how this computer stands now, and what the last check found.
        #[arg(long)]
        offline: bool,
    },
    /// Download the release's files into the cache folder and verify them (root).
    Fetch {
        #[arg(long)]
        json: bool,
        /// Fetch the release even when it is the installed one (by default a
        /// release at or below the installed serial is refused, except the
        /// installed one while it is only partly installed).
        #[arg(long)]
        reinstall: bool,
        /// Require the fetched release to have this exact serial (used by `recab update`
        /// to avoid races between check and fetch).
        #[arg(long, value_name = "N")]
        serial: Option<u64>,
        /// Always download the full `base.tar.zst` instead of skipping an unchanged
        /// compiler-image tail.
        #[arg(long)]
        full: bool,
    },
    /// Download the category parts of the release this medium was built from, verify them
    /// against the signed manifest and unpack them into Recipe's package cache (root).
    FetchParts {
        #[arg(long)]
        json: bool,
        /// Only these categories (comma separated); default: every part of the manifest.
        #[arg(long, value_delimiter = ',', value_name = "A,B")]
        categories: Vec<String>,
        /// Take release.json, release.json.sig and the part files from this folder instead of
        /// the network (the same verification).
        #[arg(long, value_name = "DIR")]
        from: Option<std::path::PathBuf>,
        /// Print the parts as JSON with their sizes and whether each is already unpacked, and
        /// download nothing.
        #[arg(long)]
        list: bool,
    },
    /// Gone: it only names what to run instead.
    #[command(hide = true)]
    AppUpdates {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// Run the check and write available.json (root; run daily by a timer).
    Notice {
        /// Exit 75 when the channel cannot be reached, so that the job is tried again soon.
        #[arg(long)]
        retry: bool,
    },
    /// Send one desktop notification per new serial (run at session start for each user).
    NotifyUser,
    /// Once per installed release, at boot: list the installed packages whose programs need
    /// libraries the system no longer has, into /var/lib/recupdate/after-update.json (root;
    /// run by the after-update service, never fails the boot).
    AfterUpdate,
    /// Show the after-update library report, fallback-kernel state, and support status.
    Report {
        #[arg(long)]
        json: bool,
    },
    /// Inspect or clean cached release folders in /var/cache/recupdate.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Install the release on this mutable installation and make its kernel the default boot
    /// entry (root; A/B installations use `recab update`).
    Apply {
        #[arg(long)]
        json: bool,
        /// Run all preflights and print the update plan without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Apply the release even when it is the installed one (by default a
        /// release at or below the installed serial is refused, except the
        /// installed one while it is only partly installed).
        #[arg(long)]
        reinstall: bool,
        /// Accept a release initramfs without the unlock step on an encrypted
        /// root (a person who will replace the initramfs before the first boot).
        #[arg(long)]
        allow_initramfs_without_unlock: bool,
    },
}

#[derive(Subcommand)]
enum CacheAction {
    /// Show cached release folders, sizes, and status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Remove unused cached release folders (root).
    Clean {
        #[arg(long)]
        json: bool,
    },
}

fn validate_stop_flag(cli: &Cli) -> anyhow::Result<()> {
    if !cli.stop_on_stdin_close {
        return Ok(());
    }
    let allowed = match &cli.cmd {
        Cmd::Fetch { json, .. } => *json,
        Cmd::Apply { json, dry_run, .. } => *json && !*dry_run,
        Cmd::FetchParts { json, list, .. } => *json && !*list,
        _ => false,
    };
    if !allowed {
        return Err(error::refuse(
            "--stop-on-stdin-close is only valid on `fetch`, `apply` or `fetch-parts` with --json",
        ));
    }
    stop::arm();
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    trust::start(
        "recupdate",
        cli.skip_revocation_check,
        cli.trust_revoked_key.clone(),
    );
    if let Err(err) = validate_stop_flag(&cli) {
        eprintln!("recupdate: {err:#}");
        std::process::exit(error::stable_exit_code(&err) as i32);
    }
    let reinstall = |flag: bool| {
        flag || std::env::var("RECUPDATE_REINSTALL").is_ok_and(|v| !v.is_empty() && v != "0")
    };
    let result = match cli.cmd {
        Cmd::Check { json, offline } => check::check(json, offline),
        Cmd::Fetch {
            json,
            reinstall: flag,
            serial,
            full,
        } => fetch::run(json, reinstall(flag), serial, full),
        Cmd::FetchParts {
            json,
            categories,
            from,
            list,
        } => parts::run(parts::Args {
            json,
            categories,
            from,
            list,
        }),
        Cmd::AppUpdates { rest: _ } => Err(error::refuse(
            "updates of single programs are Recipe's: run `recipe refresh` as root, then `recipe --system updates`",
        )),
        Cmd::Notice { retry } => check::notice(retry),
        Cmd::NotifyUser => notify::run(),
        Cmd::AfterUpdate => after_update::run(),
        Cmd::Report { json } => after_update::report(json),
        Cmd::Cache { action } => match action {
            CacheAction::Status { json } => cache::status(json),
            CacheAction::Clean { json } => cache::clean(json),
        },
        Cmd::Apply {
            json,
            dry_run,
            reinstall: flag,
            allow_initramfs_without_unlock,
        } => apply::run(
            json,
            dry_run,
            reinstall(flag),
            allow_initramfs_without_unlock,
        ),
    };
    if let Err(err) = result {
        let err = stop::or_stopped(err);
        eprintln!("recupdate: {err:#}");
        std::process::exit(error::stable_exit_code(&err) as i32);
    }
}
