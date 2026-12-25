# giong-quic: design and status

Prototype on the `feat/quic-prototype` branch. Nothing here lands on `main`
before `v1.0.0` (0.5 to 1.0 adds no features). Plan: sections 4, 5 (1.3
HTTP/3) and 11-13 of the 1.1-1.4 plan.

## 1. What the decision benchmark says (cloud, November 2026)

`bench/quic.sh` runs one server core against a quinn client on the other
three cores of a 4-vCPU cloud VM (Linux 6.18, loopback). Five servers share
one quinn-proto engine (`bench/quic/src/engine.rs`) or are quinn itself. Raw
data: `bench/results/quic/cloud-4vcpu/`. Medians of 5 rounds, server CPU per
unit of work (the client limited the request rate in most runs, so the CPU
columns are the comparable ones):

| Server | rr: CPU per request | bulk: CPU per KiB | bulk Gbit/s |
|---|---|---|---|
| quinn 0.11 on Tokio | 6.10 µs | 1564 ns | 5.21 |
| quinn-proto + Tokio + quinn-udp (GSO/GRO) | 4.92 µs | 1429 ns | 5.66 |
| quinn-proto + giong, released UDP API | 4.96 µs | 4325 ns | 1.88 |
| quinn-proto + giong + offload prototype (io_uring) | 5.00 µs | 1455 ns | 5.18 |
| same on giong's epoll driver | 5.31 µs | 1451 ns | 4.62 |

And with no I/O at all (`bench/quic/src/bin/inmem.rs`, client and server in
one thread, memory hand-over), the quinn-proto server costs 580-810 ns per
KiB. A callgrind profile of that run puts AES-GCM at about 45% of the
server's user-space instructions; the rest is quinn-proto's packet assembly,
ACK processing and copies (memcpy alone is 11% of the whole run).

Reading:

1. **The I/O layer alone buys nothing measurable here.** giong with
   io_uring is within ±2% of Tokio with quinn-udp on both workloads, and
   epoll is as good as io_uring for bulk. Per KiB, roughly half of the
   server's CPU is the kernel's UDP path (on loopback that includes part of
   the receiver's work, which a NIC would take), half is quinn-proto.
2. **GSO and GRO are not optional**: without them giong spends 3x the CPU
   per byte. The offload prototype on `UdpSocket` closes the gap fully.
3. **quinn's architecture costs about 19% per small request** (task per
   connection and stream, a mutex per connection, channels): the same
   quinn-proto driven inline on one thread needs 4.9-5.0 µs instead of
   6.1 µs, on Tokio or giong alike. giong-quic's API keeps that win whatever
   engine runs underneath.
4. **What a native engine can win per byte is bounded**: at most the
   non-crypto part of quinn-proto (about 55% of 580-810 ns, so roughly 25%
   of the server's total CPU per KiB on loopback) plus the copies between
   socket buffers and quinn-proto's buffers. Larger GSO batches (Linux takes
   64 segments; quinn uses 10) and zero-copy sends are levers either engine
   can use. Bare metal decides how large the kernel share really is.

The bet in section 11 of the plan therefore stands or falls on bare metal
and on the CPU per byte of a native engine, not on io_uring against epoll.
The feasibility guard (quinn-proto behind the same API if the native engine
misses the checkpoint) is the right shape: users get the 19% architecture
win and GSO/GRO either way.

## 2. Architecture

- **One endpoint per worker.** Each worker binds its own `UdpSocket` on the
  same address (giong shares the port with `SO_REUSEPORT`); the kernel
  spreads clients over workers by their address. A connection lives on one
  worker; its state is in an `Rc<RefCell<..>>`; there is no lock, channel or
  atomic on the path.
