#!/usr/bin/env bash
# `giong-gateway epp` beside the endpoint picker of the Gateway API Inference
# Extension itself (its `epp`, release 1.0.0), each behind the same Envoy and
# reading the same InferencePool from the same Kubernetes API: what asking a
# picker costs a request, and where each sends the turns of conversations
# whose engines keep a prompt cache.
#
#   scripts/epp-envoy/fetch.sh DIR                 # once: Envoy, a Kubernetes API
#   REFERENCE=/path/to/epp bench/gateway-epp.sh DIR
#
# REFERENCE names the extension's picker, built from its source
# (sigs.k8s.io/gateway-api-inference-extension at v1.0.0, `go build ./cmd/epp`);
# without it only giong's picker and no picker are measured. GATEWAY names
# `giong-gateway` (by default target/release/giong-gateway of this
# checkout, built first).
#
# Method
#   * A Kubernetes API without nodes (kube-apiserver and etcd, as
#     scripts/epp-kube.sh starts them) holds the pool and three pods whose
#     status says 127.0.0.1 to 127.0.0.3; engines listen there. Envoy
#     (scripts/epp-envoy/envoy.py: `ext_proc` with bodies in
#     FULL_DUPLEX_STREAMED mode, the `override_host` policy, one worker)
#     asks the picker over TLS, as gateways do.
#   * Targets: `none` (the same Envoy asks no picker: the pods in turn),
#     `giong` (`giong-gateway epp`, its defaults; it reads the API through
#     `kubectl proxy`), `reference` (the extension's `epp` with the plugins
#     its chart configures: queue, KV cache and prefix cache scorers; it
#     reads the pods' `/metrics` as it does vLLM's), and in the routing part
#     `giong2` (two giong pickers, Envoy asking each in turn). One target
#     runs at a time, started fresh, in an order that rotates each of ROUNDS
#     rounds.
#   * Cost part: the engines are bench/gateway's mock (answers at once).
#     Scenarios, OpenAI /v1/chat/completions:
#       small_fixed   84-byte request, RATE req/s over 50 connections
#       agent_fixed   ~31 KB agent request, the same rate
#       small_max     small request, as fast as answers come, 32 connections
#       agent_max     the agent request, the same way
#       stream        a streamed answer of TOKENS events GAP_US apart, 100
#                     connections, one stream after another (every piece of
#                     the answer passes through the picker)
#     each RUN_SECONDS after WARMUP seconds. For each run: the load
#     generator's line (bench/gateway/src/bin/load.rs, open loop), the CPU
#     time of the picker and of Envoy per answer, the picker's resident
#     memory before the first scenario and after the last.
#   * Routing part: the engines are bench/gateway's kvengine (SLOTS slots, a
#     prompt cache of CACHE prompts, PREFILL_US_PER_KB to read each KiB it
#     does not hold, requests beyond its slots wait in it); AGENTS agents
#     (bench/gateway/src/bin/agents.rs, OpenAI format) hold conversations of
#     TURNS turns over a shared system prompt, as bench/gateway-routing.sh
#     has them. Engines and picker start fresh for every run. Measured: time
#     to the first piece of the answer, and the share of the prompt bytes an
#     engine already held.
#   * Engines, the Kubernetes API and etcd on ENGINE_CPU, Envoy on
#     ENVOY_CPU, the picker (both of them, for giong2) on PICKER_CPU, the
#     load on LOAD_CPUS.
#
# raw.txt holds one line of key=value per run; summary.md the medians.
# Results: bench/results/gateway/<date>-epp, and <date>-epp-short-system
# for the routing part with SYSTEM_KB=2 (a system prompt shorter than the
# 16,384 characters the extension's prefix scorer reads by default).
# Requires: cargo, python3, taskset, openssl, curl. PARTS (default "cost
# routing") names the parts to run and ONLY, when set, the targets; KEEP=1
# leaves the logs of the last run of each program in OUT/log. Ports from
# PORT (default 18400) to PORT+40.
set -euo pipefail
cd "$(dirname "$0")"

