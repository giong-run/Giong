#!/usr/bin/env bash
# giong-json against serde_json (what giong-mcp and giong-cli use today,
# with `preserve_order` as giong-cli has it, and `float_roundtrip` so that
# it reads floats exactly; giong-json keeps a float as its text in a value): parse and write speed, the heap a parsed document
# holds and the allocations it took, on the usual documents (twitter,
# citm_catalog, canada from serde-rs/json-benchmark), and a JSON-RPC call
# parsed and answered as giong-mcp does. See json/src/main.rs.
#
#   bench/json.sh
#
# Method
#   * One thread pinned to MEASURE_CPU (default 2), release build with LTO.
#   * Each document: parse (text to a value, dropping it included) and
#     write (a value to compact text), the two libraries alternated in 3
#     rounds of RUNS/3 runs (RUNS default 60), the fastest run of each, in
#     MB/s of the document's text. Before timing, both parse the document
#     and serde_json reads giong-json's output back as the same document.
#   * parse-struct and write-struct: the same documents read into and
#     written from json-benchmark's own typed structs through serde
#     (giong_json::serde against serde_json), timed the same way.
#   * heap: bytes held by the parsed value; allocs: allocations made while
#     parsing it (a counting global allocator over the system one).
#   * The whole run is repeated ROUNDS times (default 3) into raw.tsv; best.tsv
#     keeps each row's best round.
#   * ratio: how many times better giong-json is (above 1, giong-json wins).
#
# The documents are fetched from serde-rs/json-benchmark at a fixed commit
# and checked by SHA-256 (DATA, default json/data, ignored by git).
#
# Requires: cargo, git, sha256sum, taskset, awk. Results: bench/results/json/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/json}
CPU=${MEASURE_CPU:-2}
DATA=${DATA:-json/data}
ROUNDS=${ROUNDS:-3}
export RUNS=${RUNS:-60}
REPO=https://github.com/serde-rs/json-benchmark.git
COMMIT=17b13dd2d7a5e5fdd5594e847077932f955b5e2b
mkdir -p "$OUT"

if [ ! -f "$DATA/twitter.json" ] || [ ! -f "$DATA/jb-src/copy/twitter.rs" ]; then
  echo "fetching the documents and the structs they are read into..." >&2
  tmp=$(mktemp -d)
  git clone -q "$REPO" "$tmp/jb"
  git -C "$tmp/jb" checkout -q "$COMMIT"
  mkdir -p "$DATA/jb-src/copy"
  cp "$tmp"/jb/data/{canada,citm_catalog,twitter}.json "$DATA"
  cp "$tmp"/jb/src/{enums,canada,color,empty,prim_str}.rs "$DATA/jb-src"
  cp "$tmp"/jb/src/copy/{mod,citm_catalog,twitter}.rs "$DATA/jb-src/copy"
  rm -rf "$tmp"
fi
(cd "$DATA" && sha256sum -c --quiet) <<'SUMS'
f83b3b354030d5dd58740c68ac4fecef64cb730a0d12a90362a7f23077f50d78  canada.json
a73e7a883f6ea8de113dff59702975e60119b4b58d451d518a929f31c92e2059  citm_catalog.json
a08b769f32b95f426cbc3abafcec65c1a19d3eb544d4ddf320eae142c99efc5d  twitter.json
SUMS

echo "building..." >&2
(cd json && cargo build --release -q)

{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "serde_json: $(grep -A1 '^name = "serde_json"' json/Cargo.lock | sed -n 's/version = "\(.*\)"/\1/p')"
  echo "pinned to cpu: $CPU"
  echo "runs: $RUNS, rounds: $ROUNDS"
  echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  echo "documents: $REPO at $COMMIT"
} > "$OUT/machine.txt"

: > "$OUT/raw.tsv"
for round in $(seq "$ROUNDS"); do
  echo "round $round of $ROUNDS..." >&2
  taskset -c "$CPU" json/target/release/json-bench "$DATA"/{canada,citm_catalog,twitter}.json |
    awk -v r="$round" -F'\t' 'NR == 1 { if (r == 1) print "round\t" $0; next } { print r "\t" $0 }' >> "$OUT/raw.tsv"
done

# Each library's best round, row by row and each library on its own: the
# highest MB/s, the lowest ns (heap and allocs are the same every round).
awk -F'\t' -v OFS='\t' 'NR == 1 { print "case", "bytes", "op", "giong_json", "serde_json", "unit", "ratio"; next }
  {
    k = $2 SUBSEP $4
    if (!(k in unit)) { order[n++] = k; c[k] = $2; b[k] = $3; op[k] = $4; unit[k] = $7; o[k] = $5; t[k] = $6 }
    else if ($7 == "MB/s") { if ($5 > o[k]) o[k] = $5; if ($6 > t[k]) t[k] = $6 }
    else { if ($5 < o[k]) o[k] = $5; if ($6 < t[k]) t[k] = $6 }
  }
  END {
    for (i = 0; i < n; i++) {
      k = order[i]
      r = (unit[k] == "MB/s") ? o[k] / t[k] : t[k] / o[k]
      printf "%s\t%s\t%s\t%s\t%s\t%s\t%.2f\n", c[k], b[k], op[k], o[k], t[k], unit[k], r
    }
  }' "$OUT/raw.tsv" > "$OUT/best.tsv"
cat "$OUT/best.tsv"
