#!/usr/bin/env bash
# giong-gateway against other gateways in front of the same engine: LiteLLM's
# proxy (Python) and Bifrost (Go). The engine is the mock of bench/gateway.sh
# (bench/gateway/src/bin/mock.rs), which answers at once or streams TOKENS
# events GAP_US apart, so what is measured is each gateway, not a model.
#
#   bench/gateway-competitors.sh
#
# LITELLM names LiteLLM's `litellm` command (pip install 'litellm[proxy]'),
# BIFROST Bifrost's `bifrost-http` (built from github.com/maximhq/bifrost,
# transports/bifrost-http with `go build`; the web UI it embeds plays no part
# here, and an empty ui/index.html is enough to build it). A gateway whose
# command is not given is left out. Bifrost downloads a price list at startup
# and exits when it cannot; the run points it at empty local files.
#
# Method
#   * mock (1 worker) on MOCK_CPU, each gateway on GW_CPU with one worker or
#     process (giong-gateway: 1 worker; LiteLLM: --num_workers 1; Bifrost:
#     GOMAXPROCS=1), the load generator (bench/gateway's load, open loop) on
#     LOAD_CPUS. Only one gateway runs at a time, started fresh for each
#     scenario, in an order that rotates each of ROUNDS rounds.
#   * Scenarios, OpenAI /v1/chat/completions:
#       small_light    84-byte request, LIGHT_RATE req/s over 10 connections,
#                      a rate every gateway here keeps up with
#       small_fixed    the same, RATE req/s over 50 connections; a gateway
#                      that cannot keep up shows as "falls behind" (the load
#                      is open loop: every request is late, none is counted)
#       small_max      the same, as fast as answers come, 32 connections
#       stream         a streamed answer of TOKENS events GAP_US apart, 100
#                      connections, one stream after another
#     each RUN_SECONDS after WARMUP seconds; then the gateway's memory
#     (VmRSS, its children's included) idle and after the scenario.
#   * Each gateway is configured as its documentation says for one
#     OpenAI-compatible backend, with what it logs per request kept off
#     where it has a switch.
#
# raw.txt holds every run as key=value, summary.md the medians.
# Results: bench/results/gateway/<date>-competitors.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-competitors}
ROUNDS=${ROUNDS:-3}
RUN_SECONDS=${RUN_SECONDS:-10}
WARMUP=${WARMUP:-3}
RATE=${RATE:-500}
LIGHT_RATE=${LIGHT_RATE:-50}
TOKENS=${TOKENS:-50}
GAP_US=${GAP_US:-20000}
MOCK_CPU=${MOCK_CPU:-0}
GW_CPU=${GW_CPU:-1}
LOAD_CPUS=${LOAD_CPUS:-2-3}
MOCK_PORT=${MOCK_PORT:-18161}
GW_PORT=${GW_PORT:-18160}
LITELLM=${LITELLM:-}
BIFROST=${BIFROST:-}
mkdir -p "$OUT"
RAW="$OUT/raw.txt"
: >"$RAW"

(cd gateway && cargo build -q --release)
BIN=gateway/target/release
WORK=$(mktemp -d)
PIDS=()
stop() {
  for p in "${PIDS[@]}"; do pkill -TERM -P "$p" 2>/dev/null || true; kill "$p" 2>/dev/null || true; done
  for p in "${PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
  PIDS=()
}
trap 'stop; rm -rf "$WORK"' EXIT

printf '%s' '{"model":"m","messages":[{"role":"user","content":"Say hello."}],"max_tokens":64}' >"$WORK/small.json"
printf '%s' '{"model":"m","messages":[{"role":"user","content":"Say hello."}],"max_tokens":64,"stream":true}' >"$WORK/stream.json"

cat >"$WORK/litellm.yaml" <<YAML
model_list:
  - model_name: m
    litellm_params:
      model: openai/m
      api_base: http://127.0.0.1:$MOCK_PORT/v1
      api_key: none
litellm_settings:
  telemetry: false
  set_verbose: false
  json_logs: false
general_settings:
  disable_spend_logs: true
  # No gateway in this run checks keys (the load generator sends none).
  dangerously_permit_weak_or_unset_master_key: true
