#!/bin/bash
# usage: p99.sh NAME RATE SECS -- server command...   prints NAME rate p50 p99 p999 rps
name=$1; rate=$2; secs=$3; shift 4
port=${PORT:-3011}
PORT=$port taskset -c 0-1 "$@" >/dev/null 2>&1 &
pid=$!
for i in $(seq 50); do curl -s -o /dev/null "http://127.0.0.1:$port/users" && break; sleep 0.1; done
taskset -c 2-3 ~/.cargo/bin/oha --no-tui --output-format json -z 3s -c 50 -q $rate "http://127.0.0.1:$port/users" >/dev/null 2>&1
if [ -n "$SAMPLER" ]; then ( end=$((SECONDS+secs)); while [ $SECONDS -lt $end ]; do for p in $pid $(pgrep -P $pid); do awk '$1=="VmRSS:"{print $2}' /proc/$p/status >/dev/null 2>&1; done; sleep 0.5; done ) & sp=$!; fi
json=$(taskset -c 2-3 ~/.cargo/bin/oha --no-tui --output-format json -z ${secs}s -c 50 -q $rate "http://127.0.0.1:$port/users" 2>/dev/null)
[ -n "$SAMPLER" ] && wait $sp
kill $pid; wait $pid 2>/dev/null
python3 -c "
import json,sys
d=json.loads(sys.argv[1]); p=d['latencyPercentiles']; s=d['summary']
print(f\"{sys.argv[2]:14s} p50 {p['p50']*1000:.3f} p99 {p['p99']*1000:.3f} p99.9 {p['p99.9']*1000:.3f} rps {s['requestsPerSec']:.0f}\")
" "$json" "$name"
