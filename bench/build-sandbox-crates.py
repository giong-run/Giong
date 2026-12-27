#!/usr/bin/env python3
"""How the build sandbox goes with the crates people use: for each crate a new
project with that one dependency, `giong check` in the sandbox and outside it,
and what differs.

    bench/build-sandbox-crates.py GIONG DIR OUT.jsonl top N [NAME ...]
    bench/build-sandbox-crates.py GIONG DIR OUT.jsonl GROUP|all [NAME ...]

`top N` takes those of the N crates with the most downloads of the last 90
days (asked of crates.io) that have a build script or are procedural macros;
the groups are those of build-sandbox-crates.toml, beside this file. NAMEs
pick from either. A line is added to OUT for each crate.

DIR is made, and holds a home directory with cargo's cache, the projects and
two target directories: one for builds in the sandbox, one for builds outside.
It must not be there, or be one that this script made. The target directories
are emptied at the start, when they grow, and when the build script of the crate
at hand did not run because it had run for another line. Programs are not kept
from the network outside the sandbox, so a crate with `outside = false` is built
in the sandbox only. So is one of a group in which nothing was refused; those of
`top` are all built twice, and all are with SURVEY_TWICE=1. Then what the build
scripts said and the files that they left in OUT_DIR are compared, the files line
by line. Where one is not the same, there is a second build outside: a line in
which the two outside differ is the script's own doing, such as the time.

GIONG may be a copy that writes down every refusal, also those that the
command keeps to itself: build-sandbox/every-refusal.patch in bench/results
makes one, and the `all` of each line needs it. Linux, with rustup.
"""
import concurrent.futures
import hashlib
import io
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import time
import tomllib
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
MARK = ".build-sandbox-crates"
SPACE = 1 << 29  # of both target directories, before they are emptied
TWICE = os.environ.get("SURVEY_TWICE") == "1"
LIMIT = int(os.environ.get("SURVEY_LIMIT", "1200"))  # seconds for one build
GIT = ["git", "-c", "user.name=a", "-c", "user.email=a@example.org"]


def get(url):
    for wait in (2, 5, 0):
        try:
            asked = urllib.request.Request(url, headers={"User-Agent": "cargo-crate-survey"})
            return urllib.request.urlopen(asked, timeout=60).read()
        except OSError as e:
            if not wait:
                raise
            print(f"{url}: {e}", file=sys.stderr)
            time.sleep(wait)


