//! Known attacks on QUIC stacks, against the native engine: each published
//! quinn-proto advisory of 2023-2026 (RUSTSEC-2023-0063, 2026-0037,
//! 0185, 0338, 0339, 0341, 0342, 0523, 0524), s2n-quic's RUSTSEC-2026-0676
//! and the frame floods any peer can send, with a bound on the heap the
//! attacked connection holds and the time it spends; and the frame probes
//! of QUIC-Attacker (USENIX Security 2026). `docs/ATTACKS.md` lists them.
//!
//! The hostile peer's frames go straight into the server's frame
//! handling, as if they came in authenticated packets (the AEAD is not
//! what is tested): `inject`. Heap is counted per thread by this test
//! binary's allocator ([`Counting`]), and every test runs on a thread of
//! its own.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use super::*;
use crate::native::varint;

// ------------------------------------------------------------------ heap

/// The system allocator, counting the bytes each thread holds.
struct Counting;

thread_local! {
    static LIVE: Cell<i64> = const { Cell::new(0) };
    static PEAK: Cell<i64> = const { Cell::new(0) };
}

fn note(delta: i64) {
    let _ = LIVE.try_with(|live| {
        let now = live.get() + delta;
        live.set(now);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
    });
}

// SAFETY: every method passes the call on to `System` unchanged and only
// counts what it did.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note(layout.size() as i64);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            note(layout.size() as i64);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(ptr, layout) };
        note(-(layout.size() as i64));
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.realloc(ptr, layout, new) };
        if !p.is_null() {
            note(new as i64 - layout.size() as i64);
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// The CPU time this thread has used: the clock on the wall also counts the
/// time a busy machine gave to others, or stood still.
#[cfg(unix)]
fn ran() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the clock's ID is a constant of the platform, and `t` is this
    // function's to write.
    let r = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    assert_eq!(r, 0, "a thread knows its CPU time");
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

#[cfg(not(unix))]
fn ran() -> Duration {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

/// Where a measurement starts: the heap this thread holds now.
struct Mark {
    live: i64,
    start: Duration,
}

fn mark() -> Mark {
    let live = LIVE.with(Cell::get);
    PEAK.with(|p| p.set(live));
    Mark { live, start: ran() }
}

impl Mark {
    /// Asserts the thread held at most `bytes` more than at the mark, and
    /// spent at most `optimised` (eight times that in a debug build, and
    /// three times again off Linux).
    fn within(&self, bytes: i64, optimised: Duration, what: &str) {
        let peak = PEAK.with(Cell::get) - self.live;
        let took = ran() - self.start;
        eprintln!("attack cost: {what}: heap {peak} B, time {took:?}");
        assert!(peak <= bytes, "{what}: held {peak} bytes, bound {bytes}");
        if cfg!(any(giong_tsan, giong_asan)) {
            return;
        }
        let bound = if cfg!(debug_assertions) {
            optimised * 8
        } else {
            optimised
        };
        // The bounds were measured on Linux runners. The macOS and Windows
        // runners have fewer and slower cores for the same parallel tests
        // (merge-queue runs, debug builds: 3.6 s against 1.6 s and 26 s
        // against 16 s on macos-26 for giong-quic, 11.6 s against 8 s and
        // 25 s against 24 s for giong-tls), while a cost that grows with
        // the input goes far past any small factor.
        let bound = if cfg!(target_os = "linux") {
            bound
        } else {
            bound * 3
        };
        assert!(took <= bound, "{what}: took {took:?}, bound {bound:?}");
    }
}

const KIB: i64 = 1024;
const MIB: i64 = 1024 * 1024;
const MS: Duration = Duration::from_millis(1);

// ------------------------------------------------------------- the peer

fn v(out: &mut Vec<u8>, value: u64) {
    let mut b = [0; 8];
    let n = varint::encode(value, &mut b).expect("a varint");
    out.extend_from_slice(&b[..n]);
}

/// A frame of type `ty` with varint fields `fields` and then `bytes`.
fn fr(out: &mut Vec<u8>, ty: u64, fields: &[u64], bytes: &[u8]) {
    v(out, ty);
    for &f in fields {
        v(out, f);
    }
    out.extend_from_slice(bytes);
}

/// A client-initiated bidirectional stream.
fn client_bidi(index: u64) -> u64 {
    index << 2
}

impl Pair {
    fn established(config: Config) -> Pair {
        let mut p = pair(config);
        p.run(|_, _| {});
        assert!(p.client.is_established() && p.server.is_established());
        p
    }

    /// `payload` as the frames of an authenticated 1-RTT packet from the
    /// client, as `fuzz_frames` hands them in.
    fn inject(&mut self, pn: u64, payload: &[u8]) {
        self.inject_in(SpaceId::Data, Kind::Short, pn, payload);
    }

    /// `payload` as the frames of an authenticated packet of `kind` from
    /// the client.
    fn inject_in(&mut self, space: SpaceId, kind: Kind, pn: u64, payload: &[u8]) {
        let conn = &mut self.server;
        if matches!(conn.state, State::Draining | State::Closed | State::Closing) {
            return;
        }
        if let Err(e) = conn.handle_payload(self.now, space, kind, pn, payload) {
            conn.fail(e);
        }
    }

    /// The transport error the server closed with, if it did.
    fn server_closed_with(&self) -> Option<u64> {
        self.server.close.as_ref().map(|(_, e)| e.code)
    }
}

/// Packet numbers for injected packets, above anything the pair sent.
const PN: u64 = 1 << 20;

// -------------------------------------------------------------- attacks

/// RUSTSEC-2026-0523 (quinn-proto, September 2026): a MAX_STREAM_DATA
/// frame naming a peer stream far beyond MAX_STREAMS opened it and every
/// stream below it, more than 2^40 of them. The same for every frame that
/// names a stream: each must close the connection with STREAM_LIMIT_ERROR
/// and open nothing.
#[test]
fn frames_naming_streams_beyond_the_limit_rustsec_2026_0523() {
    let far = client_bidi(1 << 40);
    type Build = fn(&mut Vec<u8>, u64);
    let frames: [(&str, Build); 5] = [
        ("MAX_STREAM_DATA", |o, id| fr(o, 0x11, &[id, 1000], &[])),
        ("STOP_SENDING", |o, id| fr(o, 0x05, &[id, 0], &[])),
        ("RESET_STREAM", |o, id| fr(o, 0x04, &[id, 0, 0], &[])),
        ("STREAM_DATA_BLOCKED", |o, id| fr(o, 0x15, &[id, 0], &[])),
        ("STREAM", |o, id| fr(o, 0x0a, &[id, 1], b"x")),
    ];
    for (name, build) in frames {
        let mut p = Pair::established(Config::default());
        let m = mark();
        let mut payload = Vec::new();
        build(&mut payload, far);
        p.inject(PN, &payload);
        assert_eq!(
            p.server_closed_with(),
            Some(code::STREAM_LIMIT_ERROR),
            "{name}"
        );
        let mut accepted = 0;
        while p.server.accept_stream().is_some() {
            accepted += 1;
        }
        assert_eq!(accepted, 0, "{name}: streams opened");
        m.within(64 * KIB, 10 * MS, name);
    }
}

/// RUSTSEC-2026-0524 (quinn-proto, September 2026): a client kept a Retry
/// token of any length and put it in every Initial; when the token left
/// no room in a 1,200-byte datagram, building the packet panicked (debug)
/// or asked for more than 10 GiB (release). Anyone who sees the client's
/// first Initial can forge such a Retry. The client must close or go on,
/// never panic, never send a datagram over its limit.
#[test]
fn a_long_retry_token_rustsec_2026_0524() {
    for len in [1_000, 1_150, 1_200, 4_000, 60_000] {
        let (_, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        let mut buf = vec![0; 65536];
        let n = client.poll_transmit(now, &mut buf).unwrap();
        let h = packet::parse(&buf[..n], 8).unwrap();
        let odcid = h.dcid.to_vec();
        let scid = h.scid.to_vec();
        let token = vec![0xab; len];
        let mut retry = vec![0; len + 256];
        let r = packet::write_retry(&mut retry, &scid, &cid(9), &odcid, &token).unwrap();
        let m = mark();
        client.handle(now, &mut retry[..r]);
        let mut sent = 0;
        while let Some(n) = client.poll_transmit(now, &mut buf) {
            assert!(n <= 1452, "token of {len}: a datagram of {n} bytes");
            sent += 1;
            if sent > 10 {
                break;
            }
        }
        m.within(
            64 * KIB + 2 * len as i64,
            10 * MS,
            &format!("Retry token of {len}"),
        );
    }
}

/// The same with an address-validation token from NEW_TOKEN, which also
/// comes from the peer and is sent in the next connection's Initial.
#[test]
fn a_long_address_token() {
    for len in [1_150, 4_000, 60_000] {
        let (_, cc) = configs();
        let now = Instant::now();
        let mut client = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        client.set_token(vec![0xcd; len]);
        let mut buf = vec![0; 65536];
        let mut sent = 0;
        while let Some(n) = client.poll_transmit(now, &mut buf) {
            assert!(n <= 1452, "token of {len}: a datagram of {n} bytes");
            sent += 1;
            if sent > 10 {
                break;
            }
        }
    }
}

/// RUSTSEC-2026-0185 and its bypass RUSTSEC-2026-0341 (quinn-proto, 2026):
/// a peer sends small pieces of a stream with gaps between them and never
/// the first byte, so nothing can be read or merged. Per piece the
/// receiver kept bookkeeping much larger than the piece: quinn let ~125
/// MB of flow-control credit pin ~3 GB. Here: 6-byte pieces, 1-byte gaps.
/// One stream past the cap of gaps closes the connection; just under the
/// cap on every stream the peer may open, and one byte at the far end of
/// every stream's window, the connection holds little.
#[test]
fn gapped_stream_pieces_rustsec_2026_0185_0341() {
    // About 1,450 bytes of frames a packet, as a real peer could send.
    fn send(p: &mut Pair, pn: &mut u64, payload: &mut Vec<u8>, force: bool) {
        if payload.len() > 1400 || (force && !payload.is_empty()) {
            p.inject(*pn, payload);
            *pn += 1;
            payload.clear();
        }
    }
    let gaps = crate::native::assemble::MAX_RANGES as u64;

    // Past the cap on one stream.
    let mut p = Pair::established(Config::default());
    let m = mark();
    let (mut pn, mut payload) = (PN, Vec::new());
    let mut pieces = 0;
    let mut offset = 1;
    while p.server_closed_with().is_none() && pieces < 10 * gaps {
        fr(&mut payload, 0x0e, &[client_bidi(0), offset, 6], &[0x5a; 6]);
        offset += 7;
        pieces += 1;
        send(&mut p, &mut pn, &mut payload, false);
    }
    send(&mut p, &mut pn, &mut payload, true);
    eprintln!("gapped pieces: closed after {pieces}");
    assert_eq!(p.server_closed_with(), Some(code::INTERNAL_ERROR));
    assert!(pieces <= gaps + 300, "{pieces} pieces taken");
    m.within(256 * KIB, 5 * MS, "gapped stream pieces, one stream");

    // Just under the cap on all 100 streams.
    let mut p = Pair::established(Config::default());
    let m = mark();
    let (mut pn, mut payload) = (PN, Vec::new());
    for s in 0..100 {
        for i in 0..gaps - 1 {
            fr(
                &mut payload,
                0x0e,
                &[client_bidi(s), 1 + 7 * i, 6],
                &[0x5a; 6],
            );
            send(&mut p, &mut pn, &mut payload, false);
        }
    }
    send(&mut p, &mut pn, &mut payload, true);
    assert_eq!(p.server_closed_with(), None);
    // 100 x (7 KB of buffer + 1,023 ranges).
    m.within(16 * MIB, 200 * MS, "gapped stream pieces, 100 streams");

    // One byte at the end of each stream's window, until the connection's
    // window (which counts the highest offset of each stream) runs out.
    let mut p = Pair::established(Config::default());
    let m = mark();
    let (mut pn, mut payload) = (PN, Vec::new());
    let window = Config::default().stream_window;
    for s in 0..100 {
        fr(&mut payload, 0x0e, &[client_bidi(s), window - 1, 1], b"z");
        send(&mut p, &mut pn, &mut payload, true);
        if p.server_closed_with().is_some() {
            break;
        }
    }
    assert_eq!(p.server_closed_with(), Some(code::FLOW_CONTROL_ERROR));
    // The gaps below those bytes take no room.
    m.within(256 * KIB, 50 * MS, "far ends of stream windows");
}

/// RUSTSEC-2026-0338 (quinn-proto, September 2026): empty STREAM frames
/// between overlapping pieces put an empty range in a set that assumed
/// none, and a later frame panicked. Empty pieces at every offset, then
/// overlapping ones, then a flood of empty frames.
#[test]
fn empty_stream_frames_rustsec_2026_0338() {
    let mut p = Pair::established(Config::default());
    let id = client_bidi(0);
    let mut payload = Vec::new();
    for (offset, len) in [
        (5, 0),
        (0, 3),
        (3, 0),
        (2, 4),
        (6, 0),
        (1, 8),
        (9, 0),
        (0, 12),
    ] {
        fr(
            &mut payload,
            0x0e,
            &[id, offset, len],
            &vec![b'y'; len as usize],
        );
    }
    p.inject(PN, &payload);
    assert_eq!(p.server_closed_with(), None);
    let mut read = Vec::new();
    p.server.read(StreamId(id), |b| read.extend_from_slice(b));
    assert_eq!(read, b"yyyyyyyyyyyy");

    let m = mark();
    for pn in (PN + 1..).take(20_000) {
        let mut payload = Vec::new();
        for i in 0..200 {
            fr(&mut payload, 0x0e, &[id, 12 + i, 0], &[]);
        }
        p.inject(pn, &payload);
    }
    m.within(64 * KIB, 2_000 * MS, "4 million empty STREAM frames");
}

/// RUSTSEC-2026-0342 (quinn-proto, August 2026): empty DATAGRAM frames
/// cost nothing against the receive buffer's byte limit, so a queue of
/// them grew without bound while the application did not read them.
#[test]
fn empty_datagram_frames_rustsec_2026_0342() {
    let config = Config {
        datagram_frame_size: Some(1200),
        datagram_buffer: 64 * 1024,
        ..Config::default()
    };
    let mut p = Pair::established(config);
    let m = mark();
    for pn in (PN..).take(10_000) {
        let mut payload = Vec::new();
        for _ in 0..1_000 {
            // DATAGRAM without a length: the rest of the packet; with a
            // length (0x31) of 0, nothing.
            fr(&mut payload, 0x31, &[0], &[]);
        }
        p.inject(pn, &payload);
    }
    // Ten million empty datagrams queued would be 10 M x 32 bytes.
    m.within(MIB, 3_000 * MS, "empty DATAGRAM frames");
}

/// RUSTSEC-2026-0339 (quinn-proto, August 2026): a NEW_CONNECTION_ID with
/// a large retire_prior_to, then many with sequence numbers below it:
/// each queued a RETIRE_CONNECTION_ID outside the limit, and a peer that
/// withholds acknowledgements stalled the queue's drain.
#[test]
fn connection_ids_retired_again_and_again_rustsec_2026_0339() {
    let mut p = Pair::established(Config::default());
    let m = mark();
    let mut pn = PN;
    let mut payload = Vec::new();
    fr(&mut payload, 0x18, &[1000, 999], &[]);
    // Connection ID of length 8, then the reset token.
    let mut tail = vec![8];
    tail.extend_from_slice(&[0x11; 8]);
    tail.extend_from_slice(&[0x22; 16]);
    // The frame's fields after retire_prior_to are the length byte, the
    // ID and the token: rebuilt by hand.
    payload.clear();
    v(&mut payload, 0x18);
    v(&mut payload, 1000);
    v(&mut payload, 999);
    payload.extend_from_slice(&tail);
    p.inject(pn, &payload);
    pn += 1;
    for seq in 0..100_000u64 {
        let mut payload = Vec::new();
        v(&mut payload, 0x18);
        v(&mut payload, seq % 999);
        v(&mut payload, 0);
        let mut tail = vec![8];
        tail.extend_from_slice(&(seq + 1).to_be_bytes());
        tail.extend_from_slice(&[0x33; 16]);
        payload.extend_from_slice(&tail);
        p.inject(pn, &payload);
        pn += 1;
        if p.server_closed_with().is_some() {
            break;
        }
    }
    // Nothing is sent or acknowledged meanwhile: whatever the server
    // queued is still queued.
    m.within(256 * KIB, 1_000 * MS, "connection IDs retired again");
}

/// ACK frames with as many ranges as a packet holds, again and again
/// (CPU per ACK must stay linear in its ranges), and an ACK of a packet
/// never sent (the optimistic ACK of RFC 9000, 21.4): PROTOCOL_VIOLATION.
#[test]
fn ack_frames_full_of_ranges_and_optimistic_acks() {
    let mut p = Pair::established(Config::default());
    let m = mark();
    for pn in (PN..).take(10_000) {
        let mut payload = Vec::new();
        // Largest 0 would leave no room for ranges; packets 0..: the
        // server sent a few. ACK 1400 bytes of ranges below what it sent:
        // gaps and lengths of 0 around the packets it did send.
        let ranges = 600;
        fr(&mut payload, 0x02, &[2 * ranges + 2, 0, ranges, 0], &[]);
        for _ in 0..ranges {
            v(&mut payload, 0);
            v(&mut payload, 0);
        }
        p.inject(pn, &payload);
        if p.server_closed_with().is_some() {
            break;
        }
    }
    let closed = p.server_closed_with();
    m.within(256 * KIB, 1_000 * MS, "ACK ranges");
    // Every one of those named packets the server never sent.
    assert_eq!(closed, Some(code::PROTOCOL_VIOLATION));

    let mut p = Pair::established(Config::default());
    let mut payload = Vec::new();
    fr(&mut payload, 0x02, &[1 << 30, 0, 0, 0], &[]);
    p.inject(PN, &payload);
    assert_eq!(p.server_closed_with(), Some(code::PROTOCOL_VIOLATION));
}

/// RUSTSEC-2023-0063 (quinn-proto): a frame of an unknown type panicked a
/// server. And RUSTSEC-2026-0037's class, malformed values: each closes
/// with FRAME_ENCODING_ERROR or another transport error, never panics.
#[test]
fn unknown_and_malformed_frames_rustsec_2023_0063() {
    let cases: [(&str, Vec<u8>); 6] = [
        ("unknown type 0x21", vec![0x21]),
        ("unknown type 0x40 0xff", vec![0x40, 0xff]),
        ("truncated STREAM", vec![0x0f, 0x00]),
        ("MAX_STREAMS above 2^60", {
            let mut o = Vec::new();
            fr(&mut o, 0x12, &[(1 << 60) + 1], &[]);
            o
        }),
        ("NEW_TOKEN to a server", {
            let mut o = Vec::new();
            fr(&mut o, 0x07, &[4], b"abcd");
            o
        }),
        ("HANDSHAKE_DONE from a client", vec![0x1e]),
    ];
    for (name, payload) in cases {
        let mut p = Pair::established(Config::default());
        p.inject(PN, &payload);
        assert!(p.server_closed_with().is_some(), "{name}: not refused");
    }
}

/// PATH_CHALLENGE floods: each asks for a PATH_RESPONSE; a peer that sends
/// them by the hundred thousand and reads nothing must not make the server
/// queue as many answers.
#[test]
fn path_challenge_floods() {
    let mut p = Pair::established(Config::default());
    let m = mark();
    for (i, pn) in (0..10_000u64).zip(PN..) {
        let mut payload = Vec::new();
        for j in 0..100u64 {
            v(&mut payload, 0x1a);
            payload.extend_from_slice(&(i * 100 + j).to_be_bytes());
        }
        p.inject(pn, &payload);
    }
    m.within(64 * KIB, 1_000 * MS, "PATH_CHALLENGE flood");
}

/// CRYPTO data after the handshake at an offset far ahead (a buffer a peer
/// may not grow past: CRYPTO_BUFFER_EXCEEDED), and small gapped CRYPTO
/// pieces as in the stream case.
#[test]
fn crypto_frames_far_ahead_and_gapped() {
    let mut p = Pair::established(Config::default());
    let mut payload = Vec::new();
    fr(&mut payload, 0x06, &[1 << 40, 4], b"abcd");
    p.inject(PN, &payload);
    assert!(p.server_closed_with().is_some(), "CRYPTO at 2^40 accepted");

    let mut p = Pair::established(Config::default());
    let m = mark();
    let mut offset = 1;
    for pn in (PN..).take(20_000) {
        let mut payload = Vec::new();
        for _ in 0..100 {
            fr(&mut payload, 0x06, &[offset, 6], &[0; 6]);
            offset += 7;
        }
        p.inject(pn, &payload);
        if p.server_closed_with().is_some() {
            break;
        }
    }
    m.within(512 * KIB, 1_000 * MS, "gapped CRYPTO");
}

/// QUIC-Attacker (USENIX Security 2026), probes F1 to F9: a frame type the
/// packet type does not allow (RFC 9000, table 3) beside the normal
/// payload. Kwik and XQUIC (CVE-2026-6328) acted on such frames in Initial
/// packets, before the client had proved anything; Neqo crashed on a
/// NEW_TOKEN frame in a 1-RTT packet. During the handshake each of them,
/// first in the packet or after an allowed frame, must close the
/// connection with PROTOCOL_VIOLATION and open no stream. So must the two
/// frames only a server may send, in a client's 1-RTT packet.
#[test]
fn frames_the_packet_type_forbids_quic_attacker() {
    type Build = fn(&mut Vec<u8>);
    let frames: [(&str, Build); 17] = [
        ("STREAM", |o| fr(o, 0x0a, &[0, 1], b"x")),
        ("RESET_STREAM", |o| fr(o, 0x04, &[0, 0, 0], &[])),
        ("STOP_SENDING", |o| fr(o, 0x05, &[0, 0], &[])),
        ("NEW_TOKEN", |o| fr(o, 0x07, &[4], b"abcd")),
        ("MAX_DATA", |o| fr(o, 0x10, &[1 << 20], &[])),
        ("MAX_STREAM_DATA", |o| fr(o, 0x11, &[0, 1 << 20], &[])),
        ("MAX_STREAMS", |o| fr(o, 0x12, &[100], &[])),
        ("DATA_BLOCKED", |o| fr(o, 0x14, &[1 << 20], &[])),
        ("STREAM_DATA_BLOCKED", |o| fr(o, 0x15, &[0, 1 << 20], &[])),
        ("STREAMS_BLOCKED", |o| fr(o, 0x16, &[100], &[])),
        ("NEW_CONNECTION_ID", |o| fr(o, 0x18, &[1, 0, 8], &[9; 24])),
        ("RETIRE_CONNECTION_ID", |o| fr(o, 0x19, &[0], &[])),
        ("PATH_CHALLENGE", |o| fr(o, 0x1a, &[], &[1; 8])),
        ("PATH_RESPONSE", |o| fr(o, 0x1b, &[], &[1; 8])),
        ("CONNECTION_CLOSE of the application", |o| {
            fr(o, 0x1d, &[0, 0], &[])
        }),
        ("HANDSHAKE_DONE", |o| fr(o, 0x1e, &[], &[])),
        ("DATAGRAM", |o| fr(o, 0x31, &[1], b"x")),
    ];
    let spaces = [
        ("Initial", SpaceId::Initial, Kind::Initial),
        ("Handshake", SpaceId::Handshake, Kind::Handshake),
    ];
    for (name, build) in frames {
        for (packet, space, kind) in spaces {
            for first in [true, false] {
                // The server has the client's first Initial and nothing
                // else: both packet types are still expected.
                let mut p = pair(Config::default());
                let m = mark();
                let mut payload = Vec::new();
                if !first {
                    fr(&mut payload, 0x01, &[], &[]);
                }
                build(&mut payload);
                if first {
                    fr(&mut payload, 0x01, &[], &[]);
                }
                p.inject_in(space, kind, PN, &payload);
                let what = format!("{name}, {packet} packet (first in it: {first})");
                assert_eq!(
                    p.server_closed_with(),
                    Some(code::PROTOCOL_VIOLATION),
                    "{what}"
                );
                assert!(p.server.accept_stream().is_none(), "{what}: a stream");
                assert!(!p.server.is_established(), "{what}: established");
                m.within(64 * KIB, 10 * MS, &what);
            }
        }
    }

    let from_a_server: [(&str, Build); 2] = [
        ("NEW_TOKEN", |o| fr(o, 0x07, &[4], b"abcd")),
        ("HANDSHAKE_DONE", |o| fr(o, 0x1e, &[], &[])),
    ];
    for (name, build) in from_a_server {
        for first in [true, false] {
            let mut p = Pair::established(Config::default());
            let m = mark();
            let request = |o: &mut Vec<u8>| fr(o, 0x0b, &[client_bidi(0), 5], b"hello");
            let mut payload = Vec::new();
            if !first {
                request(&mut payload);
            }
            build(&mut payload);
            if first {
                request(&mut payload);
            }
            p.inject(PN, &payload);
            let what = format!("{name} from a client (first: {first})");
            assert_eq!(
                p.server_closed_with(),
                Some(code::PROTOCOL_VIOLATION),
                "{what}"
            );
            m.within(64 * KIB, 10 * MS, &what);
        }
    }
}

/// QUIC-Attacker, probes S1 to S9: frames for one stream that do not go
/// together, in one packet or in two. STOP_SENDING and STREAM for the
/// same stream crashed Neqo and Cloudflare's quiche (S1 to S3) and LSQUIC
/// (S3); a STREAM frame on a stream whose lower-numbered streams were
/// never used (S9) made s2n-quic close those. None of them is an error:
/// the connection stays open, the data arrives where the stream was not
/// reset, and the server is told of the stop or the reset. The same
/// frames with sizes that contradict each other, and frames for streams
/// only the server may open, end the connection with the error RFC 9000
/// names.
#[test]
fn stream_frames_in_conflicting_orders_quic_attacker() {
    let id = client_bidi(0);
    let stop = |o: &mut Vec<u8>| fr(o, 0x05, &[id, 0x10c], &[]);
    let reset = |o: &mut Vec<u8>, size: u64| fr(o, 0x04, &[id, 0x10c, size], &[]);
    // LEN and FIN: the whole request.
    let stream = |o: &mut Vec<u8>| fr(o, 0x0b, &[id, 5], b"hello");

    for two_packets in [false, true] {
        for stream_first in [false, true] {
            for with_reset in [false, true] {
                let mut p = Pair::established(Config::default());
                let m = mark();
                let (mut a, mut b) = (Vec::new(), Vec::new());
                if with_reset {
                    reset(&mut a, 5);
                } else {
                    stop(&mut a);
                }
                stream(&mut b);
                if stream_first {
                    std::mem::swap(&mut a, &mut b);
                }
                if two_packets {
                    p.inject(PN, &a);
                    p.inject(PN + 1, &b);
                } else {
                    a.extend_from_slice(&b);
                    p.inject(PN, &a);
                }
                let what = format!(
                    "{} and STREAM (STREAM first: {stream_first}, two packets: {two_packets})",
                    if with_reset {
                        "RESET_STREAM"
                    } else {
                        "STOP_SENDING"
                    }
                );
                assert_eq!(p.server_closed_with(), None, "{what}");
                assert_eq!(p.server.accept_stream(), Some(StreamId(id)), "{what}");
                assert_eq!(p.server.accept_stream(), None, "{what}");
                if with_reset {
                    assert_eq!(p.server.recv_reset(StreamId(id)), Some(0x10c), "{what}");
                } else {
                    assert_eq!(p.server.stop_requested(StreamId(id)), Some(0x10c), "{what}");
                    let mut read = Vec::new();
                    p.server.read(StreamId(id), |b| read.extend_from_slice(b));
                    assert_eq!(read, b"hello", "{what}");
                }
                // The connection still works: the answers go out, and a
                // second stream is served.
                p.run(|_, _| {});
                assert_eq!(p.server_closed_with(), None, "{what}, after the answers");
                let mut next = Vec::new();
                fr(&mut next, 0x0b, &[client_bidi(1), 2], b"hi");
                p.inject(PN + 2, &next);
                assert_eq!(
                    p.server.accept_stream(),
                    Some(StreamId(client_bidi(1))),
                    "{what}"
                );
                // `run` holds a 64 KiB datagram buffer of its own.
                m.within(128 * KIB, 10 * MS, &what);
            }
        }
    }

    // S9: stream 8 first. Streams 0 and 4 open with it (RFC 9000, 3.2).
    let mut p = Pair::established(Config::default());
    let mut payload = Vec::new();
    fr(&mut payload, 0x0b, &[client_bidi(2), 5], b"hello");
    p.inject(PN, &payload);
    assert_eq!(p.server_closed_with(), None, "a skipped stream id");
    let mut opened = Vec::new();
    while let Some(s) = p.server.accept_stream() {
        opened.push(s.0);
    }
    assert_eq!(opened, [0, 4, 8], "a skipped stream id");
    let mut read = Vec::new();
    p.server
        .read(StreamId(client_bidi(2)), |b| read.extend_from_slice(b));
    assert_eq!(read, b"hello");

    type Build = fn(&mut Vec<u8>);
    let refused: [(&str, u64, Build); 5] = [
        (
            "RESET_STREAM with a final size below the data received",
            code::FINAL_SIZE_ERROR,
            |o| {
                fr(o, 0x0a, &[0, 5], b"hello");
                fr(o, 0x04, &[0, 0x10c, 1], &[]);
            },
        ),
        (
            "STREAM data past the final size of a reset",
            code::FINAL_SIZE_ERROR,
            |o| {
                fr(o, 0x04, &[0, 0x10c, 0], &[]);
                fr(o, 0x0a, &[0, 5], b"hello");
            },
        ),
        (
            "STREAM on a stream only the server may open",
            code::STREAM_STATE_ERROR,
            |o| fr(o, 0x0a, &[3, 5], b"hello"),
        ),
        (
            "STOP_SENDING for a server stream never opened",
            code::STREAM_STATE_ERROR,
            |o| fr(o, 0x05, &[1, 0], &[]),
        ),
        (
            "MAX_STREAM_DATA for a server stream never opened",
            code::STREAM_STATE_ERROR,
            |o| fr(o, 0x11, &[1, 1 << 20], &[]),
        ),
    ];
    for (name, error, build) in refused {
        let mut p = Pair::established(Config::default());
        let m = mark();
        let mut payload = Vec::new();
        build(&mut payload);
        p.inject(PN, &payload);
        assert_eq!(p.server_closed_with(), Some(error), "{name}");
        m.within(64 * KIB, 10 * MS, name);
    }
}

/// RUSTSEC-2026-0676 (s2n-quic, December 2026; CVE-2026-150127): frames
/// that made the endpoint track too many fragments. The fix (s2n-quic
/// 1.93.0) caps the pieces a reassembly buffer holds, per buffer and for
/// the connection, and its tests write one byte at every other offset
/// until the stream is reset or, for CRYPTO, the connection closes. The
/// same here: on a stream of either kind and on the CRYPTO stream of each
/// packet number space the connection closes one piece past the cap
/// (`MAX_RANGES`), long before the window; just under the cap on every
/// stream the peer may open, 200 of them, it holds what the bound says.
#[test]
fn one_byte_pieces_at_every_other_offset_rustsec_2026_0676() {
    let cap = crate::native::assemble::MAX_RANGES as u64;

    // One stream of each kind the client may open.
    for (name, id) in [
        ("a bidirectional stream", client_bidi(0)),
        ("a unidirectional stream", client_bidi(0) | 2),
    ] {
        let mut p = Pair::established(Config::default());
        let m = mark();
        let mut pieces = 0;
        while p.server_closed_with().is_none() && pieces < 4 * cap {
            let mut payload = Vec::new();
            fr(&mut payload, 0x0e, &[id, 1 + 2 * pieces, 1], b"z");
            p.inject(PN + pieces, &payload);
            pieces += 1;
        }
        eprintln!("one-byte pieces, {name}: closed after {pieces}");
        assert_eq!(p.server_closed_with(), Some(code::INTERNAL_ERROR), "{name}");
        assert_eq!(pieces, cap + 1, "{name}");
        m.within(256 * KIB, 20 * MS, &format!("one-byte pieces, {name}"));
    }

    // CRYPTO, in each packet number space: before the handshake is over
    // for the first two (the server has the client's first Initial and
    // nothing else), after it for the third.
    let spaces = [
        ("Initial", SpaceId::Initial, Kind::Initial),
        ("Handshake", SpaceId::Handshake, Kind::Handshake),
        ("1-RTT", SpaceId::Data, Kind::Short),
    ];
    for (name, space, kind) in spaces {
        let mut p = if space == SpaceId::Data {
            Pair::established(Config::default())
        } else {
            pair(Config::default())
        };
        let start = p.server.hs.crypto_received(space);
        let m = mark();
        let mut pieces = 0;
        while p.server_closed_with().is_none() && pieces < 4 * cap {
            let mut payload = Vec::new();
            fr(&mut payload, 0x06, &[start + 1 + 2 * pieces, 1], b"z");
            p.inject_in(space, kind, PN + pieces, &payload);
            pieces += 1;
        }
        eprintln!("one-byte CRYPTO pieces, {name}: closed after {pieces}");
        // After the handshake a client has nothing to say in TLS: the first
        // piece is one too many.
        let (closed_with, at) = match space {
            SpaceId::Data => (code::CRYPTO_ERROR + 10, 1),
            _ => (code::CRYPTO_BUFFER_EXCEEDED, cap + 1),
        };
        assert_eq!(p.server_closed_with(), Some(closed_with), "{name}");
        assert_eq!(pieces, at, "{name}");
        // s2n-quic's test asks for the close within an eighth of the
        // buffer: the cap on pieces ends it, not the cap on bytes.
        assert!(
            2 * pieces < crate::native::tls::CRYPTO_BUFFER / 8,
            "{name}: {pieces} pieces"
        );
        assert!(!p.server.is_established() || space == SpaceId::Data);
        m.within(
            256 * KIB,
            20 * MS,
            &format!("one-byte CRYPTO pieces, {name}"),
        );
    }

    // Just under the cap on every stream the client may open: 100 of each
    // kind, 204,600 pieces, about 1.2 MB of frames.
    let mut p = Pair::established(Config::default());
    let m = mark();
    let (mut pn, mut payload) = (PN, Vec::new());
    let mut sent = 0;
    for s in 0..100 {
        for id in [client_bidi(s), client_bidi(s) | 2] {
            for i in 0..cap - 1 {
                fr(&mut payload, 0x0e, &[id, 1 + 2 * i, 1], b"z");
                if payload.len() > 1400 {
                    sent += payload.len();
                    p.inject(pn, &payload);
                    pn += 1;
                    payload.clear();
                }
            }
        }
    }
    sent += payload.len();
    p.inject(pn, &payload);
    eprintln!("one-byte pieces, 200 streams: {sent} bytes of frames");
    assert_eq!(p.server_closed_with(), None);
    // 200 x 1,023 pieces, each a map entry and a buffer of its own.
    m.within(32 * MIB, 1_000 * MS, "one-byte pieces, 200 streams");
}

/// The client's last Handshake packet may hold its Finished first and an ACK
/// after it: the first confirms the handshake and frees what the second is
/// about, in the middle of the packet.
#[test]
fn an_ack_right_after_the_frame_that_confirms_the_handshake() {
    let mut p = Pair::established(Config::default());
    for (space, kind) in [
        (SpaceId::Initial, Kind::Initial),
        (SpaceId::Handshake, Kind::Handshake),
    ] {
        let mut payload = Vec::new();
        fr(&mut payload, 0x02, &[0, 0, 0, 0], b"");
        p.inject_in(space, kind, PN, &payload);
        assert_eq!(p.server_closed_with(), None);
    }
    // Nothing is excused where the numbers are still known.
    let mut payload = Vec::new();
    fr(&mut payload, 0x02, &[PN, 0, 0, 0], b"");
    p.inject(PN, &payload);
    assert_eq!(p.server_closed_with(), Some(code::PROTOCOL_VIOLATION));
}

/// The other place RUSTSEC-2026-0676's shape fits: the ranges of packet
/// numbers received, kept for the ACK frames. A peer that numbers its
/// packets with gaps, in order and out of order, makes the server keep
/// the newest `MAX_ACK_RANGES` ranges and no more.
#[test]
fn packets_numbered_with_gaps() {
    let mut p = Pair::established(Config::default());
    let m = mark();
    let mut buf = vec![0; 2048];
    let mut most = 0;
    let count = 20_000u64;
    let numbers = (0..count)
        .map(|i| PN + 2 * i)
        .chain((0..count).map(|i| PN + 4 * count + 2 * ((i * 7919) % count)));
    for (i, pn) in numbers.enumerate() {
        p.inject(pn, &[0x01]);
        while p.server.poll_transmit(p.now, &mut buf).is_some() {}
        most = most.max(p.server.spaces[2].ack_frame(p.now).0.count());
        if i % 100 == 99 {
            p.now += Duration::from_millis(1);
            p.server.on_timeout(p.now);
        }
    }
    eprintln!("gapped packet numbers: at most {most} ranges kept");
    assert_eq!(p.server_closed_with(), None);
    assert!(
        most <= crate::native::space::MAX_ACK_RANGES,
        "{most} ranges"
    );
    assert_eq!(p.server.spaces[2].sent().count(), 0, "ACKs are not tracked");
    m.within(64 * KIB, 1_000 * MS, "gapped packet numbers");
}

/// The sending side of RUSTSEC-2026-0676's shape: every packet that asks
/// for an ACK is remembered until the peer acknowledges it or a later ACK
/// shows it lost, so a peer that acknowledges nothing must not be able
/// to make the server send such packets without end. The congestion
/// window stops stream data; until this test (December 2026) it did not
/// stop the answers to PATH_CHALLENGE frames, each in a datagram of 1,200
/// bytes, nor those sent to a second address: 200,000 challenges left
/// 200,000 packets tracked and 10.5 MB held, 240 MB sent for 7 MB.
#[test]
fn a_peer_that_never_acknowledges() {
    let mut buf = vec![0; 2048];

    // Challenges on the path.
    let mut p = Pair::established(Config::default());
    let before = p.server.spaces[2].sent().count();
    let m = mark();
    let (mut full, mut bytes) = (0u64, 0u64);
    for i in 0..200_000u64 {
        let mut payload = Vec::new();
        fr(&mut payload, 0x1a, &[], &i.to_be_bytes());
        p.inject(PN + i, &payload);
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            full += u64::from(n >= 1000);
            bytes += n as u64;
        }
        if i % 100 == 99 {
            p.now += Duration::from_millis(1);
            p.server.on_timeout(p.now);
        }
    }
    let tracked = p.server.spaces[2].sent().count() - before;
    eprintln!(
        "never acknowledged, challenges on the path: {tracked} packets tracked, \
         {full} full-size datagrams, {bytes} bytes sent"
    );
    assert_eq!(p.server_closed_with(), None);
    // The initial window (ten datagrams) and two probes for each probe
    // timeout of the two seconds this takes on the test's clock.
    assert!(tracked <= 64, "{tracked} packets tracked");
    assert!(full <= 64, "{full} full-size datagrams");
    m.within(
        64 * KIB,
        2_000 * MS,
        "never acknowledged, challenges on the path",
    );

    // Challenges from a second address: answered there, within three
    // times what came from it, and not remembered.
    let mut p = Pair::established(Config::default());
    let other: SocketAddr = "192.0.2.7:4433".parse().unwrap();
    assert_ne!(p.server.remote, Some(other));
    p.server.rx_from = Some(other);
    p.server.rx_len = 40;
    let before = p.server.spaces[2].sent().count();
    let m = mark();
    let (mut answers, mut bytes) = (0u64, 0u64);
    for i in 0..200_000u64 {
        let mut payload = Vec::new();
        fr(&mut payload, 0x1a, &[], &i.to_be_bytes());
        p.inject(PN + i, &payload);
        while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
            if t.to == Some(other) {
                answers += 1;
                bytes += t.len as u64;
                assert!(t.len <= 120, "{} bytes for 40", t.len);
            }
        }
        if i % 100 == 99 {
            p.now += Duration::from_millis(1);
            p.server.on_timeout(p.now);
        }
    }
    let tracked = p.server.spaces[2].sent().count() - before;
    eprintln!(
        "never acknowledged, challenges from a second address: {tracked} packets \
         tracked, {answers} answers of {bytes} bytes"
    );
    assert_eq!(p.server_closed_with(), None);
    assert_eq!(answers, 200_000);
    assert!(tracked <= 64, "{tracked} packets tracked");
    m.within(
        64 * KIB,
        3_000 * MS,
        "never acknowledged, challenges from a second address",
    );

    // A response of 4 MiB, twenty seconds: the window's worth and the
    // probes are in flight, the rest waits in the send buffer.
    let mut p = Pair::established(Config::default());
    let id = p.server.open(Dir::Uni).unwrap();
    for _ in 0..64 {
        assert!(p.server.write(id, Bytes::from(vec![0u8; 65536])));
    }
    let before = p.server.spaces[2].sent().count();
    let m = mark();
    let mut datagrams = 0u64;
    for _ in 0..2_000 {
        while p.server.poll_transmit(p.now, &mut buf).is_some() {
            datagrams += 1;
        }
        p.now += Duration::from_millis(10);
        p.server.on_timeout(p.now);
    }
    let tracked = p.server.spaces[2].sent().count() - before;
    eprintln!("never acknowledged, a response: {tracked} packets tracked, {datagrams} datagrams");
    assert_eq!(p.server_closed_with(), None);
    assert!(tracked <= 64, "{tracked} packets tracked");
    assert!(datagrams <= 64, "{datagrams} datagrams");
    m.within(64 * KIB, 100 * MS, "never acknowledged, a response");
}

/// ACK frames that acknowledge nothing new, against a large set of
/// packets in flight. Each used to cost a pass over every packet tracked:
/// a packet holds 280 of the smallest ACK frames (five bytes), and with
/// 5,967 packets in flight (a peer that took 40 MB, grew the window, then
/// stopped acknowledging) 2,000 such packets took 3.4 s of CPU, 1.7 ms
/// for 1,400 bytes, for as long as the peer cared to repeat them. Now
/// each frame costs its ranges and a search.
#[test]
fn ack_frames_that_acknowledge_nothing_new() {
    let big = Config {
        stream_window: 64 << 20,
        conn_window: 64 << 20,
        pacing: false,
        ..Config::default()
    };
    let setup = std::time::Instant::now();
    let mut p = Pair::established(big.clone());
    let id = p.server.open(Dir::Uni).unwrap();
    let mut buf = vec![0; 2048];
    for round in 0.. {
        while p.server.write_room() >= 65536 {
            assert!(p.server.write(id, Bytes::from(vec![0u8; 65536])));
        }
        if round == 6 || p.server.cc.window() >= big.send_buffer {
            break;
        }
        // The client reads and acknowledges: the window grows.
        p.run(|c, _| while c.read(id, |_| {}).is_some_and(|n| n > 0) {});
    }
    while p.server.poll_transmit(p.now, &mut buf).is_some() {}
    let in_flight = p.server.spaces[2].sent().count();
    eprintln!(
        "ACKs of nothing new: {in_flight} packets in flight, window {}, set up in {:?}",
        p.server.cc.window(),
        setup.elapsed()
    );
    assert!(in_flight >= 2_000, "{in_flight} packets in flight");

    // Largest 0, delay 0, no further range, first range of one packet:
    // packet 0, acknowledged during the handshake.
    let mut payload = Vec::new();
    while payload.len() < 1400 {
        fr(&mut payload, 0x02, &[0, 0, 0, 0], &[]);
    }
    // The same packets against a connection with nothing in flight, for
    // a bound that does not depend on the machine.
    let mut idle = Pair::established(big);
    assert!(idle.server.spaces[2].sent().count() < 10);
    let start = std::time::Instant::now();
    for pn in (PN..).take(2_000) {
        idle.inject(pn, &payload);
    }
    let alone = start.elapsed();
    assert_eq!(idle.server_closed_with(), None);

    let m = mark();
    for pn in (PN..).take(2_000) {
        p.inject(pn, &payload);
    }
    let took = ran() - m.start;
    assert_eq!(p.server_closed_with(), None);
    assert_eq!(p.server.spaces[2].sent().count(), in_flight);
    eprintln!("ACKs of nothing new: {took:?}, {alone:?} with nothing in flight");
    m.within(64 * KIB, 2_000 * MS, "ACKs of nothing new");
    // 22 times as long before the fix, with these 5,967 packets.
    assert!(
        took <= alone * 10 + 100 * MS,
        "{took:?} with {in_flight} packets in flight, {alone:?} with none"
    );

    // What is left: an ACK frame that acknowledges one packet more still
    // costs a pass over the packets in flight, but each such frame uses
    // up a packet the server sent.
    let numbers: Vec<u64> = p.server.spaces[2].sent().map(|s| s.pn).collect();
    let m = mark();
    let mut payload = Vec::new();
    let mut pn = PN + 2_000;
    for n in &numbers {
        fr(&mut payload, 0x02, &[*n, 0, 0, 0], &[]);
        if payload.len() > 1400 {
            p.inject(pn, &payload);
            pn += 1;
            payload.clear();
        }
    }
    p.inject(pn, &payload);
    eprintln!(
        "ACKs of one packet each: {} frames in {} packets, {} left in flight",
        numbers.len(),
        pn - PN - 2_000 + 1,
        p.server.spaces[2].sent().count()
    );
    assert_eq!(p.server_closed_with(), None);
    m.within(256 * KIB, 4_000 * MS, "ACKs of one packet each");
}

/// The same peer against the default engine, quinn-proto, which this
/// crate cannot change: the native client sends PATH_CHALLENGE packets,
/// from its own address and from a second one, and takes nothing quinn
/// sends back. quinn answers while its congestion window has room and
/// then only on its probe timer, and holds nothing for the rest.
#[test]
fn a_peer_that_never_acknowledges_quinn_proto() {
    use crate::native::interop::{run, Quinn};
    for second_address in [false, true] {
        let (sc, cc) = configs();
        let mut now = Instant::now();
        let mut quinn = Quinn::server(&sc, 61);
        let mut ours = Connection::connect(
            cc,
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            now,
        )
        .unwrap();
        run(&mut ours, &mut quinn, &mut now, |_, _| {});
        assert!(ours.is_established(), "handshake with quinn");
        if second_address {
            quinn.peer = "127.0.0.1:5545".parse().unwrap();
        }
        let mut buf = vec![0; 2048];
        let mut replies = Vec::new();
        let m = mark();
        let (mut datagrams, mut bytes) = (0u64, 0u64);
        for i in 0..5_000u64 {
            ours.challenge = Some(Challenge {
                data: i.to_be_bytes(),
                next_send: now,
                deadline: now + Duration::from_secs(3600),
            });
            let n = ours.poll_transmit(now, &mut buf).expect("a challenge");
            quinn.handle(now, &buf[..n], &mut replies);
            for (d, _, _) in quinn.transmit_to(now) {
                datagrams += 1;
                bytes += d.len() as u64;
            }
            // Our side is the attacker here: it remembers nothing.
            drop(ours.spaces[2].remove_lost(|_| true));
            ours.in_flight = 0;
            if i % 100 == 99 {
                now += Duration::from_millis(1);
            }
        }
        let what = if second_address {
            "never acknowledged, quinn-proto, challenges from a second address"
        } else {
            "never acknowledged, quinn-proto, challenges on the path"
        };
        eprintln!("{what}: {datagrams} datagrams of {bytes} bytes");
        assert!(!quinn.c().is_closed());
        assert!(datagrams <= 64, "{what}: {datagrams} datagrams");
        m.within(64 * KIB, 3_000 * MS, what);
    }
}
