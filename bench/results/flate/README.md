# giong-flate against miniz_oxide and libdeflate

Produced by `bench/flate.sh` (method in its header) on a cloud VM: 4 vCPU Intel Xeon
@ 2.30 GHz, Linux 6.18, Rust 1.100.1, one thread pinned to CPU 2 (`machine.txt`).
miniz_oxide 0.9 is the Rust deflate giong-flate replaced; libdeflate 1.26 (through
libdeflater) is giong-web's opt-in `fast-gzip`, written in C, and the fastest deflate
there is.

Files: `raw.tsv` (each Silesia file, library and level), `totals.tsv` (the corpus as a
whole), `decode-6.tsv` and `decode-6-libdeflate-stream.tsv` (decompression alone),
`gzip-bodies.tsv` (gzip bodies decompressed whole), `small.txt` (small JSON bodies
compressed). `decode-6-main.tsv` and `gzip-bodies-main.tsv` are the same two benchmarks
run on main before the decoder was rewritten (748c635), on the same VM in the same hour.

## Silesia, all twelve files (211,938,580 bytes)

Ratio is compressed bytes over input bytes (lower is better); speeds are MB/s of
uncompressed data, the summed time over all files. Each library decompresses its own
stream.

| level | ratio: giong-flate | miniz_oxide | libdeflate | compress: giong-flate | miniz_oxide | libdeflate | decompress: giong-flate | miniz_oxide | libdeflate |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 0.3724 | 0.4133 | **0.3468** | 230.1 | 207.3 | **252.6** | 658.7 | 343.3 | **982.7** |
| 2 | 0.3531 | 0.3521 | **0.3353** | 145.7 | 130.9 | **195.8** | 750.0 | 412.1 | **998.2** |
| 3 | **0.3310** | 0.3314 | 0.3311 | 89.1 | 80.3 | **179.7** | 837.9 | 455.2 | **1011.6** |
| 4 | **0.3271** | 0.3289 | 0.3278 | 77.2 | 77.5 | **167.9** | 787.8 | 452.8 | **1019.3** |
| 5 | 0.3259 | 0.3253 | **0.3216** | 61.4 | 59.0 | **138.7** | 782.8 | 459.4 | **1008.0** |
| 6 | 0.3211 | 0.3213 | **0.3185** | 36.7 | 33.2 | **114.1** | 808.5 | 474.4 | **1026.8** |
| 7 | 0.3203 | 0.3205 | **0.3168** | 29.4 | 25.6 | **82.3** | 780.5 | 478.9 | **1032.8** |
| 8 | 0.3198 | 0.3201 | **0.3150** | 25.1 | 20.5 | **50.1** | 812.5 | 482.7 | **1006.4** |
| 9 | 0.3194 | 0.3199 | **0.3148** | 19.7 | 18.3 | **39.8** | 801.5 | 480.7 | **1011.2** |

## Decompression

The decoder follows libdeflate's design (`giong-flate/src/inflate.rs`): table entries
that say how many bits to drop, extra bits included; a bit buffer refilled with one
unaligned read and no branch; the next entry looked up before a match is copied; up to
three literals per refill; matches copied 16 or 32 bytes at a time; and, for whole
buffers, output written straight into the result instead of through a 32 KiB window. It
is safe Rust.

The same stream (level 6) decoded by all three, alternated, fastest of 15 runs, MB/s:

| | giong-flate | miniz_oxide | libdeflate | giong-flate / libdeflate |
|---|---|---|---|---|
| miniz_oxide's stream, before (`decode-6-main.tsv`) | 514 | 456 | 867 | 0.59 |
| miniz_oxide's stream, now (`decode-6.tsv`) | **806** | 470 | 918 | **0.88** |
| libdeflate's stream, now (`decode-6-libdeflate-stream.tsv`) | **753** | 472 | 888 | **0.85** |

- 1.57 times as fast as before on the corpus, and 1.47 to 2.44 times miniz_oxide's speed
  on every file (`decode-6.tsv`); before, samba decoded at 0.92 times miniz_oxide's speed.
- Every file and level of `raw.tsv` decompresses faster than miniz_oxide's.

### Where giong-flate loses

- libdeflate still decompresses faster: 0.84 to 0.93 times its speed per file on
  miniz_oxide's stream, 0.76 to 0.93 times on libdeflate's own, and samba's libdeflate
  stream at 0.65 times. What is left is mostly bounds checks and registers spilled to the
  stack in the match path: on xml, the fast loop takes about 6.6 instructions per output
  byte where libdeflate's takes 3.7 (callgrind).

