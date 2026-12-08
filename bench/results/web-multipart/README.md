# giong-web multipart parser vs multer

How fast giong-web's `multipart/form-data` parser (`giong-web/src/multipart.rs`) reads an
upload, against [multer](https://crates.io/crates/multer) 3, the parser axum uses.

The body is one text field and a 100 MiB file of random bytes (so the parser cannot skip
ahead on repeated data), given to both in the same 64 KiB pieces, already in memory. Both
copy each piece of data out once (giong-web into a `Vec<u8>` per `Data` event, multer into
`Bytes`). The time is parsing only: no network, no runtime.

```sh
cd bench/results/web-multipart
RUSTFLAGS="--cfg fuzzing" cargo run --release
```

`--cfg fuzzing` exposes `giong_web::fuzzing::bench_multipart`, which drives the same `Parser`
that `Req::multipart` uses.

| parser | MB/s, median of 7 | spread |
|---|---:|---|
| giong-web | 4,059 | 3,167 to 4,121 |
| multer 3 | 1,720 | 1,378 to 1,733 |

giong-web reads the upload 2.36 times as fast. The difference is mostly the search for the
boundary: giong-web looks for the delimiter's first byte eight bytes at a time and compares
the rest only there. 4-vCPU cloud VM (Intel Xeon @ 2.30GHz), Linux 6.18.44, rustc 1.100.1,
2026-12-08; every run is in [raw.txt](raw.txt).
