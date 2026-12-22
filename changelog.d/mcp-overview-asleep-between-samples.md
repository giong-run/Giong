### Fixed

- **giong-mcp**: `overview` no longer reports a worker as blocked inside one poll when it went
  to sleep between two of the watch's samples and looks awake only because a waker has
  cleared its sleeping flag before its thread ran again: time asleep since the last sample
  now counts as the worker moving on, as its ticks and polls do
  ([#1089](https://github.com/giong-run/Giong/issues/1089)).
