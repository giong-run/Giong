//! Known attacks on TLS 1.3 record layers, against giong-tls' own
//! ([`Records`]) and, for comparison, rustls': floods of records that do
//! no work, key updates asked of a peer that never reads (CVE-2019-9512's
//! pattern carried over to TLS), handshake messages spread over records
//! and never finished, messages across a key change (RUSTSEC-2026-0285),
//! alerts. Each with a bound on the heap the attacked side holds and the
//! time it spends; `docs/ATTACKS.md` lists them.
//!
//! The attacker is the in-memory client of [`Pair`], whose records seal
//! whatever the test asks; heap is counted per thread by this test
//! binary's allocator ([`Counting`]), and every test runs on a thread of
//! its own.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use super::*;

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
const MS: Duration = Duration::from_millis(1);

/// A pair on records, and the client's records to attack with.
fn records_pair() -> Pair {
    let (cert, key) = cert();
    let mut pair = Pair::new(cert.as_bytes(), key.as_bytes(), true, true);
    // The server's tickets.
    let _ = pair.exchange();
    pair
}

/// Feeds `wire` to the server in pieces of at most 64 KiB, as reads from a
/// socket would; `Err` once it refuses.
fn feed(server: &mut User, wire: &mut Vec<u8>) -> Result<(), ()> {
    let mut plain = Vec::new();
    for piece in wire.chunks(64 * 1024) {
        server.read_tls(piece, &mut plain).map_err(|_| ())?;
        plain.clear();
    }
    wire.clear();
    Ok(())
}

/// A client asks for a key update again and again (31 at a time, and a
/// byte of data to reset the limit of 32 between records of data) and
/// never reads. RFC 8446, 4.6.3: a side that gets several while silent
/// answers with a single update. Here the server, which sends nothing,
/// must not queue an answer per request.
#[test]
fn key_updates_asked_of_a_server_whose_peer_never_reads() {
    for server_records in [true, false] {
        let (cert, key) = cert();
        let mut pair = Pair::new(cert.as_bytes(), key.as_bytes(), true, server_records);
        let _ = pair.exchange();
        let mut m = mark();
        let mut wire = Vec::new();
        for _ in 0..5_000 {
            let client = pair.client.records_mut().expect("client records");
            m.aside(|| {
                for _ in 0..31 {
                    request_key_update(client, &mut wire);
                }
                seal(client, APPLICATION_DATA, b"x", &mut wire);
            });
            if wire.len() > 60_000 {
                feed(&mut pair.server, &mut wire).expect("the server reads");
            }
        }
        feed(&mut pair.server, &mut wire).expect("the server reads");
        let what = if server_records {
            "155,000 key update requests, records"
        } else {
            "155,000 key update requests, rustls"
        };
        // The input not yet read, up to a record of it, and one answer.
        m.within(160 * KIB, 3_000 * MS, what);
        // What the server owes goes out, and the client reads it.
        let mut back = Vec::new();
        pair.server.write_tls(&mut back);
        let mut plain = Vec::new();
        assert!(pair.client.read_tls(&back, &mut plain).is_ok());
        assert!(back.len() < 1024, "{} bytes owed", back.len());
        assert_eq!(send(&mut pair.server, &mut pair.client, b"after"), b"after");
    }
}

/// A million records of no data (allowed: RFC 8446, 5.4) cost a record's
/// decryption each and nothing kept.
#[test]
fn records_of_no_data() {
    let mut pair = records_pair();
    let mut m = mark();
    let mut wire = Vec::new();
    let mut left = 1_000_000;
    while left > 0 {
        let client = pair.client.records_mut().expect("client records");
        m.aside(|| {
            while left > 0 && wire.len() <= 60_000 {
                seal(client, APPLICATION_DATA, &[], &mut wire);
                left -= 1;
            }
        });
        feed(&mut pair.server, &mut wire).expect("the server reads");
    }
    // What is kept is the input not yet read: up to a record of it. The
    // time bound leaves room for a slow runner (a debug build on Windows took
    // 8.05 s against 8 s in a merge queue run); a cost that grows with the
    // records kept would still go far past it.
    m.within(160 * KIB, 2_000 * MS, "a million empty records");
}

/// Key updates that ask for nothing back: at most 32 between two records
/// of data (rustls' limit, from BoringSSL), the 33rd ends the connection.
#[test]
fn key_updates_without_data_between() {
    let mut pair = records_pair();
    let mut wire = Vec::new();
    let client = pair.client.records_mut().expect("client records");
    for _ in 0..32 {
        key_update(client, &mut wire);
    }
    feed(&mut pair.server, &mut wire).expect("32 are allowed");
    let client = pair.client.records_mut().expect("client records");
    key_update(client, &mut wire);
    assert!(feed(&mut pair.server, &mut wire).is_err(), "the 33rd");
}

