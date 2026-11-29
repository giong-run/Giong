#!/usr/bin/env bash
# Gióng's HTTP/2 frame code against the code Vest generates from the same
# formats (verify/h2_frame.vest): bench/vest-frames, which compiles
# giong-http/src/h2/frame.rs and verify/h2_frame_vest.rs as they are, checks
# both give the same answers, then times each (best of 30 runs, pinned to one
# CPU: CPU, default 2), ROUNDS times (default 3). docs/verus.md says why Gióng
# ships its own code with a proof that it equals Vest's formats.
# Results: bench/results/vest-frames/
set -euo pipefail
cd "$(dirname "$0")/vest-frames"
ROUNDS=${ROUNDS:-3}
CPU=${CPU:-2}
cargo build --release -q
rustc --version
for _ in $(seq "$ROUNDS"); do
    taskset -c "$CPU" target/release/bench-vest-frames
    echo
done
