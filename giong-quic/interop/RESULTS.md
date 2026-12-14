# QUIC interop results

The `QUIC interop` workflow on PR #756 (head 92500d7, run 47622458263), 2026-12-06: the
interop runner at upstream commit 6eefc1c (now the copy in
`scripts/interop/quic-interop-runner`) with Docker Engine 28.5 and Wireshark 4.6, all of its
`onlyTests` cases, giong-quic's endpoint (`giong-http/examples/qns.rs`) on each QUIC engine
against quinn, quiche, ngtcp2 and msquic, both ways. S succeeded, F failed, U unsupported (one
side exits 127, or the peer does not run the case). Raw logs: the workflow run's job logs.

| engine | succeeded | failed | unsupported |
|---|---|---|---|
| native (`GIONG_QUIC_ENGINE=native`) | 169 | 4 | 25 |
| quinn-proto | 151 | 22 | 25 |

The native engine went from 146 succeeded at the first run (PR #723, 2026-12-04) to 160 (PR
#749) and 169 here. Its four failures: rebind-port and rebind-addr against quiche's server and
connectionmigration against ngtcp2's are the peers' (below). The fourth is open: zerortt with
msquic's client against Gióng's server. msquic sends 5,147 bytes in 1-RTT packets where the
runner allows 5,000 (half of 40 file names of 250 bytes), the same in two runs; against the
quinn-proto engine it sends 3,784. All 40 requests do go in 0-RTT (10,684 bytes either way),
so the rest is ACKs and control frames, or 0-RTT data sent again.

Not done by either engine yet: QUIC v2, connection migration to a server's preferred address.
The quinn-proto engine fails retry wherever giong is the server (`GIONG_QUIC_RETRY` exists on
the native engine only) and zerortt wherever giong is the client ("Client sent too much data
in 1-RTT packets": 6-20 KB in 1-RTT for 10 KB in 0-RTT). Its other failures, handshake loss
and corruption and NAT rebinding against ngtcp2, are what this PR and the ones before it fixed
in the native engine; the quinn-proto engine stays as it was.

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
- **ngtcp2 server, rebind-port, a slow client.** The sim's rebindings follow a fixed seed;
  at 21 s it moves the client to port 745. ngtcp2's example server drops every datagram from a
  source port below 1024 (and 1900, 5353, 11211, 20800, 27015: `util::prohibited_port` in
  `examples/util.cc`), so a client still downloading then is cut off. Gióng's endpoint used
  16 KiB stream windows in this test case (TESTCASE=transfer, one 10 MB file) and was still
  downloading; with 128 KiB it is done before then.
- **ngtcp2 server, connectionmigration, giong as client.** The test needs the client to move
  to the server's preferred address (RFC 9000, 9.6), which Gióng's client does not do yet.

Traces are read with Wireshark 4.6 from its PPA: Ubuntu 24.04's 4.2 decrypted none of
ngtcp2's 1-RTT packets, and could not tell which connection msquic's client (zero-length
connection IDs) used on a new path, so those runs failed the runner's trace checks.

## native engine

| server ← client | handshake | transfer | longrtt | chacha20 | multiplexing | retry | resumption | zerortt | http3 | blackhole | keyupdate | ecn | amplificationlimit | handshakeloss | transferloss | handshakecorruption | transfercorruption | ipv6 | v2 | rebind-port | rebind-addr | connectionmigration |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| giong-native ← giong-native | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| quinn ← giong-native | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| quiche ← giong-native | S | S | S | S | S | S | S | S | S | S | S | U | S | S | S | S | S | S | U | F | F | U |
| ngtcp2 ← giong-native | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | F |
| msquic ← giong-native | S | S | S | S | S | S | S | S | U | S | S | U | S | S | S | S | S | S | U | S | S | U |
| giong-native ← quinn | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-native ← quiche | S | S | S | U | S | S | S | S | S | S | U | U | S | S | S | S | S | S | U | S | S | U |
| giong-native ← ngtcp2 | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-native ← msquic | S | S | S | S | S | S | S | F | U | S | S | U | S | S | S | S | S | S | U | S | S | U |

## quinn-proto engine

| server ← client | handshake | transfer | longrtt | chacha20 | multiplexing | retry | resumption | zerortt | http3 | blackhole | keyupdate | ecn | amplificationlimit | handshakeloss | transferloss | handshakecorruption | transfercorruption | ipv6 | v2 | rebind-port | rebind-addr | connectionmigration |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| giong-quinn ← giong-quinn | S | S | S | S | S | F | S | F | S | S | S | S | S | F | S | F | S | S | U | S | S | U |
| quinn ← giong-quinn | S | S | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| quiche ← giong-quinn | S | S | S | S | S | S | S | F | S | S | S | U | S | S | S | S | S | S | U | F | F | U |
| ngtcp2 ← giong-quinn | S | S | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | U | F | F | F |
| msquic ← giong-quinn | S | S | S | S | S | S | S | F | U | S | S | U | S | F | S | S | S | S | U | S | S | U |
| giong-quinn ← quinn | S | S | S | S | S | F | S | S | S | S | S | S | S | F | S | S | S | S | U | S | S | U |
| giong-quinn ← quiche | S | S | S | U | S | F | S | S | S | S | U | U | S | F | S | F | S | S | U | F | S | U |
| giong-quinn ← ngtcp2 | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-quinn ← msquic | S | S | S | S | S | F | S | S | U | S | S | U | S | S | S | S | S | S | U | S | S | U |
