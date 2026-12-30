//! What a default engine must not get wrong around the handshake, the
//! idle timer, the closing state and connection IDs.

use super::*;
use crate::native::tls::tests::post_quantum_configs;

const MS: Duration = Duration::from_millis(1);

/// An established pair.
fn up() -> Pair {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    assert!(p.client.is_established() && p.server.is_established());
    p
}

/// Whether a datagram starts with an Initial packet.
fn has_initial(datagram: &[u8]) -> bool {
    packet::parse(datagram, 8).is_ok_and(|h| h.kind == Kind::Initial)
}

/// Configurations that take and send early data.
fn with_early_data(
    (sc, cc): (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>),
) -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let (mut sc, mut cc) = ((*sc).clone(), (*cc).clone());
    sc.max_early_data_size = u32::MAX;
    cc.enable_early_data = true;
    (Arc::new(sc), Arc::new(cc))
}

/// A client of X25519MLKEM768 configurations (what giong-quic builds by
/// default) that resumes with early data, with `len` bytes of it queued
/// before anything is sent, and a server connection no datagram reached.
fn post_quantum_early(len: usize) -> (Pair, StreamId) {
    let (sc, cc) = with_early_data(post_quantum_configs());
    let mut p = pair_with(Config::default(), sc.clone(), cc.clone());
    p.run(|_, _| {});
    assert!(p.client.is_established() && !p.client.has_0rtt());

    let now = p.now;
    let config = Config::default();
    let name = "localhost".try_into().unwrap();
    let mut client = Connection::connect(cc, config.clone(), name, cid(1), cid(7), now).unwrap();
    assert!(client.has_0rtt(), "resuming with early data");
    let id = client.open(Dir::Bi).unwrap();
    client.write(id, Bytes::from(vec![7; len]));
    client.finish(id);
    let server = Connection::accept(sc, config, cid(2), cid(7), cid(1), now).unwrap();
    let p = Pair {
        client,
        server,
        now,
        sent: [0, 0],
        largest: 0,
    };
    (p, id)
}

/// The thirty seconds a handshake has are over with it: from then on the
/// idle timeout counts, from the packet that completed it.
#[test]
fn a_completed_handshake_has_the_idle_timeout() {
    let idle = Duration::from_secs(300);
    let mut p = pair(Config {
        idle_timeout: idle,
        ..Config::default()
    });
    assert!(p.server.next_timeout().unwrap() <= p.now + HANDSHAKE_TIMEOUT);
    let mut buf = vec![0; 65536];
    while !p.server.is_established() {
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            p.client.handle(p.now, &mut buf[..n]);
        }
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
    }
    assert_eq!(p.server.idle_deadline, Some(p.now + idle));
}

/// A client that has to give way is told so and gone, its place with it: no
/// draining for one the server never had.
#[test]
fn a_client_that_gives_way_is_told_and_gone_at_once() {
    let mut p = pair(Config::default());
    p.server.give_up(p.now);
    let mut buf = vec![0; 65536];
    let n = p.server.poll_transmit(p.now, &mut buf).expect("a close");
    p.client.handle(p.now, &mut buf[..n]);
    assert!(events(&mut p.client).iter().any(
        |e| matches!(e, Event::Closed(Closed::Peer { code, .. }) if *code == code::CONNECTION_REFUSED)
    ));
    p.server.on_timeout(p.now);
    assert!(p.server.is_closed());
}

/// The same at an address it has not proven, with little left of what may go
/// there, though the timers are served first: what is kept for
/// PATH_CHALLENGEs is the close's too.
#[test]
fn a_client_on_the_move_that_gives_way_is_told() {
    for left in [SMALLEST_ROOM as u64, 150, 213] {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let mut buf = vec![0; 65536];
        let there = "192.0.2.8:4433".parse().unwrap();
        p.server.remote = Some("192.0.2.7:4433".parse().unwrap());
        let id = p.client.open(Dir::Uni).unwrap();
        p.client.write(id, Bytes::from_static(b"x"));
        let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
        p.server.handle_from(p.now, there, &mut buf[..n], None);
        assert_eq!(p.server.remote, Some(there));
        (p.server.bytes_in, p.server.bytes_out) = (1000, 3000 - left);
        p.server.give_up(p.now);
        p.server.on_timeout(p.now);
        assert!(!p.server.is_closed(), "{left} bytes left");
        let n = p.server.poll_transmit(p.now, &mut buf).expect("a close");
        assert!(n as u64 <= left);
        p.client.handle(p.now, &mut buf[..n]);
        assert!(p.client.has_ended());
    }
}

