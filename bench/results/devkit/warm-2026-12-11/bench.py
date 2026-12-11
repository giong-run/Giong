#!/usr/bin/env python3
"""giong dev --warm, A/B: the first `giong check` and the first `giong test`
after an edit, with and without --warm, and the CPU the warm builds cost.

Usage: bench.py <giong binary> <project> <rounds> <out.csv> [edit|cold|load]

Each round starts `giong dev --background` (with or without --warm) on a
project whose check and test builds are current, edits src/lib.rs (a new
`pub fn`, so the library, the binary and the tests compile again), waits for
`giong dev wait`, pauses (0 s: the agent runs check at once; 10 s: it first
looks at the answer), then times `giong check --json` and `giong test --json`
(both drivers, as an agent runs it). CPU: user+system of every process each
command waited for (RUSAGE_CHILDREN), and of the runner's reaped children
(/proc/<pid>/stat cutime+cstime: the dev build and the warm builds) from just
before the edit to the end of the round. Variants run interleaved (ABBA).

`cold` is the case of dx-audit finding 12: each round starts with an empty
target directory of its own (the dev build takes the dependencies from the
build store, as a second project on a machine does), then `giong dev
--background` returns once the service serves, and after the pause the
first `giong check` and `giong test` of the session run. The runner's CPU
is counted from its start.

`load` is `cold` with a 10 s pause on a machine kept busy by 4 spinning
processes at normal priority. With BENCH_NOYIELD=1 it adds a third
variant: warm without the request to make way that `giong check` and
`giong test` send (`noyield`: GIONG_WARM_NOYIELD_BENCH=1, honoured only by
a binary built with that switch, see README.md).
"""
import json
import os
import re
import resource
import subprocess
import sys
import time

GIONG, PROJECT, ROUNDS, OUT = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
MODE = sys.argv[5] if len(sys.argv) > 5 else "edit"
TICK = os.sysconf("SC_CLK_TCK")
PAUSES = {"edit": [0, 10], "cold": [0, 30], "load": [10]}[MODE]
VARIANTS = ["off", "warm"] + (["noyield"] if os.environ.get("BENCH_NOYIELD") else [])
COLD_BASE = os.environ.get("COLD_TARGET_BASE", "/tmp/warm-cold")


def run(args, check=True):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    p = subprocess.run([GIONG] + args, cwd=PROJECT, capture_output=True, text=True)
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    if check and p.returncode not in (0, 1):
        raise SystemExit(f"giong {args} failed: {p.stdout[-2000:]} {p.stderr[-2000:]}")
    return p, wall, cpu


def runner_cpu(pid):
    with open(f"/proc/{pid}/stat") as f:
        stat = f.read()
    rest = stat[stat.rfind(")") + 2:].split()
    # fields 14-17 (utime, stime, cutime, cstime) are rest[11..15]
    return sum(int(x) for x in rest[11:15]) / TICK


def status():
    p, _, _ = run(["dev", "status", "--json"])
    return json.loads(p.stdout)["data"]


def edit(n):
    path = os.path.join(PROJECT, "src/lib.rs")
    with open(path) as f:
        text = f.read()
    text = re.sub(r"\n// bench-edit\n.*\Z", "", text, flags=re.S)
    text += f"\n// bench-edit\npub fn bench_round() -> u32 {{\n    {n}\n}}\n"
    with open(path, "w") as f:
        f.write(text)


def settle_builds():
    # The check and test builds of the files as they are, so a round
    # measures only its own edit.
    run(["check", "--json"])
    run(["test", "--quick", "--json"])


