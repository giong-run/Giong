#!/usr/bin/env python3
"""trace.py <name> <trace file> <file with the server's thread ids> <port>

Reads what trace.sh recorded. For every request: `arrive` is when its bytes reached the
server's socket (tcp_probe on a socket bound to the port), `answer` is when the answer
reached the client's socket (tcp_probe on a socket connected to the port); answer - arrive is the latency the server is
responsible for, whatever delayed the load generator. The time between the two is split by
what the server's CPU ran: the server, nothing (idle: the wake-up had not got there yet),
or another process (a neighbour on this shared machine).

With a path in $TRACE_JSON, also writes the numbers (and every latency, as counts per
microsecond) there, for aggregate.py to pool over rounds.
"""
import bisect, collections, json, os, re, sys

name, path, tids_path, port = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
tids = set(open(tids_path).read().split())
line_re = re.compile(r"\s*(.+)-(\d+)\s+\[(\d+)\]\s+\S+\s+([\d.]+):\s+(\w+):\s*(.*)")
probe_re = re.compile(r"src=[\d.]+:(\d+) dest=[\d.]+:(\d+) .*data_len=(\d+)")
switch_re = re.compile(r"prev_comm=(.+) prev_pid=(\d+) .*prev_state=(\S+) ==> next_comm=(.+) next_pid=(\d+)")

arrive, lat = {}, []                # client port -> time; (arrive, answer)
cpu3 = []                           # (time, pid now running, comm)
srv_in, srv_out = [], []            # when the server's thread got the CPU, and gave it up
cpu3_ev = []                        # the time of every event on the server's CPU
sysc = collections.Counter(); misc = collections.Counter()
tw_counts = collections.Counter()
enters = []                         # times of the server's io_uring_enter / epoll_wait
t0 = t1 = None
for line in open(path, errors="replace"):
    m = line_re.match(line)
    if not m:
        continue
    comm, pid, cpu, ts, ev, rest = m.groups()
    ts = float(ts)
    if cpu == "003":
        cpu3_ev.append(ts)
    if t0 is None:
        t0 = ts
    t1 = ts
    if ev == "tcp_probe":
        p = probe_re.search(rest)
        if not p:
            continue
        sport, dport = p.group(1), p.group(2)
        # The event names the receiving socket's own address first.
        if sport == port:
            arrive.setdefault(dport, ts)
        elif dport == port and sport in arrive:
            lat.append((arrive.pop(sport), ts))
    elif ev == "sched_switch":
        if cpu == "003":
            s = switch_re.search(rest)
            cpu3.append((ts, s.group(5), s.group(4)))
            if s.group(5) in tids:
                srv_in.append(ts)
            elif s.group(2) in tids:
                srv_out.append(ts)
            if s.group(2) in tids:
                misc["server switched out, state " + s.group(3)] += 1
    elif ev == "sched_waking":
        w = re.search(r"pid=(\d+)", rest)
        if w and w.group(1) in tids:
            misc["wake-ups of the server"] += 1
    elif ev == "sys_enter":
        nr = re.search(r"NR (\d+)", rest).group(1)
        sysc[nr] += 1
        if nr in ("426", "232", "281"):
            enters.append(ts)
    elif ev == "io_uring_local_work_run":
        c = int(re.search(r"count (\d+)", rest).group(1))
        tw_counts[min(c, 21)] += 1
        misc["task-work runs"] += 1
        misc["task-work items"] += c
    else:
        misc[ev] += 1

n = len(lat)
times = [t for t, _, _ in cpu3]


def split(a, b):
    """Seconds of [a, b] the server's CPU spent on: the server, idle, others."""
    i = max(bisect.bisect_right(times, a) - 1, 0)
    srv = idle = other = 0.0
    names = set()
    while i < len(cpu3):
        start = max(times[i], a)
        end = min(times[i + 1] if i + 1 < len(cpu3) else b, b)
        if start >= b:
            break
        if end > start and times[i] <= start:
            _, pid, comm = cpu3[i]
            if pid in tids:
                srv += end - start
            elif pid == "0":
                idle += end - start
            else:
                other += end - start
                names.add(comm)
        i += 1
    return srv, idle, other, names


def q(v, p):
    v = sorted(v)
    return v[min(len(v) - 1, int(p * len(v)))] * 1e6 if v else 0.0


rows = []
neigh = collections.Counter()
for a, b in lat:
    srv, idle, other, names = split(a, b)
    rows.append((b - a, srv, idle, other))
    for c in names:
        neigh[c] += 1
total = [r[0] for r in rows]
clean = [r[0] for r in rows if r[3] == 0.0]
print(f"## {name}: {n} requests in {t1 - t0:.2f} s")
print(f"server latency (arrive -> answer), us: p50 {q(total, .5):.0f} p90 {q(total, .9):.0f} "
      f"p99 {q(total, .99):.0f} p99.9 {q(total, .999):.0f} max {max(total) * 1e6:.0f}")
