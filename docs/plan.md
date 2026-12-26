# Implementation plan

Written 2026-12-24. It follows [analysis.md](analysis.md) and replaces the algorithm and milestones in [the spec](spec/research-2026-12.md) where they differ. wt-guard is planned in detail. sweepup is outlined in section 5, which also says what of it is built.

Sections 2.1, 2.2, 2.4, 2.6 and 2.7 describe the code as built on 2026-12-24. Section 3.1 says which work packages are done and where the code departs from the first version of this plan.

The effort figures are my estimates, not measurements.

## 1. Order of work

| Step | What | Effort |
|---|---|---|
| 1 | Finish M0: the items in section 6, and decisions D1 to D4 | 1 evening |
| 2 | wt-guard MVP: work packages WP0 to WP8 | about 36 h, so 3 weekends |
| 3 | Use it on your own repositories for a week; tune retention and budgets | — |
| 4 | wt-guard v0.2 (section 4) | about 2 weekends |
| 5 | sweepup v0.1, MCP wrapper first (section 5) | about 3 weekends |

The spec estimated 16 to 20 hours for the MVP. The extra is the test harness and the fixes from the analysis, and they are what make the tool safe to trust.

## 2. wt-guard: revised design

### 2.1 Rules that hold everywhere

- wt-guard writes to a repository in two places only: new objects, and refs under `refs/agent-backup/`. Shadow indexes, locks and temp files live under `${XDG_STATE_HOME:-~/.local/state}/wt-guard/repos/<repo-id>/`, where `<repo-id>` is a hash of the real path of the common git directory.
- Refs and the trailers of the snapshot commits are the only record of snapshots. There is no separate journal that could be lost or fall out of step.
- Every git invocation goes through one function (`git.rs`). It removes the variables that bind git to another repository, index or config (the list `git rev-parse --local-env-vars` prints), sets `GIT_OPTIONAL_LOCKS=0` and wt-guard's own author and committer identity, and forces five settings: `core.hooksPath=/dev/null` so the user's hooks do not run for wt-guard's plumbing, `core.splitIndex=false`, `core.fsmonitor=false`, `core.safecrlf=false` and `commit.gpgSign=false`. `git commit-tree` also gets `--no-gpg-sign`. Single git calls have no timeout; a hook has one time budget for all its work.
- wt-guard never deletes user data, except old snapshots and their vault files in `wt-guard gc`, which only runs when asked or when the person turned the timer on (sections 2.4 and 2.7). It never writes to the real index or the working tree, except in `restore`, and there only into a directory that is new or empty.
- Anything a snapshot leaves out is named in its output and in the snapshot's message. Nothing is dropped without a word.
- A hook never fails the agent. Any internal error exits 0 and is written to a log file. It also prints nothing, because what a `SessionStart` hook prints is added to the model's context. (The optional deny is not built.)

### 2.2 Snapshot algorithm

This replaces spec section 2.7, steps 1 to 8.

1. **Lock** per worktree, one snapshot at a time. If it is busy, `snap` and the timer skip the worktree. A hook waits up to 4 s: the running snapshot may have read a file before its last change, and the command that comes next may delete that change.
2. **State.** In-progress operations (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, rebase directories, bisect) and the commits they need. Sparse checkout counts as on when `info/sparse-checkout` exists and `core.sparseCheckout` is true.
3. **Shadow index.** If it is missing or unreadable, or sparse checkout is on, seed it from the real index, keeping the modification time. After seeding, clear `assume-unchanged` on every entry and `skip-worktree` on entries whose file exists on disk. With sparse checkout on, the shadow is discarded after the snapshot.
4. **Five steps that run at the same time**, because none needs another's result:
   1. HEAD and branch, in one `git rev-parse` (HEAD may be unborn or detached).
   2. This worktree's last snapshot, from `git for-each-ref`.
   3. Index tree I: copy the real index to a temp file, keeping its modification time, and run `git write-tree` on the copy. If that fails because of unmerged entries there is no I, and `git ls-files -u` is saved for the message.
   4. `git add -u --ignore-errors -- .` on the shadow picks up edits and deletions of known files.
   5. `git ls-files -z --others --exclude-standard` on the shadow lists paths it does not know. Running this beside 4.4 is sound: git replaces an index by rename, and `add -u` never changes which files count as untracked.
