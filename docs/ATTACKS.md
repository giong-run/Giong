# Known attacks

Every published attack class on HTTP/1.1, HTTP/2, HTTP/3, QUIC, TLS, DNS and database
protocols since 2023 that applies to what Gióng implements, with the test that runs it against
Gióng's own code and the bound that test holds. A new advisory in any of these protocols gets
a line here and a test before it is called handled.

Each test is an attacker that breaks the protocol on purpose, written by hand, and asserts two
costs on the side under attack: the most heap its thread held while the attack ran, and the CPU
time that thread spent. Heap comes from a counting global allocator per thread
([`giong-http/tests/support/attack.rs`](../giong-http/tests/support/attack.rs), shared by every
suite; the QUIC and TLS record suites keep their own thread-local copy), CPU from the thread's
own `/proc/self/task/<tid>/schedstat`, so tests running in parallel do not count. Bounds are for
an optimised build; a debug build gets eight times the CPU bound, and the sanitizers
(ThreadSanitizer, AddressSanitizer) none. Every line printed as `attack cost:` is a measurement
(run with `--nocapture`).

The HTTP/1.1 and HTTP/2 suites report one more number beside the heap: what the worker's driver
moved from its receive pool to the heap because the server's reader fell behind (the `basic`
io_uring tier, kernels without deferred task work, on a worker that was off the CPU; 5.5 MB of
a SETTINGS flood once on a CI runner). That backlog is bounded per worker whatever the
connections do, three pools' worth, and held by `readers_that_stop_reading_hold_a_bounded_amount_of_memory`
in `tests/net.rs`; the HTTP suites allow it up to that bound and keep their own bound for the
rest.

The measured column is from one release run on a 4-vCPU virtual machine (Linux 6.18,
Rust 1.100), 2026-12-04; the rows for the attacks published from June to December 2026 (the
HTTP/2 Bomb, header accordions, RUSTSEC-2026-0676 and 0682) from one on 2026-12-19.

## Running them

```sh
cargo test --release -p giong-http --all-features --test attacks -- --nocapture
cargo test --release -p giong-quic --features unstable-native-quic --lib attacks -- --nocapture
cargo test --release -p giong-tls --lib attacks -- --nocapture
cargo test --release -p giong-tls --test attacks -- --nocapture
cargo test --release -p giong --test attacks_dns -- --nocapture
```

The suites run on Linux only (they read `/proc`). HTTP/3 runs against the default QUIC engine;
`GIONG_QUIC_ENGINE=native` with `--features giong-quic/unstable-native-quic` runs it against
the native one.

## What they found

Nine weaknesses, all fixed in the same change as their test:

| Where | Attack | Before | After |
|---|---|---|---|
| giong-http HTTP/3 | Rapid reset over QUIC: a request cancelled with `STOP_SENDING` kept its handler running to its end | 100 handlers left running per 100 cancelled requests | dropped at once; 5,000 cancels cost 17 ms CPU, 0.5 MB |
| giong-quic native | Gapped stream pieces (RUSTSEC-2026-0185 and 0341 in quinn-proto) | 201 MB and 34.6 s CPU for one connection | refused after 1,025 pieces: 92 KB, 0.3 ms |
| giong-quic native | Empty DATAGRAM frames (RUSTSEC-2026-0342 in quinn-proto) | 537 MB for 10 M frames | 133 KB |
| giong-quic native | One event queued per STREAM / MAX_STREAM_DATA frame | 168 MB for 4 M empty STREAM frames | 1 KB |
| giong-tls records | Key update requests from a peer that never reads | 8.4 MB for 310,000 requests, growing | 66 KB |
| giong DNS | Header record counts sized the decoder (RUSTSEC-2026-0491 in hickory-proto) | 3.2 MB per 30-byte datagram | 31 KB |
| giong-http HTTP/2 and HTTP/3 | The HTTP/2 Bomb and header accordions cut to stay under `max_head_size` on every stream: decoded heads did not count against `max_buffered_request_bytes`, only bodies | 6.5 MB a connection for 13 KB sent, 104 MB for 16 connections, held for `request_timeout` | heads count past 4 KiB each: 73 MB for 16 connections with the default budget of 64 MiB, the streams beyond it refused |
| giong-quic native | PATH_CHALLENGE frames from a peer that acknowledges nothing: each answer a 1,200-byte datagram outside the congestion window, remembered until acknowledged | 200,000 packets tracked, 10.5 MB, 244 MB sent | 22 tracked, 1.3 KB; answers to another address are not tracked |
| giong-quic native | ACK frames that acknowledge nothing new, 280 to a packet, each a pass over every packet in flight | 3.5 s CPU for 2,000 packets with 5,967 in flight | under 0.2 s |

Also fixed on the way: the native QUIC engine ignored STREAM_DATA_BLOCKED for a stream past the
limit (now STREAM_LIMIT_ERROR), and a DNS answer of 4,000 records deduplicated its addresses in
quadratic time (4.1 ms, now 0.7 ms).

## HTTP/1.1

Server: [`giong-http/tests/attacks/h1.rs`](../giong-http/tests/attacks/h1.rs).

