#!/usr/bin/env python3
"""Tests of `scripts/ci-net.sh docker-mirror`: Docker Hub images through
mirror.gcr.io, with the runner's own Docker settings kept.

    python3 scripts/test_ci_docker.py

docker, systemctl, journalctl, sudo and sleep are stand-ins on PATH that write down how
they were called; Docker's configuration directory is a temporary one
(CI_DOCKER_ETC). No daemon is touched and no image is pulled.
"""
import json
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("ci-net.sh")
MIRROR = "https://mirror.gcr.io"

DOCKER = r"""#!/usr/bin/env bash
# `image inspect` finds the images in STUB_HAVE; a pull of STUB_FLAKY fails
# the first time. `info` shows the settings from its second look after a reload on.
echo "docker $*" >> "$STUB_LOG"
case "$1 $2" in
    "image inspect")
        case " $STUB_HAVE " in *" $3 "*) exit 0 ;; esac
        exit 1
        ;;
esac
if [ "$1" = info ]; then
    [ -e "$STUB_LOG.reloaded" ] || exit 0
    if [ -e "$STUB_LOG.looked" ]; then cat "$CI_DOCKER_ETC/daemon.json"; fi
    touch "$STUB_LOG.looked"
fi
if [ "$1" = pull ]; then
    image="${@: -1}"
    if [ "$image" = "${STUB_FLAKY:-}" ] && [ ! -e "$STUB_LOG.flaked" ]; then
        touch "$STUB_LOG.flaked"
        exit 1
    fi
fi
exit 0
"""


class DockerMirror(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.etc = root / "docker"
        self.bin = root / "bin"
        self.bin.mkdir()
        self.log = root / "log"
        for name, text in (
            ("docker", DOCKER),
            ("systemctl", '#!/bin/sh\necho "systemctl $*" >> "$STUB_LOG"\n'
                          '[ "$1" != reload ] || [ -n "$STUB_DEAF" ] || touch "$STUB_LOG.reloaded"\n'
                          '[ "$1" != reload ] || [ "$STUB_DEAF" != dead ]\n'),
            ("journalctl", '#!/bin/sh\necho "what the daemon said"\n'),
            ("sudo", '#!/bin/sh\nexec "$@"\n'),
            # The waits between the tries of scripts/ci-net.sh.
            ("sleep", "#!/bin/sh\nexit 0\n"),
        ):
            path = self.bin / name
            path.write_text(text)
            path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def tearDown(self):
        self.tmp.cleanup()

    def run_it(self, *images, **env):
        environ = dict(os.environ)
        environ.pop("GITHUB_ACTIONS", None)
        environ.update(
            PATH=f"{self.bin}{os.pathsep}{environ['PATH']}",
            CI_DOCKER_ETC=str(self.etc),
            STUB_LOG=str(self.log),
            STUB_DEAF="",
        )
        environ.update({k: str(v) for k, v in env.items()})
        done = subprocess.run(
            ["bash", str(SCRIPT), "docker-mirror", *images],
            env=environ,
            capture_output=True,
            text=True,
            timeout=60,
        )
        calls = self.log.read_text().splitlines() if self.log.exists() else []
        return done, calls

    def conf(self):
        return json.loads((self.etc / "daemon.json").read_text())

    def test_the_runners_settings_are_kept_and_the_mirror_comes_first(self):
        self.etc.mkdir()
        (self.etc / "daemon.json").write_text(json.dumps({
            "exec-opts": ["native.cgroupdriver=cgroupfs"],
            "registry-mirrors": ["https://other.example"],
        }))
        done, calls = self.run_it()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.conf(), {
            "exec-opts": ["native.cgroupdriver=cgroupfs"],
            "registry-mirrors": [MIRROR, "https://other.example"],
        })
        self.assertEqual(calls.count("systemctl reload docker"), 1)

    def test_no_file_yet(self):
        done, _ = self.run_it()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.conf(), {"registry-mirrors": [MIRROR]})

    def test_a_second_run_adds_the_mirror_once(self):
        self.run_it()
        done, _ = self.run_it()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.conf(), {"registry-mirrors": [MIRROR]})

    def test_only_missing_images_are_pulled(self):
        done, calls = self.run_it("redis:7-alpine", "mysql:8.4", STUB_HAVE="redis:7-alpine")
        self.assertEqual(done.returncode, 0, done.stderr)
        pulls = [c for c in calls if c.startswith("docker pull")]
        self.assertEqual(pulls, ["docker pull -q mysql:8.4"])
        # The daemon has the mirror before anything is pulled: it took two looks to see it.
        before = calls[:calls.index("docker pull -q mysql:8.4")]
        self.assertIn("systemctl reload docker", before)
        self.assertEqual(sum(c.startswith("docker info") for c in before), 2)

    def test_a_daemon_that_does_not_take_its_settings_is_asked_why(self):
        for deaf in ("dead", "silent"):
            with self.subTest(deaf):
                self.log.unlink(missing_ok=True)
                done, calls = self.run_it("mysql:8.4", STUB_DEAF=deaf)
                self.assertEqual(done.returncode, 1)
                self.assertIn("what the daemon said", done.stderr)
                self.assertNotIn("docker pull -q mysql:8.4", calls)

    def test_a_failed_pull_is_tried_again(self):
        done, calls = self.run_it("mysql:8.4", STUB_FLAKY="mysql:8.4")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls.count("docker pull -q mysql:8.4"), 2)


if __name__ == "__main__":
    unittest.main()
