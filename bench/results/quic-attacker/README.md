# QUIC-Attacker's frame probes against giong-quic

"QUIC-Attacker" (USENIX Security 2026) tested QUIC libraries with frames that are valid
one by one and wrong where they stand, sent by TLS-Attacker's QUIC stack, which shares no
code with any of the libraries. It found crashes in Neqo, Cloudflare's quiche and LSQUIC,
and libraries that acted on frames in Initial packets (Kwik; XQUIC, CVE-2026-6328). Its
three families of probes:

- **P**: one payload split over two frames (the ClientHello, the client's Finished, an
  HTTP/3 request), the frames in one packet, in two packets of one datagram, or in two
  datagrams. A server must put the pieces together.
- **F**: a frame type the packet type does not allow (RFC 9000, table 3), beside the
  normal payload. A server must close with PROTOCOL_VIOLATION and not act on the frame.
- **S**: STOP_SENDING or RESET_STREAM with a STREAM frame for the same stream, in either
  order, in one packet or two; and a STREAM frame on a stream whose lower-numbered streams
  were never used. None is an error; a server must not crash or close.

This folder is a run of those probes against giong-http's HTTP/3 server on both of
giong-quic's engines (quinn-proto, the default, and the native one), 2026-12-12, `main` at
1.6.19 (`1d5bbea`), Linux 6.18 on a 4-vCPU virtual machine, OpenJDK 21.

## What was run, and what was not

The paper's own suite is a separate artifact that this run did not have. `Probes.java` is
written from the paper's description of the three families, against the same tool at the
same version (TLS-Attacker 7.8.0, in which the authors published their QUIC work), and goes
further where it was cheap: every frame type the tool can build that table 3 forbids (14
types, before and after the CRYPTO frame, three ways of packing, in Initial and in Handshake
packets), and five stream frames that must end the connection (X1 to X5). It is not the
paper's suite, and a probe the paper has and this file lacks was not run.

TLS-Attacker 7.8.0 needed three small changes to run at all from a plain client
configuration (`tls-attacker-7.8.0.patch`): the first Initial had no destination connection
ID, the 0-RTT keys were derived from a cipher suite that is unset without a session
ticket, and frames configured beside a CRYPTO frame were sent in a later packet instead of
the same one.

After every probe a fresh connection makes a plain HTTP/3 request, to see that the server
still answers. Nothing is retransmitted, so each probe is sent once.

`run.sh` builds everything and repeats the run (about 15 minutes after the builds).

## Results

Both engines gave the same outcome on every one of the 196 probes
([quinn.tsv](quinn.tsv), [native.tsv](native.tsv), one line per probe).

| Probes | Count | Outcome on both engines |
|---|---|---|
| B0: a plain handshake and request | 1 | answered |
| P1 to P7, P9: a payload in two frames | 8 | handshake completed, request answered |
| P8: two 1-RTT packets in one datagram | 1 | no answer, no close: a short-header packet has no length, so the datagram is one packet that does not authenticate, and it is dropped (RFC 9000, 12.2) |
| F: a forbidden frame in an Initial packet | 84 | closed with PROTOCOL_VIOLATION, all 84 |
| F: a forbidden frame in a Handshake packet, in the packet of the Finished or before it | 56 | closed with PROTOCOL_VIOLATION, all 56 |
| F: a forbidden frame in a Handshake packet of its own after the Finished | 28 | not readable: the server has discarded its Handshake keys by then (RFC 9001, 4.9.2), so the packet is dropped and the handshake stands. The frame handling for this case is covered by the unit test below, not by this run |
| F: NEW_TOKEN or HANDSHAKE_DONE from the client in a 1-RTT packet | 4 | closed with PROTOCOL_VIOLATION |
| S1 to S8: STOP_SENDING or RESET_STREAM with a STREAM frame for one stream | 8 | no close; the server ends its side of the stream |
| S9: stream 8 with streams 0 and 4 never used | 1 | answered |
| X1: RESET_STREAM with a final size below the data sent | 1 | FINAL_SIZE_ERROR |
| X2 to X4: a STREAM, STOP_SENDING or MAX_STREAM_DATA frame for a stream only the server may open | 3 | STREAM_STATE_ERROR |
| X5: a STREAM frame past the stream limit | 1 | STREAM_LIMIT_ERROR |

Neither server process ended or printed a panic, and the request after each probe was
answered 196 times of 196 on each engine.

The columns of the two files: probe, what it sends, packing (`same_packet`, `coalesced`:
one packet per frame in one datagram, `datagrams`: one datagram per packet), the outcome
RFC 9000 asks for, whether HANDSHAKE_DONE arrived, whether stream data came back, whether
the server sent RESET_STREAM or STOP_SENDING, the error of its CONNECTION_CLOSE and the
reason phrase, an exception inside the tool, and whether the next connection was answered.

## What stays in the tests

The native engine keeps these probes as tests that run with every change, on the frames
themselves (no Java): `frames_the_packet_type_forbids_quic_attacker` and
`stream_frames_in_conflicting_orders_quic_attacker` in
[`giong-quic/src/native/conn/tests/attacks.rs`](../../../giong-quic/src/native/conn/tests/attacks.rs),
listed in [docs/ATTACKS.md](../../../docs/ATTACKS.md). The default engine is quinn-proto,
which the paper tested itself (Quinn 0.10.4: no deviation, no crash).

## What this does not show

One client, one machine, the loopback interface, each probe once. Two other fuzzers of
QUIC state machines published in 2026, MerCuriuzz (NDSS) and Q3Fuzz (DSN), were not run.
