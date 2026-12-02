### Added

- **giong-postgres**: `COPY`, behind the new `copy` feature (off by default; without it
  nothing of it is compiled). `Client::copy_in` (and `Transaction::copy_in`) starts
  `COPY ... FROM STDIN`: `CopyIn::send` streams the data, buffering at most 256 KiB in front
  of the socket, and `CopyIn::finish` returns the rows copied; a dropped `CopyIn` copies
  nothing and leaves the connection usable. `Client::copy_out` starts `COPY ... TO STDOUT`:
  `CopyOut::chunk` returns the data as it arrives, and the client stops reading from the
  server while 256 KiB wait, so the output is never held whole. SQL that is not one such
  `COPY` is refused before sending (`GIONG-E3011`).
