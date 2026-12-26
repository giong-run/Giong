#!/usr/bin/env python3
"""Tests of scripts/ci-watch.py, and of how the workflows use it.

    python3 scripts/test_ci_watch.py

The watched commands are shell one-liners; the bound is put a few seconds
away by claiming that the job began almost `--job-minutes` ago.
"""
import os
import re
import subprocess
import sys
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WATCH = str(ROOT / "scripts" / "ci-watch.py")


def watch(shell, seconds_left=None, margin=0, options=()):
    """Runs `shell` under the watch: (exit status, output, seconds it took).

    seconds_left: how long before the bound; None for a machine that records
    no job start (no watch at all)."""
    env = dict(os.environ)
    env.pop("GIONG_JOB_STARTED", None)
    env.pop("GITHUB_ACTIONS", None)
    if seconds_left is not None:
        env["GIONG_JOB_STARTED"] = str(int(time.time()) - 600 + seconds_left + margin)
    began = time.monotonic()
    done = subprocess.run(
        [sys.executable, WATCH, "--job-minutes", "10", "--margin", str(margin), *options,
         "--", "bash", "-c", shell],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env,
        timeout=120, check=False,
    )
    return done.returncode, done.stdout.decode("utf-8", "replace"), time.monotonic() - began


class PassThrough(unittest.TestCase):
    """Nothing hangs: the command's output and exit status, unchanged."""

    def test_without_a_recorded_job_start_the_command_runs_in_its_place(self):
        status, out, _ = watch("echo out; echo err >&2; exit 7")
        self.assertEqual(status, 7)
        self.assertEqual(out, "out\nerr\n")

    def test_the_exit_status_and_the_output_pass_through(self):
        for want in (0, 1, 3, 101):
            status, out, _ = watch(f"echo out; echo err >&2; exit {want}", seconds_left=300)
            self.assertEqual(status, want)
            self.assertEqual(out, "out\nerr\n")

    def test_a_command_killed_by_a_signal_reports_128_plus_the_signal(self):
        status, _, _ = watch("kill -SEGV $$", seconds_left=300)
        self.assertEqual(status, 128 + 11)

    def test_output_arrives_whole_and_in_order(self):
        status, out, _ = watch("for i in $(seq 20000); do echo line $i; done", seconds_left=300)
        self.assertEqual(status, 0)
        self.assertEqual(out.splitlines(), [f"line {i}" for i in range(1, 20001)])

    def test_a_process_left_behind_with_the_pipe_does_not_hold_the_step(self):
        # It leaves the session and keeps the output open, as a daemon would.
        status, out, took = watch("setsid sleep 60 & echo done", seconds_left=300)
        self.assertEqual(status, 0)
        self.assertIn("done", out)
        self.assertLess(took, 30)

    def test_the_margin_is_kept_before_the_limit(self):
        # 2 s of work, the bound 4 s away: it finishes.
        status, out, _ = watch("sleep 2; echo finished", seconds_left=4, margin=180)
        self.assertEqual(status, 0)
        self.assertIn("finished", out)


class Bound(unittest.TestCase):
    """The command is still running at the bound: a report, then 124."""

    def test_a_hang_is_reported_and_ended(self):
        status, out, took = watch("echo before; sleep 300 & wait", seconds_left=2)
        self.assertEqual(status, 124)
        self.assertLess(took, 60)
        self.assertTrue(out.startswith("before\n"), out[:200])
        self.assertIn("is still running after", out)
        # The tree names what was running, and how long.
        self.assertRegex(out, r"\n +\d+ +S\S* +\d+s +sleep 300\n")
        self.assertIn("every process of the step ended when killed", out)
        self.assertEqual(subprocess.run(["pgrep", "-f", "^sleep 300$"], check=False).returncode, 1)

    def test_a_child_that_ignores_sigterm_is_killed(self):
        status, out, took = watch("(trap '' TERM; sleep 301) & wait", seconds_left=2)
        self.assertEqual(status, 124)
        self.assertLess(took, 60)
        self.assertIn("every process of the step ended when killed", out)
        self.assertEqual(subprocess.run(["pgrep", "-f", "^sleep 301$"], check=False).returncode, 1)

    def test_the_threads_of_a_program_that_is_no_plain_tool_are_shown(self):
        # `perl` stands for a test binary: not in the script's list of tools.
        if subprocess.run(["perl", "-e", "1"], check=False).returncode != 0:
            self.skipTest("no perl")
        status, out, _ = watch("perl -e 'sleep 302'", seconds_left=2)
        self.assertEqual(status, 124)
        self.assertRegex(out, r"-- threads of \d+ \(perl\S*\)\n +1 in state S, ")

    def test_a_process_outside_the_session_does_not_hold_the_report(self):
        status, out, took = watch("setsid sleep 303 & sleep 300", seconds_left=2)
        self.assertEqual(status, 124)
        self.assertLess(took, 60)
        # Started since the step began, so it is in the tree all the same.
        self.assertIn("sleep 303", out)
        subprocess.run(["pkill", "-f", "^sleep 303$"], check=False)


