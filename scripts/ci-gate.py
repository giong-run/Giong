#!/usr/bin/env python3
"""The CI gate: one commit status, "CI gate", that says whether a run of CI passed, and
that reruns only the jobs that failed for a reason outside the code.

    python3 scripts/ci-gate.py requested --run-id N
    python3 scripts/ci-gate.py completed --run-id N --attempt K
    python3 scripts/ci-gate.py watch
    python3 scripts/ci-gate.py turn --run-id N
    python3 scripts/ci-gate.py classify --jobs JOBS.json [--annotations DIR] [--logs DIR]
        [--attempt K] [--flakes FILE] [--open-issues N,N]

.github/workflows/ci-gate.yml runs the first two when a run of CI starts and when it
ends, .github/workflows/queue-watch.yml `watch` while the merge queue tests anything, and
the `plan` job of a dispatched run of CI `turn` before the run takes its machines.
`classify` reads saved API answers and prints the decision, for the tests in
scripts/test_ci_gate.py and for looking at a past run by hand.

Why: GitHub's merge queue removes a pull request as soon as a required check fails, and
starts every group behind it again, and "Re-run failed jobs" only exists once a run has
ended, by which time the queue has moved on. One mirror that resets a connection used to
cost a whole queue run (three of them for release 1.4.1 on 2026-11-23). With this status
as the only required check, the queue waits while the gate reruns the failed jobs of the
same run, and only those (GitHub reruns the jobs that depend on them too, such as
`all-checks`); the jobs that passed keep their result.

What counts as outside the code, and so is rerun, at most twice per run:
  - a failed step whose name starts with "net: " (a download, an apt install, a cache:
    every such step goes through scripts/ci-net.sh or .github/actions/apt-install), or
    one of GitHub's own setup steps (checkout, the toolchain, caches, artifacts);
  - a job the runner lost (GitHub's annotation says it received a shutdown signal or
    lost communication), or that never got a runner;
  - a job that ran out of time inside such a step;
  - once, a job that ran out of time while cargo still compiled, before its step ran a test.
    That is a slow machine: on 2026-12-26 one took 10 min 40 s for a clippy that takes others
    2 min 20 s, and threw a pull request out twice. With a test under way it may be a hang.

Everything else fails the gate at once: a test, a lint, a build, and a job that ran out
of time anywhere else (a hang is a bug). A failing test is never rerun to make it pass
(CONTRIBUTING.md), with one exception, the one the project's rules make: a known flake
that has an open issue with a fix on the way. When every failing test of every failed job
is such a flake, the failed jobs are rerun once, and the run's summary and the status name
the issue.

The list of known flakes is the open issues labelled `known-flake` (Workflow v3): each has
one line `flaky-test: NAME-REGEX` per test in its body. Closing the issue, as the merge of
its fix does, takes the test off the list. Only issues opened by the repository's members
or by this gate count. The lines of .github/known-flakes.txt, the list before v3, still
count while they are there.

When a test that is not on the list fails a merge-queue run, the gate opens an issue with
the evidence (the run, the jobs, the test's output, the pull request being tested), labelled
`queue-failure`, or adds a comment to the open issue that already names the test. That
decides nothing: whoever owns the ejected pull request reads it and either fixes the pull
request and closes the issue, or, when the failure is not the change's, adds the label
`known-flake` and enqueues again.

`watch` looks at the merge-queue runs that are going on, all of them in one job, once a
minute, and stops those that nothing can come of:
  - a job failed that fails the gate whatever the others do. The gate says so at once, which
    takes the pull request out of the queue and starts the groups behind it again, reports
    the test, and cancels what is left of the run. Before, the rest ran on, a median of 28
    minutes (docs/WORKFLOW.md), with everything behind it built on a change that was out;
  - its group is gone: the queue made another one after a failure ahead of it, or somebody
    took the pull request out.
Either is acted on when two looks agree: GitHub shows a job as failed before all its log
is there. A job that ran out of time, a lost runner, a network step and a known flake wait
for the end of the run, which may rerun them. Runs on pull requests, on `main` and
dispatched ones are never cancelled here, and no other workflow's.

`turn` makes a run of CI that somebody dispatched on a branch wait until the merge queue does
not need the runners: they are shared, GitHub hands them out in the order of asking, and a
full run asks for all of them. It returns when every queue run going on has started its last
wave of Linux jobs (the tests, which wait for the build) and none waits for a runner, and no
run dispatched earlier is still going on; and after an hour whatever goes on, so that a busy
queue only delays a dispatched run. It decides nothing about any run.

The jobs that only collect others' results (`all-checks`, `fallback`, `tsan`, `miri`, the
macOS and Windows `*-checks`) fail with them and are rerun with them; they decide nothing
here.
"""
import argparse
import calendar
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONTEXT = "CI gate"
# Attempts of one run, the first included: two reruns.
MAX_ATTEMPTS = 3
# Seconds between two looks of `watch`, and how long one job of it lasts at most.
LOOK = 60
WATCH = 5 * 3600
# Seconds a dispatched run waits at most for its `turn`, and between two of its looks: GitHub
# allows a token so many requests an hour (5,000 on 2026-12-24), which the gate needs too.
TURN = 3600
TURN_LOOK = 180
# Seconds after which a run that has not ended is not waited for: no run lasts so long, and
# GitHub leaves some as "queued" for good (one of 2026-12-07 still was on 2026-12-24).
STALE = 6 * 3600