DIR="$(realpath "${1:?usage: bench/gateway-epp.sh DIR (of scripts/epp-envoy/fetch.sh)}")"
for program in envoy kube-apiserver kubectl etcd; do
  [ -x "$DIR/$program" ] || { echo "no $program in $DIR: run scripts/epp-envoy/fetch.sh $DIR" >&2; exit 2; }
done
OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-epp}
PARTS=${PARTS:-cost routing}
ROUNDS=${ROUNDS:-3}
RUN_SECONDS=${RUN_SECONDS:-10}
WARMUP=${WARMUP:-3}
RATE=${RATE:-1000}
TOKENS=${TOKENS:-50}
GAP_US=${GAP_US:-20000}
ROUTING_SECONDS=${ROUTING_SECONDS:-30}
ROUTING_WARMUP=${ROUTING_WARMUP:-5}
SLOTS=${SLOTS:-4}
CACHE=${CACHE:-16}
PREFILL_US_PER_KB=${PREFILL_US_PER_KB:-2500}
ROUTING_TOKENS=${ROUTING_TOKENS:-20}
ROUTING_GAP_US=${ROUTING_GAP_US:-5000}
AGENTS=${AGENTS:-18}
TURNS=${TURNS:-8}
SYSTEM_KB=${SYSTEM_KB:-24}
TURN_KB=${TURN_KB:-4}
THINK_MS=${THINK_MS:-200}
ENGINE_CPU=${ENGINE_CPU:-0}
ENVOY_CPU=${ENVOY_CPU:-1}
PICKER_CPU=${PICKER_CPU:-2}
LOAD_CPUS=${LOAD_CPUS:-3}
PORT=${PORT:-18400}
REFERENCE=${REFERENCE:-}
GATEWAY=${GATEWAY:-}
ONLY=${ONLY:-}
KEEP=${KEEP:-0}
mkdir -p "$OUT"
OUT="$(realpath "$OUT")"
RAW="$OUT/raw.txt"
: >"$RAW"

if [ -z "$GATEWAY" ]; then
  (cd .. && cargo build --release --quiet -p giong-gateway --bin giong-gateway)
  GATEWAY=../target/release/giong-gateway
fi
GATEWAY="$(realpath "$GATEWAY")"
[ -z "$REFERENCE" ] || REFERENCE="$(realpath "$REFERENCE")"
(cd gateway && cargo build --release --quiet)
BIN="$PWD/gateway/target/release"
HERE="$PWD/../scripts/epp-envoy"

front=$PORT plain=$((PORT + 4)) admin=$((PORT + 9)) pod_port=$((PORT + 11)) picker=$((PORT + 20))
api=$((PORT + 30)) etcd=$((PORT + 31)) etcd_peer=$((PORT + 32)) proxy=$((PORT + 33))
pods=(127.0.0.1 127.0.0.2 127.0.0.3)
WORK="$(mktemp -d)"
mkdir -p "$WORK/log" "$WORK/pki"
CLUSTER=() # the Kubernetes API, for the whole run
PIDS=()    # engines, picker and Envoy of one run

