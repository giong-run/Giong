#!/usr/bin/env bash
# What giong-tls' own X25519 (giong-tls/src/pq/x25519.rs) costs, alone and
# in a TLS 1.3 handshake, against *ring*'s, which it replaces, and
# aws-lc-rs'. See x25519/src/main.rs and tls-handshake/src/main.rs.
#
#   bench/x25519.sh
#   BEFORE=/path/to/a/checkout/of/main bench/x25519.sh   # adds "before" rows
#
# Method
#   * One thread pinned to MEASURE_CPU (default 2), release builds with
#     LTO.
#   * x25519.tsv: one operation alone, microseconds: `public` (a public key
#     from a private key: the fixed-base multiplication), `agree` (the
#     shared secret with a peer's key: the variable-base one) and `both`
#     (one side of a key exchange). Median and fastest of ROUNDS (default
#     3000) timings of 20 operations. Rows: giong as it runs here (the
#     assembly with mulx/adcx/adox), giong built with
#     --cfg giong_pq_portable (the Rust code a processor without ADX, and
#     any other architecture, runs), ring, aws-lc-rs.
#   * x25519-instructions.tsv: instructions per operation under callgrind,
#     the run of 300 minus the run of 100, over 200.
#   * handshake-instructions.tsv and handshake-wall.tsv: bench/tls-handshake
#     (client and server on one thread over loopback; connect, TLS 1.3
#     handshake with an ECDSA P-256 certificate, one byte each way, close):
#     instructions per connection (140 minus 40, over 100) and microseconds
#     per connection (median and fastest of HS_ROUNDS, default 9, rounds of
#     CONNECTIONS, default 2000), for giong-tls with X25519MLKEM768 (its
#     X25519 half now giong's own) and with `GIONG_TLS_KX=classical`
#     (*ring*'s X25519, as before), and tokio-rustls on aws-lc-rs
#     (X25519MLKEM768) and on *ring* (X25519). With BEFORE, giong-tls'
#     X25519MLKEM768 built from that checkout (*ring*'s X25519 half).
#   * Valgrind hides ADX from cpuid, so under callgrind giong would count
#     its portable code, while aws-lc-rs runs its mulx/adx code there
#     anyway. The callgrind rows of giong are therefore of a build with
#     --cfg giong_bench_adx, which takes the assembly whatever cpuid says
#     (benchmarks only: on a processor without ADX it would fault). *ring*
#     asks cpuid and counts its code without ADX under callgrind, which is
#     why its rows count more instructions than its timings suggest.
#
# Requires: cargo, valgrind, taskset, awk. Results: bench/results/x25519/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/x25519}
CPU=${MEASURE_CPU:-2}
ROUNDS=${ROUNDS:-3000}
HS_ROUNDS=${HS_ROUNDS:-9}
CONNECTIONS=${CONNECTIONS:-2000}
mkdir -p "$OUT"

echo "building..." >&2
(cd x25519 && cargo build --release -q)
(cd x25519 && RUSTFLAGS="--cfg giong_pq_portable" cargo build --release -q --target-dir target/portable)
(cd x25519 && RUSTFLAGS="--cfg giong_bench_adx" cargo build --release -q --target-dir target/adx)
(cd tls-handshake && cargo build --release -q)
(cd tls-handshake && RUSTFLAGS="--cfg giong_bench_adx" cargo build --release -q --target-dir target/adx)
X=x25519/target/release/bench-x25519
X_PORTABLE=x25519/target/portable/release/bench-x25519
X_ADX=x25519/target/adx/release/bench-x25519
HS=tls-handshake/target/release/bench-tls-handshake
HS_ADX=tls-handshake/target/adx/release/bench-tls-handshake
HS_BEFORE=
if [ -n "${BEFORE:-}" ]; then
  (cd "$BEFORE/bench/tls-handshake" && cargo build --release -q --target-dir target/before)
  HS_BEFORE=$BEFORE/bench/tls-handshake/target/before/release/bench-tls-handshake
fi

COMMIT=$(git describe --always --dirty 2>/dev/null || echo unknown)
{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "adx: $(grep -qw adx /proc/cpuinfo && echo yes || echo no)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "valgrind: $(valgrind --version)"
  echo "pinned to cpu: $CPU"
  echo "commit: $COMMIT"
  [ -n "${BEFORE:-}" ] && echo "before: $(git -C "$BEFORE" describe --always --dirty 2>/dev/null || echo unknown)"
  true
} > "$OUT/machine.txt"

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