| Attack | Published | Test | Bound | Measured |
|---|---|---|---|---|
| Request smuggling: CL.TE, TE.CL, TE.TE, obfuscated `Transfer-Encoding`, duplicate or signed `Content-Length`, bare CR or LF, whitespace before the colon, `Host` games (about 30 cases) | Watchfire 2005; PortSwigger 2019-2025; CVE-2023-25690, CVE-2024-24795 | `request_smuggling_heads` | each refused with its status, connection closed, the hidden request never reaches a handler | all pass |
| Smuggling in chunked bodies: chunk size games, bare LF in chunk lines, framing headers in trailers | CVE-2024-22019 (Node.js); RFC 9112 7.1 | `request_smuggling_in_chunked_bodies` | refused; trailers never reframe | all pass |
| An early response (413, `Expect`) whose unread body would be read as the next request | client-side desync (Kettle, 2022) | `early_responses_do_not_read_the_body_as_a_request` | connection closed after the early answer | pass |
| Slowloris: heads and bodies a byte at a time | Slowloris 2009; CVE-2007-6750 | `slow_heads_and_bodies_slowloris` | closed by `request_timeout` / `min_body_rate`, under 4 s | pass |
| Pipelined requests from a client that never reads | CVE-2019-9517 pattern on HTTP/1.1 | `pipelined_requests_from_a_client_that_does_not_read` | 2 MiB, 2 s CPU | 166 KB, 1.7 ms |
| Header floods: one 1 MiB head, 6,000 fields | oversized header DoS | `header_floods` | 512 KiB, 50 ms | 131 KB; 71 KB, 0.8 ms |
| A file range past the end of the file (across it, from exactly its end, beyond it, an end past `u64::MAX`), after a large response on the same connection | IIS2Bleed, CVE-2026-145705 (HTTP.sys, 2026) | `file_ranges_past_the_end_send_only_the_file_over_http1_iis2bleed` ([`files.rs`](../giong-http/tests/attacks/files.rs)) | only the file's own bytes, then the connection closed | pass |
| A head of 70,000 fields over HTTPS, one TLS record each | CVE-2026-47291 (HTTP.sys, 2026) | `a_head_of_one_field_per_record_http_sys_cve_2026_47291` ([`tests/tls.rs`](../giong-http/tests/tls.rs)) | answered, every field read | pass |

## HTTP/2

Server: [`giong-http/tests/attacks/h2.rs`](../giong-http/tests/attacks/h2.rs), frames written by
hand in [`h2wire.rs`](../giong-http/tests/attacks/h2wire.rs).

