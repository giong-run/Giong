### Changed

- **giong-flate** decompresses at 0.92 times the speed of libdeflate 1.27 over the Silesia
  corpus (one stream, level 6), against 0.77 to 0.80 before: 1.15 to 1.19 times as fast,
  measured against libdeflate in the same run, and 0.86 to 0.99 times libdeflate's speed
  per file on its own stream. The decoder takes libdeflate
  1.27's table layout: one entry holds two literals, or a literal and a short length, when
  their codes fit in its 12 bits together; a block gets those entries only when it has
  room to gain from them. gzip bodies of 8 KiB to 1 MiB take up to 33% less time, and 1
  KiB bodies the same or less. Safe Rust, no API change
  ([bench/results/flate](../bench/results/flate/README.md)).
