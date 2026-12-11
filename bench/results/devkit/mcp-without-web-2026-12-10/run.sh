#!/usr/bin/env bash
# Clean debug build of the projects `giong new` writes (web, `--db none` and
# SQLite), with the giong crates of two commits: before and after giong-mcp
# stopped depending on giong-web. Reuses the build-time bench's scripts.
#
#   run.sh <work-dir> <before-rev> <after-rev> <rounds> <tag>
#
# Writes data/ab-web-none<tag>.csv and data/ab-web-sqlite<tag>.csv here, and
# timings/ (one `cargo build --timings` per project and side, untimed).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
bt=$here/../build-time-2026-12-10
repo=$(git -C "$here" rev-parse --show-toplevel)
work=$1 before=$2 after=$3 rounds=$4 tag=${5:-}
mkdir -p "$work"
work=$(cd "$work" && pwd)

# The two sources, as plain exports (not worktrees).
for side in before after; do
    rev=${!side}
    if [ ! -d "$work/src-$side" ]; then
        mkdir -p "$work/src-$side"
        git -C "$repo" archive "$rev" | tar -x -C "$work/src-$side"
    fi
done

# One project per template, written by the CLI of the after side, then
# copied once per side with a [patch.crates-io] to that side's crates.
cargo build -q --manifest-path "$work/src-after/Cargo.toml" -p giong-cli
giong=${CARGO_TARGET_DIR:-$work/src-after/target}/debug/giong
mkdir -p "$work/gen" "$work/proj"
for p in web-none web-sqlite; do
    if [ ! -d "$work/gen/$p" ]; then
        case $p in
        web-none) (cd "$work/gen" && "$giong" new "$p" --template web --db none --no-git >/dev/null) ;;
        web-sqlite) (cd "$work/gen" && "$giong" new "$p" --template web --no-git >/dev/null) ;;
        esac
    fi
    for side in before after; do
        d=$work/proj/$p-$side
        [ -d "$d" ] && continue
        cp -r "$work/gen/$p" "$d"
        {
            echo
            echo "[patch.crates-io]"
            echo "giong = { path = \"$work/src-$side\" }"
            for c in giong-http giong-web giong-mcp giong-json giong-flate giong-tls; do
                echo "$c = { path = \"$work/src-$side/$c\" }"
            done
        } >>"$d/Cargo.toml"
        (cd "$d" && cargo generate-lockfile -q)
        # Download and warm up once, untimed.
        (cd "$d" && CARGO_TARGET_DIR=$work/targets/warm cargo build -q --config "$bt/registry-like.toml" 2>/dev/null)
        rm -rf "$work/targets/warm"
    done
done

mkdir -p "$here/data" "$here/timings"
for p in web-none web-sqlite; do
    "$bt/ab_projects.sh" "$work/targets" "$rounds" clean \
        before "$work/proj/$p-before" after "$work/proj/$p-after" \
        >"$here/data/ab-$p$tag.csv"
done
# One build with --timings per project and side, for the critical path.
for p in web-none web-sqlite; do
    for side in before after; do
        rm -rf "$work/targets/timings"
        (cd "$work/proj/$p-$side" &&
            CARGO_TARGET_DIR=$work/targets/timings cargo build -q --timings \
                --config "$bt/registry-like.toml" 2>/dev/null)
        html=$(find "$work/targets/timings" -name 'cargo-timing*.html' | head -1)
        python3 -c '
import json, re, sys
t = open(sys.argv[1]).read()
m = re.search(r"^const UNIT_DATA = (\[.*?^\]);", t, re.S | re.M)
print(json.dumps(json.loads(m.group(1))))' "$html" >"$here/timings/$p-$side$tag.json"
        python3 "$bt/critical_path.py" "$here/timings/$p-$side$tag.json" \
            >"$here/timings/$p-$side$tag.txt"
    done
done
python3 "$here/paired.py" before after "$here"/data/ab-web-none*.csv
python3 "$here/paired.py" before after "$here"/data/ab-web-sqlite*.csv
