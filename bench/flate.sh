#!/usr/bin/env bash
# giong-flate against miniz_oxide (what giong-http and giong-web use today)
# and libdeflate (the fastest deflate there is, giong-web's `fast-gzip`), on
# the Silesia corpus and on small JSON bodies. See flate/src/.
#
#   bench/flate.sh
#
# Method
#   * One thread pinned to MEASURE_CPU (default 2), release build with LTO.
#   * raw.tsv: each file, library and level 1-9: compressed size, and the
#     fastest of the runs in BUDGET_MS (default 1500) ms, at least 3, for
#     compression and for decompression (MB/s of uncompressed data). Every
#     stream is read back by the others: giong-flate's by miniz_oxide and
#     miniz_oxide's by giong-flate.
#   * decode-6.tsv: decompression alone of the same stream (miniz_oxide's
#     at level 6), giong-flate, miniz_oxide and libdeflate alternated,
#     fastest of RUNS (15).
#   * decode-6-libdeflate-stream.tsv: the same with libdeflate's level-6
#     stream.
#   * gzip-bodies.tsv: gzip bodies of 1 KiB to 1 MiB (JSON and Silesia
#     slices, made by libdeflate) decompressed whole, giong-flate against
#     libdeflate, µs per body (fastest of 5 rounds).
#   * small.txt: JSON bodies of 1, 8 and 64 KiB through a reused compressor,
#     as a server compresses responses, µs per body (fastest of 5 rounds).
#
# The corpus is fetched from a mirror of Silesia at a fixed commit and
# checked by SHA-256 (CORPUS, default flate/silesia, ignored by git).
#
# Requires: cargo, git, unzip, sha256sum, taskset, awk. Results:
# bench/results/flate/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/flate}
CPU=${MEASURE_CPU:-2}
CORPUS=${CORPUS:-flate/silesia}
MIRROR=https://github.com/MiloszKrajewski/SilesiaCorpus.git
MIRROR_COMMIT=3f3fa2cdbbb3795c903b74e774acb309e1360337
mkdir -p "$OUT"

if [ ! -f "$CORPUS/x-ray" ]; then
  echo "fetching the Silesia corpus..." >&2
  tmp=$(mktemp -d)
  git clone -q "$MIRROR" "$tmp/mirror"
  git -C "$tmp/mirror" checkout -q "$MIRROR_COMMIT"
  mkdir -p "$CORPUS"
  for z in "$tmp"/mirror/*.zip; do unzip -q -o "$z" -d "$CORPUS"; done
  rm -rf "$tmp"
fi
(cd "$CORPUS" && sha256sum -c --quiet) <<'SUMS'
b24c37886142e11d0ee687db6ab06f936207aa7f2ea1fd1d9a36763c7a507e6a  dickens
657fc3764b0c75ac9de9623125705831ebbfbe08fed248df73bc2dc66e2a963b  mozilla
68637ed52e3e4860174ed2dc0840ac77d5f1a60abbcb13770d5754e3774d53e6  mr
fc63a31770947b8c2062d3b19ca94c00485a232bb91b502021948fee983e1635  nci
e7ee013880d34dd5208283d0d3d91b07f442e067454276095ded14f322a656eb  ooffice
60f027179302ca3ad87c58ac90b6be72ec23588aaa7a3b7fe8ecc0f11def3fa3  osdb
0eac0114a3dfe6e2ee1f345a0f79d653cb26c3bc9f0ed79238af4933422b7578  reymont
93ba07bc44d8267789c1d911992f40b089ffa2140b4a160fac11ccae9a40e7b2  samba
c2d0ea2cc59d4c21b7fe43a71499342a00cbe530a1d5548770e91ecd6214adcc  sao
6a68f69b26daf09f9dd84f7470368553194a0b294fcfa80f1604efb11143a383  webster
7de9fce1405dc44ae5e6813ed21cd5751e761bd4265655a005d39b9685d1c9ad  x-ray
0e82e54e695c1938e4193448022543845b33020c8be6bf3bf3ead2224903e08c  xml
SUMS
files=("$CORPUS"/{dickens,mozilla,mr,nci,ooffice,osdb,reymont,samba,sao,webster,x-ray,xml})

echo "building..." >&2
(cd flate && cargo build --release -q)

{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "kernel: $(uname -r)"
  echo "rustc: $(rustc --version)"
  echo "pinned to cpu: $CPU"
  echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  echo "corpus: Silesia, $MIRROR at $MIRROR_COMMIT"
} > "$OUT/machine.txt"

echo "levels 1-9 on Silesia..." >&2
LEVELS="1 2 3 4 5 6 7 8 9" taskset -c "$CPU" flate/target/release/flate-bench "${files[@]}" > "$OUT/raw.tsv"
echo "decompression alone..." >&2
taskset -c "$CPU" flate/target/release/dbench 6 "${files[@]}" > "$OUT/decode-6.tsv"
SOURCE=libdeflate taskset -c "$CPU" flate/target/release/dbench 6 "${files[@]}" > "$OUT/decode-6-libdeflate-stream.tsv"
echo "gzip bodies..." >&2
taskset -c "$CPU" flate/target/release/gzdec "$CORPUS" > "$OUT/gzip-bodies.tsv"
echo "small bodies..." >&2
taskset -c "$CPU" flate/target/release/small > "$OUT/small.txt"

# Totals over the corpus: bytes out over bytes in, and bytes in over the
# summed time (so large files weigh by their size).
awk -F'\t' 'NR > 1 {
    k = $3 "\t" $4; lib[k] = $3; lvl[k] = $4
    b[k] += $2; c[k] += $5; ct[k] += $2 / $7; dt[k] += $2 / $8
  }
  END {
    printf "lib\tlevel\tratio\tcompress_MBps\tdecompress_MBps\n"
    for (k in b) printf "%s\t%s\t%.4f\t%.1f\t%.1f\n", lib[k], lvl[k], c[k] / b[k], b[k] / ct[k], b[k] / dt[k]
  }' "$OUT/raw.tsv" | sort -t$'\t' -k2,2n -k1,1 > "$OUT/totals.tsv"
cat "$OUT/totals.tsv"
