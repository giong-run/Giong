#!/usr/bin/env python3
"""Ends a long CI step before its job's time limit does, and says what hung.

    scripts/ci-watch.py --job-minutes N [--margin SECONDS] [--hung SECONDS] -- CMD...

A job that GitHub cancels at `timeout-minutes` can lose its whole log: on
2026-12-13 two merge-queue jobs (issue #911) were cancelled at their limit,
the runner could not end the running step, and five minutes later the job was
given up with nothing uploaded, so nobody could tell which test or command
was stuck. A step that fails by itself keeps its log.

N is the job's `timeout-minutes` (scripts/test_ci_watch.py checks that the
two agree), and the job's first step records when the job began
(`GIONG_JOB_STARTED`, seconds since the epoch). This runs CMD in a session of
its own and passes its output and its exit status through. If CMD is still
running MARGIN seconds (default 180) before the limit, it prints

  - every process started since the step began, as a tree, with its state
    and age: a test binary that has run for 20 minutes is a hang, one that
    has run for 20 seconds is a slow runner;
  - for the processes that are not plain tools, each thread's name (a test's
    thread carries the test's name), state, system call and, where the job
    may read it, kernel stack: a thread in state D is stuck in the kernel,
    which no signal ends;
  - the end of the kernel log, the containers and the memory left;

then kills the session, names what survived SIGKILL, and exits with 124. It
never waits for a process it cannot kill and never leaves the step's output
pipe to one: CMD writes into a pipe of this script's.

A test that hangs does not wait for the limit. libtest says once that a test "has been
running for over 60 seconds"; when after that nothing is printed for HUNG seconds (default
900) while its binary runs, the step ends there, with the same report, and each test that
hung is named on a line of its own, `ci-watch: hung test: NAME`, which scripts/ci-gate.py
reads. On 2026-12-25 one such test held the merge queue for 41 minutes, with the other 96
jobs done. In the 456 logs of six good queue runs the longest such silence was 389 s, a
test of giong-flate under ThreadSanitizer. Silence alone says nothing: a build is silent
for up to 29 minutes.

Without `GIONG_JOB_STARTED` (a developer's machine) it runs CMD in its place
and changes nothing.
"""

import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import threading
import time

MARGIN = 180
HUNG = 900
# libtest's one line about a slow test. Under --quiet it follows the dots.
SLOW_TEST = re.compile(rb"test (\S+)(?: - should panic)? has been running for over \d+ seconds")
# What scripts/side-by-side.py says every minute while a binary runs: no sign of life.
HEARTBEAT = b"side-by-side: still running: "
# Programs whose threads say nothing about a hang: the tree names them.
TOOLS = {
    "bash", "sh", "dash", "busybox", "cargo", "rustc", "rustdoc", "python3", "python",
    "sleep", "timeout", "sudo", "ps", "tee", "cat", "env", "setsid", "git", "make",
    "docker", "dockerd", "containerd", "containerd-shim", "containerd-shim-runc-v2",
    "runc", "docker-proxy", "gdb",
}
# Thread dumps are for a few processes, the stuck ones first.
MAX_PROCESSES = 8
MAX_NAMES = 12
SYSCALLS = {
    "x86_64": {
        0: "read", 1: "write", 7: "poll", 23: "select", 35: "nanosleep", 42: "connect",
        43: "accept", 45: "recvfrom", 47: "recvmsg", 61: "wait4", 202: "futex",
        230: "clock_nanosleep", 232: "epoll_wait", 247: "waitid", 270: "pselect6",
        271: "ppoll", 281: "epoll_pwait", 288: "accept4", 426: "io_uring_enter",
        441: "epoll_pwait2", 449: "futex_waitv",
    },
    "aarch64": {
        22: "epoll_pwait", 63: "read", 64: "write", 72: "pselect6", 73: "ppoll",
        95: "waitid", 98: "futex", 101: "nanosleep", 115: "clock_nanosleep",
        202: "accept", 203: "connect", 207: "recvfrom", 212: "recvmsg", 242: "accept4",
        260: "wait4", 426: "io_uring_enter", 441: "epoll_pwait2", 449: "futex_waitv",
    },
}


def say(line=""):
    sys.stdout.write(line + "\n")
    sys.stdout.flush()


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read().decode("utf-8", "replace").strip()
    except OSError:
        return None


