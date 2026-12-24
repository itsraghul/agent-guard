<!--
This file is the research and build spec the project started from, kept unedited.
Where docs/analysis.md or docs/plan.md disagree with it, they win: they were written after
testing its assumptions (see experiments/m0).
-->

# Worktree insurance (`wt-guard`) and session containment (`agentscope`): research and build specs

**Build both, but as two separate binaries in one repo, and ship `wt-guard` first.** In December 2026 vendors still have not fixed worktree data loss. It keeps happening because of gitignored files, deletes the agent runs itself, worktree pools that recycle dirty worktrees, and deleters from other vendors. Process leaks are partly fixed on normal exit, but crashes, SIGKILL, desktop idle sessions, detached daemons and Docker containers still leak. The part that lasts is what one vendor will not build for another: snapshots that work whoever does the deleting, and env-tag containment across agents with an open ledger format.

## TL;DR
- **Project 1 (`wt-guard`) is the stronger, more urgent bet.** Claude Code's own docs say gitignored files such as `.env` "don't count" at exit or in the sweep, so you can lose them. Desktop worktree-pool bugs that delete dirty or in-use worktrees were still being filed in Aug–Dec 2026 (#91405, #96162, #77268, #119323). Cursor's archive removes a worktree about 30 s after you archive; per Cursor staff on the forum, unarchiving within that window cancels the removal. Only the Codex app snapshots before it deletes, and only its own worktrees (it keeps the 15 most recent managed worktrees by default, per OpenAI's Worktrees docs). MVP: temp-index snapshot refs plus a vault for ignored files plus a restore command. That fits in 1–2 weekends.
- **Project 2 (`agentscope`) is real but more crowded and partly being absorbed.** Claude Code now tree-kills MCP servers on normal exit (fix in 2.1.283, Oct 2026). Leaks keep coming from crashes and SIGKILL, desktop idle sessions (≈90 sessions exhausted 42 GB of swap, #103693), Codex (492 orphans in 15 h, #18881) and the MCP SDK's direct-child-only kill (#2023). The highest-leverage piece is an **MCP wrapper command** (`agentscope mcp -- <server>`), because it works under every agent, including desktop apps. Second is the launcher with an env-tag sweep run from *outside* the session. That lesson comes from GitHub Actions, whose cleanup is skipped when the worker is SIGKILLed.
- **Two tools, not one.** P1 never kills anything and only preserves. P2 kills processes. Bundling them makes people trust P1 less. Share one small crate for session ID and ledger. Publish the `refs/agent-backup/*` convention and the ledger schema so Poo, tidegauge and Leftovers can write to and read from them, instead of competing with those tools.

---

## 1. Bottom line and one-tool-vs-two

| Question | Answer | Why |
|---|---|---|
| Build P1? | **Yes, first** | Severe (days of work lost) and not solved across agents; vendor fixes stay inside each vendor's own deleter |
| Build P2? | **Yes, second, narrowed** | High frequency; normal-exit leaks are being fixed by vendors; crash, daemon, Docker and desktop gaps remain |
| One tool? | **No: two binaries, one monorepo, shared `session` crate** | Different blast radius: P1 must be "can't hurt you"; P2 kills processes. Different install surfaces (git repo vs process launcher) |
| Contribute instead? | Partly | Propose `refs/agent-backup/*` and the ledger JSON to Poo and tidegauge (both already back up before *their own* deletes); propose tree teardown upstream to the MCP TS SDK (PR #2596 already exists) |
| Language | **Rust** | Single static binary, ~ms startup (matters in hooks), libproc/procfs/nix bindings, both Poo and tidegauge are Rust-based CLIs/apps (shared ecosystem) |

---

## 2. Project 1 — `wt-guard` (worktree insurance)

### 2.1 Problem space: every code path that deletes worktree content

| Deleter | Trigger | What survives | What is lost | Status (Dec 2026) |
|---|---|---|---|---|
| Claude Code CLI exit prompt | `/exit` in a `--worktree` session; "Remove worktree" | Nothing of the worktree. Branch is deleted too | Uncommitted, untracked, **gitignored** files, branch, unpushed commits ("All changes and commits will be lost") | By design. Prompt **bypasses PreToolUse hooks** (#56349) |
| Claude Code clean-exit auto-remove | Unnamed session, clean `git status`, no new commits | — | **Gitignored files** (docs: "Your gitignored files, such as `.env`, don't count, so you can lose them at exit") | Documented behaviour |
| Claude Code periodic sweep | Subagent and background-session worktrees older than `cleanupPeriodDays` (default 30 per Anthropic's settings reference, which describes the key for transcripts and app data) | Worktrees with changed/untracked files, unpushed commits, dirty submodules (v2.1.274+), worktrees created outside `.claude/worktrees/`, worktrees without CC's marker | **Gitignored files** in swept worktrees | Documented; sweep releases CC's own stale locks, never user locks |
| Claude Code headless `-p` | — | Worktree stays, lock left until a later sweep releases it | — (leak, not loss) | Documented |
| Claude Desktop WorktreePool / `reapUntrackedWorktreeDir` | Background GC, minimum age | Branch | Working dir + uncommitted/untracked; "ten worktrees" lost in two days, several in active use | #96162 (macOS) open |
| Claude Desktop pool recycling | Relaunch from background chip; recycle slot | — | Dirty worktree reset; 4 files lost 2026-08-03, "nothing in any stash, reflog, or dangling object"; 95% of relaunched sessions bound to wrong worktree | #91405 |
| Claude worktree recycling across sibling sessions | Heavy multi-session use (peak ~18 worktrees) | — | Live sibling sessions' worktrees **including locked ones**; one worktree destroyed 5× in a session; a 23-file feature nearly lost | #77268 |
| Claude agent view delete | `x` (stop) then `x` (delete) on a background session | Staged blobs in the shared object store | Untracked files (4 files lost) | #119323 (Linux, Dec 2026) |
| Claude session-start cleanup (older builds) | New session | — | 300+ files / 160+ h of work (Windows desktop) | #46444, filed 2026-04-10; marked stale, then closed and locked 2026-09-28 |
| Claude branch cleanup | Worktree cleanup | — | Branches with unmerged commits | #38287 (data-loss label) |
| Concurrent session acting on user instruction | "Remove the stale worktree" | — | Another session's uncommitted work; "no liveness signal, only git state" | #74386 |
| Cursor archive → `WorktreeArchiveCleanup` | Archive (Cmd+Shift+E, no confirm) | Unarchive within ~30 s cancels removal (staff) | Dirty worktree, even when open as the workspace folder | Forum threads, Sep–Oct 2026; staff: "an issue we're tracking" |
| Cursor periodic cleanup | `cursor.worktreeCleanupIntervalHours`, `cursor.worktreeMaxCount`, `cursor.worktreesGlobalMaxSizeGb`; per Cursor staff (forum t/170429), it removes the oldest worktrees, even ones a chat is still using, checking every 6 hours and about 30 s after Cursor starts | — | Active worktrees ("Cursor deletes active git worktree regularly", 17 replies) | Open |
| Cursor IDE silent `git stash` + `git reset HEAD` | Mid-session | Stash, until gc | 2.5 h of work moved to a stash the agent didn't know about | Forum report |
| Agents placing worktrees in `/tmp` | Agent choice | Commits (in the main repo's object DB) | Uncommitted work when macOS purges `/tmp` | Cursor forum |
| Agent-issued `git worktree remove --force` loop | "yeah go ahead" | Branches | 29 active worktrees and all uncommitted work (Mergify blog) | Agent behaviour |
| Agent deletes files to avoid `--force` | git refuses dirty remove | — | Untracked NOTES.md and scratch script; 24/24 runs on Cursor CLI with a skill that forbade it | Reddit/superpowers report |
| Codex app | Archive, or over the 15-worktree limit | **Snapshot before delete; restore on reopen**; pinned, in-progress and permanent worktrees protected | Gitignored content (not documented as captured: unknown) | Shipped. Codex CLI has no equivalent (third-party comparison) |
| Third-party cleaners | Poo, tidegauge, Mopup, Mole `purge` | Poo: stash, detached commits to a branch, small ignored files; tidegauge: `.env`/small configs (fails closed) | Poo issue #26: ignored run output, notes, data erased without backup unless `backup.ignored_data = true` | Active projects |
| `git worktree prune` / `gc.worktreePruneExpire` | Dir already gone | — | Admin entry only (no content) | Git docs |
| `git gc` | Unreachable objects older than prune expiry | Anything referenced by a ref or reflog | Dangling staged blobs, dropped stashes | Git default behaviour |

**What gets lost, by category:**
- Uncommitted tracked changes: lost on every forced path.
- Untracked files: lost on every forced path. They are the most common real loss, and `git stash create` does not capture them.
- Gitignored files (`.env`, local results, scratch data): lost even on "safe" vendor paths, by design.
- Staged-only content: survives in the shared object store until gc. Recovery uses `git fsck --lost-found` (dev.to, 2026-12-22).
- Unpushed or detached commits: survive in the object DB, but become unreachable once the branch is deleted.

### 2.2 Feasibility: git mechanics

- **Don't use `git stash create` alone.** It silently ignores untracked files.
- **Use a temporary index.** Copy `$GIT_DIR/index` to a temp path. Then run `GIT_INDEX_FILE=tmp git add -A`, `git write-tree`, `git commit-tree <tree> -p HEAD`, and `git update-ref refs/<ns>/...`. Native `git stash push` builds its trees the same way, with a temporary index (builtin/stash.c), and at least three agent tools have converged on this pattern (vignoble, agent-validator, dev.to checkpoints). Copying the real index keeps the stat cache, so `add -A` only rehashes changed files.
- **Snapshot commits live in the common object DB**, which is shared by all worktrees. Deleting the worktree directory does not delete them. A ref keeps them safe from gc. This one property is why snapshots beat every vendor bug that only deletes directories.
- **Locks are necessary but not sufficient.** `git worktree remove` refuses a locked worktree unless `--force` is given twice. Claude Code locks agent worktrees while they run. But #77268 reports recycling destroying *locked* worktrees, and `rm -rf` ignores locks entirely.
- **No git hook fires on `git worktree remove`** (assumption from the githooks reference; verify in the M0 experiment). Git-level interception therefore needs a PATH shim.
- **Restore primitives:** `git worktree add --detach`, `git worktree repair <path>` (re-links a moved worktree) and `git worktree prune`.
- **Edge cases:**
  - Submodules: snapshot each checked-out submodule recursively, with its own refs in the submodule's git dir.
  - LFS: `git add -A` on a temp index runs the clean filter, so pointers are stored and objects stay in `.git/lfs` (verify).
  - Sparse checkout: `add -A` respects the sparse patterns. Record the `sparse-checkout` file in metadata.
  - Huge repos: honour `core.untrackedCache` and `core.fsmonitor`; give each snapshot a time budget and abort cleanly if it runs over.

### 2.3 Feasibility: interception points

| Point | Catches | Limits |
|---|---|---|
| Claude Code `PreToolUse` (matcher `Bash`) | Agent-issued `git worktree remove`, `rm -rf`, `git clean`, `git reset --hard`, `git checkout -- .` | Not vendor GC; **not the exit prompt** (#56349). Exit code 2 blocks |
| Claude Code `SessionStart` / `Stop` / `SessionEnd` / `SubagentStop` | Snapshot points | `SessionEnd` cannot block. Reasons: clear, resume, logout, prompt_input_exit, bypass_permissions_disabled, other |
| Claude Code `WorktreeCreate` / `WorktreeRemove` | Full control of create/remove, so removal can be replaced with quarantine | `WorktreeRemove` fires **only for hook-created worktrees**. The desktop app doesn't run these hooks (#29716 per worktrunk docs). Docs conflict on blocking: current reference says a non-zero exit fails removal if the dir still exists; an older mirror says no decision control (**verify**). Replacing creation changes CC's sweep behaviour (no marker, so the sweep keeps it) |
| Codex `PreToolUse` (`^Bash$`), `SessionStart`, `SessionEnd`/`Stop` | Agent shell deletes | Config `~/.codex/hooks.json` or `[hooks]` in `config.toml`; project hooks only if trusted; feature flag `features.hooks`. `SessionEnd` name and "ask unsupported" come from third-party guides (**verify**) |
| Cursor `beforeShellExecution`, `sessionStart`, `sessionEnd`, `stop` | Agent shell deletes; allow/ask/deny; `failClosed` option | Not `WorktreeArchiveCleanup` (in-process). `~/.cursor/hooks.json`, `"version": 1` |
| Gemini CLI `BeforeTool` (`run_shell_command`), `SessionStart`, `SessionEnd` | Agent shell deletes | `.gemini/settings.json`. Antigravity has no session-end hook (worktrunk docs) |
| PATH shim for `git` | Any `git worktree remove/prune`, `git clean -fdx`, `git reset --hard`, `git stash drop/clear`, `git branch -D` run via PATH lookup | Bypassed by absolute paths, vendor-bundled git and in-process libgit2 |
| Periodic timer (launchd `StartInterval` / systemd `--user` timer) | **Only defence against in-process vendor GC** | Loses up to one interval of work |
| FSEvents / inotify debounced trigger | Narrows the window | Watchers on many worktrees cost resources; P1 feature |
| Endpoint Security | Every unlink | Needs an Apple entitlement; rejected |

**Conclusion:** vendor GC runs inside the vendor's process, so you cannot pre-empt it. You can only already have the snapshot. The design is snapshot-first: frequent, cheap, deduplicated snapshots, with interception as a bonus.

### 2.4 Prior art: what to copy

| Tool | Lesson |
|---|---|
| Codex app | Snapshot before delete plus restore offered *at the moment of need* (reopening the chat). That is the recovery UX target |
| Poo | Stash, detached commits to a branch, small ignored files copied aside; `poo backups recover <id> --to <folder> --dry-run`; backups dir made owner-only after review; Keychain for registered secrets (PR #62). Issue #26 shows trust breaks when *ignored* data vanishes |
| tidegauge 0.13 | `.env` backup that fails closed (no backup, no delete); MCP tool `list_worktree_backups`; discovers agent homes (T3 Code, Conductor, Cursor, OpenCode, Windsurf, Superset) |
| Claude Code checkpoints, Cursor checkpoints, Aider auto-commits, jj op log, Dura, GitButler oplog | Each covers only its own edits or needs adoption of a new VCS. The temp-index-plus-custom-ref model is the git-native subset that works for any deleter (characterisation, not verified in this round) |
| AGENTS.md rules ("never `--force`") | Agents violate them (24/24 runs); rules alone fail |

### 2.5 Usability

- **Users:** solo devs running 3–20 parallel sessions (one report peaked at ~18 worktrees in one repo); Desktop and agent-view users (the most incidents); Cursor Agents Window users; people running several agent tools in one repo.
- **Job to be done:** "When something deletes my agent's worktree, I can get every file back in one command, including `.env` and my scratch output."
- **What adoption needs:**
  - `brew install` plus one `wt-guard init`.
  - No daemon and no Full Disk Access.
  - Silent by default.
  - A recovery command that is obvious at the moment of panic: `wt-guard ls` sorted by most recent deletion.
  - JSON output and an MCP tool, so the *agent* can restore ("restore what you deleted").
- **What gets people to reject it:** repo bloat, slow hooks, secrets copied somewhere unexpected, any write to the user's index or working tree, and visible refs cluttering `git log --all`. Mitigation for the last one: document `log.excludeDecoration` and keep snapshots out of `refs/heads`.

**Failure modes that would destroy trust, and the guardrail for each:**

| Failure | Guardrail |
|---|---|
| Snapshot modifies the index or working tree | Temp index only; never `stash push`; tests assert the real index is byte-identical |
| Secrets leak via `git push --mirror` of refs | Ignored files go to a 0700 vault **outside** the git objects; refs hold only files git would track; warn if `remote.*.mirror` is set |
| Bloat | Dedupe by tree hash; size caps; retention; `wt-guard du` |
| Hook latency annoys | p95 < 500 ms budget; skip snapshot when the tree hash is unchanged since the last snapshot; async mode for Stop hooks |
| Restore overwrites newer work | Restore only into a new or empty dir, or `--files` into a dirty tree with a conflict refusal (Poo's rule) |
| Tool deletes something itself | P1 never deletes user data; quarantine is a `rename`, and expiry only removes quarantine copies whose snapshot ref exists |

### 2.6 Need and demand

- **Frequency signals (2026):** at least 12 distinct Claude Code data-loss issues across CLI, Desktop and agent view, from April to December. At least 4 Cursor forum threads (the "deletes active worktree" thread had 17 replies and 361 views by Sep 2026). The Mergify blog incident. A dev.to recovery guide on 2026-12-22. A paid "$19 Claude Code skill called Undeletable" built after losing work (comment on #46444).
- **Severity:** reports range from hours of work to 10 days (300+ files).
- **Counter-evidence:**
  - Claude Code tightened its CLI rules: sweeps skip dirty worktrees, agent worktrees are locked, there is a submodule check, and another session's worktree is kept on exit.
  - Codex app snapshots.
  - Frequent committers lose little.
  - #46444 was closed as stale, not fixed.
- **Segments that stay at risk:** Desktop and agent-view users, Cursor archive users, anyone with gitignored local state, and anyone who lets agents run shell cleanups.
- **Reaction and comment counts were not obtainable** in this research (pages don't expose them via the fetcher). Pull them via `GET /repos/anthropics/claude-code/issues/{n}` before launch.
- **Vendor absorption risk (6–12 months):** high for each vendor's own GC deleting *dirty tracked* work. Low for gitignored data (excluded explicitly by design), cross-vendor deleters, agent-issued `rm -rf`, and `/tmp`.

### 2.7 Spec — `wt-guard`

**Goals:** never lose agent worktree content, whoever deletes it; restore in one command.
**Non-goals:** disk cleanup, killing processes, replacing vendor worktree managers, backing up build outputs or dependencies.
**Platforms:** v0.1 macOS + Linux; v1.0 Windows (best effort).
**Agents:**
- v0.1: agent-agnostic (timer + git shim) plus Claude Code hooks.
- v0.2: Codex, Cursor, Gemini hooks; MCP server.
- v1.0: detection of agent homes (Conductor, T3 Code, OpenCode) and Desktop pools.

**Functional requirements**

| ID | P | Requirement | Acceptance |
|---|---|---|---|
| F1 | P0 | `wt-guard snap [path]` snapshots tracked changes + untracked files to `refs/agent-backup/...` without touching index or working tree | Real `.git/index` sha256 unchanged; `git status` output unchanged; untracked new file is restorable |
| F2 | P0 | Ignored-file vault with include/exclude globs and size caps | `.env`, `.env.*`, `*.local`, notes captured; `node_modules`, `target`, `dist`, `.next`, `DerivedData`, `.venv` excluded; caps enforced |
| F3 | P0 | Dedupe: skip if tree + ignored manifest unchanged | Second `snap` on a clean change set creates no ref |
| F4 | P0 | `wt-guard ls / show / restore` | Restore after `git worktree remove --force` and after `rm -rf` reproduces files byte-identical incl. vault files |
| F5 | P0 | `wt-guard init` installs timer + Claude Code hooks (with diff preview) | Idempotent; `--dry-run` prints exact settings JSON |
| F6 | P1 | PATH `git` shim: snapshot before destructive subcommands, then exec real git | `git worktree remove --force X` leaves a snapshot ref for X |
| F7 | P1 | `wt-guard rm <wt>`: snapshot → move to same-volume quarantine → `git worktree prune` | `wt-guard undo` moves back + `git worktree repair` |
| F8 | P1 | Hooks for Codex, Cursor, Gemini; optional deny of `--force` on dirty worktrees | Deny message suggests `wt-guard rm` |
| F9 | P1 | Retention + `wt-guard gc` | Never deletes the newest snapshot per worktree; quarantine expiry only after snapshot verified |
| F10 | P1 | MCP server + `--json` everywhere | Agent can list and restore |
| F11 | P2 | FSEvents/inotify debounced snapshots | ≤ 1 snapshot per 60 s per worktree |
| F12 | P2 | `wt-guard doctor`: worktrees in `/tmp`/`$TMPDIR`, unpinned active worktrees, mirror remotes | Clear warnings |

**Snapshot algorithm (F1–F3)**
1. `git -C <wt> rev-parse --absolute-git-dir --git-common-dir --show-toplevel HEAD` (handle an unborn HEAD). Record branch, upstream and ahead count (`git rev-list @{u}..HEAD --count`), plus any in-progress op (MERGE_HEAD, REBASE dirs).
2. Lock: `flock` on `<common>/wt-guard/snap.lock` with a 2 s timeout, else skip (never block the agent).
3. `cp $GIT_DIR/index $T1`; `GIT_INDEX_FILE=$T1 git write-tree` gives **I** (index state). `cp $GIT_DIR/index $T2`; `GIT_INDEX_FILE=$T2 git add -A -- . ':(exclude)<excl>...'`; `git write-tree` gives **W**.
4. If W and the vault manifest hash equal the last snapshot's: delete temps and exit 0.
5. `I_c = commit-tree I -p HEAD`; `S = commit-tree W -p HEAD -p I_c`. The message carries trailers: `Wt-Guard-Version`, `Worktree`, `Branch`, `Trigger`, `Agent`, `Session`, `Ahead`.
6. Vault: `git ls-files -z --others --ignored --exclude-standard`, filtered by include globs. Defaults: per-file ≤ 5 MiB, total ≤ 50 MiB, total file count ≤ 2,000. Copy with clonefile/reflink when on the same volume, else copy. Destination: `~/.local/state/wt-guard/vault/<repo-id>/<snap-id>/` (0700). Write `manifest.json` with sha256 per file.
7. `git update-ref refs/agent-backup/<wt-slug>/<YYYYMMDDTHHMMSSZ> S`. Unpushed and detached commits become reachable through the parent `HEAD`.
8. Append to `~/.local/state/wt-guard/index.jsonl`.

`<wt-slug>` = worktree dir basename + 8-char hash of its absolute path. Refs live in the common dir, so they survive deletion of the worktree.

**Triggers (defaults):**
- Timer every 10 min over all registered repos (walking `git worktree list --porcelain`).
- Claude `SessionStart`, `Stop`, `SubagentStop`, `SessionEnd`, and `PreToolUse:Bash` when the command matches the destructive-regex.
- Git shim pre-destructive.
- `wt-guard rm`.

**Lock policy:**
- Opt-in `lock_active = true`: `git worktree lock --reason "wt-guard: active session <id>"` on SessionStart, unlock on SessionEnd.
- Never unlock a lock whose reason doesn't start with `wt-guard:`.
- Treated as a speed bump only (see #77268).

**Quarantine (F7):**
- `rename(2)` to `<common-dir>/wt-guard/trash/<snap-id>/`. On EXDEV: copy if ≤ 2 GiB, else refuse and keep only the snapshot.
- Expiry 14 days. Under disk pressure (< 5% free), evict oldest first, but never items under 24 h old.
- Restore = rename back + `git worktree repair`.

**Retention (F9):**
- Keep every snapshot for 7 days.
- Then keep the last snapshot per day for 30 days, plus the last 20 per worktree.
- Deleting refs lets git gc reclaim objects later; vault dirs are deleted with their refs.

**Restore flows**
```
$ wt-guard ls
ID        WHEN            WORKTREE                     TRIGGER          FILES  VAULT  STATUS
s_8f2c1a  3 min ago       .claude/worktrees/fox        claude:pre-bash  23     2      worktree MISSING
s_77d0e9  41 min ago      ~/.cursor/worktrees/app/k2   timer            5      1      present
$ wt-guard restore s_8f2c1a --to ../fox-restored --dry-run
would: git worktree add --detach ../fox-restored 4e1b2c0 (HEAD at snapshot)
would: checkout snapshot tree (23 changed/untracked files), reset index to snapshot index
would: copy 2 vault files (.env, results/run-12.csv)
would: create branch wt-restored/fox (pass --branch to rename)
$ wt-guard restore s_8f2c1a --to ../fox-restored
restored 25 files → ../fox-restored  (branch wt-restored/fox)
```
Other commands: `restore --files 'src/**' --into <dirty-wt>` refuses on conflict unless `--overwrite`; `wt-guard diff <id>`; `wt-guard export <id> --bundle out.bundle` (via `git bundle`).

**Config** (`~/.config/wt-guard/config.toml`, with a per-repo `.wt-guard.toml` overlay):
```toml
interval_minutes = 10
lock_active = false
deny_force_on_dirty = false        # PreToolUse deny
[vault]
include = [".env", ".env.*", "*.local", "*.local.*", "notes/**", "scratch/**", "results/**"]
exclude = ["node_modules/**", "target/**", "dist/**", "build/**", ".next/**", "DerivedData/**", ".venv/**"]
max_file_mb = 5
max_total_mb = 50
[retention]
keep_all_days = 7
daily_days = 30
min_per_worktree = 20
quarantine_days = 14
```

**Claude Code integration** (`~/.claude/settings.json`; `init` writes it after showing the diff):
```json
{"hooks":{
 "SessionStart":[{"hooks":[{"type":"command","command":"wt-guard hook claude"}]}],
 "PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"wt-guard hook claude"}]}],
 "Stop":[{"hooks":[{"type":"command","command":"wt-guard hook claude --async"}]}],
 "SubagentStop":[{"hooks":[{"type":"command","command":"wt-guard hook claude --async"}]}],
 "SessionEnd":[{"hooks":[{"type":"command","command":"wt-guard hook claude"}]}]}}
```
The hook reads stdin JSON (`hook_event_name`, `session_id`, `cwd`, `tool_input.command`) and snapshots the worktree containing `cwd`, plus any worktree path named in the command. It exits 0 unless the deny policy matches, in which case it exits 2 with stderr shown.

**Other agents:**
- Codex: `~/.codex/hooks.json` with `PreToolUse` matcher `^Bash$`, `SessionStart` and `Stop`.
- Cursor: `~/.cursor/hooks.json` with `{"version":1,"hooks":{"beforeShellExecution":[{"command":"wt-guard hook cursor"}],"sessionStart":[...],"stop":[...]}}`.
- Gemini: `BeforeTool` matcher `run_shell_command` in `~/.gemini/settings.json`.
- The JSON shapes for Codex and Gemini were not verified against primary docs this round, so confirm them in M0.

**Performance budgets:**
- Hook snapshot: p50 < 150 ms, p95 < 500 ms on a 50k-file repo with untracked cache.
- Timer pass: < 1 s CPU for 20 worktrees with no changes.
- No resident daemon in v0.1.
- Storage overhead: < 5% of repo object size per week under typical use (to measure in M0).

**Safety analysis:**

| Risk | Mitigation |
|---|---|
| Temp index left behind | Temp files carry the pid; stale ones are removed on next run |
| Concurrent `git gc` during snapshot | The ref is written immediately after `commit-tree`; the gc grace period (prune expiry) covers the window |
| Snapshot of a half-written file | Acceptable; the next snapshot supersedes it |
| Hook crash blocks the agent | Every hook path is wrapped: any internal error exits 0 (fail-open for snapshots, by design) |
| `index.lock` contention with the agent's git | Never touch `index.lock`; temp index only |
| Secrets exposure | Vault 0700/0600, local only, `wt-guard vault purge`; optional Keychain/secret-tool in v1.0 |

**Stack and repo layout:**
- Rust; `clap`, `serde`, `toml`, `globset`, `rmcp` (MCP; verify crate maturity).
- Shell out to `git` (matches the user's git version, worktree, sparse and LFS behaviour) rather than libgit2.
- Repo: `crates/session` (shared), `crates/wt-guard`, `crates/agentscope`, `xtask` for releases.
- Distribution: Homebrew tap + `cargo install` + GitHub releases (universal macOS binary, signed and notarised; CLI notarisation is optional but avoids Gatekeeper prompts for downloaded tarballs).

**Testing:**
- Fixture repos: submodule, LFS, sparse, unborn HEAD, detached HEAD, mid-rebase, 100k files.
- A deleter matrix: `git worktree remove --force`, `rm -rf`, `git clean -fdx`, `git reset --hard`, simulated `/tmp` purge.
- Property test: `status`/index are byte-identical before and after `snap`.
- Real-agent smoke tests run nightly on a self-hosted Mac: `claude -p --worktree` and `codex exec --worktree`.

---

## 3. Project 2 — `agentscope` (session containment + ledger)

### 3.1 Problem space: how leaks happen

| Mechanism | Example | Why it escapes |
|---|---|---|
| Wrapper chains (`npm exec`/`npx`/`uvx`/`sh -c`) | #79567: ~470 orphaned MCP servers (~1,150 incl. wrappers) after 2 days, 5–6 sessions × 4 servers; only 6 traced to a live `claude` | The client kills the direct child (the wrapper); the real server survives. The MCP TS SDK `close()` signals only the direct child (#2023); the opt-in tree teardown is in PR #2596 |
| Process group lost after reparent | Codex #26984: `killpg` misses `node` after the wrapper exits; pipe fds grow until EMFILE | The group no longer covers the descendant |
| Client never tears down replaced managers | Codex #18881: 492 MCP children in ~15 h (123 × 4 servers); `McpConnectionManager` has no Drop | Bug in the client |
| Per-thread MCP sets never reaped | Codex #30408: 133 orphans ≈ 9.3 GB after 25 threads; Codex #12491 (1,300+ zombies, 37 GB, per #19858) | Bug in the client |
| Desktop apps keep idle sessions alive | CC #103693: ~90 idle sessions exhausted 42 GB swap on a 32 GB Mac; #104888: 86 `claude` processes, 26 GB swap; #76268: 183 idle sessions ≈ 2,600 MCP processes (closed stale) | Not orphans: owned-but-idle. A reaper based on PPID=1 sees nothing |
| Signals / terminal close | #40550 (tmux kill-session → SIGHUP → MCP orphans; closed as dup of #1935) | No teardown path on SIGHUP or SIGKILL |
| Subagents | #19045: 72 orphaned subagents ≈ 8 GB on Linux | Separate processes (`claude --resume ... stream-json`) |
| Linux reparenting | Orphans reparent to `systemd --user` (a subreaper), not PID 1, and **keep their cgroup** (spy4x/dotfiles PR) | PPID=1 heuristics miss them on Linux desktops |
| `systemd-run --scope` inside a session | A nested scope leaves the session's cgroup | Must be cleaned by name or tag |
| Claude Code's own `claude-code-bash` cgroup | CC creates a cgroup for Bash tool commands *next to* its own cgroup (flok PR #920) | A plain per-session scope is not enough; use a **per-session slice** |
| Windows | No parent-death propagation; Job Objects needed (#57740 suggestion) | Out of scope until v1.0 |
| Docker | Containers belong to dockerd, not the session | Need labels; process tracking never sees them |

**Vendor status (Dec 2026):**
- Claude Code fixed MCP servers still connecting at session end in **2.1.283** (staff comment 2026-10-23 on #93087).
- Debug logs show "Terminating MCP server process tree" at session end (#99238, 168 runs).
- The changelog lists earlier fixes: lingering stdio MCP servers after quit; `mcp list`/`get` orphans; MCP timeout not killing children (v2.1.15); orphaned processes after terminal disconnect on macOS (v2.1.46, which per ClaudeWorld was never published to npm).
- #1935 (opened June 2025 on v1.0.18) still collects duplicates; status probably open (not verified).
- **Likely to close within 6–12 months:** normal-exit MCP teardown in Claude Code; Codex per-thread leaks.
- **Unlikely to close:** detached daemons started by tools (dev servers, `pg_ctl`, Playwright/Chrome), Docker containers, crashes or SIGKILL of the agent itself, cross-agent attribution, desktop idle policy.

### 3.2 Feasibility: OS primitives

| Primitive | Use | Limit |
|---|---|---|
| Process group + `setsid` | Default group kill | Escaped by setsid, double-fork and daemons |
| Linux cgroup v2 via `systemd-run --user --scope --slice=agentscope-<id>.slice --collect` | Complete containment; `memory.current`; `systemctl --user stop` kills everything | Needs a user systemd manager; nested `systemd-run` escapes; containers escape |
| `PR_SET_CHILD_SUBREAPER` | Launcher adopts orphans (fallback without systemd) | Lost if the launcher dies |
| pidfd | Race-free kill on Linux | Linux only |
| macOS (no cgroups) | `proc_listallpids` + `proc_pidinfo` (ppid, pgid, start time) + `KERN_PROCARGS2` for the env tag | Exec-time env only. Same-user only (another user's process gives EINVAL). Platform binaries hide their env. Some apps hide theirs too (tbd PR #1296). Children can scrub the env |
| kqueue `NOTE_EXIT` | Instant agent-exit detection | Fork tracking not relied on |
| Endpoint Security / Seatbelt | Rejected (entitlement; Seatbelt is a sandbox, not tracking) | — |
| Docker labels | `docker ps --filter label=dev.agentscope.session=<id>` | Only if the label is injected at create time |

**Prior art lessons:**
- **GitHub Actions runner:** tags every job process with `RUNNER_TRACKING_ID` and kills by tag at job end. Three failures to avoid:
  - The sweep runs *inside* `Runner.Worker`, so when the worker is SIGKILLed (exit 137) the sweep is skipped (agent-infra #4428/#4446).
  - It takes a single snapshot, so processes spawned during the kill pass are missed (actions/runner #4601).
  - Setting the tag to `0` opts out. The Shai-Hulud worm, which on 24 Nov 2025 registered rogue self-hosted runners on compromised developer machines, set `RUNNER_TRACKING_ID: 0` in its workflow to persist (Sysdig Threat Research; Sysdig and Elastic ship detection rules for it).
- **Jenkins ProcessTreeKiller** (since 1.260, per the Jenkins wiki): kills by an env cookie (`BUILD_ID`, `JENKINS_NODE_COOKIE` for Pipeline). It established the `dontKillMe` opt-out convention, and complaints show that overloading a meaningful variable (`BUILD_ID`) for this was a mistake. Use a dedicated variable.
- **T3 Code** (PR #19045, Oct 2026): spawn the Claude CLI detached as its own process group, and group-kill on exit.
- **Existing reapers:** cc-reaper (PGID kill from a Stop hook plus pattern sweep); JacobPEvans process-cleanup (PPID=1 + substring "mcp", which carries a documented false-positive risk); agent-slowdown (172 orphans; freed memory from 54% to 77%). All of these reap after the fact by heuristic. Leftovers attributes memory per session across 6 agents by walking the process tree (macOS menu bar).

### 3.3 Usability

- **Users:**
  - Laptop power users with many MCP servers.
  - Linux remote dev boxes running tmux plus many sessions.
  - Self-hosted runners where agents run in CI.
  - Desktop-app users (served by the MCP wrapper and the `sessions` view, not the launcher).
- **Adoption needs:**
  - Alias-level transparency (`alias claude='agentscope run -- claude'`), with zero change to the agent's behaviour, TTY passthrough and exit code.
  - Teardown that never kills what the user wanted kept.
  - `agentscope ps` that answers "what is eating my RAM, per session" in one screen.
- **Trust killers:** killing an untagged dev server, killing a shared MCP proxy, slowing startup, needing sudo.

**Guardrails:**

| Risk | Guardrail |
|---|---|
| Kill untagged | Hard rule: only kill PIDs where (tag matches **and** (pid, start_time) is in the ledger or the env tag is verified at kill time) |
| PID reuse | Always compare start time before signalling; prefer pidfd on Linux |
| Kill wanted daemon | `AGENTSCOPE_KEEP=1` env, `agentscope keep <pid>`, config `keep = ["postgres", "ollama"]`, and anything started outside the session |
| Kill shared MCP servers | Shared servers (mcp-proxy, mcp-pool) are started outside sessions, so they are untagged and untouchable |
| Sweep kills a live session's processes | Owner-gone requires the owner (pid + start time) to be dead **and** the ledger heartbeat older than 2× the interval |

### 3.4 Need and demand

- **Frequency:** the issue lineage spans Claude Code (#1935, #33947, #79567, #19045, #45880, #103693, #104888, #38228, #99238), Codex (#18881, #30408, #26984, #25744, #20992, #51649), the MCP SDK (#2023) and many reaper repos and blog posts.
- **Severity:** swap exhaustion, kernel panic (#45880), EMFILE.
- **Counter-evidence:**
  - Vendors are fixing normal-exit teardown.
  - MCP TS SDK 2.1.0 closes the server transport on stdin EOF (#2494), so well-behaved servers exit on their own.
  - Devcontainers and cloud agents make local containment moot for some users.
  - The reaper space is crowded.
- **Durable segment:** crash/SIGKILL recovery, Docker, detached daemons, Linux boxes, cross-agent ledgers, and per-session accounting.

### 3.5 Spec — `agentscope`

**Goals:** everything a session starts is attributable and torn down when the session ends or dies; open ledger.
**Non-goals:** sandboxing or security (env tags can be scrubbed); killing idle-but-owned desktop sessions (v1.0 report only); Windows before v1.0.

**Functional requirements**

| ID | P | Requirement | Acceptance |
|---|---|---|---|
| A1 | P0 | `agentscope mcp -- <cmd...>`: wraps an MCP stdio server; own process group; relays stdio; on stdin EOF, parent death or signal → SIGTERM group, 3 s, SIGKILL | `npx` server leaves 0 processes after the client is SIGKILLed (polling parent every 1 s plus stdin EOF) |
| A2 | P0 | `agentscope run -- <agent>`: session ID, env tag, group/slice, ledger, teardown on exit | Fixture "leaker" (double-fork, setsid, nohup child) leaves 0 tagged processes 10 s after agent exit |
| A3 | P0 | `agentscope sweep --owner-gone`: runs from outside (next `run`, launchd/systemd timer) | After `kill -9` of launcher + agent, the next sweep kills all tagged survivors, and no untagged decoy is touched |
| A4 | P0 | Ledger JSON v1 written atomically | Validates against the published JSON Schema |
| A5 | P1 | `agentscope ps` / `top`: per-session RAM, ports, worktrees, containers | Matches the sum of phys_footprint (macOS) / cgroup `memory.current` (Linux) within 5% |
| A6 | P1 | Docker: PATH shim adds `--label dev.agentscope.session=<id>` to `docker run/create`; compose gets `COMPOSE_PROJECT_NAME=as-<short-id>` unless set | Labelled containers are removed on teardown (`stop -t 10`, then `rm -f`) |
| A7 | P1 | `agentscope attach --from-hook`: registers sessions not started via `run` (Desktop, VS Code) using SessionStart hook JSON | Ledger created with `session_id`, `transcript_path`, `cwd`, agent pid |
| A8 | P1 | MCP server + `--json` | An agent can run `ps` and `teardown <id>` |
| A9 | P2 | Idle-session report for desktop apps | Lists sessions with live MCP sets idle > N h; never kills by default |
| A10 | P2 | Cloud tag export | `agentscope env --cloud` prints tag vars |

**Tagging scheme:**
- Env: `AGENTSCOPE_SESSION=as_<ULID>`, `AGENTSCOPE_LEDGER=<path>`, `AGENTSCOPE_AGENT=claude|codex|cursor|gemini|...`, `AGENTSCOPE_KEEP=1` (opt-out, logged).
- Docker label `dev.agentscope.session=<id>`.
- systemd: `agentscope-<id>.slice` containing `agentscope-<id>.scope`.

**Lifecycle (`run`):**
1. Create the ledger (state `starting`).
2. **Linux:** if a user manager is present (`$XDG_RUNTIME_DIR/systemd/private` exists), exec `systemd-run --user --scope --quiet --collect --slice=agentscope-<id>.slice --unit=agentscope-<id> -p TimeoutStopSec=10 -- agentscope __child -- <agent>`. Otherwise fall back to `PR_SET_CHILD_SUBREAPER` plus a new process group.
3. **macOS:** fork the agent into a new process group with the PTY inherited (stay in the terminal's foreground group via `tcsetpgrp`). The launcher keeps the TTY and forwards SIGINT, SIGTERM, SIGHUP and SIGWINCH.
4. Track: poll every 2 s (and on kqueue events). Enumerate PIDs whose ancestry reaches the agent, or whose exec env carries the tag. Record (pid, start_time, argv0, pgid) into the ledger with a heartbeat. Do several passes until the set is stable (the GH Actions #4601 lesson).
5. On agent exit or a received SIGHUP: state `tearing_down`.
   - Wait a 2 s grace period (lets the agent's own teardown run).
   - SIGTERM every tracked group and tagged PID.
   - After 5 s, SIGKILL the remainder.
   - Remove labelled Docker containers.
   - `systemctl --user stop agentscope-<id>.slice` (Linux).
   - Re-scan until 0 tagged processes remain or 3 rounds have run.
   - State `ended` with exit code and reason.
6. The launcher ignores SIGHUP after forwarding, so it can finish teardown. Logs go to `~/.local/state/agentscope/logs/<id>.log`.

**Owner-gone sweep (A3):**
- Candidates: ledgers with state ≠ `ended` whose `owner.pid` + `owner.start_time` is dead **and** whose heartbeat is older than 30 s.
- Then: union of the ledger's PIDs (start time verified) and a live scan for the env tag. Exclude `KEEP`, and exclude PIDs in the keep list.
- Apply the same signal escalation, then Docker labels, then the slice.
- Mark `ended(reason=owner_gone)`.
- Runs: at every `run` start, and every 5 min via a launchd agent or `systemd --user` timer installed by `agentscope init`.

**Ledger v1** (`${XDG_STATE_HOME:-~/.local/state}/agentscope/sessions/<id>.json`, atomic rename on write):
```json
{
  "schema": "https://agentscope.dev/schema/ledger/v1.json",
  "version": 1,
  "session_id": "as_01JH7Q3Z8X5V2K9N4M6P0R1S2T",
  "agent": {"name": "claude", "version": "2.1.290", "vendor_session_id": "c0ffee-…", "transcript_path": "…"},
  "owner": {"pid": 48211, "start_time": "2026-12-24T09:12:03.114Z", "host": "mbp.local", "user": "dev"},
  "mode": "run",
  "containment": {"os": "linux", "kind": "systemd-slice", "unit": "agentscope-as_01JH….slice", "pgids": [48211]},
  "cwd": "/home/dev/app",
  "worktrees": [{"path": "/home/dev/app/.claude/worktrees/fox", "branch": "worktree-fox"}],
  "processes": [{"pid": 48230, "start_time": "…", "argv0": "node", "cmd": "npx @playwright/mcp", "role": "mcp", "pgid": 48230, "exited": null}],
  "containers": [{"id": "9f1c…", "name": "pg-test", "label": "dev.agentscope.session"}],
  "ports": [{"proto": "tcp", "port": 5173, "pid": 48311}],
  "resources": {"mem_bytes": 1832000000, "mem_method": "phys_footprint", "disk_bytes": 412000000, "sampled_at": "…"},
  "heartbeat": "2026-12-24T10:01:44Z",
  "state": "running",
  "ended": null
}
```
Field names deliberately mirror OpenTelemetry process attributes where possible (`pid`, `command_line`). Other tools read the directory and never write to it; the schema is published under CC0/MIT.

**Resource accounting:**
- macOS memory: `proc_pid_rusage(RUSAGE_INFO_V4).ri_phys_footprint`.
- Linux memory: `memory.current` of the slice; fallback `smaps_rollup` PSS.
- Disk: worktree size counting clones once (`st_blocks`; APFS clones are shared, so label the figure "apparent ≤ x").
- Ports: libproc `proc_pidfdinfo` socket info (macOS) or `/proc/net/tcp{,6}` + fd inode map (Linux).

**MCP wrapper config** (Claude Code `.mcp.json` or `~/.claude.json`; the same pattern works for Codex `config.toml` and Cursor `mcp.json`):
```json
{"mcpServers":{"playwright":{"command":"agentscope","args":["mcp","--","npx","@playwright/mcp@latest"]}}}
```
`agentscope wrap-mcp --agent claude --dry-run` rewrites existing configs.

**CLI:**
```
agentscope run [--name N] [--keep PAT]... -- <agent> [args]
agentscope mcp [--grace 3s] -- <server cmd>
agentscope ps [--json] [--all]          # per-session RAM/ports/containers
agentscope show <id> | teardown <id> [--dry-run] | keep <pid>
agentscope sweep [--owner-gone] [--dry-run]
agentscope attach --from-hook           # SessionStart hook
agentscope init [--timer] [--shims docker] [--dry-run]
agentscope env [--cloud]                # AGENTSCOPE_* + cloud tag vars
```
Example output:
```
$ agentscope ps
SESSION      AGENT   AGE   PROCS  MEM     PORTS        CONTAINERS  STATE
as_01JH7Q…   claude  2h    14     1.8 GB  5173,9222    1           running
as_01JH6M…   codex   5h    9      2.3 GB  —            0           OWNER GONE → sweep pending
```

**Cloud tag convention (P2, proposal):** key `agentscope-session` (lowercase and hyphenated, so it also fits GCP label rules), value = session ID. Exported as `AGENTSCOPE_CLOUD_TAGS='agentscope-session=as_…'` for Terraform/CLI wrappers. This is a convention only, with no cloud API calls.

**Non-functional:**
- `run` startup overhead < 30 ms; tracking CPU < 1% of one core; RSS < 20 MB.
- No network access, no telemetry, no sudo, no Full Disk Access.
- Same-user scope only; reading env is subject to the KERN_PROCARGS2 limits above.

**Testing:**
- A "leaker" fixture binary that double-forks, setsids, nohups, ignores SIGTERM, runs `docker run -d`, opens a port, and spawns `npx`-style wrapper chains.
- Kill matrix: normal exit, SIGINT, SIGHUP (tmux kill-session), SIGKILL of the agent, SIGKILL of the launcher, closing the terminal window.
- Invariant tests: untagged decoys with identical argv are never signalled; PID reuse is simulated.
- Linux CI on GitHub-hosted runners (user systemd available via `loginctl enable-linger`; verify); macOS CI on `macos-latest`.

---

## 4. Shared pieces

| Piece | Decision |
|---|---|
| Session ID | ULID prefixed `as_`. If an agent hook provides `session_id`, store it as `vendor_session_id` and don't reuse it as the primary key |
| Shared crate | `session`: ID generation, ledger read/write, agent detection from hook JSON, state paths |
| Cross-link | `wt-guard` snapshot trailers include `Session: as_…` when `AGENTSCOPE_SESSION` is set; the `agentscope` ledger lists worktrees, so `agentscope show` links to `wt-guard ls --session` |
| Paths | `~/.config/<tool>/config.toml`; `${XDG_STATE_HOME:-~/.local/state}/<tool>/` on both OSes (predictable for other tools) |
| Distribution | Homebrew tap (`brew install <you>/tap/wt-guard`), `cargo install`, signed and notarised macOS universal binaries, Linux musl static |
| License | MIT/Apache-2.0; schemas CC0 |

---

## 5. Milestones and validation

| Milestone | Scope | Effort (solo) |
|---|---|---|
| M0 experiments | Verify: no git hook on worktree remove; Codex/Gemini hook JSON; CC `WorktreeRemove` blocking; LFS/sparse snapshot behaviour; snapshot latency on a 100k-file repo | 2–3 evenings |
| **wt-guard MVP (weekend 1–2)** | F1–F5: snap, vault, dedupe, ls/show/restore, init (timer + CC hooks), brew tap | ~16–20 h |
| wt-guard v0.2 | Git shim, `rm`/undo quarantine, Codex/Cursor/Gemini hooks, retention, MCP | ~2 weekends |
| agentscope v0.1 | `mcp` wrapper + `run` on Linux (slice) and macOS (pgid + env scan) + owner-gone sweep + ledger v1 | ~3 weekends |
| agentscope v0.2 | `ps` accounting, Docker shim, `attach --from-hook`, timers | ~2 weekends |
| v1.0 (both) | Windows (Job Objects), schema freeze, integrations with Poo/tidegauge/Leftovers | ~1–2 months part-time |

**Launch channels:**
- Helpful, non-spam comments (with a workaround) on Claude Code #96162, #77268, #91405, #119323 and #56349.
- Cursor forum threads "Archiving an agent deletes its dirty worktree…" and "Cursor deletes active git worktree regularly".
- For agentscope: Claude Code #1935/#79567, Codex #30408/#18881/#26984, MCP TS SDK #2023.
- Show HN; r/ClaudeAI, r/ClaudeCode, r/cursor, r/ChatGPTCoding, r/commandline; dev.to post "Recover a deleted agent worktree in one command".

**30-day pass/kill thresholds (per tool):**

| Metric | Pass | Kill / rethink |
|---|---|---|
| GitHub stars | ≥ 150 | < 40 |
| Release downloads + brew tap installs | ≥ 300 | < 75 |
| Issues/PRs from non-authors | ≥ 5 | 0 |
| Testimonials ("restored my work" / "0 orphans") | ≥ 2 | 0 |
| Integration interest (Poo/tidegauge/Leftovers maintainers reply) | ≥ 1 | — |

If `wt-guard` passes and `agentscope` fails, fold `agentscope mcp` into a tiny standalone wrapper and drop the launcher.

---

## 6. Open questions and caveats

- **Not verified this round:** the user-supplied issues #74719, #56639, #88255, #27753, #89199, #84240, #15211, #50783, #67163, #107433 and #28860 (search budget exhausted; #74719 could not be found). Reaction and comment counts for all issues. #1935 status (probably open). Treat these as unverified until checked via the GitHub API.
- **Hook details marked "verify":** Codex `SessionEnd` and JSON shapes; Gemini deny payload; Claude Code `WorktreeRemove` blocking semantics (docs conflict); whether a git hook exists for worktree removal (believed none).
- **Cursor rebrand:** Cursor's docs and forum now show "Grok Build" branding on hooks and some threads. The reason was not researched; agent-window hook names and paths still use `.cursor/hooks.json`.
- **Gemini CLI:** a docs banner says unpaid and Google One users were moved to Antigravity CLI on 2026-06-18, so Antigravity adapter priority may need to rise.
- **macOS env scanning** is best-effort (exec-time env only; same user; some binaries hidden), so the launcher's ancestry tracking and the MCP wrapper are the primary mechanisms and the env sweep is the backstop.
- **Vendor-pace risk:** Claude Code ships fixes weekly (2.1.2xx releases in Sep–Oct 2026). Re-check the worktree and MCP sections of its changelog before each release of these tools, and drop features vendors fully absorb.
- **Assumptions:**
  - macOS `/tmp` purge timing.
  - Whether the `cleanupPeriodDays` default of 30 (confirmed in Anthropic's settings reference, which describes it for transcripts and app data) is the value that governs the worktree sweep.
  - Effort estimates.
  - Launch thresholds (judgement calls calibrated to comparable niche dev tools, not measured data).
