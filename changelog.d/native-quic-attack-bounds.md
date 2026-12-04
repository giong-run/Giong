### Security

- **giong-quic** (native engine, `unstable-native-quic`): four bounds found by the new
  known-attack tests (`giong-quic/src/native/conn/tests/attacks.rs`, `docs/ATTACKS.md`), none
  in a released default:
  - Out-of-order stream and CRYPTO data is kept as joined ranges of received bytes, at most
    1,024 gaps per stream; past that the connection closes with `INTERNAL_ERROR`, as in
    quinn-proto's fix for RUSTSEC-2026-0185 and RUSTSEC-2026-0341. Before, 6-byte pieces with
    1-byte gaps across the 8 MiB connection window made one connection hold 201 MB and spend
    34.6 s of CPU; now it is refused after 1,025 pieces, 92 KB and 0.3 ms. Joining ranges copies
    the smaller side and finding them is logarithmic, so no order of pieces costs a scan. An
    8 MiB transfer runs 5.9% fewer instructions.
  - Each queued DATAGRAM counts its place in the queue against `datagram_buffer`, so empty
    ones are not free (RUSTSEC-2026-0342): 10 million empty DATAGRAM frames held 537 MB, now
    133 KB.
  - A stream has at most one `Readable` and one `Writable` event waiting, and MAX_DATA or
    MAX_STREAM_DATA that raises nothing wakes no one: 4 million empty STREAM frames queued
    168 MB of events, now 1 KB.
  - STREAM_DATA_BLOCKED naming a stream past the limit closes with `STREAM_LIMIT_ERROR`, and
    on a send-only stream with `STREAM_STATE_ERROR` (RFC 9000, 4.6 and 19.13).
