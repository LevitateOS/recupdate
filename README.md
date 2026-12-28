# recupdate

recupdate tells you when a new release of your system is out, and downloads it safely. It accepts a release only when it is signed with a key your system already trusts, and it checks every file it downloads. It looks once a day and shows a notice; it never downloads or installs a system release until you ask.

It is on every installed LevitateOS, EmberOS and AcornOS system.

```sh
recupdate check          # is there a newer release?
sudo recupdate apply     # install it, on an installation with one root (AcornOS: doas)
sudo recab update        # install it, on an installation with two roots, A and B (AcornOS: doas)
```

To turn the daily check off, write `check = off` in `/etc/recupdate.conf`.

[recab](https://github.com/LevitateOS/recab), the Updater app and the web console all use this program. How releases are made, signed and published is in [release-engineering.md](https://github.com/LevitateOS/LevitateOS/blob/master/docs/release-engineering.md). Paths below that start with `docs/`, `tools/` or `testing/` are in the [LevitateOS](https://github.com/LevitateOS/LevitateOS) repository.

## Building

recupdate is part of the [LevitateOS](https://github.com/LevitateOS/LevitateOS) workspace and is built from there. You need Rust 1.93 or newer and a C compiler, on x86_64 Linux.

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS.git
cd LevitateOS
cargo build --release -p recupdate
./target/release/recupdate --help
```

## Commands

| Command | Who | What |
| --- | --- | --- |
| `recupdate check [--json]` | anyone | Fetch the channel file, verify it, say whether a newer release exists, whether the installed one is only partly installed (below), and whether an apply was interrupted (not one that is running now). Exit 0 whether or not one exists; non-zero with the reason on stderr when the check failed (without `--json`, an interrupted apply is still named). |
| `recupdate fetch [--json]` | root | Download the release's `base`, `boot` and `recipes` archives into the cache folder and verify each SHA-256. A connection that is cut or stands still is tried again, up to four times (1, 2, 4 and 8 seconds later), going on from what has arrived; the count starts again when another twentieth of the file is in. An interrupted download resumes at the next run. A download that does not fit on the disk is not started, and a second one waits for the first. Refuses the installed serial unless that release is only partly installed or `--reinstall` is given. |
| `recupdate fetch-parts [--json] [--categories a,b] [--from DIR] [--list]` | root | Download the category parts of the release this medium was built from, verify them and unpack them into Recipe's package cache (below). |
| `recupdate app-updates` | root | Check now and keep the channel's signed app updates (Firefox and the system's own programs) for the installed release; `--json`. Installs nothing (below). |
| `recupdate notice [--retry]` | root | Run the check, keep the channel's app updates and write `available.json`. It says in the system log when a newer release or a program update waits, when the installed release is only partly installed and when the channel is out of date. Run daily by a timer. A failed check keeps the previous file. When the channel cannot be reached, it says so and exits 0; with `--retry` it exits 75 instead, which the daily jobs use to try again soon. `check = off` in `/etc/recupdate.conf` stops it before it touches the network (below). |
| `recupdate notify-user` | each user | Read `available.json`; send one desktop notification per new serial (`notify-send`, else `gdbus call`), one when the installed release is only partly installed (asked of Recipe, not read from the file), one per new version of a kept app update, and one per new channel error or stale reason. Its line names the Recab app on an A/B system and the Updater otherwise, decided by the A/B facts (the kernel option, recab's installation record, the root marker), never by whether `/usr/bin/recab` exists: every base carries recab. It also sends one notification per entry of the after-update check of a release the user has not seen. A notification that fails is tried again for 30 seconds (the desktop may not show any yet right after a login); one that still cannot be sent is logged to stderr and the others still go out. |
| `recupdate after-update` | root, at boot | Removes the downloaded archives of an installed release that is complete. Once per installed release: run `recipe --system check-libraries --json` and write `after-update.json` (below). Does nothing when `checked-serial` already names the installed serial and the release is complete. It also brings `available.json` up to date with what is installed now, without the network. Never fails: a check that could not run is written into the file and tried again at the next boot. |
| `recupdate apply [--json]` | root | Install the channel's release on a mutable installation (below). Refuses an A/B installation and names `recab update`. |

`check --json` prints `{"schema":1,"os":…,"installed":{"version","serial"},"available":null | {…},"interrupted":null | {"version","serial"},"restart_needed":true | false | null,"automatic":true | false,"checked_at":…,"channel":{"issued","expires","signer","stale":null | {"reason","since","message"}},"revocations":"checked" | "unchecked" | "no-root-key","revocation_list":{"date","notes":[…]},"app_updates":[{"name","app_version","date","notes","stored"}],"app_update_notes":[…]}`.
`available` is `{"version","serial","date","notes","download_bytes","unfinished":[…]}`; `unfinished`
is empty for a newer release. `channel` is null when the channel could not be reached and the answer is
about the partly installed release in the cache (below).
`automatic` is false while `/etc/recupdate.conf` says `check = off`; `check` still asks
whenever it is run.
`notice` writes the same report to `available.json`; when the channel is refused (bad
signature, withdrawn key, wrong `os` or serial) it writes `"channel":{"error":"<one line>"}`
instead, and when the network or the server fails it keeps the previous file and adds
`"attempted_at"`, and marks a channel whose `expires` has passed as stale.
`interrupted` is set while `/var/lib/recupdate/applying.json` exists: an apply began changing
the system and did not finish, so the updater offers "Finish the update" (which runs
`recupdate apply`). `apply` puts it into `available.json` as soon as the record is written, and a
refused channel keeps it. An unreadable record shows as `{"version":"","serial":0}`; `apply` then
says what is wrong with it. While an `apply` runs (it holds
`/run/lock/recupdate-apply.lock`), `check` says `null`; the kept `available.json` still names it.
`restart_needed` is true on a system without A/B while what runs is from before the installed
release: the release record (`/usr/lib/levitate/release.json`) was put in place, or its update
finished, after this start of the computer. It is null on an A/B system (recab says when to restart), while an apply has not
finished, and when a time cannot be read. `check`, `notice` (in the system log) and
`notify-user` (once per release) say it in words.

## A partly installed release

The update from 1.0 installs the new base alone, and the groups follow in a second step
(`docs/release-engineering.md`, section 6, "Updating from 1.0 takes two steps"). `recipe --system
release-state --json` says which packages of the installed release are left (`unfinished`) and whether
it is complete. A Recipe that cannot answer counts as "complete", with a line on stderr.

While packages are left:

- `check` and `notice` report the installed release itself in `available`, with their names in
  `unfinished`; `download_bytes` counts the archives no longer in the cache folder. A newer release
  takes its place, and installing that one updates the packages too.
- `fetch` and `apply` (and through `fetch`, `recab update`) take the installed serial again without
  `--reinstall`.
- When the channel cannot be reached, they go on with `<cache>/<serial>`, with the signature and the
  hashes checked again. A channel that answers and is refused stays refused.

A complete release is "up to date", as ever.

## The daily check switch

`/etc/recupdate.conf` is a root-owned file of mode 0644 (world-readable) holding one line,
`check = on` or `check = off` (the default is `on`). It is world-readable so that `recupdate
check`, which runs unprivileged as the apps do, can report the switch accurately; a file only
root could read is treated as `on` instead (next paragraph). `recupdate notice` reads it first.
With `check = off` it prints
`recupdate: automatic checks are off (/etc/recupdate.conf: check = off)` on stderr, touches no
network and exits 0, so the timer or periodic job is not failed. When `available.json`
exists, its report is kept with `"automatic": false`, so the apps say "Automatic checks are off",
and the release the last check found is marked as found before the switch. Its `app_updates` then
name only what is still kept here: updates signed by a key withdrawn since are dropped. A file that exists but
cannot be read as a report is left as it is, and the line on stderr names it and the fix.

`recupdate check` ignores the switch: asking by hand is the override, and its report also says
`"automatic": false`. A settings file it cannot read counts as `on` (a root-only file must not
make every check fail); `notice`, as root, still stops with the fault. Lines that are blank or
start with `#` are ignored, and a missing file is fine; a second `check` line, any other line,
and text after a value (comments are whole lines only) are faults of this machine and stop the
command with the file and line number.
`RECUPDATE_CONFIG` names another file (tests). A release update leaves
`/etc/recupdate.conf` alone, because it is not a base file, and `recab copy` carries it, so it
lasts on both installation kinds. The 1.0 `recupdate` does not know the file; on those systems
the commands on the privacy page apply until the next release.

## Verification

The channel file and its `.sig` are downloaded (at most 64 KiB each), the signature is
checked over the exact downloaded bytes against every `*.pub` in the keys folder, and only
then is the JSON parsed. A `.sig` may hold several lines; one line that verifies with a key
no list of withdrawn keys names is enough (an empty folder refuses everything). Then
`schema` must be 1, `os` must equal the os-release `ID`, and `serial` must not be lower
than the installed one. Right after a release is published one of the two files can still be the
old one, so when no key fits both are downloaded once more; `notice --retry` also waits six
minutes and tries again before it reports the channel as refused. Archives are downloaded to `<name>.part` (at most the manifest's
`size`, exactly that at the end), checked against the manifest's SHA-256, then renamed.
Manifest URLs must be https, except that a channel given as an `http://` address (a local or test channel via `RECUPDATE_CHANNEL_URL`) may list `http://` archives; the public https channel never can. A resumed `apply` checks the cached `release.json` against its
`.sig` and the keys again.

Withdrawn keys (`docs/release-keys.md`): `channels/revoked.json` (+ `.sig`) next to the
channel, signed by a root key (`*.root.pub`). Three lists count together: the floor in the
keys folder (`revoked.json` shipped with the base), the newest list this system verified
before (`<state>/revoked.signed`, the list with its signature) and the published one, which is remembered once verified.
A list not signed by a root key, or with a lower serial than one already known, is ignored
and named in `revocation_list.notes`; an entry naming a root key is ignored. `apply` and
`fetch` refuse when the published list cannot be checked, with the fact and the way
forward; `--skip-revocation-check` or `RECUPDATE_SKIP_REVOCATION_CHECK=1` goes on with the
lists on disk. `check`, `notice` and network `fetch-parts` try the list and go on without
it; `fetch-parts --from` and a resumed `apply` use only the lists on disk and print the
date of the list they used. A 404 never counts as "no list" on a base that carries a
root key: the published list must exist there, so a missing one means it was removed and
the online check counts as not made. A base whose keys folder holds no `*.root.pub`
cannot verify any list, so the online check
counts as made without a fetch, `revocations` is `"no-root-key"`, and
`revocation_list.notes` says that no list can apply.
A signature by a withdrawn key is refused with its name, the list's date and the reason;
`--trust-revoked-key NAME` or `RECUPDATE_TRUST_REVOKED_KEY=NAME` accepts that one key, with a
warning on every use.

Freshness: `stable.json` carries `channel: {name, issued, expires}`. The channel is stale,
checked in this order, when `issued` is more than a day after this computer's clock, when it
is older than the newest `issued` seen before (`<state>/channel-seen.json`, per OS, with its
signer; a remembered value whose signer is withdrawn now is dropped), when `expires` has
passed, or when the object is missing. A stale channel is still accepted: `check` prints the
message, `apply` and `fetch` print it as a warning, `notify-user` sends it once per reason,
and the report carries it in `channel.stale`. A channel object whose `name` is not `stable`
is refused. A date whose day its month does not have counts as one that cannot be read.

## App updates (single programs between releases)

`stable.json` may carry `app_updates` inside its signed bytes: newer recipes of Firefox and of
the system's own programs (`docs/release-engineering.md`, section 8 items 7 to 9 and section 10). `src/app_updates.rs` reads it after the checks above.

- **What is accepted.** Only names in the list in the code (`NAMES`); another name is left out
  and reported, signed or not. Exactly `NAME.rhai`, and `NAME.pins` for `firefox` and `firewall`,
  each once, not empty, at most 32 KiB; an app version, a date, a web address or nothing as notes. Anything else refuses
  the whole set.
- **Two lists.** `apps`, and `more` with what the recupdate and Recipe of 1.3 cannot take. The entry
  in `more` counts when both have a program.
- **When.** When the channel's serial is the installed one, or the entry's `min_serial` is not above it.
- **What is kept.** `notice`, daily, and `app-updates`, by hand, write the set to
  `<state>/app-updates/<serial>/` in one exchange of folders, with `update.json` beside the files.
  While the online list of withdrawn keys cannot be checked, a new set is not kept (the one
  kept before stays) and `app-updates` fails; `--skip-revocation-check` keeps it all the same.
  A lower number than the kept one, or the same number with other content, is refused (what `more`
  adds to a set that an older recupdate kept is taken). A channel
  that is refused, out of reach or without `app_updates` changes nothing. `check` never writes.
- **A newer release.** Its lists start empty. A set then published for the installed release
  (`min_serial`) keeps beside it the kept programs it does not name, when the same key signed both.
- **A withdrawn key.** What a withdrawn key signed is dropped, with its number, so a new key can
  publish again. An installed program stays; `recipe --system install NAME` puts the
  release's copy of Firefox or a group back.
- **What is offered.** `app_updates` in the report names what is newer than the installed program,
  as `recipe --system release-state --json` gives it (`apps`); a program that is not installed is
  not offered. Installing is Recipe's: `recipe --system update NAME`.
- **Old folders.** On a mutable install the folders of lower serials are removed. On A/B they
  stay, because the other root may still be of that release.

## `recupdate fetch-parts` (the installer's package cache)

The release ISOs carry no package cache. The default software set's downloads are published
as one **part** per category (`parts-<category>.tar.zst`, listed in the manifest's `parts`
array; design: `docs/release-engineering.md` section 11), and recsetup's software step runs
this command before Recipe installs the set.

- **Which release.** The one the running medium was built from: `os` and `serial` come from
  `/usr/lib/levitate/release.json`. `release.json` and `release.json.sig` are downloaded from
  that release's own assets, `https://github.com/LevitateOS/releases/releases/download/<os>-<serial>/`
  (at most 64 KiB each; never the channel pointer, which may already name a newer release),
  and verified exactly as for `check`, except that `serial` must be **equal** to the medium's.
  `--from DIR` takes `release.json`, `release.json.sig` and the part files
  (`parts-<category>.tar.zst`) from a folder instead of the network, with the same checks;
  the folder is read, never changed.
- **Each part.** Downloaded to `<cache>/parts/<serial>/<name>.tar.zst.part`, resumed after an
  interruption, checked for size and SHA-256 against the signed manifest, renamed, then
  unpacked into the recipe cache folder (default `/usr/share/recipe/cache`, the literal of
  `install_tools::RECIPE_CACHE_DIR` in `tools/recstrap/src/lib.rs`; keep them equal). The
  downloaded archive is removed after unpacking. `<cache>/parts/<serial>/<name>.done` holds
  the part's SHA-256 once it is fully unpacked; a part with that record is skipped.
  `--categories a,b` limits the run to those categories (default: every part of the manifest).
- **Unpacking.** Regular files, folders and links that stay inside the cache folder. An
  absolute path, a `..`, a link that points outside, a hard link or a special file ends the
  run with an error. Nothing is written through a symbolic link (a folder component that is
  one is refused).
- **`--list`** downloads nothing but the manifest and prints
  `{"parts":[{"name","category","size","present":true|false}]}` (`present`: unpacked already).
- **Events** with `--json`: `step` (1 is the manifest, then one per part), `progress`
  (bytes of the current part), `done` (`restart_needed: false`) or `failed`, as for `fetch`.
- URLs in the manifest must be https, except when the base address was given as an
  `http://` override (`RECUPDATE_RELEASE_BASE_URL`), the rule `fetch` applies to a channel.
- Overrides (tests): `RECUPDATE_RELEASE_BASE_URL` (the folder address holding `release.json`;
  a trailing `/` is added), `RECUPDATE_KEYS_DIR`, `RECUPDATE_RELEASE_FILE`,
  `RECUPDATE_CACHE_DIR`, `RECUPDATE_RECIPE_CACHE_DIR`.

## `recupdate apply` (mutable installations)

**Which installation.** recab's facts decide: the kernel command line carrying
`recab.immutable`, `/var/lib/recab/installation.json`, or `/usr/lib/recab/immutable` mean
A/B, and `apply` refuses with "update it with `recab update`". Without any of them the
installation is mutable (recsetup `--boot mutable` puts none of them there). The boot step
also needs what recsetup's mutable boot step (`recab init --mode mutable`) leaves: the ESP
mounted as vfat at `/boot` and a systemd-boot entry for the running root.

**Steps** (`Step n of 5: …` on stdout, or the §10 JSON lines with `--json`; `progress`
lines of the downloads and of Recipe are passed through; with `--json` recupdate also passes on
Recipe's error output, and an app that is gone does not stop the install):

1. Fetch: the channel's release into `/var/cache/recupdate/<serial>/`, its three archives
   downloaded and verified before any file changes (the packages of the programs that changed
   are downloaded by Recipe in step 3 and need the network). If its serial is not above the
   installed one and that release is complete, `apply` ends with "up to date" (`done` with `restart_needed: false`).
2. Write the intent record `/var/lib/recupdate/applying.json` (atomically):
   `{"schema":1,"version","serial","folder","step":"apply-release"|"boot","reinstall"}`. A resume
   of a `--reinstall` run is a `--reinstall` run too.
3. `recipe --system apply-release <folder>` (Recipe targets `/` on a mutable system). The
   record then moves to `"step":"boot"`.
4. Boot: `boot.tar.zst` is checked against `release.json`'s SHA-256 and unpacked to
   `/run/recupdate/boot-files` (exactly the two regular files `vmlinuz` and `initramfs.img`,
   nothing else). On the ESP (`/boot`):
   - `/<ID>-<serial>/vmlinuz` and `/<ID>-<serial>/initramfs.img` (`<ID>`: os-release `ID`);
   - `loader/entries/<ID>-<serial>.conf`, in the format recab writes for the mutable entry:
     ```
     title <NAME> <version>
     linux /<ID>-<serial>/vmlinuz
     initrd /<ID>-<serial>/initramfs.img
     options <the booted entry's options, unchanged: root=PARTUUID=… ro rootwait panic=10 quiet loglevel=3 …>
     ```
   - the default: `loader/loader.conf`'s `default <ID>-<serial>.conf`, then the firmware's
     `LoaderEntryDefault`; a leftover `LoaderEntryOneShot` is cleared; a `loader.conf` without an
     `editor` line also gets `editor 0` (the boot menu's option editor off);
   - the entry the system booted with (systemd-boot's `LoaderEntrySelected`, else the one
     entry of this system whose `root=` is the running kernel's) stays as the second entry;
     this system's other entries (`<ID>.conf`, `<ID>-<serial>.conf`) and the `/<ID>`,
     `/<ID>-<serial>` directories no remaining entry loads from are removed. The booted
     entry's file and the files it loads are never written or removed.
5. Renew the change time of the release record (for `restart_needed`) and remove the intent
   record; `done` with `restart_needed: true`.

Before it writes the update record, `apply` looks up `recipe` on `PATH` and runs the absolute
path it finds; step 3 names that path. A run whose remaining step is the boot (a resume after
Recipe finished, also when it was cut off before the record said so) does not need `recipe`, unless its fetched files are gone or its cached
`release.json` is damaged or names another serial; then it falls back to step 3 and needs it
again. A missing `recipe` fails with nothing changed on the system; a fallback may already have
downloaded into the cache.
There is no program override: a test that wants another copy puts a folder first on `PATH`.

Before step 2, `apply` checks everything the boot step needs: the ESP mounted read-write at
`/boot`, efivarfs mounted read-write (the installer set `LoaderEntryDefault`, which wins over
`loader.conf`), and the booted entry found with the running kernel's `root=`. Before every run
of step 3 it also unpacks `boot.tar.zst`, checks that the initramfs can unlock an encrypted
root (`--allow-initramfs-without-unlock` goes on without), and that the new kernel has room on
the ESP, counting the older kernels of this system that the update removes. Any of these
failing stops before anything more changes. When the ESP has no room beside those older
kernels, step 4 removes them before it writes the new one.

**Failures.**

| Step | What is left | What to do |
| --- | --- | --- |
| 1 Fetch | Nothing changed (partial downloads stay in the cache). | `recupdate apply` again; downloads resume. |
| 2 Intent record | Nothing changed. | `recupdate apply` again. |
| 3 Recipe | The intent record (`step: apply-release`); Recipe's own record of its part. The system may be partly updated. | `recupdate apply` again: it checks the archives of the folder again and downloads a damaged one once more, runs Recipe on the same folder (Recipe resumes its part), then step 4. |
| 4 Boot | The intent record (`step: boot`). The release is applied to `/`; the previous entry stays the default. Files this step wrote are removed again; if the firmware variable could not be set, `loader.conf` is put back. | `recupdate apply` again: it runs step 4 only. |
| 5 | The new entry is the default; only the record removal failed. | `recupdate apply` again finishes. |

While an apply is recorded, `apply` also asks the channel. A release newer than the recorded one
is downloaded and takes its place, from step 3. When that does not work out (no network, a
refused channel, a failed download), `apply` goes on with the recorded release as above.

If the cached folder of an interrupted apply is gone or no longer verifies, `apply`
downloads the channel's release (newer than the installed one, or the same one while it is not
complete) and continues with it from step 3.

## Files

| What | Where |
| --- | --- |
| Installed release | `/usr/lib/levitate/release.json` |
| Public keys | `/usr/share/levitate/release-keys/*.pub` (`*.root.pub`: root keys) and the floor `revoked.json` (+ `.sig`) |
| Withdrawn keys | `https://raw.githubusercontent.com/LevitateOS/releases/main/channels/revoked.json` (+ `.sig`); remembered in `/var/lib/recupdate/revoked.signed` |
| Channel dates seen | `/var/lib/recupdate/channel-seen.json` |
| Channel | `https://raw.githubusercontent.com/LevitateOS/releases/main/channels/<os>/stable.json` (+ `.sig`) |
| Fetched release | `/var/cache/recupdate/<serial>/` (other serial folders are removed by a fetch, except the one an interrupted apply names, and before the download also except the installed release's while that is partly installed; none are removed while another program holds recab's lock; the after-update check removes the archives of an installed release that is complete) |
| Last check | `/var/lib/recupdate/available.json` |
| Kept app updates | `/var/lib/recupdate/app-updates/<serial>/` |
| Daily check switch | `/etc/recupdate.conf` (optional; `check = on` or `check = off`; mode 0644) |
| Interrupted apply | `/var/lib/recupdate/applying.json` |
| Apply lock | `/run/lock/recupdate-apply.lock` |
| After-update check | `/var/lib/recupdate/after-update.json` (`{"schema":1,"serial","version","checked_at","entries":[{"package","libraries","files","way_forward"}],"error":null \| "the library check could not run: …"}`) and `/var/lib/recupdate/checked-serial` |
| Per-user memory | `$XDG_STATE_HOME/recupdate/last-notified`, `last-warning` and `after-update-notified` (else `~/.local/state/recupdate/`) |

Overrides (tests): `RECUPDATE_CHANNEL_URL` (the full address of the channel file; `.sig` is
appended), `RECUPDATE_KEYS_DIR`, `RECUPDATE_RELEASE_FILE`, `RECUPDATE_CACHE_DIR`,
`RECUPDATE_STATE_DIR` (the folder of `available.json` and `applying.json`),
`RECUPDATE_CONFIG` (the settings file instead of `/etc/recupdate.conf`),
`RECUPDATE_REVOCATION_URL` (the address of `revoked.json`; `.sig` is appended). A warning line
says when the key folder, the channel address, the release base address or the list's address
comes from the environment; the
`fetch-parts` overrides are listed in its section. The ESP,
efivarfs, `/proc/cmdline` and the A/B facts have no override: `apply` reads the running
system's.

`dist/` holds the service files the images install: `recupdate-notice.service` and
`.timer` (systemd, daily, up to 1 hour random delay, persistent),
`recupdate-notice.periodic` (for `/etc/periodic/hourly/recupdate-notice` on OpenRC: it checks when
the last check, `/var/lib/recupdate/notice.stamp`, is a day old; it runs `recupdate notice --retry`, so a check that did not reach the
channel leaves no stamp, so the next hour tries again, and the systemd service tries again after
10 minutes),
`recupdate-after-update.service` (systemd, enabled by a link under
`/usr/lib/systemd/system/multi-user.target.wants/`, so the base carries it),
`recupdate-after-update.openrc` (for `/etc/init.d/recupdate-after-update` in the `default`
runlevel) and `recupdate-notify.desktop` (XDG autostart). The boot never waits for the
after-update check: the systemd unit is `Type=exec`, ordered before nothing, at idle I/O and
nice 19; the OpenRC script starts it as a plain background job, also at idle I/O and nice 19 (not through
`start-stop-daemon`, which would make OpenRC track it as a daemon and report it crashed when it
exits), logging to `/var/log/recupdate-after-update.log`. `recipe --system installed` shows the findings from
`after-update.json` and does not run the check itself.

The after-update check is the base-move check of `docs/release-runbook.md`: after an update
replaced the base (above all after a move to a new Fedora or Alpine branch), it lists the
packages of Recipe's system receipt whose programs need a library the new base no longer
has, with the way forward Recipe gives. It warns only; it never undoes the update.

## The previous kernel

After `apply`, the kernel you came from stays in the boot menu as the second entry. Its modules stay on the system too: Recipe moves them to a package of their own, `previous-kernel`. Only one previous kernel is kept; the next update replaces it.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), whichever you prefer.
