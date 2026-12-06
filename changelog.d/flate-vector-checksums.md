### Changed

- **giong-flate** computes CRC-32 (gzip) and Adler-32 (zlib) with the processor's vector
  instructions on x86-64, chosen at run time: CRC-32 by carry-less multiplication
  (VPCLMULQDQ on AVX-512, else PCLMULQDQ) and Adler-32 with AVX512-VNNI, else AVX2; the
  table code stays for other processors. CRC-32 goes from 1.7 to 74-121 GB/s in cache
  and Adler-32 from 4 to 54-113 GB/s (0.81-1.14 and 0.68-1.01 times libdeflate's speed);
  a gzipped 1 MiB JSON body decompresses in 46% less time
  (`bench/results/flate-checksums`). This code, in `src/checksum/simd.rs`, is the one
  part of the crate that uses `unsafe` (each function is compiled for instructions the
  processor is checked for first); it runs under Miri for PCLMULQDQ/AVX2 and AVX-512.
  The AVX-512 code needs Rust 1.89 to build; older compilers build the rest the same.
