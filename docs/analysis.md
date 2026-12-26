# Analysis of the wt-guard and agentscope specs

agentscope was renamed to **sweepup** on 2026-12-26 (decision D1). This document and the spec keep the name they were written with.

Written 2026-12-24 against [the research spec](spec/research-2026-12.md). Where this file and the spec disagree, this file is the later word.

**Evidence used**

- Experiments in [`experiments/m0`](../experiments/m0), run on macOS 26.6.2 (arm64) with git 2.50.1. Recorded output: [`results-2026-12-24-macos-arm64.txt`](../experiments/m0/results-2026-12-24-macos-arm64.txt). The machine was busy during every run (load average around 15), so timings are indicative, not benchmarks. A second run taken under heavier load is kept beside it.
- Claude Code documentation at code.claude.com, read on 2026-12-24 through a fetch tool that summarises pages. The facts in section 3 are therefore docs-derived but not checked word for word.
- Nothing was tested on Linux or Windows, and git-lfs is not installed on this machine.

## 1. Verdict

1. **The build order stands: wt-guard first.** Its core claim holds. A snapshot taken through a temporary index left the real index byte-identical and survived `git worktree remove --force`, `rm -rf`, branch deletion, reflog expiry and `git gc --prune=now`. Restore reproduced the deleted worktree byte for byte, including which changes were staged.
2. **The snapshot algorithm in spec section 2.7 cannot be implemented as written.** Testing found five ways it silently saves the wrong content or loses commits, and two ways it takes no snapshot at all. Each has a cheap fix, and section 2 lists them. The corrected algorithm is in [plan.md](plan.md).
3. **The spec's method misses its own latency budget.** A full snapshot of a 50,000-file repository took about 330 ms against a 150 ms p50 target, and about 850 ms once an agent had generated 3,000 untracked files. Keeping a persistent shadow index per worktree brings the expensive step to about 120 ms in both cases.
4. **agentscope needs three design changes on macOS, and a new name.** An environment tag is invisible on Apple's own binaries, so the tag sweep is a weaker backstop than the spec assumes. The MCP wrapper can pass stdio straight through instead of relaying it. The launcher is simpler and safer if it execs the agent and leaves a detached monitor behind. "AgentScope" is already the name of a well-known open-source agent framework.

## 2. wt-guard: what testing changes

### 2.1 Silent data loss in the algorithm as specified

| # | What the spec says | What happens | Fix | Evidence |
|---|---|---|---|---|
| W1 | `cp $GIT_DIR/index $T` | An edit that keeps the file size and lands in the same second as the last `git add` is left out of the snapshot. The copy gets a new modification time, which switches off git's check for entries that changed too soon after the index was written | Copy the index and keep its modification time (nanoseconds included) | E9a: plain `cp` stored `b2` while the disk held `b3`; `cp -p` stored `b3` |
| W2 | Step 4: skip when W and the vault manifest match the last snapshot | When the agent commits its work, the working tree is unchanged, so the snapshot is skipped and the new commit is anchored by nothing. Delete the worktree and branch, and the commit is gone | The dedupe key must include HEAD, the branch name and the index tree | E2c: the commit could not be found after removal and gc |
| W3 | `git add -A` on the copied index | Files flagged `skip-worktree` or `assume-unchanged` are saved in their committed version, not the edited one. People use these flags for local config changes, which is the local state the tool exists to save | In the copy only, clear `assume-unchanged` everywhere and `skip-worktree` where the file exists on disk | E9b: snapshot held `default`; after clearing the flags it held the local edits, and the real index kept its flags |
| W4 | "Submodules: snapshot each … with its own refs in the submodule's git dir" | For a linked worktree the submodule's git dir is inside the worktree's admin directory (`.git/worktrees/<name>/modules/…`). `git worktree remove --force` deletes it, with any ref stored there. Unpushed submodule commits are not in the superproject either | Store submodule and nested-repo recovery data outside the worktree: a `git bundle` of unpushed commits plus the dirty state, kept in the vault | E10 |
| W5 | Not covered | A repository cloned or created inside the worktree is recorded as one commit id. None of its files are saved, and its own `.git` is deleted with the worktree | Same as W4. Until that ships, record the nested repo in the snapshot metadata and show it in `wt-guard ls` as not captured | E3b |