- **Routing after migration.** When a client's address changes (NAT
  rebinding, Wi-Fi to cellular), its packets may hash to another worker.
  Every connection ID a giong server issues names its worker
  (`native::cid`, QUIC-LB style: 8 bytes, worker index in bytes 1-2), and
  which of the worker's endpoints on the address issued it (6 bits of byte
  0): a service that binds its new endpoint before it drops the old has
  two, and the kernel gives each packets of the other's clients. Step
  one: the receiving worker forwards the datagram to the owner over a
  cross-worker queue (done, `src/route.rs`). Step two, only
  with a benchmark: a `SO_REUSEPORT` eBPF program reads the same bytes and
  picks the socket directly. The main risk (plan, section 5): eBPF needs
  `CAP_BPF`/`CAP_SYS_ADMIN` to attach and is unavailable in some containers,
  so forwarding stays as the fallback, and Initial packets (whose DCID the
  client picked) keep the address hash.
- **Encryption in place.** The native engine writes frames straight into
  the send buffer of a GSO batch, then seals each packet there
  (`native::packet::write_long` + `seal`): no copy between a protocol buffer
  and a socket buffer. Received packets are opened inside the receive buffer
  (`native::packet::open`); stream data handed to the user is a slice of
  that buffer, not a copy.
- **Batched sends.** One `send_segments_to` (GSO) per flight of up to 64
  datagrams to one peer; several flights per io_uring submission.
- **Crypto stays with rustls and ring**: TLS 1.3 handshake through
  `rustls::quic::Connection`, packet and header keys through
  `rustls::quic::{PacketKey, HeaderProtectionKey}`. Nothing is written by
  hand there.

## 3. The API swap

The public API (`Endpoint`, `Connection`, `SendStream`, `RecvStream`,
`ServerConfig`, `ClientConfig`, `TransportConfig`) names no quinn-proto
type; configuration takes rustls configs directly; errors are giong error
codes `GIONG-E3601`..`E3604`. `src/proto.rs` is the only file that knows
quinn-proto. The native engine will implement the same internal surface
(`bind`, `accept`, `connect`, `stream`, `read`, `write`, `finish`, `stop`,
`close`) and replace it by a cargo feature first, then by default once it
passes the gates below.

Open API questions for HTTP/3: reads that hand out a slice of the receive
buffer (`RecvBuf`-like) instead of `Bytes`; writes that take an `IoBuf` by
value; unidirectional streams and datagrams (RFC 9221).

## 4. The referee and the checkpoint

The QUIC interop runner (github.com/quic-interop/quic-interop-runner)
against quinn, quiche, ngtcp2 and msquic. The endpoint is
`giong-http/examples/qns.rs` (HTTP/0.9 as `hq-interop`, and HTTP/3 through
giong-http), its image `giong-quic/interop/` (one per engine), and
`giong-quic/interop/run.sh` runs the runner on every pair that includes
giong. The runner itself is a copy kept in `scripts/interop/quic-interop-runner`
at a pinned upstream commit (`scripts/interop/quic-interop-runner.md`). The cloud containers giong is developed in run Docker but have no
IPv6, which the runner's network simulator needs (quinn's own image fails
there too), so it runs in the `QUIC interop` workflow, by hand or on a pull
request that changes the endpoint. Two settings only the runner needs come
from the environment, native engine only: `GIONG_QUIC_RETRY=always` and
`GIONG_QUIC_KEY_UPDATE_AFTER=<packets>`. Outside Docker the endpoint passes
handshake, transfer, retry, resumption, zerortt, http3, multiconnect,
chacha20 and keyupdate against itself on both engines; it does not take v2
or connectionmigration (no preferred address yet).

Checkpoint (plan, section 11): about four weeks of work on the native
engine. If by then it does not pass handshake, transfer, retry, resumption
and http3 against the four implementations and match quinn-proto in this
benchmark, HTTP/3 ships on quinn-proto behind this API, and the native
engine follows in a later 1.x.

Other oracles: RFC test vectors (RFC 9000 appendix A, RFC 9001 appendix A,
RFC 9369 appendix A), differential fuzzing of packet parsing against
quinn-proto, h3spec for HTTP/3, the simulation driver for loss, reordering
and migration under seeds.

