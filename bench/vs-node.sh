#!/usr/bin/env bash
# Benchmark: memory and deploy size of the same small JSON API on giong and
# on Node.
#
#   bench/vs-node.sh [rounds]
#
#   NODE=/path/to/node SERVERS="giong-web fastify" bench/vs-node.sh 3
#
# The API (GET /json, /users, /users/:id) is bench/giong-web/src/main.rs on
# giong and bench/vs-node/*.js on Node: the same routes, the same JSON. Every
# scenario starts a fresh server:
#
#   cold      resident memory (RSS) right after start, before any request
#   warm      RSS after a 5 s warm-up (wrk, 8 connections, GET /users), then
#             2 s quiet: what a started service sits at with no traffic
#   idle1k    RSS with 1,000 keep-alive connections held idle by bench/hold
#             (one request answered on each, then quiet)
#   idle10k   the same with 10,000 connections
#   rate      oha sends RATE req/s (default 2,000) of GET /users over 50
#             connections for RATE_SECS (default 30) s: the median RSS of the
#             second half (steady) and the peak (VmHWM)
#   saturate  wrk, 2 threads, 256 connections, GET /users for 15 s: peak RSS
#             (VmHWM) and req/s
#
# A server with several processes (node:cluster) counts the RSS of all of
# them; the PSS column splits shared pages between processes instead, so it
# does not count the node binary twice.
#
# Servers (1 worker / 1 process unless the name says otherwise):
#   giong-web          giong-web router + serde (bench/giong-web), 1 worker
#   giong-http         the giong-http library alone (bench/giong-http), 1 worker
#   node-http          node:http
#   fastify            Fastify 5
#   express            Express 5
#   giong-web-4w       giong-web, 4 workers
#   fastify-cluster4   Fastify in 4 node:cluster processes (+ the primary)
#
# One-worker servers run on CPUs 0-1 and the load generators on CPUs 2-3;
# the 4-worker ones share all four CPUs with the load generators.
#
# Requires: cargo, node + npm (NODE, default `node` on PATH), wrk, oha, ss,
# python3, `ulimit -n` >= 10100. Results: bench/results/vs-node/ (or $OUT).
set -euo pipefail
cd "$(dirname "$0")"

ROUNDS=${1:-3}
NODE=${NODE:-$(command -v node)}
RATE=${RATE:-2000}
RATE_SECS=${RATE_SECS:-30}
SCENARIOS=${SCENARIOS:-cold warm idle1k idle10k rate saturate}
OUT=${OUT:-results/vs-node}
read -r -a NAMES <<<"${SERVERS:-giong-web giong-http node-http fastify express giong-web-4w fastify-cluster4}"
mkdir -p "$OUT"
CSV="$OUT/raw.csv"

if (( $(ulimit -n) < 10100 )); then
  echo "ulimit -n is $(ulimit -n): raise it to 10100 or more" >&2
  exit 1
fi

echo "building..." >&2
(cd hold && cargo build --release -q)
(cd giong-web && cargo build --release -q)
(cd giong-http && cargo build --release -q)
(cd vs-node && PATH="$(dirname "$NODE"):$PATH" npm ci --no-audit --no-fund -s)

declare -A CMD=(
  [giong-web]="env GIONG_WORKERS=1 taskset -c 0-1 giong-web/target/release/bench-giong-web"
  [giong-http]="env GIONG_WORKERS=1 taskset -c 0-1 giong-http/target/release/bench-giong-http"
  [node-http]="env PORT=3021 taskset -c 0-1 $NODE vs-node/node-http.js"
  [fastify]="env PORT=3022 taskset -c 0-1 $NODE vs-node/fastify.js"
  [express]="env PORT=3023 taskset -c 0-1 $NODE vs-node/express.js"
  [giong-web-4w]="env GIONG_WORKERS=4 giong-web/target/release/bench-giong-web"
  [fastify-cluster4]="env PORT=3024 WORKERS=4 $NODE vs-node/cluster.js fastify.js"
)
declare -A PORT=([giong-web]=3011 [giong-http]=3009 [node-http]=3021 [fastify]=3022
  [express]=3023 [giong-web-4w]=3011 [fastify-cluster4]=3024)
LOAD="taskset -c 2-3"

