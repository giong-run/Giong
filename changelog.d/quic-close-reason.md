### Fixed

- giong-quic: the code and reason that a peer closes a connection with are reported even when a
  stateless reset arrives right behind the close, as from a server that has already let go of the
  connection. With both read in one go, the error was `GIONG-E3603`, "reset by peer", and the
  peer's code was lost. The native engine never lost it.
