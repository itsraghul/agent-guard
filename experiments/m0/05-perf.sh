#!/bin/sh
# E5: snapshot latency on a synthetic repository (spec budget: hook snapshot p50 < 150 ms,
# p95 < 500 ms on a 50k-file repo). Usage: M0_ROOT=... 05-perf.sh [file-count]
. "$(dirname "$0")/lib.sh"
set +e
N=${1:-50000}
title "E5 snapshot latency, $N tracked files ($(uname -m), git $(git --version | cut -d' ' -f3))"

R="$M0_ROOT/e5"; rm -rf "$R"; new_repo "$R"
python3 - "$R" "$N" <<'PY'
import os, sys
root, n = sys.argv[1], int(sys.argv[2])
for d in range(n // 100):
    p = os.path.join(root, "src", f"d{d // 50:03d}", f"m{d:04d}")
    os.makedirs(p, exist_ok=True)
    for f in range(100):
        with open(os.path.join(p, f"f{f:03d}.txt"), "w") as fh:
            fh.write(f"file {d} {f}\n" + "x" * 200 + "\n")
PY
cd "$R"; git add -A; git commit -qm base
note "index size: $(( $(wc -c <.git/index) / 1024 )) KiB"
bench "overhead of the timer itself (no-op)" true

snap()        { wtg_snap "$R" perf; }
fresh_wtree() { wtg_wtree "$R"; }
shadow_wtree(){ wtg_wtree_shadow "$R" "$M0_ROOT/.shadow.idx"; }
cp_index()    { cp .git/index "$M0_ROOT/.cp.idx"; }
status_()     { git status --porcelain -uall; }

echo "-- clean tree"
bench "cp index" cp_index
bench "git status --porcelain -uall (for comparison)" status_
bench "full snapshot, fresh index copy" snap

echo "-- typical dirty tree: 20 modified, 5 untracked"
python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
for d in range(20):
    with open(os.path.join(root, "src", "d000", f"m{d:04d}", "f000.txt"), "a") as fh: fh.write("edit\n")
for u in range(5):
    with open(os.path.join(root, f"untracked{u}.txt"), "w") as fh: fh.write(f"u{u}\n")
PY
bench "full snapshot, fresh index copy" snap
bench "W tree only, fresh index copy" fresh_wtree
rm -f "$M0_ROOT/.shadow.idx"; shadow_wtree >/dev/null
bench "W tree only, persistent shadow index" shadow_wtree

echo "-- heavy dirty tree: plus 3,000 untracked files (agent generated a lot of output)"
python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
p = os.path.join(root, "generated"); os.makedirs(p, exist_ok=True)
for u in range(3000):
    with open(os.path.join(p, f"g{u:04d}.txt"), "w") as fh: fh.write(f"gen {u}\n" + "y" * 2000 + "\n")
PY
bench "full snapshot, fresh index copy" snap
bench "W tree only, fresh index copy" fresh_wtree
rm -f "$M0_ROOT/.shadow.idx"; shadow_wtree >/dev/null
bench "W tree only, persistent shadow index" shadow_wtree

echo "-- same heavy tree with core.untrackedCache=true"
git config core.untrackedCache true
GIT_OPTIONAL_LOCKS=1 git status >/dev/null 2>&1; GIT_OPTIONAL_LOCKS=1 git status >/dev/null 2>&1
bench "git status --porcelain -uall (for comparison)" status_
bench "W tree only, fresh index copy" fresh_wtree

note "loose objects after the run: $(git count-objects | cut -d' ' -f1), refs under refs/agent-backup: $(git for-each-ref refs/agent-backup | wc -l | tr -d ' ')"