# Steps that GitHub or an action runs to set a job up or tear it down. A failure there
# is the platform's (a git fetch, a toolchain download, the cache or artifact service).
SETUP_STEPS = (
    "net: ",
    "Set up job",
    "Complete job",
    "Initialize containers",
    "Stop containers",
    "Run actions/checkout@",
    "Post Run actions/checkout@",
    "Run actions/cache@",
    "Post Run actions/cache@",
    "Run actions/cache/restore@",
    "Run actions/cache/save@",
    "Run actions/download-artifact@",
    "Run actions/upload-artifact@",
    "Run actions/setup-go@",
    "Post Run actions/setup-go@",
    "Run dtolnay/rust-toolchain@",
    "Run taiki-e/install-action@",
)

# Steps that only fail because a job they wait for failed: the aggregating jobs, and the
# first step of `test`, which checks that `plan` and `build` passed.
NEEDS_STEPS = (
    "Run jq -r 'to_entries",
    'Run test "',
    "The plan and the build must have succeeded",
)

TIMED_OUT = "exceeded the maximum execution time"
RUNNER_LOST = (
    "received a shutdown signal",
    "lost communication with the server",
    "runner has received",
    "did not respond",
    "could not be started",
)

# A libtest summary: "failures:" then one indented name per line.
LOG_PREFIX = re.compile(r"^\d{4}-\d\d-\d\dT[\d:.]+Z ")
FAILURE_NAME = re.compile(r"^    (\S+)$")
# The progress line of a failed test, under --quiet and without it.
PROGRESS_FAILED = re.compile(r"^(?:test )?([\w:]+)(?: - should panic)?(?: --- | \.\.\. )FAILED\s*$")


# What scripts/ci-watch.py says of a test that never ended: libtest lists only those that did.
HUNG = re.compile(r"^ci-watch: hung test: (\S+)$")


def step_kind(name):
    if name.startswith(NEEDS_STEPS):
        return "needs"
    if name.startswith(SETUP_STEPS):
        return "infra"
    return "code"


def failed_tests(log):
    """The names libtest listed under "failures:" (each suite prints the list once with
    its output and once without; a name is kept once), and those of its progress lines.
    The `kernels` jobs keep only the progress lines: the list of a test that failed inside
    the virtual machine never reaches the log, and until 2026-12-22 a known flake was no
    known flake there (#1084 ejected two pull requests). A test that hung is one too."""
    names = []
    listing = False
    for raw in log.splitlines():
        line = LOG_PREFIX.sub("", raw)
        m = PROGRESS_FAILED.match(line) or HUNG.match(line)
        if m and m.group(1) not in names:
            names.append(m.group(1))
        if line.strip() == "failures:":
            listing = True
            continue
        if listing:
            m = FAILURE_NAME.match(line)
            if m and not line.strip().startswith("----"):
                if m.group(1) not in names:
                    names.append(m.group(1))
                continue
            listing = False
    return names


