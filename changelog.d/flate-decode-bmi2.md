### Changed

- **giong-flate** decompresses 3% to 4% faster on x86-64 processors with BMI2 (Haswell and
  later, Zen): the decoder's fast loop has a second copy compiled with BMI2, chosen at run
  time as libdeflate chooses its own. Over the Silesia corpus that is 0.94 to 0.96 times
  libdeflate 1.27's speed, from 0.91 to 0.92, and 0.90 to 1.00 times per file on
  libdeflate's stream; gzip bodies of 1 KiB to 1 MiB take 1% to 9% less time. Both copies
  are the same safe Rust; the call into the BMI2 copy is giong-flate's one `unsafe`
  outside the checksums. No API change
  ([bench/results/flate](../bench/results/flate/README.md)).
