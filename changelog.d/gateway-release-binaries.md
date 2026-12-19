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

- **giong-gateway**: a sealed gateway (`Builder::seal`, new in 1.6.25) that gave up a start of an engine
  and started it again at once was told the engine "is already running" while the one it
  had just had killed was still exiting, and reported that the engine could not be
  started (`GIONG-E4412`). The launch helper now waits for an engine it was told to kill.
  It also keeps the exit of an engine that ends while another start for it is on its way,
  which it dropped, leaving whoever waited for that exit waiting.
- **giong-cli**: the bill of materials attached to a release (`.cdx.json`) lists only the
  crates the command is built from. It also listed crates that another crate of the
  workspace turns on and the command is built without.
