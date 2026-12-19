## bench/results/conns-8k/raw/trace-8000-switches

Every round. `others`: the share of the server's CPU that other processes took; `steal`: what the host took (ms in the window); `load generator`: the p99 and p99.9 the load generator reported for the whole run; `server`: arrive to answer, all requests; `quiet`: the requests of busy periods with no other process and no silence on the server's CPU.

| round | variant | others | steal ms | load generator p99 / p99.9 | server p50 / p99 / p99.9 | quiet share | quiet p50 / p99 / p99.9 |
|---:|---|---:|---:|---|---|---:|---|
| 1 | iowait | 70.50% | 40 | 8110 / 11698 | 70 / 4901 / 7311 | 6.4% | 14 / 544 / 737 |
| 1 | multishot | 70.95% | 30 | 7586 / 11043 | 79 / 5295 / 8390 | 6.3% | 15 / 348 / 467 |
| 1 | uring | 71.19% | 20 | 7782 / 11764 | 53 / 4425 / 5479 | 7.3% | 14 / 397 / 565 |
| 1 | v1.6.15-epoll | 53.80% | 20 | 7356 / 12222 | 49 / 4618 / 5806 | 25.3% | 23 / 931 / 1149 |
| 1 | v1.6.15 | 49.82% | 10 | 7193 / 12681 | 34 / 4583 / 5744 | 31.8% | 22 / 849 / 1419 |
| 2 | iowait | 1.23% | 20 | 4571 / 8618 | 18 / 519 / 2684 | 97.2% | 18 / 77 / 248 |
| 2 | multishot | 1.19% | 20 | 1208 / 4170 | 18 / 728 / 4143 | 97.2% | 18 / 75 / 149 |
| 2 | single | 0.21% | 30 | 1143 / 3465 | 19 / 371 / 2625 | 97.0% | 19 / 82 / 174 |
| 2 | uring | 1.08% | 20 | 4374 / 7193 | 16 / 718 / 2719 | 97.0% | 16 / 60 / 129 |
| 2 | v1.6.15-epoll | 0.04% | 10 | 359 / 3776 | 21 / 94 / 258 | 98.5% | 21 / 77 / 144 |
| 2 | v1.6.15 | 0.19% | 10 | 788 / 3203 | 22 / 151 / 2230 | 98.1% | 22 / 78 / 111 |
| 3 | iowait | 0.54% | 10 | 308 / 2019 | 21 / 130 / 1869 | 97.9% | 21 / 79 / 128 |
| 3 | multishot | 0.06% | 0 | 335 / 2036 | 22 / 101 / 750 | 98.7% | 22 / 86 / 139 |
| 3 | uring | 0.06% | 10 | 690 / 7914 | 21 / 113 / 1425 | 98.3% | 21 / 81 / 148 |
| 3 | v1.6.15-epoll | 0.25% | 0 | 294 / 2531 | 22 / 101 / 1074 | 98.1% | 22 / 79 / 120 |
| 3 | v1.6.15 | 0.09% | 20 | 431 / 2368 | 22 / 198 / 2390 | 97.7% | 22 / 85 / 140 |

Calm rounds pooled (others under 2%), microseconds. `stalled`: the requests of periods in which the server's CPU fell silent for over 100 us (the host), `neighbour`: of periods in which another process ran there.

| variant | calm rounds | requests | server p50 / p99 / p99.9 (per round p99, min to max) | quiet share | quiet p50 / p90 / p99 / p99.9 / p99.99 (per round p99.9, min to max) | quiet over 100 us | stalled: share, p99 | neighbour: share, p99 | us of CPU per request in backlogs of 8+ |
|---|---:|---:|---|---:|---|---:|---|---|---:|
| iowait | 2 of 3 | 120196 | 20 / 258 / 2524 (130 to 519) | 97.57% | 20 / 37 / 79 / 174 / 440 (128 to 248) | 0.458% | 0.83%, 2543 | 1.60%, 3271 | 17.8 |
| multishot | 2 of 3 | 120189 | 20 / 185 / 3500 (101 to 728) | 97.96% | 20 / 39 / 81 / 145 / 221 (139 to 149) | 0.479% | 0.73%, 2198 | 1.32%, 4736 | 17.1 |
| single | 1 of 1 | 60083 | 19 / 371 / 2625 (371 to 371) | 97.04% | 19 / 38 / 82 / 174 / 332 (174 to 174) | 0.580% | 2.24%, 3761 | 0.73%, 1334 | 20.8 |
| uring | 2 of 3 | 120197 | 19 / 264 / 2300 (113 to 718) | 97.65% | 19 / 36 / 73 / 138 / 209 (129 to 148) | 0.344% | 1.20%, 2335 | 1.15%, 3701 | 20.4 |
| v1.6.15-epoll | 2 of 3 | 120204 | 22 / 98 / 838 (94 to 101) | 98.26% | 22 / 41 / 78 / 132 / 188 (120 to 144) | 0.350% | 0.60%, 1288 | 1.14%, 1355 | 18.5 |
| v1.6.15 | 2 of 3 | 120182 | 22 / 178 / 2354 (151 to 198) | 97.93% | 22 / 43 / 81 / 129 / 212 (111 to 140) | 0.340% | 0.87%, 2405 | 1.20%, 3035 | 19.3 |

One request that came alone to a sleeping server, calm rounds: mean microseconds from its arrival until the server's thread ran, from there to the answer, and from the answer until the thread slept (per round, min to max).

| variant | such requests | wake-up | to the answer | then until asleep | on the CPU |
|---|---:|---:|---:|---:|---:|
| iowait | 46898 | 12.76 (12.03 to 13.77) | 8.23 (7.55 to 8.73) | 12.75 (12.73 to 12.78) | 20.99 (20.33 to 21.46) |
| multishot | 42261 | 12.68 (11.85 to 13.66) | 7.51 (7.32 to 7.73) | 12.45 (12.10 to 12.87) | 19.96 (19.42 to 20.59) |
| single | 21056 | 12.05 (12.05 to 12.05) | 7.57 (7.57 to 7.57) | 13.29 (13.29 to 13.29) | 20.86 (20.86 to 20.86) |
| uring | 48528 | 12.21 (11.21 to 13.80) | 7.87 (7.63 to 8.02) | 12.03 (11.30 to 13.20) | 19.90 (19.32 to 20.83) |
| v1.6.15-epoll | 35993 | 14.04 (13.67 to 14.45) | 8.22 (8.16 to 8.29) | 14.10 (12.48 to 15.90) | 22.32 (20.64 to 24.20) |
| v1.6.15 | 36574 | 14.04 (14.01 to 14.08) | 7.78 (7.73 to 7.84) | 14.37 (14.13 to 14.63) | 22.16 (21.86 to 22.47) |

