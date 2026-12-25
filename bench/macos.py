#!/usr/bin/env python3
"""Gióng against Tokio on macOS, and a change against the code before it.

    bench/macos.py [--rounds 5] [--secs 2] [--before DIR] [--only NAME,...] [--out DIR]

HTTP over loopback (bench/giong and bench/tokio-raw, the same program twice;
bench/giong-http and bench/axum) with one worker and with several, new
connections, UDP echoes and files. `--before DIR` measures the checkout in DIR
too (`before`), beside this one (`giong`).

macOS cannot pin a thread to a core, so a run's rate moves with where the
scheduler puts it. The cost of an answer does not move as much, so each row
also says what the server spent per answer, from the kernel's counters for its
process (proc_pid_rusage): CPU time, instructions and cycles (user and
kernel). The load generator spins, so the server does not pay for waking it.
The order of the servers rotates from round to round.
"""
import argparse, csv, ctypes, json, os, socket, statistics, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
libc = ctypes.CDLL(None)
UDP_PORT = 7788


class Usage(ctypes.Structure):
    """rusage_info_v4 (<sys/resource.h>)."""
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(n, ctypes.c_uint64) for n in (
        "user_time system_time pkg_idle_wkups interrupt_wkups pageins wired_size resident_size "
        "phys_footprint start_abstime exit_abstime child_user_time child_system_time "
        "child_pkg_idle_wkups child_interrupt_wkups child_pageins child_elapsed_abstime "
        "diskio_bytesread diskio_byteswritten cpu_time_qos_default cpu_time_qos_maintenance "
        "cpu_time_qos_background cpu_time_qos_utility cpu_time_qos_legacy cpu_time_qos_user_initiated "
        "cpu_time_qos_user_interactive billed_system_time serviced_system_time logical_writes "
        "lifetime_max_phys_footprint instructions cycles billed_energy serviced_energy "
        "interval_max_phys_footprint runnable_time").split()]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


def usage(pid):
    u, tb = Usage(), Timebase()
    libc.mach_timebase_info(ctypes.byref(tb))
    if libc.proc_pid_rusage(pid, 4, ctypes.byref(u)) != 0:
        raise OSError("proc_pid_rusage failed")
    # Times are in units of the machine's clock (24 MHz on Apple Silicon).
    return (u.user_time + u.system_time) * tb.numer / tb.denom, u.instructions, u.cycles


def built(root, crate, binary):
    path = os.path.join(root, "bench", crate)
    env = {k: v for k, v in os.environ.items() if k != "CARGO_TARGET_DIR"}
    subprocess.run(["cargo", "build", "--release", "--quiet"], cwd=path, env=env, check=True)
    return os.path.join(path, "target", "release", binary)


