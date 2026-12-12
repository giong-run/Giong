#!/usr/bin/env bash
# ab-pair.sh <rounds> <out.csv>: alternates giong and monoio, 1 core server on CPU 3,
# 64 conns from CPUs 0-2, 4 s + 1 s warm-up each; records rps and the VM's steal
# time on CPU 3 during the run.
set -u
R=$1 OUT=$2 B=${BENCH:?the bench/ directory that holds the builds}
echo "round,runtime,rps,steal_ms_cpu3,server_cpu_us_per_req" > $OUT
steal() { awk '$1=="cpu3"{print $9}' /proc/stat; }
for r in $(seq $R); do
  for spec in "giong bench-giong 3006" "monoio bench-monoio 3007"; do
    set -- $spec; name=$1 port=$3
    taskset -c 3 $B/$name/target/release/$2 >/dev/null 2>&1 & srv=$!
    for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
    s0=$(steal)
    taskset -c 0-2 $B/lab/loadgen/target/release/lab-loadgen --addr 127.0.0.1:$port --threads 3 --conns 64 --duration 4 --warmup 1 > /tmp/ab.json 2>/dev/null &
    lg=$!; sleep 1; c0=$(awk '{print $14+$15}' /proc/$srv/stat); sleep 4; c1=$(awk '{print $14+$15}' /proc/$srv/stat)
    wait $lg; s1=$(steal); kill $srv; wait $srv 2>/dev/null; sleep 0.3
    rps=$(python3 -c "import json;print(json.load(open('/tmp/ab.json'))['rps'])")
    python3 -c "print(f'$r,$name,{$rps:.0f},{($s1-$s0)*10},{($c1-$c0)*1e4/($rps*4):.2f}')" >> $OUT
  done
done
python3 - $OUT <<'PY'
import csv,sys,statistics as st
rows=list(csv.DictReader(open(sys.argv[1])))
for n in ("giong","monoio"):
    v=sorted(float(r["rps"]) for r in rows if r["runtime"]==n)
    s=[float(r["steal_ms_cpu3"]) for r in rows if r["runtime"]==n]
    print(f"{n:7} median {st.median(v):9,.0f} mean {st.mean(v):9,.0f} min {v[0]:9,.0f} max {v[-1]:9,.0f}  steal ms median {st.median(s)}")
g=[float(r["rps"]) for r in rows if r["runtime"]=="giong"]; m=[float(r["rps"]) for r in rows if r["runtime"]=="monoio"]
wins=sum((a>b)+0.5*(a==b) for a in g for b in m); print(f"P(giong run > monoio run) = {wins/(len(g)*len(m)):.2f}")
d=[float(a["rps"])/float(b["rps"]) for a,b in zip(rows[0::2],rows[1::2])]; print(f"paired ratio median {st.median(d):.3f}")
PY
