#!/usr/bin/env python3
"""Tests of scripts/ci-gate.py's decisions, on jobs shaped like the GitHub API's answers.
The cases come from the merge-queue runs of release 1.4.1 on 2026-11-23.

    python3 scripts/test_ci_gate.py
"""
import importlib.util
import re
import subprocess
import time
import unittest
import urllib.error
from pathlib import Path

spec = importlib.util.spec_from_file_location("ci_gate", Path(__file__).with_name("ci-gate.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

ID = iter(range(1, 10_000))


def job(name, conclusion="failure", failed=None, cancelled=None, steps=True):
    """A job whose step `failed` failed (or `cancelled` was stopped), after checkout."""
    out = {"id": next(ID), "name": name, "conclusion": conclusion, "steps": []}
    if not steps:
        return out
    out["steps"].append({"name": "Set up job", "conclusion": "success"})
    out["steps"].append({"name": "Run actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1", "conclusion": "success"})
    if failed:
        out["steps"].append({"name": failed, "conclusion": "failure"})
    if cancelled:
        out["steps"].append({"name": cancelled, "conclusion": "cancelled"})
    return out


ALL_CHECKS = job("all-checks", failed="Run jq -r 'to_entries[] | \"\\(.key): \\(.value.result)\"' <<<\"$NEEDS\"")
TSAN_AGG = job("tsan", failed='Run test "failure" = success || { test "success" = success; }')

# The libtest output of job "tsan (epoll, run 1)" of run 45165377766, as GitHub keeps it.
TSAN_LOG = """\
2026-11-23T11:38:24.9216340Z running 76 tests
2026-11-23T11:38:35.7689489Z pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way --- FAILED
2026-11-23T11:38:39.1285575Z failures:
2026-11-23T11:38:39.1285727Z
2026-11-23T11:38:39.1286091Z ---- pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way stdout ----
2026-11-23T11:38:39.1286964Z thread 'pool::a_connection...' (12131) panicked at giong-mysql/tests/mysql/pool.rs:869:9:
2026-11-23T11:38:39.1288892Z
2026-11-23T11:38:39.1289040Z failures:
2026-11-23T11:38:39.1289376Z     pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way
2026-11-23T11:38:39.1289611Z
2026-11-23T11:38:39.1289862Z test result: FAILED. 75 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
"""
FLAKES = [(355, re.compile("pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way"))]


def decide(jobs, attempt=1, annotations=None, logs=None, flakes=(), open_issues=(355,)):
    annotations = annotations or {}
    logs = logs or {}
    return gate.decide(jobs, attempt,
                       lambda j: annotations.get(j["name"], []),
                       lambda j: logs.get(j["name"], ""),
                       list(flakes), lambda n: n in open_issues)


class Decisions(unittest.TestCase):
    def test_a_reset_mirror_reruns_only_that_job(self):
        # Run 45165377766: curl to archive.ubuntu.com reset, in what is now a net: step.
        verdict, why, rows = decide([job("servers (mysql 8.4)", failed="net: set up mysql 8.4"), ALL_CHECKS])
        self.assertEqual(verdict, "rerun", why)
        self.assertEqual([r[1] for r in rows], ["infra", "needs"])

    def test_a_failing_test_fails_the_gate(self):
        verdict, _, _ = decide([job("test", failed="Run ulimit -l && scripts/check.sh test"), ALL_CHECKS])
        self.assertEqual(verdict, "fail")

    def test_a_test_beside_a_network_failure_still_fails(self):
        verdict, _, _ = decide([
            job("servers (mysql 8.4)", failed="net: set up mysql 8.4"),
            job("miri (lib)", failed="Run scripts/check.sh miri lib"),
            ALL_CHECKS,
        ])
        self.assertEqual(verdict, "fail")

    def test_a_failed_download_beside_a_failed_test_in_one_job_fails(self):
        # The release build is fetched with continue-on-error: its failure must not make
        # the test that failed after it look like the network's fault.
        j = job("test", failed="net: fetch the release build")
        j["steps"].append({"name": "Run ulimit -l && scripts/check.sh test", "conclusion": "failure"})
        verdict, _, _ = decide([j, ALL_CHECKS])
        self.assertEqual(verdict, "fail")

    def test_a_hang_in_apt_reruns(self):
        # Run 45168187322: apt-get update hung until the job's time limit.
        verdict, why, _ = decide(
            [job("musl", conclusion="cancelled", cancelled="net: install musl-tools"), ALL_CHECKS],
            annotations={"musl": ["The job has exceeded the maximum execution time of 30m0s",
                                  "The operation was canceled."]})
        self.assertEqual(verdict, "rerun", why)

    def test_a_hang_in_a_test_fails(self):
        verdict, why, _ = decide(
            [job("test", conclusion="cancelled", cancelled="Run scripts/check.sh test"), ALL_CHECKS],
            annotations={"test": ["The job has exceeded the maximum execution time of 60m0s"]})
        self.assertEqual(verdict, "fail")
        self.assertIn("hang", decide(
            [job("test", conclusion="cancelled", cancelled="Run scripts/check.sh test")],
            annotations={"test": ["The job has exceeded the maximum execution time of 60m0s"]})[2][0][2])

    def test_a_machine_too_slow_to_finish_compiling_reruns_once(self):
        # Runs of #1153 on 2026-12-26: 28 minutes in, no test had started.
        name = "windows / crates (windows-2025)"
        slow = job(name, conclusion="cancelled", cancelled="Run if [ -n")
        limit = {name: ["The job has exceeded the maximum execution time of 45m0s",
                        "The operation was canceled."]}
        t = "2026-12-26T00:09:30.6929192Z "
        head = (f"{t}##[group]Run cargo test -p before\n{t}running 3 tests\n{t}##[group]Run if [ -n\n"
                f"{t}##[endgroup]\n{t}\x1b[1m\x1b[92m   Compiling\x1b[0m giong-mysql v1.6.38 (D:\\a)\r\n")
        end = f"{t}##[error]The operation was canceled.\n{t}##[group]Run post\n"
        def verdict(log, attempt=1):
            return decide([slow, ALL_CHECKS], attempt=attempt, annotations=limit, logs={name: log})[0]
        self.assertEqual(verdict(head + end), "rerun")
        self.assertEqual(verdict(head + end, attempt=2), "fail")
        # A test under way may be one that hangs, and a silent step says nothing.
        for started in ("     Running tests\\net.rs (target\\net.exe)", "running 12 tests", "running 1 test",
                        "..test late has been running for over 60 seconds"):
            self.assertEqual(verdict(f"{head}{t}{started}\n{end}"), "fail", started)
        self.assertEqual(verdict(f"{t}##[group]Run scripts/check.sh test\n{end}"), "fail")
        self.assertEqual(verdict(""), "fail")

    def test_a_lost_runner_reruns(self):
        verdict, _, _ = decide(
            [job("kernels (6.1.155)", cancelled="Run scripts/kernels.sh 6.1.155"), ALL_CHECKS],
            annotations={"kernels (6.1.155)": ["The runner has received a shutdown signal."]})
        self.assertEqual(verdict, "rerun")

    def test_a_job_that_never_started_reruns(self):
        verdict, _, _ = decide([job("instr", steps=False), ALL_CHECKS])
        self.assertEqual(verdict, "rerun")

    def test_a_job_stopped_for_no_known_reason_fails(self):
        verdict, _, _ = decide([job("instr", conclusion="cancelled", cancelled="Run scripts/instr.py check"), ALL_CHECKS],
                               annotations={"instr": ["The operation was canceled."]})
        self.assertEqual(verdict, "fail")

    def test_reruns_stop_after_three_attempts(self):
        jobs = [job("servers (mysql 8.4)", failed="net: set up mysql 8.4"), ALL_CHECKS]
        self.assertEqual(decide(jobs, attempt=2)[0], "rerun")
        self.assertEqual(decide(jobs, attempt=3)[0], "fail")

    def test_only_aggregates_failing_fails(self):
        self.assertEqual(decide([ALL_CHECKS, TSAN_AGG])[0], "fail")

    def test_setup_actions_count_as_outside_the_code(self):
        for step in ("Run dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8",
                     "Run actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
                     "Run actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9"):
            j = job("build")
            j["steps"].append({"name": step, "conclusion": "failure"})
            self.assertEqual(decide([j, ALL_CHECKS])[0], "rerun", step)

    def test_the_test_job_waiting_on_a_failed_build_follows_the_build(self):
        # `build` failed in its network step; `test` fails its first step because of it.
        verdict, _, rows = decide([
            job("build", failed="Run actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9"),
            job("test", failed="The plan and the build must have succeeded"),
            ALL_CHECKS,
        ])
        self.assertEqual(verdict, "rerun")
        self.assertEqual(rows[1][1], "needs")


class KnownFlakes(unittest.TestCase):
    def tsan_run(self):
        return [job("tsan (epoll, run 1)", failed="ThreadSanitizer on epoll"), TSAN_AGG, ALL_CHECKS]

    def test_names_come_from_the_libtest_summary(self):
        self.assertEqual(gate.failed_tests(TSAN_LOG),
                         ["pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way"])

    def test_names_come_from_the_progress_lines_where_the_summary_is_missing(self):
        # What a `kernels` job keeps of a failure in its virtual machine (run 50913725385).
        log = ("2026-12-21T22:58:16.0405318Z driver::uring::tests::a_read_that_waited --- FAILED\r\n"
               "2026-12-21T22:58:16.0409252Z test result: FAILED. 249 passed; 1 failed; 1 ignored\r\n")
        self.assertEqual(gate.failed_tests(log), ["driver::uring::tests::a_read_that_waited"])
        self.assertEqual(gate.failed_tests("test pool::late - should panic ... FAILED\ntest a ... ok\n"),
                         ["pool::late"])

    def test_a_test_that_hung_is_a_failed_test(self):
        # What scripts/ci-watch.py writes when it ends such a step.
        log = ("2026-12-25T17:14:27.0Z ...test a::late has been running for over 60 seconds\n"
               "2026-12-25T17:29:27.0Z ci-watch: hung test: a::late\n")
        self.assertEqual(gate.failed_tests(log), ["a::late"])
        self.assertIn("did not end", gate.excerpt(log, "a::late"))

    def test_a_kernels_job_keeps_what_the_failed_test_printed(self):
        guest = ("[    1.234567] a line of the kernel\n"
                 "GIONG-RUN giong-4f25ed6b\n\nrunning 3 tests\n.\nuring::tests::late --- FAILED\n.\n"
                 "failures:\n\n---- uring::tests::late stdout ----\n\n"
                 "thread 'uring::tests::late' (4944) panicked at src/driver/uring.rs:5057:21:\n"
                 "assertion `left == right` failed: round 12\n  left: [3, 2]\n right: [2, 3]\n\n\n"
                 "failures:\n    uring::tests::late\n\n"
                 "test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\n"
                 "GIONG-FAIL giong-4f25ed6b\nGIONG-RUN file-c27232cb\n\nrunning 1 test\n.\n"
                 "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\n"
                 "GIONG-PASS file-c27232cb\n")
        log = subprocess.run(["awk", "-f", str(Path(__file__).with_name("kernels-log.awk"))], input=guest,
                             capture_output=True, text=True, check=True).stdout
        self.assertEqual(gate.failed_tests(log), ["uring::tests::late"])
        self.assertIn("  left: [3, 2]\n right: [2, 3]", gate.excerpt(log, "uring::tests::late"))
        self.assertNotIn("failures", gate.excerpt(log, "uring::tests::late"))
        # Nothing else of the guest: not the kernel's lines, not a suite that passed.
        self.assertNotIn("a line of the kernel", log)
        self.assertTrue(log.endswith("GIONG-FAIL giong-4f25ed6b\nGIONG-RUN file-c27232cb\nGIONG-PASS file-c27232cb\n"), log)

    def test_a_listed_flake_with_an_open_issue_reruns_once(self):
        verdict, why, rows = decide(self.tsan_run(), logs={"tsan (epoll, run 1)": TSAN_LOG}, flakes=FLAKES)
        self.assertEqual(verdict, "rerun", why)
        self.assertIn("#355", why)
        self.assertEqual(rows[0][1], "flake")
        # Not a second time.
        self.assertEqual(decide(self.tsan_run(), attempt=2, logs={"tsan (epoll, run 1)": TSAN_LOG},
                                flakes=FLAKES)[0], "fail")

    def test_a_flake_whose_issue_is_closed_fails(self):
        self.assertEqual(decide(self.tsan_run(), logs={"tsan (epoll, run 1)": TSAN_LOG}, flakes=FLAKES,
                                open_issues=())[0], "fail")

    def test_an_unlisted_failure_fails(self):
        self.assertEqual(decide(self.tsan_run(), logs={"tsan (epoll, run 1)": TSAN_LOG})[0], "fail")

    def test_a_listed_flake_beside_another_failure_fails(self):
        log = TSAN_LOG.replace("    pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way",
                               "    pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way\n"
                               "2026-11-23T11:38:39.1289377Z     pool::another_test")
        self.assertEqual(gate.failed_tests(log)[-1], "pool::another_test")
        self.assertEqual(decide(self.tsan_run(), logs={"tsan (epoll, run 1)": log}, flakes=FLAKES)[0], "fail")

    def test_a_failure_without_a_test_name_fails(self):
        # A ThreadSanitizer report or a crash names no test.
        log = "2026-11-23T11:38:39Z WARNING: ThreadSanitizer: data race (pid=1)\n"
        self.assertEqual(decide(self.tsan_run(), logs={"tsan (epoll, run 1)": log}, flakes=FLAKES)[0], "fail")

    def test_the_repository_list_parses(self):
        flakes = gate.read_flakes(Path(__file__).resolve().parent.parent / ".github/known-flakes.txt")
        for issue, rx in flakes:
            self.assertGreater(issue, 0)
            self.assertIsInstance(rx, re.Pattern)


NAME = "pool::a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way"
RUN = {"event": "merge_group", "html_url": "https://example.test/run/1",
       "head_branch": "gh-readonly-queue/main/pr-1081-0123456789abcdef"}


def issue(number, body, labels=("known-flake",), by="MEMBER", state="open", title="t", login="someone"):
    return {"number": number, "title": title, "body": body, "state": state, "author_association": by,
            "user": {"login": login}, "labels": [{"name": n} for n in labels]}


class FlakesFromIssues(unittest.TestCase):
    def names(self, *issues):
        return [(n, rx.pattern) for n, rx in gate.flakes_of_issues(issues)]

    def test_a_labelled_issue_lists_its_tests(self):
        body = "What happened.\r\n\r\nflaky-test: `pool::one`\r\nflaky-test: two_.*\r\n"
        self.assertEqual(self.names(issue(7, body)), [(7, "pool::one"), (7, "two_.*")])

    def test_the_label_the_state_and_the_author_decide(self):
        line = "flaky-test: `x`"
        self.assertEqual(self.names(
            issue(1, line, labels=("queue-failure",)),
            issue(2, line, state="closed"),
            issue(3, line, by="NONE"),
            issue(4, line, by="CONTRIBUTOR"),
            dict(issue(5, line), pull_request={}),
        ), [])
        self.assertEqual(self.names(issue(6, line, by="NONE", login="github-actions[bot]")), [(6, "x")])

    def test_a_bad_expression_is_left_out(self):
        self.assertEqual(self.names(issue(1, "flaky-test: `(`\nflaky-test: `ok`")), [(1, "ok")])


class Reports(unittest.TestCase):
    def reports(self, log=TSAN_LOG, flakes=(), issues=(), jobs=None):
        jobs = jobs or [job("tsan (epoll, run 1)", failed="ThreadSanitizer on epoll"), TSAN_AGG, ALL_CHECKS]
        return gate.reports(RUN, jobs, lambda j: log, list(flakes), list(issues))

    def test_a_new_failure_opens_an_issue_that_only_needs_the_label(self):
        [(kind, title, body)] = self.reports()
        self.assertEqual(kind, "open")
        self.assertIn(NAME.split("::")[1], title)
        self.assertIn("#1081", body)
        self.assertIn("panicked at giong-mysql/tests/mysql/pool.rs:869:9", body)
        # Labelled as it stands, it lists exactly this test.
        [(_, rx)] = gate.flakes_of_issues([issue(9, body, labels=("queue-failure", "known-flake"))])
        self.assertTrue(rx.fullmatch(NAME))
        self.assertFalse(rx.fullmatch(NAME + "_too"))

    def test_an_open_issue_that_names_the_test_gets_a_comment(self):
        known = issue(355, f"flaky-test: `{NAME}`", labels=("queue-failure",))
        [(kind, number, body)] = self.reports(issues=[known])
        self.assertEqual((kind, number), ("comment", 355))
        self.assertIn("failed again", body)
        # A longer name is another test, and a stranger's issue is not ours.
        self.assertEqual(self.reports(issues=[issue(1, NAME + "_too")])[0][0], "open")
        self.assertEqual(self.reports(issues=[issue(1, NAME, by="NONE")])[0][0], "open")

    def test_what_is_not_a_few_failing_tests_is_not_reported(self):
        self.assertEqual(self.reports(flakes=FLAKES), [])
        self.assertEqual(self.reports(log="WARNING: ThreadSanitizer: data race (pid=1)\n"), [])
        many = "failures:\n" + "".join(f"    t{i}\n" for i in range(gate.MAX_REPORTED + 1))
        self.assertEqual(self.reports(log=many), [])
        self.assertEqual(self.reports(jobs=[job("servers", failed="net: set up mysql"), ALL_CHECKS]), [])

    def test_output_cannot_end_its_fence(self):
        log = TSAN_LOG.replace("panicked at", "``` panicked at")
        [(_, _, body)] = self.reports(log=log)
        self.assertEqual(body.count("```"), 2)


LOST = job("windows / crates (windows-2025)")
LOST["steps"].append({"name": "Run cargo test --release", "conclusion": None, "status": "in_progress"})


class FakeApi:
    """A queue run at each look: its jobs, and whether its group is still there."""

    def __init__(self, looks, logs=None, event="merge_group"):
        self.looks, self.logs, self.at = looks, logs or {}, -1
        self.did, self.states, self.left = [], ["pending"], "unknown"
        self.run = {"id": 7, "run_attempt": 1, "head_sha": "abc", "event": event, "name": "CI", "conclusion": None,
                    "head_branch": "gh-readonly-queue/main/pr-12-def", "html_url": "https://x/7"}

    def queue_runs(self):
        self.at += 1
        if self.at < len(self.looks) and isinstance(self.looks[self.at], Exception):
            raise self.looks[self.at]
        return [self.run] if self.at < len(self.looks) and ("cancel", 7) not in self.did else []

    def call(self, method, path, body=None, raw=False):
        if path == "actions/runs/7":
            return self.run
        assert (method, path) == ("GET", "git/ref/heads/gh-readonly-queue/main/pr-12-def"), path
        if self.looks[self.at] == "gone":
            raise urllib.error.HTTPError(path, 404, "Not Found", {}, None)
        return {"object": {"sha": "other" if self.looks[self.at] == "moved" else "abc"}}

    def jobs(self, run_id, attempt):
        return self.looks[self.at]

    def log(self, job_id):
        return self.logs.get(job_id, "")

    def open_issues(self, label):
        return []

    def issue_open(self, number):
        return True

    def verdict(self, sha):
        return self.states[-1]

    def status(self, sha, state, description, url):
        self.states.append(state)
        self.did.append((state, description))

    def report(self, run, jobs, flakes):
        self.did.append("report")

    def cancel(self, run_id):
        self.did.append(("cancel", run_id))


class Watch(unittest.TestCase):
    GOING = [job("musl", conclusion=None), job("miri (lib)", conclusion="success")]

    def watch(self, looks, logs=None, flakes=()):
        api = FakeApi(looks, logs)
        self.assertEqual(gate.watch(api, list(flakes), sleep=lambda s: None), 0)
        return api

    def test_a_run_that_goes_well_is_left_alone(self):
        self.assertEqual(self.watch([self.GOING] * 4).did, [])

    def test_a_failed_test_stops_the_run_at_the_second_look(self):
        bad = job("tsan (epoll, run 1)", failed="Run scripts/check.sh tsan")
        api = self.watch([self.GOING, [*self.GOING, bad], [*self.GOING, bad], self.GOING], {bad["id"]: TSAN_LOG})
        self.assertEqual([d if isinstance(d, str) else d[0] for d in api.did], ["failure", "report", "cancel"])
        self.assertIn("tsan (epoll, run 1)", api.did[0][1])
        self.assertEqual(api.at, 4)

    def test_a_log_that_is_not_there_yet_decides_nothing(self):
        bad = job("tsan (epoll, run 1)", failed="Run scripts/check.sh tsan")
        self.assertEqual(self.watch([[*self.GOING, bad]] * 4).did, [])

    def test_what_may_be_rerun_waits_for_the_end(self):
        flake = job("tsan (epoll, run 1)", failed="Run scripts/check.sh tsan")
        for bad in (flake, job("servers (mysql 8.4)", failed="net: set up mysql 8.4"), ALL_CHECKS,
                    job("test", conclusion="cancelled", cancelled="net: install redis-server"),
                    job("instr", conclusion="cancelled", steps=False),
                    # Both end as "failure" with no failed step: only their annotations,
                    # read at the end of the run, say what happened.
                    job("test (round 1)", cancelled="net: fetch the release build"), LOST):
            log = TSAN_LOG if bad is flake else "2026-12-22T09:00:00.0000000Z half a log\n"
            api = self.watch([[*self.GOING, bad]] * 4, {bad["id"]: log}, FLAKES)
            with self.subTest(bad["name"]):
                self.assertEqual(api.did, [])

    def test_a_job_that_is_still_running_decides_nothing(self):
        # Its failed step shows before the job has ended. `watch` looks at a run's jobs
        # once one of them has failed, here a known flake.
        ending = job("tsan (epoll, run 2)", conclusion=None, failed="Run scripts/check.sh tsan")
        flake = job("tsan (epoll, run 1)", failed="Run scripts/check.sh tsan")
        logs = {ending["id"]: TSAN_LOG, flake["id"]: TSAN_LOG}
        for jobs in ([ending], [ending, flake]):
            self.assertIsNone(gate.doomed(jobs, 1, lambda j: logs[j["id"]], FLAKES, lambda n: True))
        self.assertEqual(self.watch([[ending, flake]] * 4, logs, FLAKES).did, [])

    def test_a_group_the_queue_gave_up_is_cancelled_and_not_judged(self):
        for how in ("gone", "moved"):
            self.assertEqual(self.watch([self.GOING, how, how, self.GOING]).did, [("cancel", 7)])
            self.assertEqual(self.watch([self.GOING, how, self.GOING, how, self.GOING]).did, [])

    def test_an_api_error_is_not_a_missing_group(self):
        down = urllib.error.HTTPError("x", 503, "Unavailable", {}, None)
        self.assertEqual(self.watch([down, down, self.GOING, down]).did, [])

    def test_the_gate_leaves_the_verdict_of_a_stopped_run(self):
        api = FakeApi([self.GOING])
        api.run["conclusion"] = "cancelled"
        api.states.append("failure")
        self.assertEqual(gate.completed(api, 7, 1, []), 0)
        self.assertEqual(api.did, [])



class Turn(unittest.TestCase):
    """When a dispatched run may take the runners."""

    LINUX, MAC = ["ubuntu-24.04"], ["macos-15"]

    def going(self, name, status, labels=None):
        return {"name": name, "status": status, "labels": labels or self.LINUX}

    def api(self, looks):
        """At each look: the runs dispatched and not over, and the jobs of each queue run."""
        test = self

        def at(seconds):
            return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seconds))

        class Fake:
            at = -1
            left = "unknown"

            def dispatched(self):
                self.at += 1
                look = looks[min(self.at, len(looks) - 1)]
                if isinstance(look, Exception):
                    raise look
                # Dispatched when the clock said 0, or, with a minus, a day before.
                return [{"id": abs(n), "head_branch": "b", "created_at": at(0 if n > 0 else -86400)} for n in look[0]]

            def queue_runs(self):
                return [{"id": i, "run_attempt": 1, "created_at": at(0)} for i in range(len(looks[min(self.at, len(looks) - 1)][1]))]

            def jobs(self, run_id, attempt):
                test.assertEqual(attempt, 1)
                return looks[min(self.at, len(looks) - 1)][1][run_id]

        return Fake()

    def waits(self, *looks):
        """How many looks a run with the id 7 waits."""
        clock = [0]
        api = self.api(looks)
        self.assertEqual(gate.turn(api, 7, sleep=lambda s: clock.__setitem__(0, clock[0] + s), now=lambda: clock[0]), 0)
        self.assertEqual(clock[0], api.at * gate.TURN_LOOK)
        return api.at

    def test_with_nothing_ahead_it_starts_at_once(self):
        self.assertEqual(self.waits(([7], [])), 0)
        # Its own run and those dispatched later are not ahead of it.
        self.assertEqual(self.waits(([9, 8, 7], [])), 0)

    def test_it_waits_for_the_runs_dispatched_before_it(self):
        self.assertEqual(self.waits(([7, 5, 3], []), ([7, 5], []), ([7], [])), 2)

    def test_a_run_github_never_ended_is_not_waited_for(self):
        self.assertEqual(self.waits(([7, -5], [])), 0)
        self.assertEqual(self.waits(([7, -5, 3], []), ([7, -5], [])), 1)

    def test_it_waits_until_the_queue_has_its_runners(self):
        build = self.going("release-build (1)", "in_progress")
        built = self.going("release-build (1)", "completed")
        waiting, running = self.going("test (round 1)", "queued"), self.going("test (round 1)", "in_progress")
        late = self.going("tsan (epoll, run 1)", "queued")
        mac = self.going("macos / test", "queued", self.MAC)
        self.assertEqual(self.waits(([7], [[build]]), ([7], [[built, waiting]]), ([7], [[built, running, late]]),
                                    ([7], [[built, running, mac]])), 3)
        # Every run of the queue, not the first.
        self.assertEqual(self.waits(([7], [[running], [build]]), ([7], [[running], [running]])), 1)

    def test_a_busy_queue_only_delays_it(self):
        self.assertEqual(self.waits(([7, 5], [])), gate.TURN / gate.TURN_LOOK)

    def test_an_api_error_is_neither_a_turn_nor_an_end(self):
        down = urllib.error.HTTPError("x", 502, "Bad Gateway", {}, None)
        self.assertEqual(self.waits(down, down, ([7], [])), 2)
        self.assertEqual(self.waits(down), gate.TURN / gate.TURN_LOOK)


