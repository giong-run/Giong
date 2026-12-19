## bench/results/conns-8k/raw/trace-100

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | epoll | 0.14% | 10 | 248 / 1470 | 15 / 60 / 514 | 99.0% | 15 / 44 / 96 |
| 1 | tokio | 0.13% | 10 | 339 / 1757 | 15 / 62 / 518 | 99.3% | 15 / 53 / 133 |
| 1 | uring | 1.78% | 0 | 3596 / 5882 | 14 / 223 / 2368 | 97.3% | 14 / 43 / 76 |
| 2 | epoll | 1.40% | 20 | 707 / 3514 | 16 / 347 / 3624 | 97.1% | 16 / 49 / 116 |
| 2 | tokio | 0.15% | 20 | 530 / 2662 | 15 / 73 / 706 | 98.9% | 15 / 51 / 105 |
| 2 | uring | 22.96% | 10 | 5816 / 8552 | 16 / 3521 / 5612 | 71.7% | 15 / 52 / 129 |
| 3 | epoll | 74.81% | 20 | 6013 / 8421 | 27 / 3992 / 4991 | 8.5% | 13 / 180 / 352 |
| 3 | tokio | 76.62% | 0 | 6537 / 8487 | 29 / 4074 / 4996 | 4.5% | 9 / 68 / 103 |
| 3 | uring | 1.27% | 20 | 1970 / 4964 | 17 / 261 / 2526 | 96.9% | 17 / 66 / 209 |
| 4 | epoll | 0.43% | 20 | 4211 / 8946 | 17 / 104 / 1801 | 98.6% | 17 / 54 / 91 |
| 4 | tokio | 0.47% | 20 | 4833 / 8340 | 15 / 93 / 1529 | 98.5% | 15 / 44 / 86 |
| 4 | uring | 74.66% | 10 | 5292 / 10191 | 25 / 4080 / 5375 | 8.7% | 14 / 90 / 136 |
| 5 | epoll | 0.74% | 20 | 3891 / 7389 | 15 / 155 / 2184 | 98.1% | 15 / 45 / 89 |
| 5 | tokio | 0.37% | 20 | 4186 / 7815 | 15 / 88 / 919 | 98.7% | 15 / 47 / 107 |
| 5 | uring | 0.39% | 20 | 3318 / 5882 | 15 / 79 / 1289 | 98.8% | 15 / 47 / 103 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| epoll | 4 of 5 | 320135 | 16 / 125 / 2212 (60 to 347) | 98.20% | 15 / 25 / 48 / 98 / 148 (89 to 116) | 0.093% | 0.74%, 2055 | 1.06%, 5037 | 12.8 |
| tokio | 4 of 5 | 320127 | 15 / 74 / 990 (62 to 93) | 98.85% | 15 / 27 / 49 / 108 / 181 (86 to 133) | 0.129% | 0.61%, 1987 | 0.54%, 2016 | 12.2 |
| uring | 3 of 5 | 240073 | 15 / 164 / 1960 (79 to 261) | 97.69% | 15 / 27 / 53 / 127 / 341 (76 to 209) | 0.177% | 0.60%, 1924 | 1.71%, 3531 | 13.4 |

