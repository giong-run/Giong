### Added

- **giong-http**: the HTTP/2 frame code is proven to read and write exactly the frame
  formats of `verify/h2_frame.vest`, whose parsers and serializers
  [Vest](https://github.com/secure-foundations/vest) generates with Verus proofs that they
  round-trip and cannot be fooled by a second encoding: a frame header Gióng writes reads
  back the same, two headers it reads as the same differ at most in the reserved bit, and
  nothing in the frame layer panics or reads past a slice. The shipped code is unchanged
  (byte-identical machine code), with no new dependency; `docs/verus.md` has what is proven
  and the measurements behind keeping Gióng's own code rather than Vest's.
