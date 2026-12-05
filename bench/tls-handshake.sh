#!/usr/bin/env bash
# What a new TLS 1.3 connection costs with the post-quantum key exchange
# giong-tls offers first (X25519MLKEM768, on an ML-KEM-768 of its own)
# against the X25519 it offered before, and against tokio-rustls with
# rustls' defaults (aws-lc-rs, X25519MLKEM768) and on *ring* (X25519).
# See tls-handshake/src/main.rs.
#
#   bench/tls-handshake.sh
#
# Method
#   * Client and server on one thread over loopback, pinned to MEASURE_CPU
#     (default 2), release build with LTO. A connection is: connect,
#     handshake with an ECDSA P-256 certificate, one byte each way, close.
#     `full` handshakes verify the certificate; `resumed` ones use a ticket
#     (the key exchange still runs: psk_dhe_ke).
#   * instructions.tsv: instructions per connection, both ends together,
#     under callgrind: the run of 140 connections minus the run of 40,
#     over 100. One run each: keys and signatures are random, so a count
#     repeats to about 0.1%, not to the instruction.
#   * wall.tsv: microseconds per connection over CONNECTIONS (default 2000)
#     connections, the rows taken in turn for ROUNDS (default 9) rounds:
#     median and fastest. On a shared machine only the order of the rows
#     means much.
#   * kem.tsv: ML-KEM-768 alone, as one key exchange uses it (a key pair,
#     an encapsulation, a decapsulation): microseconds each, median and
#     fastest of KEM_ROUNDS (default 3000) timings of 20; for giong also
#     a hundred Keccak permutations, of one state and of four at once.
#     kem-instructions.tsv: instructions for the three together (300 key
#     exchanges minus 100, over 200). giong's is the text of
#     giong-tls/src/pq compiled into the benchmark.
#   * The rows "AVX2, no AVX-512" are a second build without the AVX-512
#     Keccak (BENCH_NO_AVX512=1): the code a processor with AVX2 alone
#     runs. The rows "no AVX2" are a third with --cfg giong_pq_portable:
#     the code giong runs on a processor without AVX2 and BMI, and on
#     other architectures, measured on this one.
#
# Requires: cargo, valgrind, taskset, awk. Results:
# bench/results/tls-handshake/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/tls-handshake}
CPU=${MEASURE_CPU:-2}
ROUNDS=${ROUNDS:-9}
CONNECTIONS=${CONNECTIONS:-2000}
mkdir -p "$OUT"

KEM_ROUNDS=${KEM_ROUNDS:-3000}

echo "building..." >&2
(cd tls-handshake && cargo build --release -q)
(cd tls-handshake && BENCH_NO_AVX512=1 cargo build --release -q --target-dir target/avx2)
(cd tls-handshake && RUSTFLAGS="--cfg giong_pq_portable" cargo build --release -q --target-dir target/portable)
BIN=tls-handshake/target/release/bench-tls-handshake
AVX2=tls-handshake/target/avx2/release/bench-tls-handshake
PORTABLE=tls-handshake/target/portable/release/bench-tls-handshake

# Asked before anything is written: the results are tracked files.
COMMIT=$(git describe --always --dirty 2>/dev/null || echo unknown)
{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "avx-512: $(grep -qw avx512vl /proc/cpuinfo && echo yes || echo no)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "valgrind: $(valgrind --version)"
  echo "pinned to cpu: $CPU"
  echo "commit: $COMMIT"
} > "$OUT/machine.txt"

# name | key exchange | driver | stack | environment | binary
ROWS=(
  "giong|X25519MLKEM768 (own ML-KEM)|io_uring|giong|GIONG_DRIVER=io_uring|$BIN"
  "giong|X25519MLKEM768 (own ML-KEM)|epoll|giong|GIONG_DRIVER=epoll|$BIN"
  "giong|X25519MLKEM768 (own ML-KEM, AVX2, no AVX-512)|io_uring|giong|GIONG_DRIVER=io_uring|$AVX2"
  "giong|X25519MLKEM768 (own ML-KEM, no AVX2)|io_uring|giong|GIONG_DRIVER=io_uring|$PORTABLE"
  "giong|X25519|io_uring|giong|GIONG_DRIVER=io_uring GIONG_TLS_KX=classical|$BIN"
  "giong|X25519|epoll|giong|GIONG_DRIVER=epoll GIONG_TLS_KX=classical|$BIN"
  "tokio-rustls (aws-lc-rs)|X25519MLKEM768|epoll|tokio-rustls||$BIN"
  "tokio-rustls (ring)|X25519|epoll|tokio-rustls-ring||$BIN"
)

