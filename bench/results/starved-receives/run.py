#!/usr/bin/env python3
"""Alternating rounds of one load generator point for several server variants,
one csv row per run.

    flock /home/user/bench.lock python3 bench/results/starved-receives/run.py \
        --bin-dir $B --conns 8000 --rate 0 --rounds 5 --duration 5 --warmup 3 \
        --loadgen-args "--mix /upload --body 65536" \
        --variants base=bench-giong-base fix=bench-giong-fix epoll=bench-giong-base:GIONG_DRIVER=epoll \
        --out bench/results/starved-receives/raw/upload-8000.csv

A variant is `name=binary[:ENV=VALUE[:ENV=VALUE...]]`. The method is that of
bench/results/conns-8k/run.py (the lab's: server pinned to the last CPU, the
load generator to the others, the variants taking turns within each round),
with the server's CPU time from /proc. A variant whose binary was built with
`counters.py` and has `GIONG_STARVED_STATS=@` in its environment also gets the
driver's counters over the measured window (columns from `parks` on).
"""
import argparse, csv, json, os, resource, socket, statistics, subprocess, tempfile, threading, time

PORTS = {"bench-giong": 3006, "bench-tokio-raw": 3005}
COUNTERS = ["parks", "enters", "sqes", "cqes", "once_armed", "multi_armed", "enobufs", "whole_bufs",
            "packed_pieces", "evac_calls", "evac_scans", "pool_waits", "sq_full_enters", "idle_polls",
            "deferred", "flushed"]
COLS = ["point", "round", "variant", "rps", "errors", "p50_us", "p99_us", "p999_us", "max_us",
        "cpu_us_per_req", "user_us_per_req", "sys_us_per_req", "vol_cs_per_req", "runq_wait_us_per_req",
        "hwm_kib", "stats_s"] + COUNTERS


def wait_port(port, timeout=10.0):
    start = time.time()
    while time.time() - start < timeout:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def proc_sample(pid):
    tick = os.sysconf("SC_CLK_TCK")
    out = {"utime": 0.0, "stime": 0.0, "vol": 0, "wait_ns": 0}
    for tid in os.listdir(f"/proc/{pid}/task"):
        base = f"/proc/{pid}/task/{tid}"
        try:
            with open(base + "/stat") as f:
                fields = f.read().rsplit(")", 1)[1].split()
            out["utime"] += int(fields[11]) / tick
            out["stime"] += int(fields[12]) / tick
            with open(base + "/status") as f:
                for line in f:
                    if line.startswith("voluntary_ctxt_switches"):
                        out["vol"] += int(line.split()[1])
            with open(base + "/schedstat") as f:
                out["wait_ns"] += int(f.read().split()[1])
        except (FileNotFoundError, ProcessLookupError):
            pass
    return out


def rss(pid):
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith("VmHWM"):
                return int(line.split()[1])


def counters(path, t0, t1):
    """Deltas of the cumulative counters between the first and last line in [t0, t1]."""
    rows = []
    try:
        with open(path) as f:
            for line in f:
                v = line.split()
                if len(v) >= 2 and t0 <= float(v[0]) <= t1:
                    rows.append([float(v[0])] + [int(x) for x in v[1:]])
    except FileNotFoundError:
        return None
    if len(rows) < 2:
        return None
    a, b = rows[0], rows[-1]
    return b[0] - a[0], [y - x for x, y in zip(a[1:], b[1:])]


