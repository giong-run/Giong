//! Recovery, timers and migration on a path with a round trip, on virtual
//! time.

use std::cell::Cell;

use super::*;

const MS: Duration = Duration::from_millis(1);
/// The client after a change of network.
const ELSEWHERE: &str = "203.0.113.9:4433";

/// A datagram on its way: when it arrives, whom it came from (0 the
/// client), the client's address it left from or goes to, its bytes.
struct Flying {
    at: Instant,
    dir: usize,
    addr: SocketAddr,
    data: Vec<u8>,
    ecn: Option<EcnCodepoint>,
}

/// Everything `c` may send now, by length and destination.
fn drain(c: &mut Connection, now: Instant) -> Vec<Transmit> {
    let mut buf = vec![0; 65536];
    std::iter::from_fn(|| c.poll_transmit_to(now, &mut buf)).collect()
}

impl Pair {
    /// Moves datagrams that take `one_way` to arrive, each side's timers
    /// firing when due, as the driver has it. `client_at` is the client's
    /// address now: what goes to another one is gone. `lost(dir, len)`
    /// drops a datagram; `app` says when it is done. Returns false after
    /// `limit`; panics where a timer stays due however often it is served.
    pub(super) fn run_delayed(
        &mut self,
        one_way: Duration,
        limit: Duration,
        mut client_at: impl FnMut(Instant) -> SocketAddr,
        mut lost: impl FnMut(usize, usize) -> bool,
        mut app: impl FnMut(&mut Connection, &mut Connection, Instant) -> bool,
    ) -> bool {
        let start = self.now;
        let mut buf = vec![0; 65536];
        let mut flying: VecDeque<Flying> = VecDeque::new();
        let mut turns = (self.now, 0);
        loop {
            for dir in 0..2 {
                loop {
                    let from = if dir == 0 {
                        &mut self.client
                    } else {
                        &mut self.server
                    };
                    let Some(t) = from.poll_transmit_to(self.now, &mut buf) else {
                        break;
                    };
                    self.sent[dir] += 1;
                    if lost(dir, t.len) {
                        continue;
                    }
                    let addr = if dir == 0 {
                        client_at(self.now)
                    } else {
                        t.to.expect("an address")
                    };
                    flying.push_back(Flying {
                        at: self.now + one_way,
                        dir,
                        addr,
                        data: buf[..t.len].to_vec(),
                        ecn: t.ecn,
                    });
                }
            }
            if app(&mut self.client, &mut self.server, self.now) {
                return true;
            }
            let next = [
                flying.front().map(|f| f.at),
                self.client.next_timeout(),
                self.server.next_timeout(),
            ];
            let next = next.into_iter().flatten().min();
            let Some(next) = next.filter(|t| *t <= start + limit) else {
                self.now = start + limit;
                return false;
            };
            self.now = self.now.max(next);
            turns = if turns.0 == self.now {
                (self.now, turns.1 + 1)
            } else {
                (self.now, 0)
            };
            assert!(turns.1 < 10_000, "a timer stays due: the driver spins");
            while flying.front().is_some_and(|f| f.at <= self.now) {
                let mut f = flying.pop_front().expect("one is there");
                if f.dir == 0 {
                    self.server
                        .handle_from(self.now, f.addr, &mut f.data, f.ecn);
                } else if f.addr == client_at(self.now) {
                    self.client
                        .handle_from(self.now, at(SERVER_AT), &mut f.data, f.ecn);
                }
            }
            for c in [&mut self.client, &mut self.server] {
                if c.next_timeout().is_some_and(|t| t <= self.now) {
                    c.on_timeout(self.now);
                }
            }
        }
    }
}

/// The path carries 1,452-byte datagrams, then no more than 1,400.
fn upload_over_a_path_that_narrows(max_mtu: usize) -> (bool, usize, Pair) {
    let mut p = pair(Config {
        max_mtu,
        ..Config::default()
    });
    p.server.remote = Some(at(CLIENT_AT));
    p.client.remote = Some(at(SERVER_AT));
    let narrow = Cell::new(false);
    let mut id = None;
    let mut got = 0;
    let done = p.run_delayed(
        20 * MS,
        Duration::from_secs(120),
        |_| at(CLIENT_AT),
        |_, len| narrow.get() && len > 1400,
        |c, s, _| {
            if id.is_none() && c.confirmed && s.confirmed {
                let i = c.open(Dir::Bi).unwrap();
                c.write(i, Bytes::from(vec![7; 4 << 20]));
                c.finish(i);
                id = Some(i);
            }
            let Some(id) = id else {
                return false;
            };
            while s.accept_stream().is_some() {}
            s.read(id, |b| got += b.len());
            narrow.set(narrow.get() || got > 1 << 20);
            got == 4 << 20 || c.is_closed()
        },
    );
    (done, got, p)
}

#[test]
fn a_transfer_goes_on_when_the_path_mtu_shrinks() {
    // The same path with discovery off: nothing is ever too large.
    let (_, got, _) = upload_over_a_path_that_narrows(MIN_INITIAL);
    assert_eq!(got, 4 << 20);
    let (_, got, mut p) = upload_over_a_path_that_narrows(1452);
    let events = events(&mut p.client);
    let mtu = p.client.mtu.current();
    assert_eq!(got, 4 << 20, "stuck at an MTU of {mtu}: {events:?}");
}

/// The client of a download changes networks: the datagrams on their way
/// to the old address are lost, which is no news of the new path.
#[test]
fn what_the_old_path_lost_does_not_shrink_the_new_window() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"GET /big")));
    let mut asked = false;
    let start = p.now;
    let moved = |now: Instant| now - start > 600 * MS;
    let mut lowest = u64::MAX;
    let mut before = 0;
    let mut old_in_flight = 0;
    p.run_delayed(
        40 * MS,
        1200 * MS,
        |now| {
            if moved(now) {
                at(ELSEWHERE)
            } else {
                at(CLIENT_AT)
            }
        },
        |_, _| false,
        |c, s, _| {
            if !asked && s.accept_stream().is_some() {
                asked = true;
                s.write(id, Bytes::from(vec![7; 64 << 20]));
            }
            c.read(id, |_| {});
            if s.remote_addr() == Some(at(ELSEWHERE)) {
                if lowest == u64::MAX {
                    old_in_flight = s.in_flight;
                }
                lowest = lowest.min(s.cc.window());
            } else {
                before = s.cc.window();
            }
            false
        },
    );
    assert_eq!(p.server.remote_addr(), Some(at(ELSEWHERE)));
    assert!(
        lowest >= 12_000,
        "nothing sent on the new path was lost, and its window fell to {lowest} \
         (old path: window {before}, {old_in_flight} bytes in flight at the move)"
    );
}

/// The packets of the old path are acknowledged after the move: they say
/// nothing about the new path's capacity.
#[test]
fn what_the_old_path_delivered_does_not_grow_the_new_window() {
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 8 << 20])));
    // A window of 600 kB on the old path.
    p.server.cc = Controller::new(Congestion::Cubic, 60_000);
    p.server.app_limited = false;
    if let Controller::Cubic(c) = &mut p.server.cc {
        c.on_ack(p.now, p.now, 600_000, false, &p.server.rtt);
    }
    p.server.config = Rc::new(Config {
        pacing: false,
        ..Config::default()
    });
    let mut buf = vec![0; 65536];
    let mut acks = Vec::new();
    while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
        p.client
            .handle_from(p.now, at(SERVER_AT), &mut buf[..t.len], t.ecn);
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            acks.push(buf[..t.len].to_vec());
        }
    }
    assert!(p.server.in_flight > 500_000, "{}", p.server.in_flight);
    // They all arrived; the client's ACKs come from its new network.
    for mut a in acks {
        p.server.handle_from(p.now, at(ELSEWHERE), &mut a, None);
    }
    assert_eq!(p.server.remote_addr(), Some(at(ELSEWHERE)));
    let window = p.server.cc.window();
    assert!(
        window <= 20_000,
        "a window of {window} on a path never used"
    );
}

