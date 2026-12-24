# Implementation plan

Written 2026-12-24. It follows [analysis.md](analysis.md) and replaces the algorithm and milestones in [the spec](spec/research-2026-12.md) where they differ. wt-guard is planned in detail. agentscope is outlined, and gets its detailed plan once wt-guard's MVP has shipped and decisions D1 and D5 are made.

Sections 2.1, 2.2 and 2.5 describe the code as built on 2026-12-24. Section 3.1 says which work packages are done and where the code departs from the first version of this plan.

The effort figures are my estimates, not measurements.

## 1. Order of work

| Step | What | Effort |
|---|---|---|
| 1 | Finish M0: the items in section 6, and decisions D1 to D4 | 1 evening |
| 2 | wt-guard MVP: work packages WP0 to WP8 | about 36 h, so 3 weekends |
| 3 | Use it on your own repositories for a week; tune retention and budgets | — |
| 4 | wt-guard v0.2 (section 4) | about 2 weekends |
| 5 | agentscope v0.1, MCP wrapper first (section 5) | about 3 weekends |

The spec estimated 16 to 20 hours for the MVP. The extra is the test harness and the fixes from the analysis, and they are what make the tool safe to trust.

## 2. wt-guard: revised design

### 2.1 Rules that hold everywhere

- wt-guard writes to a repository in two places only: new objects, and refs under `refs/agent-backup/`. Shadow indexes, locks and temp files live under `${XDG_STATE_HOME:-~/.local/state}/wt-guard/repos/<repo-id>/`, where `<repo-id>` is a hash of the real path of the common git directory.
- Refs and the trailers of the snapshot commits are the only record of snapshots. There is no separate journal that could be lost or fall out of step.
- Every git invocation goes through one function (`git.rs`). It removes the variables that bind git to another repository, index or config (the list `git rev-parse --local-env-vars` prints), sets `GIT_OPTIONAL_LOCKS=0` and wt-guard's own author and committer identity, and forces five settings: `core.hooksPath=/dev/null` so the user's hooks do not run for wt-guard's plumbing, `core.splitIndex=false`, `core.fsmonitor=false`, `core.safecrlf=false` and `commit.gpgSign=false`. `git commit-tree` also gets `--no-gpg-sign`. Timeouts are not built yet; they come with the hook entry in WP6.
- wt-guard never deletes user data and never writes to the real index or the working tree, except in `restore`, and there only into a directory that is new or empty.
- Anything a snapshot leaves out is named in its output and in the snapshot's message. Nothing is dropped without a word.
- A hook never fails the agent. Any internal error exits 0 and is written to a log file. The only non-zero exit is a deny the user opted into. (WP6, not built.)

### 2.2 Snapshot algorithm

This replaces spec section 2.7, steps 1 to 8. Steps marked WP4 are designed and not built.

1. **Lock** per worktree, without waiting. If the lock is busy, another snapshot is already running, so skip. (The timer will wait up to 2 s; WP7.)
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
8. **Vault manifest** (WP4). `git ls-files -z --others --ignored --exclude-standard --directory`. Drop collapsed directories that match the exclude list, walk the others, apply the vault policy and caps, and hash each selected file. Reuse the previous hash when size, modification time and inode are unchanged.
9. **Dedupe.** The key is a 128-bit fingerprint of HEAD, branch, I (or the unmerged listing), W, the in-progress state and the skipped list, and later the vault manifest. It is stored as the `Wt-Guard-Key` trailer. If it equals the key of the last snapshot, stop here, unless `--force` was given.
10. **Vault copy** (WP4) into `…/vault/<snap-id>/` with mode 0700: clone or reflink when the volume allows, otherwise copy.
11. **Commits.** `I_c = commit-tree I -p HEAD`, with `MERGE_HEAD` and similar as extra parents of `I_c` so the other side of an operation stays reachable. Without an I, `I_c` carries HEAD's tree and the `Index-State` trailer says why. The count of changed files and the count of commits ahead of upstream are computed beside it. Then `S = commit-tree W -p HEAD -p I_c`. S never gets a third parent, because `git stash` would read it as untracked files. S's message lists what was not captured, then the trailers: `Wt-Guard-Version`, `Worktree`, `Branch`, `Head`, `Index`, `Index-State`, `In-Progress`, `Trigger`, `Session`, `Ahead`, `Changed`, `Skipped`, `Wt-Guard-Key`.
12. **Ref.** `git update-ref refs/agent-backup/<wt-slug>/<UTC time with microseconds>-<short id> S`, created only if absent. The microseconds keep several snapshots taken within one second in order. If S is the very commit the last snapshot already points at, no second ref is made.

