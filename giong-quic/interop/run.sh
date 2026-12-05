#!/usr/bin/env bash
# Runs the QUIC interop runner (github.com/quic-interop/quic-interop-runner)
# between giong and other implementations: builds the endpoint
# (giong-http/examples/qns.rs), an image per engine, then the runner on the
# pairs that include giong.
#
#   giong-quic/interop/run.sh <runner checkout> <peers> <tests> <out dir>
#
#   <peers>  the runner's names, comma-separated (quinn,quiche,ngtcp2,msquic)
#   <tests>  the runner's test names, comma-separated, or "" for all
#   ENGINES  the giong engines to test, space-separated (default: native quinn)
#
# Needs Docker with IPv6 networks, Python 3 and tshark (the runner's checks
# read the packet traces). The cloud containers giong is developed in have
# Docker but no IPv6, so this runs in the `QUIC interop` workflow.
set -euo pipefail

runner=$(realpath "$1")
peers=$2
tests=$3
mkdir -p "$4"
out=$(realpath "$4")
engines=${ENGINES:-native quinn}

cd "$(dirname "$0")/../.."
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
# compliance check that fails says only "not compliant".
args=(-d -s "$giong,$peers" -c "$giong,$peers" -i "$giong"
      -j "$out/result.json" -m -l "$out/logs")
if [ -n "$tests" ]; then
    args+=(-t "$tests")
fi
python3 run.py "${args[@]}" 2>&1 | tee "$out/matrix.txt"
