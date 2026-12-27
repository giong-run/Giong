### Fixed

- **giong**: on Windows, a DNS lookup no longer fails or asks its server twice when Windows refuses
  the query's new UDP socket a port for a moment (`WSAENOBUFS`, a few lookups in a million on
  a busy machine): the port is asked for again.
