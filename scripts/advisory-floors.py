#!/usr/bin/env python3
"""Fails when a version requirement in a giong crate's Cargo.toml admits a
release that a RustSec advisory marks affected.

`cargo deny check advisories` looks at Cargo.lock, which only giong's own
builds use. A service that depends on giong resolves its own lockfile, and
gets whatever release the requirement admits: `ring = "0.17"` lets it build
with ring 0.17.0, whatever was fixed since. So each requirement of the
published crates (normal and build dependencies, on every target) is checked
against every release published on crates.io that it admits (yanked releases
and pre-releases left out, since cargo does not pick them), and every
advisory of the RustSec database for that crate that is not withdrawn and not
a mere notice (unmaintained ones are left to cargo deny).

    python3 scripts/advisory-floors.py [--db DIR] [--fix] [--summary FILE]

--db: a checkout of github.com/rustsec/advisory-db (default: the one cargo deny
fetched under ~/.cargo/advisory-dbs, else a fresh shallow clone in
target/advisory-db). The releases come from crates.io's sparse index.

--fix: also checks the crates.io packages in Cargo.lock, and repairs what it
can: a requirement is raised to the floor this script names (in the Cargo.toml
that states it), and a locked release an advisory marks affected is updated with
`cargo update -p <crate>@<version>` (to the newest release its requirements
allow). Then everything is checked again; the exit status is that of the second
check. --summary writes what was found and fixed as JSON, for the supply-chain
workflow's pull request (.github/workflows/supply-chain.yml).

An advisory that cannot reach giong (the affected function is never called,
and the requirement cannot be raised without cost to users) goes in
scripts/advisory-floors.allow, one line each: crate, advisory id, reason.
"""
from __future__ import annotations

import argparse
import glob
import json
import os
import re
import subprocess
import sys
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ALLOW = ROOT / "scripts" / "advisory-floors.allow"

# --- versions and requirements (the subset of cargo's semver giong uses) ---

VERSION = re.compile(r"^(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$")


def parse(text: str):
    """(major, minor, patch, pre) with missing parts as None."""
    m = VERSION.match(text.strip())
    if not m:
        raise ValueError(f"not a version: {text!r}")
    major, minor, patch, pre = m.groups()
    return (int(major), None if minor is None else int(minor),
            None if patch is None else int(patch), pre)


def pre_key(pre):
    """Pre-release ordering: a release sorts after its pre-releases."""
    if pre is None:
        return (1,)
    parts = []
    for p in pre.split("."):
        parts.append((0, int(p), "") if p.isdigit() else (1, 0, p))
    return (0, tuple(parts))


def key(v):
    return (v[0], v[1] or 0, v[2] or 0, pre_key(v[3]))


def bounds(op: str, text: str):
    """The comparator as a list of (op, version key) on full versions."""
    major, minor, patch, pre = parse(text)
    lo = (major, minor or 0, patch or 0, pre)
    if op in ("", "^"):
        if major > 0 or minor is None:
            hi = (major + 1, 0, 0, "0")
        elif minor > 0 or patch is None:
            hi = (0, minor + 1, 0, "0")
        else:
            hi = (0, 0, patch + 1, "0")
        return [(">=", key(lo)), ("<", key(hi))]
    if op == "~":
        hi = (major + 1, 0, 0, "0") if minor is None else (major, minor + 1, 0, "0")
        return [(">=", key(lo)), ("<", key(hi))]
    if op == "=":
        if minor is None:
            return [(">=", key(lo)), ("<", key((major + 1, 0, 0, "0")))]
        if patch is None:
            return [(">=", key(lo)), ("<", key((major, minor + 1, 0, "0")))]
        return [("=", key(lo))]
    if op == ">" and (minor is None or patch is None):
        # `>1.2` is `>=1.3.0`
        nxt = (major + 1, 0, 0, None) if minor is None else (major, minor + 1, 0, None)
        return [(">=", key(nxt))]
    if op == "<=" and (minor is None or patch is None):
        nxt = (major + 1, 0, 0, "0") if minor is None else (major, minor + 1, 0, "0")
        return [("<", key(nxt))]
    return [(op, key(lo))]


COMPARATOR = re.compile(r"^\s*(\^|~|=|>=|<=|>|<)?\s*([0-9A-Za-z.+*-]+)\s*$")


def requirement(text: str):
    """A requirement as a list of (op, key) that must all hold."""
    out = []
    for part in text.split(","):
        part = part.strip()
        if part in ("*", ""):
            continue
        m = COMPARATOR.match(part)
        if not m:
            raise ValueError(f"cannot read the requirement {text!r}")
        op, ver = m.group(1) or "", m.group(2)
        ver = re.sub(r"\.\*$", "", ver)
        if ver.endswith("*"):
            ver = ver.rstrip(".*") or "0"
            op = op or "="
        out.extend(bounds(op, ver))
    return out


