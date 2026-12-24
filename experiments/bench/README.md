# Snapshot latency

```bash
sh experiments/bench/snap-latency.sh
```

Builds the release binary, generates a repository (50,000 tracked files by default; pass another count as the first argument) in a directory made by `mktemp`, and times `wt-guard snap` in the cases the plan sets a budget for. Each timed case runs five times and the median is printed. It needs git, python3, perl and cargo, and reuses the helpers in `experiments/m0/lib.sh`.

The budget is 200 ms at the median for a snapshot that uses the shadow index ([docs/plan.md](../../docs/plan.md), section 3).

Recorded run:

- `results-2026-12-24-macos-arm64.txt`: macOS 26.6, Apple git 2.50.1, on a machine busy with other work (load average 7 to 9). Treat the numbers as an upper bound for that machine, not as a clean measurement.

`GIT_TRACE_PERFORMANCE=/some/file wt-guard snap` shows the time each git call takes, which is how the three tuning changes in plan section 3.1 were found.