The parent order in step 11 is the same as a stash commit's. That is why `git stash apply <S>` and `git worktree add <dir> <S>` restore a snapshot without wt-guard (experiment E3f, and a test).

### 2.3 Restore

Verified in experiment E2a.

1. Refuse unless the target does not exist or is empty.
2. `git worktree add --detach --no-checkout <to> <S^1>`. For a snapshot taken on an unborn HEAD, create an orphan worktree.
3. `git read-tree -u --reset S^{tree}` puts W in the working tree.
4. `git read-tree I_c^{tree}` puts the index back to its staged state without touching files.
5. Copy the vault files, checking each hash, and never replacing an existing file that differs.
6. Create branch `wt-restored/<name>`, or check out the original branch with `--branch` when it still exists at `S^1` and is not checked out elsewhere.
7. Print what was restored and what the snapshot had skipped: nested repositories, large files, and merge state.

`restore --files … --into <dirty worktree>` and `export --bundle` stay in v0.2.

### 2.4 Triggers

| Trigger | Mode | Notes |
|---|---|---|
| Timer, every 10 minutes | `wt-guard snap --all` over the registry | The only cover for cleanup that runs inside a vendor's process. A launchd agent on macOS, a systemd user timer on Linux |
| Claude `SessionStart` | Background (`"async": true`) | Seeds the shadow index so later snapshots are fast; registers the repository |
| Claude `Stop`, `SubagentStop` | Background | One snapshot per agent turn |
| Claude `SessionEnd` | Foreground, short | Last chance before exit cleanup |
| Claude `PreToolUse` on Bash | Foreground, when the command matches the destructive list | Snapshots the worktree containing the working directory, plus every registered worktree whose path or parent directory appears in the command. May wait up to 10 s, because the command about to run destroys data |

A repository is registered the first time a hook fires in it or `wt-guard snap` runs in it. `wt-guard repos` lists and removes entries.

### 2.5 Module layout

```
crates/wt-guard/src/
  main.rs       command-line parsing and exit codes
  git.rs        the only code that starts git: which binary, environment, identity, forced config
  repo.rs       worktree discovery, slugs, state paths
  shadow.rs     shadow index: seed, normalise flags, discard rules
  snapshot.rs   the algorithm in 2.2
  store.rs      reading snapshots back from refs and trailers
  restore.rs    the flow in 2.3
  error.rs      one error type that carries a message for the user
  util.rs       UTC timestamps, fingerprints, JSON string escaping
crates/wt-guard/tests/
  common/       throwaway repositories, a sealed environment, the real git and the real binary
  snapshot.rs   31 tests
  restore.rs    11 tests
crates/session/src/
  lib.rs        state paths; later session ids and hook payload types shared with agentscope

Not built yet:
  vault.rs        policy, manifest, clone or copy (WP4)
  hook/claude.rs  payload parsing, destructive-command matcher, optional deny (WP6)
  registry.rs     registered repositories (WP7)
  init.rs         settings merge with a diff preview; timer units (WP7)
```

The workspace has no external crates so far. Argument parsing, JSON output, UTC dates, name hashes and file locks (in the standard library since Rust 1.89) are small hand-written pieces. I did that so the first slice would build without downloading anything I had not asked you about. It stops being the better choice at WP6, which has to parse JSON from Claude Code, and at WP4 and WP7, which read a config file: `serde_json` and `toml` are the candidates, and `clap` if the hand-written argument parser grows. Git is always the installed `git` binary, never a library, so behaviour matches what the user's own git does.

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
| WP0 test harness | Done. 55 tests under `cargo test`: 13 unit, 42 against real repositories. No CI yet, because the repository has no remote. macOS only so far |
| WP1 git runner, worktree model | Done |
| WP2 shadow index, snapshot | Done, without the vault steps |
| WP3 list, show, dedupe | Done. No journal: refs and trailers are the record |
| WP4 vault | Not started. Gitignored files such as `.env` are not saved yet |
| WP5 restore | Done, without vault files. `--branch` always creates a new branch; it does not yet check out the original one |
| WP6, WP7, WP8 | Not started: no hook entry, no timer, no `init`, no packaging |

To check that the tests guard what they claim to, I took 22 safeguards out of the code one at a time and ran the matching test. 19 have a test that fails without them; two of those tests had to be written or tightened first. Three have none:

- `--replace` in step 5, because `add -u` has normally removed the conflicting entry already.
- The two no-signing settings. `git commit-tree` in git 2.50 does not sign from config, so they are a precaution against a git that does.
- Ordering `ls` by ref name instead of commit time. The list arrives sorted by ref name, so the two orders agree in every test I could write.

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

