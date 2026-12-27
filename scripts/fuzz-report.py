#!/usr/bin/env python3
"""Opens an issue for each fuzz target that failed on main or on a release's pull request.

    GITHUB_TOKEN=... scripts/fuzz-report.py --run ID [--attempt K] [--repo OWNER/NAME] [--dry-run]

A short run after a merge and the nightly run have no pull request, and a release's has no
author, so nobody is told when one fails. The `report` job of .github/workflows/fuzz.yml runs this: an issue labelled
`fuzz-failure` for each target, with what it printed and the input that caused it. A target
whose issue is still open gets no second one. A job that failed before it fuzzed (a
download, say) is not reported.

Tests: scripts/test_fuzz_report.py.
"""
import argparse
import importlib.util
import os
import pathlib
import re
import sys

_spec = importlib.util.spec_from_file_location("ci_gate", pathlib.Path(__file__).with_name("ci-gate.py"))
ci_gate = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ci_gate)

LABEL = "fuzz-failure"
JOB = re.compile(r"fuzz \(([\w-]+)(?: ([\w-]+))?\)")
FAILED = re.compile(r"##\[error\]fuzz targets of \S+ that failed: (.+)")
FAULT = re.compile(r"panicked at|ERROR: (libFuzzer|\w+Sanitizer)")


def lines_of(log):
    return [ci_gate.LOG_PREFIX.sub("", line) for line in log.splitlines()]


def targets(job, log):
    """[(crate, target)] that failed in `job`; empty when it failed for something else."""
    m = JOB.fullmatch(job["name"])
    if not m or job.get("conclusion") != "failure" or not any(
            s["name"] == "Fuzz" and s.get("conclusion") == "failure" for s in job.get("steps") or []):
        return []
    if m.group(2):
        return [(m.group(1), m.group(2))]
    named = [f for f in map(FAILED.match, lines_of(log)) if f]
    # The crate did not build, or the script ended early: the crate as a whole.
    return [(m.group(1), t) for t in named[-1].group(1).split()] if named else [(m.group(1), None)]


def excerpt(log, target):
    """The first fault `target` printed, and its input."""
    lines = lines_of(log)
    start = f"=== {target} failed"
    if start in lines:
        lines = lines[lines.index(start) + 1:]
        lines = lines[:next((i for i, x in enumerate(lines) if x.startswith("=== ")), len(lines))]
    at = next((i for i, x in enumerate(lines) if FAULT.search(x)), None)
    if at is None:
        return "(see the job's log)"
    out = lines[at:at + 8]
    out += [x for x in lines[at + 8:] if x.startswith(("SUMMARY: ", "Base64: "))][:2]
    return "\n".join(x[:1000].replace("```", "~~~") for x in out)


def title(crate, target):
    return f"Fuzzing `{crate} {target}` fails on main" if target else f"Fuzzing `{crate}` fails on main"


def reports(run_url, where, jobs, log_of, issues):
    """[(title, body)] of the issues to open."""
    known = {i["title"] for i in issues if "pull_request" not in i and ci_gate.trusted(i)}
    out = {}
    for job in jobs:
        if job.get("conclusion") != "failure" or not JOB.fullmatch(job["name"]):
            continue
        log = log_of(job)
        for crate, target in targets(job, log):
            name = title(crate, target)
            if name in known or name in out:
                continue
            out[name] = (
                f"[{job['name']}]({job.get('html_url') or run_url}) failed on {where}:\n\n"
                f"```\n{excerpt(log, target)}\n```\n\n"
                "The input is in the run's artifacts, and above in base64 when it is short. It may have "
                "been there before the last merge: what a short run finds is chance. Give the "
                "fix a test with the input, and `Fixes` this issue. While it is open, no other failure of "
                "this target is reported.\n")
    return list(out.items())


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--run", required=True)
    p.add_argument("--attempt", default="1")
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "giong-run/Giong"))
    p.add_argument("--dry-run", action="store_true", help="print the issues, open none")
    args = p.parse_args()
    api = ci_gate.Api(args.repo, os.environ.get("GITHUB_TOKEN"))
    run = api.call("GET", f"actions/runs/{args.run}")
    found = reports(run["html_url"], f"{run['head_branch']} at {run['head_sha']}", api.jobs(args.run, args.attempt),
                    lambda job: api.log(job["id"]), api.open_issues(LABEL))
    for name, body in found:
        if args.dry_run:
            print(f"{name}\n\n{body}")
            continue
        made = api.call("POST", "issues", {"title": name, "body": body, "labels": [LABEL]})
        print(f"opened issue #{made['number']}: {name}")
    if not found:
        print("nothing to report: no target failed, or each has an open issue")


if __name__ == "__main__":
    sys.exit(main())