def satisfies(v, req) -> bool:
    k = key(v)
    for op, b in req:
        if not {"=": k == b, ">": k > b, ">=": k >= b, "<": k < b, "<=": k <= b}[op]:
            return False
    return True


# --- data ---

def advisory_db(arg: str | None) -> Path:
    if arg:
        return Path(arg)
    for d in sorted(glob.glob(os.path.expanduser("~/.cargo/advisory-dbs/*/crates"))):
        return Path(d).parent
    dest = ROOT / "target" / "advisory-db"
    if not (dest / "crates").is_dir():
        subprocess.run(["git", "clone", "--quiet", "--depth", "1",
                        "https://github.com/rustsec/advisory-db.git", str(dest)], check=True)
    return dest


def advisories(db: Path, crate: str):
    for md in sorted((db / "crates" / crate).glob("RUSTSEC-*.md")):
        text = md.read_text(encoding="utf-8")
        m = re.search(r"```toml\n(.*?)\n```", text, re.S)
        if not m:
            continue
        data = tomllib.loads(m.group(1))
        adv = data.get("advisory", {})
        if adv.get("withdrawn") or adv.get("informational") in ("unmaintained", "notice"):
            continue
        title = next((line[2:].strip() for line in text.splitlines() if line.startswith("# ")), "")
        versions = data.get("versions", {})
        safe = [requirement(r) for r in versions.get("patched", []) + versions.get("unaffected", [])]
        yield Advisory(adv.get("id", md.stem), title, safe, str(adv.get("date", "")))


class Advisory(tuple):
    """(id, title, safe ranges, publication date); unpacks as the first three."""

    def __new__(cls, id_, title, safe, date):
        self = super().__new__(cls, (id_, title, safe))
        self.date = date
        return self


def index_path(name: str) -> str:
    n = name.lower()
    if len(n) <= 2:
        return f"{len(n)}/{n}"
    if len(n) == 3:
        return f"3/{n[0]}/{n}"
    return f"{n[:2]}/{n[2:4]}/{n}"


def releases(name: str):
    url = "https://index.crates.io/" + index_path(name)
    with urllib.request.urlopen(url, timeout=30) as r:
        lines = r.read().decode().splitlines()
    out = []
    for line in lines:
        entry = json.loads(line)
        if entry.get("yanked"):
            continue
        try:
            v = parse(entry["vers"])
        except ValueError:
            continue
        if v[3] is None:
            out.append((entry["vers"], v))
    return sorted(out, key=lambda e: key(e[1]))


def allowed():
    out = {}
    if ALLOW.exists():
        for line in ALLOW.read_text().splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                crate, adv, *_ = line.split(None, 2)
                out[(crate, adv)] = line
    return out


def check(db: Path, lock: bool):
    """(problems as text, fixes as dicts, pairs checked, crates)."""
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT, check=True, capture_output=True, text=True).stdout)

    uses = {}  # crate -> list of (package, req)
    manifests = {}  # package -> its Cargo.toml
    for pkg in meta["packages"]:
        manifests[pkg["name"]] = pkg["manifest_path"]
        if pkg.get("publish") == []:
            continue
        for dep in pkg["dependencies"]:
            src = dep.get("source") or ""
            if dep.get("kind") == "dev" or "crates.io" not in src:
                continue
            uses.setdefault(dep["name"], set()).add((pkg["name"], dep["req"]))

    allow = allowed()
    fixes = []
    used_allow = set()
    problems = []
    checked = 0
    cache = {}
    for crate in sorted(uses):
        advs = list(advisories(db, crate))
        if not advs:
            continue
        if crate not in cache:
            cache[crate] = releases(crate)
        for pkg, req_text in sorted(uses[crate]):
            req = requirement(req_text)
            admitted = [(s, v) for s, v in cache[crate] if satisfies(v, req)]
            for adv in advs:
                adv_id, title, safe = adv
                checked += 1
                bad = [s for s, v in admitted if not any(satisfies(v, r) for r in safe)]
                if not bad:
                    continue
                if (crate, adv_id) in allow:
                    used_allow.add((crate, adv_id))
                    continue
                # The floor that leaves out every affected release it admits:
                # the first fixed release after the last affected one (an older
                # fixed release on a back-port branch would let the affected
                # releases above it back in).
                last = next(i for i, (s, _) in enumerate(admitted) if s == bad[-1])
                good = [s for s, v in admitted[last + 1:] if any(satisfies(v, r) for r in safe)]
                fix = f"raise it to {good[0]}" if good else "no release it admits is fixed"
                if good:
                    fixes.append({"kind": "floor", "crate": crate, "package": pkg,
                                  "manifest": manifests[pkg], "req": req_text,
                                  "to": good[0], "advisory": adv_id, "title": title,
                                  "date": adv.date})
                problems.append(
                    f"{pkg}: {crate} = \"{req_text}\" admits {bad[0]}"
                    f"{' to ' + bad[-1] if len(bad) > 1 else ''}, affected by {adv_id} "
                    f"({title}); {fix}")

    stale = sorted(set(allow) - used_allow)
    for crate, adv_id in stale:
        problems.append(f"scripts/advisory-floors.allow: {crate} {adv_id} no longer applies; "
                        "remove the line")

    if lock:
        # What giong's own builds use. cargo deny reports these too; here they
        # are found so that they can be updated.
        locked = tomllib.loads((ROOT / "Cargo.lock").read_text())
        deny = tomllib.loads((ROOT / "deny.toml").read_text())
        ignored = {i if isinstance(i, str) else i.get("id")
                   for i in deny.get("advisories", {}).get("ignore", [])}
        for p in locked.get("package", []):
            if "crates.io" not in (p.get("source") or ""):
                continue
            for adv in advisories(db, p["name"]):
                adv_id, title, safe = adv
                if (p["name"], adv_id) in allow or adv_id in ignored:
                    continue
                if not any(satisfies(parse(p["version"]), r) for r in safe):
                    fixes.append({"kind": "lock", "crate": p["name"], "version": p["version"],
                                  "advisory": adv_id, "title": title, "date": adv.date})
                    problems.append(f"Cargo.lock: {p['name']} {p['version']} is affected by "
                                    f"{adv_id} ({title}); cargo update -p "
                                    f"{p['name']}@{p['version']}")
    return problems, fixes, checked, len(uses)


