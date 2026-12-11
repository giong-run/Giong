# A task's waker state in its block

- `instr-raw.txt`: scripts/instr.py measure --rounds 1, main ef4b8f7 (before) and the change
  (after), both drivers, 4-vCPU cloud VM, Linux 6.18, rustc 1.97.0.
- `idle.txt`: the idle-connection rows, 3 rounds each side.
- `prefetch-summary.txt`, `prefetch-raw.csv`: `BASE=ef4b8f7 TASKS="1000 2000 4000 16000
  128000" CONNS="1000 16000" bench/prefetch.sh 5` on a quiet cloud VM: ns per wake-up and
  poll -5.5% (1k), -8.5% (2k), 0.0% (4k), -5.1% (16k), -6.6% (128k); the echo server's
  rows move within run-to-run noise (1k connections +10% req/s, 16k -1.6%).
- `allocs-and-cache.md`: allocations per spawn (counting allocator) and callgrind's cache
  simulator with an Arm Neoverse-N2-sized L1D/L2.
