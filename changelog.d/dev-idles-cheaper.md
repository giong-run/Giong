### Fixed

- **giong-cli**: a `giong dev` that waits for a save asks the system one question 40 times a
  second, not five, to learn whether another command wants something of it: 0.12 s of CPU per
  minute on Linux, not 0.15. `giong dev stop` ends that wait at once, instead of being seen up to
  250 ms later.
