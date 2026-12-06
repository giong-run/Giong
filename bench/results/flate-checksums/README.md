# giong-flate's checksums against libdeflate's

CRC-32 (gzip) and Adler-32 (zlib), measured with `bench/flate/src/bin/crcb.rs` and
`gzdec.rs`, on a cloud VM: 4 vCPU Intel Xeon @ 2.30 GHz with AVX-512, VPCLMULQDQ and
AVX512-VNNI, Linux 6.18, Rust 1.100.1, one thread pinned to CPU 2 (`machine.txt`).
libdeflate 1.26 (through libdeflater) picks its fastest code for this processor, as
giong-flate does.

```sh
cd bench/flate
cargo build --release
taskset -c 2 target/release/crcb            # checksums.tsv
ALIGN=0 taskset -c 2 target/release/crcb    # checksums-line-start.tsv
ALIGN=5 taskset -c 2 target/release/crcb    # checksums-5-past-line.tsv
taskset -c 2 target/release/gzdec silesia   # gzip-bodies*.tsv (corpus: bench/flate.sh fetches it)
```

GB/s over the same buffer, the fastest of 15 rounds of 64 MiB each. The allocator put
the buffer 16 bytes past a 64-byte line (`checksums.tsv`); `ALIGN` moves it.

| size | CRC-32 before | CRC-32 now | libdeflate | Adler-32 before | Adler-32 now | libdeflate |
|---|---|---|---|---|---|---|
| 64 B | 3.35 | **15.82** | 13.88 | 4.63 | 9.88 | **11.33** |
| 1 KiB | 1.75 | 74.23 | **92.13** | 3.95 | 54.42 | **80.43** |
| 4 KiB | 1.71 | 106.14 | **112.24** | 3.95 | 94.47 | **112.06** |
| 16 KiB | 1.73 | 121.51 | **125.05** | 4.03 | **112.99** | 111.91 |
| 1 MiB | 1.71 | 120.48 | **127.92** | 4.03 | 110.11 | **122.45** |
| 16 MiB (memory) | 1.69 | **29.16** | 28.85 | 3.92 | 28.29 | **28.83** |

- Before (`checksums-main.tsv`): slice-by-8 tables for CRC-32 and 16 lanes for Adler-32,
  1.7 and 4 GB/s whatever the size.
- Now: CRC-32 folds 512 bytes a round on eight AVX-512 registers with VPCLMULQDQ, its
  loads aligned to the 64-byte line from 2 KiB on, and the last bytes that do not fill 16
  folded in by byte shuffles instead of the table. Adler-32 takes four chunks of 64 bytes
  a round with `vpsadbw` and `vpdpbusd`, its first chunk the bytes up to the line.
  Processors without AVX-512 get PCLMULQDQ (128 bytes a round) and AVX2 (64 bytes); the
  table code stays for others and for other architectures.
- CRC-32 is 0.81 to 1.14 times libdeflate's speed, Adler-32 0.68 to 1.01 times, the
  same or closer at other alignments (`checksums-line-start.tsv`,
  `checksums-5-past-line.tsv`).

## Where giong-flate loses

- Below 4 KiB: CRC-32 at 0.81 to 0.87 times libdeflate's speed (1 and 2 KiB), Adler-32
  at 0.68 to 0.87 (64 B to 2 KiB); the fixed cost of reducing the registers at the end
  weighs more on short buffers.
- In cache, at 1 MiB: CRC-32 0.94 times, Adler-32 0.87 to 0.92.
- Built by a compiler older than Rust 1.89, which cannot compile the AVX-512 code
  (`checksums-rust-1.85.tsv`, the same processor): CRC-32 reaches 32 GB/s (PCLMULQDQ, 0.26
  to 0.34 times libdeflate's AVX-512 code in cache) and Adler-32 49 GB/s (AVX2, 0.37 to
  0.53 times). That is also roughly what a processor without AVX-512 gets; it was not
  measured on one.

## gzip bodies decompressed whole

`gzip::decompress` against libdeflate's `gzip_decompress`, bodies made by libdeflate at
level 6, µs per body (fastest of 5 rounds). The CRC is checked over the whole output, so
it is a large part of each body's time.

| body | main | this change | this change and #765 (the new decoder) | libdeflate |
|---|---|---|---|---|
| JSON, 1 KiB | 4.38 | 3.35 | 2.10 | **1.70** |
| JSON, 1 MiB | 1,162.82 | 630.85 | 398.05 | **318.13** |
| dickens, 1 MiB | 2,665.38 | 2,059.26 | 1,361.88 | **1,195.18** |
| mozilla, 64 KiB | 173.93 | 144.11 | 72.77 | **56.51** |
| x-ray, 1 MiB | 4,035.20 | 3,450.79 | 2,366.63 | **1,999.11** |
| xml, 1 MiB | 1,249.89 | 687.05 | 394.00 | **311.91** |

With the new decoder, every body takes 1.04 to 1.31 times libdeflate's time, from 1.98
to 3.89 times on main (`gzip-bodies-with-new-decoder.tsv`, `gzip-bodies-main.tsv`). The
`main` column is from `bench/results/flate/gzip-bodies-main.tsv` (same VM, same day).
