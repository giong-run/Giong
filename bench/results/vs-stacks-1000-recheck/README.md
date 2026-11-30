# p99 at 1,000 req/s, rechecked: giong-web, Go `net/http` and Bun

A check of the 3-round 1,000 req/s run (#621, raw rows in
[`../vs-stacks-1000/raw.csv` at 1c98c22](https://github.com/giong-run/giong/blob/1c98c2228b747a714d9284cbbb77806047a3575f/bench/results/vs-stacks-1000/raw.csv)),
which had put giong's p99 at 1.41 ms, behind Deno, Go and Bun. Run 2026-11-30 on a
different 4-vCPU cloud VM from `vs-stacks`, by [`p99.sh`](p99.sh): the same app and
setup as `vs-stacks.sh`'s `rate` scenario (`GET /users`, 50 connections, `oha -q 1000`,
a 3 s warm-up, server on CPUs 0-1, oha on 2-3), 20 to 30 s per round, servers
interleaved within each round. giong is `main` at 2b6b8b6 (`GIONG_WORKERS=1` unless
named `w2`), Go 1.27.4 `net/http`, Bun (`Bun.serve`).

Raw rows: [`series2.txt`](series2.txt) and [`series4.txt`](series4.txt), one line per
server per round, latency in ms. A name ending in `-s` ran with `SAMPLER=1`, which polls
the server's RSS from `/proc` every 0.5 s without pinning, as `vs-stacks.sh` does.
`python3 med.py series2.txt series4.txt` prints the medians.

Median over 12 rounds, ms:

| Server | p50 | p99 | p99.9 | p99 per round |
|---|---:|---:|---:|---|
| giong-web, 1 worker | **0.22** | **0.87** | 3.41 | 0.67 to 1.29 |
| Go `net/http` | 0.31 | 1.02 | **3.29** | 0.73 to 2.04 |
| Bun | 0.24 | 1.08 | 3.98 | 0.80 to 1.34 |

The 10-round run of all nine stacks in [`../vs-stacks-1000/`](../vs-stacks-1000/summary.txt)
agrees: giong's p99 is level with the others, not behind.
