#!/usr/bin/env bash
# Interleaved A/B of two copies of a project whose [patch.crates-io] points
# at two checkouts (before and after a change to the giong crates).
#   ab_projects.sh <targets-dir> <rounds> <kinds> <tag-a> <dir-a> <tag-b> <dir-b>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
targets=$1 rounds=$2 kinds=$3 ta=$4 a=$5 tb=$6 b=$7
for r in $(seq "$rounds"); do
    if ((r % 2)); then order="A B"; else order="B A"; fi
    for x in $order; do
        if [ "$x" = A ]; then
            "$here/measure.sh" "$a" "$targets/$(basename "$a")" "$ta" "$kinds" --config "$here/registry-like.toml"
        else
            "$here/measure.sh" "$b" "$targets/$(basename "$b")" "$tb" "$kinds" --config "$here/registry-like.toml"
        fi
    done
done
