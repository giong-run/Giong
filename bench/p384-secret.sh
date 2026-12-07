#!/usr/bin/env bash
# What a P-384 private key costs with giong-tls' own constant-time signing
# and ECDH (src/pq/p384_secret.rs), with *ring*'s and with aws-lc-rs'; and
# the SecP384r1MLKEM1024 hybrid (P-384 with ML-KEM-1024) against one put
# together from aws-lc-rs' parts. See p384/src/main.rs.
#
#   bench/p384-secret.sh
#
# Method
#   * secret.tsv: one operation, microseconds (median and fastest of
#     ROUNDS_OP, default 2000, timings of 20, one thread pinned to
#     MEASURE_CPU, default 2) and instructions (callgrind, 250 runs minus
#     50, over 200). `sign`: ECDSA with SHA-384 of a 64-byte message,
#     hashing and 32 random bytes included. `ecdh`: a new key pair and the
#     secret shared with a fixed peer, what one side of a TLS key exchange
#     does; `keygen` and `agree` are its two halves, `ecdh-server` the
#     same done as a TLS server does it (giong: public key and shared point
#     with one inversion). `hybrid-client`: a SecP384r1MLKEM1024 key share,
#     then the secret of a server's share; `hybrid-server`: a server's share
#     and secret from a client's; `mlkem1024`: ML-KEM-1024 key generation,
#     encapsulation and decapsulation.
#     "giong (no ADX)" is a second build with --cfg giong_pq_portable.
#   * server.tsv: full TLS 1.3 handshakes in memory where the server holds
#     a P-384 key (chain of root, intermediate and leaf from rcgen) and both
#     ends speak secp384r1 only: the server's ECDH and signature are the
#     provider's in the row, the client is rustls on aws-lc-rs. Server
#     instructions per handshake (callgrind on `server_side`, 140 minus
#     40, over 100) and microseconds per handshake over HANDSHAKES (default
#     1000), the server alone and both ends, ROUNDS (default 5) rounds in
#     turn: median and fastest.
#
# callgrind runs the code for any processor (valgrind hides ADX), so the
# giong instruction counts are those of "giong (no ADX)".
#
# Requires: cargo, valgrind, taskset, python3. Results:
# bench/results/p384-secret/.
set -euo pipefail
cd "$(dirname "$0")"
OUT=${OUT:-results/p384-secret}
CPU=${MEASURE_CPU:-2}
ROUNDS=${ROUNDS:-5}
HANDSHAKES=${HANDSHAKES:-1000}
ROUNDS_OP=${ROUNDS_OP:-2000}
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

echo "operations..." >&2
printf "op\twho\tus_median\tus_fastest\tinstructions\n" > "$OUT/secret.tsv"
for row in sign:giong sign:giong-portable sign:ring sign:aws-lc-rs \
           ecdh:giong ecdh:giong-portable ecdh:ring ecdh:aws-lc-rs \
           keygen:giong keygen:aws-lc-rs agree:giong agree:aws-lc-rs \
           ecdh-server:giong \
           hybrid-client:giong hybrid-client:giong-portable hybrid-client:aws-lc-rs \
           hybrid-server:giong hybrid-server:giong-portable hybrid-server:aws-lc-rs \
           mlkem1024:giong mlkem1024:aws-lc-rs; do
  IFS=: read -r op who <<< "$row"
  bin=$BIN name=$who
  if [ "$who" = giong-portable ]; then bin=$PORTABLE who=giong name="giong (no ADX)"; fi
  line=$(taskset -c "$CPU" "$bin" secret "$op" "$who" "$ROUNDS_OP")
  a=$(count "$bin" secret-count "$op" "$who" 50)
  b=$(count "$bin" secret-count "$op" "$who" 250)
  printf "%s\t%s\t%s\t%s\t%s\n" "$op" "$name" \
    "$(echo "$line" | awk '{print $2}')" "$(echo "$line" | awk '{print $4}')" $(( (b - a) / 200 )) >> "$OUT/secret.tsv"
done

echo "handshakes..." >&2
printf "server\tserver_instructions\n" > "$OUT/server-instructions.tsv"
for who in giong ring aws-lc-rs; do
  a=$(count --toggle-collect='*server_side*' "$BIN" server "$who" 40)
  b=$(count --toggle-collect='*server_side*' "$BIN" server "$who" 140)
  printf "%s\t%s\n" "$who" $(( (b - a) / 100 )) >> "$OUT/server-instructions.tsv"
done
printf "round\tserver\tus_both\tus_server\n" > "$OUT/server-rounds.tsv"
for round in $(seq 1 "$ROUNDS"); do
  for who in giong ring aws-lc-rs; do
    line=$(taskset -c "$CPU" "$BIN" server "$who" "$HANDSHAKES")
    printf "%s\t%s\t%s\t%s\n" "$round" "$who" \
      "$(echo "$line" | awk '{print $2}')" "$(echo "$line" | awk '{print $4}')" >> "$OUT/server-rounds.tsv"
  done
done
python3 - "$OUT/server-rounds.tsv" > "$OUT/server.tsv" <<'PY'
import sys
rows = {}
for line in open(sys.argv[1]).read().splitlines()[1:]:
    _, who, both, alone = line.split("\t")
    rows.setdefault(who, []).append((float(both), float(alone)))
print("server\tus_server_median\tus_server_fastest\tus_both_median\tus_both_fastest")
for who, runs in rows.items():
    both = sorted(r[0] for r in runs)
    alone = sorted(r[1] for r in runs)
    mid = (len(runs) - 1) // 2
    print(f"{who}\t{alone[mid]}\t{alone[0]}\t{both[mid]}\t{both[0]}")
PY

for f in secret server-instructions server; do echo "== $f"; cat "$OUT/$f.tsv"; done
