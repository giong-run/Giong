#!/usr/bin/env bash
# Benchmark: memory and deploy size of the same small JSON API on giong and
# on the stacks people most often pick for a web API: Node, Bun, Deno,
# Python, Go and Java.
#
#   bench/vs-stacks.sh [rounds]
#
#   SERVERS="giong-web fastapi go-gin" bench/vs-stacks.sh 3
#
# The API (GET /json, /users, /users/:id) is bench/giong-web/src/main.rs on
# giong and bench/vs-stacks/*/ (bench/vs-node/fastify.js for Fastify) on the
# others: the same routes, the same JSON. The scenarios and columns are those
# of bench/vs-node.sh:
#
#   cold      RSS right after start, before any request
#   warm      RSS after a 5 s warm-up (wrk, 8 connections, GET /users), then
#             2 s quiet
#   idle1k    RSS with 1,000 keep-alive connections held idle by bench/hold
#   idle10k   the same with 10,000 connections
#   rate      oha sends RATE req/s (default 2,000) of GET /users over 50
#             connections for RATE_SECS (default 30) s: median RSS of the
#             second half, peak (VmHWM), req/s reached, p99
#   saturate  wrk, 2 threads, 256 connections, GET /users for 15 s: peak RSS
#             and req/s
#
# Servers, each with its defaults except where a default would close the
# idle connections before they are counted (keep-alive 60 s everywhere, as
# giong-http; Tomcat accepts 20,000 connections instead of 8,192):
#   giong-web     giong-web router + serde, 1 worker
#   fastify       Fastify 5 on Node (LTS), 1 process
#   bun           Bun.serve with its built-in routes
#   bun-hono      Hono on Bun
#   deno          Deno.serve
#   fastapi       FastAPI on uvicorn (uvloop + httptools), 1 worker
#   go-nethttp    Go net/http (ServeMux patterns)
#   go-gin        Gin
#   spring-boot   Spring Boot (Spring MVC on Tomcat), default JVM settings
#   spring-boot-xmx256m   the same jar with -Xmx256m: the JVM sizes its heap
#                 from the machine's RAM by default (a quarter of it); 256 MiB
#                 is the smallest power of two that held 10,000 connections
#                 here without an OutOfMemoryError (128 MiB did not)
#   spring-native the same app as a GraalVM native image (GRAALVM_HOME,
#                 `mvn -Pnative native:compile`), default settings
#   spring-native-pgo   the same native image built with profile-guided
#                 optimization (Oracle GraalVM): an instrumented image is run
#                 for about 90 s on this benchmark's own requests (wrk on
#                 /users, /json and /users/:id, then 2,000 req/s of /users),
#                 and its profile feeds the final build
#
# Every server is pinned to CPUs 0-1 and the load generators to CPUs 2-3.
# Go's runtime and the JVM size their thread pools from those two CPUs; the
# others use one thread for requests.
#
# Requires: cargo, wrk, oha, ss, python3, `ulimit -n` >= 10100, and the
# stacks: NODE, BUN, DENO, GO (with GOTOOLCHAIN if set), PYTHON (an
# interpreter for the FastAPI venv, built with uv), JAVA and mvn, and
# GRAALVM_HOME for spring-native and spring-native-pgo.
# Results: bench/results/vs-stacks/ (or $OUT).
set -euo pipefail
cd "$(dirname "$0")"

ROUNDS=${1:-3}
NODE=${NODE:-$(command -v node)}
BUN=${BUN:-$(command -v bun)}
DENO=${DENO:-$(command -v deno)}
GO=${GO:-$(command -v go)}
PYTHON=${PYTHON:-$(command -v python3)}
JAVA=${JAVA:-$(command -v java)}
RATE=${RATE:-2000}
RATE_SECS=${RATE_SECS:-30}
SCENARIOS=${SCENARIOS:-cold warm idle1k idle10k rate saturate}
OUT=${OUT:-results/vs-stacks}
read -r -a NAMES <<<"${SERVERS:-giong-web fastify bun bun-hono deno fastapi go-nethttp go-gin spring-boot spring-boot-xmx256m spring-native spring-native-pgo}"
mkdir -p "$OUT"
CSV="$OUT/raw.csv"
S=vs-stacks

