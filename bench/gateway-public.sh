#!/usr/bin/env bash
# The public gateway benchmark: LLM gateways in front of a real engine that
# streams real tokens, measured the way users meet them.
#
#   bench/gateway-public.sh MODEL.gguf
#
# What it answers, and the three faults it avoids that most published
# gateway numbers have: a mock upstream (here llama.cpp's llama-server
# computes every token), answers that are not streamed (here every answer
# is streamed, and every gap between tokens is measured), and medians alone
# (here p50, p90, p99, p99.9 and the maximum, of the time to the first
# token, of every gap between tokens, and of the whole answer).
#
# Targets (each left out when its command is not given):
#   direct     the engine itself, no gateway: the floor
#   giong      giong-gateway's own command (GIONG_GATEWAY, default: built
#              from this checkout), JSON configuration
#   litellm    LiteLLM's proxy (LITELLM: its `litellm` command)
#   bifrost    Bifrost (BIFROST: its `bifrost-http`)
#   envoy      Envoy AI Gateway's standalone `aigw run` (AIGW: the `aigw`
#              command; its Envoy must be installed where aigw looks, as
#              `aigw` itself downloads it, see envoy-setup in the notes below)
#   vllm       vLLM's Rust router (VLLM_ROUTER: its `vllm-router`)
#
# Method
#   * One llama-server (ENGINE_CPUS, ENGINE_THREADS threads, SLOTS slots)
#     serves MODEL for the whole run. Each gateway runs alone, on GW_CPU,
#     with one worker or process where it has a switch for it; the client
#     (bench/gateway's streams) on CLIENT_CPU.
#   * Requests arrive open loop, as a Poisson process at a mean RATE per
#     second (the same schedule for every target in a round), each with a
#     prompt of its own of WORDS words (no prompt cache helps), each asking
#     for TOKENS tokens (ignore_eos), streamed. Times count from when a
#     request was due (no coordinated omission).
#   * Part "steady": every target, at each rate of RATES, RUN_SECONDS after
#     WARMUP seconds, in an order that rotates each of ROUNDS rounds, on
#     OpenAI's API; and direct and giong on Anthropic's API as well. Each
#     gateway is started fresh for each run. Reported for the gateway: its
#     resident memory (its child processes included) at the end, and its
#     CPU time per thousand streamed tokens.
#   * Part "cold": every gateway, COLD_RUNS times: the time from starting
#     the gateway's command to its first streamed answer, and that first
#     answer's time to its first token.
#   * Part "endurance": each target of ENDURE_TARGETS (default: giong) at
#     ENDURE_RATE for ENDURE_SECONDS (default three hours), one line a
#     minute: that minute's percentiles, memory and CPU. Reported: the first
#     and the last ten minutes side by side, and the largest memory seen.
#
# Every run's prompts start with a word of their own (streams' salt), so no
# target is served from the engine's prompt cache what an earlier one read.
#
# raw-*.txt hold every measurement as key=value lines, summary.md the
# medians over rounds. Results: bench/results/gateway/<date>-public.
#
# Notes
#   * A target that answers an error or breaks a stream counts it under
#     errors; one whose answers carry fewer text events than TOKENS counts
#     them under short (a gateway that drops ignore_eos, or tokens that
#     decode to no text).
#   * envoy-setup: `aigw run` fetches Envoy's list of versions from
#     archive.tetratelabs.io before it runs Envoy unless a version is
#     installed and named: put Envoy's release binary at
#     ~/.local/share/aigw/envoy-versions/<v>/bin/envoy and <v> in
#     ~/.local/share/aigw/envoy-version, <v> being the version in
#     cmd/aigw/download_envoy.go of that aigw.
set -euo pipefail
cd "$(dirname "$0")"

