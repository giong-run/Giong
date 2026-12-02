#!/usr/bin/env bash
# The own .proto compiler against protox: same descriptors, time to compile
# a corpus, and time to build giong-grpc-build from clean.
#
#   bench/results/own-proto/run.sh <base checkout> <branch checkout>
#
# The corpus is protobuf v21.12 (src/google/protobuf) and googleapis at
# c6b8e344a369245d44272f3c2e9506ce3940449d (google/api, type, rpc,
# longrunning, cloud/run, pubsub, spanner, firestore, storage, logging, iam).
set -euo pipefail
base=$1 branch=$2
corpus=${CORPUS:-$(mktemp -d)}
if [ ! -d "$corpus/pb" ]; then
    git clone -q --depth 1 --filter=blob:none --sparse --branch v21.12 \
        https://github.com/protocolbuffers/protobuf.git "$corpus/pb"
    git -C "$corpus/pb" sparse-checkout set src/google/protobuf
    git clone -q --filter=blob:none --sparse https://github.com/googleapis/googleapis.git "$corpus/ga"
    git -C "$corpus/ga" checkout -q c6b8e344a369245d44272f3c2e9506ce3940449d
    git -C "$corpus/ga" sparse-checkout set google/api google/type google/rpc google/longrunning \
        google/cloud/run google/pubsub google/spanner google/firestore google/storage google/logging google/iam
fi
echo "== corpus, release (each file compiled on its own by both)"
for i in 1 2 3 4 5; do
    (cd "$branch" && GIONG_PROTO_CORPUS="$corpus/pb/src:$corpus/ga" \
        cargo test -q --release -p giong-grpc-build --lib corpus -- --ignored --nocapture 2>&1 \
        | grep -E "the same|time:")
done
echo "== corpus, debug (as a build script runs)"
for i in 1 2 3; do
    (cd "$branch" && GIONG_PROTO_CORPUS="$corpus/pb/src:$corpus/ga" \
        cargo test -q -p giong-grpc-build --lib corpus -- --ignored --nocapture 2>&1 | grep -E "time:")
done
echo "== clean dev build of giong-grpc-build, -j4"
for t in "$base" "$branch"; do
    for i in 1 2 3; do
        dir=$(mktemp -d)
        s=$(date +%s.%N)
        (cd "$t" && CARGO_TARGET_DIR=$dir cargo build -q -p giong-grpc-build -j4)
        e=$(date +%s.%N)
        rm -rf "$dir"
        echo "$(basename "$t"): $(echo "$e - $s" | bc) s"
    done
done
echo "== dependencies (normal)"
for t in "$base" "$branch"; do
    echo "$(basename "$t"): $(cd "$t" && cargo tree -p giong-grpc-build -e normal --prefix none \
        | sed 's/ (\*)//;s/ (proc-macro)//;s/ (\/.*//' | sort -u | grep -v '^giong-grpc-build' | wc -l)"
    (cd "$t" && cargo tree -p giong-grpc-build -e normal --prefix none \
        | sed 's/ (\*)//;s/ (proc-macro)//;s/ (\/.*//' | sort -u | grep -v '^giong-grpc-build' | tr '\n' ' ')
    echo
done
