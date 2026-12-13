#!/bin/bash
# One measurement: starts a server, drives it with bench/lab's load generator, prints
# one CSV row.
#
#   one.sh <scenario> <server> <server cpus> <load cpus> <load threads> <conns> <rate> <mix> <seconds>
#
# server: axum                    bench/axum (Tokio, work stealing)
#         main[-epoll]            bench/giong-http built from the commit before this
#                                 change ($MAIN_BIN)
#         off[-epoll]             bench/giong-http of this tree, built with
#                                 `--features rescue`, rescue_after not set
#         on-<us>[-now][-epoll]   the same with Server::rescue_after(<us> µs); "-now"
#                                 sets GIONG_HTTP_RESCUE=now (a worker in any task poll
#                                 at the look counts as held up)
# rate 0 is a closed loop. cpu_us_per_req is the server's CPU time (schedstat of all its
# threads) over the requests answered in the measured window.
scenario=$1; server=$2; scpu=$3; lcpu=$4; lthr=$5; conns=$6; rate=$7; mix=$8; dur=$9
B=$(cd "$(dirname "$0")/../.." && pwd)
LOADGEN=${LOADGEN:-$B/lab/loadgen/target/release/lab-loadgen}
env=(); port=3009; bin=$B/giong-http/target/release/bench-giong-http
s=$server
case $s in *-epoll) env+=(GIONG_DRIVER=epoll); s=${s%-epoll};; esac
case $s in *-now) env+=(GIONG_HTTP_RESCUE=now); s=${s%-now};; esac
case $s in
  axum) port=3003; bin=$B/axum/target/release/bench-axum;;
  main) bin=${MAIN_BIN:?the bench-giong-http binary of the base commit};;
  off) ;;
  on-*) env+=(GIONG_RESCUE_AFTER_US=${s#on-});;
  *) echo "unknown server $server" >&2; exit 2;;
esac
env "${env[@]}" taskset -c "$scpu" "$bin" >/dev/null 2>&1 & pid=$!
for _ in $(seq 100); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
rt() { cat /proc/$pid/task/*/schedstat 2>/dev/null | awk '{s+=$1} END{printf "%d", s/1000}'; }
( sleep 1; rt > /tmp/rt0.$$; sleep "$dur"; rt > /tmp/rt1.$$ ) &
out=$(taskset -c "$lcpu" "$LOADGEN" --addr 127.0.0.1:$port --threads "$lthr" --duration "$dur" --warmup 1 --conns "$conns" --rate "$rate" --mix "$mix" 2>/dev/null | tail -1)
wait %2 2>/dev/null
kill $pid; wait $pid 2>/dev/null
python3 - "$scenario" "$server" "$out" "$(cat /tmp/rt0.$$)" "$(cat /tmp/rt1.$$)" <<'PY'
import sys, json
scenario, server, out, t0, t1 = sys.argv[1:]
r = json.loads(out)
paths = r.get("paths") or [{"path": "/json", "latency": r["latency"]}]
j = next((p for p in paths if p["path"].startswith("/json")), paths[0])["latency"]
answered = r.get("goodput_rps", r["rps"]) * r["duration_s"]
cpu = (int(t1) - int(t0)) / answered if answered else 0
print(f"{scenario},{server},{r.get('rps')},{j.get('p50_us')},{j.get('p99_us')},{j.get('p999_us')},{j.get('max_us')},{r.get('errors')},{r.get('unfinished')},{cpu:.2f}")
PY
rm -f /tmp/rt0.$$ /tmp/rt1.$$
sleep 0.4