/// A client that gets the server's Handshake packets and not the Initial in
/// front of them says so at once, not after the first probe timeout (RFC
/// 9002, 6.2.3). Where nothing is lost nothing goes twice.
#[test]
fn a_lost_server_initial_is_asked_for_at_once() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    for c in [&p.client, &p.server] {
        assert_eq!(c.speedups, HANDSHAKE_SPEEDUPS);
    }
    let mut p = pair(Config::default());
    let mut buf = vec![0; 65536];
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    let h = packet::parse(&buf[..n], 8).unwrap();
    assert_eq!(h.kind, Kind::Initial);
    let mut behind = buf[h.len..n].to_vec();
    assert!(!behind.is_empty(), "a Handshake packet behind it");
    assert!(p.client.poll_transmit(p.now, &mut buf).is_none());
    p.client.handle(p.now, &mut behind.clone());
    let n = p.client.poll_transmit(p.now, &mut buf).expect("a probe");
    assert!(has_initial(&buf[..n]));
    // Twice at most, however often the packet comes.
    let mut more = 0;
    for _ in 0..10 {
        p.client.handle(p.now, &mut behind);
        while p.client.poll_transmit(p.now, &mut buf).is_some() {
            more += 1;
        }
    }
    assert_eq!(more, usize::from(HANDSHAKE_SPEEDUPS) - 1);
}

/// A client keeps its handshake for the tickets it may still get, but not
/// what it sent in it, nor the room for its events.
#[test]
fn a_client_keeps_nothing_it_sent_in_its_handshake() {
    let mut p = pair(Config::default());
    let (sent, _) = p.client.hs.room();
    assert!(sent[0] > 0, "the ClientHello is on its way");
    p.run(|_, _| {});
    assert!(p.client.is_established() && p.client.confirmed);
    assert!(!p.client.hs.settled());
    assert_eq!(p.client.hs.room(), ([0; 3], 0));
    assert!(p.server.hs.settled());
    for c in [&p.client, &p.server] {
        for i in 0..2 {
            assert_eq!(c.spaces[i].largest_received(), None, "{:?}", c.side);
        }
    }
}

impl Pair {
    /// Moves datagrams both ways, each `delay` under way, those `pass`
    /// lets through (from the client: 0, from the server: 1), until `done`
    /// says so: how long that took, `None` once `limit` is over.
    pub(super) fn run_with_delay(
        &mut self,
        delay: Duration,
        limit: Duration,
        mut pass: impl FnMut(Instant, usize, &[u8]) -> bool,
        mut done: impl FnMut(&mut Connection, &mut Connection) -> bool,
    ) -> Option<Duration> {
        let start = self.now;
        let mut wire: VecDeque<(Instant, usize, Vec<u8>)> = VecDeque::new();
        let mut buf = vec![0; 65536];
        loop {
            for dir in 0..2 {
                let from = [&mut self.client, &mut self.server].into_iter().nth(dir);
                let from = from.unwrap();
                while let Some(n) = from.poll_transmit(self.now, &mut buf) {
                    self.sent[dir] += 1;
                    if pass(self.now, dir, &buf[..n]) {
                        wire.push_back((self.now + delay, dir, buf[..n].to_vec()));
                    }
                }
            }
            if done(&mut self.client, &mut self.server) {
                return Some(self.now - start);
            }
            let next = [self.client.next_timeout(), self.server.next_timeout()]
                .into_iter()
                .flatten()
                .chain(wire.front().map(|w| w.0))
                .min()?;
            if next > start + limit {
                self.now = start + limit;
                return None;
            }
            self.now = self.now.max(next);
            while wire.front().is_some_and(|w| w.0 <= self.now) {
                let (_, dir, mut d) = wire.pop_front().unwrap();
                let to = [&mut self.server, &mut self.client].into_iter().nth(dir);
                to.unwrap().handle(self.now, &mut d);
            }
            for c in [&mut self.client, &mut self.server] {
                if c.next_timeout().is_some_and(|t| t <= self.now) {
                    c.on_timeout(self.now);
                }
            }
        }
    }
}

