#!/bin/sh
# E10: submodules of a linked worktree: where is their git dir, and does it survive removal?
# E11: a split replacement for `git add -A` (add -u, ls-files -o, update-index --add) that can
#      skip nested repositories and oversized files. Usage: ... [file-count for timing, 0 skips]
. "$(dirname "$0")/lib.sh"
set +e

title "E10 submodule git dir of a linked worktree"
E="$M0_ROOT/e10"; rm -rf "$E"; mkdir -p "$E"
allow="-c protocol.file.allow=always"
new_repo "$E/lib"; ( cd "$E/lib"; printf 'lib\n' >l.txt; git add -A; git commit -qm lib )
new_repo "$E/main"; cd "$E/main"; printf 'm\n' >m.txt; git add -A; git commit -qm base
# shellcheck disable=SC2086
git $allow submodule add -q "$E/lib" vendor/lib >/dev/null 2>&1; git commit -qm 'add submodule'
git worktree add -q -b feat "$E/wt"
# shellcheck disable=SC2086
git -C "$E/wt" $allow submodule update -q --init >/dev/null 2>&1
subgd=$(git -C "$E/wt/vendor/lib" rev-parse --absolute-git-dir)
note "submodule git dir for the linked worktree: .../$(printf '%s' "$subgd" | sed 's|.*/main/||')"
( cd "$E/wt/vendor/lib"; printf 'local fix\n' >fix.txt; git add -A; git commit -qm 'unpushed submodule commit' )
subtip=$(git -C "$E/wt/vendor/lib" rev-parse HEAD)
# What the spec proposes: keep the submodule's snapshot ref in the submodule's own git dir.
git -C "$E/wt/vendor/lib" update-ref refs/agent-backup/test "$subtip"
not_ok "plain 'git worktree remove' refuses a worktree that has a submodule" git -C "$E/main" worktree remove "$E/wt"
git -C "$E/main" worktree remove --force "$E/wt"
if [ -d "$subgd" ]; then
  note "the submodule git dir survived the removal"
else
  note "FINDING: the submodule's git dir, and any snapshot ref stored in it, is deleted with the worktree"
fi
if git -C "$E/main" cat-file -e "$subtip^{commit}" 2>/dev/null; then
  note "the unpushed submodule commit is in the superproject's object database"
else
  note "FINDING: the unpushed submodule commit is not in the superproject's object database either, so it is lost"
fi

FILTER='
import os, sys
cap = int(sys.argv[1]); out = []
for p in sys.stdin.buffer.read().split(b"\0"):
    if not p: continue
    if p.endswith(b"/"):
        sys.stderr.write("nested repo %s\n" % p.decode()); continue
    if os.lstat(p).st_size > cap:
        sys.stderr.write("large file %s\n" % p.decode()); continue
    out.append(p)
sys.stdout.buffer.write(b"\0".join(out) + (b"\0" if out else b""))
'
# split_wtree <shadow index> <cap bytes>: prints the W tree; what it skipped goes to .split.err.
# Must run from the top of the worktree.
split_wtree() {
  [ -f "$1" ] || cp -p .git/index "$1"
  GIT_INDEX_FILE="$1" git add -u -- . 2>/dev/null
  GIT_INDEX_FILE="$1" git ls-files -z --others --exclude-standard \
    | python3 -c "$FILTER" "$2" 2>"$M0_ROOT/.split.err" \
    | GIT_INDEX_FILE="$1" git update-index --add -z --stdin
  GIT_INDEX_FILE="$1" git write-tree
}

title "E11 split add with a size cap and nested repositories"
R="$M0_ROOT/e11"; rm -rf "$R"; new_repo "$R"; cd "$R"
printf 'a1\n' >a.txt; printf 'b1\n' >b.txt; git add -A; git commit -qm base
printf 'a2\n' >a.txt; rm b.txt; printf 'u\n' >u.txt; mkdir dir; printf 'n\n' >dir/n.txt
ln -s a.txt link; printf '#!/bin/sh\n' >run.sh; chmod +x run.sh
head -c 3145728 /dev/zero >big.bin                       # 3 MiB, over the 1 MiB cap used below
new_repo scratch; printf 'x\n' >scratch/f.txt            # nested repo with no commits
mkdir vendor; new_repo vendor/inner; ( cd vendor/inner; printf 'd\n' >d.txt; git add -A; git commit -qm i )