def wait_for(port, udp):
    for _ in range(300):
        try:
            if udp:
                s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                s.settimeout(0.05)
                s.sendto(b"x", ("127.0.0.1", port))
                s.recv(16)
            else:
                socket.create_connection(("127.0.0.1", port), 0.2)
            return
        except OSError:
            time.sleep(0.02)
    raise SystemExit(f"nothing answers on port {port}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--secs", type=int, default=2)
    ap.add_argument("--before")
    ap.add_argument("--only")
    ap.add_argument("--out", default=os.path.join(HERE, "results", "macos"))
    a = ap.parse_args()

    trees = {"giong": ROOT}
    if a.before:
        trees = {"before": os.path.abspath(a.before), **trees}
    tool = built(ROOT, "macos", "bench-macos")
    load = built(ROOT, "lab/loadgen", "lab-loadgen")
    raw, http, udp, files = [], [], [], []
    for name, root in trees.items():
        raw.append((name, built(root, "giong", "bench-giong"), 3006))
        http.append((name, built(root, "giong-http", "bench-giong-http"), 3009))
        mine = built(root, "macos", "bench-macos")
        udp.append((name, [mine, "udp-server", "giong"]))
        files.append((name, [mine, "files", "giong"]))
    raw.append(("tokio", built(ROOT, "tokio-raw", "bench-tokio-raw"), 3005))
    http.append(("axum", built(ROOT, "axum", "bench-axum"), 3003))
    udp.append(("tokio", [tool, "udp-server", "tokio"]))
    files += [("tokio", [tool, "files", "tokio"]), ("std", [tool, "files", "std"])]

    def http_load(port, conns, threads, path, body=0):
        cmd = [load, "--addr", f"127.0.0.1:{port}", "--conns", str(conns), "--threads", str(threads),
               "--duration", str(a.secs), "--warmup", "0", "--mix", path, "--body", str(body), "--spin"]
        out = json.loads(subprocess.run(cmd, check=True, capture_output=True, text=True).stdout)
        if out["errors"] or out["connect_errors"] or out["non_2xx"]:
            print(f"  errors: {out['errors']} {out['connect_errors']} {out['non_2xx']}", file=sys.stderr)
        return out["goodput_rps"] * out["duration_s"], out["latency"]["p50_us"], out["latency"]["p99_us"]

    def count(*cmd):
        return float(subprocess.run([tool, *map(str, cmd)], check=True, capture_output=True, text=True).stdout), 0, 0

    # name: servers, workers, the load
    jobs = {
        "raw 1w 1 conn": (raw, 1, lambda p: http_load(p, 1, 1, "/json@1")),
        "raw 1w 64 conns": (raw, 1, lambda p: http_load(p, 64, 2, "/json@1")),
        "raw 4w 64 conns": (raw, 4, lambda p: http_load(p, 64, 3, "/json@1")),
        "raw 1w 16 KB answers": (raw, 1, lambda p: http_load(p, 16, 2, "/bytes?n=16384@1")),
        "raw 1w 64 KB uploads": (raw, 1, lambda p: http_load(p, 16, 2, "/upload@1", 65536)),
        "http 1w 64 conns": (http, 1, lambda p: http_load(p, 64, 2, "/json@1")),
        "http 4w 64 conns": (http, 4, lambda p: http_load(p, 64, 3, "/json@1")),
        "raw 1w new conns": (raw, 1, lambda p: count("churn", p, 3, a.secs)),
        "raw 4w new conns": (raw, 4, lambda p: count("churn", p, 3, a.secs)),
        "udp 1w 1 socket": (udp, 1, lambda p: count("udp-client", p, 1, a.secs)),
        "udp 1w 16 sockets": (udp, 1, lambda p: count("udp-client", p, 16, a.secs)),
        "udp 4w 16 sockets": (udp, 4, lambda p: count("udp-client", p, 16, a.secs)),
        "files read 1 task": (files, 1, ("read", 1)),
        "files read 64 tasks": (files, 1, ("read", 64)),
        "files open 1 task": (files, 1, ("open", 1)),
        "files open 64 tasks": (files, 1, ("open", 64)),
    }
    if a.only:
        jobs = {k: v for k, v in jobs.items() if any(o in k for o in a.only.split(","))}
    os.makedirs(a.out, exist_ok=True)
    rows = []
    for r in range(a.rounds):
        for job, (servers, workers, run) in jobs.items():
            n = r % len(servers)
            for s in servers[n:] + servers[:n]:
                name = s[0]
                if servers is files:
                    if name == "std" and run[1] != 1:
                        continue
                    d = os.path.join(os.environ.get("TMPDIR", "/tmp"), "giong-bench-macos")
                    cmd = [*s[1], run[0], run[1], 40000 if run[0] == "read" else 20000, d]
                    rate = float(subprocess.run([str(c) for c in cmd], check=True, capture_output=True, text=True).stdout)
                    rows.append((job, name, r, rate, 0, 0, 0, 0, 0))
                    continue
                env = dict(os.environ, GIONG_WORKERS=str(workers), TOKIO_WORKER_THREADS=str(workers))
                port = UDP_PORT if servers is udp else s[2]
                cmd = [*s[1], str(workers), str(port)] if servers is udp else [s[1]]
                p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                try:
                    wait_for(port, servers is udp)
                    c0 = usage(p.pid)
                    answers, p50, p99 = run(port)
                    c1 = usage(p.pid)
                finally:
                    p.kill()
                    p.wait()
                per = [(y - x) / max(answers, 1) for x, y in zip(c0, c1)]
                rows.append((job, name, r, answers / a.secs, *per, p50, p99))
        print(f"round {r + 1}/{a.rounds} done", file=sys.stderr)

    head = ["workload", "server", "round", "per_second", "cpu_ns", "instructions", "cycles", "p50_us", "p99_us"]
    with open(os.path.join(a.out, "raw.csv"), "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(head)
        w.writerows([*x[:3], *(round(v, 1) for v in x[3:])] for x in rows)
    lines = [f"{a.rounds} rounds of {a.secs} s, medians (per_second: min to max); per answer: the server's CPU time, instructions, cycles",
             f"{'workload':22} {'server':8} {'per_second':>10} {'min':>9} {'max':>9} {'cpu_ns':>8} {'instr':>8} {'cycles':>8} {'p50_us':>8} {'p99_us':>8}"]
    for job in jobs:
        for name in dict.fromkeys(x[1] for x in rows if x[0] == job):
            mine = [x for x in rows if x[0] == job and x[1] == name]
            med = [statistics.median(x[i] for x in mine) for i in range(3, 9)]
            rate = [x[3] for x in mine]
            lines.append(f"{job:22} {name:8} {med[0]:10.0f} {min(rate):9.0f} {max(rate):9.0f} {med[1]:8.0f} {med[2]:8.0f} {med[3]:8.0f} {med[4]:8.1f} {med[5]:8.1f}")
    text = "\n".join(lines)
    print(text)
    with open(os.path.join(a.out, "summary.txt"), "w") as f:
        f.write(text + "\n")


main()
