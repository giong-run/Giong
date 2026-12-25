#!/usr/bin/env python3
"""Runs the tests a change adds or edits many times, on a machine made hostile on purpose,
before the change can enter the merge queue.

    python3 scripts/burn-in.py                      the tests changed since origin/main
    python3 scripts/burn-in.py --plan               name them and stop
    python3 scripts/burn-in.py --base <ref>         changed since <ref>
    python3 scripts/burn-in.py --test giong-http:rescue:a_name ...
                                                    these ones (package:target:function;
                                                    the target of unit tests is `lib`)
    python3 scripts/burn-in.py --weather ports      only this one (may be repeated)
    python3 scripts/burn-in.py --minutes 10         the time to spend running (default 6)
    python3 scripts/burn-in.py --release            on the release build, as in CI
    python3 scripts/burn-in.py --json FILE          also write the result there

Why: a flaky test is found by the merge queue days after it lands, on a pull request that
did not touch it, and costs that pull request a queue run. It almost always shows for the
same reason: a CI runner is slower, more crowded or more often paused than the machine the
test was written on. So a new test meets those conditions here first, while its author
still has it open. docs/WORKFLOW.md has the numbers.

A change to a helper that tests share brings in every test of the file. Those the change
does not touch itself are run and reported, but their failures do not fail the burn-in:
they may well be older than the change. Nor does a failure in `ports` of an old test that
the change edits: it is likely its harness's.

Each test runs alone in a process of its own, over and over, in turn under each weather:

    calm      nothing else: a test that fails here is simply wrong
    crowded   one CPU, shared with busy loops: everything takes several times as long
    paused    everything the test runs stops for 20 to 300 ms at random moments, as a
              virtual machine is stopped by its host: it has one CPU, at the lowest
              priority, which another process takes in bursts. (Not SIGSTOP: a socket
              read with a timeout returns EINTR after one, which no paused machine does.)
    ports     a network of its own with 256 ports to give out, a quarter of them held for a
              moment each by another process: a port that was free a moment ago is not. A
              test that needs more ports at once than that is left alone here
    together  its whole test binary, two copies at once: ports, files and names that two
              tests take from each other

on io_uring and on epoll (GIONG_DRIVER). The time is split evenly over the tests, the
weathers and the drivers, and every case runs at least once: a change with many slow tests
takes longer than --minutes, and at twice the time what has not started is left out and
named. A run is a hang after --timeout seconds, or after ten times what the test takes on
the quiet machine when that is more. The whole binary (`together`) is stopped at the same
limit, and counts as a hang of the test only when libtest says that this test was running.

A failure is a bug in the test or in the code it tests; which one is for the author to
find out. Widening a time limit until the burn-in passes is the last answer, not the first:
wait for the event, count instead of timing, or hold the port. A test that asserts
something only a machine with time to spare can give uses the witness in
giong-http/tests/support/pauses.rs.

Not the test's fault: AddrInUse for port 0 in weathers other than `ports`. The runs of tests
that connect can end more connections in a minute than there are ports, and each keeps its
port that long (TIME_WAIT). CI limits how many do: sysctl net.ipv4.tcp_max_tw_buckets=4096.

What it does not find: a failure that needs another kernel, another system or
ThreadSanitizer, and an old test that a change to the code makes flaky. The merge queue
still runs everything.

Exit status: 0 when no test that counts failed, 1 when one did, 2 when it could not run.
Linux only. Standard library only.
"""
import argparse
import ctypes
import fcntl
import json
import os
import random
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# The order they run in: what finds most first (docs/workflow/data/v3/burn-in.md).
WEATHERS = ("paused", "crowded", "ports", "together", "calm")
DRIVERS = ("io_uring", "epoll")
# Busy loops beside a crowded test on its CPU: it gets about a quarter of it.
CROWD = 3
# The other process of a paused test: runs for 5 to 200 ms are followed by a stop.
PAUSER = """
import random, sys, time
rng = random.Random(sys.argv[1])
while True:
    time.sleep(rng.uniform(0.005, 0.2))
    until = time.monotonic() + rng.uniform(0.02, 0.3)
    while time.monotonic() < until:
        pass
"""
# The network of the weather `ports`: Linux gives a socket bound to port 0 one of these.
PORTS = (40000, 40255)
# What a test says that needs more ports at once than there are: no fault of the test.
NO_PORTS = re.compile(r"Cannot assign requested address|os error 99\b|AddrNotAvailable")
# Copies of the whole test binary in the weather `together`.
COPIES = 2
# Lines of a failed run's output to print.
TAIL = 25

