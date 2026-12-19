## bench/results/conns-8k/raw/trace-100-vs-8000

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | epoll100 | 10.01% | 20 | 3514 / 5947 | 16 / 1562 / 3912 | 85.0% | 16 / 52 / 98 |
| 1 | epoll8000 | 8.71% | 10 | 2220 / 4669 | 17 / 2252 / 4629 | 86.6% | 16 / 72 / 167 |
| 1 | tokio100 | 30.71% | 20 | 5751 / 10060 | 20 / 3022 / 4678 | 58.3% | 16 / 69 / 159 |
| 1 | tokio8000 | 21.69% | 30 | 4833 / 8274 | 19 / 3529 / 4536 | 69.6% | 17 / 94 / 249 |
| 1 | uring100 | 75.62% | 10 | 7553 / 11239 | 32 / 6295 / 8905 | 6.8% | 14 / 147 / 234 |
| 1 | uring8000 | 14.49% | 10 | 4899 / 7193 | 18 / 2790 / 4617 | 79.3% | 17 / 61 / 133 |
| 2 | epoll100 | 47.47% | 20 | 5784 / 8487 | 21 / 3845 / 4731 | 40.4% | 15 / 61 / 128 |
| 2 | epoll8000 | 37.78% | 10 | 4473 / 6832 | 27 / 3596 / 4607 | 47.4% | 17 / 87 / 402 |
| 2 | tokio100 | 10.29% | 10 | 3760 / 5423 | 16 / 2444 / 4293 | 84.9% | 15 / 52 / 125 |
| 2 | tokio8000 | 34.37% | 30 | 8946 / 15761 | 22 / 3585 / 6283 | 51.2% | 17 / 107 / 220 |
| 2 | uring100 | 1.56% | 20 | 3023 / 5325 | 16 / 283 / 1919 | 96.5% | 15 / 52 / 119 |
| 2 | uring8000 | 25.71% | 0 | 3957 / 6439 | 19 / 3830 / 5297 | 65.8% | 16 / 62 / 146 |
| 3 | epoll100 | 70.94% | 10 | 7291 / 11436 | 25 / 4258 / 8619 | 12.9% | 15 / 86 / 235 |
| 3 | epoll8000 | 36.26% | 10 | 5194 / 7750 | 22 / 3938 / 4968 | 50.8% | 16 / 59 / 472 |
| 3 | tokio100 | 3.53% | 20 | 4440 / 6963 | 16 / 1173 / 3579 | 94.3% | 16 / 57 / 112 |
| 3 | tokio8000 | 0.58% | 10 | 3858 / 6668 | 16 / 75 / 393 | 98.3% | 16 / 60 / 128 |
| 3 | uring100 | 55.43% | 30 | 6373 / 9732 | 22 / 4079 / 4740 | 32.2% | 15 / 112 / 343 |
| 3 | uring8000 | 12.02% | 10 | 4137 / 6832 | 17 / 2873 / 4590 | 81.1% | 16 / 60 / 179 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| epoll100 | 0 of 3 | | | | | | | | |
| epoll8000 | 0 of 3 | | | | | | | | |
| tokio100 | 0 of 3 | | | | | | | | |
| tokio8000 | 1 of 3 | 60090 | 16 / 75 / 393 (75 to 75) | 98.26% | 16 / 32 / 60 / 128 / 293 (128 to 128) | 0.198% | 0.21%, 737 | 1.53%, 1208 | 13.5 |
| uring100 | 1 of 3 | 60033 | 16 / 283 / 1919 (283 to 283) | 96.47% | 15 / 26 / 52 / 119 / 225 (119 to 119) | 0.164% | 0.68%, 1368 | 2.84%, 2883 | 11.5 |
| uring8000 | 0 of 3 | | | | | | | | |

One request that came alone to a sleeping server, calm rounds: mean microseconds from its arrival until the server's thread ran, from there to the answer, and from the answer until the thread slept (per round, min to max).

| variant | such requests | wake-up | to the answer | then until asleep | on the CPU |
|---|---:|---:|---:|---:|---:|
| tokio8000 | 24878 | 10.91 (10.91 to 10.91) | 6.89 (6.89 to 6.89) | 12.47 (12.47 to 12.47) | 19.36 (19.36 to 19.36) |
| uring100 | 29107 | 11.65 (11.65 to 11.65) | 4.95 (4.95 to 4.95) | 6.76 (6.76 to 6.76) | 11.70 (11.70 to 11.70) |

