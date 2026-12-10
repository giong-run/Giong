### Changed

- **giong-cli**: SHA-256 (image layer digests, migration checksums) reads its input in place
  instead of copying it first: `giong image` peaks lower by the size of the layer (29 MiB
  less for a 30 MB input), and hashing is about 20% faster.
- **giong-cli**: the command's sorts share one compiled sort instead of one per kind of list:
  the Linux binary is 113 KB (2.8%) smaller, and the `giong dev` runner's resident memory
  0.14 MB lower.
