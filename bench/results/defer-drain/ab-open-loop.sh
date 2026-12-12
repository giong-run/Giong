#!/usr/bin/env bash
# ab-open-loop.sh <rounds> <out.csv> <conns> <rate> <variant>...: open loop at <rate> req/s over <conns>
# connections; 1 core server on CPU 3, load from CPUs 0-2; records server CPU us/req, p50, p99.
set -u
R=$1 OUT=$2 C=$3 RATE=$4; shift 4; B=${BENCH:?the bench/ directory that holds the builds}
echo "round,variant,rps,cpu_us_per_req,p50_us,p99_us,p999_us" > $OUT
for r in $(seq $R); do
  for v in "$@"; do
    IFS=: read -r label crate port envs <<<"$v"
    envarr=(); [ -n "${envs:-}" ] && IFS=, read -ra envarr <<<"$envs"
    env "${envarr[@]}" taskset -c 3 $B/$crate/target/release/bench-$crate >/dev/null 2>&1 & srv=$!
    for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
    taskset -c 0-2 $B/lab/loadgen/target/release/lab-loadgen --addr 127.0.0.1:$port --threads 3 --conns $C --rate $RATE --duration 5 --warmup 2 > /tmp/ab3.json 2>/dev/null & lg=$!
    sleep 2; c0=$(awk '{print $14+$15}' /proc/$srv/stat); sleep 5; c1=$(awk '{print $14+$15}' /proc/$srv/stat)
    wait $lg; kill $srv; wait $srv 2>/dev/null; sleep 0.3
    python3 -c "
import json;j=json.load(open('/tmp/ab3.json'));l=j['latency']
print(f\"$r,$label,{j['rps']:.0f},{($c1-$c0)*1e4/(j['rps']*5):.2f},{l['p50_us']},{l['p99_us']},{l['p999_us']}\")" >> $OUT
  done
done
python3 - $OUT <<'PY'
import csv,sys,statistics as st
rows=list(csv.DictReader(open(sys.argv[1]))); vs=[]
for r in rows:
    if r["variant"] not in vs: vs.append(r["variant"])
for v in vs:
    g=lambda k: st.median(float(r[k]) for r in rows if r["variant"]==v)
    print(f"{v:14} rps {g('rps'):8.0f} cpu {g('cpu_us_per_req'):6.2f} us/req  p50 {g('p50_us'):7.1f}  p99 {g('p99_us'):7.1f}  p99.9 {g('p999_us'):8.1f}")
PY