pids() { # root pid -> the pid and its children
  echo "$1"
  pgrep -P "$1" || true
}
sum_status() { # field root -> KiB summed over the process tree
  local total=0 v
  for p in $(pids "$2"); do
    v=$(awk -v f="$1:" '$1 == f {print $2}' "/proc/$p/status" 2>/dev/null || true)
    total=$((total + ${v:-0}))
  done
  echo "$total"
}
rss_kb() { sum_status VmRSS "$1"; }
hwm_kb() { sum_status VmHWM "$1"; }
pss_kb() {
  local total=0 v
  for p in $(pids "$1"); do
    v=$(awk '$1 == "Pss:" {print $2}' "/proc/$p/smaps_rollup" 2>/dev/null || true)
    total=$((total + ${v:-0}))
  done
  echo "$total"
}
mib() { python3 -c "print(f'{$1 / 1024:.1f}')"; }

start_server() { # name -> sets SERVER_PID
  ${CMD[$1]} >/dev/null 2>&1 &
  SERVER_PID=$!
  URL="http://127.0.0.1:${PORT[$1]}"
  for _ in $(seq 200); do
    if curl -s -o /dev/null "$URL/json"; then return; fi
    sleep 0.05
  done
}
alive() { kill -0 "$SERVER_PID" 2>/dev/null; }
stop_server() {
  kill "$SERVER_PID" 2>/dev/null || true
  wait "$SERVER_PID" 2>/dev/null || true
  # node:cluster children leave with the primary: wait for the port to close.
  for _ in $(seq 100); do
    [[ -z $(ss -Htln "( sport = :${PORT[$1]} )") ]] && break
    sleep 0.1
  done
  sleep 0.5
}
warm_up() {
  $LOAD wrk -t1 -c8 -d5s "$URL/users" >/dev/null 2>&1
  sleep 2
}

established() { # port -> server-side established connections
  ss -Htn state established "( sport = :$1 )" | wc -l
}

hold() { # name conns -> "rss_kib pss_kib open_conns"
  local name=$1 conns=$2 log client rss pss open
  log=$(mktemp)
  $LOAD hold/target/release/bench-hold "127.0.0.1:${PORT[$name]}" "$conns" idle /json >"$log" 2>&1 &
  client=$!
  for _ in $(seq 1200); do
    grep -q ready "$log" && break
    if ! kill -0 "$client" 2>/dev/null; then
      echo "bench-hold failed against $name: $(cat "$log")" >&2
      break
    fi
    sleep 0.1
  done
  sleep 3
  rss=$(rss_kb "$SERVER_PID"); pss=$(pss_kb "$SERVER_PID")
  # Every connection must still be open when it is counted (Node closes idle
  # keep-alive connections after keepAliveTimeout).
  open=$(established "${PORT[$name]}")
  kill "$client" 2>/dev/null || true
  wait "$client" 2>/dev/null || true
  rm -f "$log"
  echo "$rss $pss $open"
}

rate() { # -> "steady_rss_kib peak_kib pss_kib ok_rate p99_ms"
  local json samples=() half steady peak pss
  json=$(mktemp)
  $LOAD oha --no-tui --output-format json -z "${RATE_SECS}s" -c 50 -q "$RATE" "$URL/users" >"$json" 2>/dev/null &
  local client=$!
  local t0=$SECONDS
  while kill -0 "$client" 2>/dev/null; do
    if (( SECONDS - t0 >= RATE_SECS / 2 )); then samples+=("$(rss_kb "$SERVER_PID")"); fi
    sleep 0.5
  done
  wait "$client" || true
  peak=$(hwm_kb "$SERVER_PID"); pss=$(pss_kb "$SERVER_PID")
  steady=$(printf '%s\n' "${samples[@]}" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}')
  python3 - "$json" "$steady" "$peak" "$pss" <<'EOF'
import json, sys
path, steady, peak, pss = sys.argv[1:]
d = json.load(open(path))
s = d["summary"]
p99 = d["latencyPercentiles"]["p99"]
print(steady, peak, pss, f"{s['requestsPerSec']:.0f}", f"{s['successRate']:.4f}", f"{(p99 or 0) * 1000:.2f}")
EOF
  rm -f "$json"
}

