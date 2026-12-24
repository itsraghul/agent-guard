#!/bin/sh
# E1: a snapshot must not touch the real index or working tree, and must capture
# tracked changes, staged-vs-unstaged state and untracked files (spec F1).
. "$(dirname "$0")/lib.sh"
title "E1 non-interference and content"

R="$M0_ROOT/e1"; rm -rf "$R"; new_repo "$R"; cd "$R"
printf 'a1\n' >a.txt; printf 'b1\n' >b.txt; printf 'c1\n' >c.txt
printf '.env\nnode_modules/\n' >.gitignore
printf '#!/bin/sh\necho hi\n' >run.sh; chmod +x run.sh
git add -A; git commit -qm init

printf 'a2\n' >a.txt                                          # unstaged edit
printf 'b2\n' >b.txt; git add b.txt; printf 'b3\n' >b.txt     # staged b2, working tree b3
rm c.txt                                                      # unstaged delete
printf 'u\n' >u.txt; mkdir sub; printf 'deep\n' >sub/new.txt  # untracked
printf 'SECRET=1\n' >.env                                     # ignored
ln -s a.txt link                                              # untracked symlink

idx0=$(sha .git/index); mt0=$(mtime .git/index)
st0=$(git status --porcelain -uall)
ls0=$(ls -A .git | sort | tr '\n' ' ')

wtg_snap "$R" e1

eq "real index bytes unchanged" "$idx0" "$(sha .git/index)"
eq "real index mtime unchanged" "$mt0" "$(mtime .git/index)"
eq "git status unchanged" "$st0" "$(git status --porcelain -uall)"
eq ".git top-level entries unchanged (no stray lock or temp file)" "$ls0" "$(ls -A .git | sort | tr '\n' ' ')"
eq "untracked file captured" u "$(git show "$SNAP:u.txt")"
eq "untracked nested file captured" deep "$(git show "$SNAP:sub/new.txt")"
eq "unstaged edit captured" a2 "$(git show "$SNAP:a.txt")"
eq "working-tree version of a staged file is in W" b3 "$(git show "$SNAP:b.txt")"
eq "staged version is in I" b2 "$(git show "$SNAP_I:b.txt")"
not_ok "deleted file is absent from W" git cat-file -e "$SNAP:c.txt"
not_ok "ignored .env is not in the snapshot tree" git cat-file -e "$SNAP:.env"
eq "symlink stored as a symlink" 120000 "$(git ls-tree "$SNAP" link | cut -d' ' -f1)"
eq "exec bit kept" 100755 "$(git ls-tree "$SNAP" run.sh | cut -d' ' -f1)"
eq "parents are HEAD then the index commit" "$(git rev-parse HEAD) $SNAP_I" \
   "$(git rev-list --parents -n1 "$SNAP" | cut -d' ' -f2-)"
eq "stash list still empty" "" "$(git stash list)"
