#!/usr/bin/env bash
# Fuzzes several targets of one crate for a short time each, as many at a time as the
# machine has CPUs, and fails if any of them does.
#
#   scripts/fuzz-short.sh DIR SECONDS TARGETS.json
#
# DIR holds the crate's fuzz/ directory; TARGETS.json is a list of
# { "target": NAME, "flags": "libFuzzer options" } (flags are optional). Every target starts
# from its corpus (fuzz/corpus/NAME, if there is one) and its seeds.
#
# Used by .github/workflows/fuzz.yml for the one-minute runs of a pull request and of a push
# to main: building a crate's targets once and running them side by side takes 16 runners a
# few minutes each, where a job per target took 85. The output of a target that passes is
# cut down to its last lines; that of one that fails is printed in full.
set -euo pipefail

dir=$1 seconds=$2 targets=$(realpath "$3")
triple=x86_64-unknown-linux-gnu
cd "$dir"

mapfile -t names < <(jq -r '.[].target' "$targets")
[ "${#names[@]}" -gt 0 ] || { echo "no targets in $targets" >&2; exit 2; }

if [ "$(jq length "$targets")" = 1 ]; then
    cargo fuzz build --target "$triple" "${names[0]}"
else
    cargo fuzz build --target "$triple"
fi

logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT

one() {
    local name=$1 flags
    flags=$(jq -r --arg name "$name" '.[] | select(.target == $name) | .flags // ""' "$targets")
    mkdir -p "fuzz/corpus/$name"
    # `run` finds the target built and only starts it. $flags is a list of words.
    # shellcheck disable=SC2086
    if cargo fuzz run --target "$triple" "$name" "fuzz/corpus/$name" "fuzz/seeds/$name" -- \
        -max_total_time="$seconds" -timeout=10 -rss_limit_mb=4096 -print_final_stats=1 $flags \
        > "$logs/$name" 2>&1; then
        echo ok > "$logs/$name.result"
    else
        echo "failed ($?)" > "$logs/$name.result"
    fi
}

running=0
for name in "${names[@]}"; do
    if [ "$running" -ge "$(nproc)" ]; then
        wait -n
        running=$((running - 1))
    fi
    one "$name" &
    running=$((running + 1))
done
wait

failed=()
for name in "${names[@]}"; do
    result=$(cat "$logs/$name.result" 2>/dev/null || echo "gave no result")
    echo "::group::$name: $result"
    if [ "$result" = ok ]; then tail -n 12 "$logs/$name"; fi
    echo "::endgroup::"
    [ "$result" = ok ] || failed+=("$name")
done
for name in "${failed[@]}"; do
    echo "=== $name failed"
    cat "$logs/$name" 2>/dev/null || true
done
if [ "${#failed[@]}" -gt 0 ]; then
    echo "::error::fuzz targets of $dir that failed: ${failed[*]}"
    exit 1
fi
