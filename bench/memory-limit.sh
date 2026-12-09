#!/usr/bin/env bash
# Attacks on giong-http in a memory-limited cgroup, without and with the
# runtime's memory limit (`Builder::memory_limit(0)`, the cgroup's): does the
# process survive, and what do well-behaved clients get meanwhile?
#
#   sudo bench/memory-limit.sh            # every limit, driver, attack, mode
#   LIMITS=128 DRIVERS=io_uring ATTACKS="alloc-ramp" bench/memory-limit.sh
#
# Method (bench/memory-limit/matrix.py has the details)
#   * Limits 64, 128 and 256 MiB: a fresh cgroup v1 child of this shell's
#     memory cgroup per run, with memory.limit_in_bytes set, and a fresh
#     bench/giong-http server in it (2 workers, CPUs 0-1). cgroup v1 leaves
#     kernel socket memory out of the count.
#   * Each attack asks for about 1.5 times the limit: slow uploads (64 KiB of
#     a 1 MB body, then a byte a second), slow heads (32 KB, then a byte a
#     second), HTTP/2 floods (100 streams with 64 KiB of body each), 15,000
#     keep-alive connections, a handler that takes limit*1.5/24 MiB for 1 s
#     per request from 24 clients that start 150 ms apart (alloc-ramp) or all
#     at once (alloc-burst), and a mix.
#   * wrk (2 threads, 32 connections, /json) alone for SOLO s, then during the
#     attack for MEASURE s after RAMP s. good_rps counts 2xx answers.
#   * Pass: alive, 0 OOM kills.
#
# Requires: root (cgroup v1 memory controller writable), wrk, python3,
# taskset, 4 CPUs. Results: bench/results/memory-limit/.
set -euo pipefail
cd "$(dirname "$0")"
OUT=results/memory-limit
mkdir -p "$OUT"
STAMP=$(date -u +%Y%m%dT%H%MZ)
(cd giong-http && cargo build --release -q)
python3 memory-limit/matrix.py giong-http/target/release/bench-giong-http "$OUT/raw-$STAMP.jsonl"
python3 memory-limit/summary.py "$OUT/raw-$STAMP.jsonl" > "$OUT/summary-$STAMP.md"
cat "$OUT/summary-$STAMP.md"
