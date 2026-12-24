#!/bin/sh
# Latency of `wt-guard hook claude` (release build) on a generated repository.
# Usage: sh experiments/bench/hook-latency.sh [file-count, default 50000]
# Works in a throwaway directory and removes it afterwards. Needs git, python3, perl, cargo.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo_root=$(cd "$here/../.." && pwd)
N=${1:-50000}
( cd "$repo_root" && cargo build --release --offline -q -p wt-guard )
M0_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/wtg-hook.XXXXXX"); export M0_ROOT
trap 'rm -rf "$M0_ROOT"' EXIT INT TERM
. "$here/../m0/lib.sh"
set +e
export XDG_STATE_HOME="$M0_ROOT/state"
R="$M0_ROOT/repo"; new_repo "$R"
python3 - "$R" "$N" <<'PY'
import os, sys
root, n = sys.argv[1], int(sys.argv[2])
for d in range(n // 100):
    p = os.path.join(root, "src", f"d{d // 50:03d}", f"m{d:04d}"); os.makedirs(p, exist_ok=True)
    for f in range(100):
        with open(os.path.join(p, f"f{f:03d}.txt"), "w") as fh: fh.write(f"file {d} {f}\n" + "x" * 200 + "\n")
PY
cd "$R"; git add -A; git commit -qm base; git worktree add -q -b wt ../wt
python3 - "$repo_root/target/release/wt-guard" "$R" "$N" <<'PY'
import json, os, statistics, subprocess, sys, time
exe, repo, n = sys.argv[1:]
def hook(name, command=None):
    e = {"hook_event_name": name, "session_id": "bench", "cwd": repo}
    if command: e.update(tool_name="Bash", tool_input={"command": command})
    t = time.perf_counter(); subprocess.run([exe, "hook", "claude"], input=json.dumps(e).encode(), check=True)
    return (time.perf_counter() - t) * 1000
def edit(d): open(os.path.join(d, "src/d000/m0000/f001.txt"), "a").write("x\n")
def show(label, runs): print(f"{label:<58} median {statistics.median(runs):6.0f} ms   worst {max(runs):6.0f} ms   ({len(runs)} runs)")
wt = os.path.join(os.path.dirname(repo), "wt")
print(f"wt-guard hook claude, {n} tracked files, load {os.getloadavg()[0]:.1f}")
show("harmless Bash command", [hook("PreToolUse", "cargo test") for _ in range(30)])
show("SessionStart, first snapshot of the worktree", [hook("SessionStart")])
show("Stop, nothing changed", [hook("Stop") for _ in range(15)])
def one(): edit(repo); return hook("PreToolUse", "rm -rf build")
show("rm -rf build, one file edited", [one() for _ in range(15)])
hook("PreToolUse", "git worktree remove ../wt")
def two(): edit(repo); edit(wt); return hook("PreToolUse", "git worktree remove --force ../wt")
show("git worktree remove, both worktrees edited", [two() for _ in range(15)])
PY