| Attack | Published | Test | Bound | Measured |
|---|---|---|---|---|
| Rapid reset: 100,000 HEADERS + RST_STREAM pairs | CVE-2023-44487; h2 RUSTSEC-2023-0034 | `rapid_reset_cve_2023_44487` | GOAWAY `GIONG-E1116`; at most 300 handlers started; 2 MiB, 300 ms | 23 KB, 1.5 ms |
| MadeYouReset: the server made to reset streams itself (WINDOW_UPDATE of 0, DATA after END_STREAM, PRIORITY on itself) | CVE-2025-8671; h2 RUSTSEC-2024-0003 | `made_you_reset_cve_2025_8671` | 2 MiB, 300 ms each | 22 KB / 8 KB / 22 KB, under 0.7 ms |
| CONTINUATION flood of bytes | CVE-2024-27316 and the 2024 family | `continuation_flood_of_bytes_cve_2024_27316` | GOAWAY `GIONG-E1118`; 1 MiB, 100 ms | 164 KB, 12 ms |
| CONTINUATION flood of empty frames | VU#421644 | `continuation_flood_of_empty_frames_vu_421644` | GOAWAY `GIONG-E1117`; 1 MiB, 100 ms | 12 KB, 1.5 ms |
| HPACK bomb: one large entry referenced thousands of times | CVE-2016-6581 (HPACK bomb) | `hpack_bomb` | streams refused, 1 MiB, 300 ms | 115 KB, 6.8 ms |
| HTTP/2 Bomb: 2,000 fields of one byte each on the wire (references to one dynamic-table entry, name `a`, no value) in each of 128 streams on each of 4 connections, behind an initial window of 0 | HTTP/2 Bomb (Calif, June 2026); Envoy CVE-2026-47774, IIS CVE-2026-49160; nginx 1.29.8 `max_headers` | `http2_bomb_of_near_empty_fields_behind_a_zero_window` | every stream answered 431 with END_STREAM when its block ends, no handler started; 1 MiB, 300 ms; 256 KiB held with the connections still open | 193 KB, 31 ms for 1.07 MB sent |
| The same cut to stay under `max_head_size` on every stream (1,980 one-byte fields, or 16 references to one field of 4,000 bytes: 64 KB decoded for 16 bytes), each request then held by a body that never comes or by a window of 0 | HTTP/2 Bomb, adapted; found here | `http2_bomb_just_under_the_head_limit` | the heads, past 4 KiB each, stay within `max_buffered_request_bytes` (4 MiB in the test) and the streams beyond it get REFUSED_STREAM; no handler started for a body awaited; nothing held after `request_timeout` | 4.7 MB for 4 connections of 100 streams (was 26.0 MB: heads did not count) |
| Empty DATA frames | h2 RUSTSEC-2026-0258, CVE-2019-9518 | `empty_data_frames_rustsec_2026_0258` | 1 MiB, 100 ms | 14 KB, 0.7 ms |
| Control frame floods: PING, SETTINGS, PRIORITY, WINDOW_UPDATE, RST_STREAM on closed streams, unknown types | CVE-2019-9512, 9513, 9514, 9515, 9518 | `control_frame_floods_cve_2019_9512_9513_9515` | GOAWAY `GIONG-E1117`; 1 MiB, 100 ms each | 8-34 KB, 1-4 ms |
| PING flood from a client that never reads | CVE-2019-9512 | `ping_flood_from_a_client_that_does_not_read` | 1 MiB, 100 ms | 34 KB, 2.5 ms |
| SETTINGS with thousands of entries | CVE-2019-9515 | `settings_entries_times_open_streams` | 2 MiB, 300 ms | 95 KB, 11 ms |
| Flow-control windows pushed past 2^31-1 (connection, stream, initial window, SETTINGS after WINDOW_UPDATE) | nginx CVE-2026-123007 | `flow_control_windows_past_the_limit_nginx_cve_2026_123007` | FLOW_CONTROL_ERROR `GIONG-E1115` | pass |
| Streams reset with DATA still queued, after the connection window was filled to 2^31-1: credit the streams never spent must not come back | nginx CVE-2026-123007 (the path nginx2root took) | `credit_of_reset_streams_stays_spent_nginx_cve_2026_123007` | the window stays exact: +2 accepted, +1 more FLOW_CONTROL_ERROR | pass |
| A file range past the end of the file, after a large response on another stream | IIS2Bleed, CVE-2026-145705 | `file_ranges_past_the_end_send_only_the_file_over_http2_iis2bleed` ([`files.rs`](../giong-http/tests/attacks/files.rs)) | only the file's own bytes, the stream reset without END_STREAM | pass |
| A negative window opened wide again | RFC 9113 6.9.2 | `a_negative_window_opened_wide_sends_the_response_exactly` | response exact | pass |
| Slow read of large responses | CVE-2019-9511, 9517 | `slow_read_of_large_responses_cve_2019_9511_9517` | 80 MiB for 100 streams of 1 MiB | 8.4 MB, 3.3 ms |
| An initial window of exactly 0, 100 streams of 1 MB on each of 4 connections, then the connections closed | HTTP2Crash (Okta, August 2026; CVE-2026-59762, 59173, 44909, 11897, 13474) | `zero_initial_window_http2crash` | 16 MiB and 500 ms while held, at most 16 handlers started, no body byte sent; the close within 1 MiB and 50 ms, nothing left held | 8.4 MB, 3.7 ms; the close 896 B, 4.1 ms |
| The same, then the client closes its side only and keeps reading | HTTP2Crash | `zero_initial_window_then_a_half_close_http2crash` | the requests that waited run within the same budget (1 MiB more at most, 400 ms), each answer reset once blocked, GOAWAY without an error, closed within 25 s | 9 KB, 22 ms for the 392 handlers left, closed after 23 ms |
| Streams beyond the concurrency limit | RFC 9113 5.1.2 | `streams_beyond_the_concurrency_limit` | refused; 4 MiB | 141 KB |
| Thousands of cookie crumbs (split `cookie` fields) | header-count DoS | `thousands_of_cookie_crumbs` | 1 MiB, 100 ms | 15 KB, 0.2 ms |
| Header table sizes beyond any limit | CVE-2016-1544 class | `header_table_sizes_beyond_any_limit` | 1 MiB | 63 KB |

IIS2Bleed (CVE-2026-145705, December 2026) was an over-read in HTTP.sys: over HTTP/2 and
HTTP/3, a request for two ranges whose first starts at the end of a cached file left a stale
range count, and the extra part was sent from past the end of the file's buffer, so worker
memory (ASP.NET machine keys among it) went out in a `206`. giong-http parses no `Range`
header; a handler gives `Body::file_range` an offset and a length, which may run past the file.
The tests ask for such ranges after a large response of other bytes on the same connection, so
that a reused buffer sent past what a read filled would show, over HTTP/1.1, HTTPS (in
[`tests/tls.rs`](../giong-http/tests/tls.rs)), HTTP/2 and HTTP/3. CVE-2026-47291 in HTTP.sys
(2026) grew an array per TLS record of a head and wrapped its 16-bit capacity after 65,535
records; giong-http keeps a head in one buffer bounded by `max_head_size` whatever the records.

The h2 window integer overflow of nginx CVE-2026-123007 is a WINDOW_UPDATE flood that pushes the
send window past its maximum, after which a subtraction underflows into a heap overflow (fixed in
nginx 1.30.7 and 1.31.9).

## HTTP/3 and QUIC streams

Server: [`giong-http/tests/attacks/h3.rs`](../giong-http/tests/attacks/h3.rs); the attacker is
quinn with frames and QPACK written by hand.

