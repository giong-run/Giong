# giong-flate against miniz_oxide and libdeflate

Produced by `bench/flate.sh` (method in its header) on a cloud VM: 4 vCPU Intel Xeon
@ 2.30 GHz, Linux 6.18, one thread pinned to CPU 2 (`machine.txt`). miniz_oxide 0.9 is
the Rust deflate giong-flate replaced; libdeflate (through libdeflater) is written in C
and the fastest deflate there is. Since 2026-12-07 the benchmarks use libdeflate 1.27,
whose decoder is about a fifth faster than 1.26's.

Files of the latest run (2026-12-07, libdeflate 1.27, Rust 1.97): `raw.tsv` (each
Silesia file, library and level), `totals.tsv` (the corpus as a whole), `decode-6.tsv`
and `decode-6-libdeflate-stream.tsv` (decompression alone), `gzip-bodies.tsv` (gzip
bodies decompressed whole), `small.txt` (small JSON bodies compressed).
`decode-6-main.tsv`, `decode-6-libdeflate-stream-main.tsv` and `gzip-bodies-main.tsv`
are the same three benchmarks run on main before the change to libdeflate 1.27's tables
(f1dd6b0), on the same VM right after.

Files of the compressor's run (2026-12-06, libdeflate 1.26, Rust 1.100.1):
`raw-2026-12-06.tsv` and `small-2026-12-06.txt`, with `raw-main.tsv` and
`small-main.txt`, the same run on main before the compressor was rewritten (cb1cf4b), on
the same VM right after.

## Silesia, all twelve files (211,938,580 bytes)

Ratio is compressed bytes over input bytes (lower is better); speeds are MB/s of
uncompressed data, the summed time over all files. Each library decompresses its own
stream (`totals.tsv`, 2026-12-07).

| level | ratio: giong-flate | miniz_oxide | libdeflate | compress: giong-flate | miniz_oxide | libdeflate | decompress: giong-flate | miniz_oxide | libdeflate |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 0.3724 | 0.4133 | **0.3468** | 226.6 | 195.7 | **249.0** | 778.0 | 324.6 | **1036.8** |
| 2 | 0.3390 | 0.3521 | **0.3353** | 137.3 | 121.6 | **192.3** | 775.6 | 397.8 | **1065.7** |
| 3 | **0.3256** | 0.3314 | 0.3311 | 103.2 | 75.2 | **174.0** | 809.1 | 435.8 | **1076.1** |
| 4 | **0.3208** | 0.3289 | 0.3278 | 98.4 | 73.1 | **164.6** | 800.1 | 437.1 | **1100.8** |
| 5 | **0.3196** | 0.3253 | 0.3216 | 90.2 | 55.2 | **142.9** | 811.1 | 447.1 | **1118.4** |
| 6 | 0.3187 | 0.3213 | **0.3185** | 85.0 | 30.8 | **127.9** | 816.2 | 450.1 | **1108.2** |
| 7 | **0.3167** | 0.3205 | 0.3168 | 60.5 | 23.8 | **103.7** | 804.0 | 457.7 | **1126.9** |
| 8 | 0.3152 | 0.3201 | **0.3150** | 40.2 | 19.1 | **70.9** | 802.7 | 453.7 | **1111.9** |
| 9 | 0.3150 | 0.3199 | **0.3148** | 33.1 | 17.1 | **60.1** | 803.3 | 455.4 | **1098.1** |

The compressor is the same as in the 2026-12-06 run further down: miniz_oxide and
giong-flate compress 3% to 8% slower in this run than in that one, the VM's noise from
one day to the next, with the same output.

## Decompression

The decoder follows libdeflate's design (`giong-flate/src/inflate.rs`): table entries
that say how many bits to drop, extra bits included; a bit buffer refilled with one
unaligned read and no branch; the next entry looked up before a match is copied; and, for
whole buffers, output written straight into the result instead of through a 32 KiB
window. Since 2026-12-07 it also has libdeflate 1.27's table layout: the literal and
length table is 12 bits wide, and one entry holds two literals, or a literal and a length
of up to 130, when their codes fit in it together, so a run of literals takes half the
lookups and the last literal before a match comes with the length. Those entries make the
table slower to build, so a block gets them only when at least 8 KiB of room is left and
there are at most an eighth as many of them as bytes of room (libdeflate's rule is the
8 KiB alone). Up to three entries are taken per refill, the input is a slice that each
refill moves on, matches are copied 16 bytes at a time (8 under a distance of 16, a
repeated 16-byte pattern under 8), and the table builder has a copy for each kind of
code. It is safe Rust.

