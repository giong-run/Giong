### Fixed

- **giong-cli**: `giong dev status` lists a handler's panic once, with its request and its
  `file`:`line`, whichever of the two the dev server read first. The panic hook writes to
  stderr and the request's log line goes to stdout; when the log line was read first (a
  loaded machine), `recent_errors` held two entries for one panic, the first without a
  place.