| Attack | Published | Test | Bound | Measured |
|---|---|---|---|---|
| Rapid reset over QUIC: 50 rounds of 100 requests cancelled with STOP_SENDING and RESET_STREAM | CVE-2023-44487 carried over; found here | `rapid_reset_over_quic_streams` | 5,000 handlers started, at most 100 at once; 4 MiB, 2 s | 518 KB, 17 ms (was: handlers ran to their end) |
| MadeYouReset over QUIC | CVE-2025-8671 pattern | `made_you_reset_over_quic_streams` | 4 MiB, 2 s | 449 KB, 0.8 ms |
| QPACK bomb | CVE-2016-6581 class on QPACK | `qpack_bomb` | 2 MiB, 300 ms | 883 KB, 2.7 ms |
| Header accordions: field sections of 65,000 one-byte references each, to one 4,096-byte dynamic-table entry (266 MB if decoded in full) and to static entry 58 (the quic-go shape), 20 sections one after another | header accordions (FoxIO, October 2026); quic-go CVE-2025-64702, quiche CVE-2026-12523 | `qpack_header_accordions_cve_2025_64702` | every section answered 431 once `max_head_size` is passed, while decoding; no handler started; 1 MiB, 500 ms | 376 KB, 7 ms for 1.3 MB sent (native engine: 316 KB, 8 ms) |
| Accordions that stay under `max_head_size`: 100 streams of 15 references and one literal (64 KB decoded for 3 KB), the request body never sent | header accordions, adapted; found here | `accordions_just_under_the_head_limit` | the heads, past 4 KiB each, stay within `max_buffered_request_bytes` (1 MiB in the test) and the other streams get H3_REQUEST_REJECTED; those kept are answered 408 at `request_timeout`; no handler started | 2.05 MB, 17 kept and 83 rejected (was: all 100 kept) |
| QPACK encoder instruction flood | QPACK RFC 9204 2.1 | `qpack_encoder_instruction_flood` | 2 MiB, 500 ms | 375 KB, 28 ms |
| Unknown unidirectional streams by the thousand | RFC 9114 6.2 | `unknown_unidirectional_streams_by_the_thousand` | 4 MiB, 1 s | 253 KB, 4.6 ms |
| Frames that do no work: empty DATA, reserved types on the control stream | CVE-2019-9518 on HTTP/3 | `frames_that_do_no_work` | H3_EXCESSIVE_LOAD; 2 MiB, 500 ms | 80 KB, 0.7 ms |
| Control stream frames out of place (a second SETTINGS) | RFC 9114 7.2.4 | `control_stream_frames_out_of_place` | H3_FRAME_UNEXPECTED | pass |
| Slow read of large responses | CVE-2019-9511 on HTTP/3 | `slow_read_of_large_responses` | 24 MiB | 2.5 MB |
| A file range past the end of the file, after a large response on another stream | IIS2Bleed, CVE-2026-145705 | `file_ranges_past_the_end_send_only_the_file_over_http3_iis2bleed` | only the file's own bytes, then a reset | pass |

## QUIC, native engine

Connection: [`giong-quic/src/native/conn/tests/attacks.rs`](../giong-quic/src/native/conn/tests/attacks.rs).
The hostile peer's frames go into the server's frame handling as if they came in authenticated
packets. The default (quinn-proto) engine is covered by quinn-proto's own fixes at giong-quic's
version floor, RUSTSEC-2026-0523 also by
`max_stream_data_past_the_stream_limit_opens_no_streams` in
[`giong-quic/tests/echo.rs`](../giong-quic/tests/echo.rs), and a peer that acknowledges nothing
by `a_peer_that_never_acknowledges_quinn_proto` below, where the native client is the hostile
peer.

