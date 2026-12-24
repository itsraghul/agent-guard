#!/bin/sh
# E2: snapshots survive every directory-level deleter, restore reproduces the exact
# state (spec F4), and the spec's dedupe key loses commits (spec 2.7 step 4).
. "$(dirname "$0")/lib.sh"
B="$M0_ROOT/e2"; rm -rf "$B"; mkdir -p "$B"; R="$B/main"; new_repo "$R"
( cd "$R"; printf 'base\n' >f.txt; printf 'keep\n' >k.txt; printf '.env\n' >.gitignore
  git add -A; git commit -qm base )

title "E2a git worktree remove --force, branch -D, gc, then restore"
git -C "$R" worktree add -q -b feat "$B/wt1"
( cd "$B/wt1"
  printf 'committed on feat\n' >feat.txt; git add feat.txt; git commit -qm 'unpushed commit'
  printf 'edited\n' >f.txt                                                  # unstaged
  printf 'staged\n' >s.txt; git add s.txt; printf 'staged then edited\n' >s.txt
  rm k.txt                                                                  # unstaged delete
  mkdir notes; printf 'scratch\n' >notes/n.md )                             # untracked
st0=$(git -C "$B/wt1" status --porcelain -uall)
mkdir "$B/expected"; ( cd "$B/wt1" && tar cf - --exclude './.git' . ) | ( cd "$B/expected" && tar xf - )
tip=$(git -C "$B/wt1" rev-parse HEAD)
wtg_snap "$B/wt1" e2a; S=$SNAP; I=$SNAP_I

git -C "$R" worktree remove --force "$B/wt1"
git -C "$R" branch -q -D feat
git -C "$R" reflog expire --expire=now --all
git -C "$R" gc -q --prune=now
not_ok "worktree directory is gone" test -e "$B/wt1"
ok "snapshot commit survives gc --prune=now" git -C "$R" cat-file -e "$S^{commit}"
ok "unpushed commit of the deleted branch is still reachable" git -C "$R" cat-file -e "$tip^{commit}"

git -C "$R" worktree add -q --detach --no-checkout "$B/restored" "$tip"
git -C "$B/restored" read-tree -u --reset "$S^{tree}"     # working tree and index := W
git -C "$B/restored" read-tree "$I^{tree}"                # index := I, working tree untouched
eq "status after restore equals status before deletion" "$st0" "$(git -C "$B/restored" status --porcelain -uall)"
if diff -r -x .git "$B/expected" "$B/restored" >/dev/null 2>&1; then
  pass "restored files are byte-identical to the deleted worktree"
else
  fail "restored files differ"; diff -r -x .git "$B/expected" "$B/restored" | head -5
fi

title "E2b rm -rf, worktree prune, gc"
git -C "$R" worktree add -q -b feat2 "$B/wt2"
printf 'x\n' >"$B/wt2/x.txt"
wtg_snap "$B/wt2" e2b; S2=$SNAP
rm -rf "$B/wt2"; git -C "$R" worktree prune; git -C "$R" branch -q -D feat2
git -C "$R" reflog expire --expire=now --all; git -C "$R" gc -q --prune=now
eq "untracked content recoverable after rm -rf" x "$(git -C "$R" show "$S2:x.txt" 2>/dev/null)"

title "E2c dedupe on the W tree alone loses commits made after the last snapshot"
git -C "$R" worktree add -q -b feat3 "$B/wt3"
printf 'work\n' >"$B/wt3/w.txt"
wtg_snap "$B/wt3" e2c; S3=$SNAP; W3=$(git -C "$R" rev-parse "$S3^{tree}")
( cd "$B/wt3"; git add -A; git commit -qm 'agent commits its work' )
new=$(git -C "$B/wt3" rev-parse HEAD)
eq "W tree is identical before and after the commit, so spec step 4 would skip" "$W3" "$(wtg_wtree "$B/wt3")"
not_ok "new commit is NOT an ancestor of the earlier snapshot" git -C "$R" merge-base --is-ancestor "$new" "$S3"
# Simulate the skipped snapshot, then a vendor deleter that removes the worktree and its branch.
git -C "$R" worktree remove --force "$B/wt3"; git -C "$R" branch -q -D feat3
git -C "$R" reflog expire --expire=now --all; git -C "$R" gc -q --prune=now
if git -C "$R" cat-file -e "$new^{commit}" 2>/dev/null; then
  note "the commit survived (unexpected)"
else
  note "FINDING: the commit is gone. The dedupe key must include HEAD (and branch), not only W + vault manifest."
fi
