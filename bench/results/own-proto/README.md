# giong-grpc-build's own .proto compiler against protox

`run.sh <main checkout> <branch checkout>` (raw output: [raw.txt](raw.txt)), on the cloud
VM (4 vCPUs), 2026-12-02. Main is b9355bae (protox 0.8); the branch compiles with
`giong-grpc-build/src/compiler`.

The corpus is every `.proto` file of protobuf v21.12 (`src/google/protobuf`, the unit test
files included) and of eleven googleapis directories at c6b8e344: 282 files, each compiled
on its own with its directory as the include path. protox compiles 280; both refuse the
same 2.

| | protox (main) | own compiler | |
|---|---|---|---|
| Descriptors the same as protox's (comments and positions aside) | | 280 of 280 | |
| Compile the corpus, release (mean of 5) | 559 ms | 351 ms | -37% |
| Compile the corpus, debug, as a build script runs (mean of 3) | 2.60 s | 1.95 s | -25% |
| Clean build of giong-grpc-build, dev, `-j4` (mean of 3) | 9.22 s | 5.79 s | -37% |
| Normal dependencies of giong-grpc-build | 28 | 11 | -17 |

The crates that leave the build: protox, protox-parse, prost-reflect, logos,
logos-codegen, logos-derive, miette, miette-derive, thiserror, thiserror-impl, beef, fnv,
lazy_static, regex-syntax, unicode-width, cfg-if and syn 3. prost and prost-types stay:
`Config::generate` takes a `prost_types::FileDescriptorSet`, and the descriptor set the
generated code carries is encoded with prost.

The same check runs as an ignored test:

```text
GIONG_PROTO_CORPUS=<protobuf>/src:<googleapis> \
    cargo test -p giong-grpc-build --lib corpus -- --ignored --nocapture
```
