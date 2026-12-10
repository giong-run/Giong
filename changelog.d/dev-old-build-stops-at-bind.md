### Fixed

- **giong-cli**: with the sockets `giong dev` hands down, the old build kept taking new
  connections for the 200 ms in which `giong dev` watches a new build after it binds, so
  clients got old code after the new code had already answered: 8,914 such responses over
  20 saves with 16 clients looping on a `giong new` project, against 20 now (in 2 of the
  20 saves; `bench/results/dev-loop`). The old build is now told to stop accepting as soon
  as the new one binds; it still finishes what it took, the 200 ms watch for a build that
  binds and then fails is unchanged, and no request failed in either run. Without the
  hand-off, `giong dev` also sees the old build exit within 5 ms instead of 20 ms before it
  starts the new one.