def read_flakes(path):
    """`.github/known-flakes.txt`: lines `ISSUE TEST-NAME-REGEX`, # starts a comment."""
    flakes = []
    try:
        text = Path(path).read_text()
    except FileNotFoundError:
        return flakes
    for line in text.splitlines():
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        issue, pattern = line.split(None, 1)
        flakes.append((int(issue), re.compile(pattern)))
    return flakes


def classify_job(job, annotations):
    """("needs" | "infra" | "code", why) for a job that did not succeed."""
    steps = job.get("steps") or []
    bad = [s for s in steps if s.get("conclusion") == "failure"]
    if bad:
        kinds = [(step_kind(s["name"]), s["name"]) for s in bad]
        code = [n for k, n in kinds if k == "code"]
        if code:
            return "code", f"step failed: {code[0]}"
        infra = [n for k, n in kinds if k == "infra"]
        if infra:
            return "infra", f"setup or network step failed: {infra[0]}"
        return "needs", "a job it waits for failed"
    if any(TIMED_OUT in a for a in annotations):
        stopped = [s for s in steps if s.get("conclusion") == "cancelled"]
        if stopped and step_kind(stopped[0]["name"]) == "infra":
            return "infra", f"ran out of time in a network step: {stopped[0]['name']}"
        where = stopped[0]["name"] if stopped else "an unknown step"
        return "code", f"ran out of time in {where} (a hang is a bug)"
    if any(lost in a for a in annotations for lost in RUNNER_LOST):
        return "infra", "the runner was lost"
    if not steps:
        return "infra", "never got a runner"
    return "code", "stopped without a failed step or a known reason"


def still_compiling(log):
    """Whether the step that GitHub stopped at the job's time limit was only building."""
    before = log.split("##[error]The operation was canceled.")[0]
    step = re.sub(r"\x1b\[[0-9;]*m", "", before.rsplit("##[group]Run ", 1)[-1])
    return bool(re.search(r" Compiling \S+ v\d", step)) and not re.search(
        r"^\S+ (\s*Running |running \d+ tests?$|.*has been running for over)", step, re.M)


def decide(jobs, attempt, annotations_of, log_of, flakes, issue_open):
    """What to do with a failed run: ("rerun" | "fail", summary, rows).

    annotations_of(job) and log_of(job) fetch what they name; issue_open(n) says whether
    issue n is open. rows are (job name, kind, why) for the summary."""
    rows = []
    code, infra = [], []
    for job in jobs:
        if job.get("conclusion") in (None, "success", "skipped", "neutral"):
            continue
        annotations = annotations_of(job)
        kind, why = classify_job(job, annotations)
        if (kind == "code" and attempt == 1 and job["conclusion"] == "cancelled"
                and any(TIMED_OUT in a for a in annotations) and still_compiling(log_of(job))):
            kind, why = "infra", "ran out of time while compiling: a slow machine"
        rows.append([job["name"], kind, why])
        if kind == "code":
            code.append((job, rows[-1]))
        elif kind == "infra":
            infra.append(job)
    if code:
        if attempt > 1:
            return "fail", "failed: " + ", ".join(r[0] for _, r in code), rows
        # A known flake, once: every failing test of every such job is listed and open.
        issues = set()
        for job, row in code:
            names = failed_tests(log_of(job))
            if not names:
                return "fail", f"failed: {row[0]}", rows
            for name in names:
                hit = [n for n, rx in flakes if rx.fullmatch(name) and issue_open(n)]
                if not hit:
                    return "fail", f"failed: {row[0]} ({name})", rows
                issues.update(hit)
            row[1] = "flake"
            row[2] += "; known flake " + ", ".join(f"#{n}" for n in sorted(issues))
        flaky = ", ".join(f"#{n}" for n in sorted(issues))
        return "rerun", f"known flake {flaky}: rerunning the failed jobs once", rows
    if infra:
        if attempt >= MAX_ATTEMPTS:
            return "fail", f"still failing outside the code after {attempt} attempts", rows
        return "rerun", f"{len(infra)} job(s) failed outside the code: rerunning only those", rows
    return "fail", "failed, and no job says why", rows


