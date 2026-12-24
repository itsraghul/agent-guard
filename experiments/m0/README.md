# M0 experiments

Small scripts that test the assumptions in [the spec](../../docs/spec/research-2026-12.md) against real git and a real process table. [docs/analysis.md](../../docs/analysis.md) explains what each result means.

```bash
sh experiments/m0/run-all.sh
```

Pass a file count to change the size of the timing repository, or `0` to skip timing. Everything runs in a directory made by `mktemp` and removed at exit. The scripts ignore your git config and identity.

Reading the output: `PASS` and `FAIL` are assertions. A `NOTE` line that contains `FINDING` is a result that contradicts the spec. On macOS, four `FAIL` lines are expected and are findings themselves: two in E7 (Apple binaries hide their environment) and two in E8 (`poll` does not report the hang-up).

| Script | Question | Result on macOS 26.6, git 2.50.1 |
|---|---|---|
| `01-noninterference.sh` (E1) | Does a temp-index snapshot leave the real index and working tree alone, and capture everything? | Yes |
| `02-survive-and-restore.sh` (E2) | Do snapshots survive removal, branch deletion and gc? Does restore reproduce the state? Is the spec's dedupe key safe? | Yes, yes, and no: it loses commits |
| `03-edge-cases.sh` (E3) | Merge conflicts, nested repositories, identity, split index, plain-git restore, locks, unborn HEAD, sparse checkout, line endings | Five findings; the rest hold |
| `04-git-hooks-fired.sh` (E4) | Which git hooks fire on destructive commands? | None on `worktree remove`, `worktree prune` or `clean` |
| `05-perf.sh` (E5) | Snapshot latency on 50,000 files | The spec's method misses its budget; a shadow index meets it |
| `06-ignored-listing.sh` (E6) | Cost of listing ignored files beside a large `node_modules` | 40,005 entries, or 7 with `--directory` |
| `07-macos-proc-env.sh` (E7) | Which processes expose an environment tag? | Not Apple's own binaries |
| `08-stdin-hup.py` (E8) | Can a wrapper detect a vanished client without relaying stdio? | Yes with kqueue, no with `poll` |
| `09-missed-edits.sh` (E9) | Does copying the index miss edits? | Yes, unless the copy keeps the modification time; flagged files are missed too |
| `10-submodules-and-split-add.sh` (E10, E11) | Do submodule git dirs survive worktree removal? Can `git add -A` be replaced by a version that skips nested repositories and large files? | No, and yes at the same speed |

`lib.sh` holds the shared helpers, including `wtg_snap`, a shell prototype of the snapshot algorithm with the modification-time fix applied.

Recorded runs:

- `results-2026-12-24-macos-arm64.txt`: the suite run on its own.
- `results-2026-12-24-macos-arm64-busy.txt`: the same suite while other work was running, kept to show how far timings move under load.