class Pages(unittest.TestCase):
    def api(self, count, broken=0, code=502):
        """A run of `count` jobs whose pages of more than `broken` answer `code`, if given."""
        api = gate.Api("o/r", None)
        api.asked = []

        def call(method, path, tries=5):
            size, page = (int(x) for x in re.search(r"per_page=(\d+)&page=(\d+)", path).groups())
            api.asked.append(size)
            if broken and size > broken:
                raise urllib.error.HTTPError(path, code, "no", {}, None)
            return {"jobs": list(range(count))[(page - 1) * size:page * size]}

        api.call = call
        return api

    def test_every_page_of_a_runs_jobs_is_read(self):
        for n in (0, 49, 50, 98, 100, 120):
            for broken in (0, 50):
                with self.subTest(n=n, broken=broken):
                    self.assertEqual(self.api(n, broken).jobs(7, 1), list(range(n)))

    def test_small_pages_only_where_large_ones_fail(self):
        api = self.api(98)
        api.jobs(7, 1)
        self.assertEqual(api.asked, [100])
        api = self.api(98, broken=50)
        api.jobs(7, 1)
        self.assertEqual(api.asked, [100, 50, 50])
        # The next look at the same run does not try again; another run does.
        api.jobs(7, 1)
        self.assertEqual(api.asked[3:], [50, 50])
        api.jobs(8, 1)
        self.assertEqual(api.asked[5:], [100, 50, 50])

    def test_a_missing_run_is_not_asked_for_again(self):
        api = self.api(98, broken=50, code=404)
        self.assertRaises(urllib.error.HTTPError, api.jobs, 7, 1)
        self.assertEqual(api.asked, [100])


if __name__ == "__main__":
    unittest.main()
