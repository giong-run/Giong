### Changed

- **giong-cli**: SHA-256 (image layer digests, migration checksums) reads its input in place
  instead of copying it first: `giong image` peaks lower by the size of the layer (29 MiB
  less for a 30 MB input), and hashing is about 20% faster.
- **giong-cli**: the command's sorts share one compiled sort instead of one per kind of list:
  the Linux binary is 113 KB (2.8%) smaller, and the `giong dev` runner's resident memory
  0.14 MB lower.
- **giong-cli**: the prebuilt binaries on GitHub Releases are stripped of their symbol table:
  382 KB (9.5%) smaller on x86-64 Linux. Panic messages keep file and line; `RUST_BACKTRACE=1`
  output loses function names. The embedded crate list for `cargo audit bin` stays.