The same stream (level 6) decoded by all three, alternated, fastest of 25 runs, MB/s.
`inflate` does not know the size; libdeflate is given it.

| | giong-flate | miniz_oxide | libdeflate 1.27 | giong-flate / libdeflate |
|---|---|---|---|---|
| miniz_oxide's stream, main (`decode-6-main.tsv`) | 789 | 448 | 991 | 0.80 |
| miniz_oxide's stream, now (`decode-6.tsv`) | **859** | 450 | 937 | **0.92** |
| libdeflate's stream, main (`decode-6-libdeflate-stream-main.tsv`) | 719 | 441 | 933 | 0.77 |
| libdeflate's stream, now (`decode-6-libdeflate-stream.tsv`) | **850** | 442 | 920 | **0.92** |

- The VM ran about 5% slower during the run of this branch than during main's (libdeflate
  991 and 937 MB/s on the same stream), so the ratio to libdeflate is the fairer
  comparison: from 0.80 to 0.92 on miniz_oxide's stream and from 0.77 to 0.92 on
  libdeflate's, 1.15 and 1.19 times as fast.
- On libdeflate's stream every file is between 0.86 (xml) and 0.99 (sao) times
  libdeflate's speed; on main they were between 0.59 (samba) and 0.90.
- 1.53 to 2.81 times miniz_oxide's speed on every file.

### Where giong-flate loses

- libdeflate 1.27 still decompresses faster: 0.92 times its speed over the corpus, per
  file 0.86 to 0.99. On mozilla, a third of the corpus's time, giong-flate's fast loop
  runs 548 million instructions against 427 million in libdeflate's (callgrind); the
  difference is mostly the extra-bits extractions and the refill, which libdeflate does
  with BMI2 (`bzhi`, `shrx`, `shlx`) after a runtime CPU check, and values spilled to the
  stack. Built
  with BMI2 for the whole crate (`-C target-feature=+bmi2`), giong-flate reaches about
  0.96 times libdeflate's speed; that would need a runtime dispatch, which takes an
  `unsafe` call, and the decoder has none.
- nci on miniz_oxide's stream: 0.69 times libdeflate's speed (main 0.66). It inflates
  10.7 times, more than the 8 times `inflate` reserves first, and the growth zeroes room
  that is never used; decoded into a buffer of the right size, as libdeflate is, it runs
  at about 0.9 times.
- The table builder takes 29.9 million instructions on mozilla against 25.8 million in
  libdeflate's.

## gzip bodies decompressed whole (`gzip-bodies.tsv`)

What an HTTP client or server does with a gzipped body: `gzip::decompress` against
libdeflate's `gzip_decompress`, which is told the size from the gzip trailer. Bodies made
by libdeflate at level 6. µs per body, the fastest of 5 rounds.

| body | size | main | now | libdeflate 1.27 | now / main | now / libdeflate |
|---|---|---|---|---|---|---|
| JSON | 1 KiB | 2.20 | 1.98 | 1.66 | 0.90 | 1.19 |
| JSON | 8 KiB | 5.02 | 4.60 | 3.72 | 0.92 | 1.24 |
| JSON | 64 KiB | 24.73 | 18.81 | 16.39 | 0.76 | 1.15 |
| JSON | 1 MiB | 432.62 | 290.44 | 244.75 | 0.67 | 1.19 |
| dickens | 1 KiB | 3.28 | 2.97 | 2.90 | 0.91 | 1.02 |
| dickens | 8 KiB | 12.10 | 9.82 | 8.65 | 0.81 | 1.14 |
| dickens | 64 KiB | 87.60 | 61.82 | 49.37 | 0.71 | 1.25 |
| dickens | 1 MiB | 1,475.21 | 1,011.38 | 929.38 | 0.69 | 1.09 |
| mozilla | 1 KiB | 1.06 | 1.07 | 1.04 | 1.01 | 1.03 |
| mozilla | 8 KiB | 9.85 | 9.45 | 8.35 | 0.96 | 1.13 |
| mozilla | 64 KiB | 89.11 | 74.97 | 54.45 | 0.84 | 1.38 |
| mozilla | 1 MiB | 1,544.35 | 1,357.06 | 1,160.85 | 0.88 | 1.17 |
| x-ray | 1 KiB | 4.44 | 3.95 | 3.86 | 0.89 | 1.02 |
| x-ray | 8 KiB | 18.57 | 15.82 | 13.45 | 0.85 | 1.18 |
| x-ray | 64 KiB | 156.43 | 132.63 | 99.05 | 0.85 | 1.34 |
| x-ray | 1 MiB | 2,578.53 | 2,348.07 | 2,140.15 | 0.91 | 1.10 |
| xml | 1 KiB | 2.88 | 2.83 | 2.28 | 0.98 | 1.24 |
| xml | 8 KiB | 5.12 | 5.13 | 4.45 | 1.00 | 1.15 |
| xml | 64 KiB | 20.58 | 19.12 | 16.47 | 0.93 | 1.16 |
| xml | 1 MiB | 422.62 | 315.23 | 268.90 | 0.75 | 1.17 |

