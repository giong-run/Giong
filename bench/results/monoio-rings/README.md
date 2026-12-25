# giong against each of Monoio's rings, on one core

The lab and `bench/results/defer-drain` compared giong with Monoio on its **default** ring, and
the README and the site called that Monoio "tuned". So the same comparison was run again with
every ring the Monoio server can be started with: `monoio-default` (no `MONOIO_RING`),
`monoio-coop` (`COOP_TASKRUN`) and `monoio-defer` (`SINGLE_ISSUER` and `DEFER_TASKRUN`, what
"tuned" means elsewhere in our tables).

2026-12-25, a 4-vCPU cloud VM (Xeon 2.1 GHz), Linux 6.18.44, Rust 1.100, giong at `27ca26ff`
(1.6.37 and what was merged after it), Monoio 0.2.4. The server has one core and
`lab-loadgen` the other three, 4 s after 1 s of warm-up. `control` is a second copy of the
giong binary under another name: what separates it from `giong` is noise. The order of the five
rotates by one each round.

## Results

`giong / ring` is the median over the rounds of the mean of giong's two copies divided by
Monoio in the same round; "ahead" counts the rounds in which giong's mean was the higher one.
The last column is what the noise alone does: giong divided by its own copy.

Requests per second:

| Workload, connections | rounds | default ring | `coop` | `defer` | giong / control |
|---|---:|---:|---:|---:|---:|
| `/json`, 64 | 20 | 1.047 (ahead 15) | 1.020 (14) | 1.022 (12) | 1.010 |
| 1 KB answers, 16 | 15 | 0.910 (4) | 0.924 (6) | 0.944 (1) | 0.956 |
| 16 KB answers, 16 | 15 | 0.939 (3) | 0.930 (3) | 0.993 (7) | 0.991 |
| 1 KB uploads, 16 | 15 | 0.901 (2) | 0.895 (1) | 0.908 (4) | 0.982 |

p99, above 1 is slower than Monoio:

| Workload, connections | default ring | `coop` | `defer` |
|---|---:|---:|---:|
| `/json`, 64 | 1.015 | 1.063 | 1.026 |
| 1 KB answers, 16 | 1.186 | 1.093 | 1.036 |
| 16 KB answers, 16 | 1.048 | 1.002 | 0.964 |
| 1 KB uploads, 16 | 1.130 | 1.108 | 1.067 |

- **With 64 connections giong and Monoio are level on every ring.** 2% to 5% is well
  inside what the rounds move by themselves (giong's own went from 148k to 233k).
- **With 16 connections Monoio is ahead**: giong serves 6% to 9% fewer 1 KB answers, 9% to 10%
  fewer 1 KB uploads and 6% to 7% fewer 16 KB answers. Only on 16 KB answers against the `defer`
  ring are the two level (0.993).
- Monoio's rings differ less from each other here than in the first runs, also on Linux 6.18, where
  its default ring was about 20% slower on `/json` over 50 connections with `wrk`.

Not measured: more than one core, other connection counts, bare metal.

## Reproducing

Build `bench/giong`, `bench/monoio` and `bench/lab/loadgen` with `cargo build --release`, and
copy the giong binary to `bench/giongC/target/release/bench-giongC` for the control. With
`BENCH` set to the `bench` directory:

```sh
V="control:giongC:3006 giong:giong:3006 monoio-default:monoio:3007 monoio-coop:monoio:3007:MONOIO_RING=coop monoio-defer:monoio:3007:MONOIO_RING=defer"
AB=bench/results/defer-drain/ab-rotating.sh
$AB 20 json-64.csv "--conns 64" $V
$AB 15 16kb-16.csv "--conns 16 --mix /bytes?n=16384" $V
$AB 15 upload-1kb-16.csv "--conns 16 --mix /upload --body 1024" $V
$AB 15 1kb-16.csv "--conns 16 --mix /bytes?n=1024" $V
```
