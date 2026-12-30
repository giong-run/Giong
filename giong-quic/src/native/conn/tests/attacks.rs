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
use crate::native::endpoint::{Endpoint, EndpointConfig, Received};
use crate::native::varint;

// ------------------------------------------------------------------ heap

/// The system allocator, counting the bytes each thread holds.
struct Counting;

thread_local! {
    static LIVE: Cell<i64> = const { Cell::new(0) };
    static PEAK: Cell<i64> = const { Cell::new(0) };
}

/// The secret whose copies are looked for in what is freed, and how many
/// there were ([`copies_freed`]).
type Watched = Option<([u8; 44], usize)>;

thread_local! {
    static WATCHED: Cell<Watched> = const { Cell::new(None) };
}

/// Looks for the secret watched in a block that is about to be freed.
///
/// # Safety
///
/// `ptr` is a live block of the allocator's, of that layout.
unsafe fn look(ptr: *const u8, layout: Layout) {
    let Ok(Some((secret, found))) = WATCHED.try_with(Cell::get) else {
        return;
    };
    let last = (layout.size() + 1).saturating_sub(secret.len());
    let here = (0..last).filter(|&at| {
        // SAFETY: within the block. What was never written may be anything.
        let byte = |i: usize| unsafe { ptr.add(at + i).read_volatile() };
        secret.iter().enumerate().all(|(i, &b)| byte(i) == b)
    });
    let found = found + here.count();
    WATCHED.set(Some((secret, found)));
}

/// How many copies of `secret` are in the blocks that `f` frees.
pub(super) fn copies_freed(secret: [u8; 44], f: impl FnOnce()) -> usize {
    WATCHED.set(Some((secret, 0)));
    f();
    WATCHED.take().map_or(0, |(_, found)| found)
}

fn note(delta: i64) {
    let _ = LIVE.try_with(|live| {
        let now = live.get() + delta;
        live.set(now);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
    });
}

// SAFETY: every method passes the call on to `System` unchanged and only
// counts what it did, and looks at what is freed.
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
        unsafe {
            look(ptr, layout);
            System.dealloc(ptr, layout);
        }
        note(-(layout.size() as i64));
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe {
            look(ptr, layout);
            System.realloc(ptr, layout, new)
        };
        if !p.is_null() {
            note(new as i64 - layout.size() as i64);
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// The heap this thread holds now.
pub(crate) fn held() -> i64 {
    LIVE.with(Cell::get)
}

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
    let live = held();
    PEAK.with(|p| p.set(live));
    Mark { live, start: ran() }
}

impl Mark {
    /// What `f` makes, without its time: what the attacker spends is not
    /// what the attack costs.
    fn aside<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let from = ran();
        let made = f();
        self.start += ran() - from;
        made
    }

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
            conn.fail(self.now, e);
        }
    }

    /// The transport error the server closed with, if it did.
    fn server_closed_with(&self) -> Option<u64> {
        self.server.close.as_ref().map(|c| c.code)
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
        // With no room for the handshake beside the token the attempt is
        // over now, not at the idle timeout, and says why.
        assert_eq!(client.has_ended(), len >= 1_150, "token of {len}");
        if client.has_ended() {
            let closed = Event::Closed(Closed::Local {
                code: code::PROTOCOL_VIOLATION,
                app: false,
                reason: "Initial token leaves insufficient packet space".into(),
            });
            assert!(events(&mut client).contains(&closed), "token of {len}");
        }
        assert!(sent > 0, "token of {len}: nothing sent");
        m.within(
            64 * KIB + 2 * len as i64,
            10 * MS,
            &format!("Retry token of {len}"),
        );
    }
}