- Every body takes less time than on main or the same: 1 KiB bodies 0.89 to 1.01 times
  main's time (mozilla, 1.06 against 1.07 µs, is within noise), 8 KiB 0.81 to 1.00, 64
  KiB 0.71 to 0.93, 1 MiB 0.67 to 0.91.
- 1.02 to 1.38 times libdeflate 1.27's time. On the smallest bodies the difference is
  the setup: libdeflate's decompressor is made once and reused, `gzip::decompress` makes
  one per call (its tables are 19 KiB).

## Small JSON bodies, reused compressor (`small-2026-12-06.txt`)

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

## Compression before and after (`raw-main.tsv` against `raw-2026-12-06.tsv`)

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
(`levels-1-2-{new,main}-{1,2}.tsv`); the others are from `raw-2026-12-06.tsv` and `raw-main.tsv`.

Levels 6, 8 and 9 use libdeflate's settings for the same level: the output is within
0.06% of libdeflate's size, at 0.79, 0.88 and 0.90 times its speed. Levels 3, 4, 5 and 7
search deeper than libdeflate's level of the same number (smaller output, slower), and
level 2 does not add the positions inside a match longer than 16 bytes to the tables.

A reused compressor (`Deflate::reset`) clears the table slots it wrote one by one after a
body of up to 1 KiB, and fills the tables after a longer one: a slot is a store to a line
out of cache, and clearing 8 KiB worth slot by slot took an 8 KiB JSON body at level 6
from 37 to 54 µs. `small-2026-12-06.txt` was run after that change, on commit 7b11e48.

## Compression: where giong-flate loses

- Against main (before this change): level 1 at 0.99 times the speed (its search is
  unchanged; per file 0.97 to 1.03, the same output), level 2 at 0.98 times (4.0%
  smaller output). Per file at level 2: x-ray 0.92 times and 1.1% larger, mozilla 0.94, ooffice 0.96, samba, xml and webster 0.98. x-ray is 1.6%
  larger at level 3 (main hashed three bytes there), reymont and xml 1.1% larger at level
  6 (and 3.5 and 2.3 times as fast). A 1 KiB JSON body at level 6 takes 9.04 µs instead
  of 7.84 (4 bytes smaller).
- Against libdeflate 1.26 (2026-12-06): slower at every level over the corpus (0.62 to 0.92 times its
  speed; per file 0.56 to 1.40), and larger output at level 1 (7.4%) and level 2 (1.1%).
  Small bodies at level 6: 0.88, 0.74 and 0.82 times its speed at 1, 8 and 64 KiB.
- Against miniz_oxide, per file: mr compresses at 0.87 times its speed at level 1 (as
  before), dickens at 0.996 at level 2; x-ray is 1.0% larger at level 1 and 0.1-0.9% at
  levels 2, 3, 6 and 7, reymont 1.1% and xml 1.5% larger at level 6 (`raw-2026-12-06.tsv`). Over the
  corpus giong-flate is smaller and faster at every level.

The 2026-12-06 run was on 67e65f7d (the compressor's branch with main's decoder merged
in, before the reset change), with Rust 1.100.1.
