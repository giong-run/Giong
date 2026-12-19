### Added

- **giong-gateway**: a release carries the `giong-gateway` command built for Linux (static
  musl, x86_64 and aarch64), macOS (aarch64 and x86_64) and Windows (x86_64), each with a
  checksum, a CycloneDX bill of materials and GitHub artifact attestations (build
  provenance and the bill of materials), as the `giong` command has. Its build is
  repeatable: the release job builds it twice, from two directories, and ships it only if
  both binaries are the same bytes, and `scripts/build-gateway.sh` on the tag gives anyone
  with the same compilers the binary in the archive. `giong-gateway/third-party.txt` names
  the eleven crates from outside this repository that are compiled in (the TLS stack); CI
  fails a pull request that adds one without naming it.

### Fixed

- **giong-cli**: the bill of materials attached to a release (`.cdx.json`) lists only the
  crates the command is built from. It also listed crates that another crate of the
  workspace turns on and the command is built without.