5. **Sort the unknown paths.** An entry ending in `/` is a nested repository; a socket, FIFO or device is a special file; a file over `--max-file-mb` (default 50) is too large; a file that cannot be opened is unreadable. Those are skipped and recorded. The rest go to one `git update-index --add --remove --replace -z --stdin`. If git refuses the batch, it is halved until the refused paths stand alone. Git also leaves out paths it considers unsafe (a symlink named `.gitmodules`, for one) with a line on standard error and a zero exit; those lines are read and the paths recorded as refused.
6. `git write-tree` on the shadow gives **W**.
7. **Staged-only pass.** Paths that are in I and not in W are added to the shadow, and W is written again. This catches an ignored file staged with `git add -f` and a large file the user chose to stage.
8. **Vault.** `git ls-files -z --others --ignored --exclude-standard --directory` against the real index, read-only; it runs beside step 4. Paths inside a heavy directory (`node_modules`, `target` and the like) are recorded and never walked. Other ignored directories are walked, and one with more than 2,000 files is left out whole. Limits: 5 MiB per file, 50 MiB and 2,000 files per snapshot, with `.env`, `.env.*` and `*.local` taken first. Each file is copied into the vault's `tmp/`, the copies are hashed in one `git hash-object --no-filters --stdin-paths` call, and each copy is renamed to `objects/<id>` unless that content is already there. So what is stored under an id is what was hashed, and the same content is stored once across snapshots and worktrees. A file whose size, modification time, change time and inode all match the last hashing is not copied again, provided it had been at rest for two seconds when it was hashed. A symlink is stored as its target. The result is a manifest (path, mode, size, id, and every path left out with the reason), written to `manifests/<fingerprint>`. A failure here adds a note to the snapshot and does not stop it.
9. **Dedupe.** The key is a 128-bit fingerprint of HEAD, branch, I (or the unmerged listing), W, the in-progress state, the skipped list and the vault manifest's fingerprint. It is stored as the `Wt-Guard-Key` trailer. If it equals the key of the last snapshot, stop here, unless `--force` was given.
10. (Folded into step 8. The copy happens before the dedupe check, because the stored copy is what gets hashed. An unchanged file costs one `stat`.)
11. **Commits.** `I_c = commit-tree I -p HEAD`, with `MERGE_HEAD` and similar as extra parents of `I_c` so the other side of an operation stays reachable. Without an I, `I_c` carries HEAD's tree and the `Index-State` trailer says why. The count of changed files and the count of commits ahead of upstream are computed beside it. Then `S = commit-tree W -p HEAD -p I_c`. S never gets a third parent, because `git stash` would read it as untracked files. S's message lists what was not captured, then the trailers: `Wt-Guard-Version`, `Worktree`, `Branch`, `Head`, `Index`, `Index-State`, `In-Progress`, `Trigger`, `Session`, `Ahead`, `Changed`, `Skipped`, `Vault`, `Vault-Files`, `Vault-Left`, `Wt-Guard-Key`.
12. **Ref.** `git update-ref refs/agent-backup/<wt-slug>/<UTC time with microseconds>-<short id> S`, created only if absent. The microseconds keep several snapshots taken within one second in order. If S is the very commit the last snapshot already points at, no second ref is made.

The parent order in step 11 is the same as a stash commit's. That is why `git stash apply <S>` and `git worktree add <dir> <S>` restore a snapshot without wt-guard (experiment E3f, and a test).

### 2.3 Restore

Verified in experiment E2a.

1. Refuse unless the target does not exist or is empty.
2. `git worktree add --detach --no-checkout <to> <S^1>`. For a snapshot taken on an unborn HEAD, create an orphan worktree.
3. `git read-tree -u --reset S^{tree}` puts W in the working tree.
4. `git read-tree I_c^{tree}` puts the index back to its staged state without touching files.
5. Copy the vault files. Every stored file the manifest names is hashed again first, and one that does not match its id is reported and not restored. A path that already exists in the new worktree is left alone. A path that would land outside the worktree, inside `.git`, or behind a symlink is refused. A manifest that is not on this machine is a note, not an error.
6. Create branch `wt-restored/<name>`, or check out the original branch with `--branch` when it still exists at `S^1` and is not checked out elsewhere.
7. Print what was restored and what the snapshot had skipped: nested repositories, large files, and merge state.

