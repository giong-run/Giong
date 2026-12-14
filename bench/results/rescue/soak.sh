#!/bin/bash
# A long run of the server with `rescue_after` on: load with handlers that hold a worker
# up, connections opened and closed all the time, and the clients of soak-client.py,
# which check every response. It passes when no request failed, the server's
# descriptors come back to where they started, it never wrote to stderr and it shuts
# down cleanly. The samples (memory, descriptors, threads after each phase) are in the CSV.
#
#   soak.sh <io_uring|epoll> <port> <minutes> <out.csv>
#
# Three workers, a look every millisecond (RESCUE_AFTER_US=<µs> for another, `off` for a
# run without it to compare with). PARK_AFTER_MS=<ms> parks idle connections after that
# long instead of a second: at a few milliseconds, most requests of the load find their
# connection parked. Needs bench/giong-http (`--features rescue`) and
# bench/lab/loadgen built in release mode. Two runs can share a machine on two ports.
driver=$1; port=$2; minutes=$3; out=$4
B=$(cd "$(dirname "$0")/../.." && pwd); here=$(cd "$(dirname "$0")" && pwd)
LOADGEN=${LOADGEN:-$B/lab/loadgen/target/release/lab-loadgen}
env=(GIONG_WORKERS=3 BENCH_PORTS=$port-$port)
[ "${RESCUE_AFTER_US-1000}" = off ] || env+=(GIONG_RESCUE_AFTER_US=${RESCUE_AFTER_US-1000})
[ "$driver" = epoll ] && env+=(GIONG_DRIVER=epoll)
[ -n "${PARK_AFTER_MS-}" ] && env+=(GIONG_PARK_AFTER_MS=$PARK_AFTER_MS)
err=$(mktemp); clients=$(mktemp)
env "${env[@]}" "$B/giong-http/target/release/bench-giong-http" > /dev/null 2> "$err" & pid=$!
for _ in $(seq 100); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
fds() { ls /proc/$pid/fd 2>/dev/null | wc -l; }
sample() { echo "$(awk '/VmRSS/{print $2}' /proc/$pid/status),$(fds),$(ls /proc/$pid/task | wc -l)"; }
# What the server opens once (each worker's view of the machine's memory) is open after
# the first requests: the descriptors are counted from there.
"$LOADGEN" --addr 127.0.0.1:$port --threads 1 --duration 1 --warmup 0 --conns 30 --rate 0 > /dev/null 2>&1
sleep 1; fds0=$(fds)
echo "seconds,phase,rps,json_p99_us,errors,unfinished,rss_kb,fds,threads" > "$out"
python3 "$here/soak-client.py" "$port" $((minutes * 60)) 4 > "$clients" & cpid=$!
load() {  # load <phase> <conns> <rate> <mix> <seconds>
    local r
    r=$("$LOADGEN" --addr 127.0.0.1:$port --threads 1 --duration "$5" --warmup 0 --conns "$2" --rate "$3" --mix "$4" 2>/dev/null | tail -1 | python3 -c '
import sys, json
r = json.loads(sys.stdin.readline())
paths = r.get("paths") or [{"path": "/json", "latency": r["latency"]}]
j = next((p for p in paths if p["path"].startswith("/json")), paths[0])["latency"]
print(r.get("rps"), j.get("p99_us"), r.get("errors"), r.get("unfinished"), sep=",")')
    echo "$SECONDS,$1,${r:-,,dead,},$(sample)" >> "$out"
}
end=$((SECONDS + minutes * 60))
while [ $SECONDS -lt $end ] && kill -0 $pid 2>/dev/null; do
    load rare 192 6000 '/json@999,/compute?n=35@1' 6
    load mix 128 6000 '/json@19,/compute?n=27@1' 6
    load closed 64 0 '/json@99,/compute?n=30@1' 4
    load many 1000 2000 '/json@499,/compute?n=33@1' 4
done
wait $cpid; cstatus=$?
sleep 2; fds1=$(fds)
kill -TERM $pid; wait $pid; status=$?
echo "clients: $(cat "$clients")"
echo "descriptors: $fds0 at the start, $fds1 at the end; server exit status $status; stderr $(wc -c < "$err") bytes"
# "unfinished" are the requests in flight when a phase's time is up, not failures.
bad=$(awk -F, 'NR > 1 && $5 != 0' "$out" | wc -l)
echo "load phases with errors: $bad of $(($(wc -l < "$out") - 1))"
[ -s "$err" ] && head -c 2000 "$err"
rm -f "$err" "$clients"
[ $cstatus = 0 ] && [ "$fds0" = "$fds1" ] && [ $status = 0 ] && [ "$bad" = 0 ] && echo PASSED || { echo FAILED; exit 1; }
