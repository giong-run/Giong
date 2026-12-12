#!/usr/bin/env python3
"""Speed and memory thresholds: instructions per operation on giong's hot
paths, counted by callgrind, and heap per idle connection, checked against
bench/instr/baseline.csv.

    scripts/instr.py check     measure, compare with the baseline, exit 1 past a limit
    scripts/instr.py update    measure and write the baseline (keeps each limit)
    scripts/instr.py measure   measure only

A check also writes drift.md beside its counts when rows are past half their
limit (and removes one left there when none is): what the weekly run on main
puts into the `instr-drift` issue (.github/workflows/instr-drift.yml).

Options: --rounds N (default 3; the median of the rounds counts), --out DIR
(default target/instr), --cases a,b (default all). BENCH_INSTR=path uses a
binary built already instead of building bench/instr.

Why instructions: on a shared CI runner the time a request takes moves by
tens of percent from run to run, the number of instructions it executes by
less than 0.1% (bench/instr/README.md has the measurements). The count
leaves out the kernel and cache misses, so it complements bench/run.sh.

The counts depend on the compiler (pinned in bench/instr/rust-toolchain.toml),
valgrind's version and the io_uring features the kernel offers; the
baseline records all three and a check refuses to compare across a change.
"""

import argparse
import csv
import io
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRATE = os.path.join(ROOT, "bench", "instr")
BASELINE = os.path.join(CRATE, "baseline.csv")
DRIVERS = ["io_uring", "epoll"]
ITERATIONS = 2000
WARMUP = 500
IDLE_CONNECTIONS = 2000
VALGRIND = shutil.which("valgrind") or "valgrind"
# Tolerances (percent) for metrics that have none in the baseline yet.
DEFAULT_TOLERANCE = {
    "instructions": 1.0,
    "allocations": 1.0,
    "heap_bytes": 1.0,
    "rss_bytes": 10.0,
}


def run(cmd, env=None, cwd=None):
    return subprocess.run(cmd, env=env, cwd=cwd, check=True, capture_output=True, text=True).stdout


def toolchain():
    with open(os.path.join(CRATE, "rust-toolchain.toml")) as f:
        return re.search(r'channel\s*=\s*"([^"]+)"', f.read()).group(1)


def build():
    if os.environ.get("BENCH_INSTR"):
        return os.environ["BENCH_INSTR"]
    print("== building bench/instr", file=sys.stderr)
    # Cargo names the binary it built: with CARGO_TARGET_DIR (or a
    # build.target-dir) set, bench/instr/target holds an older build, if any.
    out = subprocess.run(
        ["cargo", "build", "--release", "--locked", "--message-format=json-render-diagnostics"],
        cwd=CRATE, check=True, stdout=subprocess.PIPE, text=True,
    ).stdout
    for line in out.splitlines():
        msg = json.loads(line)
        if msg.get("reason") == "compiler-artifact" and msg["target"]["name"] == "bench-instr" \
                and msg.get("executable"):
            return msg["executable"]
    sys.exit("cargo built bench/instr but named no bench-instr binary")


def environment(binary):
    env = {
        "rustc": run(["rustc", "--version"], cwd=CRATE).strip(),
        "valgrind": run(["valgrind", "--version"]).strip(),
        "kernel": platform.release(),
    }
    for d in DRIVERS:
        env[f"driver {d}"] = run([binary, "info"], env={**os.environ, "GIONG_DRIVER": d}).strip()
    try:
        with open("/proc/cpuinfo") as f:
            env["cpu"] = re.search(r"model name\s*:\s*(.*)", f.read()).group(1)
    except (OSError, AttributeError):
        env["cpu"] = "unknown"
    return env


def cases(binary):
    names = [line.split()[0] for line in run([binary, "list"]).splitlines()]
    return [n for n in names if not n.startswith("idle-")], [n for n in names if n.startswith("idle-")]


def parse_fields(line):
    return dict(kv.split("=", 1) for kv in line.split() if "=" in kv)