if (( $(ulimit -n) < 10100 )); then
  echo "ulimit -n is $(ulimit -n): raise it to 10100 or more" >&2
  exit 1
fi

echo "building..." >&2
(cd hold && cargo build --release -q)
(cd giong-web && cargo build --release -q)
(cd vs-node && PATH="$(dirname "$NODE"):$PATH" npm ci --no-audit --no-fund -s)
(cd $S/bun && "$BUN" install --frozen-lockfile --silent)
(cd $S/python && uv venv -q --allow-existing -p "$PYTHON" .venv && uv pip install -q -r requirements.txt --python .venv/bin/python)
(cd $S/go && "$GO" build -ldflags="-s -w" -o bin/nethttp ./nethttp && "$GO" build -ldflags="-s -w" -o bin/gin ./gin)
if [[ " ${NAMES[*]} " == *" spring-native "* ]]; then
  (cd $S/java && JAVA_HOME="$GRAALVM_HOME" PATH="$GRAALVM_HOME/bin:$PATH" mvn -q -B -Pnative native:compile -DskipTests)
fi
if [[ " ${NAMES[*]} " == *" spring-native-pgo "* ]]; then
  native() { (cd $S/java && JAVA_HOME="$GRAALVM_HOME" PATH="$GRAALVM_HOME/bin:$PATH" \
    mvn -q -B -Pnative native:compile -DskipTests "$@"); }
  native -DimageName=bench-spring-pgo-inst -DbuildArgs=--pgo-instrument
  # The instrumented image writes default.iprof to its working directory on exit.
  (cd $S/java/target && rm -f default.iprof && exec env PORT=3084 taskset -c 0-1 ./bench-spring-pgo-inst >/dev/null) &
  until curl -sf -o /dev/null http://127.0.0.1:3084/json; do sleep 0.2; done
  for path in /users /json /users/42; do
    taskset -c 2-3 wrk -t2 -c64 -d20s "http://127.0.0.1:3084$path" >/dev/null
  done
  taskset -c 2-3 oha --no-tui -z 30s -c 50 -q 2000 http://127.0.0.1:3084/users >/dev/null
  pkill -TERM -f bench-spring-pgo-inst
  wait
  native -DimageName=bench-spring-pgo -DbuildArgs=--pgo=$PWD/$S/java/target/default.iprof
fi
(cd $S/java && mvn -q -B package -DskipTests)
"$DENO" cache -q $S/deno/server.ts
# The container's JAVA_TOOL_OPTIONS / _JAVA_OPTIONS (proxy, disabled
# intrinsics) are not part of a default JVM.
JVM="env -u JAVA_TOOL_OPTIONS -u _JAVA_OPTIONS"

