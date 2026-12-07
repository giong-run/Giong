# Accepting from a shared listening socket on io_uring

`bench/shared-accept/run.sh` (raw: `raw-2026-12-07.jsonl`, `off-cost-2026-12-07.jsonl`).
Cloud VM, 4 vCPU, Linux 6.18. Closed loop: 8 client threads in the same process connect,
read one byte and reset. Each worker either binds the port itself (`bind`: its own
`SO_REUSEPORT` socket) or accepts from `from_std` duplicates of one socket (`shared`, as
systemd socket activation or a supervisor hands a socket over). `block 50`: worker 1 blocks its
thread for 50 ms every 100 ms (a handler calling `std::thread::sleep`). 5 s per run, median of
3 runs, connections per second and connect-to-first-byte latency.

| workers, block | bind, io_uring | shared, io_uring multishot (today) | shared, io_uring poll (`GIONG_SHARED_ACCEPT=poll`) | shared, epoll |
|---|---:|---:|---:|---:|
| 2, none | 81,534 | 52,862 | 94,605 | 96,762 |
| 4, none | 88,724 | 54,114 | 104,051 | 102,438 |
| 2, block 50 | 38,110 (p99.9 50.4 ms) | 32,572 | 73,575 (p99.9 0.66 ms) | 72,264 |
| 4, block 50 | 41,935 (p99.9 50.3 ms) | 51,132 | 98,501 (p99.9 0.66 ms) | 98,484 |

- io_uring's accept waits on the socket as an exclusive waiter: on a shared socket each
  connection wakes one worker, and a worker whose thread is blocked swallows the wake-ups
  (tests: `tests/shared_accept.rs`, `tests/dev_listen.rs`). The readiness path (a poll, then
  `accept4`) has every worker race for each connection, and a blocked worker takes nothing.
- `bind` (per-worker sockets) loses the blocked worker's share: its p99.9 is the 50 ms block.
- Off (the default) costs nothing measurable: `shared` multishot, main 52,840 vs this branch
  53,469 conn/s (median of 13 interleaved runs, 4 workers, ranges 39.8k-61.4k and 47.8k-61.8k);
  `bind` 86,735 vs 88,251 (5 runs). The code adds one `None` check per accept poll.
- Not measured: more than 4 workers. The readiness path wakes every waiting worker per
  connection (a thundering herd), which grows with the number of workers; a 4 vCPU VM cannot
  show it. The client shares the 4 vCPUs, so these are latency-bound rates, not the server's
  ceiling.
- epoll had two runs with a 1 s maximum (4 workers): a SYN retransmit after the std listener's
  backlog of 128 overflowed; io_uring runs saw none.