def measure_case(binary, driver, case, tmp):
    for f in os.listdir(tmp):
        os.remove(os.path.join(tmp, f))
    # The same stack on every machine and in every job: where the stack
    # starts depends on the size of the environment and of the program's
    # path, and a few copies cost some instructions more or less by the
    # alignment of what is on it (web: 0.2% between two environments). So
    # the environment is giong's own variables only and the path is relative.
    env = {k: v for k, v in sorted(os.environ.items()) if k.startswith("GIONG_")}
    env["GIONG_DRIVER"] = driver
    out = subprocess.run(
        [VALGRIND, "--tool=callgrind", f"--callgrind-out-file={tmp}/cg.%p",
         "./" + os.path.basename(binary), "run", case, str(ITERATIONS), str(WARMUP)],
        env=env, cwd=os.path.dirname(os.path.abspath(binary)), capture_output=True, text=True,
    )
    if out.returncode != 0:
        sys.exit(f"{case} on {driver} failed:\n{out.stderr[-3000:]}")
    fields = parse_fields(next(l for l in out.stdout.splitlines() if l.startswith(f"case={case} ")))
    dumps = [f for f in os.listdir(tmp) if re.fullmatch(r"cg\.\d+\.1", f)]
    if len(dumps) != 1:
        sys.exit(f"{case} on {driver}: expected one callgrind dump, found {dumps}")
    with open(os.path.join(tmp, dumps[0])) as f:
        text = f.read()
    if f"Client Request: {case}" not in text:
        sys.exit(f"{case} on {driver}: the dump is not the case's")
    total = int(re.search(r"^totals:\s+(\d+)", text, re.M).group(1))
    return {
        "instructions": total / ITERATIONS,
        "allocations": float(fields["allocations_per_op"]),
    }


def measure_idle(binary, driver, case):
    env = {**os.environ, "GIONG_DRIVER": driver}
    # 2,000 sockets on each side of the loopback connections.
    out = subprocess.run(
        ["bash", "-c", f'ulimit -n 8192 && exec "$0" idle {case} {IDLE_CONNECTIONS}', binary],
        env=env, capture_output=True, text=True,
    )
    if out.returncode != 0:
        sys.exit(f"{case} on {driver} failed:\n{out.stderr[-3000:]}")
    fields = parse_fields(next(l for l in out.stdout.splitlines() if l.startswith(f"case={case} ")))
    return {
        "heap_bytes": float(fields["heap_bytes_per_conn"]),
        "rss_bytes": float(fields["rss_bytes_per_conn"]),
        "allocations": float(fields["allocations_per_conn"]),
    }


def measure(args):
    binary = build()
    env = environment(binary)
    ops, idle = cases(binary)
    if args.cases:
        wanted = set(args.cases.split(","))
        ops = [c for c in ops if c in wanted]
        idle = [c for c in idle if c in wanted]
    raw = []  # (round, driver, case, metric, value)
    with tempfile.TemporaryDirectory() as tmp:
        for r in range(1, args.rounds + 1):
            for driver in DRIVERS:
                for case in ops:
                    for metric, value in measure_case(binary, driver, case, tmp).items():
                        raw.append((r, driver, case, metric, value))
                for case in idle:
                    for metric, value in measure_idle(binary, driver, case).items():
                        raw.append((r, driver, case, metric, value))
            print(f"== round {r} of {args.rounds} done", file=sys.stderr)
    medians = {}
    for key in dict.fromkeys((d, c, m) for _, d, c, m, _ in raw):
        medians[key] = statistics.median(v for _, d, c, m, v in raw if (d, c, m) == key)
    os.makedirs(args.out, exist_ok=True)
    with open(os.path.join(args.out, "raw.csv"), "w", newline="") as f:
        header(f, env, args)
        w = csv.writer(f, lineterminator="\n")
        w.writerow(["round", "driver", "case", "metric", "value"])
        for row in raw:
            w.writerow(row[:4] + (f"{row[4]:.3f}",))
    return env, medians, raw


def header(f, env, args):
    f.write(f"# scripts/instr.py, {args.rounds} rounds, {ITERATIONS} operations after "
            f"{WARMUP} of warm-up, {IDLE_CONNECTIONS} idle connections\n")
    for k, v in env.items():
        f.write(f"# {k}: {v}\n")