declare -A CMD=(
  [giong-web]="env GIONG_WORKERS=1 taskset -c 0-1 giong-web/target/release/bench-giong-web"
  [fastify]="env PORT=3022 taskset -c 0-1 $NODE vs-node/fastify.js"
  [bun]="env PORT=3051 taskset -c 0-1 $BUN $S/bun/server.ts"
  [bun-hono]="env PORT=3052 taskset -c 0-1 $BUN $S/bun/hono.ts"
  [deno]="env PORT=3061 taskset -c 0-1 $DENO run --allow-net --allow-env $S/deno/server.ts"
  [fastapi]="taskset -c 0-1 $S/python/.venv/bin/uvicorn app:app --app-dir $S/python --host 127.0.0.1 --port 3031 --workers 1 --timeout-keep-alive 60 --log-level warning --no-access-log"
  [go-nethttp]="env PORT=3041 taskset -c 0-1 $S/go/bin/nethttp"
  [go-gin]="env PORT=3042 taskset -c 0-1 $S/go/bin/gin"
  [spring-boot]="$JVM PORT=3081 taskset -c 0-1 $JAVA -jar $S/java/target/bench-spring.jar"
  [spring-boot-xmx256m]="$JVM PORT=3082 taskset -c 0-1 $JAVA -Xmx256m -jar $S/java/target/bench-spring.jar"
  [spring-native]="env PORT=3083 taskset -c 0-1 $S/java/target/bench-spring"
  [spring-native-pgo]="env PORT=3085 taskset -c 0-1 $S/java/target/bench-spring-pgo"
)
declare -A PORT=([giong-web]=3011 [fastify]=3022 [bun]=3051 [bun-hono]=3052 [deno]=3061
  [fastapi]=3031 [go-nethttp]=3041 [go-gin]=3042 [spring-boot]=3081 [spring-boot-xmx256m]=3082
  [spring-native]=3083 [spring-native-pgo]=3085)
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
  for _ in $(seq 600); do
    if curl -s -o /dev/null "$URL/json"; then return; fi
    sleep 0.05
  done
}
alive() { kill -0 "$SERVER_PID" 2>/dev/null; }
stop_server() {
  kill "$SERVER_PID" 2>/dev/null || true
  wait "$SERVER_PID" 2>/dev/null || true
  # Wait for the port to close before the next server starts.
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
  # Every connection must still be open when it is counted (most servers close
  # idle keep-alive connections after a timeout).
  open=$(established "${PORT[$name]}")
  kill "$client" 2>/dev/null || true
  wait "$client" 2>/dev/null || true
  rm -f "$log"
  echo "$rss $pss $open"
}

rate() { # -> "steady_rss_kib peak_kib pss_kib rps ok_rate p99_ms p50_ms p999_ms"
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
lat = d["latencyPercentiles"]
ms = lambda k: f"{(lat[k] or 0) * 1000:.2f}"
print(steady, peak, pss, f"{s['requestsPerSec']:.0f}", f"{s['successRate']:.4f}", ms("p99"), ms("p50"), ms("p99.9"))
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
  echo "node: $($NODE -v), fastify $(cd vs-node && "$NODE" -p 'require("fastify/package.json").version')"
  echo "bun: $($BUN --version), hono $(cd $S/bun && "$BUN" -e 'console.log(require("hono/package.json").version)')"
  echo "deno: $($DENO --version | head -1)"
  echo "python: $($S/python/.venv/bin/python -V), $($S/python/.venv/bin/python -c 'import fastapi, uvicorn; print("fastapi", fastapi.__version__, "uvicorn", uvicorn.__version__)')"
  echo "go: $($GO version), $(awk '/gin-gonic\/gin / {print "gin", $NF}' $S/go/go.mod)"
  echo "java: $($JVM $JAVA -version 2>&1 | head -1), spring boot $(sed -n 's:.*<version>\(.*\)</version>.*:\1:p' $S/java/pom.xml | head -1)"
  [[ -n ${GRAALVM_HOME:-} ]] && echo "graalvm: $($JVM "$GRAALVM_HOME/bin/native-image" --version 2>&1 | head -1)"
  echo "wrk: $(wrk -v 2>&1 | head -1)"
  echo "oha: $(oha --version)"
} >"$OUT/machine.txt"

# Deploy size: what a service needs on disk besides the OS, as each stack is
# installed here (no slimmed images, no jlink).
strip -o "$OUT/.giong-web.stripped" giong-web/target/release/bench-giong-web
fastify_mods=$(mktemp -d)
PATH="$(dirname "$NODE"):$PATH" npm install -s --no-audit --no-fund --prefix "$fastify_mods" \
  "fastify@$(cd vs-node && "$NODE" -p 'require("fastify/package.json").version')" >/dev/null
