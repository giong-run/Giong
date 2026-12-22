#!/usr/bin/env python3
"""Tests of scripts/build-shards.py: the parts of the shared release build together build
every target `cargo test --workspace` does, each once.

    python3 scripts/test_build_shards.py
"""
import importlib.util
import json
import subprocess
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("build_shards", Path(__file__).with_name("build-shards.py"))
shards = importlib.util.module_from_spec(spec)
spec.loader.exec_module(shards)


class Shards(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        got = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=shards.ROOT,
                             text=True, stdout=subprocess.PIPE, check=True)
        cls.metadata = json.loads(got.stdout)
        cls.weights = shards.units(cls.metadata)

    def test_the_parts_hold_every_target_once(self):
        for n in (1, 2, 4, 7):
            parts = shards.split(self.weights, n)
            self.assertEqual(len(parts), n)
            flat = [u for p in parts for u in p]
            self.assertEqual(sorted(flat), sorted(self.weights))
            self.assertEqual(len(flat), len(set(flat)))

    def test_every_integration_test_of_the_workspace_is_named(self):
        named = {name for kind, name in self.weights if kind == "test"}
        self.assertEqual(named, {t["name"] for p in self.metadata["packages"] for t in p["targets"]
                                 if t["kind"][0] == "test"})

    def test_the_parts_are_about_as_long(self):
        loads = [sum(self.weights[u] for u in p) for p in shards.split(self.weights, 4)]
        self.assertLess(max(loads) - min(loads), 0.25 * max(loads), loads)

    def test_the_commands_keep_the_workspace_and_its_features(self):
        first, *rest = shards.split(self.weights, 4)
        self.assertEqual(len(shards.commands(first)), 2)
        self.assertIn(" --lib --bins", shards.commands(first)[0])
        self.assertTrue(shards.commands(first)[1].startswith("cargo build "))
        for part in rest:
            [command] = shards.commands(part)
            self.assertIn("--release --workspace --all-features --no-run --test ", command)
            self.assertNotIn(" -p ", command)


if __name__ == "__main__":
    unittest.main()