/// The lengths where the handshake just fits beside the token of a Retry,
/// or just does not: either the attempt is over at once, or a piece of the
/// ClientHello is in every Initial, also when the server goes on with the
/// longest connection ID there is.
#[test]
fn a_retry_token_leaves_room_for_the_handshake_or_ends_the_attempt() {
    for (retry_scid, len) in [0, 8, 20]
        .into_iter()
        .flat_map(|scid| (1_100..=1_160).map(move |len| (vec![9; scid], len)))
    {
        let what = format!("token of {len}, {} byte ID", retry_scid.len());
        let (_, cc) = configs();
        let mut now = Instant::now();
        let name = "localhost".try_into().unwrap();
        let config = Config::default();
        let mut client = Connection::connect(cc, config, name, cid(1), cid(7), now).unwrap();
        let mut buf = vec![0; 2048];
        client.poll_transmit(now, &mut buf).unwrap();
        let mut retry = [0; 2048];
        let token = vec![0xab; len];
        let r = packet::write_retry(&mut retry, &cid(1), &retry_scid, &cid(7), &token).unwrap();
        client.handle(now, &mut retry[..r]);
        let keys = initial_keys(&retry_scid, rustls::Side::Server).remote;
        // How many datagrams go out, each with a piece of the handshake.
        let mut pieces = |client: &mut Connection, now| {
            let mut sent = 0;
            while let Some(n) = client.poll_transmit(now, &mut buf) {
                let mut open = buf[..n].to_vec();
                let h = packet::parse(&buf[..n], 8).unwrap();
                let (hp, key) = (keys.header.as_ref(), keys.packet.as_ref());
                let (_, payload) = packet::open(&mut open, &h, hp, key, Some(1)).unwrap();
                let crypto = frame::frames(&open[payload])
                    .any(|f| matches!(f, Ok(Frame::Crypto { data, .. }) if !data.is_empty()));
                assert!(
                    crypto,
                    "{what}: an Initial without a piece of the ClientHello"
                );
                sent += 1;
            }
            sent
        };
        if client.has_ended() {
            assert!(len > 1_120, "{what}: refused");
            continue;
        }
        assert!(pieces(&mut client, now) > 0, "{what}: nothing sent");
        let mut first = super::handshake::made_initial(
            rustls::Side::Server,
            &retry_scid,
            (&cid(1), &[5; 20]),
            b"",
            0,
            &[0x01, 0, 0, 0],
        );
        client.handle(now, &mut first);
        while client.poll_transmit(now, &mut [0; 2048]).is_some() {}
        now = client.next_timeout().unwrap();
        client.on_timeout(now);
        assert!(
            pieces(&mut client, now) > 0,
            "{what}: nothing after the ID changed"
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
/// Past the cap of gaps on one stream, packets are dropped as if lost; just
/// under the cap on every stream the peer may open, and one byte at the far end of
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
    while pieces < 10 * gaps {
        fr(&mut payload, 0x0e, &[client_bidi(0), offset, 6], &[0x5a; 6]);
        offset += 7;
        pieces += 1;
        send(&mut p, &mut pn, &mut payload, false);
    }
    send(&mut p, &mut pn, &mut payload, true);
    assert_eq!(p.server_closed_with(), None);
    let last = p.server.spaces[2].largest_received().unwrap();
    eprintln!("gapped pieces: {} packets of {} taken", last - PN, pn - PN);
    assert!((last - PN) * 100 < gaps + 300, "{last}: too many taken");
    m.within(256 * KIB, 20 * MS, "gapped stream pieces, one stream");

    // Just under the cap on all 100 streams.
    let mut p = Pair::established(Config::default());
    let mut packets = vec![Vec::new()];
    for s in 0..100 {
        for i in 0..gaps - 1 {
            if packets[packets.len() - 1].len() > 1400 {
                packets.push(Vec::new());
            }
            let packet = packets.last_mut().unwrap();
            fr(packet, 0x0e, &[client_bidi(s), 1 + 7 * i, 6], &[0x5a; 6]);
        }
    }
    let m = mark();
    for (pn, packet) in (PN..).zip(&packets) {
        p.inject(pn, packet);
    }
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

    payload.clear();
    for i in 0..200 {
        fr(&mut payload, 0x0e, &[id, 12 + i, 0], &[]);
    }
    let m = mark();
    for pn in (PN + 1..).take(20_000) {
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
    let mut payload = Vec::new();
    for _ in 0..1_000 {
        // DATAGRAM without a length: the rest of the packet; with a
        // length (0x31) of 0, nothing.
        fr(&mut payload, 0x31, &[0], &[]);
    }
    let m = mark();
    for pn in (PN..).take(5_000) {
        p.inject(pn, &payload);
    }
    // Five million empty datagrams queued would be 5 M x 32 bytes.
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
/// same here: on a stream of either kind the pieces past the cap
/// (`MAX_RANGES`) are not kept nor acknowledged, and on the CRYPTO stream of
/// each packet number space the connection closes at the first; just under the cap on every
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
        while pieces < 4 * cap {
            let mut payload = Vec::new();
            fr(&mut payload, 0x0e, &[id, 1 + 2 * pieces, 1], b"z");
            p.inject(PN + pieces, &payload);
            pieces += 1;
        }
        assert_eq!(p.server_closed_with(), None, "{name}");
        assert_eq!(
            p.server.spaces[2].largest_received(),
            Some(PN + cap - 1),
            "{name}: the pieces past the cap are not acknowledged"
        );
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
        // After its ClientHello a client has nothing to say in the clear,
        // and after the handshake nothing at all: the first piece is one
        // too many (RFC 9001, 4.1.3).
        let (closed_with, at) = match space {
            SpaceId::Initial => (code::PROTOCOL_VIOLATION, 1),
            SpaceId::Data => (code::CRYPTO_ERROR + 10, 1),
            SpaceId::Handshake => (code::CRYPTO_BUFFER_EXCEEDED, cap + 1),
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
    // But for one with a PING that asks for an ACK of the ranges, and its
    // probes.
    let tracked = p.server.spaces[2].sent().count();
    assert!(tracked <= 16, "{tracked} ACKs tracked");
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

/// 1-RTT packets that come before the handshake is over wait, and nothing
/// says yet whose they are. A datagram may have 64 KiB, and a server has a
/// thousand handshakes going at once.
#[test]
fn packets_that_wait_for_the_end_of_the_handshake() {
    let mut p = before_finished();
    let mut d = vec![0x40; 65_000];
    d[1..9].copy_from_slice(&p.server.local_cid);
    let m = mark();
    for _ in 0..10 {
        p.server.handle(p.now, &mut d);
    }
    assert!(!p.server.has_ended());
    m.within(17 * KIB, 100 * MS, "1-RTT packets before the Finished");
}

/// A client that acknowledges nothing and comes from another network with
/// each packet: every path starts with a window of its own, and what went to
/// the ones before it was remembered for good.
#[test]
fn a_peer_on_the_move_that_never_acknowledges() {
    let mut buf = vec![0; 2048];
    let mut p = Pair::established(Config::default());
    p.server.remote = Some("192.0.2.7:4433".parse().unwrap());
    let before = p.server.spaces[2].sent().count();
    let m = mark();
    let mut sent = 0u64;
    for i in 0..200_000u32 {
        let at = std::net::Ipv6Addr::from(u128::from(i) | 0x2001_0db8 << 96);
        let at = SocketAddr::new(at.into(), 4433);
        // As `handle_from` does with a PING from there.
        (p.server.rx_from, p.server.rx_len) = (Some(at), 1200);
        p.inject(PN + u64::from(i), &[1]);
        p.server.on_peer_migrated(p.now, at);
        while p.server.poll_transmit_to(p.now, &mut buf).is_some() {
            sent += 1;
        }
        if i % 100 == 99 {
            p.now += Duration::from_millis(1);
            p.server.on_timeout(p.now);
        }
    }
    let tracked = p.server.spaces[2].sent().count() - before;
    eprintln!("never acknowledged, on the move: {tracked} packets tracked of {sent}");
    assert_eq!(p.server_closed_with(), None);
    assert!(tracked <= 512, "{tracked} packets tracked");
    m.within(128 * KIB, 2_000 * MS, "never acknowledged, on the move");
    // One that hears something on its new path is followed again.
    let there = "192.0.2.8:4433".parse().unwrap();
    p.server.on_peer_migrated(p.now, there);
    assert_ne!(p.server.remote, Some(there));
    // Not `next_pn() - 1`, which may be a number left out on purpose.
    let newest = p.server.spaces[2].sent().last().unwrap().pn;
    let newest = 0x8000_0000 | newest as u32;
    let ack = [&[2][..], &newest.to_be_bytes(), &[0, 0, 0]].concat();
    p.inject(2 * PN, &ack);
    p.server.on_peer_migrated(p.now, there);
    assert_eq!(p.server.remote, Some(there));
}

/// The same from a client that goes back home each time, where the address it
/// left is asked whether it is still there, and acknowledges that question
/// alone: it is not among the packets remembered, so an ACK of it takes none
/// of the others out.
#[test]
fn a_peer_on_the_move_that_acknowledges_what_is_not_remembered() {
    let mut buf = vec![0; 2048];
    let mut p = Pair::established(Config::default());
    let home = "192.0.2.7:4433".parse().unwrap();
    p.server.remote = Some(home);
    let before = p.server.spaces[2].sent().count();
    let m = mark();
    for i in 0..20_000u32 {
        let at = std::net::Ipv6Addr::from(u128::from(i) | 0x2001_0db8 << 96);
        let at = SocketAddr::new(at.into(), 4433);
        (p.server.rx_from, p.server.rx_len) = (Some(at), 1200);
        p.inject(PN + 2 * u64::from(i), &[1]);
        p.server.on_peer_migrated(p.now, at);
        let mut asked = None;
        loop {
            let pn = p.server.spaces[2].next_pn();
            let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) else {
                break;
            };
            if t.to == Some(home) {
                asked = Some(pn);
            }
        }
        if let Some(pn) = asked {
            let mut ack = Vec::new();
            fr(&mut ack, 0x02, &[pn, 0, 0, 0], &[]);
            (p.server.rx_from, p.server.rx_len) = (Some(home), 1200);
            p.inject(PN + 2 * u64::from(i) + 1, &ack);
            p.server.on_peer_migrated(p.now, home);
        }
        if i % 100 == 99 {
            p.now += Duration::from_millis(1);
            p.server.on_timeout(p.now);
        }
    }
    let tracked = p.server.spaces[2].sent().count() - before;
    eprintln!("on the move, acknowledging what is not remembered: {tracked} packets tracked");
    assert_eq!(p.server_closed_with(), None);
    assert!(tracked <= 512, "{tracked} packets tracked");
    m.within(
        128 * KIB,
        2_000 * MS,
        "on the move, acknowledging what is not remembered",
    );
    // Nor is it held to the bound for good: so does a client whose packets
    // someone copies and sends on from elsewhere (RFC 9000, 9.3.3), and
    // when it moves itself the server has to follow.
    let there = "192.0.2.8:4433".parse().unwrap();
    (p.server.rx_from, p.server.rx_len) = (Some(there), 1200);
    p.inject(PN + 2 * 20_000, &[1]);
    p.server.on_peer_migrated(p.now, there);
    assert_eq!(p.server.remote, Some(there));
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
            let mut ask = Challenge::new(now, Duration::from_secs(3600));
            ask.data = i.to_be_bytes();
            ours.challenge = Some(Box::new(ask));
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

/// RFC 9001, 4.1.3: once TLS reads from the Handshake level, an Initial
/// packet may bring no CRYPTO data not seen before.
#[test]
fn new_crypto_data_at_an_old_encryption_level() {
    let (sc, cc) = configs();
    let (mut p, flight) = unstarted(sc, cc);
    for mut d in flight {
        p.server.handle(p.now, &mut d);
    }
    let mut buf = vec![0; 2048];
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    // The server's Initial packet alone, without what is coalesced.
    let first = packet::parse(&buf[..n], 8).unwrap();
    assert_eq!(first.kind, Kind::Initial);
    let len = first.len;
    p.client.handle(p.now, &mut buf[..len]);
    assert!(p.client.keys[1].is_some(), "Handshake keys");
    assert!(!p.client.discarded[0], "Initial keys still there");
    // An EncryptedExtensions in clear text: no extensions.
    let end = p.client.hs.crypto_received(SpaceId::Initial);
    let mut forged = Vec::new();
    fr(&mut forged, 0x06, &[end, 6], &[8, 0, 0, 2, 0, 0]);
    let r = p
        .client
        .handle_payload(p.now, SpaceId::Initial, Kind::Initial, 1_000, &forged);
    assert_eq!(r.map_err(|e| e.code), Err(code::PROTOCOL_VIOLATION));
}

/// A datagram of the client's that asks for an answer: its length.
fn ping(p: &mut Pair, buf: &mut [u8]) -> usize {
    p.client.probes[2] = 1;
    p.client.poll_transmit_to(p.now, buf).unwrap().len
}

/// An MTU probe of the old path, acknowledged after the
/// peer moved to another network, says nothing about the new path.
#[test]
fn an_mtu_probe_of_the_old_path_does_not_raise_the_new_ones() {
    let mut p = addressed_pair();
    let mut buf = vec![0; 2048];
    // The old path's search is still under way, its probe on the wire.
    p.server.mtu = MtuSearch::new(1_200, 1_452);
    let probe = p.server.poll_transmit_to(p.now, &mut buf).unwrap();
    assert_eq!(probe.len, 1_452);
    let probe_pn = p.server.spaces[2].sent().last().unwrap().pn;
    let n = ping(&mut p, &mut buf);
    p.server
        .handle_from(p.now, at("203.0.113.9:4433"), &mut buf[..n], None);
    assert_eq!(p.server.mtu.current(), 1_200);
    let mut ack = Vec::new();
    fr(&mut ack, 0x02, &[probe_pn, 0, 0, 0], &[]);
    p.inject(PN, &ack);
    assert_eq!(p.server.mtu.current(), 1_200, "no probe answered here");
}

/// Nor does one that was lost.
#[test]
fn a_lost_mtu_probe_of_the_old_path_is_no_loss_of_the_new_ones() {
    let mut p = addressed_pair();
    let mut buf = vec![0; 2048];
    p.server.mtu = MtuSearch::new(1_200, 1_452);
    let probe = p.server.poll_transmit_to(p.now, &mut buf).unwrap();
    assert_eq!(probe.len, 1_452);
    let n = ping(&mut p, &mut buf);
    p.server
        .handle_from(p.now, at("203.0.113.9:4433"), &mut buf[..n], None);
    // The new path has a probe of the same size on its way.
    p.server.mtu.on_probe_sent(1_452);
    let last = lose_all_but_the_next(&mut p);
    assert!(p.server.spaces[2].sent().all(|s| s.pn + 3 > last));
    assert_eq!(p.server.mtu.next_probe(p.now), None, "it is still out");
}

/// The server sends three more packets, of which the last is acknowledged:
/// all before them are lost. Returns its number.
fn lose_all_but_the_next(p: &mut Pair) -> u64 {
    let mut last = 0;
    for _ in 0..3 {
        last = p.server.spaces[2].on_sent(p.now, 40, true, true, u32::MAX, false);
        p.server.in_flight += 40;
    }
    let mut ack = Vec::new();
    fr(&mut ack, 0x02, &[last, 0, 0, 0], &[]);
    p.inject(PN, &ack);
    last
}

/// RFC 9000, 13.4.2: where every marked packet is lost the marks are what
/// loses them, and no more go out.
#[test]
fn marks_that_never_arrive_are_given_up() {
    let mut p = addressed_pair();
    p.server.ecn = EcnValidation::new(true);
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from_static(b"x")));
    let t = p.server.poll_transmit_to(p.now, &mut [0; 2048]).unwrap();
    assert!(t.ecn.is_some());
    p.server.ecn.on_pto();
    assert!(!p.server.ecn.is_failed());
    lose_all_but_the_next(&mut p);
    assert!(p.server.ecn.is_failed());
}

/// Losses of small packets say nothing about the size a path carries: they
/// are no sign of a black hole (RFC 8899, 4.3).
#[test]
fn lost_small_packets_do_not_shrink_the_mtu() {
    let mut p = addressed_pair();
    let mtu = p.server.mtu.current();
    assert!(mtu > MIN_INITIAL);
    let mut buf = vec![0; 2048];
    for _ in 0..5 {
        p.server.probes[2] = 1;
        while p.server.poll_transmit_to(p.now, &mut buf).is_some() {}
        lose_all_but_the_next(&mut p);
        // A larger one passes in between, or they count as one flight.
        p.server.mtu.on_acked(mtu - 1);
        p.now += Duration::from_secs(1);
    }
    assert!(p.server.lost_packets >= 5);
    assert_eq!(p.server.mtu.current(), mtu);
}

/// MAX_DATA one byte higher each time, 280 frames a packet, with the
/// default 100 streams open and unfinished.
#[test]
fn max_data_raised_byte_by_byte() {
    let mut p = Pair::established(Config::default());
    let mut payload = Vec::new();
    for s in 0..100 {
        fr(&mut payload, 0x0a, &[client_bidi(s), 1], b"x");
    }
    p.inject(PN, &payload);
    assert_eq!(p.server.streams.len(), 100);
    let mut max = p.server.flow.send_max;
    let mut m = mark();
    for pn in (PN + 1..).take(2_000) {
        m.aside(|| {
            payload.clear();
            for _ in 0..280 {
                max += 1;
                fr(&mut payload, 0x10, &[max], &[]);
            }
        });
        p.inject(pn, &payload);
        while p.server.poll_event().is_some() {}
    }
    assert_eq!(p.server_closed_with(), None);
    m.within(64 * KIB, 200 * MS, "560,000 raises of MAX_DATA");
}

/// A client that opens streams and resets and stops each one at once, 13
/// bytes of frames a stream, and acknowledges nothing: the RESET_STREAM
/// frames that answer them wait for the congestion window, and the
/// streams' allowance must not come back before they are acknowledged
/// (RFC 9000, 3.1), or the list of them grows for ever.
#[test]
fn reset_and_stopped_streams_never_acknowledged() {
    let mut buf = vec![0; 2048];
    let mut p = Pair::established(Config::default());
    let m = mark();
    let (mut pn, mut payload) = (PN, Vec::new());
    for s in 0..200_000 {
        // As many as the server allows at once.
        let last = s + 1 == p.server.bidi.remote_max;
        fr(&mut payload, 0x04, &[client_bidi(s), 1, 0], &[]);
        fr(&mut payload, 0x05, &[client_bidi(s), 1], &[]);
        if payload.len() > 1380 || last {
            p.inject(pn, &payload);
            pn += 1;
            payload.clear();
            while p.server.accept_stream().is_some() {}
            while p.server.poll_event().is_some() {}
            while p.server.poll_transmit(p.now, &mut buf).is_some() {}
            p.now += Duration::from_micros(100);
            p.server.on_timeout(p.now);
        }
        if s + 1 >= p.server.bidi.remote_max {
            break;
        }
    }
    assert_eq!(p.server_closed_with(), None);
    assert!(p.server.bidi.remote_max <= 200, "the allowance came back");
    m.within(256 * KIB, 500 * MS, "resets never acknowledged");
}

/// A packet of `c`'s with these frames, sealed with its keys: what a
/// client with a stack of its own may send.
fn made(c: &mut Connection, kind: Kind, pn: u64, payload: &[u8]) -> Vec<u8> {
    let (dcid, scid) = (c.remote_cid, c.local_cid);
    let at = match kind {
        Kind::Short => 1 + dcid.len() + 4,
        _ => packet::long_header_len(kind, dcid.len(), scid.len(), 0, 4),
    };
    let mut out = vec![0; at + payload.len() + 16];
    out[at..at + payload.len()].copy_from_slice(payload);
    let (_, pn_offset) = match kind {
        Kind::Short => packet::write_short(&mut out, &dcid, c.key_phase, pn, 4),
        _ => packet::write_long(
            &mut out,
            kind,
            packet::V1,
            &dcid,
            &scid,
            b"",
            pn,
            4,
            payload.len(),
            16,
        ),
    }
    .unwrap();
    let keys = c.keys[if kind == Kind::Short { 2 } else { 1 }]
        .as_ref()
        .expect("keys");
    packet::seal(&mut out, pn_offset, pn, keys.local()).unwrap();
    out
}

/// A client that knows the server's first flight and has not answered it.
fn before_finished() -> Pair {
    let mut p = pair(Config::default());
    let mut buf = vec![0; 65536];
    while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
        p.client.handle(p.now, &mut buf[..n]);
    }
    assert!(p.client.is_established() && !p.server.is_established());
    p
}

/// A draining connection only waits (RFC 9000, 10.2.2): what comes behind
/// a CONNECTION_CLOSE in the same datagram does not bring it back.
#[test]
fn a_finished_behind_a_connection_close() {
    let mut p = before_finished();
    let mut payload = Vec::new();
    fr(&mut payload, 0x1c, &[0, 0, 0], &[]);
    let mut datagram = made(&mut p.client, Kind::Handshake, 1_000, &payload);
    // The client's Finished behind it, first in a packet of its own.
    let hs = p.client.hs.crypto_send(SpaceId::Handshake).unwrap();
    let (offset, finished) = hs.next_piece(1_000).unwrap();
    payload.clear();
    fr(
        &mut payload,
        0x06,
        &[offset, finished.len() as u64],
        finished,
    );
    datagram.extend(made(&mut p.client, Kind::Handshake, 1_001, &payload));
    p.server.handle(p.now, &mut datagram);
    let mut buf = vec![0; 65536];
    let seen = events(&mut p.server);
    // An hour later, with a PING from the client every 20 seconds.
    let mut alive = Duration::ZERO;
    for i in 0..180u64 {
        p.now += Duration::from_secs(20);
        p.server.on_timeout(p.now);
        if p.server.is_closed() {
            break;
        }
        alive += Duration::from_secs(20);
        let mut d = made(&mut p.client, Kind::Short, 1_000 + i, &[1]);
        p.server.handle(p.now, &mut d);
        while p.server.poll_transmit(p.now, &mut buf).is_some() {}
    }
    assert!(
        !seen.contains(&Event::Connected) && alive.is_zero(),
        "closed, and still there {alive:?} later: {seen:?}"
    );
}

/// The same for 1-RTT packets: behind the CONNECTION_CLOSE in its datagram,
/// and where they waited for the end of the handshake; and no more than a
/// few wait, whoever sent them (RFC 9001, 5.7).
#[test]
fn nothing_behind_a_connection_close_is_read() {
    let frame = |ty, fields: &[u64], bytes: &[u8]| {
        let mut out = Vec::new();
        fr(&mut out, ty, fields, bytes);
        out
    };
    let close = frame(0x1c, &[0, 0, 0], &[]);
    let stream_of = |id| frame(0x0a, &[id, 1], b"x");
    let opened = |c: &mut Connection| {
        let seen = events(c);
        assert!(matches!(seen.last(), Some(Event::Closed(_))), "{seen:?}");
        seen.iter().any(|e| matches!(e, Event::StreamOpened(_)))
    };
    // In one datagram, to a client: the handshake's keys, then 1-RTT ones.
    let mut p = before_finished();
    let mut datagram = made(&mut p.server, Kind::Handshake, 1_000, &close);
    datagram.extend(made(&mut p.server, Kind::Short, 1_000, &stream_of(1)));
    p.client.handle(p.now, &mut datagram);
    assert!(!opened(&mut p.client));
    // In one packet.
    let mut p = Pair::established(Config::default());
    events(&mut p.server);
    p.inject(1_000, &[close.clone(), stream_of(0)].concat());
    assert!(!opened(&mut p.server));
    // Waiting for the client's Finished.
    let mut p = before_finished();
    for (pn, payload) in [(1_000, close), (1_001, stream_of(0))] {
        let mut d = made(&mut p.client, Kind::Short, pn, &payload);
        p.server.handle(p.now, &mut d);
    }
    for _ in 0..100 {
        p.server.handle(p.now, &mut [0x40; 1_200]);
    }
    assert!(p.server.early_short.len() <= EARLY_SHORT_KEPT);
    let mut buf = vec![0; 65536];
    while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
        p.server.handle(p.now, &mut buf[..n]);
    }
    assert!(!opened(&mut p.server));
}

/// What still comes on a stream we stopped is nobody's: its bytes go back to
/// the connection's window, and the stream goes with its end.
#[test]
fn data_on_a_stopped_stream_costs_no_credit() {
    let mut p = Pair::established(Config::default());
    let id = StreamId(2);
    let data = |offset: u64, fin| {
        let mut out = Vec::new();
        let ty = 0x0e | u64::from(fin);
        fr(&mut out, ty, &[id.0, offset, 100], &[7; 100]);
        out
    };
    p.inject(PN, &data(0, false));
    assert_eq!(p.server.accept_stream(), Some(id));
    assert!(p.server.stop(id, 0));
    p.inject(PN + 1, &data(100, false));
    p.inject(PN + 2, &data(200, true));
    p.server.audit_quiet().unwrap();
}

/// A stream that is told readable is not told so again for each frame until
/// the application was given the event: a byte each would fill the memory.
#[test]
fn many_small_frames_make_one_event() {
    let mut p = Pair::established(Config::default());
    events(&mut p.server);
    for i in 0..100 {
        let mut out = Vec::new();
        fr(&mut out, 0x0e, &[2, i, 1], b"x");
        p.inject(PN + i, &out);
    }
    let seen = events(&mut p.server);
    let id = StreamId(2);
    assert_eq!(seen, [Event::StreamOpened(id), Event::Readable(id)]);
}

/// A server that sends one NEW_TOKEN after the other fills nobody's memory:
/// the client remembers a few, to know them when they come again.
#[test]
fn a_flood_of_tokens_is_not_remembered() {
    let mut p = Pair::established(Config::default());
    events(&mut p.client);
    for i in 0..100u8 {
        for again in 0..2 {
            let mut token = Vec::new();
            fr(&mut token, 0x07, &[4], &[i, 0, 0, 0]);
            let pn = PN + 2 * u64::from(i) + again;
            p.client
                .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &token)
                .unwrap();
        }
    }
    assert_eq!(p.client.new_tokens.len(), NEW_TOKENS_KEPT);
    assert_eq!(events(&mut p.client).len(), 100);
}