YAML
mkdir -p "$WORK/bifrost"
cat >"$WORK/bifrost/config.json" <<JSON
{"providers": {"openai": {"keys": [{"name": "mock", "value": "none", "models": ["m"], "weight": 1.0}],
  "network_config": {"base_url": "http://127.0.0.1:$MOCK_PORT", "default_request_timeout_in_seconds": 60},
  "concurrency_and_buffer_size": {"concurrency": 1000, "buffer_size": 5000}}},
 "client": {"drop_excess_requests": false, "enable_logging": false, "disable_content_logging": true},
 "framework": {"pricing": {"pricing_url": "file://$WORK/bifrost/empty.json",
   "model_parameters_url": "file://$WORK/bifrost/empty.json",
   "mcp_library_url": "file://$WORK/bifrost/library.json"}}}
JSON
# Bifrost downloads its price list and model catalogue at startup and exits when it
# cannot; empty local files keep the run offline.
echo '{}' >"$WORK/bifrost/empty.json"
echo '{"servers":[]}' >"$WORK/bifrost/library.json"

{
  echo "date=$(date -u +%Y-%m-%dT%H:%MZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)"
  echo "giong=$(git -C .. rev-parse --short HEAD)"
  [ -n "$LITELLM" ] && echo "litellm=$("$(dirname "$LITELLM")/python3" -c 'import importlib.metadata as m; print(m.version("litellm"))')"
  [ -n "$BIFROST" ] && echo "bifrost=$(basename "$BIFROST") $(sha256sum "$BIFROST" | cut -c1-12)" &&
    command -v go >/dev/null && echo "bifrost_modules=$(go version -m "$BIFROST" | awk '$1 == "dep" && $2 ~ /maximhq/ {printf "%s@%s ", $2, $3}')"
  echo "light_rate=$LIGHT_RATE rate=$RATE tokens=$TOKENS gap_us=$GAP_US run_seconds=$RUN_SECONDS warmup=$WARMUP rounds=$ROUNDS"
} >"$OUT/env.txt"
cp "$WORK/litellm.yaml" "$WORK/bifrost/config.json" "$OUT/"

wait_ready() { # PORT PATH MODEL
  for _ in $(seq 1 1200); do
    if curl -sf -o /dev/null -H 'content-type: application/json' \
      -d "{\"model\":\"$2\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"max_tokens\":1}" \
      "http://127.0.0.1:$1/v1/chat/completions"; then return 0; fi
    sleep 0.1
  done
  echo "port $1 never answered" >&2
  return 1
}

# The RSS of a process and its descendants, in KiB.
tree_rss_kb() {
  local total=0 p
  for p in $1 $(pgrep -P "$1" 2>/dev/null) $(for c in $(pgrep -P "$1" 2>/dev/null); do pgrep -P "$c"; done); do
    total=$((total + $(awk '/^VmRSS/ {print $2}' "/proc/$p/status" 2>/dev/null || echo 0)))
  done
  echo "$total"
}

# Starts TARGET on GW_PORT; sets GW_PID and MODEL.
start() {
  case $1 in
    direct) GW_PID=""; MODEL=m; return ;;
    giong)
      taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
      MODEL=m ;;
    litellm)
      LITELLM_TELEMETRY=False LITELLM_LOG=ERROR taskset -c "$GW_CPU" "$LITELLM" --config "$WORK/litellm.yaml" \
        --host 127.0.0.1 --port "$GW_PORT" --num_workers 1 >"$OUT/litellm.log" 2>&1 &
      MODEL=m ;;
    bifrost)
      GOMAXPROCS=1 taskset -c "$GW_CPU" "$BIFROST" -host 127.0.0.1 -port "$GW_PORT" -app-dir "$WORK/bifrost" \
        -log-level error >"$OUT/bifrost.log" 2>&1 &
      MODEL=openai/m ;;
  esac
  GW_PID=$!
  PIDS+=("$GW_PID")
  wait_ready "$GW_PORT" "$MODEL"
}

