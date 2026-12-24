### Changed

- **giong-gateway**: `Jobs` no longer takes it that a batch reads nothing from the provider's
  prompt cache. Where the realtime lane with the cache would cost less than such a batch, a
  quarter of the jobs (16 to 1,000) now goes in a first batch, and the rest waits for it and
  takes the lane that cost less. Measured at Anthropic, a batch that read from the cache cost
  less than half of the realtime lane the run would have taken. Only with the feature `jobs`,
  `Backend::batch` and `Model::price`.