/// Clients that never finish their handshakes do not keep others out for
/// good.
#[test]
fn handshakes_kept_up_and_never_finished() {
    let (sc, cc) = configs();
    let mut now = Instant::now();
    let mut config = EndpointConfig::new(Config::default(), Some(sc.into()), 1);
    config.max_unaccepted = 4;
    let mut server = Endpoint::new(config);
    let connect = |n: u8, now| {
        let name = "localhost".try_into().unwrap();
        Connection::connect(
            cc.clone(),
            Config::default(),
            name,
            cid(n),
            cid(100 + n),
            now,
        )
        .unwrap()
    };
    let mut buf = vec![0; 65536];
    let mut answer = vec![0; 2048];
    let mut attackers = Vec::new();
    for n in 0..4 {
        let mut c = connect(n, now);
        let mut slot = None;
        while let Some(len) = c.poll_transmit(now, &mut buf) {
            match server.handle(now, at(CLIENT_AT), &mut buf[..len], None, &mut answer) {
                Received::New(s) => slot = Some(s),
                r => assert!(matches!(r, Received::Conn(_)), "{r:?}"),
            }
        }
        let slot = slot.expect("a connection");
        while let Some(t) = server.poll_transmit(slot, now, &mut buf) {
            c.handle(now, &mut buf[..t.len]);
        }
        // It could answer with its Finished now, and does not.
        assert!(c.is_established());
        attackers.push((slot, c));
    }
    let mut sent = 0;
    let start = now;
    for i in 0..30 {
        now += Duration::from_secs(20);
        for (slot, c) in &mut attackers {
            // As the driver has it.
            if !server.slots().any(|s| s == *slot) {
                continue;
            }
            server.conn(*slot).on_timeout(now);
            let over = server.conn(*slot).is_closed();
            let limit = crate::native::waiting::HANDSHAKE_TIMEOUT;
            assert_eq!(over, now - start >= limit, "after {:?}", now - start);
            if over {
                server.remove(*slot);
                continue;
            }
            let mut d = made(c, Kind::Handshake, 1_000 + i, &[1]);
            sent += d.len();
            server.handle(now, at(CLIENT_AT), &mut d, None, &mut answer);
            while server.poll_transmit(*slot, now, &mut buf).is_some() {}
        }
    }
    assert_eq!(server.slots().count(), 0, "kept for ten minutes");
    // Ten minutes later, somebody else.
    let mut c = connect(50, now);
    let n = c.poll_transmit(now, &mut buf).unwrap();
    let r = server.handle(now, at("192.0.2.77:4000"), &mut buf[..n], None, &mut answer);
    assert!(
        matches!(r, Received::New(_)),
        "{r:?}: {} connections not accepted, kept for ten minutes with {sent} bytes",
        server.unaccepted()
    );
}

