## bench/results/conns-8k/raw/trace-1000

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | epoll | 0.15% | 20 | 314 / 1757 | 16 / 99 / 908 | 98.3% | 16 / 52 / 103 |
| 1 | tokio | 0.09% | 10 | 210 / 1995 | 15 / 68 / 1125 | 99.0% | 15 / 53 / 107 |
| 1 | uring | 0.03% | 10 | 390 / 2417 | 15 / 66 / 700 | 99.1% | 15 / 48 / 99 |
| 2 | epoll | 0.11% | 10 | 335 / 1642 | 15 / 72 / 626 | 98.8% | 15 / 49 / 107 |
| 2 | tokio | 0.17% | 10 | 282 / 2941 | 15 / 70 / 3397 | 99.1% | 15 / 49 / 92 |
| 2 | uring | 0.10% | 10 | 165 / 952 | 15 / 48 / 271 | 99.2% | 15 / 41 / 76 |
| 3 | epoll | 0.08% | 10 | 229 / 1159 | 15 / 55 / 383 | 99.1% | 15 / 42 / 83 |
| 3 | tokio | 0.07% | 10 | 198 / 1192 | 15 / 59 / 580 | 99.1% | 15 / 48 / 88 |
| 3 | uring | 0.09% | 0 | 197 / 1249 | 15 / 57 / 629 | 99.1% | 15 / 47 / 79 |
| 4 | epoll | 0.09% | 10 | 201 / 1626 | 15 / 51 / 286 | 99.3% | 15 / 44 / 84 |
| 4 | tokio | 0.05% | 20 | 238 / 1634 | 15 / 76 / 1015 | 98.8% | 15 / 50 / 101 |
| 4 | uring | 0.05% | 10 | 170 / 1192 | 15 / 53 / 239 | 99.3% | 15 / 45 / 85 |
| 5 | epoll | 0.17% | 20 | 262 / 1397 | 16 / 91 / 964 | 98.1% | 16 / 51 / 101 |
| 5 | tokio | 0.70% | 10 | 480 / 2302 | 16 / 143 / 1871 | 97.8% | 16 / 55 / 116 |
| 5 | uring | 0.13% | 10 | 199 / 1258 | 16 / 64 / 346 | 98.9% | 16 / 49 / 101 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| epoll | 5 of 5 | 400144 | 16 / 71 / 717 (51 to 99) | 98.73% | 15 / 25 / 47 / 97 / 144 (83 to 107) | 0.088% | 0.75%, 1684 | 0.52%, 1330 | 19.9 |
| tokio | 5 of 5 | 400157 | 15 / 76 / 1342 (59 to 143) | 98.74% | 15 / 28 / 51 / 103 / 179 (88 to 116) | 0.108% | 0.75%, 4947 | 0.51%, 3923 | 19.7 |
| uring | 5 of 5 | 400144 | 15 / 57 / 435 (48 to 66) | 99.12% | 15 / 24 / 46 / 89 / 137 (76 to 101) | 0.059% | 0.48%, 2066 | 0.41%, 781 | 19.7 |