run() { # ROUND SCENARIO TARGET
  local round=$1 scenario=$2 target=$3 port=$GW_PORT body rate conns
  case $scenario in
    small_light) body=small rate=$LIGHT_RATE conns=10 ;;
    small_fixed) body=small rate=$RATE conns=50 ;;
    small_max) body=small rate=0 conns=32 ;;
    stream) body=stream rate=0 conns=100 ;;
  esac
  taskset -c "$MOCK_CPU" "$BIN/mock" "$MOCK_PORT" 1 "$TOKENS" "$GAP_US" >/dev/null 2>&1 &
  PIDS+=($!)
  sleep 0.3
  start "$target"
  [ "$target" = direct ] && port=$MOCK_PORT
  local idle=0 file="$WORK/$body.json"
  [ -n "$GW_PID" ] && { sleep 1; idle=$(tree_rss_kb "$GW_PID"); }
  # The model name differs per gateway: write the body for it.
  sed "s|\"model\":\"m\"|\"model\":\"$MODEL\"|" "$WORK/$body.json" >"$WORK/req.json"
  local line
  line=$(taskset -c "$LOAD_CPUS" "$BIN/load" "127.0.0.1:$port" /v1/chat/completions "$WORK/req.json" \
    "$rate" "$conns" "$RUN_SECONDS" "$WARMUP")
  local after=0
  [ -n "$GW_PID" ] && after=$(tree_rss_kb "$GW_PID")
  stop
  echo "round=$round scenario=$scenario target=$target $line rss_idle_kb=$idle rss_after_kb=$after" | tee -a "$RAW"
}

TARGETS=(direct giong)
[ -n "$LITELLM" ] && TARGETS+=(litellm)
[ -n "$BIFROST" ] && TARGETS+=(bifrost)
n=${#TARGETS[@]}
for round in $(seq 1 "$ROUNDS"); do
  for scenario in small_light small_fixed small_max stream; do
    for k in $(seq 0 $((n - 1))); do
      run "$round" "$scenario" "${TARGETS[$(((k + round) % n))]}"
    done
  done
done

python3 - "$OUT" <<'PY'
import statistics, sys
out = sys.argv[1]
rows = [dict(kv.split("=", 1) for kv in l.split()) for l in open(f"{out}/raw.txt") if l.strip()]
env = open(f"{out}/env.txt").read().strip().replace("\n", "; ")
targets = [t for t in ["direct", "giong", "litellm", "bifrost"] if any(r["target"] == t for r in rows)]
def med(sc, t, k):
    v = [float(r[k]) for r in rows if r["scenario"] == sc and r["target"] == t and k in r]
    return statistics.median(v) if v else None
s = open(f"{out}/summary.md", "w")
s.write(f"# giong-gateway, LiteLLM and Bifrost in front of one engine\n\n{env}\n\nMedians over rounds.\n\n")
s.write("| | " + " | ".join(targets) + " |\n|---|" + "---|" * len(targets) + "\n")
def row(name, sc, k, f):
    def cell(t):
        if t == "direct" and k.startswith("rss"):
            return ""
        v = med(sc, t, k)
        return "falls behind" if v is None else f(v)
    s.write(f"| {name} | " + " | ".join(cell(t) for t in targets) + " |\n")
ms = lambda v: f"{v / 1000:.2f} ms"
row("light rate: p50", "small_light", "lat_p50", ms)
row("light rate: p99", "small_light", "lat_p99", ms)
row("fixed rate: p50", "small_fixed", "lat_p50", ms)
row("fixed rate: p99", "small_fixed", "lat_p99", ms)
row("fixed rate: errors", "small_fixed", "errors", lambda v: f"{v:.0f}")
row("as fast as it goes: req/s", "small_max", "rate", lambda v: f"{v:,.0f}")
row("as fast as it goes: p99", "small_max", "lat_p99", ms)
row("100 streams: first token p50", "stream", "ttfb_p50", ms)
row("100 streams: first token p99", "stream", "ttfb_p99", ms)
row("100 streams: gap p99", "stream", "gap_p99", ms)
row("memory idle", "small_fixed", "rss_idle_kb", lambda v: f"{v / 1024:.1f} MiB")
row("memory after 100 streams", "stream", "rss_after_kb", lambda v: f"{v / 1024:.1f} MiB")
s.close()
print(open(f"{out}/summary.md").read())
PY
