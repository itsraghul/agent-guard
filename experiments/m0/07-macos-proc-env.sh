#!/bin/sh
# E7 (macOS): is an environment tag readable from outside for the process shapes agentscope
# must find? `ps -E` reads the same KERN_PROCARGS2 data the tool would read.
. "$(dirname "$0")/lib.sh"
set +e
title "E7 env tag visibility on macOS ($(sw_vers -productVersion 2>/dev/null))"
[ "$(uname)" = Darwin ] || { note "not macOS, skipped"; exit 0; }

TAG="AS_M0_TAG=tag-$$"; D="$M0_ROOT/e7"; rm -rf "$D"; mkdir -p "$D"
has_tag() { ps -E -ww -o command= -p "$1" 2>/dev/null | grep -q "$TAG"; }
report() { if has_tag "$2"; then pass "$1: tag visible (pid $2, ppid $(ps -o ppid= -p "$2" | tr -d ' '))"; else fail "$1: tag NOT visible (pid $2)"; fi; }

env "$TAG" /bin/sleep 30 & p1=$!
env "$TAG" python3 -c '
import os, sys, time
pid = os.fork()
if pid == 0:
    time.sleep(30); os._exit(0)
open(sys.argv[1], "w").write(str(pid)); time.sleep(30)' "$D/fork.pid" & p2=$!
env "$TAG" python3 -c '
import os, sys, time
if os.fork() == 0:
    os.setsid()
    if os.fork() == 0:
        open(sys.argv[1], "w").write(str(os.getpid())); time.sleep(30)
    os._exit(0)
os.wait()' "$D/daemon.pid"
env "$TAG" python3 -c '
import os, sys, time
if os.fork() == 0:
    os.setsid()
    if os.fork() == 0:
        open(sys.argv[1], "w").write(str(os.getpid()))
        os.execv("/bin/sleep", ["sleep", "30"])
    os._exit(0)
os.wait()' "$D/daemon-exec.pid"
env "$TAG" sh -c 'env -i /bin/sleep 30 & echo $! >"$0"; wait' "$D/scrubbed.pid" & p6=$!
sleep 1
p3=$(cat "$D/fork.pid"); p4=$(cat "$D/daemon.pid"); p5=$(cat "$D/daemon-exec.pid"); p7=$(cat "$D/scrubbed.pid")

report "platform binary (/bin/sleep) started with the tag" "$p1"
report "interpreter started with the tag" "$p2"
report "forked child that never called exec" "$p3"
report "setsid + double-fork daemon, no exec" "$p4"
eq "that daemon was reparented to launchd (ppid 1), so ancestry cannot find it" 1 "$(ps -o ppid= -p "$p4" | tr -d ' ')"
report "setsid + double-fork daemon that then exec'd a platform binary" "$p5"
if has_tag "$p7"; then note "child started with env -i still shows the tag (unexpected)"; else note "child started with a scrubbed environment (env -i) is invisible to a tag scan, as expected (pid $p7)"; fi

kill "$p1" "$p2" "$p3" "$p4" "$p5" "$p6" "$p7" 2>/dev/null
wait "$p1" "$p2" "$p6" 2>/dev/null
note "full process-table scan with env: $( { s=$(now_ms); ps -E -ww -A -o pid=,command= >/dev/null 2>&1; e=$(now_ms); echo $((e - s)); } ) ms for $(ps -A -o pid= | wc -l | tr -d ' ') processes (ps as an upper bound)"
