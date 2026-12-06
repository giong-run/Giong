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
run on main before the decoder was rewritten (748c635), on the same VM in the same hour;
`raw-main.tsv` and `small-main.txt` are `raw.tsv` and `small.txt` run on main before the
compressor was rewritten (cb1cf4b), on the same VM right after this run.

## Silesia, all twelve files (211,938,580 bytes)

Ratio is compressed bytes over input bytes (lower is better); speeds are MB/s of
uncompressed data, the summed time over all files. Each library decompresses its own
stream.

| level | ratio: giong-flate | miniz_oxide | libdeflate | compress: giong-flate | miniz_oxide | libdeflate | decompress: giong-flate | miniz_oxide | libdeflate |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 0.3724 | 0.4133 | **0.3468** | 232.7 | 208.0 | **253.3** | 661.2 | 343.4 | **985.7** |
| 2 | 0.3390 | 0.3521 | **0.3353** | 145.7 | 129.2 | **194.0** | 713.3 | 413.9 | **996.1** |
| 3 | **0.3256** | 0.3314 | 0.3311 | 110.0 | 78.8 | **178.0** | 754.5 | 455.5 | **1013.8** |
| 4 | **0.3208** | 0.3289 | 0.3278 | 103.5 | 76.2 | **166.1** | 701.0 | 449.2 | **1025.7** |
| 5 | **0.3196** | 0.3253 | 0.3216 | 95.7 | 58.6 | **138.2** | 718.5 | 457.3 | **1010.4** |
| 6 | 0.3187 | 0.3213 | **0.3185** | 88.6 | 32.5 | **112.4** | 706.1 | 464.1 | **1027.6** |
| 7 | **0.3167** | 0.3205 | 0.3168 | 63.9 | 25.7 | **81.5** | 725.6 | 470.8 | **1033.4** |
| 8 | 0.3152 | 0.3201 | **0.3150** | 43.8 | 20.2 | **49.5** | 719.2 | 475.3 | **1014.2** |
| 9 | 0.3150 | 0.3199 | **0.3148** | 36.0 | 18.3 | **39.9** | 739.2 | 481.8 | **1014.2** |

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
| miniz_oxide's stream, now (`decode-6.tsv`) | **814** | 472 | 924 | **0.88** |
| libdeflate's stream, now (`decode-6-libdeflate-stream.tsv`) | **723** | 455 | 849 | **0.85** |

- 1.58 times as fast as before on the corpus, and 1.47 to 2.38 times miniz_oxide's speed
  on every file (`decode-6.tsv`); before, samba decoded at 0.92 times miniz_oxide's speed.
- Every file and level of `raw.tsv` decompresses faster than miniz_oxide's.

### Where giong-flate loses

- libdeflate still decompresses faster: 0.84 to 0.93 times its speed per file on
  miniz_oxide's stream, and 0.70 to 0.93 times on libdeflate's own (samba 0.70, nci
  0.74). What is left is mostly bounds checks and registers spilled to the
  stack in the match path: on xml, the fast loop takes about 6.6 instructions per output
  byte where libdeflate's takes 3.7 (callgrind).

## gzip bodies decompressed whole (`gzip-bodies.tsv`)

What an HTTP client or server does with a gzipped body: `gzip::decompress` against
libdeflate's `gzip_decompress`, which is told the size from the gzip trailer. Bodies made
by libdeflate at level 6. µs per body, the fastest of 5 rounds.

| body | 1 KiB before | 1 KiB now | 1 KiB libdeflate | 64 KiB before | 64 KiB now | 64 KiB libdeflate | 1 MiB before | 1 MiB now | 1 MiB libdeflate |
|---|---|---|---|---|---|---|---|---|---|
| JSON | 4.38 | 2.57 | **1.70** | 70.03 | 53.87 | **18.53** | 1,162.82 | 899.63 | **319.51** |
| dickens | 5.76 | 3.58 | **2.78** | 160.80 | 110.73 | **62.33** | 2,665.38 | 1,856.21 | **1,208.54** |
| mozilla | 2.35 | 1.50 | **0.97** | 173.93 | 115.20 | **55.41** | 2,957.55 | 1,949.19 | **1,186.78** |
| x-ray | 8.14 | 4.68 | **3.47** | 246.89 | 177.90 | **114.87** | 4,035.20 | 2,929.14 | **2,053.50** |
| xml | 5.19 | 3.23 | **2.33** | 64.44 | 51.07 | **15.88** | 1,249.89 | 914.88 | **322.89** |

- 21% to 43% less time per body than before. The output is decoded straight into one
  buffer sized from the gzip trailer (held to 1,032 times the input, the most deflate
  can expand, so a false trailer cannot make it allocate more).
- Still 1.29 to 3.22 times libdeflate's time. Most of what is left is the CRC-32 check,
  which giong-flate computes here with tables at about 1.6 GB/s where libdeflate uses
  carry-less multiplication; on highly compressible bodies (JSON, xml) the CRC is most of
  the time. The checksum change (`bench/results/flate-checksums`) is measured apart.

## Small JSON bodies, reused compressor (`small.txt`)

What a web server does for each response: µs per body, smaller is better. libdeflate is
one reused compressor and one call per body, as giong-web's `fast-gzip` uses it.

