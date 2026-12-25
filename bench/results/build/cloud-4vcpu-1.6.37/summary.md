# Build time, disk and binary size: giong-web 1.6.37 against axum

`bench/build.sh 3` on a 4-vCPU cloud VM, Rust 1.100 (default linker, rust-lld), 2026-12-25.
The same three-route JSON service with the same layers (request ids, a log line per request,
gzip, a 10 s timeout): giong-web 1.6.37 from crates.io (`bench/build-giong`) against axum 0.8 +
tokio 1.55 + tower-http 0.7 (`bench/build-axum`), crates fetched before timing. Mean of three
rounds. One VM, so read the times as ±10%; sizes are exact.

Both sides build only what the service uses: tower-http has `compression-gzip`, because gzip is
what giong-web's `Compression` does, and tokio has `macros`, `net`, `rt-multi-thread` and
`signal`. The run before this one ([cloud-4vcpu](../cloud-4vcpu/summary.md)) used
`compression-full` and `full`, so axum's side also built brotli and zstd.

| | giong-web | axum + tokio + tower-http | giong against axum |
|---|---|---|---|
| Crates in the build (normal dependencies and the app, `cargo tree -e normal`) | **14** | 72 | 5.1× fewer |
| Clean debug build | **9.0 s** | 12.3 s | 27% shorter |
| Rebuild after `touch src/main.rs` | 0.29 s | 0.37 s | |
| Rebuild after a one-line edit | 0.59 s | 0.65 s | within the noise |
| `target/` after a debug build | **210 MB** | 302 MB | 30% smaller |
| Debug binary | 37.2 MB | 36.4 MB | |
| `debug = "line-tables-only"`: clean / edit / `target/` | 8.2 s / 0.44 s / 144 MB | 11.7 s / 0.49 s / 236 MB | |
| Clean release build (default release profile) | 16.4 s | 18.1 s | 10% shorter, within the noise |
| Release rebuild after an edit | 2.8 s | 2.9 s | |
| `target/` after a release build | 71 MB | 145 MB | |
| Release binary, stripped | 1.96 MB | **1.86 MB** | 5% larger |
| `opt-level = "s"`, `panic = "abort"`, stripped | 1.42 MB | 1.39 MB | 3% larger |

A larger service has not been measured.
