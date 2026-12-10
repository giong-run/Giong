### Fixed

- **giong-cli**: `giong env check` no longer asks to add `GIONG_RECORD_*` keys to
  `.env.example`: they hold the secrets of recorded requests for `giong record replay`, which
  the service never reads and others should not be told to set.