def one(a, binary, env, scpu, lcpu, lthreads):
    port = next(v for k, v in PORTS.items() if binary.startswith(k))
    stats = None
    env = dict(env)
    if env.get("GIONG_STARVED_STATS") == "@":
        stats = tempfile.mktemp(prefix="starved-stats-")
        env["GIONG_STARVED_STATS"] = stats
    p = subprocess.Popen(["taskset", "-c", scpu, os.path.join(a.bin_dir, binary)],
                         env={**os.environ, **env}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not wait_port(port):
            raise RuntimeError(f"{binary} did not start")
        cmd = ["taskset", "-c", lcpu, os.path.join(a.bin_dir, "lab-loadgen"), "--addr", f"127.0.0.1:{port}",
               "--threads", str(lthreads), "--duration", str(a.duration), "--warmup", str(a.warmup),
               "--conns", str(a.conns)]
        if a.rate:
            cmd += ["--rate", str(a.rate)]
        cmd += a.loadgen_args.split()
        lg = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        s = {}

        def sample():
            time.sleep(a.warmup)
            s["t0"] = time.time()
            s["a"] = proc_sample(p.pid)
            time.sleep(a.duration)
            s["b"] = proc_sample(p.pid)
            s["t1"] = time.time()
            s["hwm"] = rss(p.pid)
        t = threading.Thread(target=sample)
        t.start()
        out, err = lg.communicate(timeout=a.duration + a.warmup + 120)
        t.join()
        if lg.returncode != 0:
            raise RuntimeError(f"loadgen failed: {err[-500:]}")
        r = json.loads(out.strip().splitlines()[-1])
        d = {k: s["b"][k] - s["a"][k] for k in s["a"]}
        rps = r.get("goodput_rps", r["rps"])
        n = rps * r["duration_s"]
        lat = r["latency"]
        row = {
            "rps": round(r["rps"], 1), "errors": r.get("errors", 0),
            "p50_us": lat["p50_us"], "p99_us": lat["p99_us"], "p999_us": lat["p999_us"],
            "max_us": lat.get("max_us", ""),
            "cpu_us_per_req": round((d["utime"] + d["stime"]) / n * 1e6, 3),
            "user_us_per_req": round(d["utime"] / n * 1e6, 3),
            "sys_us_per_req": round(d["stime"] / n * 1e6, 3),
            "vol_cs_per_req": round(d["vol"] / n, 4),
            "runq_wait_us_per_req": round(d["wait_ns"] / n / 1e3, 3),
            "hwm_kib": s["hwm"],
        }
        if stats:
            c = counters(stats, s["t0"] + 0.2, s["t1"] - 0.2)
            if c:
                row["stats_s"] = round(c[0], 3)
                for name, v in zip(COUNTERS, c[1]):
                    row[name] = v
        return row
    finally:
        p.terminate()
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill(); p.wait()
        if stats and os.path.exists(stats):
            os.unlink(stats)
        time.sleep(0.3)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin-dir", required=True)
    ap.add_argument("--variants", nargs="+", required=True)
    ap.add_argument("--conns", type=int, default=8000)
    ap.add_argument("--rate", type=int, default=20000, help="0 for closed loop")
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--duration", type=float, default=8)
    ap.add_argument("--warmup", type=float, default=4)
    ap.add_argument("--loadgen-args", default="")
    ap.add_argument("--point", help="the name of the point in the csv (default: <conns>)")
    ap.add_argument("--out", required=True, help="csv file; rows are appended")
    a = ap.parse_args()
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    cpus = sorted(os.sched_getaffinity(0))
    scpu, load = str(cpus[-1]), cpus[:-1]
    lcpu = ",".join(map(str, load))
    variants = []
    for v in a.variants:
        name, _, rest = v.partition("=")
        parts = rest.split(":")
        variants.append((name, parts[0], dict(p.split("=", 1) for p in parts[1:])))
    point = a.point or str(a.conns)
    new = not os.path.exists(a.out)
    rows = {name: [] for name, _, _ in variants}
    with open(a.out, "a", newline="") as f:
        w = csv.DictWriter(f, fieldnames=COLS)
        if new:
            w.writeheader()
        for rnd in range(1, a.rounds + 1):
            for name, binary, env in variants:
                row = one(a, binary, env, scpu, lcpu, len(load))
                row.update(point=point, round=rnd, variant=name)
                w.writerow(row); f.flush()
                rows[name].append(row)
                extra = ""
                if "parks" in row:
                    n = row["rps"] * row["stats_s"]
                    extra = (f" | per req: sqes {row['sqes'] / n:.2f} cqes {row['cqes'] / n:.2f} enobufs "
                             f"{row['enobufs'] / n:.2f} enters {row['enters'] / n:.3f} | per park: once "
                             f"{row['once_armed'] / max(row['parks'], 1):.0f} enobufs "
                             f"{row['enobufs'] / max(row['parks'], 1):.0f} bufs "
                             f"{row['whole_bufs'] / max(row['parks'], 1):.0f}")
                print(f"r{rnd} {name:14} rps {row['rps']:9.0f} p50 {row['p50_us']:9.1f} p99 {row['p99_us']:9.1f} "
                      f"cpu {row['cpu_us_per_req']:6.2f} user {row['user_us_per_req']:5.2f} "
                      f"sys {row['sys_us_per_req']:6.2f} err {row['errors']}{extra}", flush=True)
    print(f"\n# {point}: median (min to max) of {a.rounds} rounds")
    for name, _, _ in variants:
        cells = []
        for col in ["rps", "p50_us", "p99_us", "cpu_us_per_req"]:
            vals = [r[col] for r in rows[name]]
            cells.append(f"{col} {statistics.median(vals):,.1f} ({min(vals):,.1f} to {max(vals):,.1f})")
        print(f"{name:14} " + " | ".join(cells))


if __name__ == "__main__":
    main()