## gzip bodies decompressed whole (`gzip-bodies.tsv`)

What an HTTP client or server does with a gzipped body: `gzip::decompress` against
libdeflate's `gzip_decompress`, which is told the size from the gzip trailer. Bodies made
by libdeflate at level 6. µs per body, the fastest of 5 rounds.

| body | 1 KiB before | 1 KiB now | 1 KiB libdeflate | 64 KiB before | 64 KiB now | 64 KiB libdeflate | 1 MiB before | 1 MiB now | 1 MiB libdeflate |
|---|---|---|---|---|---|---|---|---|---|
| JSON | 4.38 | 2.55 | **1.70** | 70.03 | 55.14 | **18.60** | 1,162.82 | 911.20 | **316.57** |
| dickens | 5.76 | 3.62 | **2.88** | 160.80 | 109.91 | **59.25** | 2,665.38 | 1,841.63 | **1,177.18** |
| mozilla | 2.35 | 1.54 | **1.00** | 173.93 | 107.17 | **56.45** | 2,957.55 | 2,018.61 | **1,200.18** |
| x-ray | 8.14 | 4.53 | **3.43** | 246.89 | 171.32 | **110.99** | 4,035.20 | 2,864.31 | **1,983.21** |
| xml | 5.19 | 3.14 | **2.39** | 64.44 | 50.06 | **16.01** | 1,249.89 | 890.79 | **310.33** |

- 22% to 45% less time per body than before. The output is decoded straight into one
  buffer sized from the gzip trailer (held to 1,032 times the input, the most deflate
  can expand, so a false trailer cannot make it allocate more).
- Still 1.25 to 3.13 times libdeflate's time. Most of what is left is the CRC-32 check,
  which giong-flate computes with tables at about 1.6 GB/s where libdeflate uses
  carry-less multiplication at over 20 GB/s; on highly compressible bodies (JSON, xml) the
  CRC is most of the time.

## Small JSON bodies, reused compressor (`small.txt`)

What a web server does for each response: µs per body, smaller is better. libdeflate is
one reused compressor and one call per body, as giong-web's `fast-gzip` uses it.

| level | body | giong-flate | miniz_oxide | libdeflate | giong-flate size | miniz_oxide size | libdeflate size |
|---|---|---|---|---|---|---|---|
| 1 | 1 KiB | 5.73 µs | 7.92 µs | **5.35 µs** | 238 B | 244 B | 240 B |
| 1 | 8 KiB | **11.84 µs** | 14.69 µs | 12.85 µs | 1,252 B | 1,315 B | **1,238 B** |
| 1 | 64 KiB | **64.97 µs** | 67.52 µs | 85.74 µs | 8,874 B | 9,760 B | **8,380 B** |
| 6 | 1 KiB | 7.69 µs | 10.64 µs | **7.58 µs** | 233 B | 234 B | **229 B** |
| 6 | 8 KiB | 40.56 µs | 68.60 µs | **29.51 µs** | 1,208 B | 1,207 B | **1,164 B** |
| 6 | 64 KiB | 515.14 µs | 636.15 µs | **313.00 µs** | 7,958 B | 7,939 B | **7,913 B** |

## Compression: where giong-flate loses

The compressor did not change in this run; its losses stand.

- Against libdeflate: 1.1 to 2.6 times slower over the corpus at every level, and larger
  output at levels 1-2 (by 7% and 5%) and 5-9 (by 0.8-1.5%).
- Against miniz_oxide, over the corpus: 0.3% larger at level 2 and 0.2% at level 5;
  level 4 compresses at 0.996 times its speed.
- Against miniz_oxide, per file: dickens compresses at 0.83 to 0.94 times its speed
  (levels 2-9), reymont 0.86 to 0.99 (2-7, 9), mr 0.88 at level 1 and 0.91 to 0.99 at
  2-7 and 9, webster 0.88 to 1.00 (3-6, 9), xml 0.96 and 0.97 (4, 9), and nci, osdb,
  samba and x-ray 0.97 to 1.00 at some levels. Output is larger on some files: nci up to
  4.6% (level 5), xml 2.9% (level 5), samba 2.5% (level 2), reymont 1.2% (level 2), x-ray
  0.7-1.0% (1, 4-9), and under 0.5% on the others (`raw.tsv`).
- Small bodies against libdeflate: behind at 1 KiB (0.93 and 0.99 times at levels 1 and
  6) and at level 6 on 8 and 64 KiB (0.73 and 0.61 times).

The run was made on this change before it was committed (`commit` in `machine.txt` is
the main it was made on); the code measured is the code in the pull request.
