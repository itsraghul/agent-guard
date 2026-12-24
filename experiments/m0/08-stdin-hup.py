#!/usr/bin/env python3
"""E8: can an MCP wrapper detect that the client went away without relaying stdio?

Topology under test: client -> wrapper -> server. The wrapper lets the server inherit
stdin/stdout directly (no relay, no copy) and only watches fd 0 for hang-up. We check that
(1) the server still receives every message, so the wrapper consumed nothing, and
(2) the wrapper sees the hang-up both when the client closes the pipe and when the client
is SIGKILLed.
"""
import os
import signal
import subprocess
import sys
import tempfile
import time

SERVER = 'import sys\nfor l in sys.stdin:\n    sys.stdout.write("echo:" + l); sys.stdout.flush()\n'

WRAPPER = r'''
import select, subprocess, sys
mode, marker, server = sys.argv[1], sys.argv[2], sys.argv[3]
child = subprocess.Popen([sys.executable, "-c", server])   # inherits fd 0 and fd 1 as they are
hup = False
if mode == "poll":
    p = select.poll(); p.register(0, 0)                    # no POLLIN: only HUP/ERR are reported
    for _ in range(100):
        if any(ev & (select.POLLHUP | select.POLLERR) for _, ev in p.poll(100)):
            hup = True; break
else:
    kq = select.kqueue()
    kq.control([select.kevent(0, select.KQ_FILTER_READ, select.KQ_EV_ADD | select.KQ_EV_CLEAR)], 0)
    for _ in range(100):
        if any(e.flags & select.KQ_EV_EOF for e in kq.control(None, 8, 0.1)):
            hup = True; break
open(marker, "w").write("hup" if hup else "timeout")
child.terminate(); child.wait()
'''

CLIENT = r'''
import subprocess, sys, time
mode, marker, wrapper, server, ending = sys.argv[1:6]
w = subprocess.Popen([sys.executable, "-c", wrapper, mode, marker, server],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
got = []
for i in range(3):
    w.stdin.write("m%d\n" % i); w.stdin.flush(); got.append(w.stdout.readline().strip())
print(",".join(got), flush=True)
if ending == "close":
    w.stdin.close(); w.wait()
else:
    time.sleep(60)   # the test SIGKILLs this process here
'''


def run(mode: str, ending: str, tmp: str) -> None:
    marker = os.path.join(tmp, f"{mode}-{ending}.marker")
    client = subprocess.Popen([sys.executable, "-c", CLIENT, mode, marker, WRAPPER, SERVER, ending],
                              stdout=subprocess.PIPE, text=True)
    echoes = client.stdout.readline().strip()
    label = f"{mode:6s} client {'closes stdin' if ending == 'close' else 'is SIGKILLed'}"
    relay_ok = echoes == "echo:m0,echo:m1,echo:m2"
    if ending == "kill":
        os.kill(client.pid, signal.SIGKILL)
    client.wait()
    seen = "missing"
    for _ in range(120):
        if os.path.exists(marker) and os.path.getsize(marker) > 0:
            seen = open(marker).read(); break
        time.sleep(0.1)
    print(f"{'PASS' if relay_ok else 'FAIL'}  {label}: server got all 3 messages through inherited fds")
    print(f"{'PASS' if seen == 'hup' else 'FAIL'}  {label}: wrapper detected hang-up without reading ({seen})")


def main() -> None:
    print(f"\n== E8 stdin hang-up detection without a relay ({sys.platform}) ==")
    with tempfile.TemporaryDirectory() as tmp:
        for mode in ("poll", "kqueue"):
            if mode == "poll" and not hasattr(__import__("select"), "poll"):
                print("NOTE  select.poll is not available in this Python"); continue
            if mode == "kqueue" and not hasattr(__import__("select"), "kqueue"):
                print("NOTE  kqueue is not available on this platform"); continue
            for ending in ("close", "kill"):
                run(mode, ending, tmp)


if __name__ == "__main__":
    main()
