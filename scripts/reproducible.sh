#!/usr/bin/env bash
# Checks that the giong-gateway command builds to the same bytes twice:
#
#   scripts/reproducible.sh <target>
#
# builds it here with scripts/build-gateway.sh, then again from a copy of
# this checkout's tracked files in a directory of another name and with a
# cargo home of its own (so the crates it compiles sit at another path too),
# and compares the two binaries. Prints the SHA-256 on success; on a
# difference, both hashes, how many bytes differ and the first of them, and
# exits 1. The two builds share nothing but the compiler: about twice a
# release build's time. The binary built here is left in target/ for
# packaging. Used by install.yml and release.yml.
#
# REPRODUCIBLE_CARGO_HOME names the second build's cargo home, for a caller
# that has fetched the crates into it beforehand (the workflows do, in a
# step of their own, so that the builds need no network); it is kept.
# Unset, one is made here, filled by the build and removed.
set -euo pipefail

target=$1
work=$(cd "$(mktemp -d)" && pwd -P)
trap 'rm -rf "$work"' EXIT
second="$work/another-path/giong"
mkdir -p "$second"
# By way of a file: with a pipe between the two, a reader that ends early, for
# whatever reason, shows only as the writer's "tar: Write error".
git ls-files -z | tar --null -T - -cf "$work/sources.tar"
tar -xf "$work/sources.tar" -C "$second"
rm "$work/sources.tar"
first=$(pwd)
home="$work/cargo-home"
if [ -n "${REPRODUCIBLE_CARGO_HOME:-}" ]; then
    mkdir -p "$REPRODUCIBLE_CARGO_HOME"
    home=$(cd "$REPRODUCIBLE_CARGO_HOME" && pwd -P)
fi
one=$(scripts/build-gateway.sh "$target")
two=$(cd "$second" && CARGO_HOME="$home" scripts/build-gateway.sh "$target")
case "$target" in *windows*) bin="target/$target/release/giong-gateway.exe" ;; *) bin="target/$target/release/giong-gateway" ;; esac
if [ "$one" != "$two" ]; then
    echo "giong-gateway for $target is not reproducible:" >&2
    echo "  $one  $first/$bin" >&2
    echo "  $two  $second/$bin" >&2
    differ=$(cmp -l "$first/$bin" "$second/$bin" 2> /dev/null | wc -l) || true
    echo "  $((differ)) bytes differ; the first (offset from 1, then each file's byte in octal):" >&2
    cmp -l "$first/$bin" "$second/$bin" 2> /dev/null | head -24 >&2 || true
    exit 1
fi
echo "$one"