## 5. Status

Done on the branch:

- `UdpSocket` offloads behind `giong`'s `unstable-udp-offload` feature:
  `send_segments_to` (GSO + ECN), `set_gro` with `Datagram::segment_size` /
  `segments`, `set_recv_ecn` with `Datagram::ecn`, `gso_supported`; io_uring
  and epoll; tests in `tests/udp_offload.rs`; codes `GIONG-E0110`/`E0111`.
- giong-quic API on quinn-proto: own client and server, quinn interop test,
  GRO/GSO/ECN used when available.
- Routing after migration, step one: the connection IDs of every endpoint
  name it (`route::HomeCids`), and a server endpoint passes a packet of
  another one's connection on to it over a bounded queue (`src/route.rs`;
  a full queue drops, one for an endpoint that is gone is answered here).
  A closed endpoint, whose socket receives until its last connection has
  ended, passes new clients on to an open one, also those that got a Retry
  from it if both have the token key of one configuration.
  `tests/route.rs`: four workers and a client seen at twelve addresses
  keep one connection on one worker.
- Native: varints (RFC 9000 A.1 examples), packet numbers (A.2, A.3),
  headers for v1 and v2, in-place seal/open checked byte for byte against
  the RFC 9369 server Initial, worker-routable connection IDs; fuzz target
  `fuzz/packet` and a random smoke test.
- Native, milestone 1 of the own-engine plan (frames and transport
  parameters):
  - `native::frame`: every frame of RFC 9000 section 19, RFC 9221
    datagrams and draft-ietf-quic-ack-frequency's ACK_FREQUENCY and
    IMMEDIATE_ACK. Parsing borrows from the decrypted packet (no copy, no
    allocation); ACK ranges are checked once when the frame is parsed and
    read lazily after, so a frame claiming 2^62 ranges costs what its bytes
    hold. Encoding writes whole frames or nothing into the caller's buffer;
    `write_ack` fits the largest ranges into the room left (RFC 9000,
    13.2.4) and `write_stream_header` lets stream data be copied straight
    after its header. Packet-type rules (table 3), ack-eliciting and probing
    frames, and the transport error codes are here too.
  - `native::params`: transport parameters with every RFC 9000 section 18
    check (ranges, lengths, duplicates, server-only parameters from a
    client, a missing initial_source_connection_id or
    original_destination_connection_id), plus version information (RFC
    9368), max_datagram_frame_size, grease_quic_bit and min_ack_delay.
    Decoded against RFC 9001 appendix A.2's ClientHello, and against
    quinn-proto's decisions on 40,000 mutated inputs per run
    (`decisions_match_quinn_proto`). One difference found: quinn-proto
    refuses an integer parameter not written in its shortest form, which
    RFC 9000 section 16 allows; we take it.
  - Fuzz targets `fuzz/frame` (parse, re-encode, parse back; ACK ranges
    rewritten by `write_ack`) and `fuzz/params` (round trip plus the same
    differential check against quinn-proto).

