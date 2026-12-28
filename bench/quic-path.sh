#!/usr/bin/env bash
# One QUIC transfer over simulated paths: what a loopback benchmark cannot
# show (long round trips, a bottleneck, loss). Both ends run without I/O on
# virtual time (bench/quic/src/bin/path.rs), so the goodput of a seed does not
# depend on the machine (with quinn-proto on both sides it repeats exactly, the
# native engine varies a little, as the packet numbers it leaves out are
# random); the CPU per KiB is this machine's.
#
#   bench/quic-path.sh [seeds] [rounds]
#
#   cpu   no loss: CPU each side's engine takes per KiB, ROUNDS rounds one
#         after another on one core.
#   loss  random loss: goodput over SEEDS seeds, on all cores.
#
# SENDERS (native quinn) send to a quinn receiver, then a native receiver
# takes from quinn. `quinn` is quinn-proto. BIN is another build of `path`,
# to compare two versions of the native engine; LABEL names it in the CSV.
# Results: bench/results/quic/path/<host>/. Requires: cargo.
set -euo pipefail
cd "$(dirname "$0")"

SEEDS=${1:-15}
ROUNDS=${2:-5}
CPU=${CPU:-0}
SENDERS=${SENDERS:-native quinn}
LABEL=${LABEL:-}
OUT=${OUT:-results/quic/path/$(hostname -s)}
if [ -z "${BIN:-}" ]; then
  (cd quic && cargo build --release -q --bin path)
  BIN=quic/target/release/path
fi
mkdir -p "$OUT"

MIB=$((1 << 20))
cpu_paths=(
  "1ms-10G --rtt-ms 1 --mbit 10000 --queue-ms 1 --size $((256 * MIB))"
  "100ms-100M --rtt-ms 100 --mbit 100 --queue-ms 50 --size $((64 * MIB))"
  "100ms-1G --rtt-ms 100 --mbit 1000 --queue-ms 50 --size $((256 * MIB)) --window $((16 * MIB))"
)
loss_paths=(
  "50ms-100M-0.1% --rtt-ms 50 --mbit 100 --queue-ms 50 --size $((32 * MIB)) --loss 0.001"
  "50ms-100M-1% --rtt-ms 50 --mbit 100 --queue-ms 50 --size $((8 * MIB)) --loss 0.01"
  "50ms-100M-3% --rtt-ms 50 --mbit 100 --queue-ms 50 --size $((4 * MIB)) --loss 0.03"
  "50ms-100M-5% --rtt-ms 50 --mbit 100 --queue-ms 50 --size $((4 * MIB)) --loss 0.05"
)

# A line of `path` as CSV: every value, in its order.
values() { sed -E 's/[a-z_]+=//g; s/ /,/g'; }
HEAD=label,path,sender,receiver,up,rtt_ms,mbit,loss,burst,streams,chunk,seed,secs,goodput_mbit,snd_ns_kib,rcv_ns_kib,sent_x,dropped,lost,events,cwnd,mtu,reorder,late,snd_dgrams,rcv_dgrams
[ -f "$OUT/cpu.csv" ] || echo "$HEAD" > "$OUT/cpu.csv"
one() { # label path-name sender receiver args...
  local label=$1 name=$2 s=$3 r=$4
  shift 4
  # A transfer that does not end is a line without values.
  echo "$label,$name,$("$BIN" --sender "$s" --receiver "$r" "$@" 2> /dev/null | values)"
}
export -f one values
export BIN

{
  echo "# $(date -u +%FT%TZ) $(uname -r) $(nproc) cpus; $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
  echo "# rustc $(rustc --version | cut -d' ' -f2); seeds=$SEEDS rounds=$ROUNDS cpu=$CPU"
} > "$OUT/env.txt"

for _ in $(seq "$ROUNDS"); do
  for path in "${cpu_paths[@]}"; do
    read -r name args <<< "$path"
    for s in $SENDERS; do
      # shellcheck disable=SC2086
      taskset -c "$CPU" bash -c 'one "$@"' _ "$LABEL" "$name" "$s" quinn $args
      # shellcheck disable=SC2086
      [ "$s" = quinn ] || taskset -c "$CPU" bash -c 'one "$@"' _ "$LABEL" "$name" quinn "$s" $args
    done
  done
done >> "$OUT/cpu.csv"

if [ "$SEEDS" -eq 0 ]; then
  echo "$OUT"
  exit
fi
[ -f "$OUT/loss.csv" ] || echo "$HEAD" > "$OUT/loss.csv"
for path in "${loss_paths[@]}"; do
  read -r name args <<< "$path"
  for s in $SENDERS; do
    for seed in $(seq "$SEEDS"); do
      echo "'$LABEL' $name $s quinn $args --seed $seed"
    done
  done
done | xargs -r -P "$(nproc)" -L 1 bash -c 'one "$@"' _ >> "$OUT/loss.csv"
echo "$OUT"
