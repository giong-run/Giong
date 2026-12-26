#!/usr/bin/env python3
"""Tests of scripts/side-by-side.py on a small cargo project of its own.

    python3 scripts/test_side_by_side.py

The gate (scripts/ci-gate.py) reads the same output, so it is asked here what it finds.
"""
import importlib.util
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = str(ROOT / "scripts" / "side-by-side.py")

spec = importlib.util.spec_from_file_location("ci_gate", ROOT / "scripts" / "ci-gate.py")
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

# Each target of the project is one test binary; WHAT says what it does this time.
TARGET = """
fn what(name: &str) -> bool {
    std::env::var("WHAT").unwrap_or_default().split(',').any(|w| w == name)
}
#[test]
fn THIS_waits_for_the_others() {
    // All three have to run at once for any of them to get past this.
    if what("meet") {
        // Each in a network of its own: one port for all of them.
        let _port = what("one port").then(|| std::net::TcpListener::bind("127.0.0.1:4711").unwrap());
        let dir = std::path::PathBuf::from(std::env::var("MEET").unwrap());
        std::fs::write(dir.join("THIS"), "").unwrap();
        while std::fs::read_dir(&dir).unwrap().count() < 3 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
#[test]
fn THIS_may_fail() {
    for i in 0..200 {
        println!("THIS line {i}");
        if what("slowly") {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    assert!(!what("THIS fails"), "THIS was told to fail");
}
#[test]
fn THIS_may_hang() {
    if what("THIS hangs") {
        eprintln!("THIS is about to hang");
        // What libtest prints after a minute, past the capture of its output.
        let line = "test THIS_may_hang has been running for over 60 seconds\n";
        std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(600));
    }
}
#[test]
fn THIS_runs_where_cargo_would_run_it() {
    assert!(std::path::Path::new("tests/THIS.rs").exists());
    assert_eq!(std::env::var("CARGO_PKG_NAME").as_deref(), Ok("small"));
    assert!(!std::env::vars().any(|(k, _)| k.ends_with("_RUNNER")));
}
"""


class SideBySide(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.project = Path(cls.tmp.name) / "small"
        (cls.project / "tests").mkdir(parents=True)
        (cls.project / "src").mkdir()
        (cls.project / "Cargo.toml").write_text(
            '[package]\nname = "small"\nversion = "0.0.0"\nedition = "2021"\n[workspace]\n')
        # A library and a program of one name, as giong-gateway has: two test binaries.
        (cls.project / "src" / "lib.rs").write_text("")
        (cls.project / "src" / "main.rs").write_text("fn main() {}\n")
        for name in ("one", "two", "three"):
            (cls.project / "tests" / f"{name}.rs").write_text(TARGET.replace("THIS", name))

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def start(self, what="", jobs=4, **env):
        env = {**os.environ, "CARGO_TARGET_DIR": str(self.project / "target"), "WHAT": what, **env}
        return subprocess.Popen(
            [sys.executable, SCRIPT, "--jobs", str(jobs), "--", "--quiet", "--tests"],
            cwd=self.project, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True)

    def run_it(self, what="", jobs=4, **env):
        process = self.start(what, jobs, **env)
        out, _ = process.communicate(timeout=120)
        return process.returncode, out

    def test_every_binary_runs_once_with_every_test(self):
        status, out = self.run_it()
        self.assertEqual(status, 0, out)
        for name in ("one", "two", "three"):
            self.assertEqual(len(re.findall(rf"^     Running small/{name} \(", out, re.M)), 1, out)
        self.assertEqual(out.count("test result: ok. 4 passed; 0 failed"), 3, out)
        self.assertEqual(len(re.findall(r"^     Running small/small \(", out, re.M)), 2, out)
        self.assertIn("side-by-side: 5 of 5 test binaries", out)

    def test_they_run_at_the_same_time(self):
        with tempfile.TemporaryDirectory() as meet:
            status, out = self.run_it("meet", MEET=meet)
        self.assertEqual(status, 0, out)

    def test_each_has_the_machines_ports_to_itself(self):
        with tempfile.TemporaryDirectory() as meet:
            status, out = self.run_it("meet,one port", MEET=meet, CI="true")
        self.assertEqual(status, 0, out)

    def test_the_gate_reads_which_tests_failed_and_what_they_printed(self):
        status, out = self.run_it("slowly,one fails,two fails,three fails")
        self.assertEqual(status, 101, out)
        # GitHub puts the time in front of every line of a log.
        log = "".join(f"2026-12-25T04:41:10.1234567Z {line}\n" for line in out.splitlines())
        names = {"one_may_fail", "two_may_fail", "three_may_fail"}
        self.assertEqual(set(gate.failed_tests(log)), names, out)
        for name in ("one", "two", "three"):
            said = gate.excerpt(log, f"{name}_may_fail", lines=500)
            self.assertEqual(
                [x for x in said.splitlines() if " line " in x],
                [f"{name} line {i}" for i in range(200)])
            self.assertIn(f"{name} was told to fail", said)

    def test_nothing_starts_after_a_failure_and_the_end_names_it(self):
        status, out = self.run_it("one fails,two fails,three fails", jobs=1)
        self.assertEqual(status, 101, out)
        self.assertEqual(len(gate.failed_tests(out)), 1, out)
        self.assertRegex(out, r"error: test failed: small/(one|two|three) \(exit status 101\)\n")
        self.assertIn("more binaries were not started", out)

    def test_one_that_hangs_is_named_while_it_runs_and_when_the_round_is_stopped(self):
        process = self.start("two hangs", SIDE_BY_SIDE_SLOW="0.5")
        seen = ""
        for line in process.stdout:
            seen += line
            if "still running: small/two (" in line:
                # libtest's own line, by which scripts/ci-watch.py knows of the hang.
                self.assertEqual(process.stdout.readline(),
                                 "test two_may_hang has been running for over 60 seconds\n")
                break
        process.send_signal(signal.SIGTERM)
        out, _ = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 143, seen + out)
        self.assertRegex(out, r"stopped while small/two was running \(\d+ s, process \d+\)")
        pid = int(re.search(r"process (\d+)\)", out).group(1))
        time.sleep(0.2)
        state = Path(f"/proc/{pid}/stat")
        self.assertTrue(not state.exists() or state.read_text().split(") ")[1][0] == "Z",
                        "the binary that hung is still there")

    def test_a_build_that_fails_is_cargos_failure(self):
        broken = self.project / "tests" / "broken.rs"
        broken.write_text("fn")
        try:
            status, out = self.run_it()
        finally:
            broken.unlink()
        self.assertEqual(status, 101, out)
        self.assertNotIn("Running", out)


if __name__ == "__main__":
    unittest.main()
