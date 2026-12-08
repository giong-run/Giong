#!/usr/bin/env bash
# Builder::spin_when_busy and Builder::max_send_delay against the same build
# without them, the previous main and Tokio. Run from bench/:
#   results/latency-options/run.sh [rounds] [seconds]   (prints RES lines and medians)
#   BASE=<ref> picks the build compared as "main" (default: origin main).
set -uo pipefail
cd "$(dirname "$0")/../.."
R=${1:-7}; S=${2:-5}
(cd giong && RUSTFLAGS="-C llvm-args=-align-all-functions=6" cargo build --release -q) && (cd tokio-raw && cargo build --release -q) || exit 1
git fetch -q --depth=1 origin "${BASE:-main}" && git worktree add -q --detach /tmp/main FETCH_HEAD && (cd /tmp/main/bench/giong && RUSTFLAGS="-C llvm-args=-align-all-functions=6" cargo build --release -q) || exit 1
G=giong/target/release/bench-giong; T=tokio-raw/target/release/bench-tokio-raw; M=/tmp/main/bench/giong/target/release/bench-giong
declare -A CMD=([giong]="$G" [main]="$M" [busy]="env GIONG_SPIN_WHEN_BUSY_US=50 $G" [send]="env GIONG_MAX_SEND_DELAY_US=250 $G" [tokio]="$T")
declare -A PORT=([giong]=3006 [main]=3006 [busy]=3006 [send]=3006 [tokio]=3005)
ticks() { local t=0; for f in /proc/$1/task/*/stat; do t=$((t + $(awk '{print $14+$15}' "$f"))); done; echo $t; }
one() { # test variant server_cpu load_cpu threads conns path script
  local test=$1 n=$2 scpu=$3 lcpu=$4 th=$5 c=$6 path=$7 script=$8
  taskset -c "$scpu" ${CMD[$n]} >/dev/null 2>&1 & local pid=$!; sleep 0.5
  local url="http://127.0.0.1:${PORT[$n]}$path"
  taskset -c "$lcpu" wrk -t"$th" -c"$c" -d1s -s "$script" "$url" >/dev/null 2>&1
  local t0; t0=$(ticks $pid)
  local w0; w0=$(date +%s%N)
  local out; out=$( { TIMEFORMAT="WRKCPU %P"; time taskset -c "$lcpu" wrk -t"$th" -c"$c" -d"${S}s" -s "$script" "$url"; } 2>&1)
  local t1; t1=$(ticks $pid)
  local w1; w1=$(date +%s%N)
  local thr; thr=$(ls /proc/$pid/task | wc -l)
  local cs; cs=$(awk '/ctxt_switches/{printf "%s=%s ", $1, $2}' /proc/$pid/status)
  local others=0 main; main=$(ls /proc/$pid/task | sort -n | head -1)
  for f in /proc/$pid/task/*/stat; do
    tid=$(basename "$(dirname "$f")"); comm=$(cat /proc/$pid/task/$tid/comm)
    case "$comm" in giong-*|tokio-runtime-w|bench-*) ;; *) others=$((others + $(awk '{print $14+$15}' "$f")));; esac
  done
  rps=$(awk '/Requests\/sec/{print $2}' <<<"$out")
  lat=$(grep '^LAT' <<<"$out" | cut -c5-)
  wc=$(awk '/^WRKCPU/{print $2}' <<<"$out")
  srv=$(python3 -c "print(round(($t1-$t0)/(($w1-$w0)/1e9)/$(getconf CLK_TCK)*100))")
  echo "RES $test $n rps=$rps $lat wrkcpu=$wc srvcpu=$srv threads=$thr other_ticks=$others $cs"
  kill $pid; wait $pid 2>/dev/null; while kill -0 $pid 2>/dev/null; do sleep 0.2; done; sleep 0.5
}
for r in $(seq 1 "$R"); do
  for n in main giong send tokio; do one compute1 $n 1 0 1 50 "/compute?n=25" results/latency-options/latency.lua; done
  for n in main giong send tokio; do one compute2 $n 2,3 0,1 2 100 "/compute?n=25" results/latency-options/latency.lua; done
  for n in main giong send tokio; do one users1 $n 1 0 1 50 /users results/latency-options/latency.lua; done
  for n in main giong send tokio; do one users2 $n 2,3 0,1 2 100 /users results/latency-options/latency.lua; done
  for n in main giong busy tokio; do one json1 $n 1 0 1 50 /json results/latency-options/latency.lua; done
  for n in main giong busy tokio; do one json2 $n 2,3 0,1 2 100 /json results/latency-options/latency.lua; done
  for n in main giong busy tokio; do one pipe1 $n 1 0 1 50 / pipeline.lua; done
  for n in main giong busy tokio; do one pipe2 $n 2,3 0,1 2 100 / pipeline.lua; done
done | tee exp.log
python3 - <<'PY'
import re,statistics as st,collections
d=collections.defaultdict(lambda: collections.defaultdict(list))
for l in open('exp.log'):
    if not l.startswith('RES'): continue
    f=l.split(); t,n=f[1],f[2]
    for kv in f[3:]:
        if '=' in kv:
            k,v=kv.split('=',1)
            try: d[(t,n)][k].append(float(v.rstrip('%')))
            except: pass
for (t,n),m in sorted(d.items()):
    print(f"{t:9} {n:7} " + " ".join(f"{k}={st.median(v):.0f}" for k,v in m.items()))
PY