TEST_ATTR = re.compile(r"^\s*#\[(?:\w+::)*test(?:\(.*\))?\]")
FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)")
HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")
FAILED_TEST = re.compile(r"^test (\S+)(?: - should panic)? \.\.\. FAILED$", re.M)
SLOW_TEST = re.compile(r"^test (\S+) has been running for over \d+ seconds$", re.M)
HANG = "a hang"


def run(*cmd, **kw):
    return subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True, **kw)


# ---------------------------------------------------------------- which tests


def tests_in(source):
    """[(function, first line, last line)] of the #[test] functions of a Rust file, lines
    counted from 1, the attributes and doc comment above it included. A function ends at
    the first line that closes it at its own indentation, which rustfmt guarantees."""
    lines = source.splitlines()
    out, i = [], 0
    while i < len(lines):
        if not TEST_ATTR.match(lines[i]):
            i += 1
            continue
        start = i
        while start > 0 and lines[start - 1].lstrip().startswith(("#[", "///", "//")):
            start -= 1
        j = i + 1
        while j < len(lines) and not FN.match(lines[j]):
            j += 1
        if j == len(lines):
            break
        name = FN.match(lines[j]).group(1)
        indent = lines[j][: len(lines[j]) - len(lines[j].lstrip())]
        end = j
        if not lines[j].rstrip().endswith("}"):
            while end < len(lines) and lines[end].rstrip() != indent + "}":
                end += 1
        out.append((name, start + 1, min(end, len(lines) - 1) + 1))
        i = end + 1
    return out


def changed_lines(diff):
    """{path: set of line numbers of the new side} from `git diff --unified=0`. A hunk
    that only deletes counts as the line it follows."""
    out, path = {}, None
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else None
            continue
        m = HUNK.match(line)
        if m and path:
            first, count = int(m.group(1)), int(m.group(2) or 1)
            out.setdefault(path, set()).update(range(first, first + max(count, 1)))
    return out


def pick(source, lines, is_test_file):
    """The tests of a file that a change to `lines` calls for: (those it touches, those
    beside them). The second are all the others of a test file when the change touches a
    line outside every test (a helper), and none otherwise."""
    tests = tests_in(source)
    hit = [n for n, a, b in tests if any(a <= x <= b for x in lines)]
    text = source.splitlines()
    inside = set()
    for _, a, b in tests:
        inside.update(range(a, b + 1))
    helper = any(x not in inside and x <= len(text) and text[x - 1].strip()
                 and not text[x - 1].lstrip().startswith(("//", "use ")) for x in lines)
    return hit, [n for n, _, _ in tests if n not in hit] if is_test_file and helper else []


def targets():
    """Cargo's targets that hold tests: [(package, kind, name, root file, directory)]."""
    got = run("cargo", "metadata", "--no-deps", "--format-version", "1")
    if got.returncode:
        sys.exit(f"error: cargo metadata failed:\n{got.stderr}")
    out = []
    for p in json.loads(got.stdout)["packages"]:
        for t in p["targets"]:
            kind = t["kind"][0]
            if kind in ("lib", "proc-macro", "rlib"):
                kind = "lib"
            elif kind not in ("test", "bin"):
                continue
            src = Path(t["src_path"])
            out.append((p["name"], kind, t["name"], src, src.parent))
    return out


