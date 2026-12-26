#!/usr/bin/env python3
"""One round of `cargo test` with several test binaries running at once.

    scripts/side-by-side.py --jobs 4 -- --release --quiet --workspace --all-features --tests

Everything after `--` goes to `cargo test` as it is; it has to leave the doc tests out
(`--tests`), which rustdoc runs side by side already.

`cargo test` runs the test binaries one after another, and most of a test's time is spent
waiting for a timer: a round of giong's 190 binaries took 368 s and used 11% of four CPUs
(2026-12-25, docs/WORKFLOW.md). Here cargo builds and lists them as always, with this
script as its runner (`target.<triple>.runner`), which only notes the command, the
directory and the environment cargo gives each binary. Then they run as cargo would have
run them, `--jobs` at a time, the ones that took longest in the last round first.

What a reader of the log relies on (scripts/ci-gate.py is one):

  - What a binary prints appears in one piece, under its name, when it ends.
  - After a failure no further binary starts, as with `cargo test`; those that run already
    end first. The last lines name every binary that failed, and the exit status is 101.
  - A binary still running after a minute is named then and every minute after it, with what
    libtest says of its slow tests, by which scripts/ci-watch.py ends a round that hangs. When the
    round is stopped from outside (SIGTERM, as scripts/ci-watch.py does before the job's
    time limit), the binaries that were running are named, with what they had printed.

Standard library only.
"""
import argparse
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# After how many seconds a binary that still runs is named, and how often again.
SLOW = float(os.environ.get("SIDE_BY_SIDE_SLOW", 60))
SLOW_TEST = re.compile(r"test \S+(?: - should panic)? has been running for over \d+ seconds")


def record(path, argv):
    """What cargo calls in place of each test binary."""
    with open(path, "a") as f:
        f.write(json.dumps({"argv": argv, "cwd": os.getcwd(), "env": dict(os.environ)}) + "\n")


def host():
    out = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, check=True).stdout
    return re.search(r"^host: (.+)$", out, re.M).group(1)


def commands(cargo_args):
    """The commands `cargo test` would run, in its order; exits as cargo does if it fails."""
    with tempfile.TemporaryDirectory() as tmp:
        noted = os.path.join(tmp, "commands")
        # On the command line, not in the environment: some tests start cargo themselves.
        runner = json.dumps([sys.executable, os.path.abspath(__file__), "--record", noted])
        done = subprocess.run(
            ["cargo", "test", "--config", f"target.{host()}.runner={runner}", *cargo_args])
        if done.returncode:
            sys.exit(done.returncode)
        if not os.path.exists(noted):
            sys.exit("side-by-side: cargo ran no test binary")
        with open(noted) as f:
            return [json.loads(line) for line in f]


def name_of(command):
    """`giong-http/acme`: the package's directory and the target, without cargo's hash."""
    target = re.sub(r"-[0-9a-f]{16}(\.exe)?$", "", os.path.basename(command["argv"][0]))
    return f"{os.path.basename(command['cwd'])}/{target}"


class Round:
    def __init__(self, todo, jobs, out=sys.stdout):
        self.todo = list(todo)
        self.jobs = jobs
        self.out = out
        # Reentrant: the handler of SIGTERM runs on the main thread, which may hold it.
        self.lock = threading.RLock()
        self.running = {}  # process -> (name, start, file with its output)
        self.failed = []
        self.ended = 0
        self.times = {}  # by name, which a package's library and program can share

    def say(self, text):
        with self.lock:
            self.out.write(text if text.endswith("\n") else text + "\n")
            self.out.flush()

    @staticmethod
    def printed(file):
        # Not by seeking: a binary that still runs writes at the same offset.
        return os.pread(file.fileno(), os.fstat(file.fileno()).st_size, 0).decode("utf-8", "replace")

    def work(self):
        while True:
            with self.lock:
                if self.failed or not self.todo:
                    return
                command = self.todo.pop(0)
                name = name_of(command)
                file = tempfile.TemporaryFile()
                start = time.monotonic()
                try:
                    process = subprocess.Popen(
                        command["argv"], cwd=command["cwd"], env=command["env"],
                        stdin=subprocess.DEVNULL, stdout=file, stderr=subprocess.STDOUT)
                except OSError as e:
                    self.failed.append(f"{name} (did not start: {e})")
                    return
                self.running[process] = (name, start, file)
            status = process.wait()
            took = time.monotonic() - start
            with self.lock:
                del self.running[process]
                self.ended += 1
                self.times[name] = took
                self.say(f"     Running {name} ({took:.1f} s)\n{self.printed(file)}")
                if status:
                    how = f"signal {-status}" if status < 0 else f"exit status {status}"
                    self.failed.append(f"{name} ({how})")
            file.close()

    def stopped(self, *_):
        """SIGTERM: names what runs and shows what it printed so far."""
        with self.lock:
            for process, (name, start, file) in self.running.items():
                self.say(f"side-by-side: stopped while {name} was running "
                         f"({time.monotonic() - start:.0f} s, process {process.pid}). "
                         f"It had printed:\n{self.printed(file)}")
                process.kill()
        os._exit(128 + signal.SIGTERM)

    def run(self):
        threads = [threading.Thread(target=self.work, daemon=True) for _ in range(self.jobs)]
        for t in threads:
            t.start()
        told = time.monotonic()
        while any(t.is_alive() for t in threads):
            for t in threads:
                t.join(0.05)
            now = time.monotonic()
            if now - told >= SLOW:
                told = now
                with self.lock:
                    slow = [(f"{n} ({now - s:.0f} s)", SLOW_TEST.findall(self.printed(f)))
                            for n, s, f in self.running.values() if now - s >= SLOW]
                if slow:
                    self.say("\n".join(["side-by-side: still running: " + ", ".join(n for n, _ in slow),
                                        *(line for _, tests in slow for line in tests)]))
        if self.failed:
            self.say("error: test failed: " + ", ".join(self.failed))
            if self.todo:
                self.say(f"side-by-side: {len(self.todo)} more binaries were not started")
            return 101
        return 0


def main():
    if sys.argv[1:2] == ["--record"]:
        record(sys.argv[2], sys.argv[3:])
        return 0
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--jobs", type=int, required=True, help="how many binaries at once")
    parser.add_argument("cargo", nargs="+", help="after --: the arguments of `cargo test`")
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs is at least 1")

    todo = commands(args.cargo)
    # How long each took the last time, so that the longest do not start last.
    kept = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "side-by-side.json"
    try:
        times = json.loads(kept.read_text())
    except (OSError, ValueError):
        times = {}
    todo.sort(key=lambda c: -times.get(name_of(c), 0))

    total = len(todo)
    this = Round(todo, args.jobs)
    signal.signal(signal.SIGTERM, this.stopped)
    start = time.monotonic()
    status = this.run()
    this.say(f"side-by-side: {this.ended} of {total} test binaries, "
             f"{args.jobs} at once, {time.monotonic() - start:.0f} s")
    try:
        kept.write_text(json.dumps({**times, **this.times}))
    except OSError as e:
        this.say(f"side-by-side: the times are not kept for the next round: {e}")
    return status


if __name__ == "__main__":
    sys.exit(main())
