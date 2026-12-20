#!/usr/bin/env python3
"""ab.py: server variants against each other, the lab's way, in rotating order.

  BIN=<dir with bench-giong and lab-loadgen> [PORT=3006] ab.py --rounds 6 --out x.csv \
      --load "--conns 16 --mix /bytes?n=65536" main:SRV=<binary> fix:SRV=<binary> \
      epoll:SRV=<binary>,GIONG_DRIVER=epoll

A variant is `label[:ENV=VALUE[,ENV=VALUE...]]`; `SRV` names its server binary (default
`$BIN/bench-giong`), the rest is its environment. The server is pinned to CPU 3
(--server-cpus), `$BIN/lab-loadgen` to CPUs 0-2 with 3 threads; each measurement is
--duration s after --warmup s. The order of the variants rotates by one each round. Per
measurement: req/s, p50/p99/p99.9, and the server's CPU time (user + system from
/proc/<pid>/stat) per answer, and its context switches. With --count (root, one server CPU),
a private tracefs instance records every io_uring_enter and every deferred task-work pass
(io_uring_local_work_run, with its size) on the server's CPU during the measurement; those
runs are for the counts only (recording costs a little time on every event).
"""
import argparse, collections, csv, json, os, re, resource, socket, statistics as st, subprocess, sys, time

BIN = os.environ.get("BIN") or sys.exit("BIN=<dir with bench-giong and lab-loadgen>")
T = "/sys/kernel/tracing/instances/enter-pass-ab"
PORT = int(os.environ.get("PORT", "3006"))


def w(path, text):
    with open(path, "w") as f:
        f.write(text)


