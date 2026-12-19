#!/usr/bin/env bash
# `giong-gateway epp` against a real Kubernetes API: kube-apiserver and
# etcd without nodes, the InferencePool CRD of the Gateway API Inference
# Extension, and the picker as a pod sees the world (the API server of
# KUBERNETES_SERVICE_HOST, a service account's token and the cluster's
# certificate authority under /var/run/secrets, a Role with the four verbs
# the picker asks for and no more). Requests go through a real Envoy, as in
# scripts/epp-envoy.sh, so what is checked is where they arrive.
#
#   scripts/epp-envoy/fetch.sh DIR            # once: the binaries, by hash
#   sudo scripts/epp-kube.sh DIR [GATEWAY]
#
# GATEWAY is the `giong-gateway` command (by default
# target/release/giong-gateway). Pods are objects whose status the script
# writes itself, since no kubelet does; their addresses are 127.0.0.1 to
# 127.0.0.3, where scripts/epp-envoy/pod.py answers. Then
# scripts/epp-envoy/cluster.py changes the cluster and checks what the
# picker makes of it:
#
#   * a pod that stops being ready, leaves the selector, is being deleted
#     or has no address yet gets no request;
#   * a pool whose selector changes, that is deleted and made anew;
#   * a role binding taken away and given back;
#   * the API server stopped and started, and stopped where it stands
#     (SIGSTOP) so that its connections go silent: the picker keeps the
#     pods it read last, and follows again afterwards;
#   * a service account made anew, whose old token the API refuses, and a
#     new token written to the picker's file;
#   * etcd compacted past the version the picker watches from (410).
#
# Needs root for the picker's mount namespace (unshare -m), and openssl,
# python3 and curl. PORT (default 18300) is the first of the ports it uses,
# up to PORT+40. Takes about five minutes.
set -euo pipefail
cd "$(dirname "$0")/.."

bin="$(realpath "${1:?usage: scripts/epp-kube.sh DIR [GATEWAY]}")"
gateway="$(realpath "${2:-target/release/giong-gateway}")"
for program in envoy kube-apiserver kubectl etcd etcdctl; do
    [ -x "$bin/$program" ] || { echo "no $program in $bin: run scripts/epp-envoy/fetch.sh $bin" >&2; exit 2; }
done
[ -x "$gateway" ] || { echo "no giong-gateway binary at $gateway" >&2; exit 2; }
unshare -m true 2> /dev/null || { echo "needs root: the picker runs in a mount namespace of its own" >&2; exit 2; }

port="${PORT:-18300}"
front=$port pod_port=$((port + 11)) picker=$((port + 20))
api=$((port + 30)) etcd=$((port + 31)) etcd_peer=$((port + 32))
pods=127.0.0.1,127.0.0.2,127.0.0.3
here=scripts/epp-envoy
state="$(mktemp -d)"
pids=()

