#!/usr/bin/env python3
"""Run a command; report wall time and the peak summed RSS of its process tree.

Usage: measure-build.py LABEL -- cargo build -j 2
"""
import json, os, subprocess, sys, threading, time

label, sep, cmd = sys.argv[1], sys.argv[2], sys.argv[3:]
assert sep == "--"
PAGE = os.sysconf("SC_PAGE_SIZE")
peak = {"tree": 0, "proc": 0, "who": ""}


def sample(root):
    kids, rss, names = {}, {}, {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            stat = open(f"/proc/{pid}/stat").read()
            name, rest = stat[stat.index("(") + 1 : stat.rindex(")")], stat[stat.rindex(")") + 2 :].split()
            kids.setdefault(int(rest[1]), []).append(int(pid))
            rss[int(pid)], names[int(pid)] = int(rest[21]) * PAGE, name
        except (OSError, ValueError):
            continue
    todo, total = [root], 0
    while todo:
        pid = todo.pop()
        size = rss.get(pid, 0)
        total += size
        if size > peak["proc"]:
            peak["proc"], peak["who"] = size, names.get(pid, "")
            if names.get(pid) == "rustc":
                try:
                    argv = open(f"/proc/{pid}/cmdline").read().split("\0")
                    peak["who"] = "rustc " + argv[argv.index("--crate-name") + 1]
                except (OSError, ValueError):
                    pass
        todo += kids.get(pid, [])
    peak["tree"] = max(peak["tree"], total)


start = time.monotonic()
child = subprocess.Popen(cmd)
stop = threading.Event()


def loop():
    while not stop.wait(0.25):
        sample(child.pid)


threading.Thread(target=loop, daemon=True).start()
code = child.wait()
stop.set()
print(json.dumps({
    "label": label, "exit": code, "wall_s": round(time.monotonic() - start, 1),
    "peak_tree_mib": peak["tree"] >> 20, "peak_process_mib": peak["proc"] >> 20, "peak_process": peak["who"],
}))
sys.exit(code)
