### Fixed

- **giong**: `UnixDatagram::recv_from` no longer fails with `GIONG-E0017`, and loses the message,
  when a sender adds descriptors to it: they are closed, as with `recv`, and the message
  arrives.
