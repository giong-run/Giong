# giong-web gzip path: giong-flate against miniz_oxide and libdeflate

giong-web's `Compression` used miniz_oxide for every body that `fast-gzip` (libdeflate) does
not take. It now uses giong-flate. This measures the whole gzip path of the middleware, header,
deflate, CRC-32 and trailer, with the test that was written for `fast-gzip`:
`fast_gzip_cpu_profile` in `giong-web/src/middleware/compression.rs`.

## Conditions

- A cloud VM, not bare metal: 4 vCPU Intel Xeon @ 2.30 GHz, Linux 6.18, rustc 1.100.1, the
  test pinned to CPU 2 (`machine.txt`).
- Two builds of the same test, run one after the other:
  - `miniz-oxide.csv`: main at d30e61f5, where the pure Rust path is miniz_oxide.
  - `giong-flate.csv`: the pull request, where it is giong-flate.
- Each build also runs libdeflate (`fast`) in the same process, alternated with the pure Rust
  path (`legacy`) round by round. libdeflate's medians agree between the two runs to within 7%.
- Level 1 (the default). Bodies of 1,400 to 16,384 bytes. `html` is a repeated HTML list
  item with a changing digit. `varied` is random printable bytes, which barely compress.
- Each row: 6 rounds of 10,000 bodies after 250 of warm-up. The table gives the median over
  rounds of the mean wall time per body. CPU time per body (`cpu_us`) agrees with it to
  within 0.5 µs.

Command, once in each checkout:

```sh
GIONG_BENCH_HZ=$(getconf CLK_TCK) taskset -c 2 cargo test -q --release -p giong-web \
  --features fast-gzip --lib fast_gzip_cpu_profile -- --ignored --nocapture | grep gzip_profile
```

Columns of the CSVs: size, corpus, round, backend, iterations, wall µs per body, CPU µs per
body, p50 and p99 ns, and output bytes.

## Results

µs per body; smaller is better.

| body | corpus | miniz_oxide | giong-flate | change | libdeflate | giong-flate / libdeflate | bytes miniz_oxide | bytes giong-flate | bytes libdeflate |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1,400 | html | 11.30 | **6.96** | -38.4% | 5.71 | 1.22x | 221 | 221 | 190 |
| 1,400 | varied | 16.85 | **11.13** | -34.0% | 7.38 | 1.51x | 1,192 | 1,196 | 1,196 |
| 2,700 | html | 14.91 | **8.23** | -44.8% | 6.90 | 1.19x | 345 | 328 | 252 |
| 2,700 | varied | 26.55 | **15.83** | -40.4% | 9.91 | 1.60x | 2,275 | 2,272 | 2,272 |
| 5,000 | html | 20.80 | **10.10** | -51.4% | 8.68 | 1.16x | 559 | 517 | 354 |
| 5,000 | varied | 42.56 | **25.43** | -40.2% | 15.02 | 1.69x | 4,187 | 4,180 | 4,180 |
| 8,192 | html | 28.52 | **13.53** | -52.6% | 11.57 | 1.17x | 833 | 774 | 495 |
| 8,192 | varied | 63.70 | **44.03** | -30.9% | 22.13 | 1.99x | 6,836 | 6,828 | 6,828 |
| 16,384 | html | 50.25 | **20.28** | -59.6% | 18.53 | 1.09x | 1,418 | 1,137 | 842 |
| 16,384 | varied | 118.50 | **104.59** | -11.7% | 49.05 | 2.13x | 13,650 | 13,637 | 13,637 |

- Against miniz_oxide, the code it replaces: 11.7% to 59.6% less time per body at every size
  and on both corpora. The output is the same size or smaller (to 19.8%) everywhere but
  1,400 bytes of `varied`, which is 4 bytes larger (0.3%).
- Against libdeflate (`fast-gzip`), giong-flate loses. On `html` it takes 1.09 to 1.22 times
  as long and its output is 16% to 56% larger. On `varied` it takes 1.51 to 2.13 times as
  long, with the same size. `fast-gzip` therefore keeps its place for bodies up to 16 KiB.
- The service-level numbers in [`../README.md`](../README.md) compare libdeflate with
  miniz_oxide. They were measured on bare metal before this change and were not measured again.