def proc_cpu(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def ctxsw(pid):
    v = n = 0
    for tid in os.listdir(f"/proc/{pid}/task"):
        for line in open(f"/proc/{pid}/task/{tid}/status"):
            if line.startswith("voluntary_ctxt_switches"):
                v += int(line.split()[1])
            elif line.startswith("nonvoluntary_ctxt_switches"):
                n += int(line.split()[1])
    return v, n


def counts(cpu):
    """What the instance recorded on the server's CPU: enters by min_complete, passes by size."""
    enter, passes = collections.Counter(), collections.Counter()
    for line in open(f"{T}/per_cpu/cpu{cpu}/trace"):
        if "sys_io_uring_enter(" in line:
            enter[int(re.search(r"min_complete: (\w+)", line).group(1), 16)] += 1
        elif "io_uring_local_work_run" in line:
            passes[int(re.search(r"count (\d+)", line).group(1))] += 1
    lost = [l for l in open(f"{T}/per_cpu/cpu{cpu}/stats") if l.startswith("overrun") and not l.endswith(" 0\n")]
    if lost:
        sys.exit(f"trace buffer overran: {lost}")
    return {"enter": enter, "pass": passes}


def trace_setup(mask, cpu):
    os.makedirs(T, exist_ok=True)
    w(f"{T}/tracing_on", "0")
    w(f"{T}/tracing_cpumask", mask)
    w(f"{T}/per_cpu/cpu{cpu}/buffer_size_kb", "65536")
    for e in ("syscalls/sys_enter_io_uring_enter", "io_uring/io_uring_local_work_run"):
        w(f"{T}/events/{e}/enable", "1")


def trace_off():
    try:
        w(f"{T}/events/enable", "0")
        w(f"{T}/trace", "")
        os.rmdir(T)
    except OSError:
        pass


def measure(env, a):
    env = dict(env)
    srv_bin = env.pop("SRV", f"{BIN}/bench-giong")
    srv = subprocess.Popen(["taskset", "-c", a.server_cpus, srv_bin], env={**os.environ, **env},
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", PORT), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.05)
        lg = subprocess.Popen(["taskset", "-c", a.load_cpus, f"{BIN}/lab-loadgen", "--addr", f"127.0.0.1:{PORT}",
                               "--threads", str(a.threads), "--duration", str(a.duration), "--warmup", str(a.warmup)]
                              + a.load.split(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        time.sleep(a.warmup)
        if a.count:
            w(f"{T}/trace", "")
            w(f"{T}/tracing_on", "1")
        c0, s0 = proc_cpu(srv.pid), ctxsw(srv.pid)
        time.sleep(a.duration)
        c1, s1 = proc_cpu(srv.pid), ctxsw(srv.pid)
        if a.count:
            w(f"{T}/tracing_on", "0")
        out, err = lg.communicate(timeout=a.duration + a.warmup + 120)
        if lg.returncode != 0:
            raise RuntimeError(err[-400:])
        r = json.loads(out.strip().splitlines()[-1])
    finally:
        srv.terminate()
        srv.wait()
        time.sleep(0.3)
    lat = r.get("latency", {})
    answered = r.get("goodput_rps", r["rps"]) * r["duration_s"]
    row = {"rps": round(r["rps"]), "answers_per_s": round(answered / r["duration_s"]), "p50_us": lat.get("p50_us"), "p99_us": lat.get("p99_us"), "p999_us": lat.get("p999_us"),
           "cpu_us_per_req": round((c1 - c0) / answered * 1e6, 3) if answered else "",
           "vol_ctxsw_per_req": round((s1[0] - s0[0]) / answered, 4) if answered else "",
           "invol_ctxsw_per_req": round((s1[1] - s0[1]) / answered, 4) if answered else "",
           "errors": r.get("errors")}
    if a.count:
        d = counts(a.server_cpus)
        enters, passes = sum(d["enter"].values()), sum(d["pass"].values())
        items = sum(k * v for k, v in d["pass"].items())
        row.update({"enters": enters, "enters_per_answer": round(enters / max(answered, 1), 4),
                    "passes": passes, "items_per_pass": round(items / max(passes, 1), 2),
                    "passes_over_20": sum(v for k, v in d["pass"].items() if k > 20),
                    "largest_pass": max((k for k, v in d["pass"].items() if v > 0), default=0),
                    "enters_min_0": d["enter"][0], "enters_min_1": d["enter"][1],
                    "enters_min_over_1": sum(v for k, v in d["enter"].items() if k > 1)})
    return row


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=6)
    ap.add_argument("--out", required=True)
    ap.add_argument("--load", default="--conns 64")
    ap.add_argument("--duration", type=float, default=4)
    ap.add_argument("--warmup", type=float, default=1)
    ap.add_argument("--server-cpus", default="3")
    ap.add_argument("--load-cpus", default="0-2")
    ap.add_argument("--threads", type=int, default=3)
    ap.add_argument("--count", action="store_true")
    ap.add_argument("--summarize", action="store_true", help="print the summary of --out again, run nothing")
    ap.add_argument("variants", nargs="*", help="label[:ENV=VALUE[,ENV=VALUE...]]")
    a = ap.parse_args()
    if a.summarize:
        rows = list(csv.DictReader(open(a.out)))
        labels = list(dict.fromkeys(r["variant"] for r in rows))
        labels = labels[-1:] + labels[:-1]  # round 1 starts at the second variant
        a.rounds = len({r["round"] for r in rows})
        return summary(rows, a.variants or labels, a)
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    vs = []
    for v in a.variants:
        label, _, envs = v.partition(":")
        vs.append((label, dict(e.split("=", 1) for e in envs.split(",") if e)))
    rows = []
    if a.count:
        trace_setup(format(1 << int(a.server_cpus), "x"), a.server_cpus)
    try:
        for rnd in range(1, a.rounds + 1):
            for i in range(len(vs)):
                label, env = vs[(i + rnd) % len(vs)]
                row = {"round": rnd, "variant": label, **measure(env, a)}
                rows.append(row)
                print("  ", row, flush=True)
    finally:
        if a.count:
            trace_off()
    with open(a.out, "w", newline="") as f:
        cw = csv.DictWriter(f, fieldnames=list(rows[0]), lineterminator="\n")
        cw.writeheader()
        cw.writerows(rows)
    summary(rows, [l for l, _ in vs], a)


def summary(rows, labels, a):
    keys = [k for k in rows[0] if k not in ("round", "variant", "errors")]
    print(f"\n# {a.out if a.summarize else a.load}; {a.rounds} rounds; median (min to max)")
    by = collections.defaultdict(dict)
    for r in rows:
        by[r["round"]][r["variant"]] = r
    for k in keys:
        print(f"{k}:")
        for l in labels:
            v = [float(r[k]) for r in rows if r["variant"] == l and r[k] not in ("", None)]
            if not v:
                continue
            f = lambda x: f"{x:,.0f}" if abs(x) >= 1000 else f"{x:,.4g}"
            line = f"  {l:10} {f(st.median(v)):>10} ({f(min(v))} to {f(max(v))})"
            if l != labels[0]:
                d = [float(x[l][k]) / float(x[labels[0]][k]) for x in by.values()
                     if l in x and labels[0] in x and x[labels[0]][k] not in ("", None, 0) and float(x[labels[0]][k])]
                if d:
                    line += f"   / {labels[0]} per round: median {st.median(d):.3f}, higher in {sum(x > 1 for x in d)} of {len(d)}"
            print(line)


if __name__ == "__main__":
    main()