def owners(path, all_targets):
    """The targets a file belongs to. A test root is its own target; a file under src/ is
    the library's (and the binary's of a package without one); a module of a test
    directory belongs to the target rooted there, and shared support to every test target
    beside it that names it."""
    p = ROOT / path
    exact = [t for t in all_targets if t[3] == p]
    if exact:
        return exact
    inside = [t for t in all_targets if t[4] in p.parents]
    if not inside:
        return []
    deepest = max(len(t[4].parts) for t in inside)
    inside = [t for t in inside if len(t[4].parts) == deepest]
    libs = [t for t in inside if t[1] == "lib"]
    if libs:
        return libs
    if any(t[1] == "bin" for t in inside) or any(t[3].name == "main.rs" for t in inside):
        return inside
    # tests/support/x.rs: the roots of tests/ that say `mod x`, `mod support` or its path.
    words = [p.stem, p.parent.name] if p.stem == "mod" else [p.stem]
    named = re.compile("|".join(rf"\bmod {re.escape(w)}\b" for w in words))
    return [t for t in inside if named.search(t[3].read_text())]


NEW, EDITED, BESIDE = 0, 1, 2


def from_diff(base):
    """{(package, kind, target, function): NEW | EDITED | BESIDE}, in that order."""
    fork = run("git", "merge-base", base, "HEAD").stdout.strip()
    if not fork:
        sys.exit(f"error: no common commit with {base}; run 'git fetch origin main' or pass --base")
    diff = run("git", "diff", "--unified=0", "--no-color", "--no-ext-diff", fork, "--", "*.rs").stdout
    for new in run("git", "ls-files", "--others", "--exclude-standard", "--", "*.rs").stdout.split():
        n = len((ROOT / new).read_text().splitlines())
        diff += f"\n+++ b/{new}\n@@ -0,0 +1,{n} @@\n"
    known, found = targets(), {}
    for path, lines in changed_lines(diff).items():
        file = ROOT / path
        if not file.exists():
            continue
        source = file.read_text()
        own = owners(path, known)
        test_file = any(t[1] == "test" for t in own)
        touched, others = pick(source, lines, test_file)
        before = {n for n, _, _ in tests_in(run("git", "show", f"{fork}:{path}").stdout)}
        for t in own:
            if test_file and not tests_in(source):
                # A helper module: every test of the targets that use it.
                others = [n for n, _, _ in tests_in(t[3].read_text())]
            for n, kind in [(n, EDITED if n in before else NEW) for n in touched] + [(n, BESIDE) for n in others]:
                key = (t[0], t[1], t[2], n)
                found[key] = min(found.get(key, BESIDE), kind)
    return dict(sorted(found.items(), key=lambda kv: kv[1]))


def counts(kind, weather):
    """Whether a failure of a test in a weather fails the burn-in. In `ports` that of an old
    test does not, even when the change edits it: some of the harnesses it may stand on
    close a port and bind it again, which goes wrong there every time and on a real
    machine once in months."""
    return kind == NEW or kind == EDITED and weather != "ports"


# ---------------------------------------------------------------- build


def build(wanted, release):
    """{(package, kind, target): (executable, package directory)}"""
    out = {}
    by_package = {}
    for package, kind, target, _ in wanted:
        by_package.setdefault(package, set()).add((kind, target))
    for package, ts in sorted(by_package.items()):
        cmd = ["cargo", "test", "--no-run", "--all-features", "--message-format=json-render-diagnostics",
               "-p", package]
        if release:
            cmd.append("--release")
        for kind, target in sorted(ts):
            cmd += ["--lib"] if kind == "lib" else [f"--{kind}", target]
        print("== " + " ".join(cmd), flush=True)
        got = subprocess.run(cmd, cwd=ROOT, text=True, stdout=subprocess.PIPE)
        if got.returncode:
            sys.exit(2)
        for line in got.stdout.splitlines():
            m = json.loads(line)
            if m.get("reason") != "compiler-artifact" or not m.get("executable") or not m["profile"]["test"]:
                continue
            kind = m["target"]["kind"][0]
            kind = kind if kind in ("test", "bin") else "lib"
            if (kind, m["target"]["name"]) in ts:
                out[package, kind, m["target"]["name"]] = (
                    m["executable"], os.path.dirname(m["manifest_path"]))
    return out