cp -p .git/index "$M0_ROOT/.e11.ref"
if GIT_INDEX_FILE="$M0_ROOT/.e11.ref" git add -A -- . >/dev/null 2>&1; then
  note "git add -A succeeds on this tree"
else
  note "git add -A fails on this tree (the nested repo with no commits), as in E3c"
fi
idx0=$(sha .git/index); shd="$M0_ROOT/.e11.shadow"; rm -f "$shd"
T=$(split_wtree "$shd" 1048576)
eq "tracked edit captured" a2 "$(git show "$T:a.txt")"
not_ok "b.txt is absent from W (tracked deletion recorded)" git cat-file -e "$T:b.txt"
eq "untracked files captured" "u n" "$(git show "$T:u.txt") $(git show "$T:dir/n.txt")"
eq "symlink and exec bit kept" "120000 100755" "$(git ls-tree "$T" link | cut -d' ' -f1) $(git ls-tree "$T" run.sh | cut -d' ' -f1)"
not_ok "big.bin is absent from W (over the cap)" git cat-file -e "$T:big.bin"
eq "nested repositories are left out of W" "" "$(git ls-tree "$T" scratch vendor/inner)"
note "skipped and reported: $(tr '\n' ';' <"$M0_ROOT/.split.err")"
eq "real index unchanged" "$idx0" "$(sha .git/index)"
n2=$(GIT_INDEX_FILE="$shd" git ls-files -z --others --exclude-standard | tr -cd '\0' | wc -c | tr -d ' ')
note "second pass: ls-files -o against the shadow index lists $n2 entries (only the skipped ones), so the size check stays incremental"
rm -rf scratch vendor big.bin; rm -f "$shd"
eq "split add and add -A produce the same W tree on an ordinary tree" "$(wtg_wtree "$R")" "$(split_wtree "$shd" 1048576)"

N=${1:-0}
if [ "$N" -gt 0 ]; then
  title "E11 timing, $N tracked files, 20 modified, 3,005 untracked"
  R="$M0_ROOT/e11big"; rm -rf "$R"; new_repo "$R"
  python3 - "$R" "$N" <<'PY'
import os, sys
root, n = sys.argv[1], int(sys.argv[2])
for d in range(n // 100):
    p = os.path.join(root, "src", f"d{d // 50:03d}", f"m{d:04d}"); os.makedirs(p, exist_ok=True)
    for f in range(100):
        with open(os.path.join(p, f"f{f:03d}.txt"), "w") as fh: fh.write(f"file {d} {f}\n" + "x" * 200 + "\n")
PY
  cd "$R"; git add -A; git commit -qm base
  python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
for d in range(20):
    with open(os.path.join(root, "src", "d000", f"m{d:04d}", "f000.txt"), "a") as fh: fh.write("edit\n")
p = os.path.join(root, "generated"); os.makedirs(p, exist_ok=True)
for u in range(3005):
    with open(os.path.join(p, f"g{u:04d}.txt"), "w") as fh: fh.write(f"gen {u}\n" + "y" * 2000 + "\n")
PY
  a="$M0_ROOT/.big.a"; s="$M0_ROOT/.big.s"; rm -f "$a" "$s"
  add_all() { wtg_wtree_shadow "$R" "$a"; }
  split_()  { split_wtree "$s" 52428800; }
  eq "both methods agree on the W tree" "$(add_all)" "$(split_)"
  bench "overhead of the timer itself (no-op)" true
  bench "add -A on a persistent shadow index" add_all
  bench "split add on a persistent shadow index" split_
fi