def doomed(jobs, attempt, log_of, flakes, issue_open):
    """Why a run that is still going has failed for good, or None: a job failed in a step
    that is the code's, and not by known flakes only. A job that ended without a failed step
    ran out of time or lost its runner, which the end of the run may rerun."""
    failed = [j for j in jobs if j.get("conclusion") == "failure"
              and any(s.get("conclusion") == "failure" and step_kind(s["name"]) == "code"
                      for s in j.get("steps") or [])]
    logs = {j["id"]: log_of(j) for j in failed}
    if not failed or not all(logs.values()):
        # None, or its log is not there yet. At the end of the run the gate decides anyway.
        return None
    verdict, why, _ = decide(failed, attempt, lambda j: [], lambda j: logs[j["id"]], flakes, issue_open)
    return why if verdict == "fail" else None


TRUSTED = ("OWNER", "MEMBER", "COLLABORATOR")
FLAKE_LABEL = "known-flake"
REPORT_LABEL = "queue-failure"
FLAKE_LINE = re.compile(r"^flaky-test:\s*`?([^`\s]+)`?\s*$", re.M)
# More failing tests than this in one run is a broken change, not a flake.
MAX_REPORTED = 3


def flakes_of_issues(issues):
    """[(issue number, regex)] of the open issues labelled `known-flake`. Anyone can open
    an issue in a public repository and edit its text, so only a member's or the gate's
    own counts, whatever its label."""
    out = []
    for issue in issues:
        if "pull_request" in issue or issue.get("state") != "open":
            continue
        if FLAKE_LABEL not in [lb["name"] for lb in issue.get("labels") or []]:
            continue
        if not trusted(issue):
            continue
        for pattern in FLAKE_LINE.findall((issue.get("body") or "").replace("\r", "")):
            try:
                out.append((issue["number"], re.compile(pattern)))
            except re.error as e:
                print(f"issue #{issue['number']}: {pattern!r} is not a regular expression: {e}")
    return out


def trusted(issue):
    return (issue.get("author_association") in TRUSTED
            or (issue.get("user") or {}).get("login") == "github-actions[bot]")


def excerpt(log, name, lines=20):
    """What the test printed: libtest's `---- NAME stdout ----` section, cut to `lines`."""
    out, inside = [], False
    for raw in log.splitlines():
        line = LOG_PREFIX.sub("", raw)
        m = HUNG.match(line)
        if m and m.group(1) == name:
            return "It did not end. The end of the step's log shows its threads."
        if line.startswith("---- "):
            inside = line.startswith(f"---- {name} ")
            continue
        if inside:
            if line.strip() == "failures:":
                break
            out.append(line)
    while out and not out[-1].strip():
        out.pop()
    # A fence in the output would end the one it is quoted in.
    return "\n".join(x.replace("```", "~~~") for x in out[:lines])[:3000]


