#!/usr/bin/env python3
"""Runs one benchmark command and adds CPU numbers to its JSON line.

CPU (user + system, from /proc/<pid>/stat) is sampled at the start and end of
the measurement window (after WARMUP, for SECS seconds) for two groups:
  app:    the benchmark command and its children (for giong and DBOS the
          workflow code and its journal client; for Restate the load generator,
          which is not counted, so --app-from names the service process)
  server: processes whose name is in --servers (postgres, restate-server, ...),
          or the process --server and its children, where others of the same
          name run on the machine
Usage: measure.py --warmup W --secs S [--servers a,b] [--server PID] [--app-from NAME]
                  [--system NAME] -- CMD...
--system replaces the name the command gives itself, for two builds of one program.
"""
import json, os, subprocess, sys, time

TICK = os.sysconf("SC_CLK_TCK")


def procs():
    for p in os.listdir("/proc"):
        if p.isdigit():
            try:
                with open(f"/proc/{p}/stat") as f:
                    s = f.read()
            except OSError:
                continue
            comm = s[s.index("(") + 1 : s.rindex(")")]
            rest = s[s.rindex(")") + 2 :].split()
            yield int(p), comm, int(rest[1]), (int(rest[11]) + int(rest[12])) / TICK


def tree(root, table):
    kids = {}
    for pid, _, ppid, _ in table:
        kids.setdefault(ppid, []).append(pid)
    out, todo = set(), [root]
    while todo:
        p = todo.pop()
        out.add(p)
        todo.extend(kids.get(p, []))
    return out


def sample(root, servers, server, app_from):
    table = list(procs())
    app = tree(root, table)
    one = tree(server, table) if server else ()
    a = s = 0.0
    for pid, comm, _, cpu in table:
        if app_from:
            if comm == app_from:
                a += cpu
        elif pid in app:
            a += cpu
        if pid in one or (comm in servers and pid not in app):
            s += cpu
    return a, s


def main():
    args = sys.argv[1:]
    sep = args.index("--")
    opts, cmd = args[:sep], args[sep + 1 :]
    o = dict(zip(opts[::2], opts[1::2]))
    warmup, secs = float(o["--warmup"]), float(o["--secs"])
    servers = set(filter(None, o.get("--servers", "").split(",")))
    server = int(o.get("--server", 0))
    app_from = o.get("--app-from")
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True)
    time.sleep(warmup + 0.3)
    a0, s0 = sample(p.pid, servers, server, app_from)
    t0 = time.monotonic()
    time.sleep(secs - 0.6)
    a1, s1 = sample(p.pid, servers, server, app_from)
    t1 = time.monotonic()
    out = p.communicate()[0].strip().splitlines()
    r = json.loads(out[-1])
    r["system"] = o.get("--system", r["system"])
    wfs = r["wf_per_s"] * (t1 - t0)
    r["app_cpu_s"] = round((a1 - a0) / (t1 - t0), 3)
    r["server_cpu_s"] = round((s1 - s0) / (t1 - t0), 3)
    if wfs > 0:
        r["app_cpu_us_per_wf"] = round((a1 - a0) / wfs * 1e6, 1)
        r["server_cpu_us_per_wf"] = round((s1 - s0) / wfs * 1e6, 1)
        r["cpu_us_per_wf"] = round(((a1 - a0) + (s1 - s0)) / wfs * 1e6, 1)
    print(json.dumps(r), flush=True)


main()
