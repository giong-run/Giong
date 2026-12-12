#!/usr/bin/env bash
# ab-rotating.sh <rounds> <out.csv> "<loadgen args>" <variant>...: closed loop with the given
# loadgen arguments, the order of the variants rotating by one each round. Server on
# $SCPU (default CPU 3), load from $LCPU (0-2) with $LTHREADS threads (3); 4 s + 1 s warm-up;
# rps, p50, p99, p99.9.
set -u
R=$1 OUT=$2 ARGS=$3; shift 3; B=${BENCH:?the bench/ directory that holds the builds}
echo "round,variant,rps,p50_us,p99_us,p999_us" > $OUT
VS=("$@"); NV=${#VS[@]}
for r in $(seq $R); do
  for i in $(seq 0 $((NV-1))); do v=${VS[$(( (i + r) % NV ))]}
    IFS=: read -r label crate port envs <<<"$v"
    envarr=(); [ -n "${envs:-}" ] && IFS=, read -ra envarr <<<"$envs"
    env "${envarr[@]}" taskset -c ${SCPU:-3} $B/$crate/target/release/bench-$crate >/dev/null 2>&1 & srv=$!
    for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
    taskset -c ${LCPU:-0-2} $B/lab/loadgen/target/release/lab-loadgen --addr 127.0.0.1:$port --threads ${LTHREADS:-3} $ARGS --duration 4 --warmup 1 > /tmp/ab4.json 2>/dev/null
    kill $srv; wait $srv 2>/dev/null; sleep 0.3
    python3 -c "
import json;j=json.load(open('/tmp/ab4.json'));l=j['latency']
print(f\"$r,$label,{j['rps']:.0f},{l['p50_us']},{l['p99_us']},{l['p999_us']}\")" >> $OUT
  done
done
python3 - $OUT <<'PY'
import csv,sys,statistics as st,collections
rows=list(csv.DictReader(open(sys.argv[1]))); vs=[]; by=collections.defaultdict(dict)
for r in rows:
    by[r["round"]][r["variant"]]=r
    if r["variant"] not in vs: vs.append(r["variant"])
for v in vs:
    g=lambda k: st.median(float(r[k]) for r in rows if r["variant"]==v)
    print(f"{v:10} rps {g('rps'):9.0f}  p50 {g('p50_us'):8.1f}  p99 {g('p99_us'):8.1f}  p99.9 {g('p999_us'):8.1f}")
for k in ("rps","p99_us","p999_us"):
    d=[float(by[x][vs[1]][k])/float(by[x][vs[0]][k]) for x in by]
    print(f"{vs[1]}/{vs[0]} {k}: paired median {st.median(d):.3f}, higher in {sum(x>1 for x in d)}/{len(d)}")
PY
