#!/usr/bin/env bash
# `giong-gateway epp` behind a real Envoy: the endpoint picker's protocol
# against the proxy that Envoy Gateway, Istio and kgateway are built on,
# not against giong's own gRPC client.
#
#   scripts/epp-envoy.sh ENVOY [GATEWAY]
#
# ENVOY is an Envoy binary, 1.35 or later (the `override_host` load
# balancing policy; scripts/epp-envoy/fetch.sh DIR puts 1.36.2 at
# DIR/envoy); GATEWAY the `giong-gateway` command (by default
# target/release/giong-gateway). For each round it starts a small
# Kubernetes API with one InferencePool (scripts/epp-envoy/kube.py), three
# pods on 127.0.0.1 to 127.0.0.3 (pod.py), the picker, and Envoy set up as
# a gateway of the Gateway API Inference Extension sets it up (envoy.py);
# then scripts/epp-envoy/client.py sends requests through Envoy and checks
# where they went and what arrived. The rounds:
#
#   * the picker in the clear, and over TLS with the certificate it signs
#     itself: the pod picked serves, conversations stay on their pod,
#     bodies up to 5 MB arrive whole, streamed answers stay streamed, a
#     client's own destination header is overwritten, the proxy's subset
#     of endpoints is kept to;
#   * two pickers over TLS behind one proxy: a conversation whose turns the
#     proxy hands to either picker still stays on one pod;
#   * `--max-body 100000 --pod-limit 1 --max-wait 1`: bodies past the limit
#     arrive whole, pods at their limit refuse with 429;
#   * a pool without pods (503, GIONG-E4402) and a pool that is not there
#     (503, GIONG-E4420).
#
# After each round Envoy's own counters must show no failed stream to the
# picker and no message it did not expect. Exits non-zero on the first
# round that fails, with the logs of that round.
#
# PORT (default 18100) is the first of the ports it uses, up to PORT+30.
# Needs python3 and curl.
set -euo pipefail
cd "$(dirname "$0")/.."

envoy="$(realpath "${1:?usage: scripts/epp-envoy.sh ENVOY [GATEWAY]}")"
gateway="$(realpath "${2:-target/release/giong-gateway}")"
[ -x "$envoy" ] || { echo "no Envoy binary at $envoy" >&2; exit 2; }
[ -x "$gateway" ] || { echo "no giong-gateway binary at $gateway" >&2; exit 2; }

port="${PORT:-18100}"
front=$port admin=$((port + 9)) api=$((port + 10)) pod_port=$((port + 11))
picker=$((port + 20)) picker2=$((port + 22))
pods=127.0.0.1,127.0.0.2,127.0.0.3
here=scripts/epp-envoy
logs="$(mktemp -d)"
pids=()

stop() {
    [ ${#pids[@]} -eq 0 ] || kill "${pids[@]}" 2> /dev/null || true
    wait 2> /dev/null || true
    pids=()
}
trap 'stop; rm -rf "${logs:?}"' EXIT

start() {
    local name="$1"
    shift
    "$@" > "$logs/$name.log" 2>&1 < /dev/null &
    pids+=($!)
}

fail() {
    echo "FAILED: $1" >&2
    for log in "$logs"/*.log; do
        echo "--- $(basename "$log")" >&2
        tail -n 30 "$log" >&2
    done
    exit 1
}

# One round: round NAME TLS PICKERS KUBE_ARGS PICKER_ARGS -- CHECK...
round() {
    local name="$1" tls="$2" pickers="$3" kube_args="$4" picker_args="$5"
    shift 6
    echo "== $name"
    rm -f "${logs:?}"/*.log
    local secure=false ports=$picker
    [ "$tls" = 1 ] && secure=true
    # shellcheck disable=SC2086
    POD_PORT=$pod_port start kube python3 "$here/kube.py" "$api" $kube_args
    for ip in ${pods//,/ }; do
        start "pod-$ip" python3 "$here/pod.py" "$ip" "$pod_port"
    done
    for n in $(seq 50); do
        curl -fs -o /dev/null "http://127.0.0.1:$api/api/v1/namespaces/models/pods" && break
        [ "$n" -lt 50 ] || fail "the Kubernetes API did not start"
        sleep 0.1
    done
    # shellcheck disable=SC2086
    start picker "$gateway" epp --pool-name qwen --pool-namespace models \
        --kube-api "http://127.0.0.1:$api" --grpc-port "$picker" \
        --grpc-health-port $((picker + 1)) --secure-serving $secure $picker_args
    if [ "$pickers" = 2 ]; then
        ports=$picker,$picker2
        # shellcheck disable=SC2086
        start picker2 "$gateway" epp --pool-name qwen --pool-namespace models \
            --kube-api "http://127.0.0.1:$api" --grpc-port "$picker2" \
            --grpc-health-port $((picker2 + 1)) --secure-serving $secure $picker_args
    fi
    python3 "$here/envoy.py" "$front" "$pod_port" "$tls" "$ports" "$pods" > "$logs/envoy.json"
    start envoy "$envoy" -c "$logs/envoy.json" --log-level warn --concurrency 2 --base-id "$port"
    # Up when Envoy answers at all: 200 from a pod, or the picker's refusal
    # once the picker has had a second to read its pool.
    local code=000
    for n in $(seq 100); do
        code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$front/v1/models" || true)"
        case "$code" in 200 | 429) break ;; esac
        if [ "$code" = 503 ] && [ "$n" -ge 20 ]; then break; fi
        [ "$n" -lt 100 ] || fail "$name: Envoy did not serve (last status $code)"
        sleep 0.1
    done
    python3 "$here/client.py" "$front" "$pod_port" "$@" || fail "$name"
    local stats
    stats="$(curl -fs "http://127.0.0.1:$admin/stats?filter=ext_proc")"
    for counter in streams_failed spurious_msgs_received message_timeouts rejected_header_mutations; do
        echo "$stats" | grep -q "ext_proc.$counter: 0$" || fail "$name: Envoy counted ext_proc.$counter"
    done
    echo "$stats" | grep "ext_proc.streams_started" | sed 's/^.*ext_proc\./      Envoy: /'
    stop
}

all="picked affinity bodies stream get spoof parallel subset"
# shellcheck disable=SC2086
round "the picker in the clear" 0 1 "$pods" "" -- $all
# shellcheck disable=SC2086
round "the picker over TLS, with its own certificate" 1 1 "$pods" "" -- $all
round "two pickers behind one proxy" 1 2 "$pods" "" -- picked affinity stream parallel
round "a body limit and a pod limit" 0 1 "$pods" "--max-body 100000 --pod-limit 1 --max-wait 1" -- \
    picked bodies limit
round "a pool without pods" 0 1 "" "" -- refused=503,GIONG-E4402
round "a pool that is not there" 0 1 "$pods --no-pool" "" -- refused=503,GIONG-E4420
echo "all rounds passed"
