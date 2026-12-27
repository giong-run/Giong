//! What an endpoint says of the limits it is held by and those it sets
//! (RFC 9000, 4.1, 4.6 and 13.3).

use super::rfc9000::{fr, frames_for, takes, PN};
use super::*;

const MAX_STREAM_DATA: u64 = 0x11;
const DATA_BLOCKED: u64 = 0x14;
const STREAM_DATA_BLOCKED: u64 = 0x15;
const STREAMS_BLOCKED_UNI: u64 = 0x17;

/// The frames of all `from` has to send now, by type and bytes, but for
/// PADDING, not delivered.
fn sends(from: &mut Connection, to: &Connection, now: Instant) -> Vec<(u64, Vec<u8>)> {
    let mut buf = vec![0; 65536];
    let mut out = Vec::new();
    while let Some(n) = from.poll_transmit(now, &mut buf) {
        out.extend(frames_for(to, &buf[..n]));
    }
    out.retain(|(ty, _)| *ty != 0);
    out
}

fn count(frames: &[(u64, Vec<u8>)], ty: u64) -> usize {
    frames.iter().filter(|(t, _)| *t == ty).count()
}

/// What the client sends now goes to the server.
fn to_server(p: &mut Pair) {
    let mut buf = vec![0; 65536];
    while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
        p.server.handle(p.now, &mut buf[..n]);
    }
}

/// RFC 9000, 13.3: once the final size of a stream is known, credit for it
/// is of no use. Neither what was lost goes again, nor what was due yet.
#[test]
fn a_stream_whose_size_is_known_gets_no_more_credit() {
    for lost in [true, false] {
        let mut p = pair(Config {
            stream_window: 1000,
            ..Config::default()
        });
        p.run(|_, _| {});
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from(vec![7; 500])));
        to_server(&mut p);
        assert_eq!(p.server.read(id, |_| {}), Some(500));
        if lost {
            let first = sends(&mut p.server, &p.client, p.now);
            assert_eq!(count(&first, MAX_STREAM_DATA), 1);
        }
        // Not read, so that the stream stays.
        assert!(p.client.write(id, Bytes::from(vec![7; 100])));
        assert!(p.client.finish(id));
        to_server(&mut p);
        if lost {
            p.server.on_lost(Retx::MaxStreamData(id));
        }
        let then = sends(&mut p.server, &p.client, p.now);
        assert_eq!(count(&then, MAX_STREAM_DATA), 0, "lost: {lost}");
        // Nothing waits for it either.
        p.now += Duration::from_secs(1);
        p.server.on_timeout(p.now);
        assert!(!p.server.data_to_send());
    }
}

/// A pair whose server allows 1,000 bytes on the connection and `stream` on
/// a stream, and two streams of each kind.
fn narrow(stream: u64) -> Pair {
    let mut p = pair(Config {
        conn_window: 1000,
        stream_window: stream,
        max_streams_bidi: 2,
        max_streams_uni: 2,
        ..Config::default()
    });
    p.run(|_, _| {});
    p
}

fn zeros(n: usize) -> Bytes {
    Bytes::from(vec![0; n])
}

/// RFC 9000, 4.1: a sender with data that a limit holds back says so, once
/// for each limit, and in the packet of the last data that went.
#[test]
fn a_sender_held_by_a_limit_says_so_once() {
    for (stream, ty) in [(1 << 20, DATA_BLOCKED), (600, STREAM_DATA_BLOCKED)] {
        let mut p = narrow(stream);
        let id = p.client.open(Dir::Uni).unwrap();
        let limit = stream.min(1000);
        let told = |n: u64| match ty {
            DATA_BLOCKED => fr(ty, &[n], b""),
            _ => fr(ty, &[id.0, n], b""),
        };
        // Up to the limit nothing holds it.
        assert!(p.client.write(id, zeros(limit as usize)));
        let mut buf = vec![0; 65536];
        let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
        let frames = frames_for(&p.server, &buf[..n]);
        assert_eq!(count(&frames, ty), 0, "{frames:?}");
        p.server.handle(p.now, &mut buf[..n]);
        assert!(p.client.poll_transmit(p.now, &mut buf).is_none());
        // Data that finds the limit used up, twice.
        assert!(p.client.write(id, zeros(300)));
        let frames = sends(&mut p.client, &p.server, p.now);
        assert_eq!(frames, [(ty, told(limit))]);
        assert!(p.client.write(id, zeros(300)));
        assert_eq!(sends(&mut p.client, &p.server, p.now), []);
        // A new limit, which 600 bytes stay below; and one that does not
        // hold them, after which nothing is told.
        assert_eq!(p.server.read(id, |_| {}), Some(limit as usize));
        p.run(|_, _| {});
        assert_eq!(p.server.read(id, |_| {}), Some(600));
        p.run(|_, _| {});
        assert!(p.client.write(id, zeros(2000)));
        let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
        let frames = frames_for(&p.server, &buf[..n]);
        assert_eq!(count(&frames, 0x0e) + count(&frames, 0x0a), 1, "{frames:?}");
        assert_eq!(frames.last(), Some(&(ty, told(2 * limit + 600))));
    }
}