/// Streams without a byte in them count, too, until the application took
/// them.
#[test]
fn empty_streams_reset_before_they_are_taken() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    let mut opened = 0;
    let mut bytes = 0;
    for pn in PN..PN + 1_000 {
        let mut payload = Vec::new();
        while payload.len() < 1_100 {
            if opened == p.server.uni.remote_max {
                break;
            }
            let id = opened << 2 | 2;
            // STREAM with a length and FIN, and nothing in it.
            fr(&mut payload, 0x0b, &[id, 0], &[]);
            fr(&mut payload, 0x04, &[id, 0, 0], &[]);
            opened += 1;
        }
        if payload.is_empty() {
            break;
        }
        bytes += payload.len();
        p.inject(pn, &payload);
        assert!(p.server.is_established(), "{:?}", events(&mut p.server));
    }
    assert!(
        opened <= 100,
        "{opened} streams opened with {bytes} bytes, {} waiting to be taken, {} known",
        p.server.accept_queue.len(),
        p.server.streams.len(),
    );
    // Taken and read, they make room.
    while let Some(id) = p.server.accept_stream() {
        assert_eq!(p.server.read_chunk(id), None);
        assert!(p.server.is_finished(id));
    }
    assert_eq!(p.server.streams.len(), 0);
    assert!(p.server.uni.remote_max > 100);
}