stop() {
  [ ${#PIDS[@]} -eq 0 ] || kill "${PIDS[@]}" 2>/dev/null || true
  for p in "${PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
  PIDS=()
}
finish() {
  stop
  # The API server before etcd, and until it is gone: it takes a minute to
  # end once etcd is away.
  if [ ${#CLUSTER[@]} -gt 0 ]; then
    kill "${CLUSTER[0]}" 2>/dev/null || true
    for _ in $(seq 100); do
      [ -e "/proc/${CLUSTER[0]}" ] || break
      sleep 0.1
    done
    kill -9 "${CLUSTER[0]}" 2>/dev/null || true
    kill "${CLUSTER[@]:1}" 2>/dev/null || true
  fi
  wait 2>/dev/null || true
  [ "$KEEP" != 1 ] || { rm -rf "$OUT/log" && cp -r "$WORK/log" "$OUT/log"; }
  rm -rf "${WORK:?}"
}
trap finish EXIT
trap 'exit 1' INT TERM

fail() {
  echo "FAILED: $1" >&2
  for log in "$WORK"/log/*.log; do
    echo "--- $(basename "$log")" >&2
    tail -n 20 "$log" >&2
  done
  exit 1
}
kubectl() { "$DIR/kubectl" --kubeconfig "$WORK/kubeconfig" "$@"; }
ticks() { awk '{ sub(/.*\) /, ""); print $12 + $13 }' "/proc/$1/stat"; }
status_kb() { awk -v k="$2:" '$1 == k {print $2}' "/proc/$1/status"; }
HZ=$(getconf CLK_TCK)

# The cluster: a certificate authority, the API server's certificate, an
# administrator's token; etcd; the API server; the pool and its pods.
(
  cd "$WORK/pki"
  openssl genrsa -out ca.key 2048
  openssl req -x509 -new -key ca.key -subj "/CN=kubernetes" -days 2 -out ca.crt \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
  openssl genrsa -out apiserver.key 2048
  openssl req -new -key apiserver.key -subj "/CN=kube-apiserver" -out apiserver.csr
  printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' >ext.cnf
  openssl x509 -req -in apiserver.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 \
    -extfile ext.cnf -out apiserver.crt
  openssl genrsa -out sa.key 2048
  openssl rsa -in sa.key -pubout -out sa.pub
  echo "$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n'),admin,admin,system:masters" >tokens.csv
) >"$WORK/log/openssl.log" 2>&1 || fail "openssl could not make the cluster's certificates"
cat >"$WORK/kubeconfig" <<EOF
apiVersion: v1
kind: Config
clusters: [{name: c, cluster: {server: "https://127.0.0.1:$api", certificate-authority: "$WORK/pki/ca.crt"}}]
users: [{name: admin, user: {token: "$(cut -d, -f1 "$WORK/pki/tokens.csv")"}}]
contexts: [{name: c, context: {cluster: c, user: admin}}]
current-context: c
EOF
taskset -c "$ENGINE_CPU" "$DIR/kube-apiserver" --etcd-servers "http://127.0.0.1:$etcd" \
  --secure-port "$api" --bind-address 127.0.0.1 --advertise-address 192.0.2.1 \
  --tls-cert-file "$WORK/pki/apiserver.crt" --tls-private-key-file "$WORK/pki/apiserver.key" \
  --service-account-issuer https://kubernetes.default.svc \
  --service-account-key-file "$WORK/pki/sa.pub" --service-account-signing-key-file "$WORK/pki/sa.key" \
  --token-auth-file "$WORK/pki/tokens.csv" --authorization-mode RBAC \
  --service-cluster-ip-range 10.96.0.0/24 --disable-admission-plugins ServiceAccount \
  >"$WORK/log/apiserver.log" 2>&1 </dev/null &
CLUSTER+=($!)
taskset -c "$ENGINE_CPU" "$DIR/etcd" --data-dir "$WORK/etcd" \
  --listen-client-urls "http://127.0.0.1:$etcd" --advertise-client-urls "http://127.0.0.1:$etcd" \
  --listen-peer-urls "http://127.0.0.1:$etcd_peer" --initial-advertise-peer-urls "http://127.0.0.1:$etcd_peer" \
  --initial-cluster "default=http://127.0.0.1:$etcd_peer" >"$WORK/log/etcd.log" 2>&1 </dev/null &
CLUSTER+=($!)
for _ in $(seq 200); do
  kubectl get --raw /readyz >/dev/null 2>&1 && break
  sleep 0.3
done
kubectl get --raw /readyz >/dev/null 2>&1 || fail "the API server did not come up"
kubectl apply -f "$DIR/inferencepools.yaml" >/dev/null
[ ! -f "$DIR/inferenceobjectives.yaml" ] || kubectl apply -f "$DIR/inferenceobjectives.yaml" >/dev/null
kubectl create namespace models >/dev/null
for _ in $(seq 100); do
  kubectl -n models get inferencepools >/dev/null 2>&1 && break
  sleep 0.1
done
kubectl apply -f - >/dev/null <<EOF || fail "the pool could not be made"
apiVersion: inference.networking.k8s.io/v1
kind: InferencePool
metadata: {name: qwen, namespace: models}
spec:
  selector:
    matchLabels: {app: qwen}
  targetPorts:
    - number: $pod_port
  endpointPickerRef:
    name: picker
    port: {number: 9002}
EOF
for i in 0 1 2; do
  kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata: {name: qwen-$i, namespace: models, labels: {app: qwen}}
spec:
  containers: [{name: engine, image: "example.invalid/engine:1"}]
EOF
  kubectl -n models patch pod "qwen-$i" --subresource=status --type=merge -p \
    "{\"status\":{\"phase\":\"Running\",\"podIP\":\"${pods[$i]}\",\"podIPs\":[{\"ip\":\"${pods[$i]}\"}],\"conditions\":[{\"type\":\"Ready\",\"status\":\"True\"}]}}" >/dev/null
done
taskset -c "$ENGINE_CPU" "$DIR/kubectl" --kubeconfig "$WORK/kubeconfig" proxy --port "$proxy" \
  >"$WORK/log/proxy.log" 2>&1 </dev/null &
CLUSTER+=($!)
cat >"$WORK/plugins.yaml" <<EOF
apiVersion: inference.networking.x-k8s.io/v1alpha1
kind: EndpointPickerConfig
plugins:
- type: queue-scorer
- type: kv-cache-utilization-scorer
- type: prefix-cache-scorer
schedulingProfiles:
- name: default
  plugins:
  - pluginRef: queue-scorer
  - pluginRef: kv-cache-utilization-scorer
  - pluginRef: prefix-cache-scorer
EOF

python3 - "$WORK" <<'EOF'
import json, sys
out = sys.argv[1]
def write(name, body):
    with open(f"{out}/{name}.json", "w") as f:
        f.write(json.dumps(body, separators=(",", ":")))
small = {"model": "m", "messages": [{"role": "user", "content": "Say hello."}], "max_tokens": 64}
tools = [{"type": "function", "function": {
    "name": f"tool_{i}",
    "description": "Does a thing with a path and returns its output. " * 4,
    "parameters": {"type": "object", "properties": {"path": {"type": "string"},
                   "limit": {"type": "integer"}}, "required": ["path"]}}} for i in range(20)]
messages = [{"role": "system", "content": "You are a coding agent. Follow the repository rules. " * 300}]
for i in range(6):
    messages.append({"role": "user", "content": f"Step {i}: read src/lib.rs and fix the \"error\" path.\n" * 10})
    messages.append({"role": "assistant", "content": "Looking at it now. " * 40})
write("small", small)
write("agent", {"model": "m", "messages": messages, "tools": tools, "max_tokens": 1024})
write("small_stream", dict(small, stream=True))
EOF

# start_target TARGET: the picker (or pickers) and Envoy; sets PICKER_PIDS,
# ENVOY_PID and FRONT, and waits until a request gets an answer.
start_target() {
  local target=$1 ports="$picker"
  PICKER_PIDS=()
  case $target in
    giong | giong2)
      [ "$target" = giong ] || ports="$picker,$((picker + 5))"
      for p in ${ports//,/ }; do
        taskset -c "$PICKER_CPU" "$GATEWAY" epp --pool-name qwen --pool-namespace models \
          --kube-api "http://127.0.0.1:$proxy" --grpc-port "$p" --grpc-health-port $((p + 1)) \
          >"$WORK/log/picker-$p.log" 2>&1 </dev/null &
        PIDS+=($!)
        PICKER_PIDS+=($!)
      done
      ;;
    reference)
      KUBECONFIG="$WORK/kubeconfig" taskset -c "$PICKER_CPU" "$REFERENCE" --pool-name qwen --pool-namespace models \
        --grpc-port "$picker" --grpc-health-port $((picker + 1)) --metrics-port $((picker + 2)) \
        --config-file "$WORK/plugins.yaml" --zap-encoder json >"$WORK/log/picker-$picker.log" 2>&1 </dev/null &
      PIDS+=($!)
      PICKER_PIDS+=($!)
      ;;
  esac
  python3 "$HERE/envoy.py" "$front" "$pod_port" 1 "$ports" "$(IFS=,; echo "${pods[*]}")" >"$WORK/envoy.json"
  taskset -c "$ENVOY_CPU" "$DIR/envoy" -c "$WORK/envoy.json" --log-level warn --concurrency 1 --base-id "$PORT" \
    >"$WORK/log/envoy.log" 2>&1 </dev/null &
  PIDS+=($!)
  ENVOY_PID=$!
  FRONT=$front
  [ "$target" != none ] || FRONT=$plain
  # Ready once several requests in a row get an answer (with two pickers,
  # both have been asked).
  local good=0
  for _ in $(seq 600); do
    if curl -fs -o /dev/null -H 'content-type: application/json' --data-binary "@$WORK/small.json" \
      "http://127.0.0.1:$FRONT/v1/chat/completions"; then
      good=$((good + 1))
      [ $good -lt 6 ] || return 0
    else
      good=0
      sleep 0.1
    fi
  done
  fail "$target did not get ready"
}

picker_ticks() {
  local sum=0 p
  for p in "${PICKER_PIDS[@]}"; do sum=$((sum + $(ticks "$p"))); done
  echo "$sum"
}
picker_kb() {
  local sum=0 p
  for p in "${PICKER_PIDS[@]}"; do sum=$((sum + $(status_kb "$p" "$1"))); done
  echo "$sum"
}

cost() {
  local round=$1 target=$2 i
  for i in 0 1 2; do
    MOCK_ADDR="${pods[$i]}" taskset -c "$ENGINE_CPU" "$BIN/mock" "$pod_port" 1 "$TOKENS" "$GAP_US" >/dev/null 2>&1 &
    PIDS+=($!)
  done
  start_target "$target"
  local idle_kb=0
  [ "$target" = none ] || { sleep 2; idle_kb=$(picker_kb VmRSS); }
  local scenario
  for scenario in "small_fixed small $RATE 50" "agent_fixed agent $RATE 50" "small_max small 0 32" \
    "agent_max agent 0 32" "stream small_stream 0 100"; do
    # shellcheck disable=SC2086
    set -- $scenario
    local name=$1 body=$2 rate=$3 conns=$4 log="$WORK/load.out"
    taskset -c "$LOAD_CPUS" "$BIN/load" "127.0.0.1:$FRONT" /v1/chat/completions "$WORK/$body.json" \
      "$rate" "$conns" "$RUN_SECONDS" "$WARMUP" >"$log" &
    local load=$!
    sleep "$(awk -v w="$WARMUP" 'BEGIN { print w + 0.2 }')"
    local p0=0 e0
    [ "$target" = none ] || p0=$(picker_ticks)
    e0=$(ticks "$ENVOY_PID")
    sleep "$RUN_SECONDS"
    local p1=0 e1
    [ "$target" = none ] || p1=$(picker_ticks)
    e1=$(ticks "$ENVOY_PID")
    wait "$load"
    local line ok picker_cpu=0 envoy_cpu=0
    line=$(tail -n 1 "$log")
    ok=$(sed -n 's/^ok=\([0-9]*\).*/\1/p' <<<"$line")
    if [[ ${ok:-0} -gt 0 ]]; then
      picker_cpu=$(awk -v d=$((p1 - p0)) -v n="$ok" -v hz="$HZ" 'BEGIN { printf "%.1f", d * 1e6 / hz / n }')
      envoy_cpu=$(awk -v d=$((e1 - e0)) -v n="$ok" -v hz="$HZ" 'BEGIN { printf "%.1f", d * 1e6 / hz / n }')
    fi
    echo "part=cost round=$round scenario=$name target=$target $line picker_cpu_us=$picker_cpu envoy_cpu_us=$envoy_cpu" | tee -a "$RAW"
  done
  [ "$target" = none ] ||
    echo "part=memory round=$round target=$target idle_kb=$idle_kb after_kb=$(picker_kb VmRSS) peak_kb=$(picker_kb VmHWM)" | tee -a "$RAW"
  # What Envoy counted of its streams to the picker, kept with the logs.
  curl -s "http://127.0.0.1:$admin/stats?filter=ext_proc%7Ccluster.picker" >"$WORK/log/envoy-stats-$target.txt" || true
  stop
}

routing() {
  local round=$1 target=$2 i
  for i in 0 1 2; do
    MOCK_ADDR="${pods[$i]}" taskset -c "$ENGINE_CPU" "$BIN/kvengine" "$pod_port" "$SLOTS" "$PREFILL_US_PER_KB" \
      "$ROUTING_TOKENS" "$ROUTING_GAP_US" "$CACHE" 1 >/dev/null 2>&1 &
    PIDS+=($!)
  done
  start_target "$target"
  local line
  line=$(taskset -c "$LOAD_CPUS" "$BIN/agents" "127.0.0.1:$FRONT" "$AGENTS" "$TURNS" \
    "$SYSTEM_KB" "$TURN_KB" "$THINK_MS" "$ROUTING_SECONDS" "$ROUTING_WARMUP" 256 openai)
  local prompt=0 cached=0 over=0 share=""
  for i in 0 1 2; do
    local stats
    stats=$(curl -s "http://${pods[$i]}:$pod_port/stats")
    prompt=$((prompt + $(sed 's/.*prompt_bytes=\([0-9]*\).*/\1/' <<<"$stats")))
    cached=$((cached + $(sed 's/.*cached_bytes=\([0-9]*\).*/\1/' <<<"$stats")))
    over=$((over + $(sed 's/.*over=\([0-9]*\).*/\1/' <<<"$stats")))
    share+="${share:+,}$(sed 's/^requests=\([0-9]*\).*/\1/' <<<"$stats")"
  done
  stop
  echo "part=routing round=$round target=$target $line prompt_bytes=$prompt cached_bytes=$cached waited_for_slot=$over per_engine=$share" | tee -a "$RAW"
}

COST_TARGETS=(none giong)
ROUTING_TARGETS=(none giong giong2)
if [ -n "$REFERENCE" ]; then
  COST_TARGETS+=(reference)
  ROUTING_TARGETS+=(reference)
fi
if [ -n "$ONLY" ]; then
  COST_TARGETS=() ROUTING_TARGETS=()
  for target in $ONLY; do
    [ "$target" = giong2 ] || COST_TARGETS+=("$target")
    ROUTING_TARGETS+=("$target")
  done
fi
{
  echo "date=$(date -u +%Y-%m-%dT%H:%MZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(awk -F': ' '/model name/ {print $2; exit}' /proc/cpuinfo)"
  echo "giong=$(git rev-parse --short HEAD) envoy=$("$DIR/envoy" --version | grep -o 'version: [^/]*/[0-9.]*' | cut -d/ -f2)"
  echo "reference=${REFERENCE:+gateway-api-inference-extension v1.0.0 epp}"
  echo "rounds=$ROUNDS run_seconds=$RUN_SECONDS warmup=$WARMUP rate=$RATE tokens=$TOKENS gap_us=$GAP_US"
  echo "routing_seconds=$ROUTING_SECONDS routing_warmup=$ROUTING_WARMUP slots=$SLOTS cache=$CACHE prefill_us_per_kb=$PREFILL_US_PER_KB routing_tokens=$ROUTING_TOKENS routing_gap_us=$ROUTING_GAP_US"
  echo "agents=$AGENTS turns=$TURNS system_kb=$SYSTEM_KB turn_kb=$TURN_KB think_ms=$THINK_MS"
  echo "engine_cpu=$ENGINE_CPU envoy_cpu=$ENVOY_CPU picker_cpu=$PICKER_CPU load_cpus=$LOAD_CPUS"
} >"$OUT/env.txt"

for round in $(seq 1 "$ROUNDS"); do
  for part in $PARTS; do
    case $part in
      cost) n=${#COST_TARGETS[@]}; for k in $(seq 0 $((n - 1))); do cost "$round" "${COST_TARGETS[$(((k + round) % n))]}"; done ;;
      routing) n=${#ROUTING_TARGETS[@]}; for k in $(seq 0 $((n - 1))); do routing "$round" "${ROUTING_TARGETS[$(((k + round) % n))]}"; done ;;
      *) echo "no part $part" >&2; exit 2 ;;
    esac
  done
done

python3 gateway/epp_summary.py "$OUT"
