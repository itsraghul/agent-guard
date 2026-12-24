#!/bin/sh
# E3: edge cases for the snapshot algorithm. Each section is independent.
. "$(dirname "$0")/lib.sh"
set +e
E="$M0_ROOT/e3"; rm -rf "$E"; mkdir -p "$E"
base() { new_repo "$1"; ( cd "$1"; printf 'line\n' >f.txt; git add -A; git commit -qm base ); }

title "E3a index with unmerged entries (merge conflict in progress)"
R="$E/a"; base "$R"; cd "$R"
git checkout -q -b other; printf 'other\n' >f.txt; git commit -qam other
git checkout -q main; printf 'main\n' >f.txt; git commit -qam main
git merge other >/dev/null 2>&1
cp .git/index "$M0_ROOT/.u.idx"
if GIT_INDEX_FILE="$M0_ROOT/.u.idx" git write-tree >/dev/null 2>&1; then
  note "write-tree works with unmerged entries"
else
  note "FINDING: write-tree FAILS on an index with unmerged entries, so the spec's I tree cannot be built mid-conflict"
fi
idx0=$(sha .git/index)
if wtg_snap "$R" e3a; then
  pass "a snapshot is still produced mid-merge"
  if git show "$SNAP:f.txt" | grep -q '<<<<<<<'; then pass "W holds the file with conflict markers"; else fail "W lacks conflict markers"; fi
  eq "index commit is absent (a fallback is needed)" "" "$SNAP_I"
  eq "real index, with its conflict stages, is unchanged" "$idx0" "$(sha .git/index)"
  ok "MERGE_HEAD can be read for metadata" git rev-parse -q --verify MERGE_HEAD
  note "unmerged stage entries: $(git ls-files -u | wc -l | tr -d ' ') (must be kept as metadata to restore the conflict state)"
else
  fail "no snapshot mid-merge"
fi

title "E3b nested git repository that has commits (for example a clone inside the worktree)"
R="$E/b"; base "$R"; mkdir -p "$R/vendor"; new_repo "$R/vendor/inner"
( cd "$R/vendor/inner"; printf 'data\n' >important.txt; git add -A; git commit -qm inner )
if wtg_snap "$R" e3b; then
  eq "nested repo is recorded as a gitlink only" 160000 "$(git -C "$R" ls-tree "$SNAP" vendor/inner | cut -d' ' -f1)"
  if git -C "$R" cat-file -e "$SNAP:vendor/inner/important.txt" 2>/dev/null; then
    note "nested repo file content is in the snapshot"
  else
    note "FINDING: files inside a nested repo are NOT captured (only its HEAD commit id, whose objects live in the nested .git)"
  fi
else
  note "FINDING: git add -A failed: $(tr '\n' ' ' <"$M0_ROOT/.add.err")"
fi

title "E3c nested git repository with no commits (git init, files, nothing committed)"
R="$E/c"; base "$R"; new_repo "$R/scratch"; printf 'x\n' >"$R/scratch/f.txt"; printf 'top\n' >"$R/top.txt"
if wtg_snap "$R" e3c; then
  if git -C "$R" cat-file -e "$SNAP:scratch/f.txt" 2>/dev/null; then note "files of the empty nested repo are captured as plain files"; else note "FINDING: empty nested repo content is not captured"; fi
  ok "sibling untracked file still captured" git -C "$R" cat-file -e "$SNAP:top.txt"
else
  note "FINDING: git add -A FAILS for the whole worktree, so no snapshot is taken at all: $(tr '\n' ' ' <"$M0_ROOT/.add.err")"
fi

title "E3d commit identity"
R="$E/d"; base "$R"; tree=$(git -C "$R" rev-parse 'HEAD^{tree}'); mkdir -p "$E/nohome"
noid() { env -u GIT_AUTHOR_NAME -u GIT_AUTHOR_EMAIL -u GIT_COMMITTER_NAME -u GIT_COMMITTER_EMAIL HOME="$E/nohome" "$@"; }
if noid git -C "$R" commit-tree "$tree" -m x >/dev/null 2>&1; then
  note "commit-tree works on this host with no configured identity (auto-detected from the OS account)"
else
  note "FINDING: commit-tree fails with no configured identity"
fi
if noid git -C "$R" -c user.useConfigOnly=true commit-tree "$tree" -m x >/dev/null 2>&1; then
  note "commit-tree works with user.useConfigOnly=true"
else
  note "FINDING: commit-tree fails when user.useConfigOnly=true and no identity is set. wt-guard must pass its own identity in the environment"
fi

