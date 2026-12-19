## bench/results/conns-8k/raw/trace-100-b

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | epoll | 0.56% | 20 | 1839 / 9273 | 16 / 668 / 4835 | 95.0% | 16 / 72 / 184 |
| 1 | tokio | 23.63% | 20 | 4276 / 7193 | 18 / 3371 / 4673 | 67.4% | 16 / 59 / 178 |
| 1 | uring | 16.20% | 20 | 4964 / 7750 | 19 / 2939 / 5634 | 76.5% | 17 / 58 / 106 |
| 2 | epoll | 10.05% | 10 | 1430 / 3990 | 20 / 1545 / 4028 | 83.9% | 19 / 65 / 110 |
| 2 | tokio | 0.52% | 0 | 1561 / 3400 | 20 / 294 / 2343 | 97.4% | 20 / 77 / 136 |
| 2 | uring | 12.71% | 20 | 3973 / 7717 | 16 / 2924 / 5415 | 83.3% | 16 / 51 / 101 |
| 3 | epoll | 26.88% | 20 | 4440 / 7127 | 21 / 3233 / 4433 | 65.2% | 19 / 75 / 185 |
| 3 | tokio | 4.47% | 10 | 3138 / 6242 | 18 / 427 / 2659 | 93.3% | 18 / 67 / 120 |
| 3 | uring | 21.52% | 20 | 3842 / 6013 | 18 / 3267 / 4540 | 72.7% | 17 / 62 / 149 |
| 4 | epoll | 6.50% | 30 | 4244 / 7455 | 18 / 2033 / 3640 | 90.2% | 18 / 77 / 137 |
| 4 | tokio | 9.13% | 30 | 1511 / 3596 | 17 / 1179 / 2966 | 86.8% | 17 / 77 / 199 |
| 4 | uring | 34.89% | 0 | 3269 / 5390 | 26 / 2866 / 4281 | 51.4% | 19 / 73 / 184 |
| 5 | epoll | 11.78% | 20 | 4538 / 7094 | 18 / 2926 / 4299 | 84.2% | 18 / 62 / 118 |
| 5 | tokio | 1.03% | 20 | 4506 / 7094 | 17 / 245 / 2199 | 97.6% | 16 / 63 / 133 |
| 5 | uring | 16.66% | 10 | 1880 / 4071 | 17 / 185 / 1333 | 76.6% | 16 / 55 / 111 |
| 6 | epoll | 73.52% | 20 | 8552 / 12222 | 33 / 4222 / 6980 | 5.3% | 14 / 426 / 478 |
| 6 | uring | 73.28% | 20 | 5751 / 7914 | 29 / 4207 / 5498 | 5.2% | 14 / 105 / 186 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| epoll | 1 of 6 | 80057 | 16 / 668 / 4835 (668 to 668) | 94.97% | 16 / 29 / 72 / 184 / 281 (184 to 184) | 0.514% | 3.26%, 5821 | 1.78%, 4674 | 16.7 |
| tokio | 2 of 5 | 160095 | 18 / 260 / 2295 (245 to 294) | 97.48% | 18 / 33 / 72 / 135 / 226 (133 to 136) | 0.301% | 1.10%, 2624 | 1.42%, 2627 | 14.4 |
| uring | 0 of 6 | | | | | | | | |

One request that came alone to a sleeping server, calm rounds: mean microseconds from its arrival until the server's thread ran, from there to the answer, and from the answer until the thread slept (per round, min to max).

| variant | such requests | wake-up | to the answer | then until asleep | on the CPU |
|---|---:|---:|---:|---:|---:|
| epoll | 35644 | 12.32 (12.32 to 12.32) | 5.36 (5.36 to 5.36) | 6.69 (6.69 to 6.69) | 12.05 (12.05 to 12.05) |
| tokio | 77630 | 12.87 (12.01 to 14.05) | 7.00 (6.94 to 7.09) | 10.36 (9.93 to 10.95) | 17.36 (16.86 to 18.03) |

