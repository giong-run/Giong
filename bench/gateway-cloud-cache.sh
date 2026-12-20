#!/usr/bin/env bash
# What Backend::cache_hints changes at the providers themselves: the same
# requests sent to Anthropic's and OpenAI's own APIs through giong-gateway,
# once through a backend with cache_hints off and once through one with it
# on, and what each answer's `usage` says was read from and written to the
# provider's prompt cache.
#
#   OPENAI_MODELS="older-model newer-model" bench/gateway-cloud-cache.sh
#
# This run costs money at the providers. With the defaults it sends about
# 1.5 million prompt tokens to each model (PREFIX_WORDS is the lever).
#
# Keys: ANTHROPIC_API_KEY and OPENAI_API_KEY, from the environment or from
# KEYS_FILE (default ~/.config/giong/bench-keys.env, lines NAME=value). A
# provider without a key is left out. The keys are written to files of a
# private temporary folder for the gateway (Backend::api_key_file) and
# appear in no output.
#
# Method
#   * One giong-gateway (the command, release build) with, for each model, a
#     gateway model `<label>-plain` and one `<label>-hints`, both to the
#     provider's URL, the second with "cache_hints": true.
#   * bench/gateway/cloud_cache.py sends the workloads its header describes
#     through both: prompts that share tools and a long system prompt,
#     conversations that grow turn by turn, and for Anthropic prompts that
#     are never sent again (which hints must not make dearer), for OpenAI
#     the shared prompt at more than 15 requests a minute.
#   * ANTHROPIC_MODELS (default claude-opus-5-5) and OPENAI_MODELS (no
#     default: name a model older than GPT-5.6 and one from it on, since
#     OpenAI describes prompt_cache_key differently for the two).
#   * REASONING_EFFORT, when set, is sent to OpenAI as `reasoning_effort`:
#     the models from GPT-5.6 on answer 400 to function tools on
#     /v1/chat/completions unless it is "none", so they are measured in a
#     run of their own with REASONING_EFFORT=none. TOOLS=0 leaves the
#     tools out, for a model that takes none there.
#   * The prompts are ordinary sentences for Anthropic and random common
#     words for OpenAI (TEXT=prose or TEXT=words sets it for both): Claude
#     refuses the random words as a cipher text, and a refused request
#     writes to the cache what nothing reads.
#   * One request with a key the provider does not know, through a backend
#     of its own: the gateway must answer 502 with GIONG-E4419.
#
# Raw lines in raw.txt, what the provider said to refused requests in
# client.log, the table in summary.md. Results:
# bench/results/gateway/<date>-cloud-cache.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/gateway/$(date -u +%Y-%m-%d)-cloud-cache}
KEYS_FILE=${KEYS_FILE:-$HOME/.config/giong/bench-keys.env}
ANTHROPIC_URL=${ANTHROPIC_URL:-https://api.anthropic.com}
OPENAI_URL=${OPENAI_URL:-https://api.openai.com}
ANTHROPIC_MODELS=${ANTHROPIC_MODELS:-claude-opus-5-5}
OPENAI_MODELS=${OPENAI_MODELS:-}
GW_PORT=${GW_PORT:-18710}
SLOTS=${SLOTS:-16}
mkdir -p "$OUT"

# NAME=value lines of the keys file, read as text: nothing in it is run.
key_of() { # NAME
  local value=${!1:-}
  if [ -z "$value" ] && [ -r "$KEYS_FILE" ]; then
    value=$(sed -n "s/^[[:space:]]*\(export[[:space:]]\{1,\}\)\{0,1\}$1=//p" "$KEYS_FILE" | tail -n 1)
    value=${value%$'\r'}
    value=${value#[\"\']}
    value=${value%[\"\']}
  fi
  printf %s "$value"
}

umask 077
WORK=$(mktemp -d)
GW_PID=""
trap '[ -n "$GW_PID" ] && kill "$GW_PID" 2>/dev/null; rm -rf "$WORK"' EXIT

PROVIDERS=()
for provider in anthropic openai; do
  name=$(printf %s "$provider" | tr a-z A-Z)_API_KEY
  key=$(key_of "$name")
  if [ -z "$key" ]; then
    echo "no $name in the environment or in $KEYS_FILE: $provider is left out" >&2
    continue
  fi
  printf %s "$key" >"$WORK/$provider.key"
  printf %s "not-a-key-of-this-provider" >"$WORK/$provider.wrong"
  PROVIDERS+=("$provider")
done
unset key
[ ${#PROVIDERS[@]} -gt 0 ] || { echo "no provider has a key" >&2; exit 1; }
for provider in "${PROVIDERS[@]}"; do
  if [ "$provider" = openai ] && [ -z "$OPENAI_MODELS" ]; then
    echo "OPENAI_MODELS is not set: name the models, one older than GPT-5.6 and one from it on" >&2
    exit 1
  fi
done

if [ -z "${GIONG_GATEWAY:-}" ]; then
  (cd .. && cargo build -q --release -p giong-gateway --bin giong-gateway)
  GIONG_GATEWAY=$(cd .. && cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/giong-gateway
fi

# The gateway's models: for model i of a provider, <p><i>-plain and
# <p><i>-hints, and <p>-wrong with a key the provider does not know.
MODELS=""
add_model() { # NAME PROVIDER URL ENGINE_MODEL KEY_FILE HINTS
  [ -n "$MODELS" ] && MODELS="$MODELS,"
  MODELS="$MODELS
  {\"name\": \"$1\", \"backends\": [{\"url\": \"$3\", \"engine\": \"$2\", \"slots\": $SLOTS,
    \"engine_model\": \"$4\", \"api_key_file\": \"$5\", \"cache_hints\": $6}]}"
}
RUNS=() # provider label real-model
for provider in "${PROVIDERS[@]}"; do
  if [ "$provider" = anthropic ]; then url=$ANTHROPIC_URL; list=$ANTHROPIC_MODELS; else url=$OPENAI_URL; list=$OPENAI_MODELS; fi
  i=0
  for model in $list; do
    label="${provider:0:1}$i"
    add_model "$label-plain" "$provider" "$url" "$model" "$WORK/$provider.key" false
    add_model "$label-hints" "$provider" "$url" "$model" "$WORK/$provider.key" true
    RUNS+=("$provider $label $model")
    i=$((i + 1))
  done
  add_model "$provider-wrong" "$provider" "$url" "${list%% *}" "$WORK/$provider.wrong" false
done
printf '{"queue": {"max_wait_ms": 120000}, "models": [%s\n]}\n' "$MODELS" >"$WORK/gateway.json"

{
  echo "date=$(date -u +%FT%TZ) os=$(uname -sr) machine=$(uname -m)"
  echo "giong=$(git rev-parse --short HEAD)"
  echo "anthropic_url=$ANTHROPIC_URL anthropic_models=$ANTHROPIC_MODELS"
  echo "openai_url=$OPENAI_URL openai_models=$OPENAI_MODELS"
  echo "providers=${PROVIDERS[*]} slots=$SLOTS"
  for v in MAX_TOKENS PREFIX_WORDS REQUESTS INTERVAL FAST_REQUESTS FAST_RATE CONVERSATIONS TURNS \
    TURN_WORDS ONCE SEED ONLY REASONING_EFFORT TOOLS TEXT WRITE_PRICE ANTHROPIC_READ_PRICE OPENAI_READ_PRICE \
    OPENAI_WRITE_PRICE; do
    echo "$v=${!v:-default}"
  done
  echo "config (key files are in a temporary folder):"
  sed "s|$WORK|WORK|g" "$WORK/gateway.json"
} >"$OUT/env.txt"

"$GIONG_GATEWAY" --config "$WORK/gateway.json" --listen "127.0.0.1:$GW_PORT" >"$OUT/giong.log" 2>&1 &
GW_PID=$!
for _ in $(seq 1 100); do
  curl -sf -m 5 -o /dev/null "http://127.0.0.1:$GW_PORT/health" && break
  sleep 0.1
done
curl -sf -m 5 -o /dev/null "http://127.0.0.1:$GW_PORT/health" || { echo "the gateway never answered" >&2; exit 1; }

RAW="$OUT/raw.txt"
: >"$RAW"
: >"$OUT/client.log"
for run in "${RUNS[@]}"; do
  read -r provider label model <<<"$run"
  echo "label=$label provider=$provider real_model=$model" >>"$OUT/env.txt"
  python3 gateway/cloud_cache.py run "127.0.0.1:$GW_PORT" "$provider" "$label-plain" "$label-hints" \
    "$model" 2>>"$OUT/client.log" | tee -a "$RAW"
done
# Last, since a refused key sets its backend aside (a backend of its own).
for provider in "${PROVIDERS[@]}"; do
  python3 gateway/cloud_cache.py refused "127.0.0.1:$GW_PORT" "$provider" "$provider-wrong" \
    2>>"$OUT/client.log" | tee -a "$RAW"
done

python3 gateway/cloud_cache.py summary "$RAW" >"$OUT/summary.md"
cat "$OUT/summary.md"
