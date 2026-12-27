#!/usr/bin/env python3
"""Tests of scripts/fuzz-report.py: python3 scripts/test_fuzz_report.py"""
import importlib.util
import pathlib
import unittest

_spec = importlib.util.spec_from_file_location(
    "fuzz_report", pathlib.Path(__file__).with_name("fuzz-report.py"))
fr = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(fr)

T = "2026-12-27T10:57:04.0395628Z "


def job(name, step="Fuzz", conclusion="failure"):
    return {"id": 1, "name": name, "conclusion": conclusion, "html_url": "https://job",
            "steps": [{"name": "Restore the corpora", "conclusion": "success"},
                      {"name": step, "conclusion": conclusion}]}


def log(*lines):
    return "\n".join(T + x for x in lines)


SHORT = log(
    "##[group]records: ok", "stat::x", "##[endgroup]",
    "=== acme_hello failed", "#1 NEW", "thread '<unnamed>' (1) panicked at giong-tls/src/acme.rs:314:36:",
    "assertion `left == right` failed", '  left: Check("a.")', ' right: Check("a")', "note: run with",
    "4", "5", "6", "7", "SUMMARY: libFuzzer: deadly signal", "Base64: FgMB",
    "=== records failed", "==9== ERROR: libFuzzer: timeout after 10 seconds",
    "##[error]fuzz targets of giong-tls that failed: acme_hello records")
BOT = {"login": "github-actions[bot]"}


def reports(jobs, text, issues=()):
    return fr.reports("https://run", "release/1.6.40 at abc", jobs, lambda _: text, list(issues))


class Reports(unittest.TestCase):
    def test_a_short_run_names_each_target_with_its_own_fault(self):
        got = dict(reports([job("fuzz (giong-tls)")], SHORT))
        self.assertEqual(list(got), ["Fuzzing `giong-tls acme_hello` fails on main",
                                     "Fuzzing `giong-tls records` fails on main"])
        first, second = got.values()
        for part in ('left: Check("a.")', "Base64: FgMB", "https://job", "release/1.6.40 at abc"):
            self.assertIn(part, first)
        self.assertNotIn("timeout after", first)
        self.assertIn("timeout after", second)
        self.assertNotIn("acme.rs", second)

    def test_a_nightly_job_is_its_target(self):
        got = reports([job("fuzz (giong-tls records)")], log("==9== ERROR: AddressSanitizer: heap"))
        self.assertEqual([n for n, _ in got], ["Fuzzing `giong-tls records` fails on main"])
        self.assertIn("AddressSanitizer", got[0][1])

    def test_a_crate_that_does_not_build_is_reported_as_a_whole(self):
        got = reports([job("fuzz (giong-tls)")], log("error[E0425]: cannot find"))
        self.assertEqual([n for n, _ in got], ["Fuzzing `giong-tls` fails on main"])

    def test_what_failed_before_it_fuzzed_is_not_reported(self):
        self.assertEqual(reports([job("fuzz (giong-tls)", step="Set up job")], SHORT), [])
        self.assertEqual(reports([job("corpora")], SHORT), [])
        self.assertEqual(reports([job("fuzz (giong-tls)", conclusion="cancelled")], SHORT), [])

    def test_an_open_issue_is_not_opened_again(self):
        name = "Fuzzing `giong-tls acme_hello` fails on main"
        ours = {"number": 1, "title": name, "user": BOT}
        got = reports([job("fuzz (giong-tls)")], SHORT, [ours])
        self.assertEqual([n for n, _ in got], ["Fuzzing `giong-tls records` fails on main"])
        # Anybody can write an issue with that title.
        theirs = {"number": 2, "title": name, "user": {"login": "x"}, "author_association": "NONE"}
        self.assertEqual(len(reports([job("fuzz (giong-tls)")], SHORT, [theirs])), 2)


if __name__ == "__main__":
    unittest.main()