# ---------------------------------------------------------------- run


def own_network():
    """Moves this process into a network of its own with few ports. Raises OSError where
    that is not allowed (Ubuntu needs kernel.apparmor_restrict_unprivileged_userns=0)."""
    libc = ctypes.CDLL(None, use_errno=True)
    uid, gid = os.getuid(), os.getgid()
    newuser, newnet = 0x10000000, 0x40000000
    if libc.unshare(newnet if uid == 0 else newuser | newnet):
        raise OSError(ctypes.get_errno(), "unshare")
    if uid:
        # The same user inside: PostgreSQL refuses to run as root.
        Path("/proc/self/setgroups").write_text("deny")
        Path("/proc/self/uid_map").write_text(f"{uid} {uid} 1")
        Path("/proc/self/gid_map").write_text(f"{gid} {gid} 1")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        # SIOCSIFFLAGS, IFF_UP | IFF_RUNNING: the loopback interface starts down.
        fcntl.ioctl(s, 0x8914, struct.pack("16sH14x", b"lo", 0x41))
    Path("/proc/sys/net/ipv4/ip_local_port_range").write_text("%d %d" % PORTS)


def squat():
    """Holds a quarter of the ports, each for a few milliseconds, until it is killed."""
    held = []
    while True:
        s = socket.socket()
        try:
            s.bind(("127.0.0.1", random.randint(*PORTS)))
            s.listen()
            held.append(s)
        except OSError:
            s.close()
        if len(held) > (PORTS[1] - PORTS[0]) // 4:
            held.pop(random.randrange(len(held))).close()
            time.sleep(0.0001)


def in_few_ports(cmd):
    """What `burn-in.py --in-few-ports CMD...` does: runs it in such a network."""
    own_network()
    other = os.fork()
    if other == 0:
        squat()
    code = 1
    try:
        time.sleep(0.05)
        code = subprocess.call(cmd)
    finally:
        os.kill(other, signal.SIGKILL)
    return code if code >= 0 else 128 - code


def no_ports():
    """Why the weather `ports` cannot run on this machine, or None when it can."""
    probe = run(sys.executable, os.path.abspath(__file__), "--in-few-ports", "true")
    return (probe.stderr.strip().splitlines() or ["?"])[-1] if probe.returncode else None


class Slot:
    """One CPU's worth of the machine: runs one test process at a time in one weather."""

    def __init__(self, cpu, seed):
        self.cpu = cpu
        self.rng = random.Random(seed)

    def once(self, exe, cwd, args, weather, driver, timeout):
        """(passed, output, seconds) of one run."""
        env = dict(os.environ, GIONG_DRIVER=driver, RUST_BACKTRACE="0")
        crowd = []
        affinity = None
        beside = {"crowded": [["while True: pass"]] * CROWD,
                  "paused": [[PAUSER, str(self.rng.random())]]}.get(weather, [])
        if beside:
            affinity = {self.cpu}
            crowd = [subprocess.Popen([sys.executable, "-c", *args],
                                      preexec_fn=lambda: os.sched_setaffinity(0, affinity))
                     for args in beside]

        def prepare():
            # A group of its own to end it by, and not a session: Linux gives every session
            # its own share of a CPU, whatever the priorities inside it.
            os.setpgid(0, 0)
            if affinity:
                os.sched_setaffinity(0, affinity)
            if weather == "paused":
                os.sched_setscheduler(0, os.SCHED_IDLE, os.sched_param(0))

        cmd = [exe, *args]
        if weather == "ports":
            cmd = [sys.executable, os.path.abspath(__file__), "--in-few-ports", *cmd]
        copies = COPIES if weather == "together" else 1
        began = time.monotonic()
        procs = []
        try:
            for _ in range(copies):
                out = tempfile.TemporaryFile()
                procs.append((subprocess.Popen(
                    cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=out,
                    preexec_fn=prepare), out))
            passed, text = True, ""
            for proc, out in procs:
                hung = False
                try:
                    proc.wait(max(0.01, began + timeout - time.monotonic()))
                except subprocess.TimeoutExpired:
                    hung = True
                    self.kill(proc)
                out.seek(0)
                said = out.read().decode("utf-8", "replace")
                if hung:
                    said += f"\nstill running after {timeout:.0f} s: {HANG}\n"
                if hung or proc.returncode != 0:
                    passed = False
                    text += said
            return passed, text, time.monotonic() - began
        finally:
            for proc, out in procs:
                self.kill(proc)
                out.close()
            for c in crowd:
                c.kill()
                c.wait()

    @staticmethod
    def kill(proc):
        # The group too: a test that failed may leave children behind.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()