class Hung(unittest.TestCase):
    """libtest announced a slow test and nothing came after it: the end, long before the limit."""

    SLOW = "echo '...test a::late has been running for over 60 seconds'; "

    def test_a_test_that_hangs_ends_the_step_and_is_named(self):
        status, out, took = watch(self.SLOW + "sleep 304", seconds_left=300, options=("--hung", "2"))
        self.assertEqual(status, 124)
        self.assertLess(took, 60)
        self.assertIn("after its last output, with a test that does not end", out)
        self.assertRegex(out, r"\n +\d+ +S\S* +\d+s +sleep 304\n")
        self.assertIn("\nci-watch: hung test: a::late\n", out)

    def test_silence_without_a_slow_test_is_no_hang(self):
        # A build says nothing for half an hour.
        for before in ("echo quiet; ", self.SLOW + "echo 'test result: ok. 3 passed'; "):
            status, out, _ = watch(before + "sleep 5; echo built", seconds_left=300, options=("--hung", "2"))
            self.assertEqual(status, 0, out)
            self.assertIn("built", out)

    def test_a_slow_test_beside_others_that_end_is_no_hang(self):
        # Under --quiet each test that ends is a dot, without the end of a line.
        status, out, _ = watch(self.SLOW + "for i in 1 2 3 4 5 6; do sleep 1; printf .; done",
                               seconds_left=300, options=("--hung", "3"))
        self.assertEqual(status, 0, out)

    def test_what_side_by_side_repeats_every_minute_is_no_sign_of_life(self):
        again = "echo 'side-by-side: still running: a/b (60 s)'; echo 'test a::late has been running for over 60 seconds'"
        status, out, took = watch(f"while sleep 0.5; do {again}; done", seconds_left=300, options=("--hung", "3"))
        self.assertEqual(status, 124)
        self.assertLess(took, 60)
        self.assertEqual(out.count("ci-watch: hung test: a::late\n"), 1, out)

    def test_only_the_test_that_still_runs_is_named(self):
        # Threads carry the first 15 characters of a test's name; here a process does.
        if subprocess.run(["perl", "-e", "1"], check=False).returncode != 0:
            self.skipTest("no perl")
        ended = "echo 'test b::done has been running for over 60 seconds'; "
        status, out, _ = watch(self.SLOW + ended + "perl -e '$0 = \"a::late\"; sleep 305'",
                               seconds_left=300, options=("--hung", "2"))
        self.assertEqual(status, 124)
        self.assertIn("ci-watch: hung test: a::late\n", out)
        self.assertNotIn("hung test: b::done", out)


class Workflows(unittest.TestCase):
    """`--job-minutes` is the job's own `timeout-minutes`, and a job that
    uses the watch records when it began."""

    def test_every_use_agrees_with_its_job(self):
        uses = 0
        for path in sorted((ROOT / ".github" / "workflows").glob("*.yml")):
            job, limit, started = None, None, False
            for number, line in enumerate(path.read_text().splitlines(), 1):
                where = f"{path.name}:{number}"
                name = re.fullmatch(r"  ([A-Za-z0-9_-]+):", line)
                if name:
                    job, limit, started = name.group(1), None, False
                found = re.fullmatch(r"    timeout-minutes: (\d+)", line)
                if found:
                    limit = int(found.group(1))
                if "GIONG_JOB_STARTED=$(date +%s)" in line:
                    started = True
                for minutes in re.findall(r"ci-watch\.py --job-minutes (\S+)", line):
                    uses += 1
                    self.assertIsNotNone(limit, f"{where}: job {job} has no timeout-minutes")
                    self.assertEqual(minutes, str(limit), f"{where}: job {job} has timeout-minutes {limit}")
                    self.assertTrue(started, f"{where}: job {job} does not record GIONG_JOB_STARTED first")
                self.assertFalse(
                    "ci-watch.py" in line and "--job-minutes" not in line and not line.lstrip().startswith("#"),
                    f"{where}: ci-watch.py without --job-minutes",
                )
        self.assertGreater(uses, 0)


if __name__ == "__main__":
    unittest.main()
