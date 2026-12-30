### Fixed

- **giong-quic**: on a path that loses many packets a connection of giong's own engine could be silent
  for up to half a minute, and end with `GIONG-E3603` (timed out). Where the first acknowledgement was
  lost, the one that came a second later was taken for the round trip of the path, so that the probe
  timeout began at three seconds and doubled; and an acknowledgement that was lost later was not sent
  again with a probe. A sample across a timeout now counts only until there is a better one, without
  the time for which the peer held the acknowledgement, which giong now also says for the packets of
  the handshake. No release had this engine as its default.