class Tally:
    def __init__(self):
        self.runs = 0
        self.failures = 0
        self.first = None

    def add(self, ok, text):
        self.runs += 1
        if not ok:
            self.failures += 1
            self.first = text


def burn(jobs, minutes, timeout, seed, slots, weathers=WEATHERS):
    """jobs: [(label, exe, cwd, full name of the test)]. Returns {(label, weather, driver): Tally}."""
    cpus = sorted(os.sched_getaffinity(0))[:slots]
    quiet = Slot(cpus[0], seed)
    cases = [(j, w, d) for w in weathers for j in jobs for d in DRIVERS]
    tallies = {(j[0], w, d): Tally() for j, w, d in cases}
    limits = {}
    for label, exe, cwd, name in jobs:
        ok, text, took = quiet.once(exe, cwd, [name, "--exact", "--test-threads=1"], "calm", DRIVERS[0], timeout)
        if "calm" in weathers:
            tallies[label, "calm", DRIVERS[0]].add(ok, text)
        limits[label] = max(timeout, 10 * took) if ok else timeout
    lock = threading.Lock()
    share = minutes * 60 * slots / len(cases)
    queue = list(cases)
    end = time.monotonic() + 2 * minutes * 60

    def work(slot):
        while True:
            with lock:
                if not queue or time.monotonic() > end:
                    return
                (label, exe, cwd, name), weather, driver = queue.pop(0)
            tally = tallies[label, weather, driver]
            # The first run whatever the share, then as many as fit in it. One failure
            # is enough: the time goes to the cases that have not failed yet.
            until = time.monotonic() + share
            while tally.runs == 0 or (time.monotonic() < until and not tally.failures):
                args = [] if weather == "together" else [name, "--exact", "--test-threads=1"]
                ok, text, _ = slot.once(exe, cwd, args, weather, driver, limits[label])
                if weather == "together" and not ok:
                    # Another test of the binary failing is that test's business.
                    ok = name not in FAILED_TEST.findall(text) + (
                        SLOW_TEST.findall(text) if HANG in text else [])
                if weather == "ports" and not ok and NO_PORTS.search(text):
                    ok = True
                tally.add(ok, text)

    threads = [threading.Thread(target=work, args=(Slot(cpu, f"{seed}-{cpu}"),))
               for cpu in cpus]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return tallies