saturate() { # -> "peak_kib rps"
  local out rps
  out=$($LOAD wrk -t2 -c256 -d15s "$URL/users" 2>&1)
  rps=$(echo "$out" | awk '/Requests\/sec/ {print int($2)}')
  echo "$(hwm_kb "$SERVER_PID") ${rps:-0}"
}

{
  echo "date: $(date -u +%FT%TZ)"
  echo "cpu: $(awk -F': ' '/model name/ {print $2; exit}' /proc/cpuinfo) x $(nproc)"
  echo "memory: $(awk '/MemTotal/ {print $2, $3}' /proc/meminfo)"
  echo "kernel: $(uname -r)"
  echo "glibc: $(ldd --version | head -1)"
  echo "giong: $(awk -F'"' '/^version/ {print $2; exit}' ../Cargo.toml) at $(git rev-parse --short HEAD)"
  echo "rustc: $(rustc -V)"
  echo "node: $($NODE -v)"
  echo "npm packages: $(cd vs-node && PATH="$(dirname "$NODE"):$PATH" npm ls --depth=0 --parseable --long | tail -n +2 | xargs -n1 basename | tr '\n' ' ')"
  echo "wrk: $(wrk -v 2>&1 | head -1)"
  echo "oha: $(oha --version)"
} >"$OUT/machine.txt"

# Deploy size: what a service needs on disk besides the OS.
strip -o "$OUT/.giong-web.stripped" giong-web/target/release/bench-giong-web
strip -o "$OUT/.giong-http.stripped" giong-http/target/release/bench-giong-http
{
  echo "item,bytes"
  echo "giong-web binary (stripped),$(stat -c %s "$OUT/.giong-web.stripped")"
  echo "giong-http binary (stripped),$(stat -c %s "$OUT/.giong-http.stripped")"
  echo "node binary,$(stat -c %s "$(readlink -f "$NODE")")"
  echo "node binary (stripped),$(strip -o "$OUT/.node.stripped" "$(readlink -f "$NODE")" && stat -c %s "$OUT/.node.stripped")"
  echo "node_modules (express + fastify),$(du -sb vs-node/node_modules | cut -f1)"
  echo "node_modules files,$(find vs-node/node_modules -type f | wc -l)"
  echo "node app sources,$(cat vs-node/*.js | wc -c)"
} >"$OUT/size.csv"
rm -f "$OUT"/.*.stripped

echo "server,scenario,round,rss_kib,pss_kib,peak_kib,conns,rps,ok,p99_ms" >"$CSV"
for round in $(seq 1 "$ROUNDS"); do
  for name in "${NAMES[@]}"; do
    for scenario in $SCENARIOS; do
      start_server "$name"
      if ! alive; then
        echo "$name did not start" >&2
        echo "$name,$scenario,$round,nan,nan,,,,," >>"$CSV"
        continue
      fi
      row=
      case $scenario in
        cold) sleep 1; row="$(rss_kb "$SERVER_PID"),$(pss_kb "$SERVER_PID"),,,,," ;;
        warm) warm_up; row="$(rss_kb "$SERVER_PID"),$(pss_kb "$SERVER_PID"),$(hwm_kb "$SERVER_PID"),,,," ;;
        idle1k|idle10k)
          warm_up
          n=1000; [[ $scenario == idle10k ]] && n=10000
          read -r rss pss open < <(hold "$name" "$n")
          row="$rss,$pss,$(hwm_kb "$SERVER_PID"),$open,,," ;;
        rate)
          warm_up
          read -r steady peak pss rps ok p99 < <(rate)
          row="$steady,$pss,$peak,,$rps,$ok,$p99" ;;
        saturate)
          warm_up
          read -r peak rps < <(saturate)
          row="$(rss_kb "$SERVER_PID"),$(pss_kb "$SERVER_PID"),$peak,,$rps,," ;;
      esac
      if ! alive; then
        echo "$name exited during $scenario" >&2
        row="nan,nan,,,,,"
      fi
      stop_server "$name"
      echo "$name,$scenario,$round,$row" >>"$CSV"
      printf '%-17s %-8s round %d: %s\n' "$name" "$scenario" "$round" "$row" >&2
    done
  done
done

python3 vs-node/summary.py "$OUT" "$RATE" >"$OUT/summary.txt"
cat "$OUT/summary.txt"
