### Fixed

- **giong-quic** (`unstable-rustls`): a panic in the application's part of a rustls configuration
  (what chooses the certificate, checks the peer's or says whether a client is asked for one, logs
  secrets or keeps sessions) ends the one connection, with the alert `internal_error`. It ended the
  task that drives the endpoint, and every other connection of it stood still. The error
  (`GIONG-E3602`, `GIONG-E3603`) says on which side the code panicked, and that this is the fault to
  fix.
- **giong-quic**: when the task that drives an endpoint ends with a panic, the connections of the
  endpoint are lost, with an error for whoever waits on one (`GIONG-E3603`, `GIONG-E3602` from
  `connect`), and the endpoint goes on: another task drives it on the same socket after a pause of
  50 ms, and `accept` and `connect` work as before. The peers are not told: one that only waits for
  an answer learns of it when its idle timeout is over. Until now everybody on this side waited for
  good: a server no longer answered on that worker, nor could a client of giong-http send another
  request over HTTP/3.
- **giong-quic**: a waker that the application wrote itself and that panics, or something of the
  application's that panics as it is dropped with its connection, no longer ends the task that
  drives the endpoint. (Two such panics in one drop, as of two owners of bytes in one stream, still
  end the process: Rust aborts it.)