/// The next packet of a client that has nothing to say but a PING.
fn ping_from(p: &mut Pair, from: &str) {
    let mut buf = vec![0; 65536];
    p.client.probes[2] = 1;
    let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
    p.server
        .handle_from(p.now, at(from), &mut buf[..t.len], None);
    assert_eq!(p.server.remote_addr(), Some(at(from)));
}

/// A client whose packets come from two addresses in turn (a NAT with two
/// public ones, or someone who forwards copies): what went out on the
/// path before it was left still counts there once it is back in use, in
/// flight and lost.
#[test]
fn a_path_left_and_taken_up_again_keeps_its_window_and_what_is_in_it() {
    // Another network, and another port of the same host.
    for other in [ELSEWHERE, "198.51.100.7:61000"] {
        let mut p = addressed_pair();
        let id = p.server.open(Dir::Uni).unwrap();
        assert!(p.server.write(id, Bytes::from(vec![7; 8 << 20])));
        let window = p.server.cc.window();
        drain(&mut p.server, p.now);
        let unanswered = |p: &Pair| -> u64 {
            let sent = p.server.spaces[2].sent().filter(|s| s.in_flight);
            sent.map(|s| u64::from(s.size)).sum()
        };
        assert!(unanswered(&p) <= window);
        for _ in 0..50 {
            for from in [other, CLIENT_AT] {
                ping_from(&mut p, from);
                drain(&mut p.server, p.now);
                p.now += MS;
            }
        }
        // Three times each PING may have gone elsewhere.
        let out = unanswered(&p);
        assert!(
            out <= window + 50 * 3 * 100,
            "{other}: {out} bytes on their way, none of them acknowledged, with a window of \
             {window}"
        );
        // The client got the last of it only: a loss like any other.
        let last = p.server.spaces[2].sent().last().unwrap().pn;
        let ack = [0x02, 0x80, 0, (last >> 8) as u8, last as u8, 0, 0, 0];
        p.server
            .handle_payload(p.now, SpaceId::Data, Kind::Short, 1 << 20, &ack)
            .unwrap();
        assert!(p.server.lost_packets > 5, "{}", p.server.lost_packets);
        let after = p.server.cc.window();
        assert!(
            after < window,
            "{other}: {} packets lost, and the window went from {window} to {after}",
            p.server.lost_packets
        );
    }
}

/// While the path is elsewhere, what it left behind is acknowledged and
/// lost: back on it, only the rest is in flight, and the loss counts.
#[test]
fn what_happens_to_a_path_while_it_is_left_counts_once_it_is_back() {
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 8 << 20])));
    let window = p.server.cc.window();
    drain(&mut p.server, p.now);
    let pns: Vec<u64> = p.server.spaces[2].sent().map(|s| s.pn).collect();
    assert!(pns.len() >= 7, "{pns:?}");
    ping_from(&mut p, ELSEWHERE);
    assert_eq!(p.server.in_flight, 0);
    // Of those, the sixth arrived: the first three are lost.
    let pn = pns[5];
    let ack = [0x02, 0x40 | (pn >> 8) as u8, pn as u8, 0, 0, 0];
    let next = p.client.spaces[2].on_sent(p.now, 0, false, false, 0, false);
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, next, &ack)
        .unwrap();
    assert!(p.server.lost_packets > 0);
    ping_from(&mut p, CLIENT_AT);
    let left: u64 = p.server.spaces[2]
        .sent()
        .filter(|s| s.in_flight)
        .map(|s| u64::from(s.size))
        .sum();
    assert!(left > 0);
    assert_eq!(p.server.in_flight, left);
    assert!(p.server.cc.window() < window);
}

/// An MTU probe among what is lost there does not: it says that the path is
/// narrower, not congested (RFC 9000, 14.4).
#[test]
fn an_mtu_probe_lost_on_a_path_that_was_left_does_not_shrink_its_window() {
    let mut p = addressed_pair();
    p.server.mtu = MtuSearch::new(1_200, 1_452);
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 8 << 20])));
    let window = p.server.cc.window();
    drain(&mut p.server, p.now);
    let sent = p.server.spaces[2].sent();
    let (probe, others): (Vec<_>, Vec<_>) =
        sent.map(|s| (s.pn, s.size)).partition(|s| s.1 == 1_452);
    let [(probe, _)] = probe[..] else {
        panic!("one probe: {probe:?}");
    };
    ping_from(&mut p, ELSEWHERE);
    // All the others arrived.
    let mut acks = Vec::new();
    for (pn, _) in others {
        acks.extend([0x02, 0x40 | (pn >> 8) as u8, pn as u8, 0, 0, 0]);
    }
    let next = p.client.spaces[2].on_sent(p.now, 0, false, false, 0, false);
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, next, &acks)
        .unwrap();
    assert!(p.server.spaces[2].sent().all(|s| s.pn > probe), "lost");
    ping_from(&mut p, CLIENT_AT);
    assert!(p.server.cc.window() >= window);
}

/// RFC 9000, 13.3: every frame that has to arrive goes again when its packet
/// is lost.
#[test]
fn each_control_frame_that_is_lost_goes_again() {
    let mut p = addressed_pair();
    let (read, own) = (p.client.open(Dir::Bi).unwrap(), Dir::Uni);
    assert!(p.client.write(read, Bytes::from_static(b"x")));
    p.run_at(
        Duration::from_secs(1),
        |_| at(CLIENT_AT),
        |_, s| s.accept_stream().is_some(),
    );
    let s = &mut p.server;
    let reset = s.open(own).unwrap();
    assert!(s.write(reset, Bytes::from_static(b"y")) && s.reset(reset, 3));
    s.streams
        .get_mut(&read)
        .unwrap()
        .recv
        .as_mut()
        .unwrap()
        .max_data_due = true;
    s.windows_due.push(read);
    s.stops_due.push((read, 4));
    s.flow.max_data_due = true;
    s.bidi.max_streams_due = true;
    s.uni.max_streams_due = true;
    s.handshake_done_due = true;
    s.send_new_token(vec![5; 40]);
    s.local_cids.insert(9, cid(99), [6; 16]);
    s.new_cids_due.push(9);
    s.retires_due.push(0);
    let first = control_frames(&mut p);
    assert_eq!(
        first.iter().copied().collect::<Vec<_>>(),
        [0x04, 0x05, 0x07, 0x10, 0x11, 0x12, 0x13, 0x18, 0x19, 0x1e]
    );
    p.now = p.server.next_timeout().unwrap();
    p.server.on_timeout(p.now);
    assert_eq!(control_frames(&mut p), first);
}