| Attack | Published | Test | Bound | Measured |
|---|---|---|---|---|
| Frames naming streams far beyond MAX_STREAMS (MAX_STREAM_DATA, STOP_SENDING, RESET_STREAM, STREAM_DATA_BLOCKED, STREAM) | quinn-proto RUSTSEC-2026-0523 | `frames_naming_streams_beyond_the_limit_rustsec_2026_0523` | STREAM_LIMIT_ERROR, nothing opened; 64 KiB, 10 ms | 66 B, under 2 µs |
| A Retry token too long for the datagram | quinn-proto RUSTSEC-2026-0524 | `a_long_retry_token_rustsec_2026_0524` | no panic, no datagram over the limit | 62 KB for a 60 KB token, 35 µs |
| A long address validation token | NEW_TOKEN, RFC 9000 8.1.3 | `a_long_address_token` | as above | pass |
| Gapped stream pieces never readable | quinn-proto RUSTSEC-2026-0185, 0341 | `gapped_stream_pieces_rustsec_2026_0185_0341` | refused past 1,024 gaps; 100 streams just under: 16 MiB, 200 ms | 92 KB, 0.3 ms; 8.7 MB, 32 ms (was 201 MB, 34.6 s) |
| One-byte pieces at every other offset: on a stream of each kind, on the CRYPTO stream of each packet number space (Initial and Handshake before the handshake ends, 1-RTT after), then just under the cap on all 200 streams the peer may open | s2n-quic RUSTSEC-2026-0676 (CVE-2026-150127, December 2026) | `one_byte_pieces_at_every_other_offset_rustsec_2026_0676` | closed at piece 1,025 with INTERNAL_ERROR (streams) or CRYPTO_BUFFER_EXCEEDED (CRYPTO, before an eighth of its buffer); 256 KiB, 20 ms each; 200 streams: 32 MiB, 1 s | 85 KB, 0.2 ms each; 16.4 MB, 50 ms for 1.39 MB of frames |
| Packets numbered with gaps, 40,000 of them, in order and out of order | the shape of RUSTSEC-2026-0676 on the ranges kept for ACK frames | `packets_numbered_with_gaps` | at most 64 ranges kept, nothing tracked for the ACKs sent; 64 KiB, 1 s | 64 ranges, 5.6 KB, 43 ms |
| A peer that acknowledges nothing: 200,000 PATH_CHALLENGE frames on the path, 200,000 from a second address, then a response of 4 MiB for 20 s | the shape of RUSTSEC-2026-0676 on the packets sent; found here | `a_peer_that_never_acknowledges` | at most 64 packets tracked and 64 full-size datagrams; answers to the second address within three times what came from it and not tracked; 64 KiB | 22 tracked, 1.3 KB (was 200,000 tracked, 10.5 MB, 244 MB sent); 0 tracked (was 200,000); 27 tracked |
| The same against quinn-proto: 5,000 challenges on the path, 5,000 from a second address | as above | `a_peer_that_never_acknowledges_quinn_proto` | at most 64 datagrams sent back; 64 KiB | 11 and 15 datagrams; 5.3 KB each |
| ACK frames that acknowledge nothing new, 280 to a packet, 2,000 packets, against 5,967 packets in flight; then one ACK frame for each of those packets | found here | `ack_frames_that_acknowledge_nothing_new` | ten times what the same packets cost with nothing in flight, plus 100 ms; 64 KiB | 105 ms, 56 ms with nothing in flight (was 3.5 s); one frame for each packet: 112 ms for 5,967 |
| Empty STREAM frames between overlapping pieces, then 4 million more | quinn-proto RUSTSEC-2026-0338 | `empty_stream_frames_rustsec_2026_0338` | 64 KiB, 2 s | 1 KB, 145 ms (was 168 MB) |
| Empty DATAGRAM frames | quinn-proto RUSTSEC-2026-0342 | `empty_datagram_frames_rustsec_2026_0342` | 1 MiB, 3 s | 133 KB, 276 ms (was 537 MB) |
| Connection IDs retired again and again | quinn-proto RUSTSEC-2026-0339 | `connection_ids_retired_again_and_again_rustsec_2026_0339` | 256 KiB, 1 s | 1.2 KB, 27 µs |
| ACK frames full of ranges, optimistic ACKs of unsent packets | optimistic ACK attack (Savage et al., 1999) | `ack_frames_full_of_ranges_and_optimistic_acks` | PROTOCOL_VIOLATION for unsent; 256 KiB, 1 s | 2 KB, 11 µs |
| Unknown and malformed frames | quinn-proto RUSTSEC-2023-0063 | `unknown_and_malformed_frames_rustsec_2023_0063` | a transport error, never a panic | pass |
| Transport parameters with invalid values | quinn-proto RUSTSEC-2026-0037 | fuzz target `params` ([`giong-quic/fuzz`](../giong-quic/fuzz)) | no panic | fuzzed |
| PATH_CHALLENGE floods | RFC 9000 8.2 | `path_challenge_floods` | 64 KiB, 1 s | 1 KB, 24 ms for a million |
| CRYPTO data far ahead, and gapped | RFC 9000 7.5 | `crypto_frames_far_ahead_and_gapped` | CRYPTO_BUFFER_EXCEEDED; 512 KiB | 88 KB, 0.2 ms |
| A frame type the packet type forbids (17 types in Initial and Handshake packets, first or after an allowed frame; NEW_TOKEN and HANDSHAKE_DONE from a client) | QUIC-Attacker F1 to F9 (USENIX Security 2026); XQUIC CVE-2026-6328, Kwik, Neqo | `frames_the_packet_type_forbids_quic_attacker` | PROTOCOL_VIOLATION, no stream opened, not established; 64 KiB, 10 ms | 110 B to 3.7 KB, under 8 µs each |
| STOP_SENDING or RESET_STREAM with STREAM for one stream, either order, one packet or two; a skipped stream ID; sizes that contradict; frames for streams only the server opens | QUIC-Attacker S1 to S9; crashes in Neqo, quiche, LSQUIC | `stream_frames_in_conflicting_orders_quic_attacker` | no close, the data read or the reset seen, the next stream served; FINAL_SIZE_ERROR and STREAM_STATE_ERROR for the last two; 128 KiB, 10 ms | 69 KB (64 KiB of it the test's own datagram buffer), under 25 µs |
| A client that never finishes its handshake but keeps it going (default engine) | found here | `a_handshake_ends_whatever_the_client_does` ([`proto.rs`](../giong-quic/src/proto.rs)) | gone after 30 s, whatever comes (it stayed for as long as packets came) | pass |
| One client that opens connection after connection and finishes none, on every place (default engine) | found here | `unfinished_handshakes_give_way_to_a_client_from_elsewhere` ([`proto.rs`](../giong-quic/src/proto.rs)) | a client from another network gets a place (it was refused) | pass |
| The same with connections that take a place in other ways: closed in their first packet, resumed with 0-RTT and left there, or finished while the application takes none (default engine) | found here | `connections_that_failed_at_once_give_way`, `early_connections_that_go_no_further_give_way`, `connections_no_one_takes_give_way` ([`proto.rs`](../giong-quic/src/proto.rs)) | a client from another network gets a place (it was refused) | pass |
| The same from many addresses of one network (default engine) | found here | `many_addresses_of_one_network_count_as_one` ([`waiting.rs`](../giong-quic/src/native/waiting.rs)) | an IPv4 /24 or /16, or an IPv6 /48 or /32, that holds the most places gives one up | pass |
| One client that a full server turns away, and that asks again with every packet, so that who makes room is worked out each time (default engine) | #1154, in its review | `many_who_ask_are_answered_from_one_count` ([`waiting.rs`](../giong-quic/src/native/waiting.rs)) | once in 10 ms for all who ask, however many | 5 to 7 µs an Initial, what the refusal costs by itself (119 to 246 µs before; [measured](../bench/results/quic/full-server-2026-12/README.md)) |
| Connections the application takes none of, each moved to a forged address of another network by one packet (default engine) | found here; RFC 9000 9.3.1 | `a_forged_address_does_not_hide_who_holds_the_places` ([`proto.rs`](../giong-quic/src/proto.rs)) | they count for the address each began from: a client from elsewhere gets a place (it was refused) | pass |
| A server on two addresses with one configuration: the connection ID of one's client, seen on the path and sent to the other, which answers with the stateless reset that ends the connection (both engines) | found here; RFC 9000 21.11 | `an_endpoint_resets_no_connection_of_another_one` ([`route.rs`](../giong-quic/tests/route.rs)) | the connection goes on | pass |
| A client with a connection that names one forged source address after another (default engine) | found here; RFC 9000 8.1 | `a_client_cannot_have_one_address_after_another_flooded` ([`proto.rs`](../giong-quic/src/proto.rs)) | one datagram (1,200 to 1,452 bytes) to each of at most eight addresses, and to one more a second (2,526 to every one before) | pass |
| Small packets that only ask for an answer (PATH_CHALLENGE), each from another forged address (default engine) | found here; RFC 9000 8.2.2 | `an_answer_elsewhere_is_three_times_the_question_at_most` ([`proto.rs`](../giong-quic/src/proto.rs)) | no answer to less than 400 bytes (1,200 for 35 before) | pass |
| Datagrams from the client's own address that only name its connection, to have more go to an address it forged, for its first packet or for a move later (default engine) | found here; RFC 9000 8.1 | `what_comes_from_elsewhere_buys_a_new_address_nothing`, `what_comes_from_home_buys_the_next_address_nothing` ([`proto.rs`](../giong-quic/src/proto.rs)) | three times what came from the forged address, and one datagram, which quinn-proto adds (7,400 bytes for 1,200 and 13,200 for 1,516 before) | pass |

The same probes went over the wire to both engines from TLS-Attacker 7.8.0, a QUIC stack
that shares no code with either (196 probes each, 2026-12-12): the same outcome on both,
every forbidden frame the server could read refused with PROTOCOL_VIOLATION, no crash, and a
fresh request answered after every probe. Method, the 28 probes a server cannot read, and
the raw results: [bench/results/quic-attacker](../bench/results/quic-attacker/README.md).

## TLS

Record layer after the handshake (Gióng's own, and rustls' for comparison):
[`giong-tls/src/records/tests/attacks.rs`](../giong-tls/src/records/tests/attacks.rs). Acceptor:
[`giong-tls/tests/attacks.rs`](../giong-tls/tests/attacks.rs).

| Attack | Published | Test | Bound | Measured |
|---|---|---|---|---|
| Key update requests from a peer that never reads | CVE-2019-9512 pattern; RFC 8446 4.6.3; found here | `key_updates_asked_of_a_server_whose_peer_never_reads` | 160 KiB, 3 s for 310,000 | 66 KB (was 8.4 MB, growing); rustls 124 KB |
| A million records of no data | CVE-2019-9518 pattern on TLS | `records_of_no_data` | 160 KiB, 1 s | 90 KB (the input not yet read), 172 ms |
| More than 32 key updates between records of data | rustls / BoringSSL limit | `key_updates_without_data_between` | the 33rd ends the connection | pass |
| A post-handshake message a byte a record, never finished | RFC 8446 5.1 | `a_handshake_message_never_finished` | 256 KiB, 500 ms; longer than 64 KiB refused | 197 KB, 12 ms |
| A message after a KeyUpdate in the same record | rustls RUSTSEC-2026-0285 | `a_message_after_a_key_update_in_the_same_record` | refused | pass |
| Warning alerts, records of padding only, unknown inner types | rustls limits; RFC 8446 5.4, 6 | `alerts_padding_and_unknown_types` | the fifth warning and the others refused | pass |
| Record headers past 2^14 + 256 | RFC 8446 5.2 | `record_headers_past_the_limit` | refused before buffering | 24 B |
| Stalled handshakes: 100 silent, 100 a byte every 100 ms | Slowloris on TLS | `handshakes_that_stall_slowloris` | closed by the handshake timeout; 4 MiB, 100 ms for 200 | 1.1 MB, 2.9 ms |
| A ClientHello a byte a record | rustls RUSTSEC-2024-0399 | `a_client_hello_a_byte_a_record` | completes; 256 KiB, 50 ms | 12 KB, 0.3 ms |
| Bytes that are not a handshake (HTTP, oversized record, garbage, alert, empty records) | protocol confusion | `bytes_that_are_not_a_handshake` | closed at once, before the timeout | 56 KB, 0.5 ms |
| ML-DSA: the inverse NTT on the inputs that make its sums largest (one sign everywhere; signs changing with each block of every butterfly length), at q − 1 and at 6,283,008, and `sub_product` at the top of its range | fips204 RUSTSEC-2026-0682 (December 2026) | `the_inverse_ntt_holds_the_largest_sums_rustsec_2026_0682` ([`giong-tls/src/pq/mldsa.rs`](../giong-tls/src/pq/mldsa.rs) and its copy in giong-quic) | equal to the definition worked out in 64 bits; the plain and the AVX2 code agree bit for bit; no sum past 256·(q − 1), below 2³¹ | pass |

Not in Gióng's configurations: rustls RUSTSEC-2026-0348 (Brotli certificate decompression;
giong-tls does not enable the `brotli` feature), RUSTSEC-2026-0346 and 0347 (session value
`Debug`, ECH; neither used), RUSTSEC-2024-0336 (`complete_io`, not called). RUSTSEC-2026-0349
(an unauthenticated ServerHello downgrading later key shares) is fixed in rustls 0.23.46,
giong-tls' floor; its downgrade tests belong to the post-quantum work.

