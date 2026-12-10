#!/usr/bin/env bash
# One round of build timings for a scaffolded project.
#
#   measure.sh <project-dir> <target-dir> <tag> <kinds> [cargo args...]
#
# kinds: comma-separated, any of
#   clean    rm -rf the target dir, then `cargo build` (dev)
#   noop     `cargo build` with nothing changed
#   lib      change a string literal in a handler of src/lib.rs, `cargo build`
#   main     change a string literal in src/main.rs, `cargo build`
#   release  rm -rf <target-dir>-rel, then `cargo build --release`
# The extra cargo args go to every build (`--config registry-like.toml`,
# `--config 'profile.dev.build-override.opt-level=1'`, ...).
# Prints one CSV line per measurement: tag,project,kind,seconds,load1,bytes
# (bytes: the size of the target dir after a clean build, else empty).
set -euo pipefail
proj=$1 target=$2 tag=$3 kinds=$4
shift 4
export CARGO_TARGET_DIR=$target GIONG_STORE=off
cd "$proj"
name=$(basename "$proj")

now() { date +%s.%N; }
load1() { cut -d' ' -f1 /proc/loadavg; }
build() {
    local s e
    s=$(now)
    cargo build -q "$@" 2>/dev/null >/dev/null || { echo "build failed: $*" >&2; exit 1; }
    e=$(now)
    echo "$e - $s" | bc
}
# Toggles a string literal: "X" <-> "X!" (the first marker found in the file).
toggle() {
    local file=$1
    shift
    local m
    for m in "$@"; do
        if grep -q "\"$m!\"" "$file"; then
            sed -i "0,/\"$m!\"/s//\"$m\"/" "$file"; return
        elif grep -q "\"$m\"" "$file"; then
            sed -i "0,/\"$m\"/s//\"$m!\"/" "$file"; return
        fi
    done
    echo "no marker in $file" >&2; exit 1
}
# The literal is the end of a format string in main.rs: "...is not a number"
toggle_main() {
    if grep -q 'is not a number!"' src/main.rs; then
        sed -i '0,/is not a number!"/s//is not a number"/' src/main.rs
    else
        sed -i '0,/is not a number"/s//is not a number!"/' src/main.rs
    fi
}

IFS=, read -ra list <<<"$kinds"
for k in "${list[@]}"; do
    l=$(load1)
    case $k in
    clean)
        rm -rf "$target"
        t=$(build "$@")
        echo "$tag,$name,clean,$t,$l,$(du -sb "$target" | cut -f1)"
        ;;
    noop)
        build "$@" >/dev/null
        echo "$tag,$name,noop,$(build "$@"),$l,"
        ;;
    lib)
        build "$@" >/dev/null
        toggle src/lib.rs ok "name must not be empty" "greet needs a name"
        echo "$tag,$name,lib,$(build "$@"),$l,"
        ;;
    main)
        build "$@" >/dev/null
        toggle_main
        echo "$tag,$name,main,$(build "$@"),$l,"
        ;;
    release)
        CARGO_TARGET_DIR=$target-rel
        export CARGO_TARGET_DIR
        rm -rf "$target-rel"
        t=$(build --release "$@")
        echo "$tag,$name,release,$t,$l,$(du -sb "$target-rel" | cut -f1)"
        rm -rf "$target-rel"
        CARGO_TARGET_DIR=$target
        export CARGO_TARGET_DIR
        ;;
    esac
done
