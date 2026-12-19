#!/usr/bin/env bash
# Does giong-gateway's memory keep growing with the work it has done? One
# gateway worker in front of the mock engine (bench/gateway/src/bin/mock.rs)
# serves streamed answers at a steady rate for an hour, every prompt its own,
# and its resident memory is read once a minute.
#
#   bench/gateway-endurance.sh
#
# Method
#   * mock (1 worker) on MOCK_CPU (default 0) streams TOKENS events GAP_US
#     apart; the gateway (bench/gateway/src/bin/gw.rs: 1 worker, the default
#     policy, routing by prompt prefix, one backend of 4096 slots) on GW_CPU
#     (default 1); the client (bench/gateway/src/bin/streams.rs) on
#     CLIENT_CPUS (default 2-3), open loop at RATE requests a second for
#     RUN_SECONDS (default 3600) after WARMUP seconds.
#   * Every prompt is WORDS words drawn afresh, so the table the gateway
#     keeps of the prompt prefixes each engine has read (two generations of
#     32,768 blocks of 512 bytes) fills and turns over many times: at the
#     defaults some 1.4 million prompts, several blocks each.
#   * A real engine answers a few requests a second, so an hour of it is a
#     few thousand answers (bench/gateway-public.sh's endurance part); the
#     mock makes the gateway do in an hour the work of weeks.
#
# raw.txt holds the client's line for every minute (answers, errors,
# percentiles, the gateway's resident memory and CPU time); memory.txt that
# memory split, once a minute, into anonymous pages (the heap) and pages of
# files (the program and its libraries, read in as code first runs);
# summary.md the memory of each ten minutes. Results:
# bench/results/gateway/<date>-endurance.
# Requires: cargo, python3, taskset.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-endurance}
RATE=${RATE:-400}
SECONDS_RUN=${RUN_SECONDS:-3600}
WARMUP=${WARMUP:-60}
WORDS=${WORDS:-200}
TOKENS=${TOKENS:-16}
GAP_US=${GAP_US:-1000}
CONNS=${CONNS:-256}
MOCK_CPU=${MOCK_CPU:-0}
GW_CPU=${GW_CPU:-1}
CLIENT_CPUS=${CLIENT_CPUS:-2-3}
MOCK_PORT=${MOCK_PORT:-18111}
GW_PORT=${GW_PORT:-18112}
mkdir -p "$OUT"

(cd gateway && cargo build --release --quiet)
BIN=gateway/target/release
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

taskset -c "$MOCK_CPU" "$BIN/mock" "$MOCK_PORT" 1 "$TOKENS" "$GAP_US" >/dev/null 2>&1 &
taskset -c "$GW_CPU" "$BIN/gw" "$GW_PORT" 1 "http://127.0.0.1:$MOCK_PORT" 4096 >/dev/null 2>&1 &
GW_PID=$!
sleep 1

{
  echo "date=$(date -u +%Y-%m-%dT%H:%MZ) kernel=$(uname -r) cpus=$(nproc)"
  echo "cpu=$(awk -F': ' '/model name/ {print $2; exit}' /proc/cpuinfo)"
  echo "giong=$(git rev-parse --short HEAD)"
  echo "rate=$RATE seconds=$SECONDS_RUN warmup=$WARMUP words=$WORDS tokens=$TOKENS gap_us=$GAP_US conns=$CONNS"
  echo "mock_cpu=$MOCK_CPU gw_cpu=$GW_CPU client_cpus=$CLIENT_CPUS"
} >"$OUT/env.txt"

START=$(date +%s)
(while sleep 60; do
  echo "t=$(($(date +%s) - START)) $(awk '/^Rss(Anon|File):/ {printf "%s_kb=%s ", tolower(substr($1, 1, length($1) - 1)), $2}' "/proc/$GW_PID/status")"
done) >"$OUT/memory.txt" 2>/dev/null &

taskset -c "$CLIENT_CPUS" "$BIN/streams" addr="127.0.0.1:$GW_PORT" model=m rate="$RATE" conns="$CONNS" \
  seconds="$SECONDS_RUN" warmup="$WARMUP" words="$WORDS" tokens="$TOKENS" seed=4242 salt=endure \
  bucket=60 pids="$GW_PID" >"$OUT/raw.txt"

python3 - "$OUT" <<'PY'
import statistics, sys
out = sys.argv[1]
rows = [dict(kv.split("=", 1) for kv in line.split() if "=" in kv) for line in open(f"{out}/raw.txt")]
minutes = [r for r in rows if "t" in r and r.get("warmup") == "0"]
env = dict(kv.split("=", 1) for line in open(f"{out}/env.txt") for kv in line.split() if "=" in kv)
with open(f"{out}/summary.md", "w") as s:
    s.write(f"# giong-gateway endurance, {env['date']}\n\n")
    s.write(f"{env['cpus']} CPUs, kernel {env['kernel']}, giong {env['giong']}. One gateway worker in front of the mock engine, "
            f"{env['rate']} streamed answers a second of {env['tokens']} events, every prompt its own ({env['words']} words), "
            f"for {len(minutes)} minutes after {env['warmup']} s of warm-up.\n\n")
    s.write("| minutes | answers | errors | ttft p99 | memory: median | largest | CPU s/min |\n|---|---|---|---|---|---|---|\n")
    for i in range(0, len(minutes), 10):
        part = minutes[i:i + 10]
        med = lambda k: statistics.median(float(r.get(k, 0)) for r in part)
        s.write(f"| {i + 1}-{i + len(part)} | {sum(int(r['ok']) for r in part)} | {sum(int(r['errors']) for r in part)} | "
                f"{med('ttft_p99') / 1000:.1f} ms | {med('rss_kb') / 1024:.2f} MiB | "
                f"{max(int(r['rss_kb']) for r in part) / 1024:.2f} MiB | {med('cpu_ms') / 1000:.1f} |\n")
    rss = [int(r["rss_kb"]) for r in minutes]
    s.write(f"\nAnswers in all: {sum(int(r['ok']) for r in minutes)}; errors: {sum(int(r['errors']) for r in minutes)}; "
            f"short answers: {sum(int(r['short']) for r in minutes)}. Memory after the first minute {rss[0] / 1024:.2f} MiB, "
            f"after the last {rss[-1] / 1024:.2f} MiB, largest {max(rss) / 1024:.2f} MiB.\n")
print(open(f"{out}/summary.md").read())
PY
