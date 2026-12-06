### Changed

- **giong-flate** compresses 1.2 to 2.4 times as fast at levels 3-9 over the Silesia
  corpus (level 6: 88.6 MB/s against 36.9 before), with 0.8% to 1.9% smaller output, and
  writes 4% less at level 2 (at 0.98 times the speed). Levels 2-9 now use libdeflate's
  match finder (16-bit positions, 3-byte and 4-byte hash heads, chains of 16-bit links)
  and its block heuristics (blocks end where the data changes, and the shortest match
  worth taking follows from how many distinct bytes a block holds), in safe Rust. At
  levels 6, 8 and 9, which use libdeflate's settings, the output is within 0.06% of
  libdeflate's size at 0.79 to 0.90 times its speed. Through a reused compressor
  (`Deflate::reset`), an 8 KiB JSON body at level 6 takes 39 µs instead of 40 and a
  64 KiB one 381 instead of 510; a 1 KiB one takes 9.0 µs instead of 7.8
  (`bench/results/flate`, with every loss). No API changed.
