### Fixed

- **giong**: `mpsc::bounded` with thousands of senders waiting for room no longer searches
  the line for each one that gives up or gets its turn, with the channel locked: the work
  for a crowd of them grew with the square of their number.
