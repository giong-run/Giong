#!/usr/bin/env bash
# giong-mcp-server against rmcp, the official Rust library for MCP: one small
# tool (it adds two numbers and answers with a struct) called over HTTP.
#
#   bench/mcp.sh
#
# Method
#   * The two servers of mcp/ declare the same tool and answer with the same
#     result, which is checked first. rmcp runs without sessions and with
#     JSON answers, its fastest way for such a call; release builds with LTO.
#   * Each server has WORKERS threads (1, then 2), pinned to as many CPUs;
#     wrk has the other two, 2 threads and CONNS (64) connections, for SECS
#     (3) seconds, after one second that is not counted.
#   * MCP 2026-07-28 (`new`) and 2025-11-25 without its handshake (`old`).
#   * ROUNDS (4) rounds; the order of the servers turns with each.
#   * cpu_us: CPU time of the server for each call, from /proc/<pid>/stat.
#     It does not depend on how fast wrk can ask, which `calls_s` does.
#   * peak_kB: the most memory the server held (VmHWM).
#
# Requires: 4 CPUs, cargo, curl, taskset, wrk. Results: bench/results/mcp/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/mcp}
ROUNDS=${ROUNDS:-4}
SECS=${SECS:-3}
CONNS=${CONNS:-64}
TARGET=${CARGO_TARGET_DIR:-$PWD/mcp/target}
export CARGO_TARGET_DIR=$TARGET
mkdir -p "$OUT"

echo "building..." >&2
for s in giong rmcp; do (cd "mcp/$s" && cargo build --release -q); done
{
    echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
    echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
    echo "cores: $(nproc)"
    echo "kernel: $(uname -r)"
    echo "rustc: $(cd mcp/giong && rustc --version)"
    for c in rmcp axum tokio; do
        echo "$c: $(grep -A1 "^name = \"$c\"" mcp/rmcp/Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p')"
    done
    echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
} >"$OUT/machine.txt"

pid=
trap 'kill $pid 2>/dev/null || true' EXIT
port=$((20000 + RANDOM % 10000))
start() { # server, workers
    port=$((port + 1))
    taskset -c "0-$(($2 - 1))" "$TARGET/release/mcp-$1" "$port" "$2" &
    pid=$!
    for _ in $(seq 50); do
        curl -s -o /dev/null "http://127.0.0.1:$port/" && return
        sleep 0.1
    done
    echo "$1 does not listen" >&2
    exit 1
}
stop() {
    kill "$pid"
    wait "$pid" 2>/dev/null || true
}
load() { taskset -c 2,3 wrk -t2 -c"$CONNS" -d"$1" --latency -s "mcp/$2.lua" "http://127.0.0.1:$port/mcp"; }
ticks() { awk '{ print $14 + $15 }' "/proc/$pid/stat"; }

# Both give the same answer to both versions.
for s in giong rmcp; do
    start "$s" 1
    for era in new old; do
        headers=()
        while read -r name value; do headers+=(-H "$name: $value"); done \
            < <(sed -n 's/^wrk.headers\["\(.*\)"\] = "\(.*\)"$/\1 \2/p' "mcp/$era.lua")
        body=$(sed -n "s/^wrk.body = '\(.*\)'$/\1/p" "mcp/$era.lua")
        answer=$(curl -s "http://127.0.0.1:$port/mcp" "${headers[@]}" -d "$body")
        case "$answer" in
            *'"structuredContent":{"sum":42}'*) ;;
            *) echo "$s, $era: $answer" >&2 && exit 1 ;;
        esac
    done
    stop
done

printf 'round\tworkers\tmcp\tserver\tcalls_s\tp50\tp99\tcpu_us\tpeak_kB\n' >"$OUT/raw.tsv"
hz=$(getconf CLK_TCK)
for round in $(seq "$ROUNDS"); do
    echo "round $round of $ROUNDS..." >&2
    if [ $((round % 2)) = 1 ]; then order="giong rmcp"; else order="rmcp giong"; fi
    for workers in 1 2; do
        for era in new old; do
            for s in $order; do
                start "$s" "$workers"
                load 1 "$era" >/dev/null
                before=$(ticks)
                out=$(load "$SECS" "$era")
                spent=$(($(ticks) - before))
                if grep -q 'Non-2xx\|Socket errors' <<<"$out"; then
                    echo "$s: $out" >&2
                    exit 1
                fi
                peak=$(awk '/VmHWM/ { print $2 }' "/proc/$pid/status")
                awk -v OFS='\t' -v head="$round	$workers	$era	$s" -v spent="$spent" -v hz="$hz" \
                    -v peak="$peak" '/50%/ { a = $2 } /99%/ { b = $2 } / requests in / { n = $1 }
                    /Requests\/sec/ { r = $2 }
                    END { printf "%s\t%d\t%s\t%s\t%.2f\t%d\n", head, r, a, b, spent / hz * 1e6 / n, peak }' \
                    <<<"$out" >>"$OUT/raw.tsv"
                stop
            done
        done
    done
done

# The median round (the mean of the two in the middle) of each.
sort -t$'\t' -k2,4 "$OUT/raw.tsv" | awk -F'\t' '
    function median(v, n,   i, j, t) {
        for (i = 2; i <= n; i++) for (j = i; j > 1 && v[j - 1] > v[j]; j--) { t = v[j]; v[j] = v[j - 1]; v[j - 1] = t }
        return n % 2 ? v[(n + 1) / 2] : (v[n / 2] + v[n / 2 + 1]) / 2
    }
    function flush() { if (n) printf "%s\t%d\t%.2f\t%d\n", key, median(r, n), median(c, n), median(m, n) }
    BEGIN { print "workers\tmcp\tserver\tcalls_s\tcpu_us\tpeak_kB" }
    $1 == "round" { next }
    { k = $2 "\t" $3 "\t" $4; if (k != key) { flush(); key = k; n = 0 } n++; r[n] = $5; c[n] = $8; m[n] = $9 }
    END { flush() }' >"$OUT/median.tsv"
cat "$OUT/median.tsv"