`restore --files … --into <dirty worktree>` and `export --bundle` stay in v0.2.

### 2.4 Cleanup

`wt-guard gc` works on the repository it runs in, and `--dry-run` prints the same decisions without acting on them.

1. **Lock.** Take the vault lock alone, waiting up to 10 s. A snapshot holds the same lock shared from the first ignored file it stores until its ref exists, because until then nothing names those files. Restore holds it shared too. A snapshot that cannot get it within 5 s is taken without the ignored files and says so; the next one saves them.
2. **Judge** each worktree's snapshots, deleted worktrees included. Kept: the last 20 whatever their age; everything for 24 hours; the last of each UTC hour for 7 days; the last of each UTC day for 30 days. Also kept for 7 days is a snapshot from just before a loss: one the hook took ahead of a destructive command, or one whose successor on the same commit has fewer changed files or fewer ignored files. Decision D6 did not have that last rule. Without it, the snapshot an hour keeps after a `git reset --hard` is the empty one that follows.
3. **Remove the refs** in one `git update-ref --no-deref --stdin` transaction, each only if it still points at the commit that was judged. A ref without the shape and trailers of a snapshot is never touched.
4. **Sweep the vault.** Read the refs again. A manifest goes when no snapshot names it and it belonged to a snapshot removed in step 3, or has not been used for 30 days. The 30 days are for manifests that lost their refs some other way, such as a repository deleted and cloned again at the same path: they may be the last copies. Then every stored file that no remaining manifest names goes.
5. **When in doubt, keep.** If a remaining manifest cannot be read, or there is a ref under `refs/agent-backup/` that is not a snapshot, no vault file is removed, and the output says so.

git frees the objects itself, when it next prunes. Not covered: the state directory of a repository that no longer exists (its vault may hold the last copies, or the disk may only be unplugged, so it stays), and the shadow index of a deleted worktree.

### 2.5 Triggers

| Trigger | Mode | Notes |
|---|---|---|
| Timer, every 10 minutes | `wt-guard timer run`: a snapshot of every known worktree, and a cleanup once a day | The only cover for cleanup that runs inside a vendor's process. Section 2.7 |
| Claude `SessionStart` | Background (`"async": true`) | Seeds the shadow index so later snapshots are fast; registers the repository |
| Claude `Stop`, `SubagentStop` | Background | One snapshot per agent turn |
| Claude `SessionEnd` | Foreground, with its own `timeout` | Last chance before exit cleanup. Also the cover for a background `Stop` hook that Claude Code cuts off while exiting. Without a `timeout` in the settings, all `SessionEnd` hooks share 1.5 s |
| Claude `PreToolUse` on Bash | Foreground, when the command matches the destructive list | Snapshots the worktree containing the working directory, plus every worktree the destructive command is aimed at or, for a command that deletes directories, that lies under a directory it is aimed at. Only that command's own arguments count, read the way a shell reads them (`cd`, subshells, quoted scripts, variables and loops in the same command, braces, wildcards). When they cannot be read, the paths piped or substituted in are used, and the directory it runs in without what is below it. No registry is needed: worktrees come from `git worktree list` of each repository the command touches. May take up to 10 s, because the command about to run destroys data |

A repository is known from its first snapshot on, whoever asked for it. `wt-guard timer status` lists them.

### 2.6 Setting up the hooks

`wt-guard init` adds the entries of section 2.5 to Claude Code's settings: `$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`.

