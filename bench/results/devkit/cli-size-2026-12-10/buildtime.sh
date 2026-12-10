#!/usr/bin/env bash
# Release build time of the giong command, giong-cli and giong-json from
# clean (libc kept), for several (source tree, profile) pairs, interleaved
# round by round (the order alternates), each pair in its own target
# directory under $TGT. Source trees are `git archive` snapshots, so editing
# the worktree during a run changes nothing.
#
#   TGT=/path buildtime.sh <rounds> NAME=SRC_DIR:PROFILE ...
#   PROFILE: base (the workspace's release profile) | s | z | s-strip | z-strip
#
# Prints: round, name, seconds, binary size.
set -euo pipefail
rounds=$1; shift
target=${TARGET:-x86_64-unknown-linux-musl}
for r in $(seq 1 "$rounds"); do
    vs=("$@")
    if [ $((r % 2)) -eq 0 ]; then
        rev=(); for ((i=${#vs[@]}-1; i>=0; i--)); do rev+=("${vs[i]}"); done; vs=("${rev[@]}")
    fi
    for v in "${vs[@]}"; do
        name=${v%%=*} spec=${v#*=}
        src=${spec%%:*} profile=${spec#*:}
        env=(CARGO_TARGET_DIR="$TGT/$name")
        case "$profile" in
            base) ;;
            s) env+=(CARGO_PROFILE_RELEASE_OPT_LEVEL=s) ;;
            z) env+=(CARGO_PROFILE_RELEASE_OPT_LEVEL=z) ;;
            s-strip) env+=(CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_STRIP=symbols) ;;
            z-strip) env+=(CARGO_PROFILE_RELEASE_OPT_LEVEL=z CARGO_PROFILE_RELEASE_STRIP=symbols) ;;
            *) echo "unknown profile $profile" >&2; exit 2 ;;
        esac
        cd "$src"
        env "${env[@]}" cargo build --release --locked -p giong-cli --target "$target" -q
        env "${env[@]}" cargo clean --release -p giong-cli -p giong-json --target "$target" -q
        start=$(date +%s.%N)
        env "${env[@]}" cargo build --release --locked -p giong-cli --target "$target" -q
        end=$(date +%s.%N)
        printf '%s\t%s\t%.1f\t%s\n' "$r" "$name" "$(echo "$end - $start" | bc)" \
            "$(stat -c %s "$TGT/$name/$target/release/giong")"
    done
done
