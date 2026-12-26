# agent-guard

[![Tests](https://github.com/itsraghul/agent-guard/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/itsraghul/agent-guard/actions/workflows/test.yml)

Working name for a repository that holds two small tools for people who run coding agents in git worktrees.

- **wt-guard**: worktree insurance. It snapshots an agent worktree to refs that survive deletion of the worktree, and restores one in a single command. It deletes nothing except its own old snapshots, and those only when you run `wt-guard gc` or turn on the timer.
- **sweepup**: session containment. It records every process an agent session starts, and stops the ones still running when the session ends or dies. macOS only so far.

## Status

Not released, and not ready to rely on yet.

| | |
|---|---|
| wt-guard `snap`, `ls`, `show`, `restore` | Work, with 181 tests, 121 of them against real repositories. They run on macOS and Linux for every push |
| Saving gitignored files such as `.env` | Works. Copies are kept outside git, on this machine only |
| Automatic snapshots from Claude Code | Works through `wt-guard hook claude`; tried with a real session on macOS only. `wt-guard init` adds the settings |
| A snapshot every 10 minutes | Works through `wt-guard timer on`; run by the real scheduler on macOS only. The Linux version has been checked by systemd's own file checker, not run by it |
| Cleanup of old snapshots | Works through `wt-guard gc`. The timer runs it once a day for every repository it knows |
| sweepup `run`, `ps`, `show`, `stop`, `clean` | Work on macOS, with 29 tests, 19 of them against real processes. Not yet used with a real agent. On Linux it only says that it does not work there |

[docs/plan.md](docs/plan.md) section 3.1 has the detail.

## Using wt-guard today

The [wt-guard guide](https://itsraghul.github.io/agent-guard/site/) covers setup from start to finish. To install:

```bash
cargo install --locked --git https://github.com/itsraghul/agent-guard wt-guard
```

Or build it in a clone with `cargo build --release`; the binary is then `target/release/wt-guard`. Run it inside any worktree:

```
$ wt-guard snap
snapshot s_93e875e: 2 changed file(s) in /work/fix-cart
  ignored files: 2 saved, 1 left out (`wt-guard show s_93e875e` lists them)
```

A snapshot holds every tracked file as it is on disk, every untracked file, what was staged, and the gitignored files (see below). It does not touch your index, your working tree or your stash. When the worktree and its branch are gone:

```
$ wt-guard ls
ID         WHEN      WORKTREE        TRIGGER  FILES  IGNORED  STATUS
s_93e875e  just now  /work/fix-cart  manual   2      2        worktree MISSING

$ wt-guard restore s_93e875e --to ../fix-cart
restored s_93e875e to /work/fix-cart (branch wt-restored/fix-cart)
restored 2 ignored file(s) from the vault
note: 1 ignored path(s) were not saved; see `wt-guard show s_93e875e`

$ git -C ../fix-cart status --short
 M main.rs
?? todo.txt
```

`wt-guard show ID` lists what a snapshot holds and what it left out. `restore --dry-run` prints the steps without doing them.

### Gitignored files

Files such as `.env` are ignored on purpose, so git cannot bring them back. `snap` copies them to a vault and `restore` puts them back with their permissions:

```
$ wt-guard show s_93e875e
...
ignored files saved (2):
  .env  (24 bytes, mode 600)
  results/run-12.csv  (4 bytes, mode 644)

ignored, not saved:
  heavy directory: node_modules/
```

- **What is saved:** every ignored file, up to 5 MiB per file, 50 MiB and 2,000 files per snapshot. When a limit is reached, `.env`, `.env.*` and `*.local` files go in first.
- **What is not:** directories that are rebuilt from other files, such as `node_modules`, `target`, `dist`, `build`, `.next`, `.venv` and `DerivedData` ([vault.rs](crates/wt-guard/src/vault.rs) has the list). They are never read, only named. So is any ignored directory with more than 2,000 files.
- **Where it goes:** `~/.local/state/wt-guard/repos/<repo>/vault/`, readable by you only. Never into git: snapshot refs can be pushed, and a secret must not travel with them. The cost is that these copies exist on this machine only. A snapshot restored elsewhere, or after the vault is deleted, comes back without them and says so.
- **On restore:** each copy is checked against its recorded hash first, and a file that is already in place is never overwritten.
- `wt-guard snap --no-vault` skips all of this.

### Cleaning up old snapshots

```
$ wt-guard gc --dry-run
  s_2c9e01b  9 d ago  /work/fix-cart
  s_71f0a4d  40 d ago  .
would remove 2 snapshot(s), would keep 31
would remove 1 saved ignored file(s) that no snapshot needs (24 bytes)
nothing was changed; `wt-guard gc` does it
```

`wt-guard gc` cleans up the repository you are in. For each worktree, deleted ones included, it keeps:

- the last 20 snapshots, however old;
- everything from the last 24 hours;
- for 7 days, the last snapshot of each hour, and any snapshot taken just before work was thrown away: ahead of a destructive command, or when the next snapshot on the same commit has fewer changed or ignored files;
- for 30 days, the last snapshot of each day.

A saved ignored file goes when no remaining snapshot needs it. So an old `.env` stays as long as one of the last 20 snapshots of its worktree holds it. If you deleted snapshots by hand, or replaced the repository, their saved files stay for 30 days after their last use, because they may be the last copies. If wt-guard cannot tell whether a file is needed, it keeps it and says so.

Removing a snapshot cannot be undone once git has cleaned up, so look at `--dry-run` first. Files of a repository you have deleted altogether are not found by `gc`; they stay under `~/.local/state/wt-guard/repos/`.

### Automatic snapshots with Claude Code

```bash
wt-guard init
```

`init` shows what it adds to Claude Code's settings (`~/.claude/settings.json`, or the one in `CLAUDE_CONFIG_DIR`) and asks before it writes. `--dry-run` only shows it, and `--yes` does not ask. The rest of the file stays as it is, byte for byte, and the old version is kept beside it as `settings.json.before-wt-guard-<time>`. Running it again changes nothing. A file it does not understand is left alone.

To do it by hand, merge this into the `hooks` part of the file, with the full path to `wt-guard` in each command. An app started from the desktop may not have the `PATH` your terminal has:

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "wt-guard hook claude", "async": true }] }],
    "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "wt-guard hook claude", "timeout": 15 }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "wt-guard hook claude", "async": true }] }],
    "SubagentStop": [{ "hooks": [{ "type": "command", "command": "wt-guard hook claude", "async": true }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "wt-guard hook claude", "timeout": 15 }] }]
  }
}
```

The `timeout` on `SessionEnd` matters: without one, Claude Code gives all `SessionEnd` hooks 1.5 seconds together.

- **At the start and end of a session and after every turn** it snapshots the worktree the session is in. If nothing changed, nothing is added.
- **Before a destructive shell command** it snapshots the worktree the command runs in and every worktree the command could delete. Those commands are `rm -r`, `find -delete`, `git clean`, `git reset --hard`, `git worktree remove` and `prune`, `git rm -r`, `git stash -u`, and the forms of `git checkout`, `git switch` and `git restore` that discard changes. Any other command is let through in a few milliseconds.
- **It never blocks the agent.** It always exits 0, prints nothing, and gives up after 10 seconds when the agent is waiting. What it did, and any error, is in `~/.local/state/wt-guard/hook.log`.

It works out what a command is aimed at from its text: it follows `cd`, variables and loops in the same command, wildcards and pipes. It does not see a variable set somewhere else (`rm -rf "$DIR"`; the worktree you are in is still snapshotted), a script that deletes, or cleanup that Claude Code does itself, such as the "Remove worktree" choice on exit. The snapshots taken after each turn are the cover for those. It also cannot help when the main repository itself is deleted, because the snapshots are inside it.

### A snapshot every 10 minutes

```bash
wt-guard timer on
```

The hooks see what Claude Code does. The timer covers the rest: a script, another program, an agent without hooks. It says what it sets up and asks first; `--dry-run` shows the exact file.

- **Every 10 minutes** it snapshots each worktree of every repository wt-guard has taken a snapshot in before. An unchanged worktree gets no new snapshot. It never touches a repository you have not used wt-guard in.
- **Once a day** it cleans those repositories up, with the rules of `wt-guard gc` above.
- **On macOS** launchd runs it, at low priority. Repositories in Desktop, Documents, Downloads, iCloud and on other disks are left out, because macOS would ask for permission at a moment you do not expect. The hooks and `wt-guard snap` still work there. macOS may tell you once that a background item was added.
- **On Linux** a systemd user timer runs it.

`wt-guard timer status` shows the last run and which repositories are watched, and `wt-guard timer off` removes it; the snapshots stay. Every run is one line in `~/.local/state/wt-guard/timer.log`. `wt-guard snap --all` does the same round once, by hand and without the cleanup.

The timer keeps the `PATH` of the terminal you turned it on in. If git or a filter such as git-lfs moves, run `wt-guard timer on` again.

### Without wt-guard

A snapshot is an ordinary commit under `refs/agent-backup/`, shaped like a stash. Plain git restores it:

```bash
git for-each-ref refs/agent-backup
```

```bash
git worktree add ../recovered <commit>
```

`git stash apply <commit>` works too, in a worktree checked out at the snapshot's `Head`.

### What a snapshot leaves out

Each of these is named in the output of `snap` and in `show`, never dropped quietly:

- Gitignored files in heavy directories or over the vault's limits, as described above.
- A git repository nested inside the worktree that the outer repository does not track. Its files and its commits are not saved.
- Untracked files over 50 MB (`--max-file-mb` changes the limit). Stage the file and it is saved whatever its size.
- Files that cannot be read, sockets and FIFOs, and the few paths git refuses to store.

A snapshot taken in the middle of a conflicted merge keeps the files with their conflict markers and keeps the other side's commits reachable, but restore does not put the merge itself back in progress. Submodule contents are not saved, only the commit each submodule was at.

## Using sweepup today

Agents leave things running: dev servers, file watchers, helpers that detached themselves. Start the agent through sweepup and they are stopped when the agent is gone, however it ended. The [sweepup guide](https://itsraghul.github.io/agent-guard/site/sweepup.html) has the same in more detail.

```bash
cargo install --locked --git https://github.com/itsraghul/agent-guard sweepup
```

```bash
sweepup run -- claude
```

The agent runs exactly as before: same terminal, same Ctrl-C and Ctrl-Z, same exit code. A small watcher outside the terminal follows what it starts. When the agent exits, crashes, is killed or its window is closed, what is left gets 2 seconds to exit by itself (`--grace`), then SIGTERM, then SIGKILL 5 seconds later.

| Command | What it does |
|---|---|
| `sweepup run --keep postgres -- claude` | Leaves programs with that name running, and what they started |
| `sweepup ps` | Lists running sessions with their processes and memory |
| `sweepup show ID` | Shows one session, or what was stopped when it ended |
| `sweepup stop ID` | Ends a session now, the agent included |
| `sweepup clean` | Cleans up when the watcher was killed too. Every `run` also does this |

**A dev server you want to outlive the session is stopped as well.** Name it with `--keep`, or start it in another terminal. The name is the program's, as `sweepup show` prints it: a server started with `npm run dev` is `node`.

What it does not stop:

- Anything the agent did not start itself: Docker containers, `launchctl` jobs, apps started with `open`, and commands given to a tmux server that was already running. Another program starts those.
- Processes of another user, such as those started with `sudo`. They are reported.
- A process that detached and turned into another program before the watcher saw it. That takes well under a millisecond, and is caught at the end unless it became one of Apple's own programs.

It never picks a process by name, and checks before every signal that the pid still belongs to the same process. A browser or other app that the agent opened stays open. One exception: if the agent asks a running editor for a new window and the editor hands on its environment, a background job left behind by a closed terminal in that window is stopped too. Records are in `~/.local/state/sweepup`, hold program names but no arguments, and are removed after 30 days.

## Where things are

| Path | What it is |
|---|---|
| [docs/index.html](docs/index.html), [docs/site](docs/site) | The [docs site](https://itsraghul.github.io/agent-guard/): a home page, a guide for each tool, and how wt-guard works |
| [docs/spec/research-2026-12.md](docs/spec/research-2026-12.md) | The research and build spec the project started from, unedited |
| [docs/analysis.md](docs/analysis.md) | What testing confirmed, what had to change in the spec, and the open decisions |
| [docs/plan.md](docs/plan.md) | The snapshot algorithm as built, work packages, status and measurements |
| [experiments/m0](experiments/m0) | The experiments behind the analysis, runnable, with recorded results |
| [experiments/bench](experiments/bench) | Snapshot latency on a generated 50,000-file repository |
| `crates/wt-guard` | The wt-guard binary and its tests |
| `crates/sweepup` | The sweepup binary and its tests |
| `crates/session` | Code both share: where state is kept, and UTC time |

## Build and check

Needs Rust 1.89 or newer and git. The external crates are `serde_json` and, for sweepup, `libc`.

```bash
cargo test
```

```bash
sh experiments/m0/run-all.sh
```

```bash
sh experiments/bench/snap-latency.sh
```

The tests and both scripts work in throwaway directories and ignore your git config. The scripts also need python3 and perl.

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