instructions() { # environment, binary, its arguments
  local env=$1 out
  shift
  out=$(mktemp)
  # shellcheck disable=SC2086
  env $env valgrind --tool=callgrind --callgrind-out-file=/dev/null \
    "$@" 2>"$out" >/dev/null
  grep -o 'Collected : [0-9]*' "$out" | grep -o '[0-9]*$'
  rm -f "$out"
}

echo "counting instructions..." >&2
{
  printf 'stack\tkey exchange\tdriver\thandshake\tinstructions per connection\n'
  for row in "${ROWS[@]}"; do
    IFS='|' read -r name kx driver stack env bin <<<"$row"
    for mode in full resumed; do
      few=$(instructions "$env" "$bin" "$stack" "$mode" 40)
      many=$(instructions "$env" "$bin" "$stack" "$mode" 140)
      printf '%s\t%s\t%s\t%s\t%d\n' "$name" "$kx" "$driver" "$mode" $(((many - few) / 100))
    done
  done
} > "$OUT/instructions.tsv"

echo "timing..." >&2
raw=$(mktemp)
for round in $(seq "$ROUNDS"); do
  for row in "${ROWS[@]}"; do
    IFS='|' read -r name kx driver stack env bin <<<"$row"
    for mode in full resumed; do
      # shellcheck disable=SC2086
      us=$(env $env taskset -c "$CPU" "$bin" "$stack" "$mode" "$CONNECTIONS")
      printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$kx" "$driver" "$mode" "$round" "$us" >> "$raw"
    done
  done
done
{
  printf 'stack\tkey exchange\tdriver\thandshake\tmedian us\tfastest us\n'
  for row in "${ROWS[@]}"; do
    IFS='|' read -r name kx driver stack env bin <<<"$row"
    for mode in full resumed; do
      awk -F'\t' -v n="$name" -v k="$kx" -v d="$driver" -v m="$mode" \
        '$1 == n && $2 == k && $3 == d && $4 == m { print $6 }' "$raw" | sort -n |
        awk -v n="$name" -v k="$kx" -v d="$driver" -v m="$mode" \
          '{ v[NR] = $1 } END { printf "%s\t%s\t%s\t%s\t%.1f\t%.1f\n", n, k, d, m, v[int((NR + 1) / 2)], v[1] }'
    done
  done
} > "$OUT/wall.tsv"
{
  printf 'stack\tkey exchange\tdriver\thandshake\tround\tus per connection\n'
  cat "$raw"
} > "$OUT/wall-rounds.tsv"
rm -f "$raw"

echo "ML-KEM alone..." >&2
KEMS=("giong|$BIN|giong" "giong (AVX2, no AVX-512)|$AVX2|giong" "giong (no AVX2)|$PORTABLE|giong"
  "aws-lc-rs|$BIN|aws-lc-rs")
{
  printf 'ML-KEM-768\toperation\tmedian us\tfastest us\n'
  for row in "${KEMS[@]}"; do
    IFS='|' read -r name bin which <<<"$row"
    taskset -c "$CPU" "$bin" kem "$which" "$KEM_ROUNDS" | sed "s/^/$name\t/"
  done
} > "$OUT/kem.tsv"
{
  printf 'ML-KEM-768\tinstructions per key exchange\n'
  for row in "${KEMS[@]}"; do
    IFS='|' read -r name bin which <<<"$row"
    few=$(instructions "" "$bin" kem-count "$which" 100)
    many=$(instructions "" "$bin" kem-count "$which" 300)
    printf '%s\t%d\n' "$name" $(((many - few) / 200))
  done
} > "$OUT/kem-instructions.tsv"

cat "$OUT/instructions.tsv" "$OUT/wall.tsv" "$OUT/kem.tsv" "$OUT/kem-instructions.tsv"
