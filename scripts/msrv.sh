#!/usr/bin/env bash
# The minimum supported Rust versions, checked the same way by CI (job `msrv` in
# .github/workflows/ci.yml) and by scripts/preflight.sh: change them here only.
#
#   scripts/msrv.sh            run the checks (needs both toolchains installed)
#   scripts/msrv.sh versions   print the toolchains it needs, one per line
#
# Libraries only: the tests generate certificates with rcgen, whose dependencies
# need a newer compiler. giong-quic, and giong-http's http3 feature that
# uses it, need Rust 1.85 (quinn-proto's minimum since its 0.11.15 security fix,
# and its rand 0.10 dependency is edition 2024, which cargo 1.80 cannot parse):
# every other crate and feature is checked with 1.80, those two with 1.85.
# The `allocator-api` feature (giong, giong-postgres, giong-mysql) needs Rust
# 1.100, the first with a stable `Allocator` trait: it is left out of the
# 1.80 check and checked with 1.100.
# giong-durable's `sqlite` feature needs Rust 1.89 (rusqlite 0.41 and later;
# the last release that builds on 1.80 bundles a SQLite with known security
# fixes missing), and so does giong-gateway's `jobs` (std's file locks): those
# features are checked with 1.89.
set -euo pipefail
cd "$(dirname "$0")/.."
MSRV=1.80.0
MSRV_QUIC=1.85.0
MSRV_LATER=1.89.0
MSRV_ALLOC=1.100.0
ALLOC_CRATES=(giong giong-postgres giong-mysql)

if [ "${1:-}" = versions ]; then
    echo "$MSRV"
    echo "$MSRV_QUIC"
    echo "$MSRV_LATER"
    echo "$MSRV_ALLOC"
    exit 0
fi

# Every feature of the workspace's packages but `allocator-api` and those of
# the packages named, as `package/feature` (`--all-features` minus those).
features_but_allocator_api() {
    cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
skip = set(sys.argv[1:])
packages = json.load(sys.stdin)["packages"]
print(",".join(p["name"] + "/" + f for p in packages if p["name"] not in skip
               for f in sorted(p["features"]) if f not in ("allocator-api", "default")))
' "$@"
}

echo "== Rust $MSRV: the workspace without giong-quic, giong-http and giong-durable (every feature but allocator-api and giong-gateway's jobs)"
cargo +"$MSRV" check --quiet --workspace --exclude giong-quic --exclude giong-http --exclude giong-durable \
    --features "$(features_but_allocator_api giong-quic giong-http giong-durable giong-gateway)"
echo "== Rust $MSRV: giong-durable without sqlite"
cargo +"$MSRV" check --quiet -p giong-durable --features postgres,http
echo "== Rust $MSRV: giong-http without http3"
cargo +"$MSRV" check --quiet -p giong-http --features tls,client
echo "== Rust $MSRV_QUIC: giong-quic and giong-http with every feature"
cargo +"$MSRV_QUIC" check --quiet -p giong-quic -p giong-http --all-features
echo "== Rust $MSRV_LATER: giong-durable and giong-gateway with every feature"
cargo +"$MSRV_LATER" check --quiet -p giong-durable -p giong-gateway --all-features
echo "== Rust $MSRV_ALLOC: the allocator-api feature"
cargo +"$MSRV_ALLOC" check --quiet "${ALLOC_CRATES[@]/#/-p}" \
    --features "$(IFS=,; echo "${ALLOC_CRATES[*]/%//allocator-api}")"