| level | body | giong-flate before | giong-flate now | miniz_oxide | libdeflate | size before | size now | miniz_oxide size | libdeflate size |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 1 KiB | 5.65 µs | **3.85 µs** | 8.01 µs | 5.27 µs | 238 B | **238 B** | 244 B | 240 B |
| 1 | 8 KiB | 11.96 µs | **10.32 µs** | 14.71 µs | 12.69 µs | 1,252 B | 1,252 B | 1,315 B | **1,238 B** |
| 1 | 64 KiB | 63.32 µs | **64.73 µs** | 72.38 µs | 80.22 µs | 8,874 B | 8,874 B | 9,760 B | **8,380 B** |
| 6 | 1 KiB | 7.84 µs | 9.04 µs | 10.85 µs | **7.99 µs** | 233 B | **229 B** | 234 B | **229 B** |
| 6 | 8 KiB | 40.41 µs | 39.09 µs | 66.15 µs | **29.09 µs** | 1,208 B | **1,163 B** | 1,207 B | 1,164 B |
| 6 | 64 KiB | 510.41 µs | 381.27 µs | 641.13 µs | **312.69 µs** | 7,958 B | **7,912 B** | 7,939 B | 7,913 B |

## Compression before and after (`raw-main.tsv` against `raw.tsv`)

Levels 2-9 now use libdeflate's match finder (`giong-flate/src/deflate.rs`): 16-bit
positions in tables of 256 KiB, lowered by 32 KiB as the window slides; a 3-byte and a
4-byte hash head; chains of 16-bit links. And its block heuristics: a block ends where
the kinds of literal and match seen change, and the shortest match worth taking follows
from how many distinct bytes the block holds. Greedy parsing at levels 2-3, lazy at 4-7,
lazy with two steps at 8-9. Level 1 keeps its two-slot bucket table. Safe Rust.

Silesia as a whole, giong-flate alone; MB/s of uncompressed data:

| level | ratio before | ratio now | compress before | compress now | now / before |
|---|---|---|---|---|---|
| 1 | 0.3724 | 0.3724 | 237.6 | 234.5 | 0.99 |
| 2 | 0.3531 | **0.3390** | 150.5 | 147.7 | 0.98 |
| 3 | 0.3310 | **0.3256** | 90.0 | **110.0** | 1.22 |
| 4 | 0.3271 | **0.3208** | 77.3 | **103.5** | 1.34 |
| 5 | 0.3259 | **0.3196** | 61.6 | **95.7** | 1.55 |
| 6 | 0.3211 | **0.3187** | 36.9 | **88.6** | 2.40 |
| 7 | 0.3203 | **0.3167** | 29.4 | **63.9** | 2.17 |
| 8 | 0.3198 | **0.3152** | 24.9 | **43.8** | 1.76 |
| 9 | 0.3194 | **0.3150** | 19.7 | **36.0** | 1.82 |

Levels 1 and 2 are the fastest of two more rounds each, alternated
(`levels-1-2-{new,main}-{1,2}.tsv`); the others are from `raw.tsv` and `raw-main.tsv`.

Levels 6, 8 and 9 use libdeflate's settings for the same level: the output is within
0.06% of libdeflate's size, at 0.79, 0.88 and 0.90 times its speed. Levels 3, 4, 5 and 7
search deeper than libdeflate's level of the same number (smaller output, slower), and
level 2 does not add the positions inside a match longer than 16 bytes to the tables.

A reused compressor (`Deflate::reset`) clears the table slots it wrote one by one after a
body of up to 1 KiB, and fills the tables after a longer one: a slot is a store to a line
out of cache, and clearing 8 KiB worth slot by slot took an 8 KiB JSON body at level 6
from 37 to 54 µs. `small.txt` was run after that change, on commit 7b11e48.

## Compression: where giong-flate loses

- Against main (before this change): level 1 at 0.99 times the speed (its search is
  unchanged; per file 0.97 to 1.03, the same output), level 2 at 0.98 times (4.0%
  smaller output). Per file at level 2: x-ray 0.92 times and 1.1% larger, mozilla 0.94, ooffice 0.96, samba, xml and webster 0.98. x-ray is 1.6%
  larger at level 3 (main hashed three bytes there), reymont and xml 1.1% larger at level
  6 (and 3.5 and 2.3 times as fast). A 1 KiB JSON body at level 6 takes 9.04 µs instead
  of 7.84 (4 bytes smaller).
- Against libdeflate: slower at every level over the corpus (0.62 to 0.92 times its
  speed; per file 0.56 to 1.40), and larger output at level 1 (7.4%) and level 2 (1.1%).
  Small bodies at level 6: 0.88, 0.74 and 0.82 times its speed at 1, 8 and 64 KiB.
- Against miniz_oxide, per file: mr compresses at 0.87 times its speed at level 1 (as
  before), dickens at 0.996 at level 2; x-ray is 1.0% larger at level 1 and 0.1-0.9% at
  levels 2, 3, 6 and 7, reymont 1.1% and xml 1.5% larger at level 6 (`raw.tsv`). Over the
  corpus giong-flate is smaller and faster at every level.

`machine.txt` names the commit of the run: this branch with main's decoder merged in,
before the reset change.
