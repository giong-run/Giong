#!/usr/bin/env python3
"""Opens the pull request for what `advisory-floors.py --fix` repaired.

    python3 scripts/advisory-pr.py SUMMARY.json [--dispatch-ci]

Run by .github/workflows/supply-chain.yml after the fix, in a checkout whose
working tree holds the repaired Cargo.toml files and Cargo.lock. It commits
them on `advisory/<ids>` with a changelog.d entry when a published requirement
was raised (users see that; a Cargo.lock update is giong's own build only),
pushes, opens the pull request labelled `supply-chain`, and with --dispatch-ci
starts CI on the branch (events caused by GITHUB_TOKEN start no other
workflow; ci.yml then posts the "CI gate" status itself, as for a release pull
request). A branch that already exists means the pull request for the same
advisories is open: nothing is done.

The aim is the time from an advisory to a fix that can merge: the workflow runs
every 15 minutes, and the pull request says when the advisory was published and
when it was found.
"""
from __future__ import annotations

import argparse
import datetime
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(*cmd, check=True, capture=True):
    r = subprocess.run(cmd, cwd=ROOT, check=check, text=True,
                       capture_output=capture)
    return r.stdout.strip() if capture else ""


def describe(fix) -> str:
    if fix["kind"] == "floor":
        return (f"**{fix['package']}**: `{fix['crate']}` requirement {fix['req']} raised to "
                f"{fix['to']} ({fix['advisory']}: {fix['title']})")
    return (f"Cargo.lock: `{fix['crate']}` {fix['version']} updated "
            f"({fix['advisory']}: {fix['title']})")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("summary")
    ap.add_argument("--dispatch-ci", action="store_true")
    args = ap.parse_args()
    summary = json.loads(Path(args.summary).read_text())
    fixed = summary["fixed"]
    if not fixed:
        print("nothing was fixed")
        return 0
    if not run("git", "status", "--porcelain"):
        print("the fix changed no file")
        return 0

    ids = sorted({f["advisory"] for f in fixed})
    branch = "advisory/" + "-".join(i.lower() for i in ids)[:180]
    if run("git", "ls-remote", "--heads", "origin", branch):
        print(f"{branch} exists: its pull request is open")
        return 0

    floors = [f for f in fixed if f["kind"] == "floor"]
    if floors:
        lines = "\n".join(
            f"- **{f['package']}**: the `{f['crate']}` requirement is {f['to']} (was "
            f"{f['req'].lstrip('^')}, which admitted releases affected by {f['advisory']}: "
            f"{f['title']})." for f in floors)
        (ROOT / "changelog.d" / f"{ids[0].lower()}.md").write_text(
            "### Security\n\n" + lines + "\n")

    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    published = sorted({f"{f['advisory']} published {f['date']}" for f in fixed})
    title = f"fix(deps): {', '.join(ids)}"
    if len(title) > 72:
        title = f"fix(deps): {ids[0]} and {len(ids) - 1} more advisories"
    body = "\n".join([
        "Opened by the supply-chain workflow, which checks RustSec every 15 minutes, "
        "after `scripts/advisory-floors.py --fix` repaired what follows.",
        "",
        *(f"- {describe(f)}" for f in fixed),
        "",
        f"Found and fixed: {now}. " + "; ".join(published) + " (RustSec dates are days).",
        "",
        "Left unfixed: " + ("none." if not summary["left"] else ""),
        *(f"- {p}" for p in summary["left"]),
        "",
        "## Before merging",
        "",
        "- [ ] CI is green (started on the branch by the workflow)",
        "- [ ] If the advisory names a function giong calls, a test that would have caught it",
    ])

    run("git", "switch", "-c", branch)
    run("git", "add", "-A", "Cargo.lock", "changelog.d", *sorted({
        str(Path(f["manifest"]).relative_to(ROOT)) for f in floors}))
    run("git", "commit", "-q", "-m", title, "-m", "\n".join(describe(f) for f in fixed))
    run("git", "push", "-u", "origin", branch, capture=False)
    run("gh", "label", "create", "supply-chain", "--color", "B60205",
        "--description", "A RustSec advisory applies to the workspace", check=False)
    url = run("gh", "pr", "create", "--base", "main", "--head", branch, "--title", title,
              "--label", "supply-chain", "--body", body)
    print("opened", url)
    if args.dispatch_ci:
        run("gh", "workflow", "run", "ci.yml", "--ref", branch)
        print("started CI on", branch)
    return 0


if __name__ == "__main__":
    sys.exit(main())
