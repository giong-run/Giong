#!/usr/bin/env bash
# The server before and after, under wrk: run.sh <checkout before> <build directory>.
# The server has CPU 1 and wrk CPU 2; each round takes the builds in another order.
# `control` is a second run of the build before: what it and `before` differ by is noise.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
old="$1" out="$2"
name=bench/results/web-jwt-remembered
mkdir -p "$out/tokens"
rm -rf "${old:?}/$name" && mkdir -p "$old/$name" && cp -r "$here"/{Cargo.toml,Cargo.lock,src} "$old/$name/"
(cd "$here" && CARGO_TARGET_DIR="$out/after" cargo build --release --bin server --bin tokens)
(cd "$old/$name" && CARGO_TARGET_DIR="$out/before" cargo build --release --bin server)
"$out/after/release/tokens" "$out/tokens"

export DIR="$out/tokens" ALG TOKENS
load() { taskset -c 2 wrk -t1 -c32 "$@" --latency -s "$here/tokens.lua" http://127.0.0.1:3055; }
echo "alg,tokens,round,build,requests_per_s,p99,rss_kb"
orders=("before after control" "after control before" "control before after")
for round in 0 1 2; do
    for ALG in ES256 RS256 EdDSA HS256; do
        for TOKENS in 1 1000 20000; do
            for build in ${orders[$round]}; do
                bin="$out/${build/control/before}/release/server"
                # The kernel lets go of the last server's port a moment after it ended.
                for _ in 1 2 3 4 5 6; do
                    taskset -c 1 "$bin" 2>/dev/null &
                    pid=$!
                    sleep 0.4
                    kill -0 "$pid" 2>/dev/null && break
                    sleep 0.5
                done
                load -d1s >/dev/null
                got=$(load -d2s)
                if grep -q "Non-2xx" <<<"$got"; then
                    echo "refused requests: $got" >&2
                    exit 1
                fi
                echo "$ALG,$TOKENS,$round,$build,$(awk '/Requests\/sec/{print $2}' <<<"$got"),$(awk '$1=="99%"{print $2}' <<<"$got"),$(awk '/VmRSS/{print $2}' "/proc/$pid/status")"
                kill "$pid"
                wait "$pid" 2>/dev/null || true
                sleep 0.5
            done
        done
    done
done
