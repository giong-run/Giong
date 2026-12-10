#!/usr/bin/env bash
# Interleaved A/B(/C...) of cargo settings on one scaffolded project.
#   ab.sh <project-dir> <targets-dir> <rounds> <kinds> <variants-file>
# Each line of the variants file: `<tag> <cargo args...>` (args may be empty;
# `#` starts a comment). Every variant gets its own target dir, so a
# setting's dependency builds are not thrown away by the next variant.
# Round r runs every variant once, in a rotating order.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
proj=$1 targets=$2 rounds=$3 kinds=$4 variants=$5
mapfile -t lines < <(grep -v '^\s*#' "$variants" | grep -v '^\s*$')
n=${#lines[@]}
for r in $(seq "$rounds"); do
    for k in $(seq 0 $((n - 1))); do
        line=${lines[$(((k + r) % n))]}
        read -r tag args <<<"$line"
        # shellcheck disable=SC2086 # args are split on purpose
        eval "set -- $args"
        "$here/measure.sh" "$proj" "$targets/$(basename "$proj")-$tag" "$tag" "$kinds" \
            --config "$here/registry-like.toml" "$@"
    done
done
