## bench/results/conns-8k/raw/trace-8000-a

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | epoll | 1.61% | 30 | 5947 / 10781 | 17 / 447 / 2793 | 96.1% | 17 / 66 / 137 |
| 1 | tokio | 72.28% | 10 | 7389 / 15434 | 51 / 4838 / 12858 | 7.2% | 12 / 126 / 169 |
| 1 | uring | 2.36% | 20 | 2417 / 4997 | 17 / 1580 / 4421 | 95.0% | 17 / 73 / 122 |
| 2 | epoll | 73.00% | 0 | 7586 / 13468 | 40 / 4415 / 7492 | 7.5% | 12 / 137 / 239 |
| 2 | tokio | 7.90% | 30 | 3006 / 5030 | 17 / 3398 / 5158 | 87.3% | 16 / 72 / 143 |
| 2 | uring | 73.51% | 10 | 6832 / 9536 | 59 / 4281 / 5287 | 6.3% | 13 / 390 / 573 |
| 3 | epoll | 0.50% | 10 | 355 / 2302 | 17 / 100 / 1712 | 98.3% | 17 / 58 / 115 |
| 3 | tokio | 0.53% | 10 | 2744 / 13599 | 18 / 1939 / 13809 | 95.3% | 18 / 86 / 155 |
| 3 | uring | 4.03% | 10 | 5587 / 10322 | 16 / 1934 / 4188 | 94.4% | 16 / 51 / 104 |
| 4 | epoll | 0.11% | 10 | 276 / 1970 | 18 / 113 / 676 | 98.4% | 18 / 73 / 189 |
| 4 | tokio | 0.02% | 10 | 427 / 2712 | 17 / 88 / 306 | 98.7% | 17 / 65 / 126 |
| 4 | uring | 0.10% | 10 | 588 / 8421 | 17 / 144 / 3105 | 98.0% | 17 / 58 / 108 |
| 5 | epoll | 0.37% | 30 | 580 / 2662 | 17 / 321 / 3763 | 97.0% | 17 / 66 / 128 |
| 5 | tokio | 20.05% | 10 | 5161 / 8421 | 22 / 4184 / 5124 | 70.8% | 20 / 281 / 804 |
| 5 | uring | 0.44% | 30 | 1339 / 3760 | 17 / 208 / 2928 | 97.1% | 17 / 71 / 132 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| epoll | 4 of 5 | 320134 | 17 / 193 / 2395 (100 to 447) | 97.46% | 17 / 30 / 66 / 138 / 415 (115 to 189) | 0.300% | 1.13%, 2133 | 1.41%, 5165 | 18.7 |
| tokio | 2 of 5 | 160068 | 17 / 506 / 10116 (88 to 1939) | 97.01% | 17 / 34 / 77 / 145 / 286 (126 to 155) | 0.421% | 1.54%, 4806 | 1.44%, 16368 | 20.2 |
| uring | 2 of 5 | 160058 | 17 / 179 / 3038 (144 to 208) | 97.57% | 17 / 31 / 64 / 122 / 185 (108 to 132) | 0.226% | 1.27%, 1153 | 1.16%, 11281 | 17.2 |

