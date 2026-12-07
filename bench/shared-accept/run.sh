#!/usr/bin/env bash
# Accept rate and connect-to-first-byte latency of a listening socket that
# every worker accepts from (`TcpListener::from_std` on duplicates of one
# socket), with io_uring's multishot accept and with the readiness path
# (`GIONG_SHARED_ACCEPT=poll`), on io_uring and epoll; and with worker 1
# blocking its thread half of the time (BLOCK_MS on, BLOCK_MS off).
#
#   bench/shared-accept/run.sh [ROUNDS] [SECS]
#
# Writes JSON lines to bench/results/shared-accept/raw-<date>.jsonl.
set -euo pipefail
cd "$(dirname "$0")/../.."
ROUNDS="${1:-3}"
SECS="${2:-5}"
CLIENTS="${CLIENTS:-8}"
cargo build --release --example shared_accept_rate --quiet
bin="${CARGO_TARGET_DIR:-target}/release/examples/shared_accept_rate"
out="bench/results/shared-accept/raw-$(date -u +%Y-%m-%d).jsonl"
mkdir -p "$(dirname "$out")"
for round in $(seq 1 "$ROUNDS"); do
    for workers in 2 4; do
        for block in 0 50; do
            env GIONG_DRIVER=io_uring "$bin" bind "$workers" "$SECS" "$CLIENTS" "$block" | tee -a "$out"
            env GIONG_DRIVER=io_uring "$bin" shared "$workers" "$SECS" "$CLIENTS" "$block" | tee -a "$out"
            env GIONG_DRIVER=io_uring GIONG_SHARED_ACCEPT=poll "$bin" shared "$workers" "$SECS" "$CLIENTS" "$block" | tee -a "$out"
            env GIONG_DRIVER=epoll "$bin" shared "$workers" "$SECS" "$CLIENTS" "$block" | tee -a "$out"
        done
    done
done
