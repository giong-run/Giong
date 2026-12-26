### Fixed

- **giong**: receives that wait for a buffer while readers hold the whole pool no longer
  search the list of those that wait each time they are woken: 800 sockets that wait and are
  served one buffer at a time take 166 million instructions instead of 608 million.
