#!/usr/bin/env bash
# Builds the giong command the way release.yml does (release profile, musl
# target) under several CARGO_PROFILE_RELEASE_* settings and records the
# build time and the binary size of each.
#
#   profiles.sh <out-dir> [variant...]
#
# Run from the repository root with CARGO_TARGET_DIR set. Each variant is
# built from a clean giong-cli/giong-json (cargo clean -p) so the time is
# the time of the crates that change; libc is reused.
set -euo pipefail
out=$1; shift
target=${TARGET:-x86_64-unknown-linux-musl}
mkdir -p "$out"
variants=("$@")
[ ${#variants[@]} -gt 0 ] || variants=(base s z o2 base-strip s-strip z-strip thin s-thin)
for v in "${variants[@]}"; do
    env=()
    case "$v" in
        base) ;;
        s) env=(CARGO_PROFILE_RELEASE_OPT_LEVEL=s) ;;
        z) env=(CARGO_PROFILE_RELEASE_OPT_LEVEL=z) ;;
        o2) env=(CARGO_PROFILE_RELEASE_OPT_LEVEL=2) ;;
        base-strip) env=(CARGO_PROFILE_RELEASE_STRIP=symbols) ;;
        s-strip) env=(CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_STRIP=symbols) ;;
        z-strip) env=(CARGO_PROFILE_RELEASE_OPT_LEVEL=z CARGO_PROFILE_RELEASE_STRIP=symbols) ;;
        thin) env=(CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16) ;;
        s-thin) env=(CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16) ;;
        cratesio) env=(CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16) ;;
        *) echo "unknown variant $v" >&2; exit 2 ;;
    esac
    env "${env[@]}" cargo build --release --locked -p giong-cli --target "$target" -q
    env "${env[@]}" cargo clean --release -p giong-cli -p giong-json --target "$target" -q
    start=$(date +%s.%N)
    env "${env[@]}" cargo build --release --locked -p giong-cli --target "$target" -q
    end=$(date +%s.%N)
    cp "$CARGO_TARGET_DIR/$target/release/giong" "$out/giong-$v"
    printf '%s\t%s\t%.1f\n' "$v" "$(stat -c %s "$out/giong-$v")" "$(echo "$end - $start" | bc)" | tee -a "$out/profiles.tsv"
done
