#!/usr/bin/env python3
"""Tests of scripts/burn-in.py: which tests a change calls for, and that the hostile runs
tell a test that holds from one that does not.

    python3 scripts/test_burn_in.py
"""
import importlib.util
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("burn_in", Path(__file__).with_name("burn-in.py"))
burn = importlib.util.module_from_spec(spec)
spec.loader.exec_module(burn)

SOURCE = """\
use std::time::Duration;

const LIMIT: u64 = 5;

/// Says what it checks.
#[test]
fn first() {
    assert!(LIMIT > 1);
}

#[test]
#[should_panic]
fn second() {
    helper();
}

fn helper() {
    panic!();
}

mod inner {
    #[giong::test(workers = 2)]
    async fn third() {
        super::helper();
    }
}
"""


class Which(unittest.TestCase):
    def test_a_test_reaches_from_its_comment_to_its_closing_brace(self):
        self.assertEqual(burn.tests_in(SOURCE), [("first", 5, 9), ("second", 11, 15), ("third", 22, 25)])

    def test_a_changed_test_is_picked_alone(self):
        self.assertEqual(burn.pick(SOURCE, {8}, True), (["first"], []))
        self.assertEqual(burn.pick(SOURCE, {24}, True), (["third"], []))

    def test_a_changed_helper_of_a_test_file_picks_every_test(self):
        self.assertEqual(burn.pick(SOURCE, {18}, True), ([], ["first", "second", "third"]))
        # A test it touches as well stays one it touches.
        self.assertEqual(burn.pick(SOURCE, {8, 18}, True), (["first"], ["second", "third"]))
        # Beside the code of a library, a line outside the tests is that code.
        self.assertEqual(burn.pick(SOURCE, {18}, False), ([], []))

    def test_an_import_or_a_blank_line_picks_none(self):
        self.assertEqual(burn.pick(SOURCE, {1, 2}, True), ([], []))

    def test_a_target_gets_the_features_of_a_dependency_that_it_requires(self):
        # --all-features does not turn them on, and cargo refuses to build the target.
        needs = {t[:3]: t[5] for t in burn.targets()}
        cmd = burn.cargo_test("giong-grpc", {("lib", "giong_grpc"), ("test", "grants")}, needs, False)
        self.assertEqual(cmd[-2:], ["--features", "giong/unstable-grants"])
        self.assertNotIn("--features", burn.cargo_test("giong-grpc", {("lib", "giong_grpc")}, needs, False))

    def test_what_fails_the_burn_in(self):
        self.assertTrue(burn.counts(burn.NEW, "ports"))
        self.assertTrue(burn.counts(burn.EDITED, "paused"))
        self.assertFalse(burn.counts(burn.EDITED, "ports"))
        self.assertFalse(burn.counts(burn.BESIDE, "calm"))

    def test_the_lines_of_a_diff(self):
        diff = ("--- a/tests/a.rs\n+++ b/tests/a.rs\n@@ -3 +3,2 @@ fn x() {\n+a\n+b\n@@ -9,2 +10,0 @@\n-c\n-d\n"
                "--- a/tests/gone.rs\n+++ /dev/null\n@@ -1,3 +0,0 @@\n-x\n")
        self.assertEqual(burn.changed_lines(diff), {"tests/a.rs": {3, 4, 10}})


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux only")
class Burn(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # A machine that allows no network namespace runs the others, as burn-in.py does
        # there. In CI the `lint` job allows it, so that this leaves nothing out.
        cls.no_ports = burn.no_ports()
        cls.weathers = [w for w in burn.WEATHERS if w != "ports" or not cls.no_ports]

    def tallies(self, script, timeout=5, minutes=0.01):
        with tempfile.TemporaryDirectory() as d:
            exe = Path(d) / "t"
            exe.write_text("#!/bin/sh\n" + script)
            exe.chmod(exe.stat().st_mode | stat.S_IXUSR)
            cpus = len(os.sched_getaffinity(0))
            return burn.burn([("t", str(exe), d, "a_test")], minutes, timeout, "seed", min(2, cpus),
                             self.weathers)

    def test_a_test_that_holds(self):
        got = self.tallies("exit 0\n")
        self.assertEqual(len(got), len(self.weathers) * len(burn.DRIVERS))
        self.assertTrue(all(t.runs and not t.failures for t in got.values()))

    def test_a_failure_stops_its_case_and_keeps_the_output(self):
        got = self.tallies('[ "$GIONG_DRIVER" = epoll ] || exit 0\necho "test a_test ... FAILED"\nexit 101\n')
        for (_, _, driver), t in got.items():
            self.assertEqual(t.failures, 1 if driver == "epoll" else 0)
            if t.failures:
                self.assertEqual(t.runs, 1)
                self.assertIn("a_test", t.first)

    def test_another_test_of_the_binary_is_not_this_ones_failure(self):
        got = self.tallies('[ $# = 0 ] || exit 0\necho "test another ... FAILED"\nexit 101\n')
        self.assertFalse(any(t.failures for t in got.values()))

    def test_a_pause_stops_the_test_and_interrupts_nothing(self):
        with tempfile.TemporaryDirectory() as d:
            exe = Path(d) / "t"
            # A read with a timeout, which SIGSTOP would end with EINTR, then the longest
            # time between two looks at the clock: a pause.
            exe.write_text(f"""#!{sys.executable}
import socket, struct, sys, time
a, b = socket.socketpair()
a.setsockopt(socket.SOL_SOCKET, socket.SO_RCVTIMEO, struct.pack("ll", 1, 0))
try:
    a.recv(1)
except BlockingIOError:
    pass
last, longest, end = time.monotonic(), 0, time.monotonic() + 1
while last < end:
    now = time.monotonic()
    last, longest = now, max(longest, now - last)
print("longest", longest)
sys.exit(longest < 0.02)
""")
            exe.chmod(0o755)
            slot = burn.Slot(min(os.sched_getaffinity(0)), "seed")
            ok, text, _ = slot.once(str(exe), d, [], "paused", "epoll", 30)
            self.assertTrue(ok, text)

    def test_a_port_that_was_free_a_moment_ago(self):
        if self.no_ports and "CI" not in os.environ:
            self.skipTest(f"no network namespace here: {self.no_ports}")
        with tempfile.TemporaryDirectory() as d:
            exe = Path(d) / "t"
            exe.write_text(f"""#!{sys.executable}
import socket, sys, time
# Each try loses its port about one time in 30, by chance: until one does, not 200 of them.
lost, end = False, time.monotonic() + 20
while not lost and time.monotonic() < end:
    with socket.create_server(("127.0.0.1", 0)) as s:
        port = s.getsockname()[1]
    time.sleep(0.001)
    try:
        socket.create_server(("127.0.0.1", port)).close()
    except OSError:
        lost = True
print(port, lost)
sys.exit(not (40000 <= port <= 40255 and lost))
""")
            exe.chmod(0o755)
            ok, text, _ = burn.Slot(min(os.sched_getaffinity(0)), "seed").once(
                str(exe), d, [], "ports", "epoll", 30)
            self.assertTrue(ok, text)

    def test_a_hang_is_a_failure(self):
        got = self.tallies('[ "$1" = a_test ] || exit 0\nsleep 60\n', timeout=0.5, minutes=0.1)
        alone = [t for (_, weather, _), t in got.items() if weather != "together"]
        self.assertTrue(all(t.failures and burn.HANG in t.first for t in alone))

    def test_a_whole_binary_that_is_slow_is_a_hang_of_the_test_it_names_only(self):
        slow = '[ $# = 0 ] || exit 0\necho "test %s has been running for over 60 seconds"\nsleep 60\n'
        for name, hangs in (("a_test", True), ("another", False)):
            got = self.tallies(slow % name, timeout=0.5)
            self.assertEqual([bool(t.failures) for (_, w, _), t in got.items() if w == "together"],
                             [hangs] * len(burn.DRIVERS))


if __name__ == "__main__":
    unittest.main()
