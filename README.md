# agent-guard

Working name for a repository that holds two small tools for people who run coding agents in git worktrees.

- **wt-guard**: worktree insurance. It snapshots an agent worktree to refs that survive deletion of the worktree, and restores one in a single command. It never deletes or kills anything.
- **agentscope** (name will change): session containment. It tags what an agent session starts, records it in a ledger, and tears it down when the session ends or dies.

## Status

Not released, and not ready to rely on yet.

| | |
|---|---|
| wt-guard `snap`, `ls`, `show`, `restore` | Work, with 55 tests against real repositories. macOS only so far |
| Saving gitignored files such as `.env` | Not built |
| Automatic snapshots: Claude Code hooks, timer, `init` | Not built. Today a snapshot happens when you run `wt-guard snap` |
| Retention | Not built. Snapshots accumulate until you delete their refs |
| agentscope | A stub that prints "not implemented yet" |

[docs/plan.md](docs/plan.md) section 3.1 has the detail.

## Using wt-guard today

```bash
cargo build --release
```

The binary is `target/release/wt-guard`. Run it inside any worktree:

```
$ wt-guard snap
snapshot s_3352606: 3 changed file(s) in /work/fix-login
```

A snapshot holds every tracked file as it is on disk, every untracked file that is not ignored, and what was staged. It does not touch your index, your working tree or your stash. When the worktree and its branch are gone:

```
$ wt-guard ls
ID         WHEN      WORKTREE         TRIGGER  FILES  STATUS
s_3352606  just now  /work/fix-login  manual   3      worktree MISSING

$ wt-guard restore s_3352606 --to ../fix-login-back
restored s_3352606 to /work/fix-login-back (branch wt-restored/fix-login)

$ git -C ../fix-login-back status --short
 M main.rs
AM plan.txt
?? todo.txt
```

`wt-guard show ID` lists what a snapshot holds and what it left out. `restore --dry-run` prints the steps without doing them.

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

- Gitignored files, until the vault is built.
- A git repository nested inside the worktree that the outer repository does not track. Its files and its commits are not saved.
- Untracked files over 50 MB (`--max-file-mb` changes the limit). Stage the file and it is saved whatever its size.
- Files that cannot be read, sockets and FIFOs, and the few paths git refuses to store.

A snapshot taken in the middle of a conflicted merge keeps the files with their conflict markers and keeps the other side's commits reachable, but restore does not put the merge itself back in progress. Submodule contents are not saved, only the commit each submodule was at.

## Where things are

| Path | What it is |
|---|---|
| [docs/spec/research-2026-12.md](docs/spec/research-2026-12.md) | The research and build spec the project started from, unedited |
| [docs/analysis.md](docs/analysis.md) | What testing confirmed, what had to change in the spec, and the open decisions |
| [docs/plan.md](docs/plan.md) | The snapshot algorithm as built, work packages, status and measurements |
| [experiments/m0](experiments/m0) | The experiments behind the analysis, runnable, with recorded results |
| [experiments/bench](experiments/bench) | Snapshot latency on a generated 50,000-file repository |
| `crates/wt-guard` | The wt-guard binary and its tests |
| `crates/agentscope` | Stub |
| `crates/session` | Code both will share |

## Build and check

Needs Rust 1.89 or newer and git. There are no other dependencies.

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