def cold(variant, pause, n):
    import shutil
    if variant == "noyield":
        os.environ["GIONG_WARM_NOYIELD_BENCH"] = "1"
    else:
        os.environ.pop("GIONG_WARM_NOYIELD_BENCH", None)
    target = f"{COLD_BASE}-{n}"
    shutil.rmtree(target, ignore_errors=True)
    os.environ["CARGO_TARGET_DIR"] = target
    try:
        args = ["dev", "--background", "--json"] + (["--warm"] if variant != "off" else [])
        p, start_s, _ = run(args)
        pid = json.loads(p.stdout)["data"]["pid"]
        time.sleep(pause)
        warm_at_check = status().get("warm") or {}
        pc, check_s, check_cpu = run(["check", "--json"])
        pt, test_s, test_cpu = run(["test", "--json"])
        ok = json.loads(pc.stdout)["ok"] and json.loads(pt.stdout)["ok"]
        t = time.monotonic()
        while variant != "off" and status()["warm"]["state"] == "running" and time.monotonic() - t < 300:
            time.sleep(0.2)
        final_warm = status().get("warm") or {}
        cpu1 = runner_cpu(pid)
        run(["dev", "stop", "--json"])
    finally:
        shutil.rmtree(target, ignore_errors=True)
    return {
        "variant": variant,
        "pause_s": pause,
        "round": n,
        "wait_s": round(start_s, 3),
        "check_s": round(check_s, 3),
        "check_took_ms": json.loads(pc.stdout)["data"].get("took_ms"),
        "check_cpu_s": round(check_cpu, 2),
        "test_s": round(test_s, 3),
        "test_cpu_s": round(test_cpu, 2),
        "runner_cpu_s": round(cpu1, 2),
        "warm_at_check": warm_at_check.get("state", ""),
        "warm_took_ms": final_warm.get("took_ms"),
        "ok": ok,
        "load1": os.getloadavg()[0],
    }


def one(variant, pause, n):
    if MODE in ("cold", "load"):
        return cold(variant, pause, n)
    settle_builds()
    args = ["dev", "--background", "--json"] + (["--warm"] if variant == "warm" else [])
    p, _, _ = run(args)
    pid = json.loads(p.stdout)["data"]["pid"]
    if variant == "warm":
        # The start's own cycle (nothing to build) out of the way.
        t = time.monotonic()
        while status()["warm"]["state"] not in ("done", "failed") and time.monotonic() - t < 120:
            time.sleep(0.2)
    else:
        time.sleep(3)
    cpu0 = runner_cpu(pid)
    edit(n)
    _, wait_s, _ = run(["dev", "wait", "--json"])
    time.sleep(pause)
    warm_at_check = status().get("warm") or {}
    pc, check_s, check_cpu = run(["check", "--json"])
    pt, test_s, test_cpu = run(["test", "--json"])
    ok = json.loads(pc.stdout)["ok"] and json.loads(pt.stdout)["ok"]
    # Let a warm build still running end before the runner's CPU is read.
    t = time.monotonic()
    while variant == "warm" and status()["warm"]["state"] == "running" and time.monotonic() - t < 120:
        time.sleep(0.2)
    final_warm = (status().get("warm") or {})
    cpu1 = runner_cpu(pid)
    run(["dev", "stop", "--json"])
    return {
        "variant": variant,
        "pause_s": pause,
        "round": n,
        "wait_s": round(wait_s, 3),
        "check_s": round(check_s, 3),
        "check_took_ms": json.loads(pc.stdout)["data"].get("took_ms"),
        "check_cpu_s": round(check_cpu, 2),
        "test_s": round(test_s, 3),
        "test_cpu_s": round(test_cpu, 2),
        "runner_cpu_s": round(cpu1 - cpu0, 2),
        "warm_at_check": warm_at_check.get("state", ""),
        "warm_took_ms": final_warm.get("took_ms"),
        "ok": ok,
        "load1": os.getloadavg()[0],
    }


def main():
    rows = []
    fields = None
    n = 0
    spinners = []
    if MODE == "load":
        spinners = [subprocess.Popen([sys.executable, "-c", "while True: pass"]) for _ in range(4)]
    try:
        run_rounds(rows, fields, n)
    finally:
        for s in spinners:
            s.kill()


def run_rounds(rows, fields, n):
    with open(OUT, "w") as out:
        for r in range(ROUNDS):
            order = VARIANTS if r % 2 == 0 else VARIANTS[::-1]
            for pause in PAUSES:
                for variant in order:
                    n += 1
                    row = one(variant, pause, n)
                    rows.append(row)
                    if fields is None:
                        fields = list(row)
                        out.write(",".join(fields) + "\n")
                    out.write(",".join(str(row[k]) for k in fields) + "\n")
                    out.flush()
                    print(row, flush=True)


if __name__ == "__main__":
    main()