def read_baseline(path=BASELINE):
    env, rows = {}, {}
    if not os.path.exists(path):
        return env, rows
    with open(path) as f:
        lines = f.read().splitlines()
    for line in lines:
        m = re.match(r"# ([^:]+): (.*)", line)
        if m:
            env[m.group(1)] = m.group(2)
    for row in csv.DictReader(io.StringIO("\n".join(l for l in lines if not l.startswith("#")))):
        rows[(row["driver"], row["case"], row["metric"])] = (float(row["value"]), float(row["tolerance_pct"]))
    return env, rows


def write_baseline(path, env, medians, old, args):
    with open(path, "w", newline="") as f:
        header(f, env, args)
        f.write("# The median of the rounds; a measurement more than tolerance_pct away from\n"
                "# value, either way, fails `scripts/instr.py check`. Raw rounds:\n"
                "# bench/results/instr/raw.csv. Refresh: bench/instr/README.md.\n")
        w = csv.writer(f, lineterminator="\n")
        w.writerow(["driver", "case", "metric", "value", "tolerance_pct"])
        for (d, c, m), v in medians.items():
            tol = old.get((d, c, m), (None, DEFAULT_TOLERANCE[m]))[1]
            w.writerow([d, c, m, f"{v:.1f}" if m != "allocations" else f"{v:.3f}", f"{tol:g}"])


# What must match for two counts to be comparable. The kernel version and
# the CPU model are recorded but not compared: what of them matters is the
# driver's io_uring features (compared) and the code paths glibc and ring
# pick by CPU feature, which move the counts by at most 0.25% (README).
COMPARABLE = ["rustc", "valgrind"] + [f"driver {d}" for d in DRIVERS]


def check(args):
    base_env, base = read_baseline()
    if not base:
        sys.exit(f"no baseline at {BASELINE}; run scripts/instr.py update")
    env, medians, _ = measure(args)
    write_baseline(os.path.join(args.out, "baseline.csv"), env, medians, base, args)
    lines = ["| driver | case | metric | baseline | now | change | limit | |",
             "|---|---|---|---:|---:|---:|---:|---|"]
    failures, mismatched, close, drifted = [], [], [], []
    for k in COMPARABLE:
        if base_env.get(k) != env.get(k):
            mismatched.append(f"{k}: baseline `{base_env.get(k)}`, now `{env.get(k)}`")
    for key, now in medians.items():
        if key not in base:
            failures.append(f"{'/'.join(key)} has no baseline")
            continue
        value, tol = base[key]
        change = (now - value) / value * 100 if value else (0.0 if now == 0 else float("inf"))
        ok = abs(change) <= tol
        if not ok:
            failures.append(f"{key[1]} ({key[0]}) {key[2]}: {value:g} -> {now:.1f} ({change:+.2f}%, limit {tol:g}%)")
        elif abs(change) > tol / 2:
            close.append(f"{key[1]} ({key[0]}) {key[2]}: {value:g} -> {now:.1f} ({change:+.2f}%, limit {tol:g}%)")
        if abs(change) > tol / 2:
            drifted.append((key, value, now, change, tol))
        lines.append(f"| {key[0]} | {key[1]} | {key[2]} | {value:g} | {now:.1f} | {change:+.2f}% | "
                     f"±{tol:g}% | {'ok' if ok else '**FAIL**'} |")
    for key in base:
        if key not in medians and not args.cases:
            failures.append(f"{'/'.join(key)} is in the baseline but was not measured")
    write_drift(os.path.join(args.out, "drift.md"), drifted)
    report = ["## Instructions per operation and memory per idle connection", ""]
    if mismatched:
        report += ["The baseline was measured with another setup, so the counts cannot be compared:", ""]
        report += [f"- {m}" for m in mismatched] + [""]
    if close:
        # A step that passes is still a step: a reviewer should see +1.8% of
        # memory per connection without reading the whole table.
        report += ["Within the limits, but past half of one. If this pull request is not meant "
                   "to move these, say in its description where the difference comes from:", ""]
        report += [f"- {c}" for c in close] + [""]
    report += lines + [""]
    if failures or mismatched:
        report += [
            "Outside the limits. If the change is meant to cost or save this much, take the "
            "new baseline this job measured (the `instr` artifact, `baseline.csv`, also printed "
            "below) and commit it as `bench/instr/baseline.csv` in the same pull request, saying "
            "why in its description. Otherwise, find what made the hot path slower: "
            "`callgrind_annotate` on a dump from `bench/instr` (README) shows where.", ""]
    text = "\n".join(report)
    print(text)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as f:
            f.write(text + "\n")
    if failures or mismatched:
        print("\n".join(failures), file=sys.stderr)
        print("\n== the baseline measured now:\n", file=sys.stderr)
        with open(os.path.join(args.out, "baseline.csv")) as f:
            print(f.read(), file=sys.stderr)
        sys.exit(1)


