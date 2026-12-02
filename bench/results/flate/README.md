# giong-flate against miniz_oxide and libdeflate

Produced by `bench/flate.sh` (method in its header) on a cloud VM: 4 vCPU Intel Xeon
@ 2.30 GHz, Linux 6.18, Rust 1.100.1, one thread pinned to CPU 3 (`machine.txt`).
miniz_oxide 0.9 is what giong-http and giong-web use today; libdeflate 1.26 (through
libdeflater) is giong-web's opt-in `fast-gzip`, written in C.

Files: `raw.tsv` (each Silesia file, library and level), `totals.tsv` (the corpus as a
whole), `decode-6.tsv` (decompression alone), `small.txt` (small JSON bodies).

## Silesia, all twelve files (211,938,580 bytes)

Ratio is compressed bytes over input bytes (lower is better); speeds are MB/s of
uncompressed data, the summed time over all files.

| level | giong-flate ratio | miniz_oxide ratio | giong-flate compress | miniz_oxide compress | giong-flate decompress | miniz_oxide decompress |
|---|---|---|---|---|---|---|
| 1 | **0.3724** | 0.4133 | **221.7** | 192.6 | **416.3** | 311.6 |
| 2 | 0.3531 | **0.3521** | **136.9** | 122.5 | **465.6** | 379.4 |
| 3 | **0.3310** | 0.3314 | **83.3** | 72.6 | **495.0** | 417.4 |
| 4 | **0.3271** | 0.3289 | **73.0** | 70.7 | **469.6** | 411.8 |
| 5 | 0.3259 | **0.3253** | **56.1** | 52.5 | **458.0** | 424.2 |
| 6 | **0.3211** | 0.3213 | **34.3** | 30.5 | **476.7** | 426.0 |
| 7 | **0.3203** | 0.3205 | **26.9** | 23.5 | **479.9** | 433.7 |
| 8 | **0.3198** | 0.3201 | **23.2** | 18.5 | **479.6** | 432.8 |
| 9 | **0.3194** | 0.3199 | **18.1** | 16.6 | **476.0** | 436.2 |

- Level 1 output is 9.9% smaller than miniz_oxide's and 1.15 times as fast to make. It
  keeps two candidates for each hash of four bytes in a 32 KiB table that stays in the L1
  cache, and takes only matches of four bytes or more.
- Levels 3-9: compressed 1.03 to 1.25 times as fast; the same size or smaller (to 0.5%)
  except at level 5.
- Decompression is 1.08 to 1.34 times as fast at every level. Decoding the same stream
  (miniz_oxide's, level 6) with both, alternated: 495 against 417 MB/s, 1.19 times
  (`decode-6.tsv`).
- libdeflate stays well ahead: 1.1 to 3 times giong-flate's compression speed, about 2
  times its decompression speed, and smaller output at levels 1-2 (by 7% and 5%) and 5-9
  (by 0.8-1.5%).

### Where giong-flate loses

- Ratio at level 2 (0.3%) and level 5 (0.2%) over the corpus.
- Compression speed on some files at levels 2-9: dickens 0.83 to 0.96 times
  miniz_oxide's speed (levels 2-9), reymont 0.87 to 0.94 times (3-7, 9), webster 0.90 to
  0.98 times (3, 6, 7, 9), mr 0.73 times at level 5 and 0.93 to 0.98 times at 6, 7 and 9,
  nci 0.94 to 0.99 times (3, 4, 9), xml 0.97 times at 9. The corpus totals are ahead
  because of the other files (sao at level 3 is 1.84 times, nci at 7 is 1.27 times).
- Level 1: mr compresses at 0.92 times miniz_oxide's speed (but 6.7% smaller), and x-ray
  comes out 1% larger.
- x-ray decompresses at 0.94 to 0.96 times miniz_oxide's speed at levels 4-9, samba at
  0.94 and 0.97 times at levels 5 and 9, and sao at 0.99 times at level 2; every other file
  and level is ahead.

## Small JSON bodies, reused compressor (`small.txt`)

What a web server does for each response: µs per body, smaller is better.

| level | body | giong-flate | miniz_oxide | giong-flate size | miniz_oxide size |
|---|---|---|---|---|---|
| 1 | 1 KiB | **6.12 µs** | 9.11 µs | **238 B** | 244 B |
| 1 | 8 KiB | **12.38 µs** | 15.95 µs | **1,252 B** | 1,315 B |
| 1 | 64 KiB | **75.33 µs** | 83.22 µs | **8,874 B** | 9,760 B |
| 6 | 1 KiB | **8.22 µs** | 11.52 µs | **233 B** | 234 B |
| 6 | 8 KiB | **44.23 µs** | 70.69 µs | 1,208 B | **1,207 B** |
| 6 | 64 KiB | **565.43 µs** | 732.36 µs | 7,958 B | **7,939 B** |

1.10 to 1.60 times as fast at every size; level 6 output is within 0.25%.

The run was made on the branch before it was squashed (`commit` in `machine.txt` is the
work-in-progress commit); the code measured is the code in the pull request.