/// A handshake message announced at the largest length allowed and sent
/// a byte per record, never finished: the server holds the message so far
/// (at most 64 KiB) and nothing else, and data in the middle of it ends
/// the connection.
#[test]
fn a_handshake_message_never_finished() {
    let mut pair = records_pair();
    let m = mark();
    let mut wire = Vec::new();
    let client = pair.client.records_mut().expect("client records");
    seal(
        client,
        HANDSHAKE,
        &[NEW_SESSION_TICKET, 0, 0xff, 0xff],
        &mut wire,
    );
    for _ in 0..0xfffe {
        let client = pair.client.records_mut().expect("client records");
        seal(client, HANDSHAKE, &[0], &mut wire);
        if wire.len() > 60_000 {
            feed(&mut pair.server, &mut wire).expect("the server reads");
        }
    }
    feed(&mut pair.server, &mut wire).expect("the server reads");
    // The message so far, grown by doubling, and the input not yet read.
    m.within(256 * KIB, 500 * MS, "a handshake message a byte a record");
    let client = pair.client.records_mut().expect("client records");
    seal(client, APPLICATION_DATA, b"x", &mut wire);
    assert!(
        feed(&mut pair.server, &mut wire).is_err(),
        "data inside a message"
    );

    // Longer than allowed: refused when its header arrives.
    let mut pair = records_pair();
    let client = pair.client.records_mut().expect("client records");
    seal(client, HANDSHAKE, &[NEW_SESSION_TICKET, 1, 0, 0], &mut wire);
    assert!(
        feed(&mut pair.server, &mut wire).is_err(),
        "a message of 64 KiB"
    );
}

/// RUSTSEC-2026-0285 (rustls, 2026) after the handshake: a message after a
/// KeyUpdate in the same record would be read under the wrong key. The
/// KeyUpdate must end its record (RFC 8446, 5.1).
#[test]
fn a_message_after_a_key_update_in_the_same_record() {
    for second in [
        &[KEY_UPDATE, 0, 0, 1, 0][..],
        &[NEW_SESSION_TICKET, 0, 0, 0][..],
        &[KEY_UPDATE, 0, 0][..],
    ] {
        let mut pair = records_pair();
        let mut wire = Vec::new();
        let mut payload = vec![KEY_UPDATE, 0, 0, 1, 0];
        payload.extend_from_slice(second);
        let client = pair.client.records_mut().expect("client records");
        seal(client, HANDSHAKE, &payload, &mut wire);
        assert!(feed(&mut pair.server, &mut wire).is_err(), "{second:?}");
    }
}

/// Warning alerts: TLS 1.3 has none but user_canceled, of which rustls
/// takes four; records of padding only, or of an unknown inner type, end
/// the connection.
#[test]
fn alerts_padding_and_unknown_types() {
    let mut pair = records_pair();
    let mut wire = Vec::new();
    for _ in 0..4 {
        let client = pair.client.records_mut().expect("client records");
        seal(client, ALERT, &[ALERT_WARNING, USER_CANCELED], &mut wire);
    }
    feed(&mut pair.server, &mut wire).expect("four are allowed");
    let client = pair.client.records_mut().expect("client records");
    seal(client, ALERT, &[ALERT_WARNING, USER_CANCELED], &mut wire);
    assert!(feed(&mut pair.server, &mut wire).is_err(), "the fifth");

    for inner in [&[0u8; 100][..], &[24, 0, 0][..], &[20][..]] {
        let mut pair = records_pair();
        let client = pair.client.records_mut().expect("client records");
        seal_inner(client, inner, &mut wire);
        assert!(feed(&mut pair.server, &mut wire).is_err(), "{inner:?}");
    }
}

/// A record header announcing more than a TLS 1.3 record may carry ends
/// the connection at once, before its body is buffered; a header that
/// stops half way holds five bytes.
#[test]
fn record_headers_past_the_limit() {
    let mut pair = records_pair();
    let m = mark();
    let mut plain = Vec::new();
    let len = MAX_CIPHERTEXT + 1;
    let header = [APPLICATION_DATA, 3, 3, (len >> 8) as u8, len as u8];
    assert!(pair.server.read_tls(&header, &mut plain).is_err());
    m.within(KIB, 5 * MS, "an oversized record header");
}