/// The types of the frames in all the server has to send now but its ACKs,
/// PINGs, padding and what belongs to a path.
fn control_frames(p: &mut Pair) -> std::collections::BTreeSet<u64> {
    let mut out = std::collections::BTreeSet::new();
    for t in drain(&mut p.server, p.now) {
        assert_eq!(t.to, Some(at(CLIENT_AT)));
    }
    for records in p.server.retx.values().flatten() {
        out.extend(match records {
            Retx::ResetStream(..) => Some(0x04),
            Retx::StopSending(..) => Some(0x05),
            Retx::NewToken(_) => Some(0x07),
            Retx::MaxData => Some(0x10),
            Retx::MaxStreamData(_) => Some(0x11),
            Retx::MaxStreams(Dir::Bi) => Some(0x12),
            Retx::MaxStreams(Dir::Uni) => Some(0x13),
            Retx::NewCid(_) => Some(0x18),
            Retx::RetireCid(_) => Some(0x19),
            Retx::HandshakeDone => Some(0x1e),
            Retx::Blocked(scope) => Some(match scope {
                Scope::Connection => 0x14,
                Scope::Stream(_) => 0x15,
                Scope::Streams(Dir::Bi) => 0x16,
                Scope::Streams(Dir::Uni) => 0x17,
            }),
            Retx::Crypto(..) | Retx::Stream { .. } | Retx::MtuProbe(_) | Retx::Ack(_) => None,
        });
    }
    out
}

/// And what no longer matters does not: a token that arrived in another
/// packet, the window or the STOP_SENDING of a stream that is over, a
/// RESET_STREAM acknowledged since; what is due once is due once.
#[test]
fn what_no_longer_matters_does_not_go_again() {
    let mut p = addressed_pair();
    let open = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(open, Bytes::from_static(b"x")));
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")) && p.client.finish(id));
    p.run_at(
        Duration::from_secs(1),
        |_| at(CLIENT_AT),
        |_, s| s.accept_stream().is_some(),
    );
    let s = &mut p.server;
    s.on_lost(Retx::NewToken(vec![1]));
    assert!(s.new_tokens_due.is_empty());
    s.new_tokens.push(vec![2]);
    for _ in 0..2 {
        s.on_lost(Retx::NewToken(vec![2]));
        s.on_lost(Retx::MaxStreamData(open));
    }
    assert_eq!((s.new_tokens_due.len(), s.windows_due.len()), (1, 1));
    assert_eq!(s.read(id, |_| {}), Some(1));
    s.windows_due.clear();
    s.streams
        .get_mut(&id)
        .unwrap()
        .recv
        .as_mut()
        .unwrap()
        .max_data_due = false;
    s.on_lost(Retx::MaxStreamData(id));
    s.on_lost(Retx::StopSending(id, 0));
    assert!(s.windows_due.is_empty() && s.stops_due.is_empty());
    s.streams
        .get_mut(&id)
        .unwrap()
        .send
        .as_mut()
        .unwrap()
        .reset_acked = true;
    s.on_lost(Retx::ResetStream(id, 0, 0));
    assert!(s.resets_due.is_empty());
}

/// The same for its round trip and for ECN: a packet sent marked on the old
/// path and acknowledged without counts is no fault of the new one's.
#[test]
fn an_ack_of_the_old_path_says_nothing_of_the_new_one() {
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from_static(b"x")));
    p.server.ecn = EcnValidation::new(true);
    let sent = drain(&mut p.server, p.now);
    assert!(sent[0].ecn.is_some());
    let pn = p.server.spaces[2].sent().last().unwrap().pn;
    ping_from(&mut p, ELSEWHERE);
    assert!(p.server.rtt.first_sample.is_none());
    p.server
        .handle_payload(
            p.now,
            SpaceId::Data,
            Kind::Short,
            1 << 20,
            &ack_of(pn, None),
        )
        .unwrap();
    assert!(p.server.spaces[2].sent().all(|s| s.pn != pn));
    assert!(
        p.server.rtt.first_sample.is_none(),
        "a round trip of the old path"
    );
    assert!(p.server.ecn.may_mark());
}

/// RFC 9000, 13.4.2.1: an ACK that was overtaken by a later one has the
/// lower counts, and that is no fault of the path's.
#[test]
fn an_overtaken_ack_does_not_turn_ecn_off() {
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 5_000])));
    p.server.ecn = EcnValidation::new(true);
    drain(&mut p.server, p.now);
    let pns: Vec<u64> = p.server.spaces[2].sent().map(|s| s.pn).collect();
    assert!(pns.len() >= 3, "{pns:?}");
    let before = p.client.ecn_received().ect0;
    for (i, n) in [(1, 2), (0, 1)] {
        let ack = ack_of(pns[i], Some(before + n));
        let pn = (1 << 20) + n;
        p.server
            .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &ack)
            .unwrap();
        assert!(p.server.ecn_capable(), "ACK of packet {i}");
    }
}

/// An ACK of the packet `pn` alone, with a count of ECT(0) marks.
fn ack_of(pn: u64, ect0: Option<u64>) -> Vec<u8> {
    let two = |n: u64| [0x40 | (n >> 8) as u8, n as u8];
    let mut ack = vec![0x02 + u8::from(ect0.is_some())];
    ack.extend(two(pn));
    ack.extend([0, 0, 0]);
    if let Some(n) = ect0 {
        ack.extend(two(n));
        ack.extend([0, 0]);
    }
    ack
}

/// What was learnt of ECN on a path holds there again, and nothing of the
/// other path goes along: not its backoff, nor the question whether the
/// peer is still where it was.
#[test]
fn a_path_taken_up_again_is_as_it_was_left() {
    let mut p = addressed_pair();
    p.server.ecn = EcnValidation::new(false);
    ping_from(&mut p, ELSEWHERE);
    assert!(p.server.ecn.may_mark(), "a new path is tested");
    p.server.pto_count = 3;
    ping_from(&mut p, CLIENT_AT);
    assert!(!p.server.ecn.may_mark(), "marks do not get through here");
    assert_eq!(p.server.pto_count, 0);
    let mut buf = vec![0; 65536];
    while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
        assert!(t.len < MIN_INITIAL, "a challenge to a path in use");
    }
}

#[test]
fn ecn_survives_a_change_of_network() {
    let mut p = addressed_pair();
    send_at(&mut p, 1 << 20, |_| at(CLIENT_AT), |_, _, _| {});
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 1 << 20])));
    p.run_delayed(
        20 * MS,
        Duration::from_secs(5),
        |_| at(CLIENT_AT),
        |_, _| false,
        |c, _, _| {
            c.read(id, |_| {});
            false
        },
    );
    assert!(p.server.ecn_capable() && p.client.ecn_capable());
    assert!(p.server.write(id, Bytes::from(vec![7; 1 << 20])));
    assert!(p.client.migrate(p.now));
    p.run_delayed(
        20 * MS,
        Duration::from_secs(5),
        |_| at(ELSEWHERE),
        |_, _| false,
        |c, _, _| {
            c.read(id, |_| {});
            false
        },
    );
    assert!(p.server.path_validated() && p.client.path_validated());
    assert!(
        p.server.ecn_capable() && p.client.ecn_capable(),
        "a path that passes marks: server failed {}, client failed {}",
        p.server.ecn.is_failed(),
        p.client.ecn.is_failed()
    );
}