## DNS

Resolver: [`tests/attacks_dns.rs`](../tests/attacks_dns.rs), against a hostile name server on
UDP and TCP.

| Attack | Published | Test | Bound | Measured |
|---|---|---|---|---|
| Forged and malformed datagrams before the answer (1,000 of them: garbage, short, wrong id, other name, not a response, cut) | hickory-net RUSTSEC-2026-0517; Kaminsky 2008 | `forged_datagrams_before_the_answer` | the real answer is taken; 64 KiB, 20 ms | 29 KB, 1.6 ms |
| Header record counts far beyond the message | hickory-proto RUSTSEC-2026-0491 | `record_counts_far_beyond_the_message` | 128 KiB for 100 such answers | 31 KB (was 3.2 MB per answer) |
| An answer of 4,000 records | hickory-proto RUSTSEC-2026-0119 class | `an_answer_of_thousands_of_records` | 1 MiB, 5 ms | 639 KB, 0.7 ms (was 4.1 ms) |
| CNAME loops and chains longer than any resolver follows | RFC 1034 3.6.2 | `cname_loops_and_chains` | the loop ends, the chain is refused | pass |
| Compression pointer loops | RFC 1035 4.1.4; NAME:WRECK (2021) | `compression_pointer_loops` | ignored; the real answer taken | pass, 0.7 ms |
| Answers truncated over TCP too | hickory-resolver RUSTSEC-2026-0513 | `answers_truncated_over_tcp_too` | at most 4 queries, under 2 s | pass |

