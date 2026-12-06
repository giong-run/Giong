# QUIC interop results

The `QUIC interop` workflow on PR #723 (head da176df), 2026-12-04: the interop runner at
`RUNNER_COMMIT` with Docker Engine 28.5, all of its `onlyTests` cases, giong-quic's endpoint
(`giong-http/examples/qns.rs`) on each QUIC engine against quinn, quiche, ngtcp2 and msquic,
both ways. S succeeded, F failed, U unsupported (one side exits 127, or the peer does not run
the case). Raw logs: the workflow run's artifacts and job logs.

| engine | succeeded | failed | unsupported |
|---|---|---|---|
| native (`GIONG_QUIC_ENGINE=native`) | 146 | 27 | 25 |
| quinn-proto | 139 | 34 | 25 |

Not done by either engine yet: QUIC v2, connection migration to a server's preferred address.
The quinn-proto engine fails retry and keyupdate wherever giong has to start them: the
`GIONG_QUIC_RETRY` and `GIONG_QUIC_KEY_UPDATE_AFTER` settings exist on the native engine only.
Open on the native engine at this run: ECN, NAT rebinding (rebind-port, rebind-addr) except
with quinn, keyupdate as a client against quinn and msquic, handshakeloss and handshakecorruption
against some peers. Since then, ECN (marking only once confirmed, so a client that only downloads
never had a marked packet acknowledged) and handshakeloss (a PTO resent the same old packets
again and again) are fixed; see changelog.d. The keyupdate and rebind failures happen on both
engines whenever giong's endpoint is the client, so they point at the endpoint rather than the
engine; `paths.sh` prints the trace details the runner leaves out.

## Failures that are the peer's

- **quiche server, rebind-port and rebind-addr, giong as client (both engines).** When the
  NAT moves the client while quiche has packets in flight to the old port, those packets are
  lost, and quiche never sends their data again. quiche 0.30.1 keeps loss state per path and
  marks a packet lost only once a later packet of the same path is acknowledged
  (`detect_lost_packets` stops at the path's largest acknowledged packet); after the rebinding
  nothing more goes out on the old path. Its PTO takes the same two oldest packets each time,
  whose data the first probes already delivered, so later probes carry only an ACK. The stream
  stops at the client's flow-control limit with a gap below it, and the client times out.
  Reproduced on loopback with the `cloudflare/quiche-qns` image of 2026-11-27 behind a NAT
  that drops packets still in flight to the old port at a rebinding: both engines, small and
  large windows. Without those in-flight drops the same runs pass.
- **msquic client, rebind-port and rebind-addr, giong as server (both engines).** msquic uses
  zero-length connection IDs, so the runner's trace cannot tell which connection the server's
  packets on the new path belong to.

## native engine

| server ← client | handshake | transfer | longrtt | chacha20 | multiplexing | retry | resumption | zerortt | http3 | blackhole | keyupdate | ecn | amplificationlimit | handshakeloss | transferloss | handshakecorruption | transfercorruption | ipv6 | v2 | rebind-port | rebind-addr | connectionmigration |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| giong-native ← giong-native | S | S | S | S | S | S | S | S | S | S | S | F | S | F | S | S | S | S | U | F | F | U |
| quinn ← giong-native | S | S | S | S | S | S | S | S | S | S | F | F | S | S | S | S | S | S | U | S | S | U |
| quiche ← giong-native | S | S | S | S | S | S | S | S | S | S | S | U | S | S | S | F | S | S | U | F | F | U |
| ngtcp2 ← giong-native | S | S | S | S | S | S | S | S | S | S | S | F | S | S | S | S | S | S | U | F | F | F |
| msquic ← giong-native | S | S | S | S | S | S | S | S | U | S | F | U | S | F | S | F | S | S | U | F | F | U |
| giong-native ← quinn | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-native ← quiche | S | S | S | U | S | S | S | S | S | S | U | U | S | S | S | S | S | S | U | F | F | U |
| giong-native ← ngtcp2 | S | S | S | S | S | S | S | S | S | S | S | F | S | S | S | S | S | S | U | F | F | U |
| giong-native ← msquic | S | S | S | S | S | S | S | S | U | S | S | U | S | F | S | F | S | S | U | F | F | U |

## quinn-proto engine

| server ← client | handshake | transfer | longrtt | chacha20 | multiplexing | retry | resumption | zerortt | http3 | blackhole | keyupdate | ecn | amplificationlimit | handshakeloss | transferloss | handshakecorruption | transfercorruption | ipv6 | v2 | rebind-port | rebind-addr | connectionmigration |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| giong-quinn ← giong-quinn | S | S | S | S | S | F | S | F | S | S | F | S | S | S | S | F | S | S | U | F | F | U |
| quinn ← giong-quinn | S | S | S | S | S | S | S | F | S | S | F | S | S | S | S | S | S | S | U | F | F | U |
| quiche ← giong-quinn | S | S | S | S | S | S | S | S | S | S | S | U | S | S | S | S | S | S | U | F | F | U |
| ngtcp2 ← giong-quinn | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | F | F | F |
| msquic ← giong-quinn | S | S | S | S | S | S | S | F | U | S | F | U | S | S | S | S | S | S | U | F | F | U |
| giong-quinn ← quinn | S | S | S | S | S | F | S | S | S | S | S | S | S | F | S | F | S | S | U | S | S | U |
| giong-quinn ← quiche | S | S | S | U | S | F | S | S | S | S | U | U | S | F | S | F | S | S | U | F | F | U |
| giong-quinn ← ngtcp2 | S | S | S | S | S | F | S | S | S | S | F | S | S | S | S | S | S | S | U | F | F | U |
| giong-quinn ← msquic | S | S | S | S | S | F | S | S | U | S | S | U | S | S | S | S | S | S | U | F | F | U |