### 2.2 No snapshot at all

| # | Cause | Effect | Fix | Evidence |
|---|---|---|---|---|
| W6 | A directory inside the worktree that has been `git init`-ed but has no commits | `git add -A` exits with "does not have a commit checked out". The whole worktree gets no snapshot, and the fail-open rule hides it | Stop using `git add -A`. Use `git add -u`, then list untracked paths with `git ls-files -o`, filter them, and add the accepted ones with `git update-index --add --stdin`. Nested repos show up in the list as entries ending in `/` and are skipped and reported | E3c, E11 |
| W7 | `user.useConfigOnly=true` with no identity, or a host where git cannot guess one | `git commit-tree` fails | Always pass wt-guard's own author and committer identity in the environment | E3d |

Two related hazards come from git's documentation and were not tested here. They need a test each:

- `git commit-tree` honours `commit.gpgSign`. With signing on, every snapshot would try to sign, and could prompt for a key or hang. Pass `--no-gpg-sign`.
- A hook can inherit `GIT_DIR`, `GIT_WORK_TREE` or `GIT_INDEX_FILE` from the process that started it. wt-guard must clear inherited `GIT_*` variables before it runs git, or it could write to the real index.

The split add in W6 also gives a place to enforce a size cap on untracked files. The spec caps only the vault. Without a cap on the snapshot side, a 2 GB untracked file is hashed and compressed into the object database inside a hook. In E11 the split add skipped a 3 MiB file and two nested repos, reported all three, and produced the same tree as `git add -A` on an ordinary worktree, at the same speed.

### 2.3 Merge conflicts

`git write-tree` fails on an index with unmerged entries, so the spec's index tree cannot be built while a conflict is open (E3a). The working-tree snapshot still succeeds and holds the files with their conflict markers. For the MVP: when the index cannot be written, record that, save the `git ls-files -u` output and the in-progress state (`MERGE_HEAD`, rebase directories) as metadata, and say in `restore` that the files are back but the merge state is not. The other side of the merge must stay reachable, so `MERGE_HEAD` becomes an extra parent of the index commit. It must not become a third parent of the snapshot commit, because `git stash` reads a third parent as untracked files.

### 2.4 Performance

Medians of five runs on a 50,000-file repository, after subtracting about 17 ms of timer overhead. The shell prototype spawns more processes than the Rust tool will, so these are upper bounds for the same method.

| Working tree | Full snapshot, fresh index copy (spec) | W tree only, fresh copy | W tree only, persistent shadow index |
|---|---|---|---|
| Clean | 330 ms | — | — |
| 20 modified, 5 untracked | 400 ms | 250 ms | 110 ms |
| Plus 3,000 untracked files | 855 ms | 750 ms | 120 ms |

For scale, `git status` alone took about 70 ms on the same tree. Three conclusions:

- **Keep a shadow index per worktree.** A fresh copy forgets everything it hashed, so every snapshot re-hashes every dirty and untracked file. That cost grows with the size of the agent's uncommitted work, which is largest when a snapshot matters most. A shadow index that persists between snapshots only hashes what changed since the last one.
- **`core.untrackedCache` does not help.** With it on, the heavy case still took about 690 ms, because `git add` does not use that cache. The spec's budget assumed it would.
- **Restate the budget.** With a shadow index, expect roughly 150 to 200 ms p50 at 50,000 files, with git's own pass over the tracked files as the floor. Hooks fire while agents are working, so the machine is usually loaded. Under heavier load the same runs took two to five times longer. Budgets should be measured on a busy machine.

Shadow index rules: seed it with a copy that keeps the modification time (W1), normalise the flags (W3), let only git write it, and do not keep it between snapshots when sparse checkout is on, because its skip-worktree bits would go stale.

Listing ignored files for the vault has the same shape. The spec's command returned 40,005 entries with a `node_modules` directory present. Adding `--directory` returned 7, three times faster (E6). The tool should list with `--directory`, skip collapsed directories that match the exclude list, and walk only the rest.

### 2.5 What "restore reproduces files byte-identical" can promise

It holds for file content and for the executable bit and symlinks (E1, E2a). It does not hold for:

