### Added

- **giong-flate** (new crate, not on crates.io yet): deflate, zlib and gzip in safe Rust with
  no dependencies, whole or in steps, with an output limit on every way to decompress
  (decompression bombs are refused with `GIONG-E4203`) and coded errors `GIONG-E4201` to
  `GIONG-E4206`. On the Silesia corpus it beats miniz_oxide, which giong-http and giong-web
  use today, at every level on compression speed (1.03 to 1.25 times) and decompression
  speed (1.08 to 1.34 times); level 1 output is 9.9% smaller, other levels within 0.3%.
  8 KiB JSON bodies compress in 12.4 µs at level 1 against 16.0 µs. Checked against
  miniz_oxide both ways and by two fuzz targets; raw data and losses in
  `bench/results/flate`.