#[test]
fn a_response_that_empties_the_pacer_is_application_limited() {
    let mut p = addressed_pair();
    // A window much larger than the response, on a long path.
    p.server.cc = Controller::new(Congestion::Cubic, 60_000);
    if let Controller::Cubic(c) = &mut p.server.cc {
        c.on_ack(p.now, p.now, 600_000, false, &p.server.rtt);
    }
    p.server.rtt.smoothed = 100 * MS;
    p.server.pacer = Pacer::new();
    let window = p.server.cc.window();
    let id = p.server.open(Dir::Uni).unwrap();
    let mtu = p.server.mtu.current();
    assert!(p.server.write(id, Bytes::from(vec![7; 10 * (mtu - 50)])));
    drain(&mut p.server, p.now);
    assert!(!p.server.has_to_send(p.now, SpaceId::Data));
    assert!(p.server.in_flight < window / 10);
    assert!(
        p.server.app_limited,
        "{} bytes in flight of a window of {window}, nothing left to send",
        p.server.in_flight
    );
}

/// The client writes `bytes` and an ACK comes back for every two datagrams.
fn write_and_ack_by_twos(p: &mut Pair, id: StreamId, bytes: u64) {
    let mut buf = vec![0; 65536];
    p.client.write(id, Bytes::from(vec![7; bytes as usize]));
    let mut acks = VecDeque::new();
    loop {
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
            if let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
                acks.push_back(buf[..n].to_vec());
            }
        }
        p.now += Duration::from_micros(100);
        let Some(mut ack) = acks.pop_front() else {
            break;
        };
        p.client.handle(p.now, &mut ack);
    }
    p.run(|_, s| {
        s.read(id, |_| {});
    });
}

/// RFC 9002, 7.8: an answer a little longer than the window fills it, and
/// all that was in flight then makes it grow, not only what is acknowledged
/// before the last packet leaves. What did not fill it does not.
#[test]
fn a_flight_that_filled_the_window_grows_it_though_the_data_ended() {
    let mut p = pair(Config {
        pacing: false,
        ..Config::default()
    });
    p.run(|_, _| {});
    let id = p.client.open(Dir::Uni).unwrap();
    let window = p.client.cc.window();
    assert!(p.client.cc.window() < 20_000, "slow start");
    write_and_ack_by_twos(&mut p, id, window + 1000);
    let grown = p.client.cc.window();
    let mtu = p.client.mtu.current() as u64;
    assert!(grown > 2 * window - 2 * mtu, "{window} to {grown}");
    assert!(grown <= 2 * window, "{window} to {grown}");
    for _ in 0..5 {
        write_and_ack_by_twos(&mut p, id, grown - 2 * mtu);
        assert_eq!(p.client.cc.window(), grown, "never full");
    }
}

/// The last ACK before a pause may be of a full window, and CUBIC's curve
/// stands still all the same (RFC 9438, 5.8).
#[test]
fn a_pause_behind_a_full_window_does_not_move_the_cubic_curve() {
    let mut p = pair(Config {
        pacing: false,
        ..Config::default()
    });
    p.run(|_, _| {});
    let id = p.client.open(Dir::Uni).unwrap();
    let start = p.now;
    p.client
        .cc
        .on_ack(start, start, 120_000, false, &Rtt::default());
    p.client.cc.on_congestion(start, start);
    p.now += MS;
    let mut buf = vec![0; 65536];
    for _ in 0..2 {
        let window = p.client.cc.window();
        // The last of the data fills the window, and one ACK is for it all.
        while !p.client.window_full() {
            p.client.write(id, Bytes::from(vec![7; 500]));
            while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
                p.server.handle(p.now, &mut buf[..n]);
            }
        }
        p.run(|_, s| {
            s.read(id, |_| {});
        });
        let grown = p.client.cc.window() - window;
        assert!(grown < 3000, "{window} and {grown} more in a round trip");
        p.now += Duration::from_secs(10);
    }
}

/// The window a second after a loss at 600 kB, 50 ms away. The application
/// writes all it has at once, or as much as there is room for, each time
/// there is room again.
fn window_after_a_loss(at_once: bool) -> u64 {
    let mut p = pair(Config {
        pacing: false,
        stream_window: 1 << 30,
        conn_window: 1 << 30,
        send_buffer: 1 << 30,
        ..Config::default()
    });
    p.run(|_, _| {});
    let id = p.client.open(Dir::Uni).unwrap();
    let start = p.now;
    let c = &mut p.client;
    c.cc.on_ack(start, start, 600_000, false, &Rtt::default());
    c.cc.on_congestion(start, start);
    p.now += MS;
    if at_once {
        p.client.write(id, Bytes::from(vec![7; 20 << 20]));
    }
    let mut buf = vec![0; 65536];
    let mut acks = vec![Vec::new()];
    for _ in 0..20 {
        for mut ack in std::mem::take(&mut acks) {
            if !ack.is_empty() {
                p.client.handle(p.now, &mut ack);
            }
            for _ in 0..2 {
                while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
                    p.server.handle(p.now, &mut buf[..n]);
                    p.server.read(id, |_| {});
                    if let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
                        acks.push(buf[..n].to_vec());
                    }
                }
                let room = p.client.cc.window().saturating_sub(p.client.in_flight);
                if !at_once {
                    p.client.write(id, Bytes::from(vec![7; room as usize]));
                }
            }
        }
        p.now += 50 * MS;
    }
    p.client.cc.window()
}

/// CUBIC's curve stands still while the window is not in use (RFC 9438,
/// 5.8), and no longer: a sender that gets its data just in time is out of
/// it at every ACK, for no time at all.
#[test]
fn a_window_filled_again_at_once_grows_like_one_that_was_always_full() {
    let bulk = window_after_a_loss(true);
    let in_time = window_after_a_loss(false);
    assert!(bulk > 460_000, "{bulk}");
    assert!(in_time > bulk - bulk / 100, "{in_time} and {bulk} in bulk");
}

#[test]
fn the_window_counts_in_the_datagrams_the_path_carries() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    assert_eq!(p.client.mtu.current(), 1452);
    p.client.cc.on_persistent_congestion();
    let window = p.client.cc.window();
    assert_eq!(window, 2 * 1452, "two full datagrams at least");
}

#[test]
fn no_datagram_goes_past_the_window() {
    let mut p = pair(Config {
        pacing: false,
        ..Config::default()
    });
    p.run(|_, _| {});
    let id = p.client.open(Dir::Bi).unwrap();
    p.client.write(id, Bytes::from(vec![7; 1 << 20]));
    p.client.cc.on_persistent_congestion();
    drain(&mut p.client, p.now);
    let window = p.client.cc.window();
    assert!(
        p.client.in_flight <= window,
        "{} bytes in flight, window {window}",
        p.client.in_flight
    );
}

/// A controller that lost at 1,200,000 bytes, and its RTT of 50 ms.
fn cubic_after_a_loss(now: Instant) -> (recovery::Cubic, Rtt) {
    let mut rtt = Rtt::default();
    rtt.update(now, 50 * MS, Duration::ZERO, Duration::ZERO, true);
    let mut c = recovery::Cubic::new(1200);
    c.on_ack(now, now, 1_188_000, false, &rtt);
    assert_eq!(c.window(), 1_200_000);
    c.on_congestion(now, now);
    assert_eq!(c.window(), 840_000);
    (c, rtt)
}

/// Acknowledges `window` bytes in packets sent just before.
fn ack_a_window(c: &mut recovery::Cubic, now: Instant, rtt: &Rtt) {
    for _ in 0..c.window() / 1200 {
        c.on_ack(now, now - MS, 1200, false, rtt);
    }
}