/// Every client datagram with an Initial in it is 1,200 bytes or more (RFC
/// 9000, 14.1), also where the Initial leaves a few bytes that no 0-RTT
/// packet fits in.
#[test]
fn a_long_client_hello_with_early_data_behind_it_fills_its_datagrams() {
    let (mut p, _) = post_quantum_early(5);
    let mut buf = vec![0; 65536];
    let mut sizes = Vec::new();
    while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
        if has_initial(&buf[..n]) {
            sizes.push(n);
        }
    }
    assert!(sizes.iter().all(|&n| n >= MIN_INITIAL), "{sizes:?}");
}

/// The same from a server: a ServerHello with X25519MLKEM768 fills an
/// Initial, and an ack-eliciting one goes in 1,200 bytes or more.
#[test]
fn a_long_server_hello_fills_its_datagrams() {
    let (sc, cc) = post_quantum_configs();
    let (mut p, flight) = unstarted(sc, cc);
    for mut d in flight {
        p.server.handle(p.now, &mut d);
    }
    let mut buf = vec![0; 65536];
    let mut sizes = Vec::new();
    while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
        if has_initial(&buf[..n]) {
            sizes.push(n);
        }
    }
    assert!(sizes.iter().all(|&n| n >= MIN_INITIAL), "{sizes:?}");
}

/// Early data of `len` bytes to a server that drops datagrams with an
/// Initial shorter than 1,200 bytes (RFC 9000, 14.1): the one that makes
/// the connection, or `every` one. A round trip of 100 ms; how long until
/// the server has read it all, and how much it read.
fn early_data_past_the_size_check(len: usize, every: bool) -> (Option<Duration>, usize) {
    let (mut p, id) = post_quantum_early(len);
    let (mut made, mut got) = (false, 0);
    let t = p.run_with_delay(
        50 * MS,
        Duration::from_secs(60),
        |_, dir, d| {
            let short = dir == 0 && has_initial(d) && d.len() < MIN_INITIAL;
            let pass = !(short && (every || !made));
            made |= dir == 0 && pass;
            pass
        },
        |c, s| {
            got += s.read(id, |_| {}).unwrap_or(0);
            got == len || c.has_ended()
        },
    );
    (t, got)
}

/// Early data is what it is for: with the server after half a round trip.
#[test]
fn post_quantum_early_data_takes_half_a_round_trip() {
    let r = early_data_past_the_size_check(5, false);
    assert_eq!(r, (Some(50 * MS), 5));
}

/// More early data than one flight takes, to a server that checks each
/// datagram with an Initial: the handshake must still complete.
#[test]
fn a_long_early_request_does_not_keep_the_handshake_from_completing() {
    let r = early_data_past_the_size_check(65_536, true);
    assert_eq!(r.1, 65_536, "after {:?}", r.0);
}

/// The first ack-eliciting packet after a silence starts the idle timer
/// again (RFC 9000, 10.1), so that a connection is not closed while the
/// answer to it is under way.
#[test]
fn a_request_sent_just_before_the_idle_timeout_gets_its_answer() {
    let mut p = up();
    let id = p.client.open(Dir::Bi).unwrap();
    // A request and its answer, a round trip of 100 ms.
    let ask = |p: &mut Pair| {
        p.client.write(id, Bytes::from_static(b"request"));
        let mut got = 0;
        p.run_with_delay(
            50 * MS,
            Duration::from_secs(5),
            |_, _, _| true,
            |c, s| {
                if s.read(id, |_| {}).unwrap_or(0) > 0 {
                    s.write(id, Bytes::from_static(b"answer"));
                }
                got += c.read(id, |_| {}).unwrap_or(0);
                got == 6 || c.has_ended()
            },
        );
        got == 6
    };
    for _ in 0..3 {
        assert!(ask(&mut p));
        // The last ACKs arrive.
        p.run_with_delay(
            50 * MS,
            Duration::from_secs(1),
            |_, _, _| true,
            |_, _| false,
        );
    }
    let (c, s) = (p.client.next_timeout(), p.server.next_timeout());
    let (c, s) = (c.unwrap() - p.now, s.unwrap() - p.now);
    assert!(c > Duration::from_secs(25) && c < s, "{c:?}, {s:?}");
    // Silence until 50 ms before the client would give up.
    p.now += c - 50 * MS;
    assert!(ask(&mut p), "{:?}", events(&mut p.client));
}

