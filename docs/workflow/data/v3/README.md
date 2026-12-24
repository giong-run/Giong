# Workflow v3, measured: 2026-12-22 to 2026-12-24

The 30 pull requests that became ready for review after v3 was merged (2026-12-22 11:37 UTC)
and were merged into `main` by 2026-12-24 11:40, the 4 of the release bot left out:

    python3 scripts/workflow-metrics.py fetch --since 2026-12-22T11:30:00Z --until 2026-12-24T11:40:00Z --out docs/workflow/data/v3
    python3 scripts/workflow-metrics.py report docs/workflow/data/v3 --ready-after 2026-12-22T11:37:00Z --exclude-author 'github-actions[bot]' --csv docs/workflow/data/v3/prs.csv

The files are as for [v1](../v1/README.md): GitHub's answers trimmed (`*.json.gz`),
`report.md`, `prs.csv`. `first-runs.tsv` and `burn-in.*` are from before the merge.

The numbers on runs of every job, on what ran beside them and on runner hours were counted
from `runs.json.gz` and `jobs.json.gz` by hand-written queries: a run of every job is a run
of CI with at least 60 jobs that were not skipped, it lasts from its first job's creation to
its last job's end, and Linux hours are the jobs with an `ubuntu` label between 2026-12-22
11:37 and 2026-12-24 11:40.

30 pull requests in two days is a small sample: a single slow one moves the 90th percentile.

## The goals

| Goal, set before | Measured | |
|---|---|---|
| a passing queue run: 35 min or less, median | 37 min (29 runs of every job, first attempt); 34 when no other full run was going on (9 of them) | missed by 2 min |
| ready to merged: 60 min or less, median | 66 min | missed |
| no ejection by a test under three days old | 2: `a_receive_that_waited…` (#1099), merged a day before v3, so no burn-in had seen it; and a test of `scripts/burn-in.py` itself, failing by chance about once in 200 runs (#1109) | missed |
| a queue run costs at most 15% more runner time | 14.5 h against 13.6 h: 7% more | met |

## v2.5 against v3

| Per pull request | v2.5 median | v3 median | v2.5 p90 | v3 p90 |
|---|---|---|---|---|
| ready for review to merged | 108 min | 66 min | 262 min | 91 min |
| time in the merge queue | 67 min | 46 min | 141 min | 77 min |
| a passing queue run of every job, first attempt | 66 min | 37 min | 75 min | 69 min |

Ready to first queue entry fell from 39 to 5 minutes, but not because of v3: more pull
requests stay drafts until their own CI is green, so that wait now falls before "ready".
Part of the first row is that habit. The other two rows are not touched by it.

| Totals | v2.5 (91 PRs) | v3 (30 PRs) |
|---|---|---|
| ejections from the queue | 22 (24 per 100 merges) | 6 (20 per 100 merges) |
| runner time per pull request, pull-request runs | 3.6 h | 3.8 h |
| runner time per pull request, queue runs | 13.7 h | 15.4 h |

(66 minutes for a v2.5 queue run, where `v2.5/README.md` says 63: here only runs of every
job count, from the run's first job to its last.)

## The six ejections

| Pull request | Cause | The test was |
|---|---|---|
| #1097 | flaky test, #1099 | 1 day old |
| #1104 | flaky test, #1107 | 28 days old |
| #1122 | flaky test, #1123 | 11 days old |
| #1134 | flaky test, #1137 | 33 days old |
| #1106 | a test of `scripts/burn-in.py` that failed by chance, fixed in #1109 | 10 hours old |
| #1113 | `systemctl restart docker` failed on the runner, no longer done since #1116 | |

None was caused by the pull request it ejected. (#1135, ejected with #1148, is not merged yet
and not counted.)

## The new parts

- **Issues opened by the gate**: 5 (#1099, #1107, #1123, #1137, #1148), each naming the test
  and the job that failed. The first lacked the test's output (fixed in #1100). The four on
  tests the pull request had not touched were closed by a fix within 2 to 5 hours.
- **Queue runs stopped at a failure for good** (v3.1): 5. The gate failed 1 to 2 minutes
  after the failing job ended. No run that could still have passed was stopped. The stopped
  runs themselves took up to 19 more minutes to end: their `test` jobs run even when the run
  is cancelled, and `all-checks` waited for a runner.
- **Burn-in**: 53 runs, 7 to 15 minutes each when there were tests to run; it failed none.
  It reported, without failing the pull request, three tests older than the change: the
  known port race in `giong-http/tests/rescue.rs`, and `profile_finds_the_busy_task` and
  `slow_requests_blame_a_pool_that_makes_requests_wait` in `giong-mcp/tests/mcp.rs`, the
  second at its first or second run on a paused machine, on two pull requests. No test
  added since v3 has failed in the queue so far. Two days are too few to say that burn-in is
  the reason.

## What a queue run waits for now: runners

| Other full runs of CI at the same time | v2.5, median | v3, median |
|---|---|---|
| none | 65 min (21 runs) | 34 min (9 runs) |
| one | 63 min (20) | 47 min (7) |
| two | 67 min (31) | 42 min (6) |
| three or more | 72 min (28) | 46 min (7) |

v3 runs in 34 minutes what took 65, so it needs twice as many machines at once, and the 60
Linux runners are shared. On 2026-12-24 from 08:00 to 11:00, with about ten threads at work,
62 Linux jobs ran at once on average, and the slowest queue run took 100 minutes. GitHub
gives them out in the order the jobs were made; a queue run has no priority.

Where the 1,208 Linux runner hours of the 48 hours went:

| | hours | share |
|---|---|---|
| CI in the merge queue | 462 | 38% |
| CI dispatched on a branch, 24 runs | 313 | 26% |
| CI on pull requests | 108 | 9% |
| Fuzz after each push to `main`, one minute a target in a job of its own (85) | 102 | 8% |
| Soak, dispatched | 83 | 7% |
| everything else | 140 | 12% |
