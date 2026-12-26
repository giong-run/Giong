### Fixed

- **giong-http**: under gVisor (GKE Sandbox and others), `write_timeout` cut off clients that read
  slowly but all the time, over HTTPS nearly always and over plain HTTP now and then: gVisor does
  not say how much a client has taken, and reports room in the socket only once some 2 MB have
  gone. The server now counts what a waiting write sends each time it looks
  ([#1242](https://github.com/giong-run/Giong/issues/1242)). The same goes for macOS.
