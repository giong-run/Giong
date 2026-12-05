### Changed

- **giong-http** (client), **giong-grpc** and **giong-web** compress and decompress with
  giong-flate, Gióng's own deflate, instead of miniz_oxide. miniz_oxide is no longer a
  dependency of any of them; it stays only as a referee in their tests.
  - giong-web's `Compression`: 12% to 60% less time per gzipped body than with miniz_oxide,
    output the same size or smaller except 4 bytes (0.3%) on a 1,400-byte body that barely
    compresses (`bench/results/web-fast-gzip/giong-flate`). `fast-gzip` (libdeflate) is
    still faster for the bodies it takes, by 9% to 53%.
  - giong-http's client checks the Adler-32 trailer of a `Content-Encoding: deflate` (zlib)
    body and refuses a body whose trailer is wrong or cut short.
  - giong-grpc refuses a gzip message with bytes after the end of its deflate stream.
