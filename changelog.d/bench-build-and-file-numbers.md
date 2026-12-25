### Fixed

- **Benchmarks**: two published comparisons were not fair and are measured again
  ([docs/BENCHMARKS.md](docs/BENCHMARKS.md#build-time-and-size)). The build comparison of 1.3.0
  (a clean debug build in 7.4 s against 18.8 s, a stripped binary of 1.45 MB against 3.60 MB) had
  axum's side also compile brotli, zstd and all of Tokio. With the same work on both sides and
  giong-web 1.6.37 it is 9.0 s against 12.3 s, a release build takes about as long on both, and
  giong's binary is 5% larger. The file reads given as `tokio::fs` were `read_at` in
  `spawn_blocking`, Tokio's fastest way: 158k a second against giong's 1.21M; a
  `tokio::fs::File` reads 80k.
