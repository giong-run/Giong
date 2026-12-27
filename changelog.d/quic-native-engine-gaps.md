### Changed

- **giong-quic**: the native engine (`unstable-native-quic`) was read side by side with
  quinn-proto and held to RFC 9000, 9001, 9002, 9221 and 9368 sentence by sentence, and what was
  found wrong is fixed with a test: loss recovery and congestion control, streams, network changes,
  the handshake, key updates, the driver
  ([list](giong-quic/DESIGN.md#6-the-native-engine-against-the-default-one-december-2026)). Its
  sender's CPU no longer grows with what is in flight
  ([measured](bench/results/quic/native-engine-2026-12/README.md)). What it does not meet, or in
  part, stands first in the table of RFC 9000's requirements with their code and tests
  ([table](giong-quic/docs/rfc9000.md)).
- **giong-quic**: `GIONG_QUIC_ENGINE` refuses a value this build has no engine for
  (`GIONG-E3601`) instead of running quinn-proto without a word: `native` needs the
  `unstable-native-quic` feature.
- **giong-quic**: the native engine (`unstable-native-quic`) reads `GIONG_QUIC_RETRY` and
  `GIONG_QUIC_KEY_UPDATE_AFTER` only in a build for the QUIC interop runner
  (`--cfg giong_quic_interop`).

### Fixed

- **giong-quic**: datagrams are never fragmented on the way (RFC 9000, 14), so path MTU
  discovery finds what the path carries; and a batch the interface refuses for its size goes out
  a datagram at a time instead of being lost. Both engines.
- **giong-quic**: the native engine (`unstable-native-quic`) answers as the default one does where
  it did not: `idle_timeout(Duration::ZERO)` is no idle timeout (it closed every connection at
  once), a stream finished twice fails the second time, one that is over has no priority to set, a
  reader that stopped its stream reads the end and not the reset that answers it, an empty write to
  a stream of refused early data fails with `GIONG-E3605`, and a full server has a client give way
  by the same rule.

### Security

- **giong-quic**: on the native engine (`unstable-native-quic`) a client that was let in could pick
  a stateless reset token that swallowed other clients' first packets, have up to twelve times
  what it sent go to an address not validated when its early data came late, and have the server
  remember without a bound what it had sent, by changing its address with every packet. A handshake
  not finished could hold 256 KiB of packets that came too early.
