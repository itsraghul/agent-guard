#!/bin/sh
# E9: two ways the spec's "copy the index, then git add -A" step silently misses edits.
. "$(dirname "$0")/lib.sh"
set +e
E="$M0_ROOT/e9"; rm -rf "$E"; mkdir -p "$E"

# wtree_with <copy command...>: W tree of the current repo, using that command to copy the index.
wtree_with() {
  _t="$M0_ROOT/.e9.idx"; rm -f "$_t"; "$@" .git/index "$_t"
  GIT_INDEX_FILE="$_t" git add -A -- . 2>/dev/null
  GIT_INDEX_FILE="$_t" git write-tree; rm -f "$_t"
}

title "E9a racy copy: a same-size edit made in the same second as the staging"
R="$E/a"; new_repo "$R"; cd "$R"
printf 'b1\n' >b.txt; git add -A; git commit -qm base
while :; do   # make sure the staging and the later edit land in one clock second
  s1=$(date +%s); printf 'b2\n' >b.txt; git add b.txt; printf 'b3\n' >b.txt
  [ "$(date +%s)" = "$s1" ] && break
done
sleep 1.2     # the snapshot runs later, so a plain copy of the index gets a newer mtime
eq "git itself still sees the unstaged edit" "MM b.txt" "$(git status --porcelain)"
t=$(wtree_with cp); plain=$(git show "$t:b.txt")
if [ "$plain" = b3 ]; then
  note "plain cp: the edit was captured"
else
  note "FINDING: a plain 'cp index' MISSES the edit (snapshot has '$plain', disk has 'b3'). The copy's new mtime switches off git's racy-entry check"
fi
t=$(wtree_with cp -p)
eq "a copy that keeps the index mtime captures the edit" b3 "$(git show "$t:b.txt")"

title "E9b files flagged skip-worktree or assume-unchanged that carry local edits"
R="$E/b"; new_repo "$R"; cd "$R"
printf 'default\n' >config.yml; printf 'default\n' >other.yml; git add -A; git commit -qm base
git update-index --skip-worktree config.yml;   printf 'my local settings\n' >config.yml
git update-index --assume-unchanged other.yml; printf 'my other local settings\n' >other.yml
eq "git status reports a clean tree" "" "$(git status --porcelain)"
flags0=$(git ls-files -v | tr '\n' ' ')
t=$(wtree_with cp -p)
got="$(git show "$t:config.yml") | $(git show "$t:other.yml")"
if [ "$got" = "default | default" ]; then
  note "FINDING: local edits to flagged files are NOT captured (snapshot has the committed versions)"
else
  note "flagged files: snapshot has '$got'"
fi
_t="$M0_ROOT/.e9b.idx"; rm -f "$_t"; cp -p .git/index "$_t"
GIT_INDEX_FILE="$_t" git update-index --no-skip-worktree config.yml --no-assume-unchanged other.yml
GIT_INDEX_FILE="$_t" git add -A -- . 2>/dev/null
t=$(GIT_INDEX_FILE="$_t" git write-tree); rm -f "$_t"
eq "clearing the flags in the copy captures the local edits" "my local settings | my other local settings" \
   "$(git show "$t:config.yml") | $(git show "$t:other.yml")"
eq "flags in the real index are untouched ($flags0)" "$flags0" "$(git ls-files -v | tr '\n' ' ')"
