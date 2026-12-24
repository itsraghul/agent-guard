#!/bin/sh
# Latency of `wt-guard snap` (release build) on a generated repository.
# Usage: sh experiments/bench/snap-latency.sh [file-count, default 50000]
# Works in a throwaway directory and removes it afterwards. Needs git, python3, perl, cargo.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo_root=$(cd "$here/../.." && pwd)
N=${1:-50000}

( cd "$repo_root" && cargo build --release --offline -q -p wt-guard )
WTG="$repo_root/target/release/wt-guard"

M0_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/wtg-bench.XXXXXX"); export M0_ROOT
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
cd "$R"; git add -A; git commit -qm base

snap()          { "$WTG" snap --quiet; }
edit_and_snap() { printf 'x\n' >>src/d000/m0000/f001.txt; "$WTG" snap --quiet; }
once()          { _s=$(now_ms); "$@" >/dev/null 2>&1; _e=$(now_ms); printf 'TIME  %-58s %s ms  (single run)\n' "$ONCE_LABEL" "$((_e - _s))"; }

title "wt-guard snap latency, $N tracked files ($(uname -sm), git $(git --version | cut -d' ' -f3), load $(uptime | sed 's/.*load averages*: //'))"
bench "overhead of the timer itself (no-op)" true
bench "git status --porcelain -uall (for scale)" git status --porcelain -uall

echo "-- clean tree"
ONCE_LABEL="first snapshot (seeds the shadow index)" once snap
bench "nothing changed (dedupe path)" snap
bench "one file edited since the last snapshot" edit_and_snap

echo "-- typical dirty tree: 20 modified, 5 untracked"
python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
for d in range(20):
    with open(os.path.join(root, "src", "d000", f"m{d:04d}", "f000.txt"), "a") as fh: fh.write("edit\n")
for u in range(5):
    with open(os.path.join(root, f"untracked{u}.txt"), "w") as fh: fh.write(f"u{u}\n")
PY
ONCE_LABEL="first snapshot after the edits" once snap
bench "one file edited since the last snapshot" edit_and_snap

echo "-- heavy dirty tree: plus 3,000 untracked files"
python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
p = os.path.join(root, "generated"); os.makedirs(p, exist_ok=True)
for u in range(3000):
    with open(os.path.join(p, f"g{u:04d}.txt"), "w") as fh: fh.write(f"gen {u}\n" + "y" * 2000 + "\n")
PY
ONCE_LABEL="first snapshot after the 3,000 files appear" once snap
bench "one file edited since the last snapshot" edit_and_snap
bench "nothing changed (dedupe path)" snap

echo "-- ignored files: .env, 200 files in results/, a node_modules of 20,000 files"
python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
with open(os.path.join(root, ".gitignore"), "w") as fh: fh.write(".env\nresults/\nnode_modules/\n")
with open(os.path.join(root, ".env"), "w") as fh: fh.write("API_KEY=bench\n")
os.makedirs(os.path.join(root, "results"), exist_ok=True)
for u in range(200):
    with open(os.path.join(root, "results", f"run-{u:03d}.csv"), "w") as fh: fh.write(f"run {u}\n" + "z" * 4000 + "\n")
for d in range(200):
    p = os.path.join(root, "node_modules", f"pkg{d:03d}", "lib"); os.makedirs(p, exist_ok=True)
    for f in range(100):
        with open(os.path.join(p, f"m{f:03d}.js"), "w") as fh: fh.write(f"module.exports = {f}\n")
PY
edit_no_vault()     { printf 'x\n' >>src/d000/m0000/f001.txt; "$WTG" snap --quiet --no-vault; }
edit_env_and_snap() { printf 'x\n' >>.env; "$WTG" snap --quiet; }
ONCE_LABEL="first snapshot with them (201 files copied and hashed)" once snap
bench "one file edited, ignored files hashed again each time" edit_and_snap
sleep 3   # from here the ignored files count as at rest, and their hashes are reused
ONCE_LABEL="one file edited (remembers the hashes)" once edit_and_snap
bench "one file edited, ignored files unchanged" edit_and_snap
bench "the same without the vault (--no-vault)" edit_no_vault
bench "nothing changed (dedupe path)" snap
bench "only .env edited" edit_env_and_snap

note "snapshots kept: $(git for-each-ref refs/agent-backup | wc -l | tr -d " ")"