/// An idle timeout of 0 is none (RFC 9000, 18.2), as the quinn-proto
/// engine takes it.
#[test]
fn an_idle_timeout_of_zero_is_none() {
    let config = Config {
        idle_timeout: Duration::ZERO,
        ..Config::default()
    };
    let mut p = pair(config);
    p.run(|_, _| {});
    p.now += Duration::from_secs(3600);
    for c in [&mut p.client, &mut p.server] {
        c.on_timeout(p.now);
        assert!(!events(c).contains(&Event::Closed(Closed::Idle)));
    }
}

/// Without an idle timeout nothing ends a connection whose peer is gone
/// without a word. What a day of keep-alives sends there, and keeps, is
/// that of the probe timeout, each twice as late as the one before.
#[test]
fn keep_alives_to_a_peer_that_is_gone_become_few() {
    let config = Config {
        idle_timeout: Duration::ZERO,
        keep_alive: Some(Duration::from_secs(10)),
        ..Config::default()
    };
    let mut p = pair(config);
    p.run(|_, _| {});
    let mut buf = vec![0; 2048];
    let (start, mut sent) = (p.now, 0);
    while p.now - start < Duration::from_secs(24 * 3600) {
        while p.server.poll_transmit(p.now, &mut buf).is_some() {
            sent += 1;
        }
        p.now = p.now.max(p.server.next_timeout().expect("a deadline"));
        p.server.on_timeout(p.now);
    }
    assert!(p.server.is_established());
    let kept = p.server.spaces[2].sent().count();
    assert!(
        sent > 10 && sent < 200 && kept < 200,
        "{sent} sent, {kept} kept"
    );
    // It is back: with the next probe all goes on as before.
    p.run(|_, _| {});
    while p.server.poll_transmit(p.now, &mut buf).is_none() {
        p.now = p.server.next_timeout().expect("a deadline");
        p.server.on_timeout(p.now);
    }
}

/// A packet of `kind` no connection wrote, with the keys an Initial's
/// Destination Connection ID `odcid` gives everyone who saw it.
pub(super) fn made_initial(
    side: rustls::Side,
    odcid: &[u8],
    (dcid, scid): (&[u8], &[u8]),
    token: &[u8],
    pn: u64,
    payload: &[u8],
) -> Vec<u8> {
    let keys = initial_keys(odcid, side);
    let at = packet::long_header_len(Kind::Initial, dcid.len(), scid.len(), token.len(), 4);
    let mut out = vec![0; at + payload.len() + 16];
    out[at..at + payload.len()].copy_from_slice(payload);
    let (_, pn_offset) = packet::write_long(
        &mut out,
        Kind::Initial,
        packet::V1,
        dcid,
        scid,
        token,
        pn,
        4,
        payload.len(),
        16,
    )
    .unwrap();
    packet::seal(&mut out, pn_offset, pn, keys::pair(&keys.local)).unwrap();
    out
}

/// A server that closes on a client whose address it does not know still
/// sends at most three times what came from there (RFC 9000, 8.1), its
/// CONNECTION_CLOSE for every datagram included. Nothing here needs an
/// answer to be seen: a forged source address does.
#[test]
fn a_closing_server_sends_at_most_three_times_what_it_received() {
    use crate::native::endpoint::{Endpoint, EndpointConfig, Received};

    let (sc, cc) = configs();
    let now = Instant::now();
    let config = Config::default();
    let name = "localhost".try_into().unwrap();
    let mut client = Connection::connect(cc, config.clone(), name, cid(1), cid(7), now).unwrap();
    let mut server = Endpoint::new(EndpointConfig::new(config, Some(sc.into()), 1));
    let mut buf = vec![0; 65536];
    let (mut into, mut out, mut closes) = (0, 0, 0);
    // A ClientHello, an Initial with a frame it may not hold
    // (HANDSHAKE_DONE), and then the shortest datagrams that reach the
    // connection: an Initial header and noise, 33 bytes.
    let n = client.poll_transmit(now, &mut buf).unwrap();
    let hello = buf[..n].to_vec();
    let ids = (&cid(7)[..], &cid(1)[..]);
    let bad = made_initial(rustls::Side::Client, &cid(7), ids, b"", 9, &[0x1e; 1162]);
    let mut noise = vec![0xc0, 0, 0, 0, 1, 8];
    noise.extend_from_slice(&cid(7));
    noise.extend_from_slice(&[0, 0, 16]);
    noise.extend_from_slice(&[0; 16]);
    let all = [hello, bad].into_iter().chain(vec![noise; 1000]);
    for mut d in all {
        into += d.len();
        let r = server.handle(now, at(CLIENT_AT), &mut d, None, &mut buf);
        assert!(matches!(r, Received::New(0) | Received::Conn(0)), "{r:?}");
        while let Some(t) = server.poll_transmit(0, now, &mut buf) {
            out += t.len;
            closes += 1;
        }
    }
    assert!(server.conn(0).has_ended() && !server.conn(0).validated);
    assert!(
        out <= 3 * into,
        "{out} bytes in {closes} datagrams for {into} received"
    );
}