print(f"  requests with no other process on the server's CPU meanwhile ({len(clean)}, "
      f"{100 * len(clean) / n:.2f}%): p50 {q(clean, .5):.0f} p90 {q(clean, .9):.0f} p99 {q(clean, .99):.0f} "
      f"p99.9 {q(clean, .999):.0f} max {max(clean) * 1e6:.0f}")
for lo, hi in ((0, 100e-6), (100e-6, 250e-6), (250e-6, 500e-6), (500e-6, 1e-3), (1e-3, 2e-3), (2e-3, 1e9)):
    sel = [r for r in rows if lo <= r[0] < hi]
    if not sel:
        continue
    tot = sum(r[0] for r in sel)
    print(f"  {lo * 1e6:5.0f}-{min(hi, 1) * 1e6:<7.0f} us: {len(sel):6} requests ({100 * len(sel) / n:6.3f}%); of their time: "
          f"server running {100 * sum(r[1] for r in sel) / tot:5.1f}%, CPU idle {100 * sum(r[2] for r in sel) / tot:5.1f}%, "
          f"other processes {100 * sum(r[3] for r in sel) / tot:5.1f}%")
print("  other processes seen during a request: " + ", ".join(f"{c} ({k})" for c, k in neigh.most_common(8)))
# Busy periods: from a request arriving with none pending until none is pending again. A
# request that waits behind a backlog a neighbour caused belongs to the neighbour too, so
# a period counts as undisturbed only if the server's CPU ran no other process in it.
ev = sorted([(a, 1) for a, _ in lat] + [(b, -1) for _, b in lat])
periods, pending, start, count = [], 0, None, 0
for t, d in ev:
    if d == 1:
        if pending == 0:
            start, count = t, 0
        pending += 1
        count += 1
    else:
        pending -= 1
        if pending == 0:
            periods.append((start, t, count))
starts = [p[0] for p in periods]
info = [split(a, b) for a, b, _ in periods]
GAP = 100e-6


def silence(a, b):
    """The longest time in [a, b] without any event on the server's CPU. A server with
    requests pending makes a system call every few microseconds, and a wake-up reaches an
    idle CPU in about 10 us, so a long silence is the virtual CPU not running (the host
    took it away) or held in an interrupt: nothing the runtime did."""
    i = bisect.bisect_right(cpu3_ev, a)
    worst, prev = 0.0, a
    while i < len(cpu3_ev) and cpu3_ev[i] < b:
        worst = max(worst, cpu3_ev[i] - prev)
        prev = cpu3_ev[i]
        i += 1
    return max(worst, b - prev)


gaps = [silence(a, b) for a, b, _ in periods]
# Every silence over GAP in the window, whether a request was pending or not, next to the
# time the kernel says the host took from this CPU (/proc/stat, steal).
total_silence = sum(b - a for a, b in zip(cpu3_ev, cpu3_ev[1:]) if b - a > GAP and
                    cpu3[max(bisect.bisect_right(times, a) - 1, 0)][1] != "0")
if len(sys.argv) > 6:
    print(f"  silences over {GAP * 1e6:.0f} us with a process on the server's CPU: {total_silence * 1e3:.1f} ms in all; "
          f"steal time of that CPU in the window: {sys.argv[6]} ms")
kind = ["neighbour" if info[i][2] > 0.0 else "stall" if gaps[i] > GAP else "quiet" for i in range(len(periods))]
by = {"quiet": [], "stall": [], "neighbour": []}
for a, b in lat:
    i = bisect.bisect_right(starts, a) - 1
    if i >= 0:
        by[kind[i]].append(b - a)
for k, what in (("quiet", "busy periods the runtime alone decides"),
                ("stall", f"periods with the server's CPU silent for over {GAP * 1e6:.0f} us (host)"),
                ("neighbour", "periods with another process on the server's CPU")):
    v = by[k]
    if v:
        print(f"  {k:9} {len(v):6} requests ({100 * len(v) / n:6.2f}%), {what}: p50 {q(v, .5):.0f} p90 {q(v, .9):.0f} "
              f"p99 {q(v, .99):.0f} p99.9 {q(v, .999):.0f} p99.99 {q(v, .9999):.0f} max {max(v) * 1e6:.0f}")
v = by["quiet"]
print("  quiet, share of requests over: " + ", ".join(
    f"{t} us {100 * sum(1 for x in v if x > t * 1e-6) / len(v):.3f}%" for t in (50, 100, 150, 200, 300, 500)))
# How fast a backlog is worked off: the requests answered in periods of 8 or more, per
# millisecond the server ran in them.
big = [(c, info[i][0]) for i, (a, b, c) in enumerate(periods) if c >= 8 and kind[i] != "neighbour"]
if big:
    print(f"  periods of 8 or more requests: {len(big)}, {sum(c for c, _ in big)} requests, "
          f"{sum(s for _, s in big) / sum(c for c, _ in big) * 1e6:.1f} us of server time per request (includes the silences)")
