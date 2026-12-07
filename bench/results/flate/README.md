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
are the same three benchmarks run on main before the BMI2 fast loop (6a8702b), on the
same VM right after.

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
| 1 | 0.3724 | 0.4133 | **0.3468** | 227.0 | 197.5 | **253.5** | 808.1 | 325.3 | **1057.4** |
| 2 | 0.3390 | 0.3521 | **0.3353** | 138.5 | 122.6 | **193.9** | 812.5 | 403.1 | **1086.0** |
| 3 | **0.3256** | 0.3314 | 0.3311 | 105.5 | 76.0 | **175.3** | 827.4 | 437.7 | **1096.7** |
| 4 | **0.3208** | 0.3289 | 0.3278 | 99.3 | 72.3 | **163.7** | 842.3 | 434.4 | **1087.3** |
| 5 | **0.3196** | 0.3253 | 0.3216 | 91.1 | 55.6 | **140.1** | 831.4 | 438.0 | **1089.1** |
| 6 | 0.3187 | 0.3213 | **0.3185** | 84.0 | 31.2 | **126.9** | 853.7 | 446.9 | **1120.7** |
| 7 | **0.3167** | 0.3205 | 0.3168 | 61.4 | 24.2 | **104.0** | 854.2 | 455.4 | **1121.0** |
| 8 | 0.3152 | 0.3201 | **0.3150** | 41.6 | 19.3 | **70.3** | 829.1 | 453.2 | **1084.4** |
| 9 | 0.3150 | 0.3199 | **0.3148** | 33.8 | 17.2 | **60.5** | 819.4 | 451.8 | **1093.9** |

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
code. The fast loop is compiled twice on x86-64: plain, and with BMI2 (`shlx`, `shrx`,
`bzhi`), which takes over after the processor says it has BMI1 and BMI2, as libdeflate
does. Both are the same safe Rust; the one `unsafe` is the call into the BMI2 copy.

The same stream (level 6) decoded by all three, alternated, fastest of 25 runs, MB/s.
`inflate` does not know the size; libdeflate is given it.

| | giong-flate | miniz_oxide | libdeflate 1.27 | giong-flate / libdeflate |
|---|---|---|---|---|
| miniz_oxide's stream, main (`decode-6-main.tsv`) | 882 | 454 | 967 | 0.91 |
| miniz_oxide's stream, BMI2 (`decode-6.tsv`) | **909** | 454 | 967 | **0.94** |
| libdeflate's stream, main (`decode-6-libdeflate-stream-main.tsv`) | 851 | 435 | 920 | 0.92 |
| libdeflate's stream, BMI2 (`decode-6-libdeflate-stream.tsv`) | **886** | 443 | 926 | **0.96** |

- On libdeflate's stream every file is between 0.90 (nci) and 1.00 (dickens, webster)
  times libdeflate's speed; on main they were between 0.87 and 0.98. Before libdeflate
  1.27's table layout came in (#797), main was at 0.77 times over the corpus.
- On mozilla the BMI2 fast loop runs 485 million instructions against 548 million for
  the plain one and 427 million for libdeflate's (callgrind).
- 1.58 to 3.07 times miniz_oxide's speed on every file.

### Where giong-flate loses

- libdeflate 1.27 still decompresses a little faster: 0.94 to 0.96 times its speed over
  the corpus, per file 0.90 to 1.00 on its own stream (samba and xml 0.93, mozilla
  and ooffice 0.94). What is left is values spilled to the stack in the match path and the
  bounds checks of safe Rust.
- nci on miniz_oxide's stream: 0.73 times libdeflate's speed (main 0.71). It inflates
  10.7 times, more than the 8 times `inflate` reserves first, and the growth zeroes room
  that is never used; decoded into a buffer of the right size, as libdeflate is, it runs
  at about 0.9 times.
- Processors without BMI2 (x86-64 before Haswell, and every other architecture) run the
  plain loop: about 0.92 times libdeflate's speed on this VM.
- The table builder takes 29.9 million instructions on mozilla against 25.8 million in
  libdeflate's.

## gzip bodies decompressed whole (`gzip-bodies.tsv`)

What an HTTP client or server does with a gzipped body: `gzip::decompress` against
libdeflate's `gzip_decompress`, which is told the size from the gzip trailer. Bodies made
by libdeflate at level 6. µs per body, the fastest of 5 rounds.

| body | size | main | now | libdeflate 1.27 | now / main | now / libdeflate |
|---|---|---|---|---|---|---|
| JSON | 1 KiB | 1.96 | 1.95 | 1.59 | 0.99 | 1.23 |
| JSON | 8 KiB | 4.67 | 4.54 | 3.78 | 0.97 | 1.20 |
| JSON | 64 KiB | 18.81 | 17.50 | 16.76 | 0.93 | 1.04 |
| JSON | 1 MiB | 278.78 | 268.25 | 253.17 | 0.96 | 1.06 |
| dickens | 1 KiB | 2.96 | 2.94 | 2.82 | 0.99 | 1.04 |
| dickens | 8 KiB | 9.55 | 9.15 | 8.40 | 0.96 | 1.09 |
| dickens | 64 KiB | 60.85 | 55.21 | 49.14 | 0.91 | 1.12 |
| dickens | 1 MiB | 1,030.66 | 933.87 | 948.81 | 0.91 | 0.98 |
| mozilla | 1 KiB | 1.04 | 1.00 | 1.03 | 0.96 | 0.97 |
| mozilla | 8 KiB | 9.39 | 9.11 | 8.30 | 0.97 | 1.10 |
| mozilla | 64 KiB | 75.01 | 70.26 | 53.66 | 0.94 | 1.31 |
| mozilla | 1 MiB | 1,408.69 | 1,347.49 | 1,195.52 | 0.96 | 1.13 |
| x-ray | 1 KiB | 4.00 | 3.83 | 3.77 | 0.96 | 1.02 |
| x-ray | 8 KiB | 15.66 | 15.34 | 13.43 | 0.98 | 1.14 |
| x-ray | 64 KiB | 133.27 | 126.74 | 114.64 | 0.95 | 1.11 |
| x-ray | 1 MiB | 2,263.99 | 2,110.38 | 2,084.82 | 0.93 | 1.01 |
| xml | 1 KiB | 2.79 | 2.69 | 2.29 | 0.96 | 1.17 |
| xml | 8 KiB | 5.05 | 4.83 | 4.47 | 0.96 | 1.08 |
| xml | 64 KiB | 18.59 | 18.21 | 16.08 | 0.98 | 1.13 |
| xml | 1 MiB | 312.00 | 310.25 | 265.82 | 0.99 | 1.17 |

- Every body takes less time than on main: 0.91 to 0.99 times main's time. dickens at 1
  MiB and mozilla at 1 KiB now take less time than libdeflate's (0.98 and 0.97 times).
- The others take 1.01 to 1.31 times libdeflate 1.27's time. On the smallest bodies the difference is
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
