#!/usr/bin/env python3
"""Tests of scripts/ci-apt.sh: which repositories a cache miss refreshes
(issue #916).

    python3 scripts/test_ci_apt.py

apt-get, dpkg-query, sudo and sleep are stand-ins on PATH that write down how
they were called; apt's configuration directory is a temporary one
(CI_APT_ETC). Nothing is installed and no mirror is asked.
"""
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("ci-apt.sh")

APT_GET = r"""#!/usr/bin/env bash
# What was asked, one call a line; for an update, the files it would read.
log="$STUB_LOG"
kind=other
parts="" list=""
for a in "$@"; do
    case "$a" in
        update) kind=update ;;
        clean) kind=clean ;;
        -s) kind=simulate ;;
        --download-only) kind=download ;;
        Dir::Etc::SourceParts=*) parts="${a#*=}" ;;
        Dir::Etc::SourceList=*) list="${a#*=}" ;;
    esac
done
case "$kind" in
    update)
        if [ -n "$parts" ]; then
            cleanup=kept
            case " $* " in *" APT::Get::List-Cleanup=0 "*) cleanup=off ;; esac
            echo "update own list=$(basename "$list") parts=$(ls "$parts" | sort | xargs) cleanup=$cleanup" >> "$log"
            exit "${STUB_UPDATE_OWN:-0}"
        fi
        echo "update all" >> "$log"
        exit "${STUB_UPDATE_ALL:-0}"
        ;;
    simulate)
        echo "simulate" >> "$log"
        exit "${STUB_SIMULATE:-0}"
        ;;
    download) echo "download" >> "$log" ;;
    clean) ;;
    *) echo "install" >> "$log" ;;
esac
"""

DPKG_QUERY = r"""#!/usr/bin/env bash
# Every package asked about is installed.
for a in "$@"; do
    case "$a" in -W | -f | '${Status}\n') ;; *) echo "install ok installed" ;; esac
done
"""


class Miss(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.etc = root / "etc"
        (self.etc / "sources.list.d").mkdir(parents=True)
        (self.etc / "apt.conf.d").mkdir()
        self.bin = root / "bin"
        self.bin.mkdir()
        self.log = root / "log"
        self.dir = root / "debs"
        for name, text in (
            ("apt-get", APT_GET),
            ("dpkg-query", DPKG_QUERY),
            ("sudo", '#!/bin/sh\nexec "$@"\n'),
            # The waits between the tries of scripts/ci-net.sh.
            ("sleep", "#!/bin/sh\nexit 0\n"),
        ):
            path = self.bin / name
            path.write_text(text)
            path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def tearDown(self):
        self.tmp.cleanup()

    def source(self, name, text="deb http://example.invalid/ubuntu noble main\n"):
        path = self.etc / name
        path.write_text(text)
        return path

    def install(self, setup="", **env):
        environ = dict(os.environ)
        environ.pop("GITHUB_ACTIONS", None)
        environ.update(
            PATH=f"{self.bin}{os.pathsep}{environ['PATH']}",
            CI_APT_ETC=str(self.etc),
            CI_APT_SETUP=setup,
            STUB_LOG=str(self.log),
        )
        environ.update({k: str(v) for k, v in env.items()})
        done = subprocess.run(
            ["bash", str(SCRIPT), "install", str(self.dir), "redis-server", "gdb"],
            env=environ,
            capture_output=True,
            text=True,
            timeout=120,
        )
        calls = self.log.read_text().splitlines() if self.log.exists() else []
        return done, calls

    def updates(self, calls):
        return [c for c in calls if c.startswith("update")]

    def test_only_ubuntus_own_repositories_are_refreshed(self):
        self.source("sources.list", "# Ubuntu sources have moved to ubuntu.sources\n")
        self.source("sources.list.d/ubuntu.sources", "Types: deb\nURIs: http://example.invalid/\n")
        self.source("sources.list.d/microsoft-prod.list")
        self.source("sources.list.d/azure-cli.sources", "Types: deb\n")
        done, calls = self.install()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            self.updates(calls), ["update own list=null parts=ubuntu.sources cleanup=off"]
        )
        # The order: the lists, whether they name the packages, the files.
        self.assertEqual([c.split()[0] for c in calls][:3], ["update", "simulate", "download"])
        self.assertEqual((self.dir / ".packages").read_text(), "gdb\nredis-server\n")

    def test_what_the_setup_command_wrote_is_refreshed_too(self):
        self.source("sources.list.d/ubuntu.sources", "Types: deb\n")
        other = self.source("sources.list.d/microsoft-prod.list")
        changed = self.source("sources.list.d/changed.list")
        added = self.etc / "sources.list.d" / "wireshark-dev.sources"
        setup = f"echo 'Types: deb' > '{added}' && echo 'deb http://example.invalid/2 noble main' > '{changed}'"
        done, calls = self.install(setup=setup)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            self.updates(calls),
            ["update own list=null parts=changed.list ubuntu.sources wireshark-dev.sources cleanup=off"],
        )
        self.assertIn(str(added), done.stdout)
        self.assertNotIn(str(other), done.stdout)

    def test_ubuntus_repositories_in_sources_list(self):
        # The layout up to Ubuntu 22.04.
        self.source("sources.list", "# comment\ndeb http://example.invalid/ubuntu jammy main\n")
        self.source("sources.list.d/microsoft-prod.list")
        done, calls = self.install()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.updates(calls), ["update own list=sources.list parts= cleanup=off"])

    def test_every_repository_when_none_is_known_as_ubuntus(self):
        self.source("sources.list", "# nothing here\n")
        self.source("sources.list.d/somebody.list")
        done, calls = self.install()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.updates(calls), ["update all"])
        self.assertIn("cannot tell which repositories are Ubuntu's own", done.stderr)

    def test_every_repository_when_a_package_is_not_in_ubuntus(self):
        self.source("sources.list.d/ubuntu.sources", "Types: deb\n")
        self.source("sources.list.d/docker.list")
        done, calls = self.install(STUB_SIMULATE=100)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            self.updates(calls),
            ["update own list=null parts=ubuntu.sources cleanup=off", "update all"],
        )
        self.assertIn("Ubuntu's own repositories do not have all of redis-server gdb", done.stderr)

    def test_a_mirror_of_ubuntu_that_fails_fails_the_install(self):
        self.source("sources.list.d/ubuntu.sources", "Types: deb\n")
        self.source("sources.list.d/microsoft-prod.list")
        done, calls = self.install(STUB_UPDATE_OWN=100)
        self.assertEqual(done.returncode, 100, done.stderr)
        # Four tries, and no refresh of every repository in its place.
        self.assertEqual(
            calls, ["update own list=null parts=ubuntu.sources cleanup=off"] * 4
        )
        self.assertFalse((self.dir / ".packages").exists())

    def test_a_hit_refreshes_nothing(self):
        self.source("sources.list.d/ubuntu.sources", "Types: deb\n")
        self.dir.mkdir()
        (self.dir / ".packages").write_text("gdb\nredis-server\n")
        (self.dir / "gdb_1_amd64.deb").write_text("")
        done, calls = self.install()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls, ["install"])


if __name__ == "__main__":
    unittest.main()
