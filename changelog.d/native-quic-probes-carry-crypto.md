### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), both probes of a probe
  timeout during the handshake carry the unacknowledged CRYPTO data, where the second was a
  bare PING (RFC 9002, 6.2.4). Through 30% loss both ways (2000 seeded runs of a small
  request), p99 time to the response drops from 8 s to 5 s and the slowest from 88 s to 27 s.
  msquic's server, given only the PING, answered from the client's own Destination
  Connection ID before sending its ServerHello from another, which the interop runner counted
  as two handshakes.
