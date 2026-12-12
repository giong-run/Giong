#!/usr/bin/env bash
# ab6.sh <rounds> <out.csv> <conns> <rate> <variant>...: open loop past capacity (the lab's
# overload point), the order of the variants rotating by one each round; 1 core server on
# CPU 3, load from CPUs 0-2, 8 s + 2 s warm-up; answers/s and server CPU per answer.
set -u
R=$1 OUT=$2 C=$3 RATE=$4; shift 4; B=${BENCH:?the bench/ directory that holds the builds}
echo "round,variant,rps,goodput_rps,cpu_us_per_answer,errors" > $OUT
VS=("$@"); NV=${#VS[@]}
for r in $(seq $R); do
  for i in $(seq 0 $((NV-1))); do v=${VS[$(( (i + r) % NV ))]}
    IFS=: read -r label crate port envs <<<"$v"
    envarr=(); [ -n "${envs:-}" ] && IFS=, read -ra envarr <<<"$envs"
    env "${envarr[@]}" taskset -c 3 $B/$crate/target/release/bench-$crate >/dev/null 2>&1 & srv=$!
    for i in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
    taskset -c 0-2 $B/lab/loadgen/target/release/lab-loadgen --addr 127.0.0.1:$port --threads 3 --conns $C --rate $RATE --duration 8 --warmup 2 > /tmp/ab6.json 2>/dev/null & lg=$!
    sleep 2; c0=$(awk '{print $14+$15}' /proc/$srv/stat); sleep 8; c1=$(awk '{print $14+$15}' /proc/$srv/stat)
    wait $lg; kill $srv; wait $srv 2>/dev/null; sleep 0.3
    python3 -c "
import json;j=json.load(open('/tmp/ab6.json'));g=j.get('goodput_rps',j['rps'])
print(f\"$r,$label,{j['rps']:.0f},{g:.0f},{($c1-$c0)*1e4/(g*8):.2f},{j['errors']}\")" >> $OUT
  done
done