/// A client that stops one stream over and over in one datagram as large
/// as UDP takes: what is kept for it does not grow with the frames.
#[test]
fn one_stream_stopped_again_and_again() {
    let mut p = Pair::established(Config::default());
    let id = client_bidi(0);
    let mut payload = Vec::new();
    fr(&mut payload, 0x0a, &[id, 2], b"hi");
    p.inject(PN, &payload);
    let m = mark();
    payload.clear();
    while payload.len() + 3 <= 65_507 - 1 - 20 - 4 - 16 {
        fr(&mut payload, 0x05, &[id, 1], &[]);
    }
    p.inject(PN + 1, &payload);
    assert_eq!(p.server_closed_with(), None);
    while p.server.poll_event().is_some() {}
    // The datagram itself is the first 64 KiB.
    m.within(80 * KIB, 20 * MS, "one stream stopped 21,800 times");
}

/// A peer that raises the stream limit by one 19,000 times in one datagram:
/// the application is told once, and nothing is kept for the rest.
#[test]
fn stream_limit_raised_one_by_one() {
    let mut p = Pair::established(Config::default());
    let mut max = p.server.bidi.local_max;
    while p.server.poll_event().is_some() {}
    let mut payload = Vec::new();
    while payload.len() + 5 <= 65_507 - 1 - 20 - 4 - 16 {
        max += 1;
        fr(&mut payload, 0x12, &[max], &[]);
    }
    let m = mark();
    p.inject(PN, &payload);
    assert_eq!(p.server_closed_with(), None);
    let told = std::iter::from_fn(|| p.server.poll_event()).count();
    assert_eq!(told, 1);
    m.within(80 * KIB, 20 * MS, "MAX_STREAMS raised 19,000 times");
}