def write_drift(path, drifted):
    """The rows past half their limit, as the text of the `instr-drift` issue.

    Each change passes its own check, so nobody owns what they add up to: a
    row moves with every one of them and is only ever shifted by a change's
    own difference, until a change that adds next to nothing fails on it (two
    runs of one tree differ by up to 0.13% a row). On main this says so while
    there is still room. The first line names the rows without their numbers,
    so that a reader can tell whether the list changed.
    """
    if not drifted:
        if os.path.exists(path):
            os.remove(path)
        return
    names = " ".join(sorted(f"{d}/{c}/{m}{'+' if change > 0 else '-'}" for (d, c, m), _, _, change, _ in drifted))
    lines = [f"<!-- rows {names} -->",
             "Rows of `bench/instr/baseline.csv` that this commit is past half their limit from:", "",
             "| driver | case | metric | baseline | now | change | limit |",
             "|---|---|---|---:|---:|---:|---:|"]
    for (d, c, m), value, now, change, tol in drifted:
        lines.append(f"| {d} | {c} | {m} | {value:g} | {now:.1f} | {change:+.2f}% | ±{tol:g}% |")
    lines += ["",
              "Every change passed its own check; these rows are what they add up to. A row this "
              "far from its baseline fails by chance on a change that adds nothing, since two "
              "runs of one tree differ by up to 0.13% a row.", "",
              "For each row: find when it was last a measurement (`git log -S'<the row>' -- "
              "bench/instr/baseline.csv`), run `scripts/instr.py measure --cases <case>` at the "
              "commits since that changed the code under it, and name the steps "
              "(`bench/results/instr/http1-drift.txt` is such a table). A step that is waste gets "
              "fixed. What remains is re-measured, in a pull request that changes only "
              "`bench/instr/baseline.csv`, with the steps in the file's header.", ""]
    with open(path, "w") as f:
        f.write("\n".join(lines))


def update(args):
    if args.cases:
        sys.exit("update measures every case; leave out --cases")
    _, old = read_baseline()
    env, medians, _ = measure(args)
    write_baseline(BASELINE, env, medians, old, args)
    results = os.path.join(ROOT, "bench", "results", "instr")
    os.makedirs(results, exist_ok=True)
    os.replace(os.path.join(args.out, "raw.csv"), os.path.join(results, "raw.csv"))
    print(f"wrote {os.path.relpath(BASELINE, ROOT)} and bench/results/instr/raw.csv", file=sys.stderr)


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("command", choices=["check", "update", "measure"])
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--out", default=os.path.join(ROOT, "target", "instr"))
    p.add_argument("--cases", default="")
    args = p.parse_args()
    want = toolchain()
    have = run(["rustc", "--version"], cwd=CRATE)
    if f"rustc {want} " not in have:
        sys.exit(f"bench/instr is pinned to Rust {want} (rust-toolchain.toml) but rustc there is "
                 f"{have.strip()}: rustup toolchain install {want}")
    if args.command == "check":
        check(args)
    elif args.command == "update":
        update(args)
    else:
        env, medians, _ = measure(args)
        for (d, c, m), v in medians.items():
            print(f"{d:9} {c:16} {m:13} {v:12.1f}")


if __name__ == "__main__":
    main()