def run(argv, seconds):
    """A helper's output, or why there is none. Never longer than `seconds`."""
    try:
        done = subprocess.run(
            argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, timeout=seconds, check=False,
        )
        return done.stdout.decode("utf-8", "replace").rstrip()
    except subprocess.TimeoutExpired:
        return f"(`{' '.join(argv)}` did not answer within {seconds} s)"
    except OSError as e:
        return f"(`{' '.join(argv)}`: {e})"


def processes():
    """Every process: pid -> (ppid, sid, state, age in seconds, command line)."""
    out = run(["ps", "-eo", "pid=,ppid=,sid=,stat=,etimes=,args="], 10)
    table = {}
    for line in out.splitlines():
        parts = line.split(None, 5)
        if len(parts) < 5 or not parts[0].isdigit():
            continue
        pid, ppid, sid, state, age = parts[:5]
        try:
            table[int(pid)] = (int(ppid), int(sid), state, int(age), parts[5] if len(parts) > 5 else "")
        except ValueError:
            continue
    return table


def started_since(table, session, elapsed):
    """The step's processes: its session, and whatever else began after it
    did (a container's processes belong to the Docker daemon, a server a test
    started may have left the session)."""
    # Not this script, the shells above it, its helpers (`ps`) or the
    # kernel's threads.
    me = os.getpid()
    above = set()
    pid = me
    while pid in table and pid not in above:
        above.add(pid)
        pid = table[pid][0]
    mine = set()
    for pid, (ppid, sid, _, age, _) in table.items():
        if pid in above or (ppid == me and pid != session) or 2 in (pid, ppid):
            continue
        if sid == session or age <= elapsed:
            mine.add(pid)
    return mine


def tree(table, pids):
    lines = ["     PID  STATE     AGE  COMMAND"]
    children = {}
    for pid in sorted(pids):
        parent = table[pid][0]
        children.setdefault(parent if parent in pids else None, []).append(pid)

    def walk(pid, depth):
        _, _, state, age, args = table[pid]
        if len(args) > 150:
            args = args[:147] + "..."
        lines.append(f"{pid:8}  {state:<5} {age:6}s  {'  ' * depth}{args}")
        for child in children.get(pid, []):
            walk(child, depth + 1)

    for root in children.get(None, []):
        walk(root, 0)
    return "\n".join(lines)


def program(pid):
    exe = read(f"/proc/{pid}/comm") or ""
    try:
        exe = os.path.basename(os.readlink(f"/proc/{pid}/exe"))
    except OSError:
        pass
    return exe


def thread_letters(pid):
    """The state letter of each thread, from files anyone may read (asking
    for another process's system call here would put a refused ptrace access
    in the kernel log this script prints)."""
    letters = []
    try:
        tids = os.listdir(f"/proc/{pid}/task")
    except OSError:
        return letters
    for tid in tids:
        stat = read(f"/proc/{pid}/task/{tid}/stat") or ""
        letters.extend(stat.rpartition(")")[2].split()[:1])
    return letters


def thread_states(pid):
    """One entry per thread: (name, state, system call, kernel stack)."""
    threads = []
    try:
        tids = sorted(int(t) for t in os.listdir(f"/proc/{pid}/task"))
    except OSError:
        return threads
    names = SYSCALLS.get(platform.machine(), {})
    for tid in tids:
        base = f"/proc/{pid}/task/{tid}"
        stat = read(f"{base}/stat") or ""
        state = stat.rpartition(")")[2].split()[:1]
        call = (read(f"{base}/syscall") or "").split()[:1]
        if call and call[0].lstrip("-").isdigit():
            number = int(call[0])
            call = "not in a system call" if number < 0 else names.get(number, f"system call {number}")
        else:
            # "running", or nothing when the job may not read it.
            call = call[0] if call else "?"
        stack = read(f"{base}/stack")
        if stack:
            # Without the addresses, so that equal stacks group.
            stack = "\n".join(line.split("] ", 1)[-1] for line in stack.splitlines())
        threads.append((read(f"{base}/comm") or "?", state[0] if state else "?", call, stack or ""))
    return threads


def dump_threads(pids):
    """What each thread of `pids` is doing, equal ones together."""
    for pid in pids:
        say(f"-- threads of {pid} ({program(pid)})")
        groups = {}
        for name, state, call, stack in thread_states(pid):
            groups.setdefault((state, call, stack), []).append(name)
        if not groups:
            say("   (gone, or not readable)")
        for (state, call, stack), names in groups.items():
            shown = ", ".join(names[:MAX_NAMES])
            if len(names) > MAX_NAMES:
                shown += f", and {len(names) - MAX_NAMES} more"
            say(f"   {len(names)} in state {state}, {call}: {shown}")
            for line in stack.splitlines()[:16]:
                say(f"        {line}")


