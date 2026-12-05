#!/usr/bin/env bash
# What an ML-DSA-65 certificate chain costs a TLS 1.3 client compared with
# an ECDSA P-256 one, with giong-tls' own ML-DSA verification (on *ring*)
# and with aws-lc-rs'. See mldsa/src/main.rs.
#
#   bench/mldsa.sh
#
# Method
#   * Each chain is root, intermediate, leaf, made by OpenSSL 3.5
#     (mldsa/certs/). The server, rustls on aws-lc-rs (which signs with
#     ML-DSA), sends leaf and intermediate; the client checks the two
#     certificate signatures and CertificateVerify. X25519 on both sides,
#     TLS 1.3, full handshakes in memory, one thread pinned to MEASURE_CPU
#     (default 2), release build with LTO.
#   * Row mldsa65-elided: the server sends the leaf alone and the client
#     trusts the intermediate (intermediate elision): two signatures.
#   * bytes.tsv: TLS bytes each way of one handshake.
#   * instructions.tsv: the client's instructions per handshake, under
#     callgrind counting only `client_side`: the run of 140 handshakes
#     minus the run of 40, over 100.
#   * wall.tsv: microseconds per handshake, both ends and the client
#     alone, over HANDSHAKES (default 1000), the rows in turn for ROUNDS
#     (default 5) rounds: median and fastest. On a shared machine only the
#     order of the rows means much.
#   * verify.tsv: one ML-DSA verification of a 64-byte message, each
#     parameter set: microseconds (median and fastest of VERIFY_ROUNDS,
#     default 2000, timings of 20) and instructions (250 minus 50, over
#     200). giong's is the text of giong-tls/src/pq compiled into the
#     benchmark; "AVX2, no AVX-512" is a second build without the
#     AVX-512 Keccak (BENCH_NO_AVX512=1: what a processor with AVX2 alone
#     runs), "no AVX2" a third with --cfg giong_pq_portable.
#
# Requires: cargo, valgrind, taskset, python3. Results: bench/results/mldsa/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/mldsa}
CPU=${MEASURE_CPU:-2}
ROUNDS=${ROUNDS:-5}
HANDSHAKES=${HANDSHAKES:-1000}
VERIFY_ROUNDS=${VERIFY_ROUNDS:-2000}
mkdir -p "$OUT"

echo "building..." >&2
(cd mldsa && cargo build --release -q)
(cd mldsa && BENCH_NO_AVX512=1 cargo build --release -q --target-dir target/avx2)
(cd mldsa && RUSTFLAGS="--cfg giong_pq_portable" cargo build --release -q --target-dir target/portable)
BIN=mldsa/target/release/bench-mldsa
AVX2=mldsa/target/avx2/release/bench-mldsa
PORTABLE=mldsa/target/portable/release/bench-mldsa

COMMIT=$(git describe --always --dirty 2>/dev/null || echo unknown)
MACHINE="date: $(date -u +%Y-%m-%dT%H:%MZ)
cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')
cores: $(nproc)
avx-512: $(grep -qw avx512vl /proc/cpuinfo && echo yes || echo no)
kernel: $(uname -r)
rustc: $(rustc --version)
commit: $COMMIT"
echo "$MACHINE" > "$OUT/machine.txt"

count() { # instructions of a run
  valgrind --tool=callgrind --callgrind-out-file=/dev/null "$@" 2>&1 |
    awk '/Collected/ {print $4}'
}

echo "bytes and instructions..." >&2
printf "chain\tclient\tclient_to_server\tserver_to_client\n" > "$OUT/bytes.tsv"
printf "chain\tclient\tclient_instructions\n" > "$OUT/instructions.tsv"
for chain in p256 mldsa65 mldsa65-elided; do
  for client in giong aws-lc-rs; do
    line=$("$BIN" handshake "$chain" "$client" 1)
    up=$(echo "$line" | awk '{print $2}')
    down=$(echo "$line" | awk '{print $4}')
    printf "%s\t%s\t%s\t%s\n" "$chain" "$client" "$up" "$down" >> "$OUT/bytes.tsv"
    a=$(count --toggle-collect='*client_side*' "$BIN" handshake "$chain" "$client" 40)
    b=$(count --toggle-collect='*client_side*' "$BIN" handshake "$chain" "$client" 140)
    printf "%s\t%s\t%s\n" "$chain" "$client" $(( (b - a) / 100 )) >> "$OUT/instructions.tsv"
  done
done

echo "wall time..." >&2
printf "round\tchain\tclient\tus_both\tus_client\n" > "$OUT/wall-rounds.tsv"
for round in $(seq 1 "$ROUNDS"); do
  for chain in p256 mldsa65 mldsa65-elided; do
    for client in giong aws-lc-rs; do
      line=$(taskset -c "$CPU" "$BIN" handshake "$chain" "$client" "$HANDSHAKES")
      printf "%s\t%s\t%s\t%s\t%s\n" "$round" "$chain" "$client" \
        "$(echo "$line" | awk '{print $6}')" "$(echo "$line" | awk '{print $8}')" >> "$OUT/wall-rounds.tsv"
    done
  done
done
# Median and fastest of each row over the rounds.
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

echo "verification alone..." >&2
printf "set\tverifier\tus_median\tus_fastest\tinstructions\n" > "$OUT/verify.tsv"
for set in 44 65 87; do
  for row in "giong:$BIN:giong" "giong (AVX2, no AVX-512):$AVX2:giong" \
    "giong (no AVX2):$PORTABLE:giong" "aws-lc-rs:$BIN:aws-lc-rs"; do
    IFS=: read -r name bin who <<< "$row"
    line=$(taskset -c "$CPU" "$bin" verify "$who" "$set" "$VERIFY_ROUNDS")
    a=$(count "$bin" verify-count "$who" "$set" 50)
    b=$(count "$bin" verify-count "$who" "$set" 250)
    printf "ML-DSA-%s\t%s\t%s\t%s\t%s\n" "$set" "$name" \
      "$(echo "$line" | awk '{print $2}')" "$(echo "$line" | awk '{print $4}')" $(( (b - a) / 200 )) >> "$OUT/verify.tsv"
  done
done

for f in bytes instructions wall verify; do echo "== $f"; cat "$OUT/$f.tsv"; done