/// Most of the connection's window is taken by data nobody reads yet, the
/// peer uses up the rest, and less than an eighth of the window was read: the
/// batch that would wait for more never grows, so that much is given at once.
#[test]
fn the_last_of_the_window_comes_back_though_the_rest_is_held() {
    for unread_last in [false, true] {
        let mut p = narrow(1 << 20);
        let held = p.client.open(Dir::Uni).unwrap();
        let read = p.client.open(Dir::Uni).unwrap();
        // 900 bytes held and 100 read, in either order.
        let parts = [(held, 900), (read, 100)];
        for (id, n) in [
            parts[usize::from(!unread_last)],
            parts[usize::from(unread_last)],
        ] {
            assert!(p.client.write(id, zeros(n)));
            to_server(&mut p);
            p.server.read(read, |_| {});
        }
        assert!(p.client.write(read, zeros(400)) && p.client.finish(read));
        let mut got = 0;
        p.run(|_, s| got += s.read(read, |_| {}).unwrap_or(0));
        assert_eq!(got, 400, "held last: {unread_last}");
    }
}

/// Said once, it keeps no idle connection awake.
#[test]
fn a_sender_held_by_a_limit_lets_the_connection_idle_out() {
    let mut p = narrow(1 << 20);
    let id = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(id, zeros(5000)));
    p.run(|_, _| {});
    let (start, sent) = (p.now, p.sent);
    while !p.client.is_closed() {
        p.now = p.client.next_timeout().unwrap();
        p.client.on_timeout(p.now);
        p.run(|_, _| {});
    }
    assert!(p.now - start <= Duration::from_secs(31));
    assert_eq!(p.sent, sent);
}

/// RFC 9000, 4.6: a stream the peer's limit keeps from opening is told, once
/// for each limit, though the application asks again and again.
#[test]
fn a_limit_on_streams_that_holds_is_told_once() {
    let mut p = narrow(600);
    for _ in 0..2 {
        assert!(p.client.open(Dir::Uni).is_some());
    }
    assert_eq!(sends(&mut p.client, &p.server, p.now), []);
    for _ in 0..3 {
        assert_eq!(p.client.open(Dir::Uni), None);
    }
    let told = |n| (STREAMS_BLOCKED_UNI, fr(STREAMS_BLOCKED_UNI, &[n], b""));
    assert_eq!(sends(&mut p.client, &p.server, p.now), [told(2)]);
    assert_eq!(p.client.open(Dir::Uni), None);
    assert_eq!(sends(&mut p.client, &p.server, p.now), []);
    p.client.uni.on_max_streams(3);
    assert!(p.client.open(Dir::Uni).is_some());
    assert_eq!(sends(&mut p.client, &p.server, p.now), []);
    assert_eq!(p.client.open(Dir::Uni), None);
    assert_eq!(sends(&mut p.client, &p.server, p.now), [told(3)]);
}

/// RFC 9000, 13.3: lost, it goes again only while the limit still holds.
#[test]
fn a_lost_word_of_a_limit_goes_again_while_it_holds() {
    for raised in [false, true] {
        let mut p = narrow(600);
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, zeros(700)));
        for _ in 0..2 {
            p.client.open(Dir::Uni);
        }
        // Both lost, and found so by the probe timeout.
        let first = sends(&mut p.client, &p.server, p.now);
        let blocked =
            |f: &[(u64, Vec<u8>)]| (count(f, STREAM_DATA_BLOCKED), count(f, STREAMS_BLOCKED_UNI));
        assert_eq!(blocked(&first), (1, 1));
        if raised {
            let more = [fr(0x11, &[id.0, 650], b""), fr(0x13, &[5], b"")].concat();
            assert_eq!(takes(&mut p.client, p.now, Kind::Short, PN, &more), None);
        }
        let then = sends(&mut p.client, &p.server, p.now);
        assert_eq!(blocked(&then), (usize::from(raised), 0));
        p.now = p.client.next_timeout().unwrap();
        p.client.on_timeout(p.now);
        let then = sends(&mut p.client, &p.server, p.now);
        // In each of the two probes.
        assert_eq!(blocked(&then), (2, 2 * usize::from(!raised)), "{raised}");
    }
}

/// Early data the server refuses takes what was said of its limits along.
#[test]
fn limits_are_told_anew_after_refused_early_data() {
    let (sc, cc) = early_configs(false);
    let (mut p, _) = early_pair(sc, cc, b"early");
    while p.client.open(Dir::Uni).is_some() {}
    p.run(|_, _| {});
    assert!(p.client.is_established() && !p.client.accepted_0rtt());
    assert_eq!(sends(&mut p.client, &p.server, p.now), []);
    while p.client.open(Dir::Uni).is_some() {}
    let told = fr(STREAMS_BLOCKED_UNI, &[100], b"");
    assert_eq!(
        sends(&mut p.client, &p.server, p.now),
        [(STREAMS_BLOCKED_UNI, told)]
    );
}
