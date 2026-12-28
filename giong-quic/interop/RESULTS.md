# QUIC interop results

The `QUIC interop` workflow on PR #1232 (head 0367f5ba, run 51927728813), 2026-12-26: the
interop runner at upstream commit 6eefc1c (the copy in `scripts/interop/quic-interop-runner`)
with Docker Engine and Wireshark, all of its `onlyTests` cases, giong-quic's endpoint
(`giong-http/examples/qns.rs`) on each QUIC engine against quinn, quiche, ngtcp2 and msquic,
both ways. S succeeded, F failed, U unsupported (one side exits 127, or the peer does not run
the case). Raw logs: the workflow run's job logs.

| engine | succeeded | failed | unsupported |
|---|---|---|---|
| native (`GIONG_QUIC_ENGINE=native`) | 169 | 4 | 25 |
| quinn-proto | 157 | 16 | 25 |

The run before, on PR #756 (2026-12-06), had 169/4/25 and 151/22/25. Three of the native
engine's four failures then succeed now: rebind-port and rebind-addr against quiche's server
(below), and zerortt with msquic's client. The fourth, connectionmigration against ngtcp2's
server, needs what Gióng's client does not do yet (below).

The native engine's three others are handshakeloss (msquic's client; quiche's server) and
handshakecorruption (quinn's client), which succeeded on 2026-12-06. Each of these cases is 50
handshakes in a row over a path that loses or spoils 30% of the datagrams both ways, and fails
if a single one does. In all three one connection ran into a time limit: msquic's client gave
up after 17 s without an answer, quinn's and Gióng's after their idle timeout. How often that
is to be expected, from 5,000 handshakes for each pair of engines on a simulated path that
loses as much ([`handshake/lossy.txt`](../../bench/results/quic/native-engine-2026-12/handshake/lossy.txt)):

| server ← client | lost in threes: given up | mean time | one at a time: given up | mean time |
|---|---|---|---|---|
| native ← native | 5 | 0.71 s | 0 | 0.90 s |
| native ← quinn-proto | 25 | 0.86 s | 24 | 1.25 s |
| quinn-proto ← native | 25 | 1.41 s | 6 | 1.23 s |
| quinn-proto ← quinn-proto | 58 | 1.61 s | 19 | 1.53 s |

So a case of 50 with quinn's client fails about one time in four or more whoever serves it. In that
run the native engine did worse than quinn-proto as the server of quinn-proto's client with single
losses: over 25,000 handshakes 154 were given up, with quinn-proto's server 109. In the traces of
those the client's Finished was lost while its acknowledgment of the server's flight arrived, so
the server had nothing left to send; the client's first probe had the Finished again, its second
one, 6 s later and more, had 1-RTT packets only, which a server cannot read before the Finished.
Such packets make the server ask for the Finished since then, with a probe that acknowledges what
did come: 95 of the 25,000 are given up. The table is from after that.

Not done by either engine yet: QUIC v2, connection migration to a server's preferred address.
The quinn-proto engine fails retry wherever giong is the server (`GIONG_QUIC_RETRY` exists on
the native engine only) and zerortt wherever giong is the client ("Client sent too much data
in 1-RTT packets": 6-20 KB in 1-RTT for 10 KB in 0-RTT). Its other failures are handshake loss
and corruption, and NAT rebinding against ngtcp2.

## Failures that are the peer's

- **quiche server, rebind-port and rebind-addr, giong as client (both engines), now and then.**
  Failed on 2026-12-06, succeeded on 2026-12-26. When the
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
| quiche ← giong-native | S | S | S | S | S | S | S | S | S | S | S | U | S | F | S | S | S | S | U | S | S | U |
| ngtcp2 ← giong-native | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | F |
| msquic ← giong-native | S | S | S | S | S | S | S | S | U | S | S | U | S | S | S | S | S | S | U | S | S | U |
| giong-native ← quinn | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | F | S | S | U | S | S | U |
| giong-native ← quiche | S | S | S | U | S | S | S | S | S | S | U | U | S | S | S | S | S | S | U | S | S | U |
| giong-native ← ngtcp2 | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-native ← msquic | S | S | S | S | S | S | S | S | U | S | S | U | S | F | S | S | S | S | U | S | S | U |

## quinn-proto engine

| server ← client | handshake | transfer | longrtt | chacha20 | multiplexing | retry | resumption | zerortt | http3 | blackhole | keyupdate | ecn | amplificationlimit | handshakeloss | transferloss | handshakecorruption | transfercorruption | ipv6 | v2 | rebind-port | rebind-addr | connectionmigration |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| giong-quinn ← giong-quinn | S | S | S | S | S | F | S | F | S | S | S | S | S | F | S | S | S | S | U | S | S | U |
| quinn ← giong-quinn | S | S | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| quiche ← giong-quinn | S | S | S | S | S | S | S | F | S | S | S | U | S | F | S | S | S | S | U | S | S | U |
| ngtcp2 ← giong-quinn | S | S | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | U | F | F | F |
| msquic ← giong-quinn | S | S | S | S | S | S | S | F | U | S | S | U | S | S | S | S | S | S | U | S | S | U |
| giong-quinn ← quinn | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-quinn ← quiche | S | S | S | U | S | F | S | S | S | S | U | U | S | S | S | S | S | S | U | S | S | U |
| giong-quinn ← ngtcp2 | S | S | S | S | S | F | S | S | S | S | S | S | S | S | S | S | S | S | U | S | S | U |
| giong-quinn ← msquic | S | S | S | S | S | F | S | S | U | S | S | U | S | S | S | F | S | S | U | S | S | U |
