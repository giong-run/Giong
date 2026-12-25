#!/usr/bin/env bash
# Memory a server keeps per idle HTTP/3 connection, and its CPU time per request, on one
# core: giong-http on the default QUIC engine and on Gióng's own, and the `h3` crate on quinn
# and Tokio. Each case: a fresh server, N connections (default 1000) with one GET each, then
# silence; the memory is the growth of its anonymous pages (RssAnon) 6 s later. Then a fresh
# server again, and R more requests (default 3000) on each of 32 connections.
#
#   ROUNDS=3 ENGINES="quinn native tokio" bash bench/h3-idle.sh [name=directory-with-the-binaries ...]
#
# prints CSV: round, build, engine, bytes per connection, CPU ns per request. With no
# argument it builds this checkout. The order of the cases turns with every round.
set -euo pipefail
cd "$(dirname "$0")/.."
N=${N:-1000} R=${R:-3000} ROUNDS=${ROUNDS:-3} SERVER_CPU=${SERVER_CPU:-0} CLIENT_CPUS=${CLIENT_CPUS:-1}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=bench \
    -keyout "$tmp/ca.key" -out "$tmp/ca.pem" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=localhost \
    -keyout "$tmp/key.pem" -out "$tmp/leaf.csr" 2>/dev/null
openssl x509 -req -in "$tmp/leaf.csr" -CA "$tmp/ca.pem" -CAkey "$tmp/ca.key" -CAcreateserial \
    -days 2 -extfile <(echo subjectAltName=DNS:localhost) -out "$tmp/cert.pem" 2>/dev/null
export TLS_CERT=$tmp/cert.pem TLS_KEY=$tmp/key.pem TLS_CA=$tmp/ca.pem

if [ $# = 0 ]; then
    cargo build --release --manifest-path bench/h3/Cargo.toml >&2
    set -- "here=$(cargo metadata --format-version 1 --no-deps --manifest-path bench/h3/Cargo.toml |
        python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release"
fi

port_free() { ! grep -q ':0BC4 ' /proc/net/udp; } # 3012
anon() { awk '/^RssAnon/ { print $2 * 1024 }' "/proc/$1/status"; }
# The time its threads have run, in ns.
ran() { cat "/proc/$1/task"/*/schedstat | awk '{ t += $1 } END { printf "%d", t }'; }

# start DIR ENGINE: the server, its process in $server.
start() {
    until port_free; do sleep 0.05; done
    local bin=h3-server-giong
    [ "$2" = tokio ] && bin=h3-server-tokio
    GIONG_QUIC_ENGINE=$2 taskset -c "$SERVER_CPU" "$1/$bin" >&2 &
    server=$!
    while port_free; do sleep 0.05; done
    sleep 0.3
}

# client DIR N R: the client, up to the last answer. It holds the connections until `leave`.
client() {
    coproc CLIENT { N=$2 R=$3 exec taskset -c "$CLIENT_CPUS" "$1/h3-idle"; }
    local said
    read -r said <&"${CLIENT[0]}"
    [ "$said" = open ]
}
leave() {
    local pid=$CLIENT_PID
    kill "$pid" "$server"
    wait "$pid" "$server" 2>/dev/null || true
}

cases=()
for engine in ${ENGINES:-quinn native tokio}; do
    for build in "$@"; do
        # The same program in every build.
        [ "$engine" = tokio ] && [ "$build" != "${!#}" ] && continue
        cases+=("$build $engine")
    done
done

echo "round,build,engine,bytes_per_connection,cpu_ns_per_request"
for ((round = 1; round <= ROUNDS; round++)); do
    for ((i = 0; i < ${#cases[@]}; i++)); do
        read -r build engine <<<"${cases[(i + round - 1) % ${#cases[@]}]}"
        dir=${build#*=}
        start "$dir" "$engine"
        before=$(anon "$server")
        client "$dir" "$N" 0
        sleep "${QUIET:-6}"
        bytes=$((($(anon "$server") - before) / N))
        leave
        start "$dir" "$engine"
        client "$dir" 32 0
        # The same again with requests: the difference is theirs.
        opening=$(ran "$server")
        leave
        start "$dir" "$engine"
        client "$dir" 32 "$R"
        cpu=$((($(ran "$server") - opening) / (32 * R)))
        leave
        echo "$round,${build%%=*},$engine,$bytes,$cpu"
    done
done
