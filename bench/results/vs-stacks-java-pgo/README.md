# Spring Boot native image with profile-guided optimization

Asked on X after [`vs-stacks-java`](../vs-stacks-java/README.md): the native image runs
at about half the JVM's throughput because nothing optimizes its hot paths at run time.
How much of that gap does a profile-guided (PGO) native build close?

`OUT=results/vs-stacks-java-pgo SERVERS="giong-web spring-boot spring-boot-xmx256m spring-native spring-native-pgo" bench/vs-stacks.sh 3`,
2026-11-30, same app, scenarios and kind of machine as `vs-stacks-java`, with one more
server:

- `spring-native-pgo`: Oracle GraalVM 25.0.4 `native-image` with PGO. The script builds an
  instrumented image (`--pgo-instrument`), runs it for about 90 s on this benchmark's own
  requests (wrk, 64 connections, 20 s each on `/users`, `/json` and `/users/:id`, then
  30 s of 2,000 req/s on `/users`), and builds the final image with `--pgo` from that
  profile. With a profile, `native-image` also compiles at `-O3` instead of `-O2`; both
  images target x86-64-v3.

The other four servers are the same as in `vs-stacks-java` and were run again here, so
that every number below comes from one run. One giong worker; servers pinned to CPUs 0-1,
load generators to CPUs 2-3; median of three rounds, a fresh server per scenario.
[`machine.txt`](machine.txt), [`raw.csv`](raw.csv), [`size.csv`](size.csv),
[`summary.txt`](summary.txt).

## Results

| Server | RSS at 2,000 req/s | p50 | p99 (range) | p99.9 | Saturated req/s | Deploy |
|---|---:|---:|---:|---:|---:|---:|
| **giong-web** | **3.9 MiB** | **0.16 ms** | **0.45** (0.45-0.71) | **2.71** | **36,015** | **1.3 MB** |
| Spring Boot, JVM defaults | 314.6 | 0.30 | 2.09 (1.33-2.32) | 7.92 | 20,549 | 320 MB |
| Spring Boot, `-Xmx256m` | 253.6 | 0.27 | 2.09 (1.53-2.11) | 5.27 | 19,980 | 320 MB |
| Spring Boot, native image | 84.2 | 0.61 | 6.78 (6.72-7.22) | 12.29 | 5,978 | 94 MB |
| Spring Boot, native image + PGO | 61.3 | 0.50 | 5.90 (5.33-6.33) | 11.67 | 7,339 | 68 MB |

Deploy is the image plus the 6 JDK `.so` files `native-image` puts beside it, or the JDK
plus the fat jar. Latency in ms at 2,000 req/s, 50 connections.

- **PGO helps on every count**: 23% more saturated throughput (7,339 against 5,978
  req/s), p99 13% lower (5.90 against 6.78 ms), 27% less RSS at 2,000 req/s (61 against
  84 MiB) and a 28% smaller binary (66.6 against 92.9 MB).
- **It closes little of the gap to the JVM**: the PGO image serves 36% of the JVM's
  saturated throughput (29% without PGO), and its p99 is still 2.8 times the JVM's.
- giong-web against the PGO image: 16x less RSS at 2,000 req/s, 4.9x the saturated
  throughput, p99 13x lower.

## Limits

- Saturated throughput comes from wrk on the same machine. Between this run and
  `vs-stacks-java` (same VM type, a few hours apart) the JVM's saturated throughput went
  from 10,500 to 20,549 req/s and giong's from 32,375 to 36,015, so compare servers
  within one run, not across runs.
- The profile was trained on the exact requests that are then measured, which is the
  best case for PGO. Native-image options other than PGO (G1, `-R:MaxHeapSize`, `-march`)
  were not tried.