1. **Plan.** Parse the file. An event that already runs `wt-guard … hook claude`, in either of the two ways Claude Code allows a command to be written, is left as it is. A file that is not JSON, or whose `hooks` do not have the documented shape, is an error and nothing is written.
2. **Edit the text, not the data.** `serde_json` sorts keys when it prints, so `json_edit.rs` finds the place in the text and inserts there, with the file's own indentation and line endings. The same change is made to the parsed value, and the edited text has to parse to exactly that.
3. **Command.** The full path of the running program, quoted for `sh`, because an app started from the desktop does not have a terminal's `PATH`. If the `wt-guard` on `PATH` is the same program, that path is used, so a package manager can replace what it links to.
4. **Ask.** Print only what is added, never the rest of the file, which can hold keys. Without a terminal and without `--yes`, stop.
5. **Write.** A copy of the old file first, then the new one under another name with the same permissions, then a rename through any symlink. If the file changed since step 1, nothing is written.

A test compares what `init` writes with the settings in the README and on the docs page.

### 2.7 The timer

`wt-guard timer on` has the system run `wt-guard timer run` every 10 minutes: a launchd agent in `~/Library/LaunchAgents` on macOS, a systemd user timer on Linux. There is no process of our own that waits.

1. **Which repositories.** Every snapshot leaves a file `repository` in the repository's state directory, with the path of the shared git dir and of one worktree. That is the whole registry. The state directory is named by a hash of the first path, so a damaged or copied file is recognised and ignored. The second path is for submodules, where `git worktree list` names the git dir and not the checkout.
2. **Which worktrees.** All that `git worktree list` names and that still belong to the repository, so also ones nobody has snapshotted yet.
3. **One at a time**, with 60 s for each and 8 minutes for all. What takes longer is left behind and named in the log.
4. **Cleanup** as in 2.4, when the last one by the timer was a day ago.
5. **Not in protected folders.** On macOS, reading Desktop, Documents, Downloads, iCloud or another disk from a background job is expected to bring up a permission question, and again after every rebuild of an unsigned program. That is from Apple's rules for these folders and was not tried here. The timer leaves out repositories there and says so. `snap --all` in a terminal does not.
6. **Environment.** A scheduler starts programs with almost none. `HOME`, `PATH`, `XDG_STATE_HOME` and `XDG_CONFIG_HOME` are copied from the terminal: git needs `PATH` to find filters, and the snapshots have to share their state with those of the hooks.

If the scheduler refuses the timer, its files are removed again, so it is never half on.

### 2.8 Module layout

```
crates/wt-guard/src/
  main.rs       command-line parsing and exit codes
  git.rs        the only code that starts git: which binary, environment, identity, forced config
  repo.rs       worktree discovery, slugs, state paths
  shadow.rs     shadow index: seed, normalise flags, discard rules
  init.rs       `init`: what to add to Claude Code's settings, asking, writing it safely
  json_edit.rs  inserting into a JSON text without rewriting the rest
  hook.rs       `hook claude`: input, which worktrees to snapshot, time budget, log
  danger.rs     which shell commands can destroy work
  reach.rs      what such a command is aimed at
  vault.rs      ignored files: what to save, limits, content store, manifest, restore
  snapshot.rs   the algorithm in 2.2
  store.rs      reading snapshots back from refs and trailers, and removing them
  gc.rs         which snapshots to remove, and the order it happens in
  registry.rs   which repositories wt-guard was used in
  timer.rs      the round over all of them; the launchd and systemd files
  log.rs        hook.log and timer.log
  lock.rs       the lock between cleanup and whatever uses the vault
  restore.rs    the flow in 2.3
  error.rs      one error type that carries a message for the user
  util.rs       UTC timestamps, fingerprints, JSON string escaping
crates/wt-guard/tests/
  common/       throwaway repositories, a sealed environment, the real git and the real binary
  snapshot.rs   31 tests
  restore.rs    11 tests
  vault.rs      16 tests
  hook.rs       17 tests, with recorded Claude Code input in fixtures/claude
  gc.rs         22 tests, some with a git that pauses or interferes at a chosen step
  init.rs       13 tests, one of them in a terminal
  timer.rs      11 tests, one of them for macOS only, with a stand-in for the scheduler
crates/session/src/
  lib.rs        state paths and UTC time, shared with sweepup
```

`serde_json` (without its derive macros) is the only external crate, added for hook input. Argument parsing, JSON output, UTC dates, name hashes and file locks (in the standard library since Rust 1.89) are small hand-written pieces. I did that so the first slice would build without downloading anything I had not asked you about. `toml` is the candidate when a config file is added, and `clap` if the hand-written argument parser grows. Git is always the installed `git` binary, never a library, so behaviour matches what the user's own git does.