/// Two ends that close at the same time hear each other and fall silent
/// (RFC 9000, 10.2.2).
#[test]
fn two_ends_that_close_at_once_fall_silent() {
    let mut p = up();
    // A round trip of 50 us, as on one machine.
    let id = p.client.open(Dir::Bi).unwrap();
    for _ in 0..20 {
        p.client.write(id, Bytes::from_static(b"x"));
        p.run_with_delay(
            25 * MS / 1000,
            Duration::from_secs(5),
            |_, _, _| true,
            |_, s| s.read(id, |_| {}).unwrap_or(0) > 0,
        )
        .unwrap();
    }
    p.sent = [0, 0];
    p.client.close(p.now, 1, "");
    p.server.close(p.now, 2, "");
    let t = p.run_with_delay(
        25 * MS / 1000,
        Duration::from_secs(10),
        |_, _, _| true,
        |c, s| c.is_closed() && s.is_closed(),
    );
    let n = p.sent[0] + p.sent[1];
    assert!(t.is_some() && n <= 20, "{n} datagrams, {t:?}");
}

/// The same again and again, for a client that names a new address each
/// time and acknowledges what it guesses went there.
#[test]
fn forged_addresses_do_not_draw_a_probe_each() {
    let mut p = addressed_pair();
    let mut buf = vec![0; 65536];
    let (mut into, mut out) = (0, 0);
    for i in 0..1000u32 {
        let elsewhere = SocketAddr::from(((0xc633_6400 + i).to_be_bytes(), 9));
        p.client.probes[2] = 1;
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        into += t.len;
        p.server
            .handle_from(p.now, elsewhere, &mut buf[..t.len], t.ecn);
        while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
            if t.to != Some(at(CLIENT_AT)) {
                // A close goes where the path led before.
                assert!(t.to == Some(elsewhere) || p.server.is_closing());
                out += t.len;
            }
        }
        for pn in 0..p.server.spaces[2].next_pn() {
            if !p.client.spaces[2].is_duplicate(pn) {
                let ack = p.client.config.ack;
                p.client.spaces[2].on_received(p.now, pn, true, &ack);
            }
        }
        p.now += MS;
        if p.server.has_ended() {
            // It guessed a number that was left out.
            break;
        }
    }
    assert!(out <= 3 * into, "{out} bytes for {into} received");
}

/// Acknowledgements of packets that never arrived (RFC 9000, 21.4) are
/// found out: the sender skips a number now and then.
#[test]
fn a_client_that_acknowledges_what_it_never_received_is_caught() {
    let mut p = up();
    let id = p.server.open(Dir::Uni).unwrap();
    p.server.write(id, Bytes::from(vec![0; 64 << 20]));
    let mut buf = vec![0; 65536];
    let (mut sent, mut most) = (0, 0);
    for pn in (1 << 20..).take(20_000) {
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            // Lost, each of them: the client has none.
            sent += n;
        }
        most = most.max(p.server.stats().congestion_window);
        p.now += MS;
        // "I have them all": it guesses how many were sent.
        let last = p.server.spaces[2].next_pn() - 1;
        let mut payload = vec![0x02];
        for v in [last, 0, 0, last] {
            let mut b = [0; 8];
            let n = crate::native::varint::encode(v, &mut b).unwrap();
            payload.extend_from_slice(&b[..n]);
        }
        // And credit: MAX_DATA and MAX_STREAM_DATA.
        let credit = (1u64 << 40 | 3 << 62).to_be_bytes();
        payload.push(0x10);
        payload.extend_from_slice(&credit);
        payload.extend_from_slice(&[0x11, id.0 as u8]);
        payload.extend_from_slice(&credit);
        let r = p
            .server
            .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &payload);
        if let Err(e) = r {
            p.server.fail(p.now, e);
        }
        if p.server.has_ended() || p.server.streams[&id].send.as_ref().unwrap().buf.unacked() == 0 {
            break;
        }
    }
    assert!(
        closed_with(&mut p.server, code::PROTOCOL_VIOLATION),
        "{sent} bytes sent and none received, window {most}"
    );
}