- Files that git converts on the way in. With `core.autocrlf=true`, a file with mixed line endings came back different (E3j). The same applies to any clean or smudge filter.
- Things git does not store: permission bits other than executable, empty directories, modification times, extended attributes and hard links.

The acceptance test for F4 should say so, and the README should too. A `.env` file with mode 0600 comes back from the vault with its mode, because the vault copies files directly. A tracked or untracked file that goes through git does not.

### 2.6 Refs and retention

- Timestamps to the second collide when two triggers fire together. Append the short commit id to the ref name. The prototype does.
- "Keep every snapshot for 7 days" is unbounded for a busy worktree, since every agent turn and every timer tick that sees a change adds a ref. I recommend thinning: everything for 24 hours, one per hour for 7 days, one per day for 30 days, and never fewer than the last 20. This is a judgement call to tune after a week of real use.

### 2.7 What held up

| Spec claim | Result |
|---|---|
| A temp-index snapshot does not touch the index or working tree | Confirmed: index bytes, index modification time, `git status` output and the top level of `.git` were all unchanged (E1) |
| Snapshots survive directory-level deleters and gc | Confirmed (E2a, E2b) |
| No git hook fires on `git worktree remove` | Confirmed, and also none on `git worktree prune` or `git clean -fdx` (E4). The PATH shim is needed |
| A locked worktree needs `--force` twice | Confirmed (E3g) |
| Unborn HEAD, split index, sparse checkout | All handled (E3h, E3e, E3i) |

Two findings the spec did not have:

- **A snapshot can be restored with plain git.** `git stash apply <snapshot>` and `git worktree add <dir> <snapshot>` both worked (E3f). The README can promise that recovery does not depend on wt-guard being installed, which matters for a tool people must trust with their work.
- **The `reference-transaction` hook fires before `git branch -D`, `git stash drop` and `git reset --hard` take effect** (E4). It is a way to anchor commits that are about to become unreachable without a PATH shim. It needs a hook installed in each repository, which conflicts with tools that own `core.hooksPath`, so it is an option for later, not the MVP.

### 2.8 Found while building the core

Three more results, from writing and profiling the code on 2026-12-24. Each has a test.

| # | Finding | Evidence | Fix in the code |
|---|---|---|---|
| W8 | `git update-index --add` leaves out a path it considers unsafe, prints `Ignoring path <path>` on standard error, and exits 0. A symlink named `.gitmodules` is one such path. A snapshot built on the exit code alone would be missing the file and say nothing | Probe: a batch of three paths with the symlink in the middle returns 0 and adds two | The line is read and the path reported as "refused by git" |
| W9 | Commit times are whole seconds and the spec's ref names were too. With several snapshots in one second, "the latest snapshot" was whichever commit id sorted last. Nothing was lost, but one duplicate snapshot was taken and `ls` showed them in a random order | Seen in the profiling run: five snapshots at the same second, the one named latest held the oldest content | Ref names carry microseconds |
| W10 | On macOS without Homebrew git, `git` is Apple's launcher at `/usr/bin/git`. It looks up the developer directory on every call, which costs 15 to 20 ms: 28 ms for `git --version` through the launcher against 5 ms for the binary behind it. A snapshot made 11 to 16 git calls, so the launcher was more than half its time | Timed, 30 runs each | wt-guard asks the launcher once where the real git is and remembers it in its state directory, keyed on the selected developer directory |

W10 applies to agentscope as well, and to any hook that shells out to git.

## 3. wt-guard: Claude Code integration

From the documentation, as summarised by the fetch tool. Confirm the exact wording, and capture real hook payloads as test fixtures, before building on any row.