## 3. wt-guard MVP: work packages

Each package is done when its tests pass on macOS and Linux. The experiment scripts are the first version of those tests: each `PASS` line in the recorded results becomes an assertion.

| WP | Delivers | Acceptance | Spec | Hours |
|---|---|---|---|---|
| WP0 | Test harness: Rust helpers that build throwaway repositories and run the real `git`; CI on macOS and Linux once the repo is pushed | Ports of experiments E1, E2 and E3 run under `cargo test` | Testing | 4 |
| WP1 | `git.rs`, `repo.rs` | Inherited `GIT_DIR` and `GIT_INDEX_FILE` are ignored; `commit.gpgSign=true` and `user.useConfigOnly=true` do not break a commit; worktrees of a repo are listed with stable slugs | — | 3 |
| WP2 | `shadow.rs`, `snapshot.rs` steps 1 to 5 and 9 to 10, `wt-guard snap [path]` | Real index bytes and modification time unchanged; `git status` unchanged; untracked files captured; E9a same-second edit captured; E9b flagged files captured; E3c nested repo skipped and the rest captured; E3a mid-merge snapshot; unborn HEAD; split index; sparse checkout; large file skipped and reported | F1 | 6 |
| WP3 | `store.rs`: journal, dedupe key, `wt-guard ls` and `show`, `--json` | A second `snap` with nothing changed creates no ref; a commit with an unchanged working tree does create one (E2c); `ls` puts missing worktrees first | F3, F4 | 3 |
| WP4 | `vault.rs`: policy from decision D2, caps, manifest, copy | `.env` and files in an ignored `results/` saved with mode and content; `node_modules` never walked; caps enforced; skipped files listed; vault directory is 0700 | F2 | 5 |
| WP5 | `restore.rs`, `--dry-run` | After `git worktree remove --force`, after `rm -rf` plus prune, and after branch deletion plus `gc --prune=now`: files equal the originals, status equals the original, vault files are back; refuses a non-empty target | F4 | 4 |
| WP6 | `wt-guard hook claude` | Recorded real payloads for each event parse; a destructive command triggers a snapshot of the right worktrees; a harmless command returns in under 20 ms; any internal error exits 0 | F5 | 4 |
| WP7 | `registry.rs`, `init.rs`, `snap --all` | `init --dry-run` prints the exact settings change and timer unit; `init` twice changes nothing; existing hooks in the settings file are kept; a timer pass over 20 unchanged worktrees stays under 1 s of CPU | F5 | 4 |
| WP8 | Release build, Homebrew tap, README | Install from the tap on a clean macOS account; the README covers recovery with plain git and the limits in analysis 2.5 | — | 3 |

### 3.1 Status on 2026-12-24

| WP | State |
|---|---|
| WP0 test harness | Done. 181 tests under `cargo test`: 60 unit, 121 against real repositories. GitHub Actions runs them on macOS and Linux for every push and pull request, and checks that Rust 1.89 still builds the code |
| WP1 git runner, worktree model | Done |
| WP2 shadow index, snapshot | Done |
| WP3 list, show, dedupe | Done. No journal: refs and trailers are the record |
| WP4 vault | Done: `vault.rs`, `snap --no-vault`, an IGNORED column in `ls`, saved and left-out files in `show`. Vault content is removed by `gc`. Not built: a config file for the limits and the heavy-directory list, and the spec's warning when `remote.*.mirror` is set |
| WP5 restore | Done, vault files included. `--branch` always creates a new branch; it does not yet check out the original one |
| WP6 Claude Code hook | Done: `wt-guard hook claude`. Not built: the optional deny. `SubagentStop` is tested with made-up input only; the other events with recorded input |
| Cleanup (v0.2, item 1) | Done: `wt-guard gc`, section 2.4. The timer runs it once a day. Not built: settings for the schedule |
| WP7 registry, timer, `init` | Done, sections 2.6 and 2.7. The timer has its own command and is not part of `init`. Its systemd version is checked by `systemd-analyze verify` in CI but has not run under systemd. The CPU target is missed: see below |
| WP8 packaging | Not started |

