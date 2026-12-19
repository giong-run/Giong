#!/usr/bin/env python3
"""Alternating rounds of the lab's `conns` point (open loop at a fixed rate
over N connections, server on one CPU) for several server variants.

    flock /home/user/bench.lock python3 bench/results/conns-8k/run.py \
        --bin-dir $CARGO_TARGET_DIR/release --conns 8000 --rounds 5 \
        --variants uring=bench-giong epoll=bench-giong:GIONG_DRIVER=epoll tokio=bench-tokio-raw \
        --out bench/results/conns-8k/raw/<tag>

A variant is `name=binary[:ENV=VALUE[:ENV=VALUE...]]`. The method is the
lab's (bench/lab/lab.py, `conns`): server pinned to the last CPU, the load
generator (bench/lab/loadgen) to the others, 4 s warm-up and 8 s measured,
the variants taking turns within each round. Besides the load generator's
JSON it records, from /proc, the server's CPU time (user and system apart),
context switches and run-queue wait during the measurement.
"""
import argparse, json, os, resource, socket, statistics, subprocess, sys, threading, time

PORTS = {"bench-giong": 3006, "bench-tokio-raw": 3005, "bench-monoio": 3007, "bench-glommio": 3008}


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
    out = {"utime": 0.0, "stime": 0.0, "vol": 0, "invol": 0, "run_ns": 0, "wait_ns": 0, "slices": 0}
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
                    elif line.startswith("nonvoluntary_ctxt_switches"):
                        out["invol"] += int(line.split()[1])
            with open(base + "/schedstat") as f:
                r, w, s = f.read().split()
            out["run_ns"] += int(r); out["wait_ns"] += int(w); out["slices"] += int(s)
        except (FileNotFoundError, ProcessLookupError):
            pass
    return out


def rss(pid):
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith("VmHWM"):
                return int(line.split()[1])


def one(a, name, binary, env, scpu, lcpu, lthreads):
    port = next(v for k, v in PORTS.items() if binary.startswith(k))
    p = subprocess.Popen(["taskset", "-c", scpu, os.path.join(a.bin_dir, binary)],
                         env={**os.environ, **env}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not wait_port(port):
            raise RuntimeError(f"{name} did not start")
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
            s["a"] = proc_sample(p.pid)
            time.sleep(a.duration)
            s["b"] = proc_sample(p.pid)
            s["hwm"] = rss(p.pid)
        t = threading.Thread(target=sample)
        t.start()
        out, err = lg.communicate(timeout=a.duration + a.warmup + 120)
        t.join()
        if lg.returncode != 0:
            raise RuntimeError(f"loadgen failed: {err[-500:]}")
        r = json.loads(out.strip().splitlines()[-1])
        d = {k: s["b"][k] - s["a"][k] for k in s["a"]}
        n = r.get("goodput_rps", r["rps"]) * r["duration_s"]
        r["server"] = {
            "cpu_us_per_req": round((d["utime"] + d["stime"]) / n * 1e6, 3),
            "user_us_per_req": round(d["utime"] / n * 1e6, 3),
            "sys_us_per_req": round(d["stime"] / n * 1e6, 3),
            "vol_cs_per_req": round(d["vol"] / n, 4),
            "invol_cs_per_req": round(d["invol"] / n, 5),
            "runq_wait_us_per_req": round(d["wait_ns"] / n / 1e3, 3),
            "hwm_kib": s["hwm"],
        }
        return r
    finally:
        p.terminate()
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill(); p.wait()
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
    ap.add_argument("--loadgen-args", default="", help='more arguments for the load generator, e.g. "--mix /upload --body 65536"')
    ap.add_argument("--stall", help="BUSY_US,PERIOD_US: run bench/results/conns-8k/stall.c on the server's CPU")
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    os.makedirs(a.out, exist_ok=True)
    cpus = sorted(os.sched_getaffinity(0))
    scpu, load = str(cpus[-1]), cpus[:-1]
    lcpu = ",".join(map(str, load))
    variants = []
    for v in a.variants:
        name, _, rest = v.partition("=")
        parts = rest.split(":")
        variants.append((name, parts[0], dict(p.split("=", 1) for p in parts[1:])))
    rows = {name: [] for name, _, _ in variants}
    hog = None
    if a.stall:
        busy, period = a.stall.split(",")
        hog = subprocess.Popen([os.path.join(a.bin_dir, "stall"), scpu, busy, period])
    try:
        rounds(a, variants, rows, scpu, lcpu, len(load))
    finally:
        if hog:
            hog.kill()
    cols = ["rps", "p50_us", "p99_us", "p999_us", "cpu_us", "sys_us", "vcs_per_req", "errors"]
    lines = [f"# {a.conns} connections, rate {a.rate}, {a.rounds} rounds" + (f", stall {a.stall}" if a.stall else "")
             + ": median (min to max)", "",
             "| variant | " + " | ".join(cols) + " |", "|---|" + "---:|" * len(cols)]
    for name, _, _ in variants:
        cells = []
        for i in range(len(cols)):
            vals = [row[i] for row in rows[name]]
            cells.append(f"{statistics.median(vals):,.2f} ({min(vals):,.2f} to {max(vals):,.2f})")
        lines.append(f"| {name} | " + " | ".join(cells) + " |")
    text = "\n".join(lines) + "\n"
    with open(os.path.join(a.out, f"summary-{a.conns}.md"), "w") as f:
        f.write(text)
    print(text)


def rounds(a, variants, rows, scpu, lcpu, lthreads):
    for rnd in range(1, a.rounds + 1):
        for name, binary, env in variants:
            r = one(a, name, binary, env, scpu, lcpu, lthreads)
            with open(os.path.join(a.out, f"{a.conns}--{name}--r{rnd}.json"), "w") as f:
                json.dump(r, f, indent=1)
            lat, sv = r["latency"], r["server"]
            rows[name].append((r["rps"], lat["p50_us"], lat["p99_us"], lat["p999_us"], sv["cpu_us_per_req"],
                               sv["sys_us_per_req"], sv["vol_cs_per_req"], r.get("errors", 0)))
            print(f"r{rnd} {name:14} rps {r['rps']:9.0f} p50 {lat['p50_us']:7.1f} p99 {lat['p99_us']:8.1f} "
                  f"p99.9 {lat['p999_us']:8.1f} cpu {sv['cpu_us_per_req']:6.2f} sys {sv['sys_us_per_req']:6.2f} "
                  f"vcs/req {sv['vol_cs_per_req']:.3f} runq {sv['runq_wait_us_per_req']:.2f} err {r.get('errors', 0)}",
                  flush=True)


if __name__ == "__main__":
    main()
