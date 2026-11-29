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
# giong-durable's `sqlite` feature needs Rust 1.89 (rusqlite 0.41 and later;
# the last release that builds on 1.80 bundles a SQLite with known security
# fixes missing), so that feature is checked with 1.89.
set -euo pipefail
cd "$(dirname "$0")/.."
MSRV=1.80.0
MSRV_QUIC=1.85.0
MSRV_SQLITE=1.89.0

if [ "${1:-}" = versions ]; then
    echo "$MSRV"
    echo "$MSRV_QUIC"
    echo "$MSRV_SQLITE"
    exit 0
fi

echo "== Rust $MSRV: the workspace without giong-quic, giong-http and giong-durable"
cargo +"$MSRV" check --quiet --workspace --all-features --exclude giong-quic --exclude giong-http --exclude giong-durable
echo "== Rust $MSRV: giong-durable without sqlite"
cargo +"$MSRV" check --quiet -p giong-durable --features postgres
echo "== Rust $MSRV: giong-http without http3"
cargo +"$MSRV" check --quiet -p giong-http --features tls,client
echo "== Rust $MSRV_QUIC: giong-quic and giong-http with every feature"
cargo +"$MSRV_QUIC" check --quiet -p giong-quic -p giong-http --all-features
echo "== Rust $MSRV_SQLITE: giong-durable with every feature"
cargo +"$MSRV_SQLITE" check --quiet -p giong-durable --all-features
