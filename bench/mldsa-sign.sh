#!/usr/bin/env bash
# What an ML-DSA signature and key pair cost with giong-tls' own ML-DSA
# (src/pq/mldsa_sign.rs, on *ring*'s random numbers) and with aws-lc-rs'.
# See `sign` in mldsa/src/main.rs.
#
#   bench/mldsa-sign.sh
#
# Method
#   * sign.tsv: one hedged signature of a 64-byte message, as a TLS 1.3
#     server signs CertificateVerify, with 32 fresh random bytes from the
#     system each time; the messages differ, so the number of rejected
#     attempts varies as in use. Microseconds: the mean of each timing of
#     20 signatures, then the median and fastest of SIGN_ROUNDS (default
#     2000) timings, one thread pinned to MEASURE_CPU (default 2).
#     Instructions: callgrind, 250 signatures minus 50, over 200 (the
#     random bytes too).
#   * keygen.tsv: one key pair from 32 random bytes, ready to sign (for
#     giong, the key as a server holds it: its parts in the NTT domain and
#     the matrix Â), the same way, KEYGEN_ROUNDS (default 500) timings.
#   * Rows: giong as built for this processor; "AVX2, no AVX-512" a second
#     build without the AVX-512 Keccak (BENCH_NO_AVX512=1); "no AVX2" a
#     third with --cfg giong_pq_portable; aws-lc-rs.
#
# Requires: cargo, valgrind, taskset. Results: bench/results/mldsa-sign/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/mldsa-sign}
CPU=${MEASURE_CPU:-2}
SIGN_ROUNDS=${SIGN_ROUNDS:-2000}
KEYGEN_ROUNDS=${KEYGEN_ROUNDS:-500}
mkdir -p "$OUT"

echo "building..." >&2
(cd mldsa && cargo build --release -q)
(cd mldsa && BENCH_NO_AVX512=1 cargo build --release -q --target-dir target/avx2)
(cd mldsa && RUSTFLAGS="--cfg giong_pq_portable" cargo build --release -q --target-dir target/portable)
BIN=mldsa/target/release/bench-mldsa
AVX2=mldsa/target/avx2/release/bench-mldsa
PORTABLE=mldsa/target/portable/release/bench-mldsa

COMMIT=$(git describe --always --dirty 2>/dev/null || echo unknown)
cat > "$OUT/machine.txt" <<MACHINE
date: $(date -u +%Y-%m-%dT%H:%MZ)
cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')
cores: $(nproc)
avx-512: $(grep -qw avx512vl /proc/cpuinfo && echo yes || echo no)
kernel: $(uname -r)
rustc: $(rustc --version)
commit: $COMMIT
MACHINE

count() { # instructions of a run
  valgrind --tool=callgrind --callgrind-out-file=/dev/null "$@" 2>&1 |
    awk '/Collected/ {print $4}'
}

for what in sign keygen; do
  rounds=$SIGN_ROUNDS
  [ "$what" = keygen ] && rounds=$KEYGEN_ROUNDS
  echo "$what..." >&2
  printf "set\twho\tus_median\tus_fastest\tinstructions\n" > "$OUT/$what.tsv"
  for set in 44 65 87; do
    for row in "giong:$BIN:giong" "giong (AVX2, no AVX-512):$AVX2:giong" \
      "giong (no AVX2):$PORTABLE:giong" "aws-lc-rs:$BIN:aws-lc-rs"; do
      IFS=: read -r name bin who <<< "$row"
      line=$(taskset -c "$CPU" "$bin" "$what" "$who" "$set" "$rounds")
      a=$(count "$bin" "$what-count" "$who" "$set" 50)
      b=$(count "$bin" "$what-count" "$who" "$set" 250)
      printf "ML-DSA-%s\t%s\t%s\t%s\t%s\n" "$set" "$name" \
        "$(echo "$line" | awk '{print $2}')" "$(echo "$line" | awk '{print $4}')" \
        $(( (b - a) / 200 )) >> "$OUT/$what.tsv"
    done
  done
done

for f in sign keygen; do echo "== $f"; cat "$OUT/$f.tsv"; done
