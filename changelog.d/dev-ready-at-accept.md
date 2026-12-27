### Changed

- **giong**, **giong-cli**: `giong dev` calls a build ready, and `giong dev wait` returns, some
  160 ms sooner after every save: 82 ms after cargo is done instead of 243 (web template, medians
  on Linux). giong tells `giong dev` when each listener is first asked for connections, so it need
  not look on for 200 ms to see whether the build stays up. Debug builds and the `dev` feature
  only, as the rest of the hand-over. With an older giong, or a listener nobody accepts on, it
  still looks on.