#[test]
fn an_idle_spell_does_not_move_the_cubic_curve() {
    let now = Instant::now();
    let (mut c, rtt) = cubic_after_a_loss(now);
    let mut busy = c.clone();
    ack_a_window(&mut busy, now + 100 * MS, &rtt);
    // The same round trip after 20 s with nothing to send.
    c.on_ack(now + 51 * MS, now + MS, 1200, true, &rtt);
    ack_a_window(&mut c, now + Duration::from_secs(20), &rtt);
    assert!(
        c.window() <= 1_200_000,
        "one round trip after the pause: {} (without it: {})",
        c.window(),
        busy.window()
    );
}

#[test]
fn past_the_last_window_the_reno_estimate_grows_a_datagram_per_round_trip() {
    let now = Instant::now();
    let mut rtt = Rtt::default();
    // A short path: CUBIC stays in its Reno-friendly region.
    rtt.update(now, MS, Duration::ZERO, Duration::ZERO, true);
    let mut c = recovery::Cubic::new(1200);
    c.on_ack(now, now, 48_000, false, &rtt);
    c.on_congestion(now, now);
    let mut t = now;
    let mut rounds = 0;
    while c.window() < 61_000 {
        t += MS;
        ack_a_window(&mut c, t, &rtt);
        rounds += 1;
        assert!(rounds < 1000);
    }
    let before = c.window();
    for _ in 0..20 {
        t += MS;
        ack_a_window(&mut c, t, &rtt);
    }
    let per_round = (c.window() - before) as f64 / 20.0 / 1200.0;
    assert!(per_round > 0.9, "{per_round:.2} datagrams per round trip");
}

/// A window of 3.4 datagrams lets three go: those three acknowledged are a
/// round trip's worth, and add alpha datagrams (RFC 9438, 4.3).
#[test]
fn a_part_of_a_datagram_in_the_window_does_not_slow_the_reno_estimate() {
    let now = Instant::now();
    let mut rtt = Rtt::default();
    rtt.update(now, MS, Duration::ZERO, Duration::ZERO, true);
    let mut c = recovery::Cubic::new(1200);
    for n in 0..3 {
        c.on_congestion(now + n * MS, now + n * MS);
    }
    let window = c.window();
    assert_eq!(window, 4116);
    ack_a_window(&mut c, now + 10 * MS, &rtt);
    let grown = (c.window() - window) as f64 / 1200.0;
    let alpha = 3.0 * 0.3 / 1.7;
    assert!(
        (grown - alpha).abs() < 0.01,
        "{grown:.2} datagrams in a round trip, not {alpha:.2}"
    );
}

/// The lost data goes again in the instant the loss was found: that packet
/// is of the recovery period, not from before it (RFC 9002, 7.3.2).
#[test]
fn what_leaves_in_the_instant_of_the_reduction_comes_after_it() {
    let now = Instant::now();
    let rtt = Rtt::default();
    for kind in [Congestion::Cubic, Congestion::NewReno] {
        let mut c = Controller::new(kind, 1200);
        c.on_congestion(now, now - MS);
        let window = c.window();
        c.on_congestion(now + 5 * MS, now - MS);
        c.on_ack(now + 5 * MS, now - MS, 1200, false, &rtt);
        assert_eq!(c.window(), window, "{kind:?}: the same flight");
        let mut grown = c.clone();
        for _ in 0..10 {
            grown.on_ack(now + 50 * MS, now, 1200, false, &rtt);
        }
        assert!(grown.window() > window, "{kind:?}: recovery is over");
        c.on_congestion(now + 50 * MS, now);
        assert!(c.window() < window, "{kind:?}: lost in the next flight");
    }
}

/// A reduction leaves more in flight than the new window allows: without
/// the one packet RFC 9002 (7.3.2) lets go before it, what was lost waits
/// until a third of a window is acknowledged. Where the path has a queue, it
/// overflowed, and the packet would be the next one dropped.
#[test]
fn a_lost_packet_goes_again_at_once_unless_the_path_has_a_queue() {
    for (queue, expected) in [(0, 1), (3, 1), (10, 0)] {
        let mut p = pair(Config {
            pacing: false,
            ..Config::default()
        });
        p.client.remote = Some(at(SERVER_AT));
        p.server.remote = Some(at(CLIENT_AT));
        p.run(|_, _| {});
        let id = p.client.open(Dir::Uni).unwrap();
        p.client.write(id, Bytes::from(vec![7; 400_000]));
        let before = p.client.lost_packets;
        let mut large = 0;
        let mut sent = 0;
        let mut seen = None;
        p.run_delayed(
            25 * MS,
            Duration::from_secs(5),
            |_| at(CLIENT_AT),
            |dir, len| {
                large += usize::from(dir == 0 && len > 1000);
                dir == 0 && len > 1000 && large == 60
            },
            |c, _, _| {
                if c.lost_packets > before && seen.is_none() {
                    let over = c.in_flight as i64 - c.cc.window() as i64;
                    seen = Some((c.stats.sent_packets - sent, over, c.mtu.current() as i64));
                }
                sent = c.stats.sent_packets;
                // The path once had no queue.
                c.rtt.min = c.rtt.smoothed.saturating_sub(queue * MS);
                seen.is_some()
            },
        );
        let (sent, over, mtu) = seen.expect("a loss");
        assert!(over > mtu, "{over} bytes over the window");
        assert_eq!(sent, expected, "sent on a loss, {queue} ms of queue");
    }
}

#[test]
fn persistent_congestion_renews_min_rtt() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    // The connection so far had a round trip of 0 ms. Three seconds of
    // black hole, then the same addresses 120 ms apart.
    let start = p.now;
    let clear = Cell::new(false);
    let mut wrote = 0;
    let mut collapsed = false;
    p.run_delayed(
        60 * MS,
        Duration::from_secs(20),
        |_| at(CLIENT_AT),
        |_, _| !clear.get(),
        |c, _, now| {
            clear.set(now - start > Duration::from_secs(3));
            if now - start > wrote * 50 * MS {
                wrote += 1;
                c.write(id, Bytes::from(vec![7; 1000]));
            }
            collapsed |= c.cc.window() <= 2 * 1452;
            false
        },
    );
    assert!(collapsed, "persistent congestion");
    assert!(
        p.client.rtt.min >= 100 * MS,
        "min {:?}, latest {:?}",
        p.client.rtt.min,
        p.client.rtt.latest
    );
}

/// The runtime's timers fire about 1.05 ms apart (`giong::time`): a sender
/// that only they wake still sends a window per round trip.
#[test]
fn the_pacer_lets_a_window_per_round_trip_through_on_millisecond_timers() {
    let start = Instant::now();
    let (window, rtt, mtu) = (6_250_000u64, 50 * MS, 1452u64);
    let mut rates = Vec::new();
    for turn in [1050u64, 1100, 3000] {
        let mut pacer = Pacer::new();
        let mut now = start;
        let mut sent = 0;
        while now - start < Duration::from_secs(1) {
            while pacer.delay(now, mtu, window, rtt, mtu).is_none() {
                pacer.on_sent(mtu);
                sent += mtu;
            }
            now += Duration::from_micros(turn);
        }
        rates.push((turn, sent as f64 / (20 * window) as f64));
    }
    assert!(
        rates[..2].iter().all(|(_, r)| *r >= 1.0),
        "(µs between turns, part of window per RTT): {rates:.3?}"
    );
}