def reports(run, jobs, log_of, flakes, issues):
    """What to tell about the tests that failed a merge-queue run:
    [("open", title, body) | ("comment", issue number, body)]. Nothing for a run that
    failed for something else than a few tests, or whose tests are all known flakes."""
    failed = {}
    for job in jobs:
        if job.get("conclusion") != "failure" or classify_job(job, [])[0] != "code":
            continue
        log = log_of(job)
        names = failed_tests(log)
        if not names:
            return []
        for name in names:
            failed.setdefault(name, []).append((job, excerpt(log, name)))
    if not failed or len(failed) > MAX_REPORTED:
        return []
    m = re.match(r"gh-readonly-queue/.+/pr-(\d+)-", run["head_branch"])
    tested = f"#{m.group(1)}" if m else run["head_branch"]
    out = []
    for name, where in failed.items():
        if any(rx.fullmatch(name) for _, rx in flakes):
            continue
        seen = "\n".join(f"- [{job['name']}]({job.get('html_url') or run['html_url']})" for job, _ in where)
        said = where[0][1] or "(no output kept)"
        what = (f"Merge-queue run {run['html_url']}, testing {tested} on top of `main` and the "
                f"pull requests ahead of it:\n\n{seen}\n\n```\n{said}\n```\n")
        # A module path is part of the name, so a whole word is the same test.
        known = [i for i in issues if "pull_request" not in i and trusted(i)
                 and re.search(rf"(?<![\w:]){re.escape(name)}(?![\w:])",
                               f"{i['title']}\n{i.get('body') or ''}")]
        if known:
            out.append(("comment", known[0]["number"], f"`{name}` failed again.\n\n{what}"))
            continue
        out.append(("open", f"`{name.rsplit('::', 1)[-1]}` failed in the merge queue"[:250], (
            f"{what}\nflaky-test: `{re.escape(name)}`\n\n"
            f"Opened by the CI gate. Whoever owns {tested}: when the change caused this, fix it there "
            f"and close this issue. When it did not, add the label `{FLAKE_LABEL}` (the gate then reruns "
            "the failed jobs once when this test is the only failure, until this issue closes), enqueue "
            "again, and fix the cause here: a flaky test is a bug (docs/WORKFLOW.md, \"Flaky tests\").\n")))
    return out


class Api:
    def __init__(self, repo, token):
        self.repo = repo
        self.token = token
        # What GitHub said last of the requests left this hour, and the runs whose jobs it
        # does not list 100 at a time.
        self.left = "unknown"
        self.small_pages = set()

    def call(self, method, path, body=None, raw=False, tries=5):
        url = path if path.startswith("https://") else f"https://api.github.com/repos/{self.repo}/{path}"
        data = json.dumps(body).encode() if body is not None else None
        for attempt in range(tries):
            req = urllib.request.Request(url, data=data, method=method)
            req.add_header("Accept", "application/vnd.github+json")
            req.add_header("X-GitHub-Api-Version", "2022-11-28")
            if self.token:
                # Not sent on with a redirect: a job's log answers 302 to blob storage,
                # whose signed URL needs no token (and must not get one).
                req.add_unredirected_header("Authorization", f"Bearer {self.token}")
            try:
                with urllib.request.urlopen(req, timeout=60) as resp:
                    out = resp.read()
                    if "x-ratelimit-remaining" in resp.headers:
                        self.left = f"{resp.headers['x-ratelimit-remaining']} of {resp.headers['x-ratelimit-limit']}"
                    if raw:
                        return out.decode("utf-8", "replace")
                    return json.loads(out) if out else None
            except urllib.error.HTTPError as e:
                if e.code in (404, 409, 422) or attempt == tries - 1:
                    raise
            except (urllib.error.URLError, TimeoutError):
                if attempt == tries - 1:
                    raise
            time.sleep(5 * 2**attempt)

    def jobs(self, run_id, attempt):
        # 100 a page takes the fewest requests. But some runs' pages of 100 get a 502 every
        # time they are asked for (one blinded the gate and `watch` for 25 minutes on
        # 2026-12-23), and never one of 50.
        if run_id not in self.small_pages:
            try:
                return self.pages_of_jobs(run_id, attempt, 100, 2)
            except urllib.error.HTTPError as e:
                if e.code < 500:
                    raise
                self.small_pages.add(run_id)
        return self.pages_of_jobs(run_id, attempt, 50, 5)

    def pages_of_jobs(self, run_id, attempt, size, tries):
        out, page = [], 1
        while True:
            got = self.call("GET", f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page={size}&page={page}",
                            tries=tries)
            out += got["jobs"]
            if len(got["jobs"]) < size:
                return out
            page += 1

    def annotations(self, job_id):
        try:
            return [a.get("message", "") for a in self.call("GET", f"check-runs/{job_id}/annotations")]
        except urllib.error.HTTPError:
            return []

    def log(self, job_id):
        try:
            return self.call("GET", f"actions/jobs/{job_id}/logs", raw=True)
        except urllib.error.HTTPError:
            return ""

    def issue_open(self, number):
        try:
            return self.call("GET", f"issues/{number}")["state"] == "open"
        except urllib.error.HTTPError:
            return False

    def open_issues(self, label):
        out, page = [], 1
        while True:
            got = self.call("GET", f"issues?state=open&labels={label}&per_page=100&page={page}")
            out += got
            if len(got) < 100:
                return out
            page += 1

    def report(self, run, jobs, flakes):
        """Opens or extends the issues `reports` names. The verdict is out by now: a
        failure here is printed and changes nothing."""
        try:
            issues = {i["number"]: i for label in (FLAKE_LABEL, REPORT_LABEL) for i in self.open_issues(label)}
            for kind, target, body in reports(run, jobs, lambda j: self.log(j["id"]), flakes,
                                              list(issues.values())):
                if kind == "open":
                    made = self.call("POST", "issues", {"title": target, "body": body, "labels": [REPORT_LABEL]})
                    print(f"opened issue #{made['number']}: {target}")
                else:
                    self.call("POST", f"issues/{target}/comments", {"body": body})
                    print(f"added to issue #{target}")
        except (urllib.error.URLError, TimeoutError, KeyError) as e:
            print(f"could not report the failed tests: {e}")

    def verdict(self, sha):
        """The gate's latest word on a commit: its state, or None."""
        for status in self.call("GET", f"commits/{sha}/statuses?per_page=100"):
            if status["context"] == CONTEXT:
                return status["state"]
        return None

    def queue_runs(self):
        """The merge-queue runs of CI that have not ended."""
        got = self.call("GET", "actions/runs?event=merge_group&per_page=50")["workflow_runs"]
        return [r for r in got if r["name"] == "CI" and r["status"] != "completed"]

    def dispatched(self):
        """The dispatched runs of CI that have not ended."""
        got = self.call("GET", "actions/workflows/ci.yml/runs?event=workflow_dispatch&per_page=50")["workflow_runs"]
        return [r for r in got if r["status"] != "completed"]

    def cancel(self, run_id):
        try:
            self.call("POST", f"actions/runs/{run_id}/cancel")
        except urllib.error.HTTPError as e:
            # 409: it ended meanwhile.
            print(f"could not cancel run {run_id}: {e}")

    def status(self, sha, state, description, url):
        print(f"{CONTEXT}: {state}: {description}")
        self.call("POST", f"statuses/{sha}", {
            "state": state, "context": CONTEXT, "description": description[:140], "target_url": url,
        })


