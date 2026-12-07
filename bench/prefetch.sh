#!/usr/bin/env bash
# Many live tasks or connections on one worker: Gióng before and after a
# change (BASE, default origin/main, built from a worktree), and Tokio.
#
#   bench/prefetch.sh [rounds] [out-dir]
#
# `tasks` runs N tasks woken in a random order each round (bench/prefetch);
# `conns` runs an echo server on one worker (core 1) against a client on
# two (cores 2-3) with N connections, and reports the server's requests per
# second and user and system CPU per request. Connections need about 2N
# descriptors in each process: N near the open-file limit is skipped.
# Writes raw.csv (one line per run) and summary.txt (medians).
set -euo pipefail
cd "$(dirname "$0")/.."
ROUNDS=${1:-5}
OUT=${2:-bench/results/prefetch/vm}
BASE=${BASE:-origin/main}
TASKS=${TASKS-"1000 16000 128000 1000000"}
CONNS=${CONNS-"1000 16000"}
SECS=${SECS:-4}
TMP=$(mktemp -d)
trap 'git worktree remove --force "$TMP/base" >/dev/null 2>&1 || true; rm -rf "$TMP"' EXIT

git worktree add --detach "$TMP/base" "$BASE" >/dev/null
cp -r bench/prefetch "$TMP/bench-base"
sed -i "s#path = \"../..\"#path = \"$TMP/base\"#" "$TMP/bench-base/Cargo.toml"
(cd bench/prefetch && cargo build --release --quiet)
(cd "$TMP/bench-base" && CARGO_TARGET_DIR="$TMP/target-base" cargo build --release --quiet)
AFTER=bench/prefetch/target/release/bench-prefetch
BEFORE=$TMP/target-base/release/bench-prefetch
LIMIT=$(ulimit -n)

mkdir -p "$OUT"
echo "bench,build,n,value1,value2,value3" >"$OUT/raw.csv"
conns() { # <binary> <n>
    local ports=$((($2 + 9999) / 10000))
    taskset -c 1 "$1" server "$ports" "$SECS" >"$TMP/server.txt" &
    local server=$!
    sleep 0.5
    taskset -c 2,3 "$1" client "$ports" "$2" >/dev/null 2>&1 &
    local client=$!
    wait "$server"
    kill -9 "$client" 2>/dev/null || true
    wait "$client" 2>/dev/null || true
    sleep 1
    cat "$TMP/server.txt"
}
for round in $(seq "$ROUNDS"); do
    for n in $TASKS; do
        for build in before after tokio; do
            case $build in
                before) line=$(taskset -c 1 "$BEFORE" tasks giong "$n") ;;
                after) line=$(taskset -c 1 "$AFTER" tasks giong "$n") ;;
                tokio) line=$(taskset -c 1 "$AFTER" tasks tokio "$n") ;;
            esac
            # runtime,tasks,rounds,ns_per_poll
            echo "tasks,$build,$n,$(echo "$line" | cut -d, -f4),," >>"$OUT/raw.csv"
        done
    done
    for n in $CONNS; do
        if [ $((n + 100)) -gt "$LIMIT" ]; then continue; fi
        for build in before after; do
            bin=$AFTER
            [ $build = before ] && bin=$BEFORE
            echo "conns,$build,$n,$(conns "$bin" "$n")" >>"$OUT/raw.csv"
        done
    done
    echo "round $round done" >&2
done
python3 - "$OUT/raw.csv" <<'PY' | tee "$OUT/summary.txt"
import csv, sys, statistics
rows = list(csv.DictReader(open(sys.argv[1])))
data = {}
for r in rows:
    data.setdefault((r["bench"], int(r["n"]), r["build"]), []).append(r)
med = lambda rs, k: statistics.median(float(r[k]) for r in rs)
print(f"{len(rows) // max(1, len(data))} rounds, medians")
print("tasks: ns per wake-up and poll")
print(f"{'tasks':>9} {'before':>8} {'after':>8} {'change':>7} {'tokio':>8}")
for n in sorted({k[1] for k in data if k[0] == "tasks"}):
    b, a, t = (med(data[("tasks", n, x)], "value1") for x in ("before", "after", "tokio"))
    print(f"{n:>9} {b:>8.1f} {a:>8.1f} {100 * (a - b) / b:>+6.1f}% {t:>8.1f}")
keys = sorted({k[1] for k in data if k[0] == "conns"})
if keys:
    print("conns: echo server on one worker, per request")
    print(f"{'conns':>9} {'build':>7} {'req/s':>9} {'user ns':>8} {'sys ns':>8}")
    for n in keys:
        for x in ("before", "after"):
            rs = data[("conns", n, x)]
            print(f"{n:>9} {x:>7} {med(rs, 'value1'):>9.0f} {med(rs, 'value2'):>8.0f} {med(rs, 'value3'):>8.0f}")
PY