echo "X25519 alone..." >&2
# name | binary | implementation
ALONE=("giong|$X|giong" "giong (portable)|$X_PORTABLE|giong" "ring|$X|ring" "aws-lc-rs|$X|aws-lc-rs")
{
  printf 'X25519\toperation\tmedian us\tfastest us\n'
  for what in public agree both; do
    for row in "${ALONE[@]}"; do
      IFS='|' read -r name bin which <<<"$row"
      taskset -c "$CPU" "$bin" "$what" "$which" "$ROUNDS" | awk -F'\t' -v n="$name" '{ print n "\t" $1 "\t" $3 "\t" $4 }'
    done
  done
} > "$OUT/x25519.tsv"
COUNTED=("giong|$X_ADX|giong" "giong (portable)|$X_PORTABLE|giong" "ring|$X|ring" "aws-lc-rs|$X|aws-lc-rs")
{
  printf 'X25519\toperation\tinstructions\n'
  for what in public agree both; do
    for row in "${COUNTED[@]}"; do
      IFS='|' read -r name bin which <<<"$row"
      few=$(instructions "" "$bin" count "$what" "$which" 100)
      many=$(instructions "" "$bin" count "$what" "$which" 300)
      printf '%s\t%s\t%d\n' "$name" "$what" $(((many - few) / 200))
    done
  done
} > "$OUT/x25519-instructions.tsv"

# name | key exchange | environment | stack | binary for timing | binary for callgrind
ROWS=(
  "giong|X25519MLKEM768|GIONG_DRIVER=io_uring|giong|$HS|$HS_ADX"
  "giong|X25519 (ring's: GIONG_TLS_KX=classical)|GIONG_DRIVER=io_uring GIONG_TLS_KX=classical|giong|$HS|$HS_ADX"
  "tokio-rustls (aws-lc-rs)|X25519MLKEM768||tokio-rustls|$HS|$HS"
  "tokio-rustls (ring)|X25519||tokio-rustls-ring|$HS|$HS"
)
if [ -n "$HS_BEFORE" ]; then
  ROWS+=("giong before|X25519MLKEM768 (ring's X25519)|GIONG_DRIVER=io_uring|giong|$HS_BEFORE|$HS_BEFORE")
fi

echo "handshakes, instructions..." >&2
{
  printf 'stack\tkey exchange\thandshake\tinstructions per connection\n'
  for row in "${ROWS[@]}"; do
    IFS='|' read -r name kx env stack bin counted <<<"$row"
    for mode in full resumed; do
      few=$(instructions "$env" "$counted" "$stack" "$mode" 40)
      many=$(instructions "$env" "$counted" "$stack" "$mode" 140)
      printf '%s\t%s\t%s\t%d\n' "$name" "$kx" "$mode" $(((many - few) / 100))
    done
  done
} > "$OUT/handshake-instructions.tsv"

echo "handshakes, time..." >&2
raw=$(mktemp)
for round in $(seq "$HS_ROUNDS"); do
  for row in "${ROWS[@]}"; do
    IFS='|' read -r name kx env stack bin counted <<<"$row"
    for mode in full resumed; do
      # shellcheck disable=SC2086
      us=$(env $env taskset -c "$CPU" "$bin" "$stack" "$mode" "$CONNECTIONS")
      printf '%s\t%s\t%s\t%s\t%s\n' "$name" "$kx" "$mode" "$round" "$us" >> "$raw"
    done
  done
done
{
  printf 'stack\tkey exchange\thandshake\tmedian us\tfastest us\n'
  for row in "${ROWS[@]}"; do
    IFS='|' read -r name kx env stack bin counted <<<"$row"
    for mode in full resumed; do
      awk -F'\t' -v n="$name" -v k="$kx" -v m="$mode" \
        '$1 == n && $2 == k && $3 == m { print $5 }' "$raw" | sort -n |
        awk -v n="$name" -v k="$kx" -v m="$mode" \
          '{ v[NR] = $1 } END { printf "%s\t%s\t%s\t%.1f\t%.1f\n", n, k, m, v[int((NR + 1) / 2)], v[1] }'
    done
  done
} > "$OUT/handshake-wall.tsv"
{
  printf 'stack\tkey exchange\thandshake\tround\tus per connection\n'
  cat "$raw"
} > "$OUT/handshake-wall-rounds.tsv"
rm -f "$raw"

cat "$OUT/x25519.tsv" "$OUT/x25519-instructions.tsv" "$OUT/handshake-instructions.tsv" "$OUT/handshake-wall.tsv"