def summary(lines):
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    text = "\n".join(lines) + "\n"
    print(text)
    if path:
        with open(path, "a") as f:
            f.write(text)


def queued(api, run):
    """Whether the merge queue still has the group of this run: its branch is there, at the
    commit of the run. Any failure but a plain "no such branch" raises."""
    try:
        return api.call("GET", f"git/ref/heads/{run['head_branch']}")["object"]["sha"] == run["head_sha"]
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return False
        raise


def still_current(api, run):
    """Whether rerunning this run can still matter: a merge-queue group still queued, a
    pull request whose head is still this commit. A rerun of an older pull-request run
    would join the newer run's concurrency group and cancel it."""
    event = run["event"]
    if event == "merge_group":
        return queued(api, run)
    if event == "pull_request":
        for pr in run.get("pull_requests") or []:
            head = api.call("GET", f"pulls/{pr['number']}")["head"]["sha"]
            if head != run["head_sha"]:
                return False
    return True


def watch(api, listed, sleep=time.sleep, now=time.time):
    """Stops the merge-queue runs that nothing can come of (see the top), until the queue
    tests nothing. A later run of CI starts it again."""
    end = now() + WATCH
    seen = {}
    idle = looks = 0
    while idle < 2 and now() < end:
        before, seen = seen, {}
        try:
            runs = api.queue_runs()
            idle = 0 if runs else idle + 1
            for run in runs:
                key = (run["id"], run["run_attempt"])
                look(api, run, listed, before.get(key), lambda what: seen.__setitem__(key, what))
        except (urllib.error.URLError, TimeoutError) as e:
            print(f"looking again in {LOOK} seconds: {e}")
        looks += 1
        if looks % 10 == 0:
            print(f"{time.strftime('%H:%M', time.gmtime())} requests left this hour: {api.left}")
        sleep(LOOK)
    return 0