MODEL=$(realpath "$1")
PARTS=${PARTS:-steady cold endurance}
LLAMA_SERVER=${LLAMA_SERVER:-llama-server}
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-public}
ROUNDS=${ROUNDS:-3}
RATES=${RATES:-0.5 1.5}
RUN_SECONDS=${RUN_SECONDS:-300}
WARMUP=${WARMUP:-30}
WORDS=${WORDS:-200}
TOKENS=${TOKENS:-128}
CONNS=${CONNS:-64}
SLOTS=${SLOTS:-8}
ENGINE_CPUS=${ENGINE_CPUS:-0-1}
ENGINE_THREADS=${ENGINE_THREADS:-2}
GW_CPU=${GW_CPU:-2}
CLIENT_CPU=${CLIENT_CPU:-3}
COLD_RUNS=${COLD_RUNS:-5}
ENDURE_TARGETS=${ENDURE_TARGETS:-giong}
ENDURE_RATE=${ENDURE_RATE:-${RATES##* }}
ENDURE_SECONDS=${ENDURE_SECONDS:-10800}
ENGINE_PORT=${ENGINE_PORT:-18201}
GW_PORT=${GW_PORT:-18300}
LITELLM=${LITELLM:-}
BIFROST=${BIFROST:-}
AIGW=${AIGW:-}
VLLM_ROUTER=${VLLM_ROUTER:-}
mkdir -p "$OUT"

(cd gateway && cargo build -q --release --bin streams)
STREAMS=gateway/target/release/streams
if [ -z "${GIONG_GATEWAY:-}" ]; then
  (cd .. && cargo build -q --release -p giong-gateway --bin giong-gateway)
  GIONG_GATEWAY=$(cd .. && cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/giong-gateway
fi

WORK=$(mktemp -d)
ENGINE_PID=""
GW_PID=""
stop_gateway() {
  if [ -n "$GW_PID" ]; then
    pkill -TERM -P "$GW_PID" 2>/dev/null || true
    kill "$GW_PID" 2>/dev/null || true
    wait "$GW_PID" 2>/dev/null || true
    # aigw's Envoy and LiteLLM's workers can outlive their parent briefly.
    for _ in $(seq 50); do
      curl -s -m 1 -o /dev/null "http://127.0.0.1:$GW_PORT/" || break
      sleep 0.1
    done
  fi
  GW_PID=""
}
stop_all() {
  stop_gateway
  [ -n "$ENGINE_PID" ] && { kill "$ENGINE_PID" 2>/dev/null || true; wait "$ENGINE_PID" 2>/dev/null || true; }
  rm -rf "$WORK"
}
trap stop_all EXIT

# ------------------------------------------------------------ configs
cat >"$WORK/giong.json" <<JSON
{"queue": {"max_waiting": 10000, "max_wait_ms": 600000},
 "models": [{"name": "m", "backends": [
   {"url": "http://127.0.0.1:$ENGINE_PORT", "engine": "llama_cpp", "slots": $SLOTS}]}]}
JSON
cat >"$WORK/litellm.yaml" <<YAML
model_list:
  - model_name: m
    litellm_params:
      model: openai/m
      api_base: http://127.0.0.1:$ENGINE_PORT/v1
      api_key: none
litellm_settings:
  telemetry: false
  set_verbose: false
  json_logs: false
general_settings:
  disable_spend_logs: true
  # No gateway in this run checks keys.
  dangerously_permit_weak_or_unset_master_key: true
YAML
mkdir -p "$WORK/bifrost"
cat >"$WORK/bifrost/config.json" <<JSON
{"providers": {"openai": {"keys": [{"name": "engine", "value": "none", "models": ["m"], "weight": 1.0}],
  "network_config": {"base_url": "http://127.0.0.1:$ENGINE_PORT", "default_request_timeout_in_seconds": 600},
  "concurrency_and_buffer_size": {"concurrency": 1000, "buffer_size": 5000}}},
 "client": {"drop_excess_requests": false, "enable_logging": false, "disable_content_logging": true},
 "framework": {"pricing": {"pricing_url": "file://$WORK/bifrost/empty.json",
   "model_parameters_url": "file://$WORK/bifrost/empty.json",
   "mcp_library_url": "file://$WORK/bifrost/library.json"}}}
JSON
# Bifrost downloads a price list and a model catalogue at startup and exits
# when it cannot; empty local files keep the run offline.
echo '{}' >"$WORK/bifrost/empty.json"
echo '{"servers":[]}' >"$WORK/bifrost/library.json"
# aigw: its example for an OpenAI-compatible engine (examples/aigw/ollama.yaml)
# without the access log, on our ports, with Envoy on one thread.
cat >"$WORK/aigw.yaml" <<YAML
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata:
  name: aigw-run
spec:
  controllerName: gateway.envoyproxy.io/gatewayclass-controller
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: aigw-run
  namespace: default
spec:
  gatewayClassName: aigw-run
  listeners:
    - name: http
      protocol: HTTP
      port: $GW_PORT
  infrastructure:
    parametersRef:
      group: gateway.envoyproxy.io
      kind: EnvoyProxy
      name: envoy-ai-gateway
---
apiVersion: gateway.envoyproxy.io/v1alpha1
kind: EnvoyProxy
metadata:
  name: envoy-ai-gateway
  namespace: default
spec:
  concurrency: 1
  logging:
    level:
      default: error
---
apiVersion: aigateway.envoyproxy.io/v1beta1
kind: AIGatewayRoute
metadata:
  name: aigw-run
  namespace: default
spec:
  parentRefs:
    - name: aigw-run
      kind: Gateway
      group: gateway.networking.k8s.io
  rules:
    - matches:
        - headers:
            - type: RegularExpression
              name: x-ai-eg-model
              value: .*
      backendRefs:
        - name: engine
          namespace: default
      timeouts:
        request: 600s
---
apiVersion: gateway.envoyproxy.io/v1alpha1
kind: Backend
metadata:
  name: engine
  namespace: default
spec:
  endpoints:
    - ip:
        address: 127.0.0.1
        port: $ENGINE_PORT
---
apiVersion: aigateway.envoyproxy.io/v1beta1
kind: AIServiceBackend
metadata:
  name: engine
  namespace: default
spec:
  timeouts:
    request: 10m
  schema:
    name: OpenAI
  backendRef:
    name: engine
    kind: Backend
    group: gateway.envoyproxy.io
    namespace: default
---
apiVersion: gateway.envoyproxy.io/v1alpha1
kind: ClientTrafficPolicy
metadata:
  name: client-buffer-limit
  namespace: default
spec:
  targetRefs:
    - group: gateway.networking.k8s.io
      kind: Gateway
      name: aigw-run
  connection:
    bufferLimit: 50Mi
YAML
cp "$WORK/giong.json" "$WORK/litellm.yaml" "$WORK/bifrost/config.json" "$WORK/aigw.yaml" "$OUT/"

{
  echo "date=$(date -u +%Y-%m-%dT%H:%MZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)"
  echo "model=$(basename "$MODEL") bytes=$(stat -c %s "$MODEL")"
  echo "llama_server=$("$LLAMA_SERVER" --version 2>&1 | grep -m1 version)"
  echo "giong=$(git -C .. rev-parse --short HEAD) giong_gateway=$("$GIONG_GATEWAY" --version)"
  [ -n "$LITELLM" ] && echo "litellm=$("$(dirname "$LITELLM")/python3" -c 'import importlib.metadata as m; print(m.version("litellm"))')"
  [ -n "$BIFROST" ] && echo "bifrost=$(sha256sum "$BIFROST" | cut -c1-12)$(command -v go >/dev/null &&
    go version -m "$BIFROST" | awk '$1 == "dep" && $2 == "github.com/maximhq/bifrost/core" {printf " core@%s", $3}')"
  [ -n "$AIGW" ] && echo "aigw=$("$AIGW" version 2>&1 | head -1) envoy=$(cat ~/.local/share/aigw/envoy-version 2>/dev/null)"
  [ -n "$VLLM_ROUTER" ] && echo "vllm_router=$("$VLLM_ROUTER" --version 2>&1 | grep -v DEBUG | head -1)"
  echo "slots=$SLOTS engine_cpus=$ENGINE_CPUS engine_threads=$ENGINE_THREADS gw_cpu=$GW_CPU client_cpu=$CLIENT_CPU"
  echo "rates=$RATES words=$WORDS tokens=$TOKENS run_seconds=$RUN_SECONDS warmup=$WARMUP rounds=$ROUNDS"
} >"$OUT/env.txt"

# ------------------------------------------------------------ helpers
ready() { # PORT MODEL: one streamed answer of two tokens
  curl -sf -m 30 -o /dev/null -H 'content-type: application/json' \
    -d "{\"model\":\"$2\",\"stream\":true,\"max_tokens\":2,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" \
    "http://127.0.0.1:$1/v1/chat/completions"
}
wait_ready() { # PORT MODEL
  for _ in $(seq 1 1200); do
    ready "$1" "$2" && return 0
    sleep 0.1
  done
  echo "port $1 never answered" >&2
  return 1
}

model_of() {
  case $1 in bifrost) echo openai/m ;; *) echo m ;; esac
}