/// A client holds on to the server's old key until the server used the new
/// one (RFC 9001, 6.1), however long that takes: one that only downloads,
/// and sends ACKs alone, would else never be heard again.
#[test]
fn a_path_that_stalls_at_a_key_update_does_not_end_the_download() {
    let mut p = up();
    let id = p.server.open(Dir::Uni).unwrap();
    let mut got = 0;
    // A round trip of 20 ms.
    for _ in 0..5 {
        p.server.write(id, Bytes::from(vec![0; 1_000]));
        p.run_with_delay(
            10 * MS,
            Duration::from_secs(1),
            |_, _, _| true,
            |c, _| {
                got += c.read(id, |_| {}).unwrap_or(0);
                false
            },
        );
    }
    assert_eq!(got, 5_000);
    // The client updates its keys, and for the next 500 ms nothing it
    // sends arrives.
    assert!(p.client.initiate_key_update());
    p.server.write(id, Bytes::from(vec![0; 45_000]));
    p.server.finish(id);
    let stalled = p.now + 500 * MS;
    let t = p.run_with_delay(
        10 * MS,
        Duration::from_secs(60),
        |now, dir, _| dir == 1 || now >= stalled,
        |c, _| {
            got += c.read(id, |_| {}).unwrap_or(0);
            got == 50_000 || c.has_ended()
        },
    );
    let (failed, end) = (p.client.auth_failures, events(&mut p.client).pop());
    assert_eq!(
        got, 50_000,
        "{failed} packets not read, {end:?} after {t:?}"
    );
}

/// A stream opened in 0-RTT gets the server's new limit once the handshake
/// tells it (RFC 9000, 7.4.1): a server that sends MAX_STREAM_DATA only
/// after some of its window was read would else never raise the old one.
#[test]
fn a_stream_opened_early_gets_the_limit_of_the_handshake() {
    let (sc, cc) = with_early_data(configs());
    // The ticket remembers a window of 4 KiB: less than may be on its way,
    // so the stream waits for the new one.
    let small = Config {
        stream_window: 1 << 12,
        ..Config::default()
    };
    let mut p = pair_with(small, sc.clone(), cc.clone());
    p.run(|_, _| {});
    let (now, config) = (p.now, Config::default());
    assert!(config.stream_window >= 1 << 20);
    let name = "localhost".try_into().unwrap();
    p.client = Connection::connect(cc, config.clone(), name, cid(1), cid(7), now).unwrap();
    p.server = Connection::accept(sc, config, cid(2), cid(7), cid(1), now).unwrap();
    let old = p.client.remembered.as_ref().unwrap();
    assert_eq!(old.initial_max_stream_data_bidi_remote, 1 << 12);
    let id = p.client.open(Dir::Bi).unwrap();
    p.client.write(id, Bytes::from(vec![0; 200_000]));
    p.client.finish(id);
    let mut got = 0;
    let t = p.run_with_delay(
        10 * MS,
        Duration::from_secs(60),
        |_, _, _| true,
        |c, s| {
            got += s.read(id, |_| {}).unwrap_or(0);
            got == 200_000 || c.has_ended()
        },
    );
    assert!(p.client.accepted_0rtt());
    assert_eq!(got, 200_000, "after {t:?}: {:?}", events(&mut p.client));
}

/// A connection ID the peer issued again, or late, below the one we moved
/// to is retired, not kept (RFC 9000, 5.1.2 and 19.15): kept, it would
/// count against the limit once the peer issues the replacement.
#[test]
fn an_id_below_the_one_in_use_is_retired_when_it_comes_again() {
    let mut p = up();
    let (now, c) = (p.now, &mut p.client);
    let ids: Vec<[u8; 8]> = (0..6).map(|b| [40 + b; 8]).collect();
    let frame = |seq: usize| new_cid_frame(seq as u64, 0, &ids[seq], &[9; 16]);
    for seq in 1..4 {
        c.handle_frame(now, SpaceId::Data, frame(seq)).unwrap();
    }
    // To the IDs 1 and 2, on moving twice: 0 and 1 are retired.
    assert!(c.switch_remote_cid(None) && c.switch_remote_cid(None));
    assert_eq!(c.retires_due, [0, 1]);
    // The peer's frame for 1 again (its ACK was lost), then the two IDs
    // that replace 0 and 1: four active ones by the peer's count.
    for seq in [1, 4, 5] {
        let r = c.handle_frame(now, SpaceId::Data, frame(seq));
        assert!(r.is_ok(), "ID {seq}: {r:?}");
    }
    // Asked for back once, however often the frame comes.
    assert_eq!(c.retires_due, [0, 1]);
    let seqs: Vec<_> = c.remote_cids.iter().map(|x| x.0).collect();
    assert_eq!(seqs, [2, 3, 4, 5]);
    // The ones below 2 wanted back, late: the one in use stays.
    let used = c.remote_cid;
    let late = new_cid_frame(5, 2, &ids[5], &[9; 16]);
    c.handle_frame(now, SpaceId::Data, late).unwrap();
    assert_eq!((c.remote_cid, c.remote_seq), (used, 2));
}