def main():
    if sys.argv[1:2] == ["--in-few-ports"]:
        return in_few_ports(sys.argv[2:])
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--base", default="origin/main")
    ap.add_argument("--test", action="append", default=[], metavar="PACKAGE:TARGET:FUNCTION")
    ap.add_argument("--plan", action="store_true")
    ap.add_argument("--minutes", type=float, default=6)
    ap.add_argument("--timeout", type=float, default=120)
    ap.add_argument("--max-tests", type=int, default=40)
    ap.add_argument("--release", action="store_true")
    ap.add_argument("--seed", default=str(int(time.time())))
    ap.add_argument("--weather", action="append", choices=WEATHERS)
    ap.add_argument("--json")
    args = ap.parse_args()
    if not sys.platform.startswith("linux"):
        print("burn-in: Linux only, nothing run")
        return 0

    if args.test:
        known = targets()
        wanted = {}
        for spec in args.test:
            package, target, name = spec.split(":", 2)
            hits = [t for t in known if t[0] == package
                    and (t[1] == "lib" if target == "lib" else t[1] != "lib" and t[2] == target)]
            if not hits:
                sys.exit(f"error: no test target {target} in {package}")
            wanted[hits[0][0], hits[0][1], hits[0][2], name] = NEW
    else:
        wanted = from_diff(args.base)
    if not wanted:
        print("burn-in: the change adds or edits no test")
        return 0
    left_out = list(wanted)[args.max_tests:]
    wanted = dict(list(wanted.items())[: args.max_tests])
    print(f"burn-in: {len(wanted)} test(s)")
    for (package, kind, target, name), change in wanted.items():
        print(f"   {package} {target if kind != 'lib' else 'lib'} {name}"
              + ("", "   (edited)", "   (only a helper it uses changed)")[change])
    if left_out:
        print(f"   not run, past --max-tests {args.max_tests}: " + ", ".join(w[3] for w in left_out))
    if args.plan:
        return 0

    built = build(wanted, args.release)
    jobs, changes = [], {}
    for (package, kind, target, name), change in wanted.items():
        if (package, kind, target) not in built:
            sys.exit(f"error: cargo built no test binary for {package} {target}")
        exe, cwd = built[package, kind, target]
        listed = subprocess.run([exe, "--list", "--format=terse"], cwd=cwd, text=True, capture_output=True).stdout
        full = [line[: -len(": test")] for line in listed.splitlines() if line.endswith(": test")]
        full = [f for f in full if f == name or f.endswith("::" + name)]
        if not full:
            print(f"   {name}: not in this build (a cfg leaves it out), not run")
        for f in full:
            jobs.append((f"{package} {target} {f}", exe, cwd, f))
            changes[jobs[-1][0]] = change
    if not jobs:
        return 0

    weathers = [w for w in WEATHERS if w in (args.weather or WEATHERS)]
    if "ports" in weathers:
        why = no_ports()
        if why:
            print(f"   not run: the weather `ports`, since this machine allows no network namespace ({why})")
            weathers.remove("ports")
            if not weathers:
                return 2

    slots = max(1, len(os.sched_getaffinity(0)) - 1)
    print(f"== {args.minutes:g} minutes on {slots} CPUs, seed {args.seed}", flush=True)
    tallies = burn(jobs, args.minutes, args.timeout, args.seed, slots, weathers)

    bad = {k: t for k, t in tallies.items() if t.failures}
    print(f"\n{'test':60} " + " ".join(f"{w:>13}" for w in weathers) + "   (runs on io_uring/epoll)")
    for label, *_ in jobs:
        cells = []
        for w in weathers:
            cells.append("/".join(("FAIL@" if tallies[label, w, d].failures else "")
                                  + str(tallies[label, w, d].runs or "-") for d in DRIVERS))
        print(f"{label[-60:]:60} " + " ".join(f"{c:>13}" for c in cells))
    late = sum(not t.runs for t in tallies.values())
    if late:
        print(f"\n{late} of {len(tallies)} cases (\"-\") had not started after {2 * args.minutes:g} minutes: "
              "run the slow tests by themselves with --test")
    for (label, weather, driver), t in bad.items():
        print(f"\n!! {label}: failed on run {t.runs}, {weather}, {driver}"
              + ("" if counts(changes[label], weather) else " (does not count: the test is older than the change)"))
        print("\n".join("   " + x for x in t.first.strip().splitlines()[-TAIL:]))
    if args.json:
        Path(args.json).write_text(json.dumps({
            "seed": args.seed, "minutes": args.minutes, "slots": slots,
            "cases": [{"test": k[0], "weather": k[1], "driver": k[2], "runs": t.runs,
                       "failed": bool(t.failures), "counts": counts(changes[k[0]], k[1]), "output": (t.first or "")[-4000:]}
                      for k, t in tallies.items()]}, indent=1) + "\n")
    names = sorted({k[0] for k in bad})
    print(f"\nburn-in: {len(jobs) - len(names)} of {len(jobs)} tests held"
          + (f"; failed: {', '.join(names)}" if names else ""))
    return 1 if any(counts(changes[label], weather) for label, weather, _ in bad) else 0


if __name__ == "__main__":
    sys.exit(main())
