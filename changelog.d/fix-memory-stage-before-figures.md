### Fixed

- **giong**: the stage that `Handle::memory` tells never comes with figures older than those
  that led to it. A call at the moment the memory thread published a reading could return
  `Refuse` with the use and limit of the reading before, at the very first one with
  `used: 0` ([#1215](https://github.com/giong-run/giong/issues/1215)).