# Starts TARGET's gateway on GW_PORT (not waiting); sets GW_PID.
start_gateway() {
  case $1 in
    direct) GW_PID="" ;;
    giong)
      taskset -c "$GW_CPU" "$GIONG_GATEWAY" --config "$WORK/giong.json" --listen "127.0.0.1:$GW_PORT" \
        >"$OUT/giong.log" 2>&1 &
      GW_PID=$! ;;
    litellm)
      LITELLM_TELEMETRY=False LITELLM_LOG=ERROR taskset -c "$GW_CPU" "$LITELLM" --config "$WORK/litellm.yaml" \
        --host 127.0.0.1 --port "$GW_PORT" --num_workers 1 >"$OUT/litellm.log" 2>&1 &
      GW_PID=$! ;;
    bifrost)
      GOMAXPROCS=1 taskset -c "$GW_CPU" "$BIFROST" -host 127.0.0.1 -port "$GW_PORT" -app-dir "$WORK/bifrost" \
        -log-level error >"$OUT/bifrost.log" 2>&1 &
      GW_PID=$! ;;
    envoy)
      rm -rf "$WORK/aigw-state" "$WORK/aigw-run"
      GOMAXPROCS=1 taskset -c "$GW_CPU" "$AIGW" run "$WORK/aigw.yaml" --admin-port $((GW_PORT + 1)) \
        --state-home "$WORK/aigw-state" --runtime-dir "$WORK/aigw-run" >"$OUT/aigw.log" 2>&1 &
      GW_PID=$! ;;
    vllm)
      taskset -c "$GW_CPU" "$VLLM_ROUTER" --worker-urls "http://127.0.0.1:$ENGINE_PORT" \
        --host 127.0.0.1 --port "$GW_PORT" --policy round_robin >"$OUT/vllm-router.log" 2>&1 &
      GW_PID=$! ;;
  esac
}

