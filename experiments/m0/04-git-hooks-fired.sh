#!/bin/sh
# E4: which git hooks fire for the destructive commands wt-guard cares about?
# Installs every documented hook as a logger and runs each command.
. "$(dirname "$0")/lib.sh"
set +e
title "E4 git hooks fired by destructive commands (git $(git --version | cut -d' ' -f3))"

B="$M0_ROOT/e4"; rm -rf "$B"; mkdir -p "$B"; R="$B/main"; new_repo "$R"; cd "$R"
printf 'base\n' >f.txt; git add -A; git commit -qm base
LOG="$B/hooks.log"
for h in applypatch-msg pre-applypatch post-applypatch pre-commit pre-merge-commit \
         prepare-commit-msg commit-msg post-commit pre-rebase post-checkout post-merge \
         pre-push pre-receive update proc-receive post-receive post-update push-to-checkout \
         pre-auto-gc post-rewrite sendemail-validate post-index-change; do
  printf '#!/bin/sh\necho "%s" >>"%s"\nexit 0\n' "$h" "$LOG" >".git/hooks/$h"; chmod +x ".git/hooks/$h"
done
# reference-transaction receives "<old> <new> <ref>" lines on stdin; log the refs it sees.
cat >.git/hooks/reference-transaction <<EOF
#!/bin/sh
while read -r old new ref; do echo "reference-transaction(\$1) \$ref" >>"$LOG"; done
exit 0
EOF
chmod +x .git/hooks/reference-transaction

run() {
  : >"$LOG"; printf -- '-- %s\n' "$(printf '%s' "$*" | sed "s|$B/||g")"
  "$@" >/dev/null 2>&1
  if [ -s "$LOG" ]; then sort "$LOG" | uniq -c | sed 's/^ */     fired: /'; else echo "     fired: (none)"; fi
}

run git worktree add -b hk "$B/wt"
printf 'dirty\n' >"$B/wt/u.txt"
run git worktree remove --force "$B/wt"
git worktree add -q "$B/wt2" hk >/dev/null 2>&1; rm -rf "$B/wt2"
run git worktree prune
run git branch -D hk
printf 'x\n' >>f.txt
run git stash push
run git stash drop
printf 'y\n' >>f.txt; printf 'u\n' >u.txt
run git reset --hard
run git clean -fdx
run git checkout -- .

n=$(MANPAGER=cat PAGER=cat git help hooks 2>/dev/null | col -b | grep -ci 'worktree')
note "the githooks manual mentions 'worktree' on $n line(s); none of them is a hook that runs on worktree removal if the list above shows (none)"
