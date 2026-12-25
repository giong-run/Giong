# giong-flate

deflate ([RFC 1951](https://www.rfc-editor.org/rfc/rfc1951)), zlib
([RFC 1950](https://www.rfc-editor.org/rfc/rfc1950)) and gzip
([RFC 1952](https://www.rfc-editor.org/rfc/rfc1952)) for [giong](https://github.com/giong-run/Giong):
compression and decompression in safe Rust, with no dependencies. The one exception is the
checksums' vector code (`src/checksum/simd.rs`): CRC-32 by carry-less multiplication
(PCLMULQDQ, or VPCLMULQDQ on AVX-512) and Adler-32 with AVX2 or AVX512-VNNI, chosen at
run time on x86-64 processors that have the instructions, with the table code everywhere
else; and the call into a copy of the decoder's fast loop compiled for BMI2, the same safe
Rust, made only after the processor said it has BMI2 (as libdeflate does). The rest of the
crate is `#![deny(unsafe_code)]`.

It is written to replace miniz_oxide in giong-http and giong-web.

## Use

```rust
// Whole buffers.
let body = br#"{"items": [1, 2, 3], "more": [1, 2, 3]}"#.repeat(20);
let gz = giong_flate::gzip::compress(&body, 6);
let back = giong_flate::gzip::decompress(&gz, 1 << 20)?; // at most 1 MiB out
assert_eq!(back, body);

// In steps: input and output in pieces of any size, one state per stream.
let mut d = giong_flate::Inflate::new();
let mut out = [0u8; 4096];
let step = d.decompress(&packed[..n], &mut out)?;
// step.read bytes of input used, step.written bytes of output made;
// pass what was not read again with the next piece.
```

| Item | What it is |
|---|---|
| `deflate`, `inflate` | a whole raw deflate stream at once |
| `Deflate`, `Inflate` | the same in steps; `reset` reuses them, so a server keeps one per connection and allocates nothing per response once its output buffer has grown |
| `gzip`, `zlib` | the same with headers and checksums; `gzip::Decoder` reads members joined one after another |
| `Crc32`, `Adler32` | the checksums on their own |

Levels are zlib's: 0 stores, 1 is the fastest, 6 the usual balance, 9 the smallest. Each
block is written as dynamic Huffman, fixed Huffman or stored, whichever is smallest.

## Limits and errors

Every way to decompress takes a limit on the output, so a small input that expands to
gigabytes (a decompression bomb) is refused instead of filling memory. Errors carry a code,
what is wrong and where:

| Code | Kind | Meaning |
|---|---|---|
| [GIONG-E4201](../docs/errors/E4201.md) | `Damaged` | the stream breaks the format |
| [GIONG-E4202](../docs/errors/E4202.md) | `Truncated` | the stream ends early |
| [GIONG-E4203](../docs/errors/E4203.md) | `TooLarge` | the output would pass the limit |
| [GIONG-E4204](../docs/errors/E4204.md) | `Checksum` | the zlib or gzip checksum or length does not match |
| [GIONG-E4205](../docs/errors/E4205.md) | `Header` | the zlib or gzip header is not valid |
| [GIONG-E4206](../docs/errors/E4206.md) | `TrailingData` | bytes follow the end of the stream |

## Measured against miniz_oxide

Silesia corpus, one thread, from [`bench/flate.sh`](../bench/flate.sh) (raw data and every
loss in [bench/results/flate](../bench/results/flate/README.md)):

| | giong-flate | miniz_oxide |
|---|---|---|
| level 1: size, compression speed | **37.2%**, **233 MB/s** | 41.3%, 208 MB/s |
| level 6: size, compression speed | **31.87%**, **88.6 MB/s** | 32.13%, 32.5 MB/s |
| level 9: size, compression speed | **31.50%**, **36.0 MB/s** | 31.99%, 18.3 MB/s |
| decompression, same stream | **909 MB/s** | 454 MB/s |
| 8 KiB JSON body, level 1 / level 6 | **10.3 / 39.1 µs** | 14.7 / 66.2 µs |

Compression rows are from 2026-12-06, the decompression row from 2026-12-07.

It is not the fastest: libdeflate 1.27 (C) compresses 1.1 to 1.8 times as fast over the
corpus. It decompresses 1.04 to 1.06 times as fast when each allocates its output (967
against 909 MB/s on the same stream), and about 1.3 times as fast into a buffer it reuses.
Both the decoder and, from level 2, the compressor follow libdeflate's design, in safe
Rust (the decoder's fast loop has a BMI2 copy, as libdeflate's does); at levels 6, 8 and 9
the output is within 0.06% of libdeflate's size. Where giong-flate loses to miniz_oxide,
per file: mr compresses at 0.87 times its speed at level 1, and x-ray, reymont and xml are
up to 1.5% larger at some levels.

## How it is checked

- Against miniz_oxide both ways (`tests/differential.rs`): every level of giong-flate read
  by miniz_oxide, miniz_oxide's streams read by giong-flate, input and output cut into
  pieces of every size, and damaged streams that one accepts and the other refuses.
- Two fuzz targets (`fuzz/`): `decode` (against miniz_oxide, input in small pieces) and
  `round_trip` (every level, read back by both).
- The checksums' vector code against the table code at every length around its block
  sizes, from every alignment and starting value, and in pieces (`checksum` tests); under
  Miri too, compiled for PCLMULQDQ and AVX2 (`scripts/check.sh miri`).
