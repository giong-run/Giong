#!/usr/bin/env python3
"""Tests of scripts/preflight.sh: what its test stages run, and what the end of
the gate says of the tests that failed.

    python3 scripts/test_preflight.py

The gate runs in a repository of its own with one changed test; cargo, rustup
and the scripts it calls are stand-ins. cargo's says what cargo 1.100 does.
"""
import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("preflight.sh")

CARGO = r"""#!/usr/bin/env bash
# Writes down each `cargo test`, and answers it with STUB_TEST.
[ "$1" = test ] || exit 0
echo "${GIONG_DRIVER:-default} $*" >> "$STUB_LOG"
case " $* " in *" --test cancel_docs "*) exit 0 ;; esac
[ -n "$STUB_TEST" ] || exit 0
cat "$STUB_TEST"
exit 101
"""

# Two binaries that failed, one of them with a test whose output looks like a
# list of failures, and one that died.
FAILURES = """
running 3 tests
. 1/3
one --- FAILED
nested::two --- FAILED

failures:

---- one stdout ----

thread 'one' (8826) panicked at tests/a.rs:1:20:
failures:
    not_a_test


failures:
    one
    nested::two

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out

error: test failed, to rerun pass `-p giong-web --test a`

running 1 test
error: test failed, to rerun pass `-p giong-web --test b`

Caused by:
  process didn't exit successfully: `b --quiet` (signal: 6, SIGABRT)

running 1 test
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

running 1 test
src/lib.rs - f (line 1) --- FAILED

failures:
    src/lib.rs - f (line 1)

error: doctest failed, to rerun pass `-p giong-web --doc`
error: 3 targets failed:
    `-p giong-web --test a`
    `-p giong-web --test b`
    `-p giong-web --doc`
"""


class Preflight(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(prefix="test-preflight-"))
        self.addCleanup(shutil.rmtree, self.dir, True)
        self.log = self.dir / "cargo.log"
        self.log.touch()
        self.repo = self.dir / "repo"
        scripts, tests = self.repo / "scripts", self.repo / "giong-web/tests"
        for made in (self.dir / "bin", scripts, tests, self.repo / ".github/workflows"):
            made.mkdir(parents=True)
        shutil.copy(SCRIPT, scripts)
        ci = self.repo / ".github/workflows/ci.yml"
        ci.write_text('env:\n  RUST_STABLE: "1.100.0"\n')
        self.program(scripts / "msrv.sh", "#!/bin/sh\necho 1.80\n")
        for name in ("release.py", "ci-scope.py"):
            (scripts / name).touch()
        (scripts / "burn-in.py").write_text("print('adds or edits no test')\n")
        self.program(self.dir / "bin/cargo", CARGO)
        self.program(self.dir / "bin/rustup", "#!/bin/sh\n")
        self.git("init", "-q", "-b", "main")
        self.git("commit", "-q", "--allow-empty", "-m", "base")
        (tests / "a.rs").touch()

    def program(self, path, text):
        path.write_text(text)
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def git(self, *args):
        who = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]
        subprocess.run(["git", *who, *args], cwd=self.repo, check=True)

    def gate(self, *args, tests=""):
        answer = self.dir / "tests"
        answer.write_text(tests)
        env = {
            **os.environ,
            "PATH": f"{self.dir / 'bin'}:{os.environ['PATH']}",
            "STUB_LOG": str(self.log),
            "STUB_TEST": str(answer) if tests else "",
        }
        env.pop("GIONG_DRIVER", None)
        env.pop("RUSTUP_TOOLCHAIN", None)
        return subprocess.run(
            ["bash", "scripts/preflight.sh", "--base", "main", *args],
            cwd=self.repo, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )

    def test_a_failure_hides_no_other(self):
        ran = self.gate(tests=FAILURES)
        self.assertEqual(ran.returncode, 1, ran.stdout)
        stages = [line for line in self.log.read_text().splitlines() if "cancel_docs" not in line]
        self.assertEqual([s.split()[0] for s in stages], ["default", "epoll"])
        for stage in stages:
            self.assertIn("--no-fail-fast", stage)
        # Seen as it comes, and once more at the end of the gate.
        self.assertIn("panicked at tests/a.rs", ran.stdout)
        end = ran.stdout.split("== passed: ")[1]
        self.assertIn("failed: 2", end)
        # Each command is whole: it can be pasted, and runs what failed.
        for stage, driver in ("io_uring", ""), ("epoll", "GIONG_DRIVER=epoll "):
            test = f"RUSTUP_TOOLCHAIN=1.100.0 {driver}cargo test"
            self.assertIn(
                f"""   FAILED: tests ({stage})
           {test} -p giong-web --test a --all-features
               one
               nested::two
           {test} -p giong-web --test b --all-features
           {test} -p giong-web --doc --all-features
               src/lib.rs - f (line 1)
""",
                end,
            )
        self.assertNotIn("not_a_test", end)

    def test_tests_that_pass_leave_nothing_to_say(self):
        ran = self.gate("--quick")
        self.assertEqual(ran.returncode, 0, ran.stdout)
        self.assertIn("failed: 0", ran.stdout)
        self.assertNotIn("FAILED", ran.stdout)

    def test_help_is_the_whole_header(self):
        ran = self.gate("--help")
        self.assertTrue(ran.stdout.startswith("The gate a branch passes"), ran.stdout)
        self.assertTrue(ran.stdout.endswith("when every check it ran passed.\n"), ran.stdout)


if __name__ == "__main__":
    unittest.main()