def sudo():
    """`sudo -n` where it works without a password (the hosted runners)."""
    if os.geteuid() == 0 or not shutil.which("sudo"):
        return []
    try:
        ok = subprocess.run(
            ["sudo", "-n", "true"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, timeout=10, check=False,
        ).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        ok = False
    return ["sudo", "-n"] if ok else []


def kernel_log(root, elapsed):
    """The kernel's messages of the last `elapsed` seconds, the last 60 at
    most: a task "blocked for more than 120 seconds", an OOM kill."""
    out = run(root + ["dmesg"], 10)
    since = float((read("/proc/uptime") or "0").split()[0]) - elapsed
    lines = []
    for line in out.splitlines():
        stamp = line[1:line.find("]")].strip() if line.startswith("[") else ""
        try:
            recent = float(stamp) >= since
        except ValueError:
            # A line without a time (dmesg's own error, a continuation).
            recent = bool(lines) or not stamp
        if recent:
            lines.append(line)
    return "\n".join(lines[-60:]) or "(nothing)"


def candidates(table, pids):
    """The processes worth a thread dump: stuck in the kernel first, then the
    oldest that are not plain tools."""
    found = []
    for pid in pids:
        _, _, state, age, _ = table[pid]
        stuck = state.startswith("D") or "D" in thread_letters(pid)
        name = program(pid)
        if stuck or (name and name not in TOOLS):
            found.append((not stuck, -age, pid))
    return [pid for _, _, pid in sorted(found)[:MAX_PROCESSES]]


class Progress:
    """Reads the step's output for tests that hang."""

    def __init__(self, now=time.monotonic):
        self.now = now
        self.last = now()
        self.slow = []  # announced as slow, by a test binary that has not ended
        self.rest = b""  # a line that has not ended

    def feed(self, data):
        lines = (self.rest + data).split(b"\n")
        self.rest = lines.pop()[-4096:]
        # A dot comes without the end of its line.
        alive = self.rest and not HEARTBEAT.startswith(self.rest[:len(HEARTBEAT)])
        for line in lines:
            m = SLOW_TEST.search(line)
            name = m.group(1).decode("utf-8", "replace") if m else None
            if line.startswith(HEARTBEAT) or name in self.slow:
                continue
            if name:
                self.slow.append(name)
            elif line.startswith(b"test result:"):
                self.slow.clear()
            alive = True
        if alive:
            self.last = self.now()

    def silent(self):
        """For how many seconds nothing came while a slow test runs; 0 without one."""
        return self.now() - self.last if self.slow else 0

    def hung(self, pids):
        """The announced tests that still run: under --quiet nothing says that one ended.
        libtest gives a test's thread its name, of which Linux keeps 15 characters."""
        threads = set()
        for pid in pids:
            try:
                for task in os.listdir(f"/proc/{pid}/task"):
                    threads.add(read(f"/proc/{pid}/task/{task}/comm"))
            except OSError:
                pass
        return [name for name in self.slow if name[:15] in threads] or list(self.slow)


def report(session, elapsed, why, command):
    say()
    say("=" * 78)
    say(f"ci-watch: `{command}` is still running after {elapsed // 60} min {elapsed % 60} s, {why}.")
    say("ci-watch: ending it here, so that this log is kept. What was running:")
    say("=" * 78)
    table = processes()
    pids = started_since(table, session, elapsed)
    say(tree(table, pids))
    say()
    root = sudo()
    chosen = candidates(table, pids)
    if chosen:
        # As root where possible: the kernel stack and another user's system
        # call are root's to read.
        here = os.path.abspath(__file__)
        out = run(root + [sys.executable, here, "--threads"] + [str(p) for p in chosen], 30)
        say(out)
        say()
    gdb = shutil.which("gdb")
    for pid in chosen[:2] if gdb else []:
        say(f"-- gdb, {pid} ({program(pid)})")
        say(run(root + [gdb, "-p", str(pid), "-batch", "-ex", "thread apply all bt 16"], 25))
        say()
    say("-- kernel log since the step began")
    say(kernel_log(root, elapsed))
    say()
    if shutil.which("docker"):
        say("-- containers")
        say(run(["docker", "ps", "-a", "--format", "{{.Names}}\t{{.Status}}\t{{.Image}}\t{{.Command}}"], 10))
        say()
    say("-- memory and load")
    say(run(["free", "-m"], 5))
    say(read("/proc/loadavg") or "")
    say()


def end_session(session):
    """Kills the step's session and returns what would not die."""
    def members():
        return [pid for pid, row in processes().items() if row[1] == session and not row[2].startswith("Z")]

    root = None
    for sig, patience in ((signal.SIGTERM, 3), (signal.SIGKILL, 10)):
        denied = []
        for pid in members():
            try:
                os.kill(pid, sig)
            except PermissionError:
                denied.append(str(pid))
            except OSError:
                pass
        if denied and sig == signal.SIGKILL:
            # Another user's (a command run through sudo): as root.
            root = sudo() if root is None else root
            if root:
                run(root + ["kill", "-KILL"] + denied, 10)
        until = time.monotonic() + patience
        while time.monotonic() < until and members():
            time.sleep(0.2)
    return members()


def watch(command, deadline, hung_after):
    began = time.monotonic()
    progress = Progress()
    child = subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True,
    )
    session = child.pid

    def copy():
        # Unbuffered both ways: a line is in the job's log when it is written.
        out = sys.stdout.buffer
        while True:
            data = os.read(child.stdout.fileno(), 65536)
            if not data:
                return
            out.write(data)
            out.flush()
            progress.feed(data)

    copier = threading.Thread(target=copy, daemon=True)
    copier.start()

    def cancelled(number, _frame):
        # The runner cancels the step: take the session along.
        end_session(session)
        os._exit(128 + number)

    signal.signal(signal.SIGTERM, cancelled)
    signal.signal(signal.SIGINT, cancelled)

    while True:
        try:
            status = child.wait(timeout=min(5.0, max(0.1, deadline - time.time())))
        except subprocess.TimeoutExpired:
            status = None
        if status is not None:
            # A process CMD left behind may hold the pipe: its output until
            # now is ours, the rest is not waited for.
            copier.join(5)
            sys.stdout.flush()
            os._exit(status if status >= 0 else 128 - status)
        silent = progress.silent()
        if time.time() >= deadline or silent >= hung_after:
            break

    elapsed = int(time.monotonic() - began)
    left = int(deadline - time.time()) + MARGIN
    hung = progress.hung(started_since(processes(), session, elapsed))
    if silent >= hung_after:
        why = f"{int(silent)} s after its last output, with a test that does not end"
    else:
        why = f"{left} s before the job's time limit"
    name = " ".join(" ".join(command).split())
    if len(name) > 200:
        name = name[:197] + "..."
    report(session, elapsed, why, name)
    alive = end_session(session)
    if alive:
        say("ci-watch: these did not end at SIGKILL (stuck in the kernel, or not this user's):")
        table = processes()
        say(tree(table, [pid for pid in alive if pid in table]))
        here = os.path.abspath(__file__)
        say(run(sudo() + [sys.executable, here, "--threads"] + [str(p) for p in alive[:MAX_PROCESSES]], 30))
    else:
        say("ci-watch: every process of the step ended when killed.")
    copier.join(2)
    for test in hung:
        say(f"ci-watch: hung test: {test}")
    if os.environ.get("GITHUB_ACTIONS"):
        say(f"::error title=step ended before the job's time limit::`{name}` was still running "
            f"after {elapsed // 60} min{', hung in ' + ', '.join(hung) if hung else ''}; what was running is at the end of this step's log.")
    sys.stdout.flush()
    os._exit(124)


def main(argv):
    if len(argv) >= 2 and argv[1] == "--threads":
        dump_threads([int(pid) for pid in argv[2:]])
        return 0
    minutes = None
    margin = MARGIN
    hung = HUNG
    args = argv[1:]
    while len(args) >= 2 and args[0] in ("--job-minutes", "--margin", "--hung"):
        if args[0] == "--job-minutes":
            minutes = int(args[1])
        elif args[0] == "--hung":
            hung = int(args[1])
        else:
            margin = int(args[1])
        args = args[2:]
    if args[:1] == ["--"]:
        args = args[1:]
    if not args or minutes is None:
        sys.stderr.write(__doc__)
        return 2
    started = os.environ.get("GIONG_JOB_STARTED", "")
    if not started:
        os.execvp(args[0], args)
    globals()["MARGIN"] = margin
    watch(args, int(started) + 60 * minutes - margin, hung)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
