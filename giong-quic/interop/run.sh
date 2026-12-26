#!/usr/bin/env bash
# Runs the QUIC interop runner (github.com/quic-interop/quic-interop-runner)
# between giong and other implementations: builds the endpoint
# (giong-http/examples/qns.rs), an image per engine, then the runner on the
# pairs that include giong.
#
#   giong-quic/interop/run.sh <runner> <peers> <tests> <out dir>
#
#   <runner> the runner's files: scripts/interop/quic-interop-runner, the
#            copy this repository keeps (scripts/interop/quic-interop-runner.md).
#            They are copied to a scratch directory first, so the runner's
#            certificates and the giong entries added below stay out of it.
#   <peers>  the runner's names, comma-separated (quinn,quiche,ngtcp2,msquic)
#   <tests>  the runner's test names, comma-separated, or "" for all
#   ENGINES  the giong engines to test, space-separated (default: native quinn)
#
# Needs Docker with IPv6 networks, Python 3 with the runner's packages
# (scripts/interop/runner-requirements.txt) and tshark (the runner's checks
# read the packet traces). The cloud containers giong is developed in have
# Docker but no IPv6, so this runs in the `QUIC interop` workflow.
set -euo pipefail

peers=$2
tests=$3
mkdir -p "$4"
out=$(realpath "$4")
engines=${ENGINES:-native quinn}
runner=$(mktemp -d)
trap 'rm -rf "$runner" 2>/dev/null || true' EXIT
cp -R "$1/." "$runner"

cd "$(dirname "$0")/../.."
# The cfg builds in the settings run_endpoint.sh gives by the environment.
RUSTFLAGS="${RUSTFLAGS:-} --cfg giong_quic_interop" \
    cargo build --release -p giong-http --example qns \
    --features http3,client,giong-quic/unstable-native-quic
cp "${CARGO_TARGET_DIR:-target}/release/examples/qns" giong-quic/interop/qns

names=()
for e in $engines; do
    docker build -q --build-arg ENGINE="$e" -t "giong-$e:latest" giong-quic/interop
    names+=("giong-$e")
done
giong=$(IFS=,; echo "${names[*]}")

python3 - "$runner/implementations_quic.json" "${names[@]}" <<'PY'
import json, sys
path, names = sys.argv[1], sys.argv[2:]
impls = json.load(open(path))
for n in names:
    impls[n] = {"image": f"{n}:latest", "url": "https://github.com/giong-run/giong", "role": "both"}
json.dump(impls, open(path, "w"), indent=2)
PY

cd "$runner"
# -d: the runner keeps docker compose's output to itself without it, and a
# compliance check that fails says only "not compliant". Two passes, giong
# as server against every client, then the peers as servers against giong: the runner's summary step needs every pair of its
# servers and clients to have run (with -i, pairs of two peers are skipped
# and it fails with a KeyError). -n: giong's own failures stay failures
# rather than being marked "unsupported" when every peer fails them too.
run_pass() {
    local name=$1 servers=$2 clients=$3
    local args=(-d -s "$servers" -c "$clients" -n "$giong"
                -j "$out/$name.json" -m -l "$out/logs-$name")
    if [ -n "$tests" ]; then
        args+=(-t "$tests")
    fi
    python3 run.py "${args[@]}" 2>&1 | tee "$out/$name.txt"
}
status=0
run_pass giong-server "$giong" "$giong,$peers" || status=1
run_pass giong-client "$peers" "$giong" || status=1
python3 - "$out" <<'PY'
import json, sys
out = sys.argv[1]
merged = {}
for name in ("giong-server", "giong-client"):
    try:
        merged[name] = json.load(open(f"{out}/{name}.json"))
    except OSError:
        pass
json.dump(merged, open(f"{out}/result.json", "w"), indent=1)
PY
exit $status
