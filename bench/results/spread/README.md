# bench/spread.sh

Does a service come back after a slow spell, when its clients reuse the connection they used
last? With and without `Server::spread_connections(true)`. Method in the script's header.

Machine: cloud VM, 4 vCPUs (Xeon, 2.1 GHz; nothing pinned), Linux 6.18, Rust 1.97, two workers,
2026-12-25, `ROUNDS=6`. `*.csv` holds every second of every run as the client saw it,
`*.workers.csv` the answers of each worker and the connections it closed. The table, from
`summary.md`: medians of 6 rounds, the lowest and highest in brackets. "Back" is the time from the
end of the slow spell until the median answer of every later second takes less than 2.5 times the
normal one; "no" is not within the 30 s that the run goes on.

| case | driver | spreading | p50 before, ms | s until back, each round | p50 5-15 s after | p50 15-30 s after | p99 then | busiest worker's share then, % | connections closed |
|---|---|---|---|---|---|---|---|---|---|
| db | io_uring | off | 10 (10-35) | 1, 29, no, no, no, no | 110 (39-236) | 110 (41-227) | 136 (55-251) | 74 (73-75) | 0 (0-0) |
| db | io_uring | on | 10 (10-10) | 2, 2, 2, 2, 2, 3 | 10 (10-10) | 10 (10-10) | 22 (18-25) | 60 (51-65) | 38 (0-94) |
| db | epoll | off | 11 (10-18) | 2, 21, no, no, no, no | 94 (10-248) | 91 (10-226) | 113 (19-243) | 73 (59-75) | 0 (0-0) |
| db | epoll | on | 10 (10-10) | 2, 2, 2, 2, 3, 3 | 11 (10-12) | 10 (10-11) | 20 (19-27) | 61 (53-63) | 36 (6-77) |
| cpu | io_uring | off | 4 (4-4) | 2, 2, 2, 2, 2, 9 | 4 (4-5) | 4 (4-4) | 17 (15-24) | 58 (53-65) | 0 (0-0) |
| cpu | io_uring | on | 4 (4-4) | 2, 2, 2, 2, 2, 2 | 4 (4-4) | 4 (4-4) | 16 (14-19) | 57 (53-60) | 10 (0-25) |
| cpu | epoll | off | 5 (4-10) | 2, no, no, no, no, no | 41 (4-73) | 42 (4-61) | 56 (14-78) | 73 (61-73) | 0 (0-0) |
| cpu | epoll | on | 4 (4-5) | 2, 3, 3, 6, 21, 29 | 5 (4-7) | 4 (4-6) | 15 (11-17) | 63 (52-68) | 39 (12-83) |
| even | io_uring | off | 10 (10-14) | 0, 0, 0, 0, 0, 0 | 10 (10-10) | 10 (10-12) | 22 (19-28) | 63 (59-67) | 0 (0-0) |
| even | io_uring | on | 10 (10-13) | 0, 0, 0, 0, 0, 0 | 10 (10-10) | 10 (10-11) | 20 (18-26) | 61 (51-68) | 2 (0-6) |
| even | epoll | off | 10 (10-12) | 0, 0, 0, 0, 0, 0 | 10 (10-10) | 10 (10-10) | 21 (18-23) | 61 (51-62) | 0 (0-0) |
| even | epoll | on | 10 (10-10) | 0, 0, 0, 0, 0, 0 | 10 (10-10) | 10 (10-11) | 19 (18-24) | 57 (50-64) | 0 (0-0) |

What it shows:

- **db**: without spreading 8 of the 12 runs did not come back in the 30 s after the slow spell,
  2 did after 21 and 29 s, and 2 after 1 and 2 s. One worker keeps three quarters of the requests, which is
  what its four places can just answer, so its queue stays. With spreading all 12 are back after
  2 to 3 s, for 0 to 94 connections closed.
- **cpu**: on epoll 5 of 6 runs without spreading did not come back. With it p50 is at most 13 ms
  from the third second on in all 6; the 6, 21 and 29 s in the table are single seconds of 10 to
  13 ms after that. On io_uring the service comes back without help (after 2 s, once 9), and
  spreading changes nothing.
- **even**: with nothing wrong, 0 to 6 connections close in 55 s.
- No attempt lost its connection in any run, and no request failed later than 5 s after the slow
  spell, with or without.

What it does not show:

- It does nothing for the slow spell itself: during it, and in the first seconds after, requests
  fail in the same numbers with and without (about 2,300 of 29,000 in the db case).
- The load does not become even: a worker stops closing once it has no more than about twice
  what the other has, so the busiest one keeps 51 to 68% here.
- The client is on the same machine and a new connection costs it next to nothing. Over TLS and
  a network each closed connection costs a handshake.