def top(most, cache):
    """Name, version, rank and downloads of those with a build script or a macro."""
    if cache.exists():
        return json.loads(cache.read_text())
    listed = []
    for page in range(1, (most + 99) // 100 + 1):
        url = f"https://crates.io/api/v1/crates?sort=recent-downloads&per_page=100&page={page}"
        listed += json.loads(get(url))["crates"]
        time.sleep(1.1)  # what crates.io asks of programs

    def kind(at):
        rank, c = at
        name, version = c["name"], c["max_stable_version"] or c["max_version"]
        whole = get(f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
        files = tarfile.open(fileobj=io.BytesIO(whole), mode="r:gz")
        root = f"{name}-{version}/"
        m = tomllib.loads(files.extractfile(root + "Cargo.toml").read().decode())
        script = m["package"].get("build", root + "build.rs" in files.getnames())
        lib = m.get("lib", {})
        a_macro = lib.get("proc-macro") or lib.get("proc_macro")
        if script or a_macro:
            return {"name": name, "version": version, "rank": rank,
                    "downloads_90_days": c["recent_downloads"]}

    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        found = [k for k in pool.map(kind, enumerate(listed[:most], 1)) if k]
    cache.write_text(json.dumps(found))
    return found


def cases(which, dir):
    table = tomllib.loads((HERE / "build-sandbox-crates.toml").read_text())
    uses = table.pop("uses")
    if which.isdigit():
        for c in top(int(which), dir / f"top-{which}.json"):
            use = uses.get(c["name"], {})
            deps = use.get("deps") or {c["name"]: "=" + c["version"]}
            yield dict(use, **c, group="top", deps=deps)
        return
    for group, crates in table.items():
        if which in (group, "all"):
            for name, c in crates.items():
                yield dict({"deps": {name: "*"}}, **c, name=name, group=group)


class Survey:
    def __init__(self, giong, dir):
        self.dir = dir
        self.home, self.projects = dir / "home", dir / "home" / "p"
        if dir.exists() and not (dir / MARK).exists():
            sys.exit(f"{dir} is there, and not from this script")
        bin = self.home / ".cargo" / "bin"
        bin.mkdir(parents=True, exist_ok=True)
        self.projects.mkdir(exist_ok=True)
        (dir / MARK).touch()
        rustup = os.path.realpath(shutil.which("rustup"))
        toolchains = os.environ.get("RUSTUP_HOME") or os.path.expanduser("~/.rustup")
        for name in ["rustup", "cargo", "rustc", "rustdoc", "cargo-clippy", "clippy-driver",
                     "cargo-fmt", "rustfmt"]:
            if not (bin / name).exists():
                if name == "rustup":
                    shutil.copy2(rustup, bin / name)
                else:
                    os.link(bin / "rustup", bin / name)
        # What a stopped run built says nothing in this one.
        self.empty()
        # A copy, since a build in the sandbox ends when its giong is replaced.
        self.giong = str(dir / f"giong-{os.getpid()}")
        for old in dir.glob("giong-*"):
            old.unlink()
        shutil.copy2(giong, self.giong)
        # A home and an environment like a developer's, with nothing of this one's.
        (self.home / ".cargo" / "config.toml").write_text("[net]\nretry = 3\n")
        kept = lambda what: {k: v for k, v in os.environ.items() if re.search(what, k, re.I)}
        self.env = kept("^LANG|^USER$|CARGO_BUILD_JOBS")
        self.env |= {
            "HOME": str(self.home), "CARGO_HOME": str(self.home / ".cargo"),
            "RUSTUP_HOME": toolchains, "PATH": f"{bin}:/usr/local/bin:/usr/bin:/bin",
            "GIONG_STORE": "off", "CARGO_INCREMENTAL": "0", "CARGO_PROFILE_DEV_DEBUG": "0",
            "CARGO_TERM_COLOR": "never", "SSH_AUTH_SOCK": "/tmp/no-agent",
            "GITHUB_TOKEN": "not-a-token", "TERM": "dumb",
        }
        # What cargo needs to download, where there is a proxy.
        self.online = kept("PROXY|CERT|CAINFO") | self.env

    def target(self, on):
        # As long as each other: a path in a compiled file moves nothing.
        return self.home / ("target-box" if on else "target-out")

    def project(self, c, within=None):
        """Writes the project of a case; `within` a workspace, as a member."""
        slug = re.sub(r"\W+", "-", c["name"])
        p = (within or self.projects) / slug
        shutil.rmtree(p, ignore_errors=True)
        (p / "src").mkdir(parents=True)

        def table(name, deps):
            lines = [f"[{name}]"] if deps else []
            for k, v in deps.items():
                v = {"version": v} if isinstance(v, str) else v
                each = ", ".join(f"{a} = {json.dumps(b)}" for a, b in v.items())
                lines.append(f"{k} = {{ {each} }}")
            return "\n".join(lines) + "\n"

        manifest = f'[package]\nname = "survey-{slug}"\nversion = "0.1.0"\nedition = "2021"\n'
        manifest += table("dependencies", c["deps"])
        manifest += table("build-dependencies", c.get("build-deps", {}))
        manifest += c.get("manifest", "") + ("" if within else "[workspace]\n")
        (p / "Cargo.toml").write_text(manifest)
        files = {"src/main.rs": c.get("main", "fn main() {}\n"), ".gitignore": "/target\n"}
        if "build" in c:
            files["build.rs"] = c["build"]
        for name, text in (files | c.get("files", {})).items():
            (p / name).parent.mkdir(parents=True, exist_ok=True)
            (p / name).write_text(text)
        if not within:
            self.commit(p)
        return p

    def commit(self, p):
        for args in (["init", "-q"], ["add", "-A"], ["commit", "-qm", "first"], ["tag", "v0.1.0"]):
            subprocess.run([*GIT, *args], cwd=p, env=self.env, check=True)

    def metadata(self, p, *args):
        run = subprocess.run(["cargo", "metadata", "--format-version=1", *args], cwd=p,
                             env=self.online, capture_output=True, text=True)
        return json.loads(run.stdout) if run.returncode == 0 else None

    def build(self, c, p, on, *more):
        target = self.target(on)
        target.mkdir(exist_ok=True)
        notes = target / "giong-all.jsonl"
        notes.unlink(missing_ok=True)
        env = dict(self.env, CARGO_TARGET_DIR=str(target), **c.get("env", {}))
        verb = "test" if c.get("test") else "check"
        args = [self.giong, verb, "--sandbox" if on else "--no-sandbox"]
        args = os.environ.get("SURVEY_UNDER", "").split() + args + list(more)
        begun = time.time()
        run = subprocess.Popen(args, cwd=p, env=env, stdin=subprocess.DEVNULL, text=True,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                               errors="replace", start_new_session=True)
        try:
            said, _ = run.communicate(timeout=LIMIT)
        except subprocess.TimeoutExpired:
            os.killpg(run.pid, signal.SIGKILL)
            said = run.communicate()[0] + f"\nerror: stopped after {LIMIT} s"
        except BaseException:
            os.killpg(run.pid, signal.SIGKILL)
            raise
        logs = self.dir / "logs"
        logs.mkdir(exist_ok=True)
        (logs / f"{p.name}-{'on' if on else 'off'}.txt").write_text(said)
        result = {"ok": run.returncode == 0, "seconds": round(time.time() - begun, 1)}
        if not result["ok"]:
            said = said.replace(str(self.home), "~")
            wrong = [x for x in said.splitlines() if re.match(r"\s*(error|- |thread .main)", x)]
            result["said"] = "\n".join(wrong or said.splitlines()[-12:])[:1500]
        heard = notes.read_text().splitlines() if notes.exists() else []
        heard = [json.loads(x) for x in heard]
        return result, heard, begun

    def scripts(self, on, since):
        """What each build script that ran since then told cargo, the names of
        the files that it left behind, and the lines of each file."""
        root, out = str(self.target(on)).encode(), {}

        def plain(x):
            # Also with the way round that giong makes of a library directory.
            x = x.replace(root, b"TARGET").replace(root.replace(b"/", b"/../", 1), b"TARGET")
            return re.sub(rb"giong-sandbox/p?\d+", b"PRIVATE", x)

        for f in (self.target(on) / "debug" / "build").glob("*/output"):
            if f.stat().st_mtime < since:
                continue
            text = plain(f.read_bytes().replace(b"=/../", b"=/")).decode(errors="replace")
            made = sorted((f.parent / "out").rglob("*"))
            files = {}
            for x in made:
                if x.is_file() and not x.is_symlink():
                    lines = plain(x.read_bytes()).splitlines()
                    if any(b"\0" in each for each in lines):  # not a text
                        lines = [hashlib.sha256(b"\n".join(lines)).hexdigest().encode()]
                    files[str(x.relative_to(f.parent))] = lines
            names = [str(x.relative_to(f.parent)) for x in made]
            out[f.parent.name] = (sorted(set(text.splitlines())), names, files)
        return out

    def outside(self, c, p, begun, *more):
        """Builds the project outside the sandbox too. Gives how that went, how
        what the build scripts said and left differs from the build in the
        sandbox that began at `begun`, and what became of their files."""
        a = self.scripts(True, begun)
        off, _, begun = self.build(c, p, False, *more)
        b = again = self.scripts(False, begun)
        both = [(k, f) for k in a.keys() & b.keys() for f in a[k][2].keys() & b[k][2].keys()]
        if any(a[k][2][f] != b[k][2][f] for k, f in both):
            shutil.rmtree(self.target(False))
            _, _, begun = self.build(c, p, False, *more)
            again = self.scripts(False, begun)
        differs = [{"script": k, "only_in": sorted(set(a[k][i]) - set(b[k][i]))[:12],
                    "only_out": sorted(set(b[k][i]) - set(a[k][i]))[:12]}
                   for k in a.keys() & b.keys() for i in (0, 1) if a[k][i] != b[k][i]]
        files = {k: {"compared": 0} for k in sorted(a.keys() & b.keys())}
        for k, f in sorted(both):
            files[k]["compared"] += 1
            if a[k][2][f] != b[k][2][f]:
                third = again.get(k, b[k])[2].get(f, b[k][2][f])
                ours = self.lines(a[k][2][f], b[k][2][f], third)
                text = lambda x: x.decode(errors="replace")[:300]
                files[k].setdefault("differ" if ours else "its_own", {})[f] = \
                    [[text(x), text(y)] for x, y in ours[:12]]
        return off, differs, files

    @staticmethod
    def lines(a, b, again):
        """The lines of a file that are others in the sandbox (`a`) than outside
        (`b`), as pairs, without those in which it is not the same twice outside."""
        if len(a) == len(b) == len(again):
            return [(x, y) for x, y, z in zip(a, b, again) if x != y and y == z]
        ours = [(x, b"") for x in a if x not in b and x not in again]
        return ours + [(b"", x) for x in b if x in again and x not in a]

    def about(self, c, meta):
        said = {}
        if meta:
            of = [x for x in meta["packages"] if x["name"] == c.get("crate", c["name"])]
            kinds = {k for x in of for t in x["targets"] for k in t["kind"]}
            said["version"] = of[0]["version"] if of else None
            said |= {"build_script": "custom-build" in kinds, "macro": "proc-macro" in kinds}
        said["asks"] = {k: c[k] for k in ("deps", "build-deps", "env", "test") if k in c}
        said["uses_it"] = "main" in c or "build" in c
        return said

    def together(self, many):
        """Builds cases as the members of one workspace, in which each crate
        they share is built once. Gives the lines of those that built with
        nothing refused to any crate they use; the others are for `one`."""
        w = self.projects / "together"
        shutil.rmtree(w, ignore_errors=True)
        w.mkdir()
        members = [self.project(c, w).name for c in many]
        (w / "Cargo.toml").write_text(
            f'[workspace]\nresolver = "2"\nmembers = {json.dumps(members)}\n')
        meta = self.metadata(w)
        if not meta:  # two crates that link the same library, say
            if len(many) == 1:
                return
            half = len(many) // 2
            yield from self.together(many[:half])
            yield from self.together(many[half:])
            return
        self.commit(w)
        twice = TWICE or many[0]["group"] == "top"
        on, heard, begun = self.build({"name": "together"}, w, True, "--", "--keep-going")
        differs, files = [], {}
        if twice:
            _, differs, files = self.outside({"name": "together"}, w, begun, "--", "--keep-going")
        names = {x["id"]: f"{x['name']} {x['version']}" for x in meta["packages"]}
        uses = {n["id"]: n["dependencies"] for n in meta["resolve"]["nodes"]}
        heard_of, dropped = {}, False
        for h in heard:
            heard_of.setdefault(h["crate"], []).append(h)
        for c in many:
            slug = re.sub(r"\W+", "-", c["name"])
            todo = [i for i, n in names.items() if n == f"survey-{slug} 0.1.0"]
            built = [h for h in heard_of.get(names[todo[0]], []) if h["kind"] == "compiler"]
            seen = set()
            while todo:
                i = todo.pop()
                if i not in seen:
                    seen.add(i)
                    todo += uses[i]
            of = [h for i in seen for h in heard_of.get(names[i], [])]
            its = {names[i].rsplit(" ", 1)[0] for i in seen}
            other = [d for d in differs if d["script"].rsplit("-", 1)[0] in its]
            if not built or other or any(h["all"] or not h["ok"] for h in of):
                dropped = True
                continue
            line = {"crate": c["name"], "group": c["group"]}
            line |= {k: c[k] for k in ("rank", "downloads_90_days") if k in c}
            line |= self.about(c, meta)
            line |= {"on": {"ok": True, "with": len(many) - 1}}
            if twice:
                line |= {"off": {"ok": True, "with": len(many) - 1}, "differs": []}
                line["files"] = {k: v for k, v in files.items() if k.rsplit("-", 1)[0] in its}
            line["ran"] = sorted({h["crate"] for h in of if h["kind"] == "script"})
            if self.missed(c, line):
                dropped = True
                continue
            yield line | {"all": []}
        # What was refused to a crate they share is told when it is built again.
        self.empty() if dropped else self.tidy()

    def missed(self, c, line):
        """Whether the crate's own build script did not run in a build that went
        well: cargo had run it before."""
        own = {x.rsplit(" ", 1)[0] for x in line["ran"]}
        return line["on"]["ok"] and line.get("build_script") and \
            c.get("crate", c["name"]) not in own

    def empty(self):
        for t in (True, False):
            shutil.rmtree(self.target(t), ignore_errors=True)

    def tidy(self):
        size = subprocess.run(["du", "-sbc", self.target(True), self.target(False)],
                              capture_output=True, text=True).stdout.split()
        if int(size[-2]) > SPACE:
            self.empty()

    def one(self, c):
        p = self.project(c)
        self.metadata(p)  # downloads
        on, heard, begun = self.build(c, p, True)
        line = {"crate": c["name"], "group": c["group"]}
        line |= {k: c[k] for k in ("rank", "downloads_90_days") if k in c}
        line |= self.about(c, self.metadata(p, "--offline"))
        line["on"] = on
        heard_no = any(h["all"] for h in heard)
        needed = TWICE or c["group"] == "top" or heard_no or not on["ok"]
        if c.get("outside", True) and needed:
            before = {x.name for x in self.home.iterdir()}
            line["off"], differs, files = self.outside(c, p, begun)
            line["left_in_home"] = sorted(x.name for x in self.home.iterdir()
                                          if x.name not in before | {"target-out", ".giong"})
            for x in line["left_in_home"]:
                f = self.home / x
                shutil.rmtree(f) if f.is_dir() else f.unlink()
            line |= {"differs": differs, "files": files}
        tidy = lambda s: s.replace(str(self.home), "~")
        line["ran"] = sorted({h["crate"] for h in heard if h["kind"] == "script"})
        line["all"] = [
            {"by": h["crate"], "as": h["kind"], "ok": h["ok"], "fails": r["fails"],
             "macro": r["by"], "what": tidy(r["what"])}
            for h in heard for r in h["all"]]
        self.tidy()
        shutil.rmtree(p, ignore_errors=True)
        return line


def main():
    giong, dir, out, which = sys.argv[1:5]
    signal.signal(signal.SIGTERM, lambda *_: sys.exit("stopped"))
    names = sys.argv[5:]
    if which == "top":
        which = names.pop(0)
    survey = Survey(giong, pathlib.Path(dir).absolute())
    out = pathlib.Path(out)
    before = out.read_text().splitlines() if out.exists() and not names else []
    done = {json.loads(x)["crate"] for x in before}
    todo = [c for c in cases(which, survey.dir)
            if (c["name"] in names if names else c["name"] not in done)]

    def write(line):
        with out.open("a") as f:
            print(json.dumps(line), file=f)
        off = line.get("off")
        print(line["crate"], line.get("version"), "in:", line["on"]["ok"],
              "out:", off and off["ok"], len(line["all"]), "refused", flush=True)

    # What needs a variable, a link or a build of its own is built alone.
    many = [c for c in todo if not {"env", "test", "alone"} & c.keys()]
    for i in range(0, len(many), 25):
        for line in survey.together(many[i:i + 25]):
            done.add(line["crate"])
            write(line)
    for c in todo:
        if c["name"] not in done:
            line = survey.one(c)
            if survey.missed(c, line):
                survey.empty()
                line = survey.one(c)
            write(line)


if __name__ == "__main__":
    main()