/// Ranges an acknowledged ACK told the peer are not repeated for good
/// (RFC 9000, 13.2.4).
#[test]
fn acks_do_not_carry_old_gaps_once_the_peer_has_seen_them() {
    let mut p = up();
    let (up_id, down) = (
        p.client.open(Dir::Uni).unwrap(),
        p.server.open(Dir::Uni).unwrap(),
    );
    let rounds = |p: &mut Pair, n: usize, lossy: bool| {
        for _ in 0..n {
            p.client.write(up_id, Bytes::from_static(b"x"));
            p.server.write(down, Bytes::from(vec![0; 5_000]));
            let mut k = 0;
            p.run_with_delay(
                10 * MS,
                200 * MS,
                |_, dir, _| {
                    k += usize::from(dir == 1);
                    !(lossy && dir == 1 && k == 2)
                },
                |c, s| {
                    c.read(down, |_| {});
                    s.read(up_id, |_| {});
                    false
                },
            );
        }
        p.client.spaces[2].ack_frame(p.now).0.count()
    };
    let after_loss = rounds(&mut p, 100, true);
    let later = rounds(&mut p, 100, false);
    assert!(
        after_loss < 10 && later < 10,
        "{after_loss} ranges after the loss, {later} later"
    );
}

/// The connection ID in preferred_address is the server's sequence number 1
/// (RFC 9000, 5.1.1): asked for back, it is retired like any other.
#[test]
fn the_id_of_the_preferred_address_is_retired_on_request() {
    let mut p = up();
    let c = &mut p.client;
    let params = TransportParams {
        initial_scid: Some(c.remote_cid),
        original_dcid: Some(c.original_dcid),
        stateless_reset_token: Some([1; 16]),
        preferred_address: Some(crate::native::params::PreferredAddress {
            v4: Some("192.0.2.1:444".parse().unwrap()),
            v6: None,
            cid: cid(41),
            reset_token: [2; 16],
        }),
        ..TransportParams::default()
    };
    c.apply_peer_params(params).unwrap();
    c.handle_frame(
        p.now,
        SpaceId::Data,
        new_cid_frame(2, 2, &[42; 8], &[3; 16]),
    )
    .unwrap();
    assert_eq!(c.retires_due, [0, 1]);
}

/// A server drops an Initial that comes in less than 1,200 bytes (RFC
/// 9000, 14.1), also after the first.
#[test]
fn a_server_drops_a_short_datagram_with_an_initial() {
    let mut p = pair(Config::default());
    let before = p.server.opened;
    let ids = (&cid(7)[..], &cid(1)[..]);
    let mut d = made_initial(rustls::Side::Client, &cid(7), ids, b"", 9, &[1; 8]);
    p.server.handle(p.now, &mut d);
    assert_eq!(p.server.opened, before, "an Initial in {} bytes", d.len());
}

/// A client drops an Initial from the server with a token in it, or fails
/// the connection (RFC 9000, 17.2.2).
#[test]
fn a_client_takes_no_initial_with_a_token() {
    let mut p = pair(Config::default());
    let ids = (&cid(1)[..], &cid(2)[..]);
    let mut d = made_initial(rustls::Side::Server, &cid(7), ids, b"token", 0, &[1; 1200]);
    p.client.handle(p.now, &mut d);
    assert!(p.client.opened == 0 || p.client.has_ended());
}