The recursor advisories (hickory-resolver RUSTSEC-2026-0515, 0516) and DNSSEC ones (0514, 0118)
do not apply: Gióng's resolver is a stub and does not validate DNSSEC. The zone-file parser
advisories (hickory-proto 0487-0490) do not apply either.

## Database clients

A hostile or intercepting server, against the clients. These tests predate this catalogue and
run in each crate's suite; the fuzz tests drive every statement through a server answering at
random (`sessions_with_a_hostile_server_end_every_request`,
`a_connection_settles_every_statement_whatever_the_server_answers`).

| Attack | Published | Where | Test |
|---|---|---|---|
| Bytes injected after the TLS answer, read as if encrypted (STARTTLS injection) | PostgreSQL CVE-2021-23222; Poddebniak et al. 2021 | giong-postgres, giong-mysql | `a_server_without_tls_or_with_extra_bytes_is_refused`, `bytes_after_the_greeting_cannot_slip_into_the_tls_stream` |
| A clear-text password asked for over an unencrypted connection | MySQL `mysql_clear_password`, PostgreSQL `password` | giong-postgres, giong-mysql | `a_clear_text_password_is_never_sent_unencrypted_over_the_network`, `off_this_machine_without_tls_only_the_fast_path_logs_in` |
| SCRAM iteration counts that cost seconds | PBKDF2 DoS | giong-postgres | `scram_refuses_bad_server_messages`, `scram_keys_are_derived_once_and_off_the_worker` |
| A row with fewer fields than its description | tokio-postgres RUSTSEC-2026-0178 | giong-postgres | `protocol::tests` (`data_row` with the wrong count), fuzz tests |
| `LOAD DATA LOCAL INFILE` asked by the server | MySQL rogue server (2019) | giong-mysql | refused in `client.rs` and `connect.rs`; `tests/mysql/client.rs` |
| Results, notices, errors and packets past their limits | memory DoS | all three | `a_result_over_the_limit_fails_and_the_connection_survives`, `large_notices_are_skipped_and_large_errors_fail_only_their_statement`, `long_messages_are_joined_or_thrown_away`, `a_reply_over_the_limit_is_thrown_away_and_the_next_one_read` |
| Counts in headers that would size allocations (array counts, column counts, parameter descriptions) | the RUSTSEC-2026-0491 pattern | all three | Redis caps by the bytes left (`resp.rs`), MySQL `a_result_with_more_columns_than_mysql_allows_is_refused`; PostgreSQL's ParameterDescription now caps by its body too |
| Nesting deeper than any reply | RESP3 recursion DoS | giong-redis | `what_is_not_resp_is_an_error` (`MAX_DEPTH`) |

