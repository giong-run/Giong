## bench/results/conns-8k/raw/trace-8000-b

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | epoll | 29.48% | 50 | 7455 / 11174 | 24 / 5070 / 10030 | 60.2% | 19 / 153 / 385 |
| 1 | tokio | 1.52% | 10 | 4137 / 6668 | 21 / 1286 / 4836 | 96.8% | 21 / 77 / 161 |
| 1 | uring | 1.75% | 10 | 4637 / 6767 | 21 / 1165 / 3468 | 97.1% | 21 / 71 / 126 |
| 2 | epoll | 1.40% | 20 | 1642 / 4768 | 19 / 537 / 3293 | 97.1% | 19 / 71 / 133 |
| 2 | tokio | 70.36% | 40 | 7619 / 11567 | 48 / 4802 / 8741 | 7.1% | 12 / 127 / 187 |
| 2 | uring | 58.06% | 20 | 6799 / 9667 | 57 / 4793 / 5724 | 22.5% | 21 / 398 / 520 |
| 3 | epoll | 68.66% | 30 | 8274 / 14188 | 97 / 7793 / 12887 | 6.0% | 15 / 220 / 315 |
| 3 | tokio | 12.02% | 20 | 6341 / 9011 | 20 / 4325 / 5335 | 82.4% | 19 / 94 / 213 |
| 3 | uring | 70.80% | 10 | 7291 / 9667 | 92 / 5027 / 9585 | 5.7% | 15 / 242 / 311 |
| 4 | epoll | 75.23% | 20 | 10191 / 14451 | 303 / 4502 / 5817 | 3.8% | 13 / 114 / 216 |
| 4 | tokio | 46.61% | 30 | 9732 / 15892 | 153 / 5054 / 5839 | 37.2% | 18 / 313 / 584 |
| 4 | uring | 0.85% | 20 | 4538 / 7717 | 17 / 237 / 2140 | 98.0% | 17 / 58 / 113 |
| 5 | epoll | 1.11% | 10 | 7717 / 14975 | 19 / 196 / 2525 | 98.1% | 19 / 65 / 123 |
| 5 | tokio | 69.67% | 30 | 7193 / 10322 | 740 / 4906 / 6022 | 9.6% | 27 / 643 / 885 |
| 5 | uring | 5.44% | 0 | 5456 / 7848 | 21 / 2547 / 4768 | 91.8% | 20 / 74 / 139 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| epoll | 2 of 5 | 160060 | 19 / 367 / 2928 (196 to 537) | 97.61% | 19 / 34 / 68 / 127 / 225 (123 to 133) | 0.226% | 0.55%, 2533 | 1.84%, 4848 | 18.2 |
| tokio | 1 of 5 | 80036 | 21 / 1286 / 4836 (1286 to 1286) | 96.82% | 21 / 40 / 77 / 161 / 315 (161 to 161) | 0.418% | 0.68%, 505 | 2.50%, 5858 | 14.6 |
| uring | 2 of 5 | 160053 | 19 / 643 / 2898 (237 to 1165) | 97.56% | 19 / 33 / 65 / 119 / 172 (113 to 126) | 0.211% | 0.56%, 2084 | 1.88%, 5186 | 15.1 |

One request that came alone to a sleeping server, calm rounds: mean microseconds from its arrival until the server's thread ran, from there to the answer, and from the answer until the thread slept (per round, min to max).

| variant | such requests | wake-up | to the answer | then until asleep | on the CPU |
|---|---:|---:|---:|---:|---:|
| epoll | 67122 | 12.18 (12.16 to 12.20) | 8.72 (7.99 to 9.28) | 13.09 (12.72 to 13.38) | 21.81 (20.71 to 22.66) |
| tokio | 33520 | 14.15 (14.15 to 14.15) | 10.52 (10.52 to 10.52) | 14.74 (14.74 to 14.74) | 25.25 (25.25 to 25.25) |
| uring | 73765 | 12.27 (11.32 to 13.43) | 8.96 (8.30 to 9.78) | 13.09 (11.36 to 15.22) | 22.05 (19.66 to 25.00) |