stop() {
    # The API server first, and until it is gone: it takes a minute to end
    # once etcd is away, and holds its port for as long. It is not this
    # shell's child (cluster.py starts it again), so its pid is in a file.
    if [ -f "$state/api.pid" ]; then
        local api_pid
        api_pid="$(cat "$state/api.pid")"
        kill "$api_pid" 2> /dev/null || true
        for _ in $(seq 100); do
            [ -e "/proc/$api_pid" ] || break
            sleep 0.1
        done
        kill -9 "$api_pid" 2> /dev/null || true
    fi
    [ ${#pids[@]} -eq 0 ] || kill "${pids[@]}" 2> /dev/null || true
    wait 2> /dev/null || true
}
trap 'stop; rm -rf "${state:?}"' EXIT

start() {
    local name="$1"
    shift
    "$@" > "$state/log/$name.log" 2>&1 < /dev/null &
    pids+=($!)
}

fail() {
    echo "FAILED: $1" >&2
    for log in "$state"/log/*.log; do
        echo "--- $(basename "$log")" >&2
        tail -n 30 "$log" >&2
    done
    exit 1
}

mkdir -p "$state/log" "$state/pki" "$state/account"
kubectl() {
    "$bin/kubectl" --kubeconfig "$state/kubeconfig" "$@"
}

# A certificate authority and the API server's certificate, as a cluster
# has them; the key service account tokens are signed with.
(
    cd "$state/pki"
    openssl genrsa -out ca.key 2048
    openssl req -x509 -new -key ca.key -subj "/CN=kubernetes" -days 2 -out ca.crt \
        -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
    openssl genrsa -out apiserver.key 2048
    openssl req -new -key apiserver.key -subj "/CN=kube-apiserver" -out apiserver.csr
    printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' > ext.cnf
    openssl x509 -req -in apiserver.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 \
        -extfile ext.cnf -out apiserver.crt
    openssl genrsa -out sa.key 2048
    openssl rsa -in sa.key -pubout -out sa.pub
    echo "$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n'),admin,admin,system:masters" > tokens.csv
) > "$state/log/openssl.log" 2>&1 || fail "openssl could not make the cluster's certificates"
cat > "$state/kubeconfig" << EOF
apiVersion: v1
kind: Config
clusters: [{name: c, cluster: {server: "https://127.0.0.1:$api", certificate-authority: "$state/pki/ca.crt"}}]
users: [{name: admin, user: {token: "$(cut -d, -f1 "$state/pki/tokens.csv")"}}]
contexts: [{name: c, context: {cluster: c, user: admin}}]
current-context: c
EOF

start etcd "$bin/etcd" --data-dir "$state/etcd" \
    --listen-client-urls "http://127.0.0.1:$etcd" --advertise-client-urls "http://127.0.0.1:$etcd" \
    --listen-peer-urls "http://127.0.0.1:$etcd_peer" --initial-advertise-peer-urls "http://127.0.0.1:$etcd_peer" \
    --initial-cluster "default=http://127.0.0.1:$etcd_peer"

# The API server, in a script of its own: cluster.py stops it and starts it
# again. The address it advertises is only written into an object nothing
# here reads; it may not be a loopback address.
cat > "$state/api.sh" << EOF
#!/usr/bin/env bash
"$bin/kube-apiserver" --etcd-servers "http://127.0.0.1:$etcd" \\
    --secure-port $api --bind-address 127.0.0.1 --advertise-address 192.0.2.1 \\
    --tls-cert-file "$state/pki/apiserver.crt" --tls-private-key-file "$state/pki/apiserver.key" \\
    --service-account-issuer https://kubernetes.default.svc \\
    --service-account-key-file "$state/pki/sa.pub" --service-account-signing-key-file "$state/pki/sa.key" \\
    --token-auth-file "$state/pki/tokens.csv" --authorization-mode RBAC \\
    --service-cluster-ip-range 10.96.0.0/24 --disable-admission-plugins ServiceAccount \\
    >> "$state/log/apiserver.log" 2>&1 < /dev/null &
echo \$! > "$state/api.pid"
for _ in \$(seq 200); do
    "$bin/kubectl" --kubeconfig "$state/kubeconfig" get --raw /readyz > /dev/null 2>&1 && exit 0
    sleep 0.3
done
echo "the API server did not come up" >&2
exit 1
EOF
chmod +x "$state/api.sh"
"$state/api.sh" || fail "the API server did not come up"

kubectl apply -f "$bin/inferencepools.yaml" > /dev/null
kubectl create namespace models > /dev/null
for _ in $(seq 100); do
    kubectl -n models get inferencepools > /dev/null 2>&1 && break
    sleep 0.1
done
sed "s/POD_PORT/$pod_port/" "$here/cluster.yaml" | kubectl apply -f - > /dev/null ||
    fail "the pool and the picker's account could not be made"
kubectl -n models create token giong-picker --duration 1h > "$state/account/token"
cp "$state/pki/ca.crt" "$state/account/ca.crt"
printf models > "$state/account/namespace"

for ip in ${pods//,/ }; do
    start "pod-$ip" python3 "$here/pod.py" "$ip" "$pod_port"
done

# The picker, with what a pod has: the service account where every pod
# finds it (over a /var/run of its own, so nothing of the machine changes),
# the API server in its environment, and its own namespace as the pool's.
start picker unshare -m sh -c "
    mount -t tmpfs tmpfs /var/run &&
    mkdir -p /var/run/secrets/kubernetes.io/serviceaccount &&
    mount --bind '$state/account' /var/run/secrets/kubernetes.io/serviceaccount &&
    KUBERNETES_SERVICE_HOST=127.0.0.1 KUBERNETES_SERVICE_PORT=$api exec '$gateway' epp \
        --pool-name qwen --grpc-port $picker --grpc-health-port $((picker + 1))"
python3 "$here/envoy.py" "$front" "$pod_port" 1 "$picker" "$pods" > "$state/envoy.json"
start envoy "$bin/envoy" -c "$state/envoy.json" --log-level warn --concurrency 2 --base-id "$port"

EPP_FRONT=$front EPP_POD_PORT=$pod_port EPP_KUBECTL="$bin/kubectl" KUBECONFIG="$state/kubeconfig" \
    EPP_ETCDCTL="$bin/etcdctl" EPP_ETCD="http://127.0.0.1:$etcd" EPP_STATE="$state" \
    python3 "$here/cluster.py" "${@:3}" || fail "the picker and the cluster disagree"
stats="$(curl -fs "http://127.0.0.1:$((port + 9))/stats?filter=ext_proc")"
for counter in streams_failed spurious_msgs_received message_timeouts rejected_header_mutations; do
    echo "$stats" | grep -q "ext_proc.$counter: 0$" || fail "Envoy counted ext_proc.$counter"
done
echo "$stats" | grep "ext_proc.streams_started" | sed 's/^.*ext_proc\./      Envoy: /'
echo "all passed"
