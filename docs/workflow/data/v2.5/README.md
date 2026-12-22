# Workflow v2.5, measured: 2026-12-15 to 2026-12-22

The 91 pull requests merged into `main` from 2026-12-15 00:00 to 2026-12-22 02:00 UTC, the 9
of the release bot left out:

    python3 scripts/workflow-metrics.py fetch --since 2026-12-15T00:00:00Z --until 2026-12-22T02:00:00Z --out docs/workflow/data/v2.5
    python3 scripts/workflow-metrics.py report docs/workflow/data/v2.5 --exclude-author 'github-actions[bot]' --csv docs/workflow/data/v2.5/prs.csv

The files are as for [v1](../v1/README.md): GitHub's answers trimmed (`*.json.gz`),
`report.md`, `prs.csv`.

## v2 against v2.5

| Per pull request | v2 median | v2.5 median | v2 p90 | v2.5 p90 |
|---|---|---|---|---|
| ready for review to merged | 62 min | **108 min (worse)** | 141 min | **262 min (worse)** |
| ready to first queue entry | 20 min | 39 min | 86 min | 114 min |
| time in the merge queue | 39 min | 67 min | 85 min | 141 min |
| a passing pull-request CI run | 22 min | 41 min | 31 min | 53 min |
| a passing queue CI run | 39 min | 63 min | 43 min | 74 min |

| Totals | v2 (42 PRs) | v2.5 (91 PRs) |
|---|---|---|
| ejections from the queue | 7 (17 per 100 merges) | 22 (24 per 100 merges), 16 pull requests |
| runner time per pull request, pull-request runs | 1.9 h | 3.6 h |
| runner time per pull request, queue runs | 7.2 h | 13.7 h |

## What a queue run waits for

The first attempt of the 100 passing queue runs that ran every job, medians, in minutes
from the run's first job:

| Job | takes | ends at |
|---|---|---|
| `build` | 28 | 28 |
| `test`, each `fallback (…)` (they wait for `build`) | 33 | 64 to 66 |
| `kernels (…)` (they wait for `build`) | | 39 |
| `arm64 (io_uring)`, `arm64 (epoll)` | 36 to 38 | 36 to 38 |
| `tsan (…)` | 33 to 35 | 33 to 35 |
| Windows, macOS, everything else | 22 or less | 22 or less |

Jobs waited a median of 0 minutes for a runner; 117 ran at once at the peak.

In `test`, the first round takes about 9 minutes (the doc tests run once, in it) and each
other round about 5.5. Of every such job, 130 seconds went to building `giong-cli` and
`rest-api` again: their build scripts watch a directory (`templates/`, `migrations/`), and
the shared build pinned the times of files only. In each `tsan` job, one test binary of
giong-flate took 542 seconds.

## The tests listed as flaky

37 issues opened from 2026-11-26 to 2026-12-22 for 46 tests (`.github/known-flakes.txt`, its
history). Days from the commit that added the test to the commit that listed it: median 7.1;
10 tests within a day, 14 within three days, 22 within a week.
