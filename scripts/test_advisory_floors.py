#!/usr/bin/env python3
"""Tests of scripts/advisory-floors.py's reading of cargo version requirements
and RustSec ranges (no network)."""
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "floors", Path(__file__).resolve().parent / "advisory-floors.py")
floors = importlib.util.module_from_spec(spec)
spec.loader.exec_module(floors)


def ok(req, version):
    return floors.satisfies(floors.parse(version), floors.requirement(req))


class Requirements(unittest.TestCase):
    def test_caret(self):
        self.assertTrue(ok("0.17", "0.17.0"))
        self.assertTrue(ok("0.17", "0.17.99"))
        self.assertFalse(ok("0.17", "0.18.0"))
        self.assertTrue(ok("^1.13", "1.53.3"))
        self.assertFalse(ok("1.13", "1.12.9"))
        self.assertFalse(ok("1", "2.0.0"))
        self.assertTrue(ok("0.0.3", "0.0.3"))
        self.assertFalse(ok("0.0.3", "0.0.4"))

    def test_tilde_exact_and_wildcards(self):
        self.assertTrue(ok("~1.2", "1.2.9"))
        self.assertFalse(ok("~1.2", "1.3.0"))
        self.assertTrue(ok("=1.2.3", "1.2.3"))
        self.assertFalse(ok("=1.2.3", "1.2.4"))
        self.assertTrue(ok("1.*", "1.9.0"))
        self.assertTrue(ok("*", "0.1.0"))

    def test_advisory_ranges(self):
        # RUSTSEC-2026-0386 (tokio): patched on a back-port branch and from 1.53.3.
        patched = [">= 1.51.6, < 1.52.0", ">= 1.53.3"]
        safe = lambda v: any(ok(r, v) for r in patched)
        self.assertTrue(safe("1.51.6"))
        self.assertFalse(safe("1.52.4"))
        self.assertTrue(safe("1.53.3"))
        self.assertFalse(ok("< 0.21.0", "0.21.0"))
        self.assertTrue(ok("< 0.104.0-alpha.1", "0.103.16"))
        self.assertTrue(ok(">= 0.104.0-alpha.8", "0.104.0"))

    def test_prerelease_order(self):
        key = lambda v: floors.key(floors.parse(v))
        self.assertLess(key("1.0.0-alpha.1"), key("1.0.0-alpha.8"))
        self.assertLess(key("1.0.0-alpha.8"), key("1.0.0"))


class RaiseFloor(unittest.TestCase):
    def raised(self, manifest, crate, req, to="0.17.14"):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "Cargo.toml"
            path.write_text(manifest)
            done = floors.raise_floor({"manifest": str(path), "crate": crate,
                                       "req": req, "to": to})
            return done, path.read_text()

    def test_plain_and_table_forms(self):
        self.assertEqual(self.raised('ring = "0.17"\n', "ring", "^0.17"),
                         (True, 'ring = "0.17.14"\n'))
        self.assertEqual(
            self.raised('ring = { version = "0.17", default-features = false }\n',
                        "ring", "^0.17"),
            (True, 'ring = { version = "0.17.14", default-features = false }\n'))

    def test_renamed_dependency(self):
        self.assertEqual(
            self.raised('tokio1 = { package = "tokio", version = "1.13" }\n', "tokio",
                        "^1.13", "1.53.3"),
            (True, 'tokio1 = { package = "tokio", version = "1.53.3" }\n'))

    def test_leaves_other_crates_and_unknown_forms_alone(self):
        text = 'ring-compat = "0.17"\n[dependencies.ring]\nversion = "0.17"\n'
        self.assertEqual(self.raised(text, "ring", "^0.17"), (False, text))


if __name__ == "__main__":
    sys.exit(unittest.main())