What the first version of this plan said and the code does differently: no `index.jsonl` journal; no external crates yet; the git runner forces five settings and has no timeouts yet; step 5 uses `update-index --add --remove --replace` and reads git's "Ignoring path" lines; step 7 is new; ref names carry microseconds.

MVP is done when, in addition:

- The deleter matrix passes: `git worktree remove --force`, `rm -rf`, `git clean -fdx`, `git reset --hard`, and a simulated purge of a worktree under a temp directory. (The first four pass now, along with `git checkout -- .`.)
- Latency is measured in CI on the generated 50,000-file repository and reported, with a budget of 200 ms p50 and 500 ms p95 for a snapshot that uses the shadow index. (Met on one macOS machine, measured by hand; see 3.1.)
- A week of use on real repositories shows no change to any index or working tree that wt-guard did not make through `restore`.

## 4. wt-guard v0.2

In priority order:

1. Retention and `wt-guard gc`, with the thinning schedule from decision D6. It never deletes the newest snapshot of a worktree.
2. Bundle capture for nested repositories and submodules (analysis W4, W5).
3. PATH shim for `git`, and `wt-guard rm` with quarantine and `undo`.
4. Hooks for Codex, Cursor and Gemini, after rechecking their formats.
5. `restore --files … --into`, `diff`, `export --bundle`.
6. MCP server.
7. `wt-guard doctor`: worktrees under temp directories, mirror remotes, and the option of a `reference-transaction` hook.
8. Restoring merge state from the saved unmerged listing.

## 5. agentscope v0.1: outline

Before starting: decisions D1 (name) and D5 (launcher topology), and one experiment on whether macOS reports forks of processes that are not the watcher's children.

One engine, two front ends. The engine holds the process table, the tracked set and the kill logic. `mcp` and `run` are thin layers over it.

| WP | Delivers | Acceptance |
|---|---|---|
| A1 | Process table on macOS and Linux: pid, parent, group, session, start time, command | Start time identifies a process across pid reuse in a simulated test |
| A2 | Tracker: descendants of a root, updated on fork and exit events, with a poll as fallback; environment-tag scan limited to processes not seen before | A fixture that double-forks, detaches and execs an Apple binary is in the tracked set |
| A3 | Kill escalation: grace, SIGTERM, SIGKILL, start time rechecked before every signal, several passes until the set is empty | An untagged decoy with the same command line is never signalled |
| A4 | `mcp -- <server>`: stdio passed through, hang-up and parent exit watched separately | An `npx`-style wrapper chain with a detached grandchild leaves no processes after the client is killed with SIGKILL |
| A5 | Ledger v1 and its JSON Schema, written atomically | The example in the spec validates |
| A6 | `run -- <agent>`: tag, detached monitor, exec; systemd scope on Linux | Exit code, Ctrl-C, Ctrl-Z and window resize behave as without the launcher; the leaker fixture leaves no tracked process 10 s after the agent exits |
| A7 | `sweep --owner-gone` and its timer | After the agent and monitor are both killed, the next sweep clears recorded survivors and touches nothing else |

A1 to A4 make a shippable MCP wrapper, which is the piece the spec keeps if the launcher does not find users. Build those first and release them alone.

`ps` accounting, the Docker shim, `attach --from-hook` and the idle report stay in v0.2 as in the spec.

## 6. M0 items still open

| Item | How | Blocks |
|---|---|---|
| Real Claude Code hook payloads | A scratch session with a hook that writes stdin to a file, for each event in 2.4; keep the files as fixtures | WP6 |
| Do settings hooks fire in Desktop and background sessions? | The same hook, run from each surface | The claim that hook triggers cover Desktop |
| Can a hook entry filter on the command? | Hooks reference | WP6 design |
| Commit signing and inherited `GIT_*` variables | Done: two tests | — |
| Git LFS | Install git-lfs; snapshot a large tracked file; run `git lfs prune`; restore | README limits |
| macOS privacy prompt | Timer run against a repository under `~/Documents` with an unsigned build | WP7, WP8 |
| Name availability (decision D1) | `cargo search`, `brew search`, a domain lookup for each candidate | Any public release |
| Linux | Run the experiment suite in a container; systemd tests in CI | agentscope |

## 7. Risks to watch

- **Vendor pace.** Claude Code changes worktree and hook behaviour often. Recheck its changelog before each release and drop anything a vendor has fully taken over. Gitignored files and deleters from other vendors are the parts least likely to be absorbed.
- **Trust.** One report of wt-guard changing an index or working tree would cost more than any feature gains. The property tests in WP2 run on every change.
- **Ref growth.** Until retention ships in v0.2, a busy repository accumulates refs. The week of own use in step 3 is where to measure it.
