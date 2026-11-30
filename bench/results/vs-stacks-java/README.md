# Spring Boot with a capped heap and as a GraalVM native image

Asked on X after the [`vs-stacks`](../vs-stacks/README.md) run: with its defaults the JVM
sizes its heap from the machine's RAM, so its RSS shows what it was allowed to take. What
is the floor with a capped heap, and as a GraalVM native image?

`OUT=results/vs-stacks-java SERVERS="giong-web spring-boot spring-boot-xmx256m spring-native" bench/vs-stacks.sh 3`,
2026-11-30, same machine, scenarios and app as `vs-stacks`:

- `spring-boot`: the same fat jar as in `vs-stacks`, JVM defaults (Java 21.0.13, G1, heap
  up to a quarter of the VM's 16 GB).
- `spring-boot-xmx256m`: the same jar with `-Xmx256m`. 256 MiB is the smallest power of
  two that held 10,000 idle connections: with 128 MiB the JVM ran out of heap at about
  6,500 connections, with 64 and 32 MiB sooner.
- `spring-native`: the same app compiled with GraalVM `native-image` 25.0.4
  (`mvn -Pnative native:compile`, Spring Boot's AOT processing), run with its defaults.

One giong worker; servers pinned to CPUs 0-1, the load generators to CPUs 2-3; median
of three rounds, a fresh server per scenario. [`machine.txt`](machine.txt),
[`raw.csv`](raw.csv), [`size.csv`](size.csv), [`summary.txt`](summary.txt).

## Resident memory (RSS, MiB)

| Server | Warm, no traffic | 10,000 idle conns | 2,000 req/s steady | Peak, saturated |
|---|---:|---:|---:|---:|
| **giong-web** | **3.7** | **15.2** | **3.8** | **7.3** |
| Spring Boot, native image | 106.1 (29x) | 264.2 (17x) | 87.2 (23x) | 197.5 (27x) |
| Spring Boot, `-Xmx256m` | 243.7 (67x) | 377.0 (25x) | 260.3 (68x) | 292.8 (40x) |
| Spring Boot, JVM defaults | 247.3 (68x) | 389.4 (26x) | 281.8 (74x) | 545.1 (75x) |

- **Capping the heap barely moves the steady numbers** (260 against 282 MiB at
  2,000 req/s). It does cap the saturated peak (293 against 545 MiB): under defaults the
  JVM grows its heap under load and keeps it.
- **The native image is the real floor**: 87 MiB at 2,000 req/s, 3.2x less than the JVM,
  still 23x giong-web.

## Latency and throughput

At 2,000 req/s (50 connections, `GET /users`), ms, median over three rounds:

| Server | p50 | p99 (range) | p99.9 | Saturated req/s |
|---|---:|---:|---:|---:|
| **giong-web** | **0.24** | **0.79** (0.76-0.94) | **3.22** | **32,375** |
| Spring Boot, `-Xmx256m` | 0.42 | 2.56 (2.41-3.55) | 6.95 | 10,131 |
| Spring Boot, JVM defaults | 0.43 | 3.69 (2.90-5.50) | 20.54 | 10,500 |
| Spring Boot, native image | 0.83 | 8.47 (8.04-11.50) | 25.78 | 5,633 |

The native image trades speed for memory: with its defaults (Serial GC, no JIT) it serves
about half the JVM's saturated throughput and its p99 is 2.3 to 3.3 times the JVM's.
Saturated req/s comes from wrk on the same machine; it is indicative only.

## Deploy size

| What ships | MB |
|---|---:|
| giong-web, stripped binary | 1.30 |
| Spring Boot native image + the 6 JDK `.so` files `native-image` puts beside it | 94.41 (72x) |
| Spring Boot, JDK 21 + fat jar | 319.78 (245x) |

A profile-guided native build, run afterwards: [`../vs-stacks-java-pgo/`](../vs-stacks-java-pgo/README.md).
PGO gives the native image 23% more throughput and 27% less RSS, but it still serves about
a third of the JVM's saturated throughput.

## Limits

- Only `-Xmx` was tried. Other JVM settings that shrink RSS (fewer Tomcat threads, a
  smaller `-Xss`, `-XX:MaxMetaspaceSize`, a smaller code cache, `-XX:+UseSerialGC`, CDS
  or CRaC) and native-image options (`-R:MaxHeapSize`, G1 on Oracle GraalVM) were
  not, and would move these numbers.
- One small VM, loopback, a small JSON API. See [`vs-stacks`](../vs-stacks/README.md) for
  the other stacks and the method.
