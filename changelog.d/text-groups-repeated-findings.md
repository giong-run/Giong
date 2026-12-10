### Changed

- **giong-cli**: in text output, a finding repeated at three places or more (one misplaced
  `use` gave sixteen `E0753` errors, about 300 lines) is shown once in full, followed by
  `The same 15 more times:` and where the others are. The JSON document still lists every
  finding.