impl Pair {
    /// What the client (`dir` 0) or the server sends now, arriving 20 ms
    /// later over a path that drops datagrams of more than `path` bytes.
    fn hop(&mut self, dir: usize, path: usize) {
        let mut buf = vec![0; 65536];
        let mut flying = Vec::new();
        let from = if dir == 0 {
            &mut self.client
        } else {
            &mut self.server
        };
        while let Some(t) = from.poll_transmit_to(self.now, &mut buf) {
            self.sent[dir] += 1;
            if t.len <= path {
                flying.push((buf[..t.len].to_vec(), t.ecn));
            }
        }
        self.now += 20 * MS;
        for (mut d, ecn) in flying {
            let (to, from) = if dir == 0 {
                (&mut self.server, CLIENT_AT)
            } else {
                (&mut self.client, SERVER_AT)
            };
            to.handle_from(self.now, at(from), &mut d, ecn);
        }
    }
}

/// A path MTU probe too big for the path does not take the ACK of the
/// client's request with it: nothing else is lost, so nothing is sent
/// twice.
#[test]
fn a_lost_mtu_probe_takes_no_acknowledgement_with_it() {
    // IPv6 over PPPoE carries 1,444 bytes. With discovery off (1,200) no
    // datagram is too big.
    for max_mtu in [MIN_INITIAL, 1452] {
        let mut p = pair(Config {
            max_mtu,
            ..Config::default()
        });
        p.server.remote = Some(at(CLIENT_AT));
        p.client.remote = Some(at(SERVER_AT));
        p.now += 20 * MS;
        p.hop(1, 1444);
        // The request goes with the client's Finished.
        assert!(p.client.is_established());
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"GET /")));
        assert!(p.client.finish(id));
        p.hop(0, 1444);
        assert!(p.server.confirmed);
        assert_eq!(p.server.accept_stream(), Some(id));
        p.server.read(id, |_| {});
        p.hop(1, 1444);
        // Until the client knows its request arrived: nothing of it was
        // lost, so its probe timeout has no reason to fire.
        let (start, mut ptos) = (p.now, 0);
        p.run_delayed(
            20 * MS,
            Duration::from_secs(2),
            |_| at(CLIENT_AT),
            |_, len| len > 1444,
            |c, _, _| {
                ptos = ptos.max(c.pto_count);
                c.send_done(id)
            },
        );
        assert!(
            p.now == start && ptos == 0,
            "discovery up to {max_mtu}: the request was acknowledged {:?} after the server's \
             first flight came, and {ptos} probe timeouts",
            p.now - start
        );
    }
}

/// An application sends two datagrams of video, as large as they may be,
/// and a few bytes of sound every 10 ms. The path carries 1,452 bytes, and
/// after two seconds no more than 1,300. When that is found out, a
/// datagram of video waits for the pacer: it does not keep every later
/// sound from going.
#[test]
fn a_datagram_too_large_for_the_new_mtu_does_not_hold_up_the_others() {
    let mut p = pair(Config {
        datagram_frame_size: Some(65_535),
        ..Config::default()
    });
    p.run(|_, _| {});
    assert_eq!(p.client.mtu.current(), 1452);
    let mut buf = vec![0; 65536];
    let mut flying: VecDeque<Flying> = VecDeque::new();
    // Sounds that came, by second.
    let mut sounds = [0; 6];
    for ms in 0..6000 {
        p.now += MS;
        if ms % 10 == 0 {
            let max = p.client.max_datagram_size().unwrap();
            let c = &mut p.client;
            c.send_datagram(Bytes::from(vec![1; max])).unwrap();
            c.send_datagram(Bytes::from(vec![1; max])).unwrap();
            c.send_datagram(Bytes::from_static(b"sound")).unwrap();
        }
        while flying.front().is_some_and(|f| f.at <= p.now) {
            let mut f = flying.pop_front().unwrap();
            let to = match f.dir {
                0 => &mut p.server,
                _ => &mut p.client,
            };
            to.handle_ecn(p.now, &mut f.data, f.ecn);
        }
        while let Some(d) = p.server.recv_datagram() {
            sounds[ms / 1000] += usize::from(&d[..] == b"sound");
        }
        for (dir, c) in [&mut p.client, &mut p.server].into_iter().enumerate() {
            if c.next_timeout().is_some_and(|t| t <= p.now) {
                c.on_timeout(p.now);
            }
            while let Some((n, ecn)) = c.poll_transmit_ecn(p.now, &mut buf) {
                if ms < 2000 || n <= 1300 {
                    flying.push_back(Flying {
                        at: p.now + 20 * MS,
                        dir,
                        addr: at(CLIENT_AT),
                        data: buf[..n].to_vec(),
                        ecn,
                    });
                }
            }
        }
    }
    let c = &p.client;
    assert_eq!(c.mtu.current(), MIN_INITIAL, "the black hole was found");
    assert!(
        sounds[3..].iter().all(|&n| n > 90),
        "sounds that came, by second: {sounds:?}; {} datagrams wait, the first of {:?} bytes, \
         and {:?} fit",
        c.datagrams_out.len(),
        c.datagrams_out.front().map(Bytes::len),
        c.max_datagram_size(),
    );
}

/// The same when a client moves to another network, whose path starts at
/// 1,200 bytes again: here one that carries no more.
#[test]
fn a_datagram_queued_on_the_old_path_does_not_hold_up_the_new_one() {
    let mut p = addressed_pair_with(Config {
        datagram_frame_size: Some(65_535),
        ..Config::default()
    });
    p.run_delayed(
        20 * MS,
        200 * MS,
        |_| at(CLIENT_AT),
        |_, _| false,
        |_, _, _| false,
    );
    let max = p.client.max_datagram_size().unwrap();
    assert!(max > 1400, "{max}");
    let c = &mut p.client;
    c.send_datagram(Bytes::from(vec![1; max])).unwrap();
    c.send_datagram(Bytes::from_static(b"sound")).unwrap();
    assert!(p.client.migrate(p.now));
    let mut got = false;
    p.run_delayed(
        20 * MS,
        Duration::from_secs(5),
        |_| at(ELSEWHERE),
        |_, len| len > 1200,
        |_, s, _| {
            got |= std::iter::from_fn(|| s.recv_datagram()).any(|d| &d[..] == b"sound");
            got
        },
    );
    assert!(
        got,
        "five seconds later {} datagrams wait to be sent",
        p.client.datagrams_out.len()
    );
}

/// A path left with an MTU probe on it and come back to goes on searching,
/// whatever became of that probe.
fn mtu_after_going_back(probe_arrives: bool) -> usize {
    let mut p = addressed_pair();
    let mut buf = vec![0; 2048];
    // The search is still under way, its probe on the wire.
    p.server.mtu = MtuSearch::new(1_200, 1_452);
    let t = p.server.poll_transmit_to(p.now, &mut buf).unwrap();
    assert_eq!(t.len, 1_452);
    let mut probe = buf[..t.len].to_vec();
    // A packet of the client's comes from elsewhere, the next one from
    // where it was.
    for (from, len) in [(ELSEWHERE, 1_200), (CLIENT_AT, 1_200)] {
        ping_from(&mut p, from);
        assert_eq!(p.server.mtu.current(), len);
    }
    assert!(p.server.path_validated());
    if probe_arrives {
        p.client.handle_from(p.now, at(SERVER_AT), &mut probe, None);
    }
    // A megabyte down the path, which carries 1,452 bytes.
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 1 << 20])));
    let mut got = 0;
    p.run_at(
        Duration::from_secs(30),
        |_| at(CLIENT_AT),
        |c, _| {
            c.read(id, |b| got += b.len());
            got == 1 << 20
        },
    );
    p.server.mtu.current()
}

