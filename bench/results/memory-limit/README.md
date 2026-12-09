# bench/memory-limit.sh

Attacks on giong-http inside a memory-limited cgroup (64, 128 and 256 MiB), without
(`off`) and with (`on`) the runtime's memory limit, `Builder::memory_limit(0)` (the
cgroup's). Does the process survive (alive, 0 OOM kills), and what do well-behaved
clients get during and after the attack? Method in the script's header and in
`bench/memory-limit/matrix.py`.

Machine: cloud VM, 4 vCPUs (Intel Xeon @ 2.10 GHz; server on CPUs 0-1 with 2 workers,
wrk on CPUs 2-3), Linux 6.18.44, cgroup v1 (kernel socket memory is not counted),
Rust 1.100.1, 2026-12-08. `raw-*.jsonl` holds every run, `summary-*.md` one row per run.

| File | What |
|---|---|
| `summary-20261208T1014Z.md` | Round 1, all attacks, **before** the fixes below (kept for the record) |
| `summary-20261208T1042Z.md` | Allocation attacks (alloc-ramp, alloc-burst, mixed), 3 rounds, final code |
| `summary-20261208T1107Z.md` | Floods (slow-upload, slow-head, h2-flood, conn-flood), 1 round, final code |

## Results (final code)

Allocation attacks, survived / runs (3 rounds x 2 drivers):

| Attack | Limit | off | on |
|---|---:|---:|---:|
| alloc-ramp | 64 MiB | 6/6 | 6/6 |
| alloc-ramp | 128 MiB | 5/6 | 6/6 |
| alloc-ramp | 256 MiB | 2/6 | 6/6 |
| alloc-burst | 64 MiB | 0/6 | 1/6 |
| alloc-burst | 128 MiB | 0/6 | 2/6 |
| alloc-burst | 256 MiB | 0/6 | 3/6 |
| mixed | 64 MiB | 5/6 | 6/6 |
| mixed | 128 MiB | 5/6 | 6/6 |
| mixed | 256 MiB | 0/6 | 6/6 |
| **all** | | **23/54** | **42/54** |

- alloc-ramp and mixed: 36/36 survive with the limit, 23/36 without.
- After the attack (1 s after it stops, then 2 s of wrk), 39 of the 42 surviving runs with
  the limit serve at least half their solo rate again (median 1.00x); without the limit 11
  of 23 do (median 0.00x: the server is alive but still refuses).
- Floods: 24/24 survive both ways. Median ratio under attack (2xx/s during the attack over
  2xx/s alone): off 0.92, on 0.93. The existing protections (the connection budget,
  `min_free_memory`) already hold them, and cgroup v1 leaves socket memory out.

## Losses

- alloc-burst (24 requests that each take 1.5 x limit / 24 at the same instant) still kills
  12 of 18 runs with the limit: the memory is taken faster than a reading every 1 ms can
  see it. Phase 1 has no per-request ledger; a burst like this needs one.
- During allocation attacks, well-behaved clients get about 1% of their solo rate with the
  limit (refusals with E0082 until memory comes back). Without the limit they also get
  about 0% in most runs (other refusals, or the process dies); in 3 runs without the limit
  they kept 72-81% and the process survived those.
- 64 MiB, io_uring, conn-flood: ratio 0.27 with the limit vs 0.65 without (11,470 E0082
  refusals while 15,000 idle connections sat near the limit). The other 23 flood runs show
  no such gap.

## Fixes found with this bench (between round 1 and the final code)

Round 1 (summary-20261208T1014Z.md) survived 30/42 with the limit vs 32/42 without. Causes:

- Page cache counted as free: subtracting all of it lets the kernel evict the binary's own
  pages and thrash at the limit. Now the working set (usage - inactive_file), as kubelet.
- A herd after Refuse: every client came back at once and pushed past the limit. Now a
  stage steps down one at a time after 100 ms, and giong-http admits work back over 1 s.
- A request larger than the margin: from 17% left to 0 between two readings. Now twice the
  largest growth seen within 20 ms (halving every 5 s) is reserved, readings come every 1 ms
  near the edge, and Cut acts only at a real 2% left.