| Topic | Spec | Documentation says | Consequence |
|---|---|---|---|
| Background hooks | `wt-guard hook claude --async` | A command hook takes `"async": true` in its settings entry | Use the setting for `Stop` and `SubagentStop`. wt-guard does not need to detach itself |
| Blocking a Bash command | Exit code 2 | Exit 2 works. The current form is JSON with `hookSpecificOutput.permissionDecision: "deny"` | Use the JSON form for the optional deny policy |
| `SessionEnd` reasons | Six, including `bypass_permissions_disabled` | `clear`, `resume`, `logout`, `prompt_input_exit`, `other` | Treat the reason as free text |
| `WorktreeCreate` | A way to control creation | It replaces Claude Code's own `git worktree add`, and `.worktreeinclude` is not processed when it does | Do not install it. Changing how worktrees are made is a side effect a "cannot hurt you" tool should not have |
| `WorktreeRemove` | Conflicting sources | Fires only for worktrees a `WorktreeCreate` hook made. A non-zero exit stops removal only if the directory still exists | Not usable for worktrees Claude Code makes itself |
| `cleanupPeriodDays` | Unsure whether it governs the worktree sweep | Default 30, and the same cutoff applies to orphaned worktrees | Resolves the spec's open assumption |
| Where hooks run | Desktop app does not run the worktree hooks | Settings hooks run in the terminal, IDE extensions, the Desktop app and subagents. Not confirmed for background sessions. Hooks wait until the folder is trusted. Cloud sessions do not read `~/.claude/settings.json` | If this holds in practice, the hook triggers reach Desktop sessions, where most incidents are. It is on the M0 list in the plan. The timer remains the only cover for in-process cleanup |
| Gitignored files | Lost at exit by design | Confirmed: gitignored files "don't count" at exit | The vault is the part no vendor path covers |

Worth checking in the same pass: whether a hook entry can carry a condition that narrows `PreToolUse` to destructive commands, so most Bash calls never start wt-guard; and the `CwdChanged` and `FileChanged` events, which appear in the event list and might be cheaper snapshot triggers than a file watcher.

One macOS risk is expected but untested. A program started by launchd that reads a repository under `~/Documents`, `~/Desktop`, `~/Downloads` or iCloud Drive triggers a privacy prompt in that program's name, and a binary without a stable signature can be asked again after each upgrade. If that holds, signing moves from "optional" in the spec to required before a public release. Your own repositories are under `~/Developer`, which is not a protected folder.

## 4. agentscope: what testing changes

### 4.1 The environment tag is invisible on Apple's binaries

| Process shape | Tag readable from outside? |
|---|---|
| Third-party binary started with the tag (python3) | Yes |
| Forked child that never called exec | Yes |
| `setsid` plus double-fork daemon, now a child of launchd | Yes |
| Apple binary started with the tag (`/bin/sleep`) | **No** |
| Daemon that then execs an Apple binary | **No** |
| Child started with a scrubbed environment | No, as expected |

Source: E7. The spec lists "platform binaries hide their env" as a limit. The test shows what it costs: a tagged `/bin/sh`, `/usr/bin/ssh`, `/usr/bin/tail` or `/bin/sleep` that has detached from the session cannot be found by ancestry or by tag. Node, Python from Homebrew or uv, and browsers are third-party binaries, so they should stay visible, and those are most real leaks. Only python3 was tested, and the spec notes that some apps hide their environment too.

Consequences:

- The ledger must record a process while it is still a descendant. A double fork finishes in milliseconds, so polling every 2 seconds will miss it. The tracker should rescan a tracked process's children when the kernel reports that it forked, not only on a timer. Whether macOS delivers fork notifications for processes that are not the watcher's children is a first experiment for agentscope.
- Acceptance test A2 needs a fixture whose daemon execs an Apple binary. With polling alone it will fail.
- Scanning every process's environment cost 60 to 145 ms for about 650 processes through `ps`. Doing that every 2 seconds would break the 1% CPU budget. Scan only processes not seen before, keyed by pid and start time.

### 4.2 The MCP wrapper does not need to relay stdio

Spec A1 has the wrapper relay stdin and stdout. In E8 the wrapper let the server inherit both and only watched its own stdin for hang-up. The server received every message, and the wrapper saw the hang-up both when the client closed the pipe and when the client was killed with SIGKILL. That removes a copy on every message and means a wrapper bug cannot corrupt the protocol stream. On macOS this needs kqueue. `poll` with an empty event mask reported nothing in either case. Linux needs its own check.

Three additions to A1:

- Watch the parent's exit as a separate signal. End-of-file only arrives when every process holding the write end of the pipe has gone, and a sibling that inherited it can keep it open indefinitely.
- On end-of-file, give the server its grace period to exit by itself first, then SIGTERM, then SIGKILL. That is the order the MCP stdio shutdown uses. The spec sends SIGTERM at once.
- Killing the process group is not enough. Servers that start a browser commonly put it in its own group. The wrapper needs the same descendant tracking as `run`, so both commands should share one containment engine, with `mcp` as the smaller front end. Since `mcp` is also the piece the spec would keep if the launcher fails, build it first.