title "E3e split index"
R="$E/e"; base "$R"; cd "$R"
for i in 1 2 3 4 5 6 7 8; do printf '%s\n' "$i" >"s$i.txt"; done; git add -A; git commit -qm more
git update-index --split-index; printf 'chg\n' >s1.txt; git add s1.txt
sh0=$(ls .git | grep '^sharedindex' | sort | tr '\n' ' '); idx0=$(sha .git/index)
printf 'new\n' >untracked.txt
if wtg_snap "$R" e3e; then
  eq "sharedindex files in the git dir are unchanged" "$sh0" "$(ls .git | grep '^sharedindex' | sort | tr '\n' ' ')"
  eq "real index unchanged" "$idx0" "$(sha .git/index)"
  eq "untracked file captured with a split index" new "$(git show "$SNAP:untracked.txt")"
  ok "repository still healthy (git status)" git status --porcelain
else
  fail "snapshot failed with a split index"
fi

title "E3f plain git can restore a snapshot without wt-guard"
R="$E/f"; base "$R"; printf 'edited\n' >"$R/f.txt"; printf 'u\n' >"$R/u.txt"
wtg_snap "$R" e3f
git -C "$R" worktree add -q --detach "$E/f-clean" HEAD
if git -C "$E/f-clean" stash apply "$SNAP" >/dev/null 2>&1; then
  eq "git stash apply <snapshot> restores the tracked edit" edited "$(cat "$E/f-clean/f.txt")"
  eq "git stash apply <snapshot> restores the untracked file" u "$(cat "$E/f-clean/u.txt" 2>/dev/null)"
else
  note "git stash apply does not accept a snapshot commit"
fi
git -C "$R" worktree add -q --detach "$E/f-direct" "$SNAP" 2>/dev/null
eq "git worktree add <dir> <snapshot> checks out the full state" "edited u" "$(cat "$E/f-direct/f.txt") $(cat "$E/f-direct/u.txt")"

title "E3g worktree lock semantics"
R="$E/g"; base "$R"; git -C "$R" worktree add -q -b lk "$E/g-wt"
git -C "$R" worktree lock --reason 'wt-guard: active session' "$E/g-wt"
not_ok "remove --force refuses a locked worktree" git -C "$R" worktree remove --force "$E/g-wt"
ok "remove --force --force deletes a locked worktree" git -C "$R" worktree remove --force --force "$E/g-wt"

title "E3h unborn HEAD (repository with no commits)"
R="$E/h"; new_repo "$R"; printf 'first\n' >"$R/first.txt"
if wtg_snap "$R" e3h; then
  eq "file captured with an unborn HEAD" first "$(git -C "$R" show "$SNAP:first.txt")"
else
  fail "snapshot failed with an unborn HEAD"
fi

title "E3i sparse checkout"
R="$E/i"; new_repo "$R"; cd "$R"; mkdir in out; printf 'a\n' >in/a.txt; printf 'b\n' >out/b.txt
git add -A; git commit -qm base
git sparse-checkout set --cone in >/dev/null 2>&1
not_ok "out/b.txt is absent from disk after sparse-checkout" test -e out/b.txt
printf 'a2\n' >in/a.txt
if wtg_snap "$R" e3i; then
  ok "file outside the sparse cone is still in W (not recorded as deleted)" git cat-file -e "$SNAP:out/b.txt"
  eq "edit inside the cone captured" a2 "$(git show "$SNAP:in/a.txt")"
else
  fail "snapshot failed with sparse checkout"
fi

title "E3j end-of-line conversion"
R="$E/j"; base "$R"; cd "$R"; git config core.autocrlf true
printf 'one\r\ntwo\n' >mixed.txt
orig=$(sha mixed.txt)
if wtg_snap "$R" e3j; then
  git cat-file -p "$SNAP:mixed.txt" >"$M0_ROOT/.blob"
  git worktree add -q --detach "$E/j-out" "$SNAP" 2>/dev/null
  if [ "$orig" = "$(sha "$M0_ROOT/.blob")" ] && [ "$orig" = "$(sha "$E/j-out/mixed.txt")" ]; then
    note "mixed line endings survive a snapshot and checkout under core.autocrlf=true"
  else
    note "FINDING: with core.autocrlf=true a file with mixed line endings does not round-trip byte-identically (blob same: $([ "$orig" = "$(sha "$M0_ROOT/.blob")" ] && echo yes || echo no), checkout same: $([ "$orig" = "$(sha "$E/j-out/mixed.txt")" ] && echo yes || echo no))"
  fi
else
  note "FINDING: git add -A failed under core.autocrlf=true: $(tr '\n' ' ' <"$M0_ROOT/.add.err")"
fi
