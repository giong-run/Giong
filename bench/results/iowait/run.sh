#!/usr/bin/env bash
# How the kernel accounts an idle giong server: idle or iowait ticks of every CPU
# (the `cpu` line of /proc/stat) while examples/echo runs with no client.
# Run on a quiet machine from the repository root: bench/results/iowait/run.sh [seconds]
set -euo pipefail
secs="${1:-4}"
cargo build --release --example echo >/dev/null 2>&1
snap() { awk '/^cpu /{print $5, $6}' /proc/stat; }
one() { # one <label> [VAR=value ...]
    local label="$1"; shift
    env "$@" ./target/release/examples/echo 127.0.0.1:0 >/dev/null 2>&1 &
    local pid=$!
    sleep 1
    local a b
    read -r -a a <<<"$(snap)"
    sleep "$secs"
    read -r -a b <<<"$(snap)"
    kill "$pid"; wait "$pid" 2>/dev/null || true
    echo "$label,$(nproc),$secs,$((b[0] - a[0])),$((b[1] - a[1]))"
}
echo "case,cpus,seconds,idle_ticks,iowait_ticks"
one "io_uring (kernel default: GIONG_IOWAIT=on)" GIONG_DRIVER=io_uring GIONG_IOWAIT=on
one "io_uring" GIONG_DRIVER=io_uring
one "epoll" GIONG_DRIVER=epoll
