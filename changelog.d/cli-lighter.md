### Changed

- **giong-cli**: SHA-256 (image layer digests, migration checksums) reads its input in place
  instead of copying it first: `giong image` peaks lower by the size of the layer (29 MiB
  less for a 30 MB input), and hashing is about 20% faster.