def look(api, run, listed, before, found):
    """One look at one run. `before` is what the last look found, if anything."""
    if not queued(api, run):
        found("gone")
        if before == "gone":
            print(f"run {run['id']}: the queue has no group {run['head_branch']} any more, cancelling it")
            api.cancel(run["id"])
        return
    jobs = api.jobs(run["id"], run["run_attempt"])
    if not any(j.get("conclusion") == "failure" for j in jobs):
        return
    flakes = listed + flakes_of_issues(api.open_issues(FLAKE_LABEL))
    why = doomed(jobs, run["run_attempt"], lambda j: api.log(j["id"]), flakes, api.issue_open)
    if not why:
        return
    found("failed")
    if before != "failed":
        return
    print(f"run {run['id']}: failed for good, cancelling the rest of it")
    if api.verdict(run["head_sha"]) != "failure":
        api.status(run["head_sha"], "failure", why, run["html_url"])
        api.report(run, jobs, flakes)
    api.cancel(run["id"])


def served(jobs):
    """Whether a run has the Linux runners it needs: its tests, which wait for its build, are
    among its jobs, and none of its jobs waits for one."""
    linux = [j for j in jobs if any("ubuntu" in label for label in j.get("labels") or [])]
    return (any(j["name"].startswith("test (") for j in linux)
            and all(j["status"] in ("in_progress", "completed") for j in linux))


def ahead(api, run_id, now):
    """What a dispatched run waits for now (see the top), or None."""
    def fresh(run):
        return now - calendar.timegm(time.strptime(run["created_at"], "%Y-%m-%dT%H:%M:%SZ")) < STALE

    for run in api.dispatched():
        if run["id"] < run_id and fresh(run):
            return f"run {run['id']}, dispatched earlier on {run['head_branch']}"
    for run in api.queue_runs():
        if fresh(run) and not served(api.jobs(run["id"], run["run_attempt"])):
            return f"run {run['id']} of the merge queue"
    return None


def turn(api, run_id, sleep=time.sleep, now=time.time):
    start = now()
    said = None
    while True:
        try:
            what = ahead(api, run_id, now())
        except (urllib.error.URLError, TimeoutError) as e:
            what = f"an answer from GitHub ({e})"
        waited = f"after {round((now() - start) / 60)} minutes"
        if what is None:
            print(f"this run's turn, {waited}; requests left this hour: {api.left}")
            return 0
        if now() - start >= TURN:
            print(f"going on {waited}, though {what} is still ahead; requests left this hour: {api.left}")
            return 0
        if what != said:
            print(f"waiting for {what}")
            said = what
        sleep(TURN_LOOK)