- Native, milestone 2 (a connection, behind the `unstable-native-quic`
  feature, off by default):
  - `native::ranges` (sorted range sets for received packet numbers and
    stream data), `native::space` (the three packet number spaces: sent
    records, ACK processing, ACK timing per RFC 9000 13.2),
    `native::assemble` (reassembly of CRYPTO and STREAM data under a limit).
  - `native::tls`: the TLS 1.3 handshake over CRYPTO frames through
    `rustls::quic`, with the keys of each space and the next 1-RTT secrets.
  - `native::stream`: stream IDs, send and receive halves, stream and
    connection flow control, stream limits that open as streams close.
  - `native::conn`: the sans-IO `Connection` (`handle`, `poll_transmit`,
    `next_timeout`, `on_timeout`): coalesced packets, padding of the
    client's Initial, anti-amplification, key discard (RFC 9001 4.9),
    HANDSHAKE_DONE, the peer's key updates (RFC 9001 6, picked by the key
    phase bit with one decryption attempt), CONNECTION_CLOSE in every
    state, idle timeout and draining.
  - Checked: our client against our server in memory (3 MiB echo, 40
    streams past a limit of 4, closing, at most three times the bytes
    received before validation, idle timeout); against quinn-proto both
    ways in memory, 1 MiB echo with four seeds each, so quinn-proto's
    random key updates (after 10 to 1000 packets) are followed; over real
    UDP sockets on giong (`tests/native_udp.rs`, io_uring and epoll).
  - Fuzz target `fuzz/conn`: our client and server through a hostile
    network (drops, duplicates, reordering, corruption, made-up datagrams)
    and a hostile peer (frames handed in as if authenticated, through
    `Connection::fuzz_frames` under `cfg(fuzzing)`), with clock jumps and
    the application's stream calls. Its first minute found a panic on a
    late frame for a stream already dropped, now fixed.