py_base=$($S/python/.venv/bin/python -c 'import sys; print(sys.base_prefix)')
py_site=$($S/python/.venv/bin/python -c 'import sysconfig; print(sysconfig.get_paths()["purelib"])')
java_home=$(dirname "$(dirname "$(readlink -f "$JAVA")")")
{
  echo "stack,item,bytes"
  echo "giong-web,binary (stripped),$(stat -c %s "$OUT/.giong-web.stripped")"
  echo "fastify,node binary,$(stat -c %s "$(readlink -f "$NODE")")"
  echo "fastify,node_modules (fastify only),$(du -sb "$fastify_mods/node_modules" | cut -f1)"
  echo "bun,bun binary,$(stat -c %s "$(readlink -f "$BUN")")"
  echo "bun-hono,bun binary,$(stat -c %s "$(readlink -f "$BUN")")"
  echo "bun-hono,node_modules (hono),$(du -sb $S/bun/node_modules | cut -f1)"
  echo "deno,deno binary,$(stat -c %s "$(readlink -f "$DENO")")"
  echo "fastapi,python install ($py_base),$(du -sb "$py_base" | cut -f1)"
  echo "fastapi,site-packages (fastapi + uvicorn[standard]),$(du -sb "$py_site" | cut -f1)"
  echo "go-nethttp,binary (-ldflags=-s -w),$(stat -c %s $S/go/bin/nethttp)"
  echo "go-gin,binary (-ldflags=-s -w),$(stat -c %s $S/go/bin/gin)"
  echo "spring-boot,JDK ($java_home),$(du -sb "$java_home" | cut -f1)"
  echo "spring-boot,fat jar,$(stat -c %s $S/java/target/bench-spring.jar)"
  if [[ -x $S/java/target/bench-spring ]]; then
    echo "spring-native,native image (as built),$(stat -c %s $S/java/target/bench-spring)"
    echo "spring-native,JDK libraries shipped beside it,$(cat $S/java/target/*.so | wc -c)"
  fi
  if [[ -x $S/java/target/bench-spring-pgo ]]; then
    echo "spring-native-pgo,native image with PGO (as built),$(stat -c %s $S/java/target/bench-spring-pgo)"
    echo "spring-native-pgo,JDK libraries shipped beside it,$(cat $S/java/target/*.so | wc -c)"
  fi
} >"$OUT/size.csv"
rm -rf "$OUT"/.*.stripped "$fastify_mods"

echo "server,scenario,round,rss_kib,pss_kib,peak_kib,conns,rps,ok,p99_ms,p50_ms,p999_ms" >"$CSV"
for round in $(seq 1 "$ROUNDS"); do
  for name in "${NAMES[@]}"; do
    for scenario in $SCENARIOS; do
      start_server "$name"
      if ! alive; then
        echo "$name did not start" >&2
        echo "$name,$scenario,$round,nan,nan,,,,,,," >>"$CSV"
        continue
      fi
      row=
      case $scenario in
        cold) sleep 1; row="$(rss_kb "$SERVER_PID"),$(pss_kb "$SERVER_PID"),,,,,,," ;;
        warm) warm_up; row="$(rss_kb "$SERVER_PID"),$(pss_kb "$SERVER_PID"),$(hwm_kb "$SERVER_PID"),,,,,," ;;
        idle1k|idle10k)
          warm_up
          n=1000; [[ $scenario == idle10k ]] && n=10000
          read -r rss pss open < <(hold "$name" "$n")
          row="$rss,$pss,$(hwm_kb "$SERVER_PID"),$open,,,,," ;;
        rate)
          warm_up
          read -r steady peak pss rps ok p99 p50 p999 < <(rate)
          row="$steady,$pss,$peak,,$rps,$ok,$p99,$p50,$p999" ;;
        saturate)
          warm_up
          read -r peak rps < <(saturate)
          row="$(rss_kb "$SERVER_PID"),$(pss_kb "$SERVER_PID"),$peak,,$rps,,,," ;;
      esac
      if ! alive; then
        echo "$name exited during $scenario" >&2
        row="nan,nan,,,,,,,"
      fi
      stop_server "$name"
      echo "$name,$scenario,$round,$row" >>"$CSV"
      printf '%-17s %-8s round %d: %s\n' "$name" "$scenario" "$round" "$row" >&2
    done
  done
done

python3 $S/summary.py "$OUT" "$RATE" >"$OUT/summary.txt"
cat "$OUT/summary.txt"
