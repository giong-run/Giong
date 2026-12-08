#!/usr/bin/env bash
# Builder::short_polls_first under a mixed load: short requests (/json) and
# CPU-heavy ones (/compute?n=N) on the same one-core server at once, with
# and without the option, and Tokio. Run from the repository root:
#   bench/results/short-first/run.sh [rounds] [seconds] [n]
# Then the short requests alone, to show what the option costs when no
# request is heavy. Prints one RES line per server and load, then medians.
set -uo pipefail
cd "$(dirname "$0")/../.."
R=${1:-7}; S=${2:-5}; N=${3:-27}
SCPU=${SERVER_CPU:-1}; ACPU=${SHORT_CPU:-2}; BCPU=${HEAVY_CPU:-3}
SHORT_CONNS=${SHORT_CONNS:-16}; HEAVY_CONNS=${HEAVY_CONNS:-8}
(cd giong && RUSTFLAGS="-C llvm-args=-align-all-functions=6" cargo build --release -q) && (cd tokio-raw && cargo build --release -q) || exit 1
G=giong/target/release/bench-giong; T=tokio-raw/target/release/bench-tokio-raw
declare -A CMD=([off]="$G" [short]="env GIONG_SHORT_POLLS_FIRST=1 $G" [tokio]="$T")
declare -A PORT=([off]=3006 [short]=3006 [tokio]=3005)
one() { # variant
  local n=$1
  taskset -c "$SCPU" ${CMD[$n]} >/dev/null 2>&1 & local pid=$!; sleep 0.5
  local base="http://127.0.0.1:${PORT[$n]}"
  taskset -c "$ACPU" wrk -t1 -c4 -d1s "$base/json" >/dev/null 2>&1
  taskset -c "$BCPU" wrk -t1 -c"$HEAVY_CONNS" -d"${S}s" -s results/latency-options/latency.lua "$base/compute?n=$N" > /tmp/heavy.out 2>&1 &
  local hp=$!
  local a; a=$(taskset -c "$ACPU" wrk -t1 -c"$SHORT_CONNS" -d"${S}s" -s results/latency-options/latency.lua "$base/json" 2>&1)
  wait $hp
  local b; b=$(cat /tmp/heavy.out)
  echo "RES short $n rps=$(awk '/Requests\/sec/{print $2}' <<<"$a") $(grep '^LAT' <<<"$a" | cut -c5-)"
  echo "RES heavy $n rps=$(awk '/Requests\/sec/{print $2}' <<<"$b") $(grep '^LAT' <<<"$b" | cut -c5-)"
  kill $pid; wait $pid 2>/dev/null; while kill -0 $pid 2>/dev/null; do sleep 0.2; done; sleep 0.5
}
alone() { # variant: short requests only, on two client cores
  local n=$1
  taskset -c "$SCPU" ${CMD[$n]} >/dev/null 2>&1 & local pid=$!; sleep 0.5
  local base="http://127.0.0.1:${PORT[$n]}"
  taskset -c "$ACPU,$BCPU" wrk -t2 -c50 -d1s "$base/json" >/dev/null 2>&1
  local a; a=$(taskset -c "$ACPU,$BCPU" wrk -t2 -c50 -d"${S}s" -s results/latency-options/latency.lua "$base/json" 2>&1)
  echo "RES alone $n rps=$(awk '/Requests\/sec/{print $2}' <<<"$a") $(grep '^LAT' <<<"$a" | cut -c5-)"
  kill $pid; wait $pid 2>/dev/null; while kill -0 $pid 2>/dev/null; do sleep 0.2; done; sleep 0.5
}
for r in $(seq 1 "$R"); do
  for n in off short tokio; do one $n; done
  for n in off short tokio; do alone $n; done
done | tee short-first.log
python3 - <<'PY'
import statistics as st, collections
d = collections.defaultdict(lambda: collections.defaultdict(list))
for l in open('short-first.log'):
    if not l.startswith('RES'): continue
    f = l.split(); load, n = f[1], f[2]
    for kv in f[3:]:
        k, v = kv.split('=', 1)
        try: d[(load, n)][k].append(float(v))
        except ValueError: pass
print(f"{'load':6} {'server':6} {'req/s':>9} {'p50 us':>8} {'p90 us':>8} {'p99 us':>8} {'p99.9 us':>9}")
for (load, n), m in sorted(d.items()):
    med = lambda k: st.median(m[k]) if m[k] else float('nan')
    print(f"{load:6} {n:6} {med('rps'):9.0f} {med('p50'):8.0f} {med('p90'):8.0f} {med('p99'):8.0f} {med('p999'):9.0f}")
PY