def completed(api, run_id, attempt, flakes):
    run = api.call("GET", f"actions/runs/{run_id}")
    if run["run_attempt"] != attempt:
        print(f"attempt {attempt} is not the latest ({run['run_attempt']}): its gate decides")
        return 0
    deadline = time.time() + 110 * 60
    try:
        flakes = flakes + flakes_of_issues(api.open_issues(FLAKE_LABEL))
    except (urllib.error.URLError, TimeoutError) as e:
        # Without the list a flake fails the gate, as an unknown test does.
        print(f"could not read the issues labelled {FLAKE_LABEL}: {e}")
    while True:
        sha, url = run["head_sha"], run["html_url"]
        if run["event"] == "merge_group" and api.verdict(sha) == "failure":
            print("`watch` stopped this run at its first failure, and has said so")
            return 0
        if run["conclusion"] == "success":
            api.status(sha, "success", f"CI passed (attempt {attempt})", url)
            return 0
        if run["conclusion"] != "failure":
            api.status(sha, "error", f"CI run ended: {run['conclusion']}", url)
            return 0
        jobs = api.jobs(run_id, attempt)
        verdict, why, rows = decide(
            jobs, attempt,
            lambda j: api.annotations(j["id"]) if not [s for s in j.get("steps") or [] if s.get("conclusion") == "failure"] else [],
            lambda j: api.log(j["id"]),
            flakes, api.issue_open,
        )
        summary([f"### CI gate, run {run_id} attempt {attempt}: {verdict}", "", why, "",
                 "| job | kind | why |", "|---|---|---|"]
                + [f"| {n} | {k} | {w} |" for n, k, w in rows])
        if verdict == "rerun" and not still_current(api, run):
            print("the commit left the queue or the pull request moved on: no rerun")
            api.status(sha, "failure", why.split(":")[0] + "; not rerun (superseded)", url)
            return 0
        if verdict == "fail":
            api.status(sha, "failure", why, url)
            if run["event"] == "merge_group":
                api.report(run, jobs, flakes)
            return 0
        api.call("POST", f"actions/runs/{run_id}/rerun-failed-jobs")
        attempt += 1
        api.status(sha, "pending", f"attempt {attempt}: {why}", url)
        # Wait for the rerun here rather than for its workflow_run event, which a rerun
        # started with GITHUB_TOKEN may not send.
        while True:
            time.sleep(60)
            run = api.call("GET", f"actions/runs/{run_id}")
            if run["run_attempt"] >= attempt and run["status"] == "completed":
                attempt = run["run_attempt"]
                break
            if time.time() > deadline:
                api.status(sha, "error", "the rerun did not end within 110 minutes", url)
                return 1


def requested(api, run_id):
    run = api.call("GET", f"actions/runs/{run_id}")
    if run["status"] == "completed":
        return 0
    api.status(run["head_sha"], "pending", f"CI is running (attempt {run['run_attempt']})", run["html_url"])
    return 0


def classify(args):
    jobs = json.loads(Path(args.jobs).read_text())
    jobs = jobs.get("jobs", jobs) if isinstance(jobs, dict) else jobs

    def annotations_of(job):
        p = Path(args.annotations or "/nonexistent") / f"{job['id']}.json"
        return [a["message"] for a in json.loads(p.read_text())] if p.exists() else []

    def log_of(job):
        p = Path(args.logs or "/nonexistent") / f"{job['id']}.txt"
        return p.read_text() if p.exists() else ""

    open_issues = {int(n) for n in args.open_issues.split(",") if n} if args.open_issues else set()
    verdict, why, rows = decide(jobs, args.attempt, annotations_of, log_of,
                                read_flakes(args.flakes), lambda n: n in open_issues)
    for n, k, w in rows:
        print(f"{k:6} {n}: {w}")
    print(f"{verdict}: {why}")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("requested")
    r.add_argument("--run-id", type=int, required=True)
    c = sub.add_parser("completed")
    c.add_argument("--run-id", type=int, required=True)
    c.add_argument("--attempt", type=int, required=True)
    sub.add_parser("watch")
    t = sub.add_parser("turn")
    t.add_argument("--run-id", type=int, required=True)
    k = sub.add_parser("classify")
    k.add_argument("--jobs", required=True)
    k.add_argument("--annotations")
    k.add_argument("--logs")
    k.add_argument("--attempt", type=int, default=1)
    k.add_argument("--flakes", default=str(ROOT / ".github/known-flakes.txt"))
    k.add_argument("--open-issues", default="")
    args = ap.parse_args()
    if args.cmd == "classify":
        return classify(args)
    api = Api(os.environ["GITHUB_REPOSITORY"], os.environ.get("GITHUB_TOKEN"))
    if args.cmd == "requested":
        return requested(api, args.run_id)
    if args.cmd == "turn":
        return turn(api, args.run_id)
    listed = read_flakes(ROOT / ".github/known-flakes.txt")
    if args.cmd == "watch":
        return watch(api, listed)
    return completed(api, args.run_id, args.attempt, listed)


if __name__ == "__main__":
    sys.exit(main())
