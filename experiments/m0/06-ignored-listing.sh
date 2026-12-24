#!/bin/sh
# E6: cost of enumerating ignored files for the vault (spec 2.7 step 6) when a heavy
# ignored directory such as node_modules is present.
. "$(dirname "$0")/lib.sh"
set +e
title "E6 listing ignored files for the vault"

R="$M0_ROOT/e6"; rm -rf "$R"; new_repo "$R"; cd "$R"
printf 'node_modules/\n.env\n.env.*\nresults/\n*.local\n' >.gitignore
printf 'code\n' >main.rs; git add -A; git commit -qm base
python3 - "$R" <<'PY'
import os, sys
root = sys.argv[1]
for d in range(400):
    p = os.path.join(root, "node_modules", f"pkg{d:03d}", "lib"); os.makedirs(p, exist_ok=True)
    for f in range(100):
        with open(os.path.join(p, f"f{f:02d}.js"), "w") as fh: fh.write("module.exports = 1\n")
PY
printf 'SECRET=1\n' >.env; printf 'SECRET=2\n' >.env.staging; printf 'cfg\n' >settings.local
mkdir results; printf 'r,1\n' >results/run-12.csv; mkdir -p web; printf 'K=1\n' >web/.env

count() { tr -cd '\0' | wc -c | tr -d ' '; }
all()       { git ls-files -z --others --ignored --exclude-standard; }
collapsed() { git ls-files -z --others --ignored --exclude-standard --directory; }
note "every ignored file (spec's command): $(all | count) entries"
note "with --directory (wholly ignored directories collapse to one entry): $(collapsed | count) entries"
echo "     entries with --directory:"; collapsed | tr '\0' '\n' | sed 's/^/       /'
bench "git ls-files -o -i --exclude-standard" all
bench "git ls-files -o -i --exclude-standard --directory" collapsed
