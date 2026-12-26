#!/usr/bin/env bash
# giong-mcp-server against MCP's official conformance suite, for the newest
# version of MCP and the newest one with a handshake.
#
#   scripts/mcp-conformance.sh
#
# Needs Node.js 20 or later, and network access the first time, for the suite
# (giong-mcp-server/conformance/package-lock.json pins it). What the server is
# known not to answer is listed in giong-mcp-server/conformance/<version>.yml;
# the run fails when another scenario fails, and when one of those passes.
set -euo pipefail
cd "$(dirname "$0")/.."

port="${PORT:-10399}"
target="${CARGO_TARGET_DIR:-$PWD/target}"
out="$target/mcp-conformance"
suite="$out/suite"
mkdir -p "$suite"
cp giong-mcp-server/conformance/package.json giong-mcp-server/conformance/package-lock.json "$suite"
npm ci --prefix "$suite" --ignore-scripts --no-audit --no-fund >"$out/npm.log" 2>&1 ||
    { cat "$out/npm.log"; exit 1; }

cargo build -p giong-mcp-server --example conformance
"$target/debug/examples/conformance" "$port" &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT
for _ in $(seq 100); do
    curl -s -o /dev/null "http://127.0.0.1:$port/" && break
    sleep 0.1
done

failed=0
for version in 2026-07-28 2025-11-25; do
    log="$out/$version.log"
    if "$suite/node_modules/.bin/conformance" server \
        --url "http://127.0.0.1:$port/mcp" \
        --requirements "$version" \
        --expected-failures "giong-mcp-server/conformance/$version.yml" >"$log" 2>&1; then
        echo "MCP $version: $(grep '^Total:' "$log")"
    else
        failed=1
        echo "MCP $version: not as expected ($log)"
        sed -n '/=== SUMMARY ===/,$p' "$log"
    fi
done
exit "$failed"