port_of() { [ "$1" = direct ] && echo "$ENGINE_PORT" || echo "$GW_PORT"; }

TARGETS=(direct giong)
[ -n "$LITELLM" ] && TARGETS+=(litellm)
[ -n "$BIFROST" ] && TARGETS+=(bifrost)
[ -n "$AIGW" ] && TARGETS+=(envoy)
[ -n "$VLLM_ROUTER" ] && TARGETS+=(vllm)

taskset -c "$ENGINE_CPUS" "$LLAMA_SERVER" -m "$MODEL" --host 127.0.0.1 --port "$ENGINE_PORT" \
  -t "$ENGINE_THREADS" --parallel "$SLOTS" -c $((SLOTS * (WORDS * 2 + TOKENS + 256))) --metrics \
  >"$OUT/engine.log" 2>&1 &
ENGINE_PID=$!
wait_ready "$ENGINE_PORT" m

# ------------------------------------------------------------ steady
if [[ " $PARTS " == *" steady "* ]]; then
  RAW="$OUT/raw-steady.txt"
  : >"$RAW"
  n=${#TARGETS[@]}
  for round in $(seq 1 "$ROUNDS"); do
    i=0
    for rate in $RATES; do
      i=$((i + 1))
      seed=$((round * 100 + i))
      for k in $(seq 0 $((n - 1))); do
        target=${TARGETS[$(((k + round) % n))]}
        apis=openai
        [[ $target == direct || $target == giong ]] && apis="openai anthropic"
        for api in $apis; do
          start_gateway "$target"
          wait_ready "$(port_of "$target")" "$(model_of "$target")"
          line=$(taskset -c "$CLIENT_CPU" "$STREAMS" addr="127.0.0.1:$(port_of "$target")" api="$api" \
            model="$(model_of "$target")" rate="$rate" conns="$CONNS" seconds="$RUN_SECONDS" \
            warmup="$WARMUP" words="$WORDS" tokens="$TOKENS" seed="$seed" salt="r$round-$target-$api-$rate" \
            pids="${GW_PID:-}")
          stop_gateway
          echo "round=$round load=$rate target=$target api=$api $line" | tee -a "$RAW"
        done
      done
    done
  done
fi

# ------------------------------------------------------------ cold
if [[ " $PARTS " == *" cold "* ]]; then
  RAW="$OUT/raw-cold.txt"
  : >"$RAW"
  for run in $(seq 1 "$COLD_RUNS"); do
    for target in "${TARGETS[@]}"; do
      [ "$target" = direct ] && continue
      t0=$(date +%s%N)
      start_gateway "$target"
      wait_ready "$GW_PORT" "$(model_of "$target")"
      t1=$(date +%s%N)
      line=$(taskset -c "$CLIENT_CPU" "$STREAMS" addr="127.0.0.1:$GW_PORT" model="$(model_of "$target")" \
        count=1 conns=1 warmup=0 words="$WORDS" tokens="$TOKENS" seed=$((90000 + run)) salt="cold-$target")
      rss=$(for p in $GW_PID $(pgrep -P "$GW_PID"); do awk '/^VmRSS/ {print $2}' "/proc/$p/status" 2>/dev/null; done |
        awk '{s += $1} END {print s + 0}')
      stop_gateway
      echo "run=$run target=$target ready_ms=$(((t1 - t0) / 1000000)) first_rss_kb=$rss $line" | tee -a "$RAW"
    done
  done
fi

# ------------------------------------------------------------ endurance
if [[ " $PARTS " == *" endurance "* ]]; then
  for target in $ENDURE_TARGETS; do
    RAW="$OUT/raw-endurance-$target.txt"
    start_gateway "$target"
    wait_ready "$(port_of "$target")" "$(model_of "$target")"
    taskset -c "$CLIENT_CPU" "$STREAMS" addr="127.0.0.1:$(port_of "$target")" model="$(model_of "$target")" \
      rate="$ENDURE_RATE" conns="$CONNS" seconds="$ENDURE_SECONDS" warmup="$WARMUP" words="$WORDS" \
      tokens="$TOKENS" seed=777 salt="endure-$target" bucket=60 pids="${GW_PID:-}" | sed "s/^/target=$target /" >"$RAW"
    stop_gateway
  done
fi

python3 - "$OUT" <<'PY'
import os, statistics, sys
out = sys.argv[1]
env = open(f"{out}/env.txt").read().strip().replace("\n", "; ")
def rows(name):
    p = f"{out}/{name}"
    if not os.path.exists(p):
        return []
    return [dict(kv.split("=", 1) for kv in l.split() if "=" in kv) for l in open(p) if l.strip()]
names = {"direct": "engine alone", "giong": "giong-gateway", "litellm": "LiteLLM", "bifrost": "Bifrost",
         "envoy": "Envoy AI Gateway", "vllm": "vLLM Router"}
s = open(f"{out}/summary.md", "w")
s.write(f"# Gateways in front of a real engine\n\n{env}\n\n")
st = rows("raw-steady.txt")
if st:
    s.write("## Steady load\n\nMedians over rounds. Times in ms from when the request was due; "
            "CPU in ms of the gateway's processes per 1,000 streamed tokens.\n")
    for api in ["openai", "anthropic"]:
        for rate in sorted({r["load"] for r in st}, key=float):
            rs = [r for r in st if r["api"] == api and r["load"] == rate]
            if not rs:
                continue
            s.write(f"\n### {api}, {rate} requests/s\n\n")
            s.write("| | answers | errors | short | ttft p50 | ttft p99 | ttft p99.9 | gap p50 | gap p99 | gap p99.9 | answer p99 | memory | CPU / 1k tokens |\n")
            s.write("|---|" + "---|" * 12 + "\n")
            for t in names:
                tr = [r for r in rs if r["target"] == t]
                if not tr:
                    continue
                med = lambda k: statistics.median(float(r.get(k, 0)) for r in tr)
                ms = lambda k: f"{med(k) / 1000:.1f}"
                gap = lambda k: f"{med(k) / 1000:.2f}"
                mem = "" if t == "direct" else f"{med('rss_kb') / 1024:.1f} MiB"
                cpu = "" if t == "direct" else f"{statistics.median(float(r['cpu_ms']) * 1000 / max(1, int(r['tokens'])) for r in tr):.1f}"
                s.write(f"| {names[t]} | {med('ok'):.0f} | {med('errors'):.0f} | {med('short'):.0f} | {ms('ttft_p50')} | {ms('ttft_p99')} | {ms('ttft_p999')} | "
                        f"{gap('itl_p50')} | {gap('itl_p99')} | {gap('itl_p999')} | {ms('e2e_p99')} | {mem} | {cpu} |\n")
cold = rows("raw-cold.txt")
if cold:
    s.write("\n## Cold start\n\nMedians over runs: from starting the gateway's command to its first answer, "
            "the first streamed answer's time to its first token, and the memory after it.\n\n")
    s.write("| | start to ready | first answer ttft | memory after it |\n|---|---|---|---|\n")
    for t in names:
        tr = [r for r in cold if r["target"] == t]
        if tr:
            med = lambda k: statistics.median(float(r[k]) for r in tr)
            s.write(f"| {names[t]} | {med('ready_ms'):.0f} ms | {med('ttft_p50') / 1000:.1f} ms | {med('first_rss_kb') / 1024:.1f} MiB |\n")
for t in names:
    en = [r for r in rows(f"raw-endurance-{t}.txt") if "t" in r and r.get("warmup") == "0"]
    if not en:
        continue
    s.write(f"\n## Endurance: {names[t]}, {len(en)} minutes\n\nMedians over the first and the last ten minutes.\n\n")
    s.write("| | answers/min | errors | ttft p99 | gap p99 | gap p99.9 | memory | CPU s/min |\n|---|---|---|---|---|---|---|---|\n")
    for label, part in [("first 10 min", en[:10]), ("last 10 min", en[-10:])]:
        med = lambda k: statistics.median(float(r.get(k, 0)) for r in part)
        s.write(f"| {label} | {med('ok'):.0f} | {sum(int(r['errors']) for r in part)} | {med('ttft_p99') / 1000:.1f} ms | "
                f"{med('itl_p99') / 1000:.2f} ms | {med('itl_p999') / 1000:.2f} ms | {med('rss_kb') / 1024:.1f} MiB | {med('cpu_ms') / 1000:.2f} |\n")
    s.write(f"\nLargest memory seen: {max(int(r['rss_kb']) for r in en) / 1024:.1f} MiB; errors in all: {sum(int(r['errors']) for r in en)}.\n")
s.close()
print(open(f"{out}/summary.md").read())
PY