- Native, milestone 3 (loss recovery and congestion control, RFC 9002):
  - `native::recovery`: the RTT estimate, the packet and time thresholds,
    the probe timeout with backoff (capped), persistent congestion,
    CUBIC (RFC 9438, the default) and NewReno, and a token-bucket pacer
    (5/4 of window / smoothed RTT, bursts of ten datagrams).
  - In `native::conn`: lost CRYPTO, STREAM and control frames go again
    with current values; up to two probes per PTO, resending the oldest
    data in flight or a PING; the client's anti-deadlock probe; a full
    window or the pacer lets only ACKs out; a closing endpoint answers
    each datagram with another CONNECTION_CLOSE; draining lasts three PTOs
    and the idle timeout is at least three.
  - `native::mtu`: path MTU discovery (RFC 9000 14.3, RFC 8899): padded
    PING probes from 1,200 bytes up to `Config::max_mtu` (1,452) and the
    peer's max_udp_payload_size; the first probe tries the ceiling, the
    rest bisect; a size lost three times lowers the ceiling; lost probes
    are not congestion.
  - ECN (RFC 9000 13.4, RFC 9002 7.1): received codepoints are counted
    per space and reported in ACK frames (a CE mark is acknowledged at
    once); once the handshake is confirmed the first ten datagrams go out
    ECT(0), and marking goes on only if the peer's counts add up to the
    marked packets it acknowledges (no counts, ECT(1), counts that drop or
    exceed what was sent, or every marked packet lost turn it off); a CE
    count that rises is a congestion event. `Connection::handle_ecn` and
    `poll_transmit_ecn` carry the codepoints, `Config::ecn` turns it off.
  - Checked: lossy in-memory paths (one datagram in ten lost, bursts of
    ten, reordering, lost handshake flights, a window held without
    ACKs, a path that drops datagrams over 1,400 bytes; ECN through a
    path that passes, bleaches, remarks or CE-marks datagrams); against
    quinn-proto both ways with one datagram in ten or seven lost, where
    ECN validates in both directions; over UDP on giong with the default windows (4 MiB echo,
    where loopback's own drops are recovered); the `conn` fuzz target.

- Native, milestone 4 (done):
  - Our own key updates (RFC 9001, 6): `Connection::initiate_key_update`,
    and on their own after `Config::key_update_after` packets (by default
    7/8 of the AEAD's confidentiality limit, 2^23 packets for AES-GCM);
    the next update waits for an ACK of a packet in the current phase; a
    packet in the other phase is the peer's update only above the lowest
    packet number received in the current phase, and older ones use the
    previous key, kept for three PTOs (6.5). The integrity limit closes
    the connection with AEAD_LIMIT_REACHED (6.6), as does a used-up key
    that cannot be updated.
  - Checked: our updates every 50 packets through loss and reordering in
    memory; quinn-proto follows ours (every 64 packets) both ways under
    loss; the `conn` fuzz target updates every 40 packets and on demand.
  - Retry (RFC 9000 8.1 and 17.2.5, RFC 9001 5.8): `packet::write_retry`
    and the integrity tag (checked against RFC 9001 A.4);
    `native::token::TokenKey` seals stateless tokens (the first
    Destination Connection ID and the time issued, AES-256-GCM, the
    client's address as associated data); the client takes one Retry
    before any server Initial if its tag is right, sends its handshake
    again to the new ID with the token and new Initial keys, and checks
    retry_source_connection_id; `Connection::accept_retried` serves a
    client whose token checked out, its address validated.
  - Checked: in memory both ways, Retries with a wrong tag, an empty
    token or the same ID dropped, a second Retry ignored, a server
    claiming a Retry it never sent refused; quinn-proto's Retry followed
    by our client and ours by quinn-proto's client.
  - Tokens for later connections (NEW_TOKEN, RFC 9000 8.1.3): once a
    client's handshake is done the endpoint gives it two tokens
    (`EndpointConfig::new_tokens`), each the time issued sealed like a
    Retry token with the client's IP address as associated data, 36
    bytes, good for a day. A first Initial that brings one back is from
    a known address: no Retry under load, and no limit of three times
    what the client sent, which saves a round trip where the server's
    first flight is longer than that (a long certificate chain). A
    token is taken once: `token::TokenLog`, shared by a server's
    workers, keeps the nonces of the tokens taken in two Bloom filters
    of 1 MiB (allocated when the first token comes back) that turn
    after a token's lifetime or when full; what a dropped filter may
    have held is refused by its time of issue, so a token is never
    taken twice, and under a flood of tokens their lifetime shrinks
    instead. A token sent again goes only once its packet is lost (not
    on a probe), and a client reports one it sees twice once. The
    client side keeps tokens by server name with the client
    configuration (`ClientConfig`'s store, as for the quinn-proto
    engine). A client that moves to another IP address gets new tokens
    for it once the server has validated the new path (a new port alone
    brings none). A token is taken (its one use spent) only once its
    connection exists: a client refused, or whose connection could not
    be made, keeps it; one used before counts as no token, so a server
    under load answers it with a Retry.
  - Checked: tokens by address, age, use and key, and against Retry
    tokens; the log against a model over 400,000 random uses; a
    returning client spared the Retry once, from its IP address only;
    a certificate of 4.5 kB in three flights of the client without a
    token and two with one; NEW_TOKEN frames through loss; quinn-proto's
    client brings our token back, and our client takes quinn-proto's.
  - The ClientHello that offers X25519MLKEM768 is two Initial datagrams.
    Checked: the halves in either order, twice, one lost, through the
    endpoint as one connection and after a Retry. It costs no round
    trip, and saves the one above (two datagrams received allow twice
    as much to be sent).
  - Version negotiation (RFC 9000, 6): `packet::write_version_negotiation`
    for the endpoint; a client that has heard nothing else from the server
    takes one for its own IDs, drops it if it lists QUIC v1, and otherwise
    ends the attempt with `Closed::VersionMismatch`.
  - 0-RTT (RFC 9001 4.6, RFC 9000 7.4.1): a client resuming with early
    data opens streams before the handshake ends within the server's
    remembered limits and sends them in 0-RTT packets (coalesced after
    its Initial); a server whose rustls took the early data opens them
    with the 0-RTT keys until the first 1-RTT packet. With the 1-RTT keys
    the client learns the answer: accepted, the server's limits may not
    have shrunk; refused, the 0-RTT packets are dropped unsent, its
    streams are gone and their numbers start again
    (`Event::ZeroRttRejected`), as quinn-proto does. rustls's session
    cache lets each ticket carry early data once per server.
  - Checked: early data read by the server from the first datagram and
    answered; a refusal and the stream reopened; our client's early data
    taken by quinn-proto during its handshake, and quinn-proto's by our
    server; the `conn` fuzz target's warm-up connection makes the next
    one resume with early data.

- Native, milestone 5 (done):
  - Unreliable datagrams (RFC 9221): `Config::datagram_frame_size` offers
    them; `send_datagram` (refused when the peer takes none or it does not
    fit one packet), `recv_datagram`, `Event::Datagrams`,
    `max_datagram_size`; DATAGRAM frames are ack-eliciting and congestion
    controlled but never sent again; past `Config::datagram_buffer` bytes
    the oldest go. Checked in memory (both ways, under loss, a full
    queue) and both ways with quinn-proto.
  - ACKs ride only on packets sent after something ack-eliciting arrived
    (or when one is due), not on every packet: 31 MiB in memory went from
    436.4M to 412.9M instructions (callgrind, -5.4%; quinn-proto 557.2M).
  - Connection IDs (RFC 9000, 5.1): `cids_wanted` and `add_cid` issue
    spare IDs (NEW_CONNECTION_ID, up to the peer's
    `active_connection_id_limit` or 8); packets to any of them are ours;
    the peer's are kept up to `Config::active_cid_limit` (4), and a raised
    retire_prior_to moves us to its lowest remaining ID and retires the
    rest (RETIRE_CONNECTION_ID); a peer retiring ours gives
    `Event::CidRetired` for the endpoint to forget it. Sequence numbers
    reused for another ID or token, IDs past the limit, a retirement of
    an ID never issued or of the one the packet came to all close the
    connection.
  - Stateless reset (RFC 9000, 10.3): `token::ResetKey` derives each
    ID's token (HMAC-SHA256), so an endpoint that forgot a connection
    can still answer for it (`packet::write_stateless_reset`); a short
    packet nothing could be read from that ends in the token of the
    peer's ID we use closes the connection (`Closed::Reset`), compared in
    constant time. Checked in memory, by quinn-proto's reset after its
    endpoint forgot our client, by quinn-proto's client taking our
    server's reset, and by the `conn` fuzz target forging resets with
    the ends' key.
  - Path validation and migration (RFC 9000, 8.2 and 9): datagrams come
    in with `handle_from` (the sender's address) and go out with
    `poll_transmit_to` (`Transmit::to`). A server follows its client to a
    new address when a packet from there is the newest yet and carries
    more than probing frames: it moves to a fresh ID of the client's,
    keeps congestion control and RTT when only the port changed (a NAT
    rebinding) and starts both afresh otherwise, holds to three times
    what it received there until a padded PATH_CHALLENGE is answered,
    and goes back to the last validated path if none is (three PTOs, at
    least 2 s). Probes from elsewhere are answered there and move
    nothing; clients drop datagrams from anywhere but the server, and no
    one moves before the handshake is confirmed. A client whose socket
    moved calls `migrate` (a new server ID, fresh congestion control, a
    PATH_CHALLENGE), unless the server sent disable_active_migration.
    Checked in memory (rebinding mid-transfer, a client moving, probes
    from elsewhere, an attacker's forwarded copy that fails validation),
    against quinn-proto both ways (our client moving under a quinn
    server, a quinn client rebinding under ours), over real loopback
    sockets (`tests/native_udp.rs` now sends where `Transmit::to` says),
    and in the `conn` fuzz target (the client's address changing with
    or without `migrate`, copies forwarded from other addresses).
  - What milestone 5 costs: the same 31 MiB in memory takes 426.5M
    instructions against 422.9M for the commit before it, built and
    counted again on the same machine and compiler (+0.8%; the cached
    reset token, the tail read in place and the cold path frames took
    back what they could). quinn-proto: 556.8M, so ours is 23% under.

- Native endpoint (done):
  - `native::endpoint`, without I/O like the connection: datagrams are
    routed by Destination Connection ID (ours name the endpoint, as
    quinn-proto's do through `route::HomeCids`), and a client's
    Initial is routed by the ID it chose until the handshake ends. A
    first Initial of 1,200 bytes or more makes a connection, draws a
    Retry once `retry_above` connections wait to be accepted, or a
    CONNECTION_REFUSED past `max_unaccepted` or once the endpoint is
    closed (the quinn-proto engine's bounds, 64 and 1,024). An unknown
    version draws a version negotiation; a short packet for an ID laid
    out as ours that is no longer known draws a stateless reset one byte
    smaller than it, at most one per 20 ms; one that ends in the reset
    token of a connection's peer goes to that connection first (a map
    by token, not a look at every connection). Spare IDs are issued as
    each connection takes them and stop being routed when the peer
    retires them. Checked in memory (a connection, Retry, refusal,
    version negotiation, a forgotten connection reset, a client moving
    to a new ID and address) and by the `endpoint` fuzz target (real
    handshakes, damaged and made-up datagrams, no answer larger than
    three times its datagram): clean over about 1.6 million runs in 15
    minutes.
- Native engine behind the public API (opt-in):
  - `src/engine.rs` puts either engine under `Endpoint`, `Connection`
    and the streams; with `unstable-native-quic`, `GIONG_QUIC_ENGINE=native`
    in the environment picks the native one when an endpoint is bound.
    `src/drive.rs` is `src/proto.rs` for the native endpoint: one per
    worker, GSO batches of up to ten datagrams of one size to one place,
    the cross-worker routing of `src/route.rs`, answers from the local
    address the peer sent to, and the same errors in the same words.
  - What the driver needed from the connection: stream reset and stop
    codes in events (a stream may be gone before they are read), a
    connection-wide send buffer with `Event::WriteRoom`, writes held to
    the peer's MAX_STREAM_DATA as quinn-proto holds them (HTTP/3's QPACK
    decoder stream cap relies on a writer seeing that), RESET_STREAM
    acknowledgements (sent again when lost, even once the stream is gone;
    `send_done` and `flushed` wait for them), keep-alive PINGs,
    `Event::StreamsAvailable`, stats, and stream priorities: streams with
    something to send wait in a queue by priority and take turns a packet
    each, where building a packet used to look at every stream.
  - The native server also refuses a version 1 ClientHello whose
    transport parameters are only under the drafts' codepoint
    (`missing_extension`, RFC 9001 8.2), as `src/crypto.rs` does for
    quinn-proto.
  - Checked: giong-quic's integration tests (`echo`, `route`, `config`)
    and giong-http's 87 HTTP/3 tests pass on it, in about the time they
    take on quinn-proto.

HTTP/3 interop on the native engine (`GIONG_QUIC_ENGINE=native`):
`scripts/h3-interop.sh` passes (Chromium fetches 24 of 24 at QPACK tables
0 and 4,096, aioquic's client 50 requests, giong's client 100 against
aioquic's server), and h3spec 0.1.15 passes 86 of 86, as on quinn-proto.
h3spec found three things, fixed:
  - Reserved header bits (0x0c long, 0x18 short) were not checked once
    both protections were off (RFC 9000, 17.2 and 17.3.1); they are now a
    PROTOCOL_VIOLATION.
  - A CONNECTION_CLOSE before the handshake is confirmed went only in the
    newest space we had keys for: a server that failed on the client's
    first datagram closed in a 1-RTT packet the client could not read. It
    now goes in every space with keys, coalesced (RFC 9000, 10.2.3).
  - A connection in the closing state still read what came in, so a
    handshake that had failed could complete on the next packet. It now
    only answers with its CONNECTION_CLOSE again (RFC 9000, 10.2.1).

Next, in order: the interop runner against quiche, ngtcp2 and msquic and
the benchmarks against quinn-proto over real sockets (milestone 6); then
the native engine as the default, and the eBPF steering measurement.

Not decided: giong-quic's MSRV. quinn-proto 0.11.19 needs Rust 1.85
(giong's libraries: 1.80); either pin an older quinn-proto for the fallback
or give giong-quic its own MSRV.
