#!/usr/bin/env bash
# Interleaved A/B of two projects built against the same checkout, one with
# a giong crate's default features and one without (`default-features = false`).
#   ab.sh <targets-dir> <rounds> <kinds> <tag-a> <dir-a> <tag-b> <dir-b>
# One CSV line per measurement on stdout (see ../build-time-2026-12-10/measure.sh).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
base=$here/../build-time-2026-12-10
targets=$1 rounds=$2 kinds=$3 ta=$4 a=$5 tb=$6 b=$7
for r in $(seq "$rounds"); do
    if ((r % 2)); then order="A B"; else order="B A"; fi
    for x in $order; do
        if [ "$x" = A ]; then
            "$base/measure.sh" "$a" "$targets/$(basename "$a")" "$ta" "$kinds" --config "$base/registry-like.toml"
        else
            "$base/measure.sh" "$b" "$targets/$(basename "$b")" "$tb" "$kinds" --config "$base/registry-like.toml"
        fi
    done
done
