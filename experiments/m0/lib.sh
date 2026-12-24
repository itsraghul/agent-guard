#!/bin/sh
# Shared helpers for the M0 experiments. POSIX sh; source it from each script.
# Every script needs M0_ROOT set to an empty scratch directory it may fill and delete.
set -eu

# Isolate from the user's git config and identity so results are reproducible.
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=m0 GIT_AUTHOR_EMAIL=m0@example.invalid
export GIT_COMMITTER_NAME=m0 GIT_COMMITTER_EMAIL=m0@example.invalid
# Read-only commands such as `git status` must never rewrite the real index.
export GIT_OPTIONAL_LOCKS=0

: "${M0_ROOT:?set M0_ROOT to an empty scratch directory}"
mkdir -p "$M0_ROOT"

pass()  { printf 'PASS  %s\n' "$*"; }
fail()  { printf 'FAIL  %s\n' "$*"; }
note()  { printf 'NOTE  %s\n' "$*"; }
title() { printf '\n== %s ==\n' "$*"; }
ok()     { _l=$1; shift; if "$@" >/dev/null 2>&1; then pass "$_l"; else fail "$_l"; fi; }
not_ok() { _l=$1; shift; if "$@" >/dev/null 2>&1; then fail "$_l"; else pass "$_l"; fi; }
eq()     { if [ "$2" = "$3" ]; then pass "$1"; else fail "$1"; printf '      want: %s\n      got:  %s\n' "$2" "$3"; fi; }
sha()    { shasum -a 256 "$1" | cut -d' ' -f1; }
now_ms() { perl -MTime::HiRes=time -e 'printf "%d\n", time*1000'; }
mtime()  { stat -f %m "$1" 2>/dev/null || stat -c %Y "$1"; }

new_repo() { git init -q -b main "$1"; }

# bench <label> <cmd...>: run 5 times, print each wall time and the median.
bench() {
  _l=$1; shift; _r=""
  for _i in 1 2 3 4 5; do
    _s=$(now_ms); "$@" >/dev/null 2>&1 || true; _e=$(now_ms); _r="$_r $((_e - _s))"
  done
  # shellcheck disable=SC2086
  printf 'TIME  %-58s%s ms  (median %s)\n' "$_l" "$_r" "$(printf '%s\n' $_r | sort -n | sed -n 3p)"
}

# W tree of a worktree from a fresh copy of its index (spec 2.7 step 3). Prints the tree id.
wtg_wtree() {
  _wt=$1; _gd=$(git -C "$_wt" rev-parse --absolute-git-dir); _t="$M0_ROOT/.idxw.$$"
  rm -f "$_t"; if [ -f "$_gd/index" ]; then cp -p "$_gd/index" "$_t"; fi
  GIT_INDEX_FILE="$_t" git -C "$_wt" add -A -- . 2>/dev/null
  GIT_INDEX_FILE="$_t" git -C "$_wt" write-tree
  rm -f "$_t"
}

# W tree from a persistent shadow index that is kept between snapshots. Prints the tree id.
wtg_wtree_shadow() {
  _wt=$1; _shadow=$2; _gd=$(git -C "$_wt" rev-parse --absolute-git-dir)
  if [ ! -f "$_shadow" ] && [ -f "$_gd/index" ]; then cp -p "$_gd/index" "$_shadow"; fi
  GIT_INDEX_FILE="$_shadow" git -C "$_wt" add -A -- . 2>/dev/null
  GIT_INDEX_FILE="$_shadow" git -C "$_wt" write-tree
}

# Prototype of the spec's snapshot algorithm (spec 2.7 steps 1, 3, 5, 7): no vault, lock or dedupe.
# Usage: wtg_snap <worktree-top> [trigger]
# Sets:  SNAP (snapshot commit), SNAP_I (index commit, empty when the index cannot be written
#        as a tree), SNAP_REF. Returns 1 when `git add -A` fails; stderr is kept in .add.err.
wtg_snap() {
  _wt=$1; _trig=${2:-manual}
  _gd=$(git -C "$_wt" rev-parse --absolute-git-dir)
  _t1="$M0_ROOT/.idx1.$$"; _t2="$M0_ROOT/.idx2.$$"
  rm -f "$_t1" "$_t2"
  if [ -f "$_gd/index" ]; then cp -p "$_gd/index" "$_t1"; cp -p "$_gd/index" "$_t2"; fi
  _head=$(git -C "$_wt" rev-parse -q --verify 'HEAD^{commit}' 2>/dev/null || true)
  SNAP=""; SNAP_I=""; SNAP_REF=""
  if _it=$(GIT_INDEX_FILE="$_t1" git -C "$_wt" write-tree 2>/dev/null); then
    SNAP_I=$(git -C "$_wt" commit-tree "$_it" ${_head:+-p "$_head"} -m 'wt-guard: index')
  fi
  if ! GIT_INDEX_FILE="$_t2" git -C "$_wt" add -A -- . 2>"$M0_ROOT/.add.err"; then
    rm -f "$_t1" "$_t2"; return 1
  fi
  _wtree=$(GIT_INDEX_FILE="$_t2" git -C "$_wt" write-tree)
  SNAP=$(git -C "$_wt" commit-tree "$_wtree" ${_head:+-p "$_head"} ${SNAP_I:+-p "$SNAP_I"} \
           -m 'wt-guard: snapshot' -m "Trigger: $_trig")
  _abs=$(cd "$_wt" && pwd -P)
  _slug="$(basename "$_abs")-$(printf '%s' "$_abs" | shasum -a 256 | cut -c1-8)"
  SNAP_REF="refs/agent-backup/$_slug/$(date -u +%Y%m%dT%H%M%SZ)-$(printf '%s' "$SNAP" | cut -c1-7)"
  git -C "$_wt" update-ref "$SNAP_REF" "$SNAP"
  rm -f "$_t1" "$_t2"
}