/// A server drops an Initial of its client's that names another Source
/// Connection ID than the first (RFC 9000, 7.2).
#[test]
fn a_server_takes_no_initial_from_a_second_source_id() {
    let mut p = pair(Config::default());
    let before = p.server.opened;
    let ids = (&cid(7)[..], &cid(66)[..]);
    let mut d = made_initial(rustls::Side::Client, &cid(7), ids, b"", 9, &[1; 1200]);
    p.server.handle(p.now, &mut d);
    assert_eq!(p.server.opened, before);
}

/// A server with the client's parameters and its own 1-RTT keys may send
/// before the client's Finished comes (0.5-RTT): HTTP/3 opens its control
/// stream before it takes a request.
#[test]
fn a_server_opens_streams_as_soon_as_it_has_its_keys() {
    let (sc, cc) = early_configs(true);
    let (mut p, _) = early_pair(sc, cc, b"early");
    assert!(p.server.has_0rtt() && !p.server.is_established());
    assert!(p.server.peer_params.is_some() && p.server.keys[2].is_some());
    assert!(p.server.open(Dir::Uni).is_some(), "not before the Finished");
}

/// A reason that does not fit is cut short, not dropped whole.
#[test]
fn a_long_close_reason_is_cut_to_what_fits() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    events(&mut p.server);
    let now = p.now;
    p.client.close(now, 7, "why ".repeat(500));
    let mut buf = vec![0; 65536];
    let n = p.client.poll_transmit(now, &mut buf).unwrap();
    p.server.handle(now, &mut buf[..n]);
    let reason = events(&mut p.server)
        .into_iter()
        .find_map(|e| match e {
            Event::Closed(Closed::Peer { reason, .. }) => Some(reason),
            _ => None,
        })
        .unwrap();
    assert!(!reason.is_empty(), "the peer was told no reason");
}

/// Resumed connections whose request goes in early data and whose answer
/// fills the first window, over a path that loses one datagram in five,
/// brings one in eight late and one in twenty twice: every one of them ends,
/// before the handshake or the idle timeout gives it up. Lost handshake data
/// that waited for room in the window, with no probe timeout of its own and
/// none of another space bringing it along, held some of them up for good.
#[test]
fn resumed_requests_get_through_a_bad_path() {
    const ANSWER: usize = 20_000;
    let (sc, cc) = with_early_data(configs());
    for seed in 0..300u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut random = |below: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) % below
        };
        // The ticket.
        pair_with(Config::default(), sc.clone(), cc.clone()).run(|_, _| {});
        let mut p = pair_with(Config::default(), sc.clone(), cc.clone());
        assert!(p.client.has_0rtt());
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from_static(b"request"));
        p.client.finish(id);
        let start = p.now;
        // What is under way, by when it arrives.
        let mut wire = std::collections::BTreeMap::new();
        let (mut sent, mut got) = (0, 0);
        let mut buf = vec![0; 2048];
        while got < ANSWER {
            if p.server.accept_stream().is_some() {
                p.server.write(id, Bytes::from(vec![7; ANSWER]));
                p.server.finish(id);
            }
            p.server.read(id, |_| {});
            got += p.client.read(id, |_| {}).unwrap_or(0);
            for (to_client, from) in [(false, &mut p.client), (true, &mut p.server)] {
                while let Some(n) = from.poll_transmit(p.now, &mut buf) {
                    let copies = match random(100) {
                        0..20 => 0,
                        20..25 => 2,
                        _ => 1,
                    };
                    for _ in 0..copies {
                        let late = if random(8) == 0 { random(100) } else { 0 };
                        let at = p.now + MS * (25 + late as u32);
                        sent += 1;
                        wire.insert((at, sent), (to_client, buf[..n].to_vec()));
                    }
                }
            }
            let ends = [&p.client, &p.server];
            assert!(
                !ends.iter().any(|c| c.has_ended()),
                "seed {seed}: given up after {:?}, {got} bytes in",
                p.now - start
            );
            let timers = ends.into_iter().filter_map(|c| c.next_timeout());
            let next = timers.chain(wire.keys().next().map(|k| k.0)).min();
            p.now = p.now.max(next.expect("a timer or a datagram"));
            while wire.keys().next().is_some_and(|k| k.0 <= p.now) {
                let (_, (to_client, mut d)) = wire.pop_first().unwrap();
                let to = if to_client {
                    &mut p.client
                } else {
                    &mut p.server
                };
                to.handle(p.now, &mut d);
            }
            for c in [&mut p.client, &mut p.server] {
                if c.next_timeout().is_some_and(|t| t <= p.now) {
                    c.on_timeout(p.now);
                }
            }
        }
    }
}
