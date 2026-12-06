# io_uring ring size: why the default stays at 1,024 entries

On one core, Gióng's HTTP server holds about 0.17 MB more resident memory than the same
program on Tokio. This page shows where that memory goes, and why Gióng keeps it. Measured on
a 4-vCPU cloud VM with Linux 6.18.44 on 2026-12-06, at main 748c6355. The raw numbers are in
`raw.txt`.

## Where it goes

Each io_uring worker maps a submission queue (SQ) of `Builder::ring_entries` entries (1,024
by default) and a completion queue (CQ) four times that size. Both are mapped with
`MAP_POPULATE` and written cyclically, so they become resident.
`/proc/<pid>/smaps` after the pipelined load of `bench/run.sh` (1 core, 50 connections)
shows the two io_uring mappings at 72 kB and 64 kB: 136 KiB for the worker. At 128 entries
they no longer show (under 20 kB), and RSS was 3,428 kB instead of 3,800 kB in that run. Tokio
has no rings, so this is most of the one-core gap that is left after
[`../quiet-release`](../quiet-release/README.md).

## Why not a smaller ring

We measured with a temporary build that took the ring size from an environment variable. It
counted the largest submission per `io_uring_enter`, the largest batch of completions drained,
how often the SQ was full, and CQ overflows. That code is not in the repository.

- **50 connections**: at most 82 SQEs per enter and 122-135 CQEs per drain. A 128-entry ring
  would do here, and requests per second at 128 matched 1,024 within the VM's noise (3
  rounds, `raw.txt`).
- **2,000 connections** (wrk with 3 threads on the other CPUs): a fixed 256-entry ring
  filled its SQ and overflowed its CQ (10 or more overflows a run), and `json` p99 went from
  9.4-16.5 ms to 26.4-50.2 ms, 2-3 times higher. The 1,024-entry ring never overflowed.

A smaller fixed default would therefore trade 136 KiB per worker for overflows and a worse
tail on large servers. A service that knows its load is small can still ask for less with
`Builder::ring_entries`.

## Why not a ring that grows

Linux 6.13 added `IORING_REGISTER_RESIZE_RINGS`, which could start a ring small and grow it on
the first SQ-full or overflow, with `ring_entries` as the cap. We decided against it for now,
because resizing a live ring still has open kernel bugs:

- CVE-2026-23275: task work running during a resize, rated high, fixed in 6.18.19 and 6.19.9.
- A bug copying the SQ array during a resize, patched in June 2026.
- Accesses to `ctx->rings` that a resize can free, reported on 7.0-rc kernels, with an
  fdinfo use-after-free read.

We will look at growing rings again once those races are settled in the kernels Gióng
supports. Until then the default stays at 1,024 entries, and this 136 KiB per worker is a
stated cost.
