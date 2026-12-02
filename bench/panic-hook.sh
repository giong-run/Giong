#!/usr/bin/env bash
# What a panicking handler costs the other requests on its worker, with the
# standard panic hook and with giong::observe::install_panic_hook
# (bench/panic-hook, see its src/main.rs; issue #262).
#
#   bench/panic-hook.sh
#
# One worker serves `/` and `/panic`; a client loops on `/` over a keep-alive
# connection while another asks for `/panic` 5 times, with RUST_BACKTRACE=1.
# For each panic: how long the 500 took, and the slowest `/` request in a
# window around it. Built twice: release, and release with debug info.
# ROUNDS runs (default 3) of each. Results: bench/results/panic-hook/
set -euo pipefail
cd "$(dirname "$0")"
ROUNDS=${ROUNDS:-3}
OUT=results/panic-hook
mkdir -p "$OUT"
(cd panic-hook && cargo build -q --release && cargo build -q --profile relwithdebug)
for profile in release relwithdebug; do
  for hook in off on; do
    for round in $(seq "$ROUNDS"); do
      echo "== $profile hook=$hook round $round"
      if [ "$hook" = on ]; then
        HOOK=1 RUST_BACKTRACE=1 panic-hook/target/$profile/bench-panic-hook 2>&1 | grep RESULT
      else
        RUST_BACKTRACE=1 panic-hook/target/$profile/bench-panic-hook 2>&1 | grep RESULT
      fi
    done
  done
done | tee "$OUT/results.txt"
