#!/usr/bin/env bash
# What ECDSA P-384 costs a TLS 1.3 client with giong-tls' own verification
# (on *ring*), with *ring*'s and with aws-lc-rs'. See p384/src/main.rs.
#
#   bench/p384.sh
#
# Method
#   * verify.tsv: one verification of a SHA-384 signature of a 64-byte
#     message, hashing included: microseconds (median and fastest of
#     VERIFY_ROUNDS, default 2000, timings of 20, one thread pinned to
#     MEASURE_CPU, default 2) and instructions (callgrind, 250 runs minus
#     50, over 200). giong's is the text of giong-tls/src/pq compiled into
#     the benchmark; "giong (no ADX)" is a second build with
#     --cfg giong_pq_portable, the code processors without BMI2 and ADX
#     run (and every other architecture).
#   * instructions.tsv, wall.tsv: full TLS 1.3 handshakes in memory on a
#     chain of root, intermediate and leaf on P-384 or P-256 (rcgen); the
#     server (rustls on aws-lc-rs) sends leaf and intermediate, so the
#     client checks three signatures. X25519 on every client. The client's
#     instructions per handshake under callgrind counting `client_side`
#     alone (140 handshakes minus 40, over 100); microseconds per
#     handshake over HANDSHAKES (default 1000), both ends and the client
#     alone, the rows in turn for ROUNDS (default 5) rounds: median and
#     fastest. On a shared machine only the order of the rows means much.
#
# Requires: cargo, valgrind, taskset, python3. Results: bench/results/p384/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/p384}
CPU=${MEASURE_CPU:-2}
ROUNDS=${ROUNDS:-5}
HANDSHAKES=${HANDSHAKES:-1000}
VERIFY_ROUNDS=${VERIFY_ROUNDS:-2000}
mkdir -p "$OUT"

echo "building..." >&2
(cd p384 && cargo build --release -q)
(cd p384 && RUSTFLAGS="--cfg giong_pq_portable" cargo build --release -q --target-dir target/portable)
BIN=p384/target/release/bench-p384
PORTABLE=p384/target/portable/release/bench-p384

COMMIT=$(git describe --always --dirty 2>/dev/null || echo unknown)
cat > "$OUT/machine.txt" <<INFO
date: $(date -u +%Y-%m-%dT%H:%MZ)
cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')
cores: $(nproc)
bmi2+adx: $(grep -qw adx /proc/cpuinfo && grep -qw bmi2 /proc/cpuinfo && echo yes || echo no)
kernel: $(uname -r)
rustc: $(rustc --version)
ring: $(grep -A1 '^name = "ring"' p384/Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p')
aws-lc-rs: $(grep -A1 '^name = "aws-lc-rs"' p384/Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p')
commit: $COMMIT
INFO

count() { # instructions of a run
  valgrind --tool=callgrind --callgrind-out-file=/dev/null "$@" 2>&1 |
    awk '/Collected/ {print $4}'
}

ROWS="p384:giong p384:ring p384:aws-lc-rs p256:ring p256:aws-lc-rs"

echo "verification alone..." >&2
printf "verifier\tus_median\tus_fastest\tinstructions\n" > "$OUT/verify.tsv"
for row in "giong:$BIN:giong" "giong (no ADX):$PORTABLE:giong" "ring:$BIN:ring" "aws-lc-rs:$BIN:aws-lc-rs"; do
  IFS=: read -r name bin who <<< "$row"
  line=$(taskset -c "$CPU" "$bin" verify "$who" "$VERIFY_ROUNDS")
  a=$(count "$bin" verify-count "$who" 50)
  b=$(count "$bin" verify-count "$who" 250)
  printf "%s\t%s\t%s\t%s\n" "$name" \
    "$(echo "$line" | awk '{print $2}')" "$(echo "$line" | awk '{print $4}')" $(( (b - a) / 200 )) >> "$OUT/verify.tsv"
done

echo "handshake instructions..." >&2
printf "chain\tclient\tclient_instructions\n" > "$OUT/instructions.tsv"
for row in $ROWS; do
  IFS=: read -r chain client <<< "$row"
  a=$(count --toggle-collect='*client_side*' "$BIN" handshake "$chain" "$client" 40)
  b=$(count --toggle-collect='*client_side*' "$BIN" handshake "$chain" "$client" 140)
  printf "%s\t%s\t%s\n" "$chain" "$client" $(( (b - a) / 100 )) >> "$OUT/instructions.tsv"
done

echo "handshake wall time..." >&2
printf "round\tchain\tclient\tus_both\tus_client\n" > "$OUT/wall-rounds.tsv"
for round in $(seq 1 "$ROUNDS"); do
  for row in $ROWS; do
    IFS=: read -r chain client <<< "$row"
    line=$(taskset -c "$CPU" "$BIN" handshake "$chain" "$client" "$HANDSHAKES")
    printf "%s\t%s\t%s\t%s\t%s\n" "$round" "$chain" "$client" \
      "$(echo "$line" | awk '{print $2}')" "$(echo "$line" | awk '{print $4}')" >> "$OUT/wall-rounds.tsv"
  done
done
python3 - "$OUT/wall-rounds.tsv" > "$OUT/wall.tsv" <<'PY'
import sys
rows = {}
for line in open(sys.argv[1]).read().splitlines()[1:]:
    _, chain, client, both, alone = line.split("\t")
    rows.setdefault((chain, client), []).append((float(both), float(alone)))
print("chain\tclient\tus_both_median\tus_both_fastest\tus_client_median\tus_client_fastest")
for (chain, client), runs in rows.items():
    both = sorted(r[0] for r in runs)
    alone = sorted(r[1] for r in runs)
    mid = (len(runs) - 1) // 2
    print(f"{chain}\t{client}\t{both[mid]}\t{both[0]}\t{alone[mid]}\t{alone[0]}")
PY

for f in verify instructions wall; do echo "== $f"; cat "$OUT/$f.tsv"; done