#[test]
fn a_path_taken_up_again_goes_on_looking_for_its_mtu() {
    for probe_arrives in [true, false] {
        // To within what the search stops at.
        let mtu = mtu_after_going_back(probe_arrives);
        assert!(
            mtu > 1_452 - 20,
            "{mtu} bytes on a path that carries 1,452, the probe there: {probe_arrives}"
        );
    }
}

/// `requests` of 100 bytes, `at_once` of them under way at a time, each on a
/// stream of its own or all on one, over 10 ms each way, and an answer of 500
/// bytes 5 ms after each. Returns the datagrams the server sent, and how often
/// a timer fired on either side.
fn answers(requests: usize, at_once: usize, own: bool, mut lost: impl FnMut() -> bool) -> [u64; 2] {
    let mut p = pair(Config::default());
    p.client.remote = Some(at(SERVER_AT));
    p.server.remote = Some(at(CLIENT_AT));
    p.run(|_, _| {});
    let mut buf = vec![0; 65536];
    let mut flying: VecDeque<Flying> = VecDeque::new();
    let mut due: VecDeque<(Instant, StreamId, usize)> = VecDeque::new();
    let one = p.client.open(Dir::Bi).unwrap();
    let (mut asked, mut got) = (0, 0);
    let [mut sent, mut fired] = [0; 2];
    let mut open = Vec::new();
    let mut heard: Vec<(StreamId, usize)> = Vec::new();
    let end = p.now + 20 * requests as u32 * 25 * MS;
    while got < requests * 500 {
        p.now += MS;
        assert!(p.now < end, "{got} bytes of the answers came");
        while asked < requests && asked < got / 500 + at_once {
            let id = if own {
                let Some(id) = p.client.open(Dir::Bi) else {
                    break;
                };
                id
            } else {
                one
            };
            assert!(p.client.write(id, Bytes::from_static(&[7; 100])));
            if own {
                p.client.finish(id);
            }
            if own || asked == 0 {
                open.push(id);
            }
            asked += 1;
        }
        while flying.front().is_some_and(|f| f.at <= p.now) {
            let mut f = flying.pop_front().unwrap();
            let (to, from) = match f.dir {
                0 => (&mut p.server, CLIENT_AT),
                _ => (&mut p.client, SERVER_AT),
            };
            to.handle_from(p.now, at(from), &mut f.data, f.ecn);
        }
        while let Some(id) = p.server.accept_stream() {
            heard.push((id, 0));
        }
        heard.retain_mut(|(id, n)| {
            p.server.read(*id, |b| *n += b.len());
            if *n < 100 {
                return true;
            }
            due.push_back((p.now + 5 * MS, *id, *n * 5));
            *n = 0;
            !own
        });
        while due.front().is_some_and(|d| d.0 <= p.now) {
            let (_, id, n) = due.pop_front().unwrap();
            assert!(p.server.write(id, Bytes::from(vec![8; n])));
            if own {
                p.server.finish(id);
            }
        }
        open.retain(|&id| p.client.read(id, |b| got += b.len()).is_some());
        for (dir, c) in [&mut p.client, &mut p.server].into_iter().enumerate() {
            if c.next_timeout().is_some_and(|t| t <= p.now) {
                c.on_timeout(p.now);
                fired += 1;
            }
            while let Some(t) = c.poll_transmit_to(p.now, &mut buf) {
                sent += dir as u64;
                if !lost() {
                    flying.push_back(Flying {
                        at: p.now + 10 * MS,
                        dir,
                        addr: at(CLIENT_AT),
                        data: buf[..t.len].to_vec(),
                        ecn: t.ecn,
                    });
                }
            }
        }
    }
    [sent, fired]
}

/// The peer leaves out packet numbers on purpose (RFC 9000, 21.4). That is
/// no loss, and the ACK of a request goes with the answer as ever.
#[test]
fn a_packet_number_left_out_does_not_part_the_ack_from_the_answer() {
    let [sent, fired] = answers(300, 1, true, || false);
    // And 30 for stream limits and the like.
    assert!(sent < 380, "{sent} datagrams for 300 answers");
    assert!(fired < 30, "timers fired {fired} times");
}

/// RFC 9002, 7: with the window full an ACK goes, and nothing that counts
/// in it.
#[test]
fn a_full_window_lets_an_ack_go_alone() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    p.client.flow.max_data_due = true;
    let full = p.client.cc.window();
    p.client.in_flight = full;
    p.client.spaces[2].ack_again();
    let mut buf = vec![0; 65536];
    let n = p.client.poll_transmit(p.now, &mut buf);
    assert!(n.is_some_and(|n| n < 100), "{n:?} bytes");
    assert_eq!(p.client.in_flight, full);
    assert!(p.client.flow.max_data_due);
    assert!(!p.client.spaces[2].ack_wanted(p.now));
    // With room again, all of it goes.
    p.client.in_flight = 0;
    p.run(|_, _| {});
    assert!(!p.client.flow.max_data_due);
    assert_eq!(p.server.accept_stream(), Some(id));
    p.client.audit().unwrap();
}

/// An MTU probe is the first thing to wait: for room in the window, and
/// for the probes that ask what became of the packets before. It leaves the
/// ACK to a packet that arrives.
#[test]
fn an_mtu_probe_waits_its_turn() {
    let mut buf = vec![0; 65536];
    for n in 0..3 {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let c = &mut p.server;
        c.mtu = MtuSearch::new(c.config.max_datagram, c.config.max_mtu);
        c.spaces[2].ack_again();
        match n {
            1 => c.probes[2] = 1,
            2 => c.in_flight = c.cc.window() - 1_000,
            _ => {}
        }
        assert_eq!(c.poll_mtu_probe(p.now, &mut buf).is_some(), n == 0, "{n}");
        assert!(c.spaces[2].ack_wanted(p.now));
    }
}

/// Four requests at once on a path that loses one datagram in five each way:
/// how long it takes, and whether the connection lives. All of them are small,
/// as it is the handshake that went wrong.
fn over_a_path_that_loses(seed: u64) -> (Duration, bool) {
    // What a request and its answer have, in bytes.
    const SIZES: [(usize, usize); 4] = [(50, 100), (51, 100), (50, 1300), (5050, 5100)];
    let mut p = pair(Config::default());
    p.server.remote = Some(at(CLIENT_AT));
    p.client.remote = Some(at(SERVER_AT));
    let start = p.now;
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut open: Option<Vec<StreamId>> = None;
    let mut heard: Vec<(StreamId, usize)> = Vec::new();
    let done = p.run_delayed(
        Duration::from_micros(50),
        Duration::from_secs(120),
        |_| at(CLIENT_AT),
        |_, _| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % 100 < 20
        },
        |c, s, _| {
            if open.is_none() && c.state == State::Established {
                let ask = |(asks, _): &(usize, usize)| {
                    let id = c.open(Dir::Bi).unwrap();
                    assert!(c.write(id, Bytes::from(vec![1; *asks])));
                    c.finish(id);
                    id
                };
                open = Some(SIZES.iter().map(ask).collect());
            }
            while let Some(id) = s.accept_stream() {
                heard.push((id, 0));
            }
            heard.retain_mut(|(id, n)| {
                s.read(*id, |b| *n += b.len());
                let (asks, gets) = SIZES[(id.0 / 4) as usize];
                if *n == asks {
                    assert!(s.write(*id, Bytes::from(vec![2; gets])));
                    s.finish(*id);
                }
                *n < asks
            });
            if let Some(open) = &mut open {
                open.retain(|&id| c.read(id, |_| {}).is_some());
            }
            open.as_ref().is_some_and(|o| o.is_empty()) || c.state == State::Closed
        },
    );
    (p.now - start, done && p.client.state != State::Closed)
}

