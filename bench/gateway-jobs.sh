#!/usr/bin/env bash
# What an accepted answer costs at the provider itself: 100 made-up customer
# records through giong_gateway::Jobs, realtime and in a batch, each with and
# without the prompt cache.
#
#   bench/gateway-jobs.sh
#
# This run costs money at the provider: with the defaults about 0.03 USD for
# Claude Haiku 5.5 and 1 USD for Claude Opus 5.6, all four ways together. If
# every answer were as long as max_tokens allows, and turned down three times,
# it would be 12 USD.
# It takes as long as the batches do: often less than an hour, up to a day.
# Killed or stopped, it goes on where it was when started again with the same
# OUT and RUNS (that is what is being shown), and pays for no record twice but
# for the realtime requests in flight.
#
# Key: ANTHROPIC_API_KEY, from the environment or from KEYS_FILE (default
# ~/.config/giong/bench-keys.env, lines NAME=value). It is written to a file of
# a private temporary folder (Backend::api_key_file) and is in no output.
#
# Method
#   * bench/gateway/src/bin/jobs_trial.rs makes the records from a fixed seed
#     (those of giong-gateway's trial against a mock), so the right answers are
#     known. Accepted means: JSON alone, every field right. Up to 3 attempts.
#   * Two records go first, realtime: if neither is accepted the run stops
#     there.
#   * The ways: realtime, realtime-cache, batch, batch-cache. The realtime ones
#     run one after the other, then the two batches side by side. The shared
#     instructions are marked with a `cache_control` in the -cache ways, of 5
#     minutes realtime and of 1 hour in the batch, as Anthropic advises there.
#   * `Jobs` is given no prices, so that it takes the way it is told. The way
#     `auto` (WAYS="... auto") gives it the prices and lets it choose.
#   * BODY_EXTRA, JSON members with a comma at the end, is added to every
#     request: low effort by default, since the models think before they
#     answer unless told less, and this task needs none of it.
#   * MODELS: lines "model input output read", USD per million tokens. A write
#     to the cache costs 1.25 times the input for 5 minutes and 2 times for an
#     hour, and a batch half of everything (platform.claude.com, 2026-12-23).
#   * Costs are the `usage` of every answer, accepted or not, times the price;
#     the provider's own bill is not read.
#
# The table in summary.md, one line a way in raw.txt, one line an answer in
# answers.csv. The runs' logs, with every prompt and answer, stay in RUNS.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-jobs}
RUNS=${RUNS:-$HOME/.cache/giong-bench/jobs-$(basename "$OUT")}
KEYS_FILE=${KEYS_FILE:-$HOME/.config/giong/bench-keys.env}
URL=${ANTHROPIC_URL:-https://api.anthropic.com}
MODELS=${MODELS:-"claude-haiku-5-5 0.10 0.50 0.01
claude-opus-5-6 4 20 0.20"}
WAYS=${WAYS:-realtime realtime-cache batch batch-cache}
export RECORDS=${RECORDS:-100} SLOTS=${SLOTS:-4}
export BODY_EXTRA=${BODY_EXTRA-'"output_config":{"effort":"low"},'}

KEY=${ANTHROPIC_API_KEY:-}
if [ -z "$KEY" ] && [ -r "$KEYS_FILE" ]; then
  # Read as text: nothing in the file is run.
  KEY=$(sed -n 's/^[[:space:]]*\(export[[:space:]]\{1,\}\)\{0,1\}ANTHROPIC_API_KEY=//p' "$KEYS_FILE" | tail -n 1 | tr -d "\"'\r")
fi
[ -n "$KEY" ] || { echo "no ANTHROPIC_API_KEY in the environment or in $KEYS_FILE" >&2; exit 1; }

umask 077
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
printf %s "$KEY" >"$WORK/key"
unset KEY ANTHROPIC_API_KEY
mkdir -p "$OUT" "$RUNS"

(cd gateway && cargo build -q --release --features jobs --bin jobs_trial)
TRIAL=$(cd gateway && cargo metadata --format-version 1 --no-deps |
  python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/jobs_trial

{
  echo "date=$(date -u +%FT%TZ) os=$(uname -sr) machine=$(uname -m)"
  echo "giong=$(git rev-parse --short HEAD) url=$URL"
  echo "records=$RECORDS slots=$SLOTS body_extra=$BODY_EXTRA ways=$WAYS"
  echo "models (input, output, cache read, USD per million tokens):"
  echo "$MODELS"
} >>"$OUT/env.txt"

way() { # WAY MODEL INPUT OUTPUT READ [NAME]
  local dir="$RUNS/$2-${6:-$1}" factor=1.25 ttl=5m
  [ "$1" = batch-cache ] && { factor=2; ttl=1h; }
  # The first start of the way counts, also after an interruption.
  [ -s "$dir.started" ] || date +%s >"$dir.started"
  PRICE="$3 $4 $(awk "BEGIN { print $3 * $factor }") $5" CACHE_TTL=$ttl \
    "$TRIAL" "$1" "$URL" "$2" "$WORK/key" "$dir" >"$dir.line" 2> >(tee -a "$OUT/errors.log" >&2)
  [ -s "$dir.ended" ] || date +%s >"$dir.ended"
}

while read -r model input output read; do
  [ -n "$model" ] || continue
  RECORDS=2 way realtime "$model" "$input" "$output" "$read" first
  grep -q ' accepted=[12] ' "$RUNS/$model-first.line" || {
    echo "$model: neither of the first two records was accepted; the rest is not sent" >&2
    exit 1
  }
  pids=()
  for w in $WAYS; do
    case $w in
      realtime*) way "$w" "$model" "$input" "$output" "$read" ;;
      *)
        way "$w" "$model" "$input" "$output" "$read" &
        pids+=($!)
        ;;
    esac
  done
  # Each is waited for, also when another one failed.
  failed=0
  for pid in ${pids[@]+"${pids[@]}"}; do wait "$pid" || failed=1; done
  [ "$failed" = 0 ] || { echo "$model: a run ended early; start this again to go on" >&2; exit 1; }
done <<<"$MODELS"

python3 gateway/jobs_summary.py "$RUNS" "$OUT" "$MODELS" "$WAYS"
cat "$OUT/summary.md"