To check that the tests guard what they claim to, I took 22 safeguards out of the code one at a time and ran the matching test. 19 have a test that fails without them; two of those tests had to be written or tightened first. Three have none:

- `--replace` in step 5, because `add -u` has normally removed the conflicting entry already.
- The two no-signing settings. `git commit-tree` in git 2.50 does not sign from config, so they are a precaution against a git that does.
- Ordering `ls` by ref name instead of commit time. The list arrives sorted by ref name, so the two orders agree in every test I could write.

The vault got the same check: 16 safeguards removed one at a time, 15 with a test that fails without them. Three of those tests had to be written first (a file already in place on restore, and an edit that keeps a file's size and modification time). The one without is the two-second rest before a hash is remembered. It matters on filesystems with one-second timestamps; on APFS the change time, which has nanoseconds and cannot be set back, already catches the edit.

The hook: 12 safeguards removed, all 12 with a failing test. It was also run by a real Claude Code 2.1.334 session, with a local stand-in for the model that asked for `git worktree remove --force`: the worktree was snapshotted before it was removed and restored afterwards with its `.env`. In one of three such runs the background `Stop` hook left no log line; the likely cause is that Claude Code was exiting. Building it exposed a vault bug: temporary names were unique per process, and a hook snapshots several worktrees in one process, so one worktree's ignored files could be lost or saved for another. That is fixed and has a test.

Which worktrees a command could reach was first guessed from every word of the command. On the first day of real use that went wrong: a command with `cd ..` in it that removed one small directory made the hook snapshot 19 other worktrees, 150 MB in 2.1 s. `reach.rs` replaced the guess. Replayed on the 55 destructive commands of the session that built this, the old code picked more than one worktree once (22 of them) and the new code never did; worktrees those commands had already deleted could not count. 25 safeguards removed, all 25 with a failing test. Still too wide: text that is only quoted, such as a commit message containing `rm -rf ..`, is read as if it were run.

Cleanup: 24 safeguards removed, all 24 with a failing test. In the first round two had none, and both only matter during a race: the lock a snapshot holds until its ref exists, and the check that a ref still points where it did when it was judged. Each now has a test with a git that pauses or interferes at that exact step. A test that runs snapshots and cleanups side by side did not catch the first one.

`init`: 24 safeguards removed, 23 with a failing test, one of those tests written afterwards. The one without is the comparison of the edited text with the edited value: it is there for a mistake in `json_edit.rs`, and no input is known that makes one. Claude Code 2.1.334 was then run with settings that only `init` had written, a path without wt-guard on it, and a local stand-in for the model that asked for `git worktree remove --force`. The worktree was snapshotted first and restored with its `.env`. The `Stop` hook again left no log line; `SessionEnd` did.

The timer: 24 safeguards removed, all 24 with a failing test, two of them after a test was extended. It was loaded into the real launchd on macOS 26 with its home and state in a scratch directory, and macOS started it at once and again ten minutes later. A round over 20 unchanged worktrees with 200 files each takes 3.2 s of CPU at load 16, nearly all of it starting git, so the target of 1 s from WP7 is missed; that is half a percent of one core over ten minutes. launchd runs it at low priority: the same round took 2.7 s by hand and 19.5 s from launchd at load 13. A hook that meets it waits for one worktree, about a second here, and after 4 s goes on without a snapshot of its own.

Cleanup of a repository with 2,001 snapshots, all loose refs, removed 1,827 in 2.8 s at load 10; with nothing to remove it took 0.08 s. One run, by hand.

Hook latency on the 50,000-file repository at load 13 (`experiments/bench/hook-latency.sh`), medians: a harmless command 4 ms, nothing changed 200 ms, a destructive command after an edit 226 ms, two edited worktrees 261 ms.

What the vault costs, alternating 15 runs with and without it on the same 50,000-file repository (load average 11 to 12, so every number is higher than in the table below): one file edited with no ignored files, 241 ms against 202 ms; one file edited with a `.env`, 200 ignored result files at rest and a 20,000-file `node_modules`, 180 ms against 158 ms. So 20 to 40 ms, nearly all of it git listing the ignored paths. The first snapshot that sees those 201 files took 572 ms. `experiments/bench/results-2026-12-24-vault-macos-arm64.txt` has the run.

Latency of the release build on a generated 50,000-file repository, on a machine that was busy with other work (load average 7 to 9), median of five runs. `experiments/bench/snap-latency.sh` reproduces it:

| Case | Before tuning | Now |
|---|---|---|
| Nothing changed | 310 ms | 107 ms |
| One file edited, clean tree | 446 ms | 139 ms |
| One file edited, 20 modified and 5 untracked | 477 ms | 154 ms |
| One file edited, 3,000 untracked files already saved | 586 ms | 147 ms |
| First snapshot of a worktree (seeds the shadow index) | 1,070 ms | 653 ms |
| First snapshot after 3,000 new files appear | 3,622 ms | 2,220 ms |
| `git status` on the same repository, for scale | 87 ms | 80 ms |

Three changes made the difference: starting the real git binary directly instead of through Apple's launcher (analysis 2.8), running independent git calls at the same time, and dropping three calls. The last two rows are git hashing and writing new files; plain `git add -A` took 1,780 ms for the same 3,000 files. Those cases will not meet a 200 ms budget, and they are why hook-triggered snapshots run in the background.

What the first version of this plan said and the code does differently: no `index.jsonl` journal; one external crate; the git runner forces five settings and has no timeouts of its own; step 5 uses `update-index --add --remove --replace` and reads git's "Ignoring path" lines; step 7 is new; ref names carry microseconds; the vault is one store per repository addressed by content, not a directory per snapshot, and its manifest is tab-separated text, not JSON; ids come from `git hash-object`, not a SHA-256 of our own.

MVP is done when, in addition:

- The deleter matrix passes: `git worktree remove --force`, `rm -rf`, `git clean -fdx`, `git reset --hard`, and a simulated purge of a worktree under a temp directory. (The first four pass now, along with `git checkout -- .`.)
- Latency is measured in CI on the generated 50,000-file repository and reported, with a budget of 200 ms p50 and 500 ms p95 for a snapshot that uses the shadow index. (Met on one macOS machine, measured by hand; see 3.1.)
- A week of use on real repositories shows no change to any index or working tree that wt-guard did not make through `restore`.

## 4. wt-guard v0.2

In priority order:

1. ~~Retention and `wt-guard gc`~~ Done, section 2.4.
2. Bundle capture for nested repositories and submodules (analysis W4, W5).
3. PATH shim for `git`, and `wt-guard rm` with quarantine and `undo`.
4. Hooks for Codex, Cursor and Gemini, after rechecking their formats.
5. `restore --files … --into`, `diff`, `export --bundle`.
6. MCP server.
7. `wt-guard doctor`: worktrees under temp directories, mirror remotes, and the option of a `reference-transaction` hook.
8. Restoring merge state from the saved unmerged listing.

## 5. sweepup v0.1

On macOS all of it is built except the sweep's timer (section 5.1). The MCP wrapper, A4, became a project of its own, `sweepup-mcp`; A1 to A3 were built and measured there and copied here.

One engine, two front ends. The engine holds the process table, the tracked set and the kill logic. `mcp` and `run` are thin layers over it.

| WP | Delivers | Acceptance |
|---|---|---|
| A1 | Process table on macOS and Linux: pid, parent, group, session, start time, command | Start time identifies a process across pid reuse in a simulated test |
| A2 | Tracker: descendants of a root, updated on fork and exit events, with a poll as fallback; environment-tag scan limited to processes not seen before | A fixture that double-forks, detaches and execs an Apple binary is in the tracked set |
| A3 | Kill escalation: grace, SIGTERM, SIGKILL, start time rechecked before every signal, several passes until the set is empty | An untagged decoy with the same command line is never signalled |
| A4 | `mcp -- <server>`: stdio passed through, hang-up and parent exit watched separately | An `npx`-style wrapper chain with a detached grandchild leaves no processes after the client is killed with SIGKILL |
| A5 | Ledger v1, written atomically | It survives being written and read; one with a missing field or another version is not acted on |
| A6 | `run -- <agent>`: tag, detached monitor, exec; systemd scope on Linux | Exit code, Ctrl-C, Ctrl-Z and window resize behave as without the launcher; the leaker fixture leaves no tracked process 10 s after the agent exits |
| A7 | `clean`, and a timer for it | After the agent and monitor are both killed, the next one clears recorded survivors and touches nothing else |

The Docker shim, `attach --from-hook` and the idle report stay in v0.2 as in the spec. `ps` is built already, because the ledger has all it needs.

### 5.1 Status on 2026-12-25

| WP | State |
|---|---|
| A1 to A3 | Done on macOS. Linux is not started |
| A4 | Done, in `sweepup-mcp` |
| A5 | Done, without a JSON Schema |
| A6 | Done on macOS. Ctrl-C, Ctrl-Z, resizing, the exit code and closing the window were compared with and without the launcher in a real terminal |
| A7 | `clean` is done, and every `run` does the same. A timer is not |

How it works, where that differs from the spec:

- **Topology (D5).** `run` starts a step in between, which leaves the terminal's session, starts the watcher and exits. `run` collects it, waits for the watcher to say it is ready, and then becomes the agent. The agent therefore has the pid the shell started, and no child it does not know.
- **Descent, not tags, decides.** macOS keeps the unique id of the process that forked each process, and that survives the parent's exit. A process belongs to the session when its original parent does. The environment variable `SWEEPUP_SESSION` is a second way in, used in a sweep and when a session ends, and again each time one of the processes being stopped has gone: on a slow machine it can miss how a process was started. It counts only for orphans, processes whose own parent has exited, because `open` hands the variable to the apps it opens. macOS hides the environment of Apple's own programs, so it cannot be the only way in.
- **Alive means the agent's process is alive.** The ledger has its pid, unique id and start time. There is no heartbeat, so a Mac that was asleep cannot make a session look dead.
- **A restart** is recognised by the kernel's boot id. Nothing from before it is signalled.
- **If the watcher cannot start,** the agent runs without it and the person is told.
- **wt-guard is never stopped,** because it may be saving the agent's last work at that moment.

Measured on an Apple Silicon Mac: starting takes 9 ms longer, the watcher uses 1.5 MB and no measurable CPU while idle, and 0.45 s of CPU for 2,000 commands.

The name (D1) was chosen on 2026-12-26: `agentscope` became `sweepup`, because a well-known agent framework has the old name. `mcp-tether` became `sweepup-mcp`, because an older project with that name does the same job.

Open: a real agent session, Linux, and a timer for `clean`.

## 6. M0 items still open

| Item | How | Blocks |
|---|---|---|
| Real Claude Code hook payloads | A scratch session with a hook that writes stdin to a file, for each event in 2.5; keep the files as fixtures | WP6 |
| Do settings hooks fire in Desktop and background sessions? | The same hook, run from each surface | The claim that hook triggers cover Desktop |
| Can a hook entry filter on the command? | Hooks reference | WP6 design |
| Commit signing and inherited `GIT_*` variables | Done: two tests | — |
| Git LFS | Install git-lfs; snapshot a large tracked file; run `git lfs prune`; restore | README limits |
| macOS privacy prompt | Not needed while the timer stays out of the protected folders. To go into them: a timer run against a repository under `~/Documents` with an unsigned build | — |
| Name availability (decision D1) | Looked up on 2026-12-26: `sweepup`, `sweepup-mcp` and `wt-guard` are free on crates.io and in Homebrew. Another small project on GitHub is called wt-guard. Not looked up: domains, trademarks | Any public release |
| Linux | Run the experiment suite in a container; systemd tests in CI | sweepup |

## 7. Risks to watch

- **Vendor pace.** Claude Code changes worktree and hook behaviour often. Recheck its changelog before each release and drop anything a vendor has fully taken over. Gitignored files and deleters from other vendors are the parts least likely to be absorbed.
- **Trust.** One report of wt-guard changing an index or working tree would cost more than any feature gains. The property tests in WP2 run on every change.
- **Ref growth.** `wt-guard gc` thins the refs, but only when someone runs it. The week of own use in step 3 is where to measure how fast they grow and whether the schedule is right.