## Differential fuzzing

Request smuggling, header confusion and misrouted packets come from two parsers that read the
same bytes differently. Three fuzz targets hold Gióng's parsers against a widely deployed one
and fail on the first input where Gióng takes something and reads it differently:

| Target | Gióng's parser | Held against | What must agree when Gióng takes the input |
|---|---|---|---|
| `giong-http` `head_httparse` | HTTP/1.1 request head | httparse 1.10 | where the head ends, method, target, version, every field; framing as RFC 9112 section 6.3 gives it (chunked last, else one `Content-Length` value) |
| `giong-http` `hpack_loona` | HPACK decoder, blocks in sequence on one table | loona-hpack 0.4 | every block's fields, in order, at table limits 0 to 4096 |
| `giong-quic` `header_quinn` | native engine packet headers, coalesced | quinn-proto 0.11 (`PartialDecode`) | destination connection ID and packet length of each packet (QUIC v1 and short headers) |

Gióng may refuse what the other parser takes: it is the stricter one on purpose (a table size
update after a field, a long header without room for a header protection sample). First runs
(2026-12-04, 5 minutes each, one core, 4-vCPU VM): 24.5 M request heads, 0.8 M sequences of
header blocks and 18.5 M datagrams found no disagreement. The one stop on the way was in the
target itself (`Content-Length: 5` and `Content-Length: 05` are one length, RFC 9110 section
8.6).

The h2 crate's HPACK decoder is private, so loona-hpack stands in. quinn-proto keeps its frame
parser private as well; QUIC frames have their own round-trip target (`frame`), and transport
parameters are held against quinn-proto in `params`.

## Advisories checked without a new test

Each published since the catalogue began, against the code it would apply to (2026-12-10; the
last line 2026-12-19):

| Advisory | Class | In Gióng |
|---|---|---|
| NemesIIS, CVE-2026-142748 (ASP.NET, 2026) | a `...` segment read as "up one" by one parser and as a name by another; a path written unescaped into generated code | `Req::param` refuses `.`, `..` and, on Windows, every name ending in `.` or a space (`...` included), `\`, `:` and device names (`check_path_value_on` tests); nothing is compiled at run time |
| actix-http RUSTSEC-2026-0552, 0553, 0554 | bare LF in trailers, quoted chunk extensions, header timeout on kept-alive connections | `request_smuggling_in_chunked_bodies`, `slow_heads_and_bodies_slowloris` |
| wasmtime-wasi-http RUSTSEC-2026-0629, 0632 | a body longer or shorter than its `Content-Length` | `Content-Length` and `Transfer-Encoding` are the server's own (`Response::header` drops them); a file body cut short ends the connection or stream (tests above) |
| lettre RUSTSEC-2026-0668 | CR or LF in a header name | `Response::header` panics and `try_header` fails (`GIONG-E1119`) on a name that is not a token or a value with a control character |
| tokio-rate-limit RUSTSEC-2026-0584 | rate limits keyed on `X-Forwarded-For` | `RateLimit::per_ip` keys on the peer address only |
| serde_json RUSTSEC-2026-0649, 0650, 0659 | `Value` nesting overflows the stack | giong-json refuses nesting past 128 by default (`GIONG-E4305`); Cargo.lock has the fixed serde_json |
| dryoc RUSTSEC-2026-0603 | X25519 with low-order public keys | an all-zero shared secret is refused (`x25519::agree`, RFC 8446 7.4.2) |
| pqcrypto-mlkem RUSTSEC-2026-0585 | ML-KEM without FIPS 203's input checks | the encapsulation key's modulus check (FIPS 203, 7.2) is made |
| pqcrypto-mldsa RUSTSEC-2026-0586, 0657; pqcrypto-dilithium 0593 | non-conforming ML-DSA signatures accepted; a context over 255 bytes | hints must be in their one encoding (`hint_bounds`), z below γ₁ − β, on every path; `sign` refuses a context over 255 bytes |
| nginx CVE-2026-118899, 121810, 123633 | a loop on a crafted TLS 1.3 body read; use after free of connections drained while a frame or stream was half built | records of no data and key updates are bounded (TLS table); connection state is owned Rust, not freed under a running request |
| Linux CVE-2026-99264 (io_uring; fixed in 6.12.115, 6.18.60, 7.2.14) | a receive retried inside the kernel on a buffer group shared with other receives | the retry (`io_net_retry`, then `io_net_kbuf_recyle`, in `io_uring/net.c` of Linux 6.18) is taken only by a stream receive with `MSG_WAITALL`, which the kernel refuses on a multishot receive; Gióng passes no flags on any receive that selects a buffer and sets `MSG_WAITALL` nowhere, and `no_receive_asks_the_kernel_to_wait_for_all` ([`tests/bundles.rs`](../tests/bundles.rs)) fails if the flag enters the runtime's code |

## Not covered yet

- HTTP/1.1 and HTTP/2 *client* attacks (a hostile server against `giong-http`'s client).
- A Tokio-free run of the HTTP/3 attacker (it uses quinn on Tokio as the hostile client).
- The h3 suite against the native QUIC engine runs on request (`GIONG_QUIC_ENGINE=native`),
  not in CI.
