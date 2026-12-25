# Workflow metrics: 2026-12-22T11:30:00Z to 2026-12-24T11:40:00Z

30 pull requests merged into main (fetched 2026-12-24T11:51:42Z), of 37 in the window: ready after 2026-12-22T11:37:00Z, authors left out: github-actions[bot].

| Per pull request | median | p90 | max | total |
|---|---|---|---|---|
| ready -> merged | 66 min | 91 min | 193 min | 2083 min |
| ready -> first enqueue (own CI, review threads) | 5 min | 59 min | 73 min | 566 min |
| time in the merge queue (all entries) | 46 min | 77 min | 121 min | 1476 min |
| runner time, PR runs, Linux | 2.3 h | 6.3 h | 8.3 h | 85.8 h |
| runner time, PR runs, macOS | 0.0 h | 0.9 h | 1.3 h | 9.6 h |
| runner time, PR runs, Windows | 0.1 h | 1.8 h | 2.0 h | 18.3 h |
| runner time, queue runs, Linux | 12.2 h | 21.2 h | 25.9 h | 384.9 h |
| runner time, queue runs, macOS | 0.6 h | 1.2 h | 1.3 h | 20.4 h |
| runner time, queue runs, Windows | 1.8 h | 3.3 h | 3.6 h | 56.4 h |

- Queue entries: 36 for 30 merges; ejections: 6 (6 pull requests ejected at least once).
- CI runs on pull requests: 51, of which 9 cancelled by a newer push; CI runs in the queue: 36.
- Pushes per pull request: median 1, max 9.
- Runner time for these pull requests: 113.7 h on pull request runs, 461.7 h in the queue.
- Merges: 30 over 45.2 h; gap between merges median 49 min, p90 167 min.
- Queue CI runs in the data: 67; passed 54, failed 6, cancelled 5; a passing one took median 40 min, p90 73 min.
- Most queue CI runs in progress at once: 3.
- A passing pull request CI run took median 27 min, p90 53 min.

## Ejections

| PR | removed | failed jobs of the queue run before |
|---|---|---|
| #1097 | | CI/all-checks; CI/kernels (6.1.155, registered-ring, 1) |
| #1104 | | CI/all-checks; CI/fallback; CI/macos / macos-checks; CI/macos / test (macos-26); CI/tsan; CI/windows / windows-checks |
| #1106 | | CI/all-checks; CI/lint |
| #1113 | | (no failed queue job: dequeued by hand, a group ahead failed, or a push) |
| #1122 | | CI/all-checks; CI/fallback; CI/macos / macos-checks; CI/miri; CI/test (round 1); CI/test (round 2 3); CI/test (round 4 5); CI/tsan; CI/tsan (epoll, run 1, all but flate); CI/windows / windows-checks |
| #1134 | | CI/all-checks; CI/fallback; CI/macos / macos-checks; CI/macos / test (macos-15); CI/miri; CI/test (round 1); CI/test (round 2 3); CI/test (round 4 5); CI/tsan; CI/windows / windows-checks |

## Slowest ten, ready -> merged

| PR | ready -> merged | own CI wait | in queue | entries | title |
|---|---|---|---|---|---|
| #1140 | 193 min | 73 min | 121 min | 1 | fix(gateway): a first batch shows whether jobs are cheaper i |
| #1134 | 147 min | 2 min | 113 min | 2 | test: fewer h2 client fuzz rounds under ThreadSanitizer, a g |
| #1139 | 115 min | 37 min | 78 min | 1 | feat(mcp): giong-mcp speaks MCP 2026-07-28 |
| #1115 | 91 min | 37 min | 53 min | 1 | feat(gateway): jobs in bulk that survive a crash, with the c |
| #1122 | 88 min | 20 min | 66 min | 2 | feat(gateway): jobs that may wait go through Anthropic's bat |
| #1098 | 81 min | 35 min | 46 min | 1 | ci: stop the merge-queue runs that nothing can come of |
| #1097 | 79 min | 0 min | 77 min | 2 | test(cli): the timeout test waits for giong dev to see the c |
| #1109 | 77 min | 1 min | 76 min | 1 | test(ci): the burn-in's port test tries until it loses a por |
| #1131 | 75 min | 26 min | 49 min | 1 | test(gateway): no kill of the batch trial cuts off a realtim |
| #1127 | 73 min | 69 min | 4 min | 1 | docs: summary of 1.6.35 |
