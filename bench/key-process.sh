#!/usr/bin/env bash
# What keeping the certificate's private key in a key process costs a new
# TLS 1.3 connection: giong-tls with the key in the server
# (`Certificates::from_pem`) against the key in a separate, sealed process
# (`Certificates::from_pem_isolated`), for ECDSA P-256, Ed25519 and RSA-2048
# certificates. See tls-handshake/src/main.rs (stacks `giong` and
# `giong-isolated`).
#
#   bench/key-process.sh
#
# Method
#   * Client and server on one thread over loopback, release build with LTO.
#     A connection is: connect, full handshake (a new connector each time, so
#     nothing is resumed and the server signs once), one byte each way,
#     close. `resumed` rows reuse a ticket: no signature, so no request to
#     the key process.
#   * Pinning: `1 core` runs everything, the key process included, on
#     MEASURE_CPU (default 2): a loaded server, where the key process waits
#     for a core like everything else. `all cores` leaves placement to the
#     kernel: the key process wakes on another core.
#   * wall: microseconds per connection over CONNECTIONS (default 1000),
#     the rows taken in turn for ROUNDS (default 15) rounds: median and
#     fastest. cpu: user + system CPU time per connection of the process and
#     its reaped children (the key process, with its start-up of a few
#     milliseconds), median.
#   * throughput.tsv: a server on one thread pinned to MEASURE_CPU (its key
#     process inherits the pin, so signatures compete with the server for
#     that core, as on a fully loaded machine), loaded from the other cores
#     by `load` (LOAD_THREADS threads of LOAD_TASKS tasks, default 3 x 4,
#     each making new connections one after the other) for RUN_SECONDS (default
#     10) seconds, ECDSA P-256, the two stacks in turn for TROUNDS (default
#     5) rounds: full handshakes per second.
#   * The instruction counts of bench/tls-handshake.sh do not apply: valgrind
#     does not follow the key process.
#
# Requires: cargo, openssl, taskset, python3. Results: bench/results/key-process/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/key-process}
CPU=${MEASURE_CPU:-2}
ROUNDS=${ROUNDS:-15}
CONNECTIONS=${CONNECTIONS:-1000}
TROUNDS=${TROUNDS:-5}
RUN_SECONDS=${RUN_SECONDS:-10}
LOAD_THREADS=${LOAD_THREADS:-3}
LOAD_TASKS=${LOAD_TASKS:-4}
mkdir -p "$OUT"
KEYS=$(mktemp -d)
trap 'rm -rf "$KEYS"' EXIT

echo "building..." >&2
(cd tls-handshake && cargo build --release -q)
BIN=tls-handshake/target/release/bench-tls-handshake

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=localhost \
  -addext subjectAltName=DNS:localhost -addext basicConstraints=critical,CA:FALSE -days 2 \
  -keyout "$KEYS/p256.key" -out "$KEYS/p256.pem" 2>/dev/null
openssl req -x509 -newkey ed25519 -nodes -subj /CN=localhost -addext subjectAltName=DNS:localhost \
  -addext basicConstraints=critical,CA:FALSE -days 2 -keyout "$KEYS/ed25519.key" -out "$KEYS/ed25519.pem" 2>/dev/null
openssl req -x509 -newkey rsa:2048 -nodes -subj /CN=localhost -addext subjectAltName=DNS:localhost \
  -addext basicConstraints=critical,CA:FALSE -days 2 -keyout "$KEYS/rsa2048.key" -out "$KEYS/rsa2048.pem" 2>/dev/null

{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "openssl: $(openssl version)"
  echo "1-core rows pinned to cpu: $CPU"
  echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
} > "$OUT/machine.txt"

# name | key | pinning | stack | mode
ROWS=()
for key in p256 ed25519 rsa2048; do
  for pin in "1 core" "all cores"; do
    for stack in giong giong-isolated; do
      ROWS+=("$key|$pin|$stack|full")
    done
  done
done
ROWS+=("p256|all cores|giong|resumed" "p256|all cores|giong-isolated|resumed")

RAW="$OUT/raw.tsv"
printf 'round\tkey\tpinning\tstack\tmode\twall_us\tcpu_us\n' > "$RAW"
for round in $(seq 1 "$ROUNDS"); do
  echo "round $round/$ROUNDS" >&2
  for row in "${ROWS[@]}"; do
    IFS='|' read -r key pin stack mode <<< "$row"
    env=(BENCH_CPU=1)
    if [ "$key" != p256 ]; then
      env+=(BENCH_CERT="$KEYS/$key.pem" BENCH_KEY="$KEYS/$key.key")
    fi
    cpus=$CPU
    [ "$pin" = "all cores" ] && cpus="0-$(($(nproc) - 1))"
    read -r wall cpu < <(env "${env[@]}" taskset -c "$cpus" "$BIN" "$stack" "$mode" "$CONNECTIONS")
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$round" "$key" "$pin" "$stack" "$mode" "$wall" "$cpu" >> "$RAW"
  done
done

# Median and fastest per row, and the key process's extra over the key in
# the server.
python3 - "$RAW" > "$OUT/summary.tsv" <<'PY'
import csv, statistics, sys
rows = {}
for r in csv.DictReader(open(sys.argv[1]), delimiter="\t"):
    k = (r["key"], r["pinning"], r["mode"], r["stack"])
    rows.setdefault(k, ([], []))
    rows[k][0].append(float(r["wall_us"]))
    rows[k][1].append(float(r["cpu_us"]))
print("key\tpinning\tmode\tstack\twall_median_us\twall_fastest_us\tcpu_median_us\twall_change\tcpu_change")
for k in sorted(rows):
    w, c = rows[k]
    change = ["", ""]
    if k[3] == "giong-isolated":
        bw, bc = rows[k[:3] + ("giong",)]
        change = [
            f"{(statistics.median(w) / statistics.median(bw) - 1) * 100:+.1f}%",
            f"{(statistics.median(c) / statistics.median(bc) - 1) * 100:+.1f}%",
        ]
    print("\t".join([*k, f"{statistics.median(w):.1f}", f"{min(w):.1f}", f"{statistics.median(c):.1f}", *change]))
PY
cat "$OUT/summary.tsv"

# Throughput.
others=$(seq 0 $(($(nproc) - 1)) | grep -vx "$CPU" | paste -sd, -)
TP="$OUT/throughput.tsv"
printf 'round\tstack\thandshakes_per_s\n' > "$TP"
for round in $(seq 1 "$TROUNDS"); do
  echo "throughput round $round/$TROUNDS" >&2
  for stack in giong giong-isolated; do
    coproc SERVER { exec taskset -c "$CPU" "$BIN" serve "$stack" "$KEYS/p256.pem" "$KEYS/p256.key"; }
    read -r port <&"${SERVER[0]}"
    rate=$(taskset -c "$others" "$BIN" load "$port" "$KEYS/p256.pem" "$RUN_SECONDS" "$LOAD_THREADS" "$LOAD_TASKS")
    kill "$SERVER_PID"
    wait "$SERVER_PID" 2>/dev/null || true
    printf '%s\t%s\t%s\n' "$round" "$stack" "$rate" >> "$TP"
  done
done
python3 - "$TP" <<'PY'
import csv, statistics, sys
by = {}
for r in csv.DictReader(open(sys.argv[1]), delimiter="\t"):
    by.setdefault(r["stack"], []).append(float(r["handshakes_per_s"]))
base = statistics.median(by["giong"])
for stack, rates in by.items():
    m = statistics.median(rates)
    print(f"throughput {stack}: median {m:.0f}/s ({(m / base - 1) * 100:+.1f}%), all {sorted(rates)}")
PY
