#!/bin/sh
# Runs every M0 experiment in a throwaway directory and removes it afterwards.
# Usage: sh experiments/m0/run-all.sh [file-count for the timing runs; default 50000, 0 skips them]
# Needs git, python3 and perl. Nothing outside the throwaway directory is touched.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
N=${1:-50000}
M0_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/wtg-m0.XXXXXX"); export M0_ROOT
trap 'rm -rf "$M0_ROOT"' EXIT INT TERM

echo "M0 experiments, $(date -u +%Y-%m-%dT%H:%MZ), $(uname -sm), git $(git --version | cut -d' ' -f3)"
for s in 01-noninterference 02-survive-and-restore 03-edge-cases 04-git-hooks-fired \
         06-ignored-listing 07-macos-proc-env 09-missed-edits; do
  sh "$here/$s.sh" 2>&1 || echo "SCRIPT ABORTED: $s"
done
python3 "$here/08-stdin-hup.py" 2>&1 || echo "SCRIPT ABORTED: 08-stdin-hup"
if [ "$N" -gt 0 ]; then sh "$here/05-perf.sh" "$N" 2>&1 || echo "SCRIPT ABORTED: 05-perf"; fi
sh "$here/10-submodules-and-split-add.sh" "$N" 2>&1 || echo "SCRIPT ABORTED: 10-submodules-and-split-add"
