#!/usr/bin/env bash
# Which parser code no fuzz target reaches: runs every fuzz target of the
# network-facing crates on its corpus and seeds with coverage on, merges the
# counts of all of a crate's targets, and prints, for each source file of the
# crate, the share of lines and functions they run, then every function no
# target enters. docs/FUZZ_COVERAGE.md is this script's output, with the
# reading of it.
#
#   scripts/fuzz-coverage.sh                    every network-facing crate
#   scripts/fuzz-coverage.sh giong-http giong   those crates
#   FUZZ_SECS=120 scripts/fuzz-coverage.sh      first fuzz each target that
#                                               long to grow its corpus
#                                               (default 0: the corpus as it is)
#
# Needs nightly with llvm-tools, cargo-fuzz (`scripts/preflight.sh --install`) and
# c++filt (binutils).
# Writes target/fuzz-coverage/<crate>.txt and prints the summary.
set -euo pipefail
cd "$(dirname "$0")/.."

CRATES=("$@")
if [ ${#CRATES[@]} -eq 0 ]; then
    # What reads bytes from the network or a peer process.
    CRATES=(giong giong-http giong-quic giong-tls giong-postgres giong-mysql giong-redis
        giong-grpc giong-web giong-mcp giong-mcp-server giong-json giong-flate giong-proto
        giong-gateway)
fi
FUZZ_SECS="${FUZZ_SECS:-0}"
# A C library linked twice into one target (giong-web's libdeflate oracle)
# trips ASan's one-definition check in the coverage build.
export ASAN_OPTIONS="${ASAN_OPTIONS:-detect_odr_violation=0}"
TRIPLE=x86_64-unknown-linux-gnu
SYSROOT=$(rustc +nightly --print sysroot)
LLVM_BIN="$SYSROOT/lib/rustlib/$TRIPLE/bin"
OUT="$PWD/target/fuzz-coverage"
mkdir -p "$OUT"

for crate in "${CRATES[@]}"; do
    dir=$([ "$crate" = giong ] && echo . || echo "$crate")
    src=$([ "$crate" = giong ] && echo "$PWD/src/" || echo "$PWD/$crate/src/")
    targets=$(cd "$dir" && cargo +nightly fuzz list)
    profiles=()
    objects=()
    skipped=()
    for t in $targets; do
        echo "== $crate $t" >&2
        (
            cd "$dir"
            mkdir -p "fuzz/corpus/$t"
            seeds=()
            [ -d "fuzz/seeds/$t" ] && seeds=("fuzz/seeds/$t")
            if [ "$FUZZ_SECS" -gt 0 ]; then
                cargo +nightly fuzz run --target "$TRIPLE" "$t" "fuzz/corpus/$t" "${seeds[@]}" -- \
                    -max_total_time="$FUZZ_SECS" -timeout=10 -rss_limit_mb=4096 >/dev/null 2>&1 || {
                    echo "   $t: the fuzz run failed (see cargo fuzz run $t)" >&2
                }
            fi
            if [ -z "$(find "fuzz/corpus/$t" "${seeds[@]}" -type f -print -quit)" ]; then
                echo "   $t: no corpus and no seeds, left out (run with FUZZ_SECS)" >&2
                exit 1
            fi
            cargo +nightly fuzz coverage --target "$TRIPLE" "$t" "fuzz/corpus/$t" "${seeds[@]}" \
                >/dev/null 2>&1
        ) || { skipped+=("$t"); continue; }
        profiles+=("$dir/fuzz/coverage/$t/coverage.profdata")
        objects+=(-object "$dir/target/$TRIPLE/coverage/$TRIPLE/release/$t")
    done
    if [ ${#profiles[@]} -eq 0 ]; then
        echo "# $crate: no target produced coverage" >"$OUT/$crate.txt"
        continue
    fi
    "$LLVM_BIN/llvm-profdata" merge -sparse "${profiles[@]}" -o "$OUT/$crate.profdata"
    # The first object is passed bare, the rest with -object.
    first="${objects[1]}"
    rest=("${objects[@]:2}")
    {
        echo "# $crate: $(wc -w <<<"$targets") targets: $(tr '\n' ' ' <<<"$targets")"
        [ ${#skipped[@]} -eq 0 ] || echo "Left out (no corpus): ${skipped[*]}"
        echo
        "$LLVM_BIN/llvm-cov" report -instr-profile "$OUT/$crate.profdata" "$first" "${rest[@]}" \
            -ignore-filename-regex='/(tests?|benches|fuzz)/|/\.cargo/|/rustc/|_tests?\.rs$' "$src" \
            | sed "s#$src##"
        echo
        echo "## Functions no target enters"
        "$LLVM_BIN/llvm-cov" export -summary-only=false -format=text -instr-profile "$OUT/$crate.profdata" \
            "$first" "${rest[@]}" "$src" \
            | python3 -c '
import json, sys, re
src = sys.argv[1]
data = json.load(sys.stdin)
seen = {}
for f in data["data"][0]["functions"]:
    files = [x for x in f["filenames"] if x.startswith(src) and not re.search(r"/(tests?|benches|fuzz)/|_tests?\.rs$", x)]
    if not files:
        continue
    # One entry per source function, whatever its instances.
    key = (files[0], f["regions"][0][0])
    count, _ = seen.get(key, (0, f["name"]))
    seen[key] = (count + f["count"], f["name"])
cold = {}
for (file, line), (count, name) in seen.items():
    if count == 0:
        cold.setdefault(file[len(src):], []).append((line, name))
for file in sorted(cold):
    print(f"{file}:")
    for line, name in sorted(cold[file]):
        print(f"  {line}: {name}")
' "$src" | c++filt | sed -E -e 's/::h[0-9a-f]{16}$//' -e 's/\[[0-9a-f]{16}\]//g'
    } >"$OUT/$crate.txt"
    echo "   $OUT/$crate.txt" >&2
done
