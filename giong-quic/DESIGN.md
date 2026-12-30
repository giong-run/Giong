# giong-quic: design and status

Sections 1 to 5 were written as the prototype was built (branch
`feat/quic-prototype`, before 1.0) and as its milestones were done. Section 6
compares Gióng's own engine, the default since it, with quinn-proto.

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
- **A panic ends as little as it can.** One task drives an endpoint with all
  of its connections. What it calls of the application's runs with the panic
  caught (`engine::quietly`): the code rustls asks (certificates, verifiers,
  key logs, session stores), wakers, and what goes with a connection. That
  costs one connection, or one wake-up. After any other panic, one of the
  engine's own, nobody knows what state the endpoint is in: its connections
  are lost with an error, and another task drives a new endpoint on the same
  socket (`engine::start`). The runtime catches that panic, as it does any
  task's, so it costs nothing while there is none.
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
codes `GIONG-E3601`..`E3605`. `src/proto.rs` is the only file that knows
quinn-proto. The native engine implements the same internal surface
(`bind`, `accept`, `connect`, `stream`, `read`, `write`, `finish`, `stop`,
`close`). It came behind a cargo feature first and became the default once it
had passed the gates below.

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
from the environment, on the native engine and only in a build with
`--cfg giong_quic_interop`, which `run.sh` makes: `GIONG_QUIC_RETRY=always`
and `GIONG_QUIC_KEY_UPDATE_AFTER=<packets>`. Other builds do not read them.
Outside Docker the endpoint passes
handshake, transfer, retry, resumption, zerortt, http3, multiconnect
and keyupdate against itself on both engines; it does not take v2 or
connectionmigration (no preferred address yet), nor chacha20 as the client
(rustls takes no QUIC client that offers ChaCha20 alone, since 0.23.49).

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
  - `native::recovery`: the RTT estimate, the packet and time thresholds
    (which rise on a path that reorders, section 6), the probe timeout with
    backoff (capped), persistent congestion, CUBIC (RFC 9438, the default)
    and NewReno, and a token-bucket pacer (5/4 of window / smoothed RTT, in
    bursts of what that is in 2 ms, 10 datagrams at least and 256 at most).
  - In `native::conn`: lost CRYPTO, STREAM and control frames go again
    with current values; two probes per PTO with new data, or else what the
    oldest packets in flight carry, or a PING, and the first leaves out a
    packet number, which draws its ACK at once; the client's anti-deadlock
    probe; a full
    window or the pacer lets only ACKs out; a closing endpoint answers
    each datagram with another CONNECTION_CLOSE; draining lasts three PTOs
    and the idle timeout is at least three.
  - `native::mtu`: path MTU discovery (RFC 9000 14.3, RFC 8899): padded
    PING probes from 1,200 bytes up to `Config::max_mtu` (1,452) and the
    peer's max_udp_payload_size; the first probe tries the ceiling, the
    rest bisect; a size lost three times lowers the ceiling; lost probes
    are not congestion. Three losses of large datagrams, with only smaller
    ones acknowledged in between, are a black hole: back to 1,200 bytes
    for a minute.
  - ECN (RFC 9000 13.4, RFC 9002 7.1): received codepoints are counted
    per space and reported in ACK frames (a CE mark is acknowledged at
    once); from the first packet on, ten ack-eliciting datagrams go out
    ECT(0), fewer if a probe timeout comes first, and marking goes on only
    if the peer's counts add up to the marked packets it acknowledges (no
    counts, ECT(1), counts that drop or exceed what was sent, or every
    marked packet lost turn it off); a CE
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
    the peer's are kept up to `Config::active_cid_limit` (5), and a raised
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
  - Path validation and migration (RFC 9000, 8.2 and 9): datagrams come in with
    `handle_from` (the sender's address) and go out with `poll_transmit_to`
    (`Transmit::to`). A server follows its client to a new address when a
    packet from there is the newest yet and carries more than probing frames:
    it moves to a fresh ID of the client's, keeps congestion control and RTT
    when only the port changed (a NAT rebinding) and starts both afresh
    otherwise, holds to three times what it received there until a padded
    PATH_CHALLENGE is answered, and goes back to the last validated path if
    none is (three PTOs, at least 3 s). It follows 64 moves in a row without
    an ACK of anything sent since the last one, and no more until such an ACK
    comes: every path has a window of its own, and what went out on the ones
    before is remembered until something newer is acknowledged. A client from
    elsewhere is not followed to a loopback address (21.5.6). Probes from
    elsewhere are answered there and move nothing; clients drop datagrams from
    anywhere but the server, and no one moves before the handshake is
    confirmed. A client whose socket moved calls `migrate` (a new server ID,
    fresh congestion control, a PATH_CHALLENGE), unless the server sent
    disable_active_migration.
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
    Retry once `retry_above` connections wait to be accepted, and past
    `max_unaccepted` takes the place of one that gives way
    (`native/waiting.rs`) or draws a CONNECTION_REFUSED, as it does once
    the endpoint is closed (the quinn-proto engine's bounds, 64 and
    1,024). An unknown
    version draws a version negotiation; a short packet for an ID laid
    out as ours that is no longer known draws a stateless reset one byte
    smaller than it, at most one per 20 ms; one that ends in the reset
    token of a connection's peer, and comes from the last address that
    peer has proven, goes to that connection first (a map by token, not a
    look at every connection). The address matters because the peer picks
    the token: one of zeros would otherwise catch every datagram that is
    filled up with them. Proven, because anyone can put any address on a
    packet. Spare IDs are issued as
    each connection takes them and stop being routed when the peer
    retires them. Checked in memory (a connection, Retry, refusal,
    version negotiation, a forgotten connection reset, a client moving
    to a new ID and address) and by the `endpoint` fuzz target (real
    handshakes, damaged and made-up datagrams, no answer larger than
    three times its datagram): clean over about 1.6 million runs in 15
    minutes.
- Native engine behind the public API, opt-in at first:
  - `src/engine.rs` puts either engine under `Endpoint`, `Connection`
    and the streams; `GIONG_QUIC_ENGINE` (`native` or `quinn`) in the
    environment picks one when an endpoint is bound. The native one was
    behind the `unstable-native-quic` feature until it became the default.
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

The interop runner against quiche, ngtcp2 and msquic: `interop/RESULTS.md`.
Not started: the eBPF steering measurement.

## 6. The native engine against quinn-proto (December 2026)

The default one was quinn-proto when this was written.

Both engines were read side by side against the RFCs, area by area, and run
through the same tests, the same simulated paths and the same loopback
benchmark. Each difference that was a fault got a test that failed first,
then its fix. By area, what the native engine did wrong or slowly:

- **Speed.** An ACK cost a pass over everything in flight, and a frame a
  search through the stream's writes from the start: at 1 Gbit/s and 100 ms
  the sender spent most of its time there. Received data was copied twice.
- **On two machines** (25 Gbit/s, December 2026), which showed what loopback
  had not. An endpoint kept Linux's receive buffer of 212,992 bytes, and with
  128 busy connections on a worker more than that comes in one turn of its
  driver: both engines dropped 7 to 14 times what quinn did. Both ask for 2 MiB
  now (`common::room_to_receive`). And the pacer, once empty, let a datagram go
  as soon as there was enough for one, after 32 us at 200 Mbit/s and 100 ms, so
  that nearly each had a wake-up and a system call: 4,530 cycles for a KiB where
  quinn-proto took 2,820. It waits for what the rate sends in 1 ms or a 32nd of
  the round trip: 2,620.
- **Small requests.** A stream was looked up some twenty times for a request
  of one packet, in a B-tree by the engine and in a SipHash map by the
  driver; it is a hash map with a one-multiply hasher now, asked less often.
  A connection's ID, its state and its next timeout cost as much for every
  datagram, and are looked at once a turn. A server of 100-byte requests, 128
  at a time over 8 connections, took 15,500 instructions for one in user
  space and takes 11,000 (quinn-proto 14,400; callgrind, `bench/quic`).
- **Recovery and congestion control** (RFC 9002, 9438). Slow start ran on
  until it had lost up to a window of packets (HyStart++, RFC 9406, ends it
  when the round trip grows). The window grew in units of 1,200 bytes
  whatever datagrams the path carries, went on along the CUBIC curve while
  idle, and could be overrun by one datagram. The pacer lost a tick to every
  timer that fired late. A path that began to drop large datagrams stopped
  the connection for good (black hole detection, RFC 8899, 4.3). After more
  than 1,024 gaps, which a loss burst from 100 Mbit/s and 100 ms up can
  leave, the connection was closed: past the bound it now takes the packet
  for lost, and whole packets do not count against it. A peer that
  acknowledges what was never sent to it is found out by skipped packet
  numbers (RFC 9000, 21.4). The slower growth HyStart++ falls back to
  outlived the first slow start, so one after persistent congestion took
  three times the round trips (RFC 9406, 4.3). An MTU probe carried the ACK
  that was due, and took it along where the path dropped the probe.
  Losses of one flight declared one by one passed for a black hole, and the
  datagrams of a path with 5% loss were small for a minute; one lost probe
  of the largest size kept them 15 bytes short of it for good. What was lost
  waited, after a reduction, until a third of a window was acknowledged: one
  packet goes at once now, except into a queue that just overflowed. What
  was sent in the instant of the reduction counted as sent before it (RFC
  9002, 7.3.2; its pseudocode in B.5 has it so). The Reno-friendly window
  grew slower for the part of a datagram a small window cannot send. An ACK
  waited 25 ms for a second packet that a sender with a small window did not
  have: 1 ms after a hole in the data of a stream. One in the packet numbers
  is no sign of a loss, as senders leave numbers out on purpose.
  At 10% loss and more the engine lost time in four places. A probe timeout
  sent old data again although new data waited (6.2.4 asks for new data). A
  lone probe waited for the peer's delayed acknowledgement; it now skips a
  packet number, which draws one at once (RFC 9000, 13.2.1). The second probe
  was a PING where one packet was in flight. And a flight that had filled the
  window did not make it grow once the data had ended (7.8). Apart from
  speed, CUBIC's curve went on through a pause behind a full window; it
  stands still now from the moment the data ends until the window or the
  pacer holds data back again (RFC 9438, 5.8).
- **Paths that reorder** (RFC 9002, 6.1; RFC 9438, 4.9.2). Three packets
  acknowledged ahead of another made it lost and the window smaller, and the
  ACK that came for it a moment later was passed over: with 1% of the packets
  overtaken by 1 to 20 later ones, and none lost, 100 Mbit/s and 50 ms gave
  3.6 Mbit/s. quinn-proto 0.11.19 has the same fault, still there (3.3). A
  late ACK now makes the path more patient by a step: a packet is given up
  after 12, 48 and then 192 later ones instead of 3, or after 5/4 and then 3/2
  round trips instead of 9/8 (`recovery::Reordering`). Once every packet
  declared lost since the last reduction is acknowledged, within a probe
  timeout of it, the controller is what it was before: 81.0 Mbit/s, of 81.3
  without reordering. One packet that stays lost, a CE mark, persistent
  congestion or another path makes the reduction final. An ACK does not prove
  that the packet came: a peer can acknowledge what was lost once its data
  came again, and a hole in the stream tells it such a packet from a number
  left out. With an undo each time, such a peer took 66 to 75% of a link
  shared with quinn-proto. So a reduction is taken back only along with a
  step, three times on a path, also if the peer goes elsewhere and returns.
  What is left to it is that its losses are found a little later: 56 to 59%.
  Reordering by more than 192 packets or half a round trip still costs most
  of the rate. The receiver put a late packet in front of the data that
  waited byte by byte, 26,000 instructions each; it copies slices now.
- **Streams.** A stream that was reset kept what it had queued; writers
  waiting for room did not hear of room a reset made; a stream closed by a
  FIN of its own kept its credit; streams opened and reset before the
  application took them, empty ones too, did not count against the limit
  (the QUIC form of Rapid Reset, CVE-2023-44487). A STOP_SENDING for a
  stream the peer had acknowledged in full, or acknowledged behind it in the
  same packet, turned it into a reset one. One stream with much to write
  took all the room in the send buffer each time, and the others waited
  until it was done: whoever waits longest goes first now. A DATAGRAM larger
  than the path had come to carry held up those behind it.
- **Paths** (RFC 9000, 8 and 9). ACKs and losses of the old path moved the
  new one's window; the amplification limit missed MTU probes and closes
  and, where it held something due, left a deadline in the past; the path a
  peer seemed to leave was not challenged; the application was shown an
  address not validated yet. A client whose packets came from two addresses
  in turn got a fresh window at each change, which is no congestion control
  at all: each path keeps its own window, pacing and packets in flight, and
  its MTU search, for when it is back. The answer to a challenge in the
  packet that moved the path came on top of the three times that address
  may be sent. A path was challenged with the same eight bytes again and
  again, tens of times a second and hundreds of times on a short path, and
  one validated by a challenge below 1,200 bytes was not tried with a full
  one (8.2.1, 8.2.3), and could be the one to fall back to. Challenges
  double their distance, so few of them go, and a good new path under loss
  was given up for want of room: what the server sent used up the three times
  that address may have. Room for three short challenges is kept now, and a
  path given up is asked again while the old one is silent. Of 400 downloads
  whose client moves to a new network at 30% loss each way, 55 were given up
  instead of 160 at 40 kB and 69 instead of 201 at 400 kB; at 10%, 4 instead
  of 69 and 3 instead of 72. At 40 kB 130 of the 400 still end at 30% (267
  before): for 106 of them nothing from the new address ever reached the
  server. The answer to a challenge waited behind a
  congestion window full of lost packets for the next probe, by then tens of
  seconds away: the path failed validation until it came. A client's probe
  was answered to the connection ID of the path in use, which links the two,
  and probes from two addresses to one ID (9.5).
- **Handshake.** Early data went a round trip late behind a ClientHello of
  two datagrams, and was not sent again after a Retry; client datagrams
  could be shorter than 1,200 bytes; the previous key was dropped too early
  after a key update; an idle timeout of zero was over at once, and without
  one a keep-alive to a peer that is gone was sent, and remembered, for as
  long as the connection stood; new CRYPTO
  data was taken at a level already left (RFC 9001, 4.1.3), a message in
  clear text among it that came before the ServerHello. A Finished
  behind a CONNECTION_CLOSE in one datagram brought the connection back,
  with nobody to end it. Packets of version 2 were taken on a version 1
  connection.
- **What goes on the wire** (RFC 9000, 10.3, 17 and 19; RFC 9287). The QUIC
  bit was never clear for a peer that greases it, the spin bit always was; a
  PING was too short for a stateless reset to answer it; CONNECTION_CLOSE
  did not name the frame that broke a stream rule. A stateless reset with a
  long header, or of a server without connection IDs, went unnoticed.
- **Endpoint and driver.** One damaged first Initial kept a client out until
  the idle timeout; noise filled the places of clients that wait; early data
  behind the Finished, and a late copy of the first Initial, went astray;
  forged source addresses, and copies sent to another address of the
  server, changed the address answers go out from. A closed connection was
  kept for as long as its peer went on sending. A client that kept its
  handshake going without finishing it kept its place, and 1,024 of them
  kept everyone else out: a handshake has 30 seconds now, whatever comes,
  and when no place is free the network that holds the most gives one up,
  or a handshake older than three (`native/waiting.rs`, the rule of both
  engines).
- **Moving a server between the engines.** Tickets outlive the process, and
  quinn's client remembers the server's limits with them: ours offered to
  keep 4 connection IDs where quinn-proto offers 5, and a quinn client with
  early data failed its connection over it (RFC 9000, 7.4.1). It is 5 now,
  and `native/interop.rs` checks a ticket from one engine on the other.
  A server that restarts on the other engine with the same
  `stateless_reset_key`, either way round, ends the connections from before
  at once. The tickets and address tokens of the server before are of no
  use to it, as after any restart (each makes keys of its own): it refuses
  the early data, passes over the token and completes the handshake
  (`tests/switch.rs`).
- **Setting up a connection** cost more than it had to: the padding of every
  datagram was read a byte at a time, the keys of the next key phase were made
  with the first (`conn::NEXT_KEYS_AT` now waits until a connection lasts),
  CRYPTO data was copied in and out of the reassembly buffer, each connection
  ID was a system call, and a client kept what it had sent in its handshake.
  A full handshake takes 22% (client) and 38% (server) fewer instructions
  than on quinn-proto; more than 95% of what is left is rustls and
  cryptography. The next phase's keys are put off, not saved: a connection
  that lasts holds them as before
  ([measured](../bench/results/quic/native-engine-2026-12/README.md#setting-up-a-connection)).
- **After a transfer** a connection stayed as large as its busiest moment:
  94 kB for a client and 84 kB for a server after 1 MB each way (quinn-proto
  35 and 34), and 2.7 MB for both ends of a stream left open after a megabyte
  in 50-byte writes. The room goes back at the end of the turn a burst is
  over in (`shed!`): 16 and 11 kB are left, and the driver frees send buffers
  nobody used for a second. Under way, a sender holds 64 kB beside the data at
  100 Mbit/s and 50 ms (quinn-proto 80), a receiver 2.3 kB (41).
- **Full datagrams are all of one size.** They went 11 bytes short of the
  MTU, and a lost piece that had travelled with an ACK left a few bytes more
  when it went again without one. Such a datagram, a little smaller than those
  a full queue dropped, told the MTU search of a black hole, and a two-way
  transfer went on in 1,200-byte datagrams for a minute. The STREAM header is
  measured now, and a packet that streams fill is padded over the bytes no
  frame fits in. The search must stay strict: one that took a datagram a few
  bytes smaller as a sign against a black hole left a stream standing still
  for good on a path narrower by eight bytes, where the application's own
  datagrams just fitted.
- **What a peer with a connection of its own could do.** It picked a
  stateless reset token that swallowed other clients' first packets; had
  twelve times what it sent go to an address not validated, when its early
  data came late in several packets of one datagram; had what it was sent
  remembered without a bound by changing its address with every packet and
  acknowledging nothing, or only what is not remembered; and a handshake not finished held up to 256 KiB of
  1-RTT packets that came too early. Each has a test and a row in
  [docs/ATTACKS.md](../docs/ATTACKS.md).

**Sentence by sentence.** RFC 9001, 9002, 9221 and 9368 were then gone
through for what binds an endpoint, and what no test held got one where it
shows without sockets (`native/conn/tests/rfc.rs`). That found:

- **A handshake that never ended.** A server answers early data before the
  client can read the answer, and the answer fills the window. Handshake
  data found lost then waited for room in it, with no timer to say when: 5
  of 1,000 simulated handshakes at 10% loss, with 10,000 bytes to send, sat
  until the idle timeout. It arms the probe timeout now, which needs no room.
  quinn-proto 0.11.19 has a fault with the same outcome, still there: with it
  on both ends 12 of 2,000 such connections at 10% loss were given up. It
  takes a server that accepts early data, which is off unless asked for.
- **Probe timeouts** bring what the next packet number space has in flight
  along (RFC 9002, 6.2.4): 2,000 requests through 30% loss took 474 ms on
  average instead of 577, and 4 s instead of 6 at the 99th percentile.
  It is not better everywhere: of 10,000 full handshakes with a small
  certificate at 20% loss the mean fell from 1,210 to 1,157 ms and the 99th
  percentile rose from 4.8 to 5.4 s, since the probes are fuller and fewer.
- **Persistent congestion** was not seen where the endpoint also sent ACKs,
  left out a packet number or lost an MTU probe meanwhile.
- **Keys.** A key update below a packet of the old phase was followed; a
  forged packet with an old number in the other phase was dropped without
  being opened, which shows in the time it takes (RFC 9001, 9.5); the
  CONNECTION_CLOSE of a used up key went past its limit.
- **Versions.** The parser reads version 2, for the endpoint to answer, and
  a connection took version 2 packets sealed with the version 1 keys. The
  version a peer says it chose was not compared with the one in use.
- **Copies.** A packet with stream data past the limit on gaps was handled
  without a note of its number, so each copy delivered its datagram again.
- **The rest.** HANDSHAKE_DONE went out behind the first MTU probe; two TLS
  messages QUIC forbids closed with an alert instead of PROTOCOL_VIOLATION;
  a `max_datagram_frame_size` of 0 was taken for a limit; an ACK of early
  data the server had refused went by.

Left as they are: a burst of the pacer may be longer than the initial window
(RFC 9002, 7.7, a SHOULD), since a millisecond at 1 Gbit/s is ten times that
window; the initial window stays at 12,000 bytes when larger datagrams are
found (RFC 9002, 7.2); and the read key before the last goes with the first
packet after three probe timeouts, not by a timer (RFC 9001, 6.5), which would
wake idle connections for a key no later one derives from.

Both engines had these, fixed in both: several tasks waiting in `accept`
(one was woken), many polls that waited piling up wakers, a GSO batch
refused for its size, datagrams that could be fragmented on the way, and what
the drivers did when the socket was full, which is most of the time where the
interface is slower than the server: each batch waited for room in a task of
its own and later ones passed it, which looked like loss, and the windows of
all connections went into that queue. The batches wait in order now, a
connection builds nothing while there are any, and those that have more stand
in line. First in it is the one that has sent least since the peer last had
everything, in classes from 16 KiB to 16 MiB, each four times the one before;
those of a class take turns, and every fourth place is for whoever has waited
longest. In turn alone, an answer of 1 MB beside 20 downloads got a 21st of
the link and took 4.6 s. The windows do not grow meanwhile, but for what was in
flight while they were full (RFC 9002, 7.8): the false losses had kept them
small. And the time in line counts for the pacer, or a connection would get no
further than one burst each time there is room. quinn-proto knows none of
that. It takes a connection that was not asked for all it has for limited by
its window, so the controller around its CUBIC is told, and gives it a window
too large to be paced for as many datagrams as the pacer would have let go.

Nor does a short answer wait for the batch that waits for room: the kernel says so only
when half of its buffer is free, and the answer would then be behind that batch. What a
connection sends goes into the full socket at once while that is less than 16 KiB since
its peer last had everything, if nothing else for that peer waits; for that moment the
socket's buffer is made larger. No more than half a buffer goes past any one batch, or
downloads would get nothing beside enough short answers.

No order helps with what is in the socket already: 200 kB, which is 35 ms at 50 Mbit/s on
each round trip of every connection, and four times that with four workers. So while
connections stand in line, the sockets of an address hold together what the interface
takes in 4 ms, but at least 8 kB each (`src/depth.rs`); one with a short answer to send,
of 16 KiB to 1 MiB so far, four times what the others do. How much that is they measure:
the kernel says what is still in a socket (`TIOCOUTQ`), and the rest of what went in is
out. A socket that has run empty when its worker comes back to it may have been given too
little: all of them get twice as much then, and half of that again after a second without,
or later if that was too soon. But whatever is sent waits longer for that, so one socket
that is empty now and then is no reason, as the interface has the others' to send: all of
them have to be empty at once for more than a 50th of the time, or one of them for more
than a quarter of it, whose connections get less than the others' then. In the latter case
they get no more than the kernel's buffer. Otherwise it may be more than the kernel's
buffer, up to twice as much, where that is out in 16 ms: a worker that needs 3 ms for a
pass cannot keep an interface of 200 Mbit/s busy with less. If less goes out than before,
by a fifth or more, they hold four times as much for one look at the rate. If more goes
out with that, twice in a row, another program's queue is in the way, and the sockets have
the kernel's buffers back for a while; if not, the interface has become slower, and that
is the rate from then on. They have those buffers, too, when nothing has waited for a
second. Where the kernel does not say what is in a socket (macOS, Windows, gVisor), it is
left alone.

Datagrams for a neighbour that no longer answers stay in a socket for 3 s, and
would soon fill a small buffer. So when a batch waits for longer than the interface
can account for, all the sockets have the kernel's buffers for half a minute: not
only the one that is full, because who has more in the interface's queue gets more
of it. What the interface accounts for depends on its queue. If that is first in,
first out, a batch waits for what is in the sockets, and for no more. If it takes
turns by flow (`fq_codel`, which most distributions set, or `fq`), one batch of every
other connection may go first. A socket counts as full of such datagrams

- if, for 0.1 s or more, less than a 64th of its part left it while eight times what
  is in all of them left the others;
- if nothing left any of them for 0.1 s or more, and for longer than the interface
  takes for twice what is in them and once what sockets nobody waits for put in. It
  is 0.4 s while there may be batches of 64 kB, which sockets make that have the
  kernel's buffers: one takes 0.1 s if the interface has just fallen to 5 Mbit/s;
- or if for a second or more, and for longer than that, less left all of them than
  was in them.

Some things are better with the kernel's buffers all the time. The first two are by
the model of an interface that the tests of `depth.rs` use, which is first in, first
out:

- Sockets that are full of datagrams for machines that died stand still until that
  is seen. With one such machine beside random load, 0.04% of what the interface
  takes was lost by it on average and 1.3% at most, in 60 runs of 30 s. In 496 with
  more of them or slower interfaces, 0.5 Mbit/s to 1 Gbit/s for up to 64 sockets, it
  was 3.4% at most.
- When the interface itself stands still for 0.1 s or more, that looks the same, and
  the queue is as long as before for half a minute. So does one that becomes some
  forty times slower while nobody sends: with a rate that changes every 20 s, that
  happened in 1 of 204 changes, from 200 to 5 Mbit/s.
- An interface that takes turns by flow may make a batch wait for longer than these
  limits when eight workers or more have about a hundred busy connections each, by
  the same model with such a queue. The sockets have the kernel's buffers for part of
  the time then, or for all of it. With 20 for each worker, that happened in one of
  224 runs, on an interface of 1 Mbit/s for two of them.
- Somebody in the server's own network can bring the kernel's buffers back whenever
  they like, by having it answer to addresses that nobody has.
- Another program that keeps its own socket full gets more of an interface that is
  first in, first out: until the looks at the rate have found it, and for good if
  that costs less than a fifth of what went out before (by calculation, 41% are left
  instead of 50% for one worker at 600 Mbit/s, and 81% instead of 89% for eight at
  2 Gbit/s).
- While one worker always has a short answer to send and the others have none, its
  connections get four times what those of another worker do: with four workers, the
  downloads of the others get a seventh each instead of a quarter.
- The sockets know one rate. If an address is that of several interfaces (`0.0.0.0`
  with a slow uplink and a fast local network), who is behind the fast one gets
  about as much as those that wait for the slow one, for as long as there are any.
  With the kernel's buffers, too, but only when these have more than about 100 kB to
  send. And when a socket for the fast one runs empty, all of them may hold twice
  the kernel's buffer, which is twice the queue for the slow one. An endpoint for
  each interface knows each rate.

On an interface of 50 Mbit/s that lost nothing, 20 downloads from four workers
had 1,150 to 1,340 packets declared lost in 12 s, and a request of 100 bytes beside
them took 0.12 s and up to 1.8 s; none, 12 ms and up to 42 ms now. An answer of 1 MB
beside them, with 100 ms on the way, took 1.4 to 1.8 s and takes 0.94 to 0.96 s.
Beside 3 downloads it takes 0.80 to 0.87 s where it took 0.79 to 0.88 s, and those
get 62 MB in 12 s instead of 39 to 53, which the false losses had kept them at. What
that costs is an answer beside them from a worker that is away for 3 ms at a time:
0.94 s instead of 0.87, and 1.02 s instead of 0.86 on the native engine. While the
interface changed between 5 and 200 Mbit/s every 20 s, 142,502 of 16.4 million
packets were declared lost, and 16 of 16.2 million now
(`bench/results/quic/native-engine-2026-12`).

`idle_timeout(0)` was a fault of each in its own way: quinn-proto's
server answered nobody, the native one ended every connection at once.
`SendStream::acknowledged` after a reset failed on quinn-proto with
the peer's code if the peer had stopped the stream and the acknowledgement
was not there yet. A server whose limits went down while its TLS session
store lived on took early data all the same, and the client closed the
connection (RFC 9000, 7.4.1): sessions are kept with the limits they were
made under, and one from higher limits is not found, so that client does a
full handshake. A token of the server's that leaves no room for the handshake
in the client's Initial packets, from a Retry or kept from a NEW_TOKEN frame,
was a fault of each in its own way too: `connect` never returned on
quinn-proto and ran to its timeout on the native one. It fails at once
with the reason now, and a token of more than 512 bytes is not kept. The
native engine counts the room beside the longest connection ID there is, as
the server may change its own after the Retry: it takes a Retry token of up
to 1,125 bytes.

**What RFC 9000 requires**, sentence by sentence, with the function that does
it and its tests, is in [docs/rfc9000.md](docs/rfc9000.md), what is not met,
or in part, first.

**How the two are held together.** `tests/parity.rs` is the behaviour users
see, the same on both. CI runs giong-quic's integration tests, giong-http's
HTTP/3 tests and attacks, h3spec and `scripts/h3-interop.sh` on each engine
(`quinn_proto` in `scripts/check.sh`, and `ci.yml`), and the first two under
the sanitizers; on macOS, on Windows and in the HTTP/3 fuzz targets the
default engine alone, beside quinn-proto's own tests in `src/proto.rs`. The `conn` fuzz target
also checks that no deadline stays in the past once it was served, and that
the server never sends an address it has not validated more than three times
what came from it.

Mutation testing (December 2026, on the engine as it was before the work on
heavy loss, reordering and memory was merged): 800 changes of one spot each in
`src/native`, all in one binary and chosen at run time. The unit tests, 45 of
them new or extended for this, notice 589; 211 go unnoticed. Two of those were
in lines that did nothing and are gone; the others are equivalent, in lines
that only save time or memory, or without a test, and most have not been
sorted into these three. Of the 209, 66 were also run against the slow
simulations, which noticed none. No change showed a fault in the engine. Three
older tests could not fail for what they claimed and were repaired.

`src/native/conn/tests/hostile.rs` plays a client that was let in and sends
what it likes from its own addresses and from others', and counts for each
address what came from it and what went there until it answered.

`src/native/conn/tests/strangers.rs` plays with the driver of either engine
as clients it does not know yet do, many at once: honest ones, and hostile
ones that send first packets of any size, cut, damaged, late, twice and from
others' addresses, versions nobody speaks, packets for no connection, early
data and tokens again and again, and stop anywhere. It counts for each address
as well, and checks the timers, the places, the heap, that the honest clients
get in, and that nothing is left once all are gone.

`src/native/torture.rs` plays whole hosts against each other, each on either
engine: endpoints with several connections, applications that act at random
and a network that loses, copies, damages, cuts, delays and reroutes, on
virtual time and from a seed. After every step the engine's books, every
byte and every end of a stream are checked; then the network turns good and
everything has to end. A failure names its seed, which does the same again;
`GIONG_TORTURE_RUNS=20000` runs more than the few seeds of the test.
It knows these faults of quinn-proto 0.11.19 and steps around them: a server
whose data before the end of the handshake fills the congestion window and is
all lost falls silent for good, HANDSHAKE_DONE unsent; so does one whose
client's address changes while what it sent on the old path fills the window;
the end of an empty stream sent as early data is not sent again after a Retry;
a connection closed by its first datagram has no idle timeout; after
a key update of its own it may start another before the peer has followed, if
the peer updates at the same moment (it is only told to where the peer has); a
server ends a handshake for a Retry, which nothing protects, so that one
changed bit in a Handshake packet is enough; and a server gives a client's new
port three probe timeouts of the old path to prove itself, which starts over
for ever where the round trip takes longer; and a RESET_STREAM that comes twice
has the bytes that never came counted twice, so that with the window used up
the peer is told of a FLOW_CONTROL_ERROR it did not make.

`GIONG_TORTURE_HARD=1` plays a harder game with each seed: windows of a few
hundred bytes, streams that pause before their end or are left unread while the
others have to go on, one direction silent for seconds, clocks that stand
still, clients that move back and forth, new keys all the time. On the good
network at its end no connection may be silent for longer than a round trip and
a delayed ACK. It found a stream that stood still for good where the path came
to carry less and nothing but ACKs alone got through, and a client with early
data that waited 26 ms after a Retry.

The driver of quinn-proto (`src/proto.rs`) steps around more of them,
and the simulation does as it does:

- The loss timer of a server whose client's address changes stays as it was
  for the old path. It could wait for ever, and in debug builds it failed an
  assertion that ended the driver (`State::process` sends on the new path
  before it looks at the timers, and has a path taken back answer a PING).
- A peer is followed to eight addresses in a row that it does not answer
  from, and to one more each second. What comes from yet another is read as if
  from the address it has (`Conn::comes_from`).
- An address nobody has answered from is sent three times what came from it.
  quinn-proto counts whatever names the connection, from any address: 13,200
  bytes went out for 1,516. It is not asked for more than that (`Conn::held`),
  one datagram at a time, as one it has made and that is not sent counts as
  lost and holds the PATH_CHALLENGE back. During the handshake it gets
  nothing from another address, which it does not read but sends the first one
  three times as much for: 7,400 bytes for 1,200, and more for more.
- The answer to a PATH_CHALLENGE from elsewhere goes if at least 400 bytes
  came from there (`Conn::may_go`): it has 1,200, whatever came.
- A closed connection that nobody has a handle to goes after six round trips,
  a second at least and five at most (`Conn::lingers`). Its closing period
  has the client's max_ack_delay in it three times, up to 49 seconds, and
  quinn-proto keeps all it had to send for that time.
- A stream that was reset is not stopped again, which gave its unread bytes
  back to the connection's window twice, and one that is stopped after the
  peer has ended it gives its place back at once (`Shared::stop`). The peer
  hears of each free place when it is near its limit (`tell_places`).
- A stream the peer has stopped is reset when `finish` is refused for it
  (`Shared::finish`).

What stays, as only quinn-proto can change it:

- A client that is let in draws a PATH_CHALLENGE of 1,200 bytes, 1,452 where
  the server has data for it, to an address it forges with a packet of 33 (RFC
  9000, 8.1, allows 99), for as many addresses as it is followed to.
- An address that is not proven is sent up to one datagram more than three
  times what came from it: 4,410 bytes for a new client's 1,243. quinn-proto
  starts a datagram while anything is left of the limit.
- A client whose packets go out by two addresses in turns, more often than its
  answers take, loses about half of those from the second one: each return
  begins the proof anew.
- Up to an eighth of the connection's window is held back until more is read:
  with more than seven eighths of it full of data nobody reads, the other
  streams stall though there is room. The native engine tells a peer that has
  used the window up of whatever is free, at the price of a MAX_DATA frame for
  each read while the window stays full.
- A datagram with the end of the handshake and the first packet of a client's
  new address counts for the old one, so that nothing may go to the new one
  before more comes from it. If the loss timer goes off meanwhile, a debug
  build stops at an assertion; a release build goes on.

**What neither does:** QUIC v2, a server's preferred address, and waiting
before the next receive when the socket keeps failing. **Where they differ:**
both send DATA_BLOCKED and STREAM_DATA_BLOCKED when the peer's limits hold a
write up; the native engine also sends STREAMS_BLOCKED, each once for a limit.
The native engine holds a writer to its stream's credit and the send buffer,
not to the connection's credit; data past that waits in the buffer. CUBIC's
Reno-friendly window, which decides where a path loses 3% of its packets and
more, grows by the bytes acknowledged on the native engine, as RFC 9438 (4.3)
has it, and by the time since the loss on quinn-proto, as RFC 8312 had it.
That time runs on while the sender recovers and while ACKs are held back, and
quinn-proto rounds the window up to whole datagrams. At 3 and 5% all else in
recovery is level: with quinn-proto's CUBIC in it the native engine has
quinn-proto's goodput. Sending to quinn-proto its goodput is 1% lower at 3%
loss and 5% lower at 5%, and higher up to 1%; the native engine on both sides
is ahead up to 3% and level at 5% ([measured, with the
account](../bench/results/quic/native-engine-2026-12/README.md#heavy-loss-where-the-difference-comes-from)).
With more random loss quinn-proto is still faster with a long transfer: 1 MiB
from the native engine takes up to 11% longer at 5%, 1.09 to 1.63 times as
long at 10%, 1.27 to 2.70 times at 20% and 1.44 to 3.12 times at 30%, the most
at 2 ms of round trip (a quinn-proto receiver,
[100 seeds](../bench/results/quic/heavy-loss-1.6.44/README.md)). quinn-proto's
window grows with time, also while the sender waits for a probe timeout; RFC 9438 lets it grow with
what is acknowledged. Answers of 1 kB take the same time on both within the
error, or a little less on the native engine; those of 10 kB take 8 to 24%
longer on it at 5 to 20% loss, those of 100 kB 15 to 49% longer from 5% on
([measured](../bench/results/quic/native-engine-2026-12/README.md#10-loss-and-more-and-short-round-trips)).
On a path that reorders, the native engine tells a late packet from a lost one
and quinn-proto does not, so of two flows on such a path the native one gets
more: 75% at 20 Mbit/s and 50 ms with 0.1% of the packets reordered.

**On two machines** (25 Gbit/s, 2026-12-29, [results](
../bench/results/quic/two-machines-2026-12/README.md)) the native engine had
the least CPU of the servers compared in every row and the highest rate where
the interface was not the limit. Real loss agreed with the simulated path: 13
to 17% more than quinn at 0.1%, 8 to 17% at 1%, 3 to 6% at 3%, and 4 to 7%
less at 10%. It has had three hours of 1 MiB answers at the interface's limit
and two hours of HTTP/3 connections that come and go on each driver, with no
failure. **What is not known yet:** a longer soak, and an interface faster
than 25 Gbit/s. The numbers above this paragraph are from loopback, from the
simulated path or counted instructions.

What else a program can notice when its engine changes. The public items were
called on both engines side by side, with either at the other end, and what
both must answer alike is in `tests/parity.rs`, for HTTP/3 in
`giong-http/tests/h3_engines.rs`. These are the differences found and left; a
call in a state nobody tried may hold another:

- A stream the peer stopped is reset by the native engine at once, with the
  peer's code (RFC 9000, 3.5), and by quinn-proto when the program calls
  `finish`, resets or drops it. After a `reset` of the program's own that was
  acknowledged, `SendStream::stopped`, `write` and `finish` still give the
  peer's code on the native engine (`GIONG-E3604`) where quinn-proto has
  forgotten the stream (`GIONG-E3603`).
- A unidirectional stream gives its place back when its last byte was read
  on the native engine, on quinn-proto once the read after it has said that
  the stream is over.
- `Connection::set_priority` of a stream the peer has not opened yet is
  `false`, as documented, on the native engine and `true` on quinn-proto.
- `Connection::stats`: a server on quinn-proto leaves the client's first
  datagram out of what it received.
- A server on quinn-proto gives its clients no address tokens (NEW_TOKEN),
  as giong-quic builds it without the cargo feature that needs; the native
  one gives two. So with a flood of clients a known one is asked for its
  address again (a Retry, one round trip) on quinn-proto only.
- `TransportConfig::keep_alive` of a nanosecond has quinn-proto send as fast
  as it can (1,300 to 3,000 datagrams in 200 ms, as the machine allowed), the
  native engine 8 datagrams in that time. Zero is no keep-alive on both.
- `Connection::remote_addr` of a client that moved is its new address when it
  has answered from there on the native engine, on quinn-proto with the next
  packet the server sends after that.
- `Endpoint::connect` to an address where nobody is ends 75 ms later on the
  native engine when the idle timeout is under three seconds (3.075 s, not
  3.0): it counts the peer's longest delay of an ACK into the three PTOs it
  waits at least, quinn-proto only once the handshake is over.
- `TransportConfig::max_streams`: quinn-proto makes room for every stream it
  allows when a connection starts, the native engine for those there are.
- Both write `tracing` events, but not the same ones. quinn-proto has one or
  more for every packet and frame at TRACE (171 for a connection that opens,
  both ends together), and shows a connection that opens, closes or times out
  at that level only. The native engine has none for a packet that is as it
  should be: at DEBUG a connection that is there, moves or ends, with the
  peer's address and the reason, and the clients turned away; at TRACE what
  is lost, probed for, does not open or comes from elsewhere
  (`tests/events.rs`). `conn` names the connection in each: the connection ID
  the client chose for the server first, which both ends know and which stays
  when the IDs in use change. Of what the peer chooses the length of, a
  reason and a list of versions, a line has the start. Where nobody listens a
  transfer of 16 MiB takes 424.9 M instructions with them and 424.4 M without
  (both ends, medians of 16 runs that lie 1.9% apart), small requests and
  handshakes the same to 0.02%.
- A quinn-proto server also takes the drafts 29 to 34 of QUIC, the native
  one version 1 alone.
- Seven transport error codes read shorter on the native engine:
  PROTOCOL_VIOLATION is "detected an error with protocol compliance", without
  quinn-proto's "that was not covered by more specific error codes". The
  `GIONG-E` codes and the reason after them are the same.

The same on both: the endpoint's task sends the CONNECTION_CLOSE and ends with
its runtime. A program that ends with connections open, or right after closing
them, tells no peer, and they wait for their idle timeouts. With
`Builder::shutdown_grace`, or once every handle is dropped and
`Endpoint::connections` is 0, all were told (`tests/parity.rs`).

giong-quic needs Rust 1.85, above giong's 1.80, for as long as quinn-proto
is a dependency.