def raise_floor(fix) -> bool:
    """Rewrites `crate = "req"` or `crate = { version = "req", .. }` (or a
    renamed dependency's `package = "crate"` table) in the manifest."""
    path = Path(fix["manifest"])
    text = path.read_text()
    written = fix["req"].removeprefix("^")
    req = r'"\^?' + re.escape(written) + '"'
    name = re.escape(fix["crate"])
    patterns = [
        re.compile(r'(?m)^(\s*' + name + r'\s*=\s*)' + req),
        re.compile(r'(?m)^(\s*' + name + r'\s*=\s*\{[^}\n]*\bversion\s*=\s*)' + req),
        re.compile(r'(?m)^(\s*[\w-]+\s*=\s*\{[^}\n]*\bpackage\s*=\s*"' + name
                   + r'"[^}\n]*\bversion\s*=\s*)' + req),
        re.compile(r'(?m)^(\s*[\w-]+\s*=\s*\{[^}\n]*\bversion\s*=\s*)' + req
                   + r'(?=[^}\n]*\bpackage\s*=\s*"' + name + '")'),
    ]
    for pat in patterns:
        new, n = pat.subn(lambda m: m.group(1) + '"' + fix["to"] + '"', text)
        if n:
            path.write_text(new)
            return True
    return False


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db")
    ap.add_argument("--fix", action="store_true")
    ap.add_argument("--summary")
    args = ap.parse_args()
    db = advisory_db(args.db)

    problems, fixes, checked, crates = check(db, args.fix)
    print(f"advisory floors: {checked} requirement/advisory pairs checked "
          f"({crates} crates from crates.io, database {db})")
    for p in problems:
        print("  " + p)
    if not args.fix or not problems:
        write_summary(args.summary, fixes, [], problems)
        return 1 if problems else 0

    done = []
    for fix in fixes:
        if fix["kind"] == "floor":
            if raise_floor(fix):
                done.append(fix)
            else:
                print(f"  could not rewrite {fix['crate']} = \"{fix['req']}\" in {fix['manifest']}")
    for fix in fixes:
        if fix["kind"] == "lock":
            r = subprocess.run(["cargo", "update", "--quiet", "-p",
                                f"{fix['crate']}@{fix['version']}"], cwd=ROOT)
            if r.returncode == 0:
                done.append(fix)
    if any(f["kind"] == "floor" for f in done):
        # A raised floor can move the lock too.
        subprocess.run(["cargo", "update", "--quiet", "--workspace"], cwd=ROOT, check=True)

    left, _, _, _ = check(db, True)
    print(f"after --fix: {len(left)} problem(s) left")
    for p in left:
        print("  " + p)
    write_summary(args.summary, fixes, done, left)
    return 1 if left else 0


def write_summary(path, found, fixed, left):
    if path:
        Path(path).write_text(json.dumps({"found": found, "fixed": fixed, "left": left},
                                         indent=2) + "\n")


if __name__ == "__main__":
    sys.exit(main())
