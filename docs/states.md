# The states of recupdate

One state for this computer and one for the release channel, and for each what a person and an agent are told.
`recupdate check --json` names both; `src/states.rs` works them out. The two roots of an A/B system have states of
their own, which are recab's (`docs/states.md` there).

## Rules

1. **recupdate decides, front ends draw.** `check --json`, `check --offline --json` and `available.json` have two
   fields, `computer_state` and `channel_state`, each one word from the tables below. The apps, the web console, the
   terminal, the notice at login and an agent say what stands here for that word.
2. **Nothing is saved.** A state is worked out from the facts at every call: the lock of a running `apply`, its
   record, Recipe's `release-state` and the times of this start. `available.json` carries the words for who only
   reads the file, and says there what is true when a running `apply` is cut off; who wants to know now asks
   `recupdate check --offline --json`, which needs no network and no root.
3. **The first row that fits wins.** The rows are in order of what matters most.
4. **Every state is handled.** In recupdate a state without a sentence does not compile.
5. **Not knowing is a state.** "Not checked", "not reached" and "refused" never look like "nothing newer".
6. **The two are said together.** "Up to date" needs both: `nothing_newer`, and a computer that is `settled` or
   `restart_due`. In every other row the computer's sentence comes first.
7. **No new refusals.** A state changes what is said and which button stands out, not what is allowed.

## This computer

| | `computer_state` | When (first that fits) |
|---|---|---|
| C1 | `installing` | an `apply` holds the lock `/run/lock/recupdate-apply.lock`. The record alone never means this |
| C2 | `cut_off_files` | the record `applying.json` is there and the files are not all in, or it cannot be read |
| C3 | `cut_off_boot` | the record is there, the files are all in, and the boot entry is not written |
| C4 | `partly_installed` | Recipe's `release-state` names packages in `unfinished` |
| C5 | `fallback_kernel` | On a mutable install, `LoaderEntrySelected` names an older kernel entry than the installed release's |
| C6 | `restart_due` | what runs is from before the installed release (`restart_needed` is true) |
| C7 | `settled` | none of these |

| | Title | For a person | For an agent | Main button |
|---|---|---|---|---|
| C1 | Installing an update | The update is being installed. Leave the computer on. | `recupdate apply` runs now. Start no second one and change no system software; ask `recupdate check --offline --json` again when it ends. | none |
| C2 | An update did not finish | Some files of this system are new and some are old. Finish the update. | An `apply` stopped before all files were in. Run `recupdate apply` as root; it goes on where it stopped. | Finish the update |
| C3 | An update did not finish | The new files are installed, but the computer still starts with the kernel from before. Finish the update. | The files are in and the boot entry is not written. Run `recupdate apply` as root before a restart; it does only that step. | Finish the update |
| C4 | Partly installed | The system itself is updated; some programs still have to be. Finish the update. | The packages in `available.unfinished` are of the release before. Run `recab update` (A/B) or `recupdate apply` (one root) as root. | Finish the update |
| C5 | Running the previous kernel | This computer started with an older kernel entry instead of the installed release's kernel. Restart to try the updated kernel, or run `recupdate apply --reinstall` as root to repair it. | The installed release is newer than `fallback_kernel`. Check boot logs for why the newer kernel did not start before restarting or reinstalling. | Restart |
| C6 | Restart to finish | The update is installed. Restart the computer, so that the updated kernel and services run. | The release is installed, and what runs is from before it. Tell the person to restart; do not restart by yourself. | Restart |
| C7 | (none) | (none) | Nothing waits on this computer. | none |

- A program newer than the one in the release is settled, not a fault. Nothing here compares versions of programs.
- An A/B system is never C1, C2, C3, C5 or C6: `recupdate apply` refuses there, and recab says what is written to the
  other root and when to restart. On A/B, `staged_in_other` (`{"slot","serial"}` or `null`) reports when an update is
  already staged in the other root so callers avoid duplicate "available" notices.
- `restart_needed` stays a field of its own, because it can also be true in C4.
- `fallback_kernel` is `null` unless C5 holds, in which case it names the booted entry id.
- `packages_known` is false when Recipe could not say which packages are left. Then C4 cannot be told, and
  recupdate says so on stderr.

## The channel

| | `channel_state` | When (first that fits) |
|---|---|---|
| R1 | `refused` | the last answer does not count: bad signature, withdrawn key, another system, a lower number (`channel.error`) |
| R2 | `not_reached` | the last look got no answer to judge (`attempted_at`) |
| R3 | `not_checked` | nobody has looked |
| R4 | `newer` | a release above the installed one is out (`available`) |
| R5 | `nothing_newer` | the channel answered, and nothing is above the installed release |

| | Title | For a person | For an agent |
|---|---|---|---|
| R1 | Updates cannot be trusted | The list of updates was refused, so no update is shown. | The channel was refused: `channel.error` has the reason. Whether a newer release exists is not known. Do not say that nothing is newer. |
| R2 | Could not look for updates | The last look for updates did not work. Check the network and try again. | The channel was not reached at `attempted_at`. A release in `available` was found before that; without one, whether a newer release exists is not known. |
| R3 | Not looked yet | Nobody has looked for updates yet. | Nothing is known of the channel. `recupdate check --json` looks. |
| R4 | An update is available | A newer version is available. | `available` is newer than `installed`. Run `recab update` (A/B) or `recupdate apply` (one root) as root when the person wants it. |
| R5 | Up to date | This is the newest version. | The channel has nothing newer than `installed`. |

`channel.stale` is no state: the channel counts, and its message stands beside R4 or R5.

`check --json` prints the report in every row and still ends with an error in R1 and R2, with the reason on stderr.

## The five faults this answers

From `docs/state-machine-audit.md` (LevitateOS), section 1, item 3.

| Fault | Row | In the code |
|---|---|---|
| While an update installs, a page says an earlier one did not finish, and offers to finish it | C1 before C2 and C3 | `states::computer`: the lock is asked first; `apply::running` |
| Files in, boot entry failed: "did not finish" and "up to date" side by side, and the notice at login says nothing | C3, rule 6 | `Computer::whole` in `Channel::line`; `Computer::notice`, sent by `notify::run` |
| Installed in a terminal, and only the notice at login says that a restart is due | C5 | `computer_state` in `check --json` and `available.json` (`check::say_states`) |
| A refused channel reads as "found nothing newer" | R1, rule 5 | `states::channel`: `refused` comes first |
| An update ends outside an open window, and the window keeps the old answer | rule 2 | `apply::run` writes `available.json` when it begins and when it ends, whichever way; `check --offline` answers without network or root |

The readers draw these words: the apps, recmcp and recweb.