/// Where the first ACK was lost its copy came a second later, and that was the
/// round trip from then on: the PTO was three seconds, and doubled. With the
/// ACKs that went out once only it could reach the idle timeout, and the
/// connection was gone. One in a hundred took over ten seconds.
#[test]
fn a_path_that_loses_one_in_five_does_not_stop_a_connection() {
    // One thread, so ThreadSanitizer has nothing to find in more of them.
    let seeds = if cfg!(giong_tsan) { 40 } else { 400 };
    let mut all: Vec<_> = (1..=seeds).map(over_a_path_that_loses).collect();
    assert!(all.iter().all(|(_, lives)| *lives));
    all.sort();
    let slow = all[all.len() * 98 / 100].0;
    assert!(slow < Duration::from_secs(5), "2 in 100 took {slow:?}");
}

/// What a probe timeout sends has the ACK in it that may be lost.
#[test]
fn a_probe_acknowledges_again_what_came() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    let id = p.client.open(Dir::Bi).unwrap();
    p.client.write(id, Bytes::from_static(b"ask"));
    p.run(|_, _| {});
    p.server.accept_stream().unwrap();
    // The answer is lost, and so is the ACK that went with it or before.
    p.server.write(id, Bytes::from_static(b"answer"));
    assert!(!drain(&mut p.server, p.now).is_empty());
    assert!(!p.server.spaces[2].ack_due(p.now));
    let (due, _, loss) = p.server.loss_timer().unwrap();
    assert!(!loss);
    p.server.on_timeout(due);
    assert!(p.server.spaces[2].ack_due(due));
}

/// The first ACK is lost, and the server's timeout sends it again before a
/// probe of the client's arrives. It answers what was sent a second ago, and
/// says how long it was held: that leaves the round trip of the path.
#[test]
fn an_ack_sent_again_does_not_measure_the_timeout() {
    let mut p = pair(Config::default());
    p.server.remote = Some(at(CLIENT_AT));
    p.client.remote = Some(at(SERVER_AT));
    let start = p.now;
    // Until its first timeout the client hears nothing, and from then on the
    // server: until the client has its first sample.
    let deaf = Cell::new(Some(1));
    let (mut first, mut asked) = (None, false);
    let known = p.run_delayed(
        MS,
        Duration::from_secs(10),
        |now| {
            if deaf.get() == Some(1) && now - start > 500 * MS {
                deaf.set(Some(0));
            }
            at(CLIENT_AT)
        },
        |dir, _| deaf.get() == Some(dir),
        |c, _, now| {
            if now - start > 500 * MS && deaf.get() == Some(1) {
                deaf.set(Some(0));
            }
            if first.is_none() && c.rtt.first_sample.is_some() {
                first = Some((now - start, c.rtt.pto_base()));
                deaf.set(None);
            }
            if c.confirmed && !asked {
                asked = true;
                let id = c.open(Dir::Bi).unwrap();
                assert!(c.write(id, Bytes::from_static(b"ask")));
            }
            // The first sample without a timeout counts as if there had been
            // none: the shortest round trip is that of the path, and longer
            // than the one before.
            c.rtt.min == 2 * MS
        },
    );
    let (after, base) = first.expect("a sample");
    assert!(after > 900 * MS, "nothing was lost");
    assert!(base < 50 * MS, "{base:?}");
    assert!(known, "{:?}", p.client.rtt);
}

/// All that an endpoint knows is a round trip measured across a timeout, and
/// the path takes ten times that. Every probe timeout is over before the ACK
/// is there, and each moved the data to a new packet: with the backoff gone at
/// every ACK that went on for ever, 250 times a second.
#[test]
fn a_round_trip_that_is_longer_than_the_first_one_is_found_out() {
    let mut p = pair(Config::default());
    p.server.remote = Some(at(CLIENT_AT));
    p.client.remote = Some(at(SERVER_AT));
    p.run(|_, _| {});
    assert!(p.client.confirmed);
    for c in [&mut p.client, &mut p.server] {
        c.rtt = Rtt::default();
        let taken = c.rtt.update_across_timeout(p.now, MS, Duration::ZERO);
        assert_eq!(taken, Some(true));
    }
    p.sent = [0; 2];
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"ask")));
    p.client.finish(id);
    let done = p.run_delayed(
        50 * MS,
        Duration::from_secs(5),
        |_| at(CLIENT_AT),
        |_, _| false,
        |c, s, _| {
            if let Some(id) = s.accept_stream() {
                assert!(s.write(id, Bytes::from_static(b"answer")));
                s.finish(id);
            }
            c.read(id, |_| {});
            c.rtt.min >= 100 * MS && c.spaces[2].oldest_eliciting().is_none()
        },
    );
    assert!(done, "{:?} {:?}", p.client.rtt, p.sent);
    assert!(p.sent[0] < 20 && p.sent[1] < 20, "{:?}", p.sent);
    assert_eq!(p.client.pto_count, 0);
}

/// As much of the backoff stays as makes the next timeout longer than the
/// sample was, the peer's max_ack_delay being in both, and no more: a client
/// keeps counting over the ACKs of its Initials, whatever they measured.
/// Where all is acknowledged nothing is left to wait for, and none stays.
#[test]
fn an_ack_that_says_nothing_new_leaves_what_the_path_needs_of_the_backoff() {
    // 28 ms is too short, 56 ms is not.
    assert_eq!(backoff_left(true), 1);
    assert_eq!(backoff_left(false), 0);
}

/// What five timeouts leave after an ACK that took 40 ms, with an estimate of
/// 1 ms and with something still on its way or not.
fn backoff_left(more: bool) -> u32 {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    let sends = |c: &mut Connection, now| {
        let mut buf = vec![0; 1500];
        let len = c.poll_transmit(now, &mut buf).expect("a datagram");
        buf.truncate(len);
        buf
    };
    let c = &mut p.client;
    c.rtt = Rtt::default();
    assert_eq!(
        c.rtt.update_across_timeout(p.now, MS, Duration::ZERO),
        Some(true)
    );
    let base = c.rtt.pto_base() + c.peer_max_ack_delay();
    assert_eq!((c.rtt.pto_base(), base), (3 * MS, 28 * MS));
    let id = c.open(Dir::Bi).unwrap();
    // Two packets are acknowledged at once.
    let mut arrive = Vec::new();
    for _ in 0..2 {
        assert!(c.write(id, Bytes::from_static(b"arrives")));
        arrive.push(sends(c, p.now));
    }
    if more {
        assert!(c.write(id, Bytes::from_static(b"does not")));
        sends(c, p.now);
    }
    c.last_pto = Some(p.now);
    c.pto_count = 5;
    p.now += 40 * MS;
    for mut d in arrive {
        p.server.handle(p.now, &mut d);
    }
    let mut ack = sends(&mut p.server, p.now);
    p.client.handle(p.now, &mut ack);
    assert_eq!(p.client.rtt.smoothed, MS);
    p.client.pto_count
}
