### Changed

- **giong-flate** decompresses 1.57 times as fast: 806 MB/s against 514 before over the
  Silesia corpus (one stream, level 6), 1.47 to 2.44 times miniz_oxide's speed on every
  file, and 0.88 times libdeflate's (from 0.59). The decoder now follows libdeflate's
  design in safe Rust: table entries that consume a symbol and its extra bits in one
  step, a branchless 64-bit refill, the next entry looked up ahead, and matches copied 16
  or 32 bytes at a time. `inflate`, `zlib::decompress` and `gzip::decompress` decode
  straight into the result buffer (gzip sizes it from the trailer, held to 1,032 times
  the input), and `Inflate` allocates its 32 KiB window only when a stream is decoded in
  pieces. gzip bodies of 1 KiB to 1 MiB take 22% to 45% less time
  (`bench/results/flate`). No API changed.