### 4.3 Launcher topology

The spec's macOS launcher forks the agent into a new process group, hands it the terminal with `tcsetpgrp`, and forwards signals. That is a small job-control shell. It has to get Ctrl-Z, background writes to the terminal, window-size changes and exit codes right, and each is a way to break "zero change to the agent's behaviour".

The alternative is to set the tag, start a detached monitor in its own session that watches the agent's pid, and then exec the agent in place. The agent is then the process the shell started, so the terminal, signals and exit code are untouched. The monitor is outside the session, which is the lesson the spec takes from GitHub Actions, and it survives the terminal closing. The costs are that the ledger cannot record the agent's exit code, and that the Linux fallback without systemd still needs a parent process, since a subreaper has to be an ancestor. I recommend exec-plus-monitor on macOS and with systemd scopes on Linux, and the parent model only for that fallback.

Under either design, define a session as alive while the agent's root process (pid and start time) is alive. Heartbeats go stale for every session at once when a laptop wakes from sleep, so heartbeat age must never be enough on its own to trigger a kill. The spec's rule already requires both conditions and should stay that way.

### 4.4 The name

AgentScope is an existing open-source multi-agent framework, published as `agentscope` on PyPI. I am stating that from memory and did not look it up today. The environment variable prefix, the Docker label, the systemd unit names and the schema URL are a public protocol, and the plan is for other tools to adopt them. Renaming after that is expensive, so choose the final name before v0.1. Until then the code should keep every such string in one module.

## 5. The shared crate

What the two tools share in practice is small: parsing each agent's hook payload, the session id, and the state paths. The ledger types belong to agentscope until wt-guard needs more than the `AGENTSCOPE_SESSION` variable. `cargo install wt-guard` will require the shared crate to be published as well, under a name less generic than `session`. The package is called `agent-session` for now.

## 6. Decisions for you

| # | Decision | Recommendation |
|---|---|---|
| D1 | Names. `agentscope` collides (4.4), and is now `sweepup`. `agent-session` and the repo name `agent-guard` are unchecked | Rename agentscope before v0.1. Check crates.io, Homebrew and a domain for each candidate; I did not send the names to any registry |
| D2 | Vault policy. The spec saves ignored files that match an allowlist | Save every ignored file under the size caps except known heavy directories, allowlist first, and show what was skipped in `wt-guard ls`. **Decided 2026-12-24 and built this way**; the list of what was left out is in `wt-guard show`, and `ls` has the count of saved files. The spec's own lesson from Poo issue #26 is that trust breaks when ignored data disappears, and an allowlist cannot know every project's scratch directory |
| D3 | Nested repositories and submodules (W4, W5) | MVP: never let them break a snapshot, and report them as not captured. v0.2: bundle capture |
| D4 | `WorktreeCreate` and `WorktreeRemove` hooks | Leave them out of v0.1 (section 3) |
| D5 | agentscope launcher topology (4.3) | Exec plus detached monitor |
| D6 | Retention thinning (2.6) | Adopt, then tune after a week of use |

## 7. Still unverified

- Git LFS: the cost of the clean filter in a snapshot, and whether `git lfs prune` keeps objects referenced only from `refs/agent-backup`.
- Everything on Linux: systemd scopes, subreaper, pidfd, hang-up detection with `poll`. Docker is installed on this Mac, so the tests that do not need systemd can run locally in a container.
- The two git hazards in 2.2 (commit signing, inherited `GIT_*` variables).
- Claude Code: exact hook wording, real payloads, whether settings hooks run in background sessions, and whether the Desktop pool cleanup ever touches the common git directory. The snapshot design assumes it does not.
- The macOS privacy prompt for a launchd-started binary.
- Codex, Cursor and Gemini hook formats. These are v0.2 scope and will have changed by then.
- Repositories over 100,000 files, and `core.fsmonitor`.
- The spec's demand evidence: issue numbers, reaction counts and forum threads were not rechecked.
