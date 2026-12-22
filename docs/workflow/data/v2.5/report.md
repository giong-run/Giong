# Workflow metrics: 2026-12-15T00:00:00Z to 2026-12-22T02:00:00Z

91 pull requests merged into main (fetched 2026-12-22T02:18:18Z), of 100 in the window: ready after -, authors left out: github-actions[bot].

| Per pull request | median | p90 | max | total |
|---|---|---|---|---|
| ready -> merged | 108 min | 262 min | 590 min | 12022 min |
| ready -> first enqueue (own CI, review threads) | 39 min | 114 min | 399 min | 4335 min |
| time in the merge queue (all entries) | 67 min | 141 min | 244 min | 6603 min |
| runner time, PR runs, Linux | 1.7 h | 6.7 h | 11.5 h | 228.4 h |
| runner time, PR runs, macOS | 0.0 h | 1.3 h | 2.8 h | 35.8 h |
| runner time, PR runs, Windows | 0.0 h | 2.7 h | 5.8 h | 63.8 h |
| runner time, queue runs, Linux | 11.2 h | 23.1 h | 37.7 h | 1030.1 h |
| runner time, queue runs, macOS | 0.6 h | 1.4 h | 2.6 h | 58.1 h |
| runner time, queue runs, Windows | 1.7 h | 3.4 h | 6.8 h | 155.1 h |

- Queue entries: 113 for 91 merges; ejections: 22 (16 pull requests ejected at least once).
- CI runs on pull requests: 166, of which 36 cancelled by a newer push; CI runs in the queue: 121.
- Pushes per pull request: median 1, max 16.
- Runner time for these pull requests: 328.0 h on pull request runs, 1243.3 h in the queue.
- Merges: 91 over 169.2 h; gap between merges median 67 min, p90 249 min.
- Queue CI runs in the data: 175; passed 141, failed 34, cancelled 0; a passing one took median 63 min, p90 74 min.
- Most queue CI runs in progress at once: 3.
- A passing pull request CI run took median 41 min, p90 53 min.

## Ejections

| PR | removed | failed jobs of the queue run before |
|---|---|---|
| #958 | | CI/all-checks; CI/docker |
| #958 | | CI/all-checks; CI/fallback; CI/fallback (sandbox) |
| #961 | | CI/all-checks; CI/windows / crates (windows-2025); CI/windows / windows-checks |
| #968 | | CI/all-checks; CI/fallback; CI/fallback (sandbox) |
| #968 | | CI/all-checks; CI/arm64 (tsan io_uring) |
| #977 | | CI/all-checks; CI/arm64 (io_uring) |
| #973 | | CI/all-checks; CI/arm64 (tsan io_uring) |
| #973 | | CI/all-checks; CI/macos / macos-checks; CI/macos / macos-tsan |
| #984 | | CI/all-checks; CI/kernels (6.0.19, registered-ring,linked-deadlines) |
| #989 | | CI/all-checks; CI/arm64 (io_uring) |
| #995 | | CI/all-checks; CI/arm64 (epoll); CI/docker; CI/fallback; CI/fallback (basic); CI/fallback (coop); CI/fallback (epoll); CI/fallback (no-features); CI/fallback (sandbox); CI/gvisor; CI/slow-uploads; CI/test; Templates/templates |
| #995 | | CI/all-checks; CI/arm64 (epoll); CI/arm64 (io_uring); CI/arm64 (tsan epoll); CI/arm64 (tsan io_uring); CI/fallback; CI/fallback (basic); CI/fallback (sandbox); CI/kernels (6.18.63, packed-buffers,registered-ring,zero-copy-send,linked-deadlines, 1, 60); CI/musl; CI/tsan; CI/tsan (epoll, run 1); CI/tsan (io_uring, run 1); CI/tsan (io_uring, run 2); Templates/templates |
| #995 | | CI/all-checks; CI/arm64 (epoll) |
| #1004 | | CI/all-checks; CI/fallback; CI/fallback (epoll) |
| #1004 | | CI/all-checks; CI/kernels (6.1.155, registered-ring, 1) |
| #1005 | | CI/all-checks; CI/fallback; CI/fallback (no-features) |
| #1015 | | CI/all-checks; CI/windows / runtime-repeat (windows-2022); CI/windows / windows-checks |
| #1037 | | CI/all-checks; CI/tsan; CI/tsan (epoll, run 1) |
| #1041 | | CI/all-checks; CI/windows / runtime-repeat (windows-2025); CI/windows / windows-checks |
| #1068 | | CI/all-checks; CI/windows / crates (windows-2022); CI/windows / windows-checks |
| #1082 | | CI/all-checks; CI/kernels (6.1.155, registered-ring, 1) |
| #1081 | | CI/all-checks; CI/kernels (6.0.19, registered-ring,linked-deadlines) |

## Slowest ten, ready -> merged

| PR | ready -> merged | own CI wait | in queue | entries | title |
|---|---|---|---|---|---|
| #1005 | 590 min | 200 min | 130 min | 2 | test(http): count the worker's waits for a CPU, and a Thread |
| #1004 | 471 min | 269 min | 188 min | 3 | test(gateway): build again when another program takes an eng |
| #948 | 466 min | 399 min | 67 min | 1 | fix(net): a macOS stream send cut short by ENOBUFS is not se |
| #1041 | 404 min | 54 min | 141 min | 2 | test(gateway): the command tests start no process beside an  |
| #973 | 378 min | 39 min | 200 min | 3 | test(tls): the cancelled-write tests write zeros and do not  |
| #1037 | 354 min | 124 min | 159 min | 2 | test(http): the rescue tests find a connection's worker by i |
| #995 | 353 min | 63 min | 244 min | 4 | chore(release): publish giong-gateway from 1.6.23 |
| #958 | 287 min | 41 min | 196 min | 3 | feat(gateway): keep a conversation on the engine that holds  |
| #1035 | 276 min | 178 min | 97 min | 1 | fix: three holes found with the attack shapes of 2026, each  |
| #996 | 262 min | 260 min | 3 min | 1 | docs: summary of 1.6.23, and rerun the UDP buffer pool test  |
