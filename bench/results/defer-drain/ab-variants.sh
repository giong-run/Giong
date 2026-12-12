#!/usr/bin/env bash
# ab-variants.sh <rounds> <out.csv> <variant>...: variant = label:crate:port[:ENV=VAL[,ENV=VAL]]
# Rotates the variants each round; 1 core server on CPU 3, 64 conns from CPUs 0-2, 4 s + 1 s warm-up.
set -u
R=$1 OUT=$2; shift 2; B=${BENCH:?the bench/ directory that holds the builds}
echo "round,variant,rps" > $OUT
for r in $(seq $R); do
  for v in "$@"; do
    IFS=: read -r label crate port envs <<<"$v"
    envarr=(); [ -n "${envs:-}" ] && IFS=, read -ra envarr <<<"$envs"
    env "${envarr[@]}" taskset -c 3 $B/$crate/target/release/bench-$crate >/dev/null 2>&1 & srv=$!
    for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
    taskset -c 0-2 $B/lab/loadgen/target/release/lab-loadgen --addr 127.0.0.1:$port --threads 3 --conns 64 --duration 4 --warmup 1 > /tmp/ab2.json 2>/dev/null
    kill $srv; wait $srv 2>/dev/null; sleep 0.3
    echo "$r,$label,$(python3 -c "import json;print(round(json.load(open('/tmp/ab2.json'))['rps']))")" >> $OUT
  done
done
python3 - $OUT <<'PY'
import csv,sys,statistics as st
rows=list(csv.DictReader(open(sys.argv[1]))); vs=[]
for r in rows:
    if r["variant"] not in vs: vs.append(r["variant"])
for v in vs:
    x=sorted(float(r["rps"]) for r in rows if r["variant"]==v)
    print(f"{v:18} median {st.median(x):9,.0f} mean {st.mean(x):9,.0f} min {x[0]:9,.0f} max {x[-1]:9,.0f}")
PY