# A request that came alone to a sleeping server, in a quiet period: how long until the
# server's thread ran (the wake-up), from there to the answer, and from the answer until
# the thread slept again. These are the costs of one request with nothing else in the way.
alone = []
for i, (a, b, c) in enumerate(periods):
    if c != 1 or kind[i] != "quiet":
        continue
    j = bisect.bisect_right(srv_in, a)
    k = bisect.bisect_right(srv_out, b)
    if j < len(srv_in) and k < len(srv_out) and srv_in[j] < b and (j == 0 or bisect.bisect_right(srv_out, a) >= j) \
            and srv_out[k] - b < 100e-6:
        alone.append((srv_in[j] - a, b - srv_in[j], srv_out[k] - b))
if alone:
    m = lambda x: sum(x) / len(x) * 1e6
    med = lambda x: sorted(x)[len(x) // 2] * 1e6
    cols = list(zip(*alone))
    print(f"  one request alone, server asleep ({len(alone)}): wake-up mean {m(cols[0]):.2f} us (median {med(cols[0]):.0f}), "
          f"to the answer {m(cols[1]):.2f} ({med(cols[1]):.0f}), then until asleep {m(cols[2]):.2f} ({med(cols[2]):.0f}); "
          f"on the CPU {m(cols[1]) + m(cols[2]):.2f}")
long = sorted(((b - a, a, b, c, i) for i, (a, b, c) in enumerate(periods) if kind[i] == "quiet"), reverse=True)
print(f"  {len(periods)} busy periods; quiet ones longer than 150 us: {sum(1 for x in long if x[0] > 150e-6)}, "
      f"than 250 us: {sum(1 for x in long if x[0] > 250e-6)}, than 500 us: {sum(1 for x in long if x[0] > 500e-6)}")
for d, a, b, c, i in long[:int(sys.argv[5]) if len(sys.argv) > 5 else 0]:
    srv, idle, other, _ = info[i]
    print(f"    {a:.6f} +{d * 1e6:.0f} us: {c} requests, server running {srv * 1e6:.0f} us, idle {idle * 1e6:.0f} us")
# What the server's CPU did over the whole window.
tot = collections.Counter()
for i in range(len(cpu3) - 1):
    _, pid, comm = cpu3[i]
    tot["server" if pid in tids else "idle" if pid == "0" else "others"] += times[i + 1] - times[i]
w = sum(tot.values()) or 1
print("server's CPU over the window: " + ", ".join(f"{k} {100 * v / w:.1f}%" for k, v in tot.most_common()))
names = {"426": "io_uring_enter", "232": "epoll_wait", "281": "epoll_pwait", "45": "recvfrom", "44": "sendto",
         "0": "read", "1": "write", "233": "epoll_ctl", "202": "futex", "441": "epoll_pwait2", "288": "accept4"}
print("per request: " + ", ".join(f"{names.get(k, 'syscall ' + k)} {v / n:.3f}" for k, v in sysc.most_common(6))
      + "; " + ", ".join(f"{k} {v / n:.3f}" for k, v in sorted(misc.items())))
if tw_counts:
    print("task-work runs by items (21 = more): " + ", ".join(f"{k}: {v}" for k, v in sorted(tw_counts.items())))
# Requests answered per wait (one turn of the worker).
if enters:
    ans = sorted(b for _, b in lat)
    per = collections.Counter()
    j = 0
    for i in range(len(enters)):
        end = enters[i + 1] if i + 1 < len(enters) else float("inf")
        k = j
        while k < len(ans) and ans[k] < end:
            k += 1
        if enters[i] <= (ans[j] if j < len(ans) else 0) or k > j:
            per[min(k - j, 10)] += 1
        j = k
    print("answers between two waits (10 = more): " + ", ".join(f"{k}: {v}" for k, v in sorted(per.items())))

if os.environ.get("TRACE_JSON"):
    def counts(v):
        c = collections.Counter(int(round(x * 1e6)) for x in v)
        return {str(k): c[k] for k in sorted(c)}
    json.dump({
        "name": name, "requests": n, "seconds": round(t1 - t0, 3),
        "all": counts(total), "quiet": counts(by["quiet"]), "stall": counts(by["stall"]),
        "neighbour": counts(by["neighbour"]),
        "silence_ms": round(total_silence * 1e3, 2), "steal_ms": int(sys.argv[6]) if len(sys.argv) > 6 else None,
        "cpu": {k: round(v / w, 4) for k, v in tot.items()},
        "syscalls_per_request": {names.get(k, k): round(v / n, 4) for k, v in sysc.most_common(6)},
        "alone": {"n": len(alone), "wake_us": round(sum(x[0] for x in alone) * 1e6, 1),
                  "answer_us": round(sum(x[1] for x in alone) * 1e6, 1), "sleep_us": round(sum(x[2] for x in alone) * 1e6, 1)},
        "wakeups_per_request": round(misc["wake-ups of the server"] / n, 4),
        "backlog": {"periods": len(big), "requests": sum(c for c, _ in big),
                    "server_us": round(sum(x for _, x in big) * 1e6, 1)},
    }, open(os.environ["TRACE_JSON"], "w"))
