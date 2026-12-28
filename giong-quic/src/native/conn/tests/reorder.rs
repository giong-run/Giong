//! Packets that arrive after the sender took them for lost, because others
//! overtook them.

use super::*;

const MS: Duration = Duration::from_millis(1);

/// Datagrams of the server's on their way to the client, in the order they
/// were sent.
type Flight = Vec<(Vec<u8>, Option<EcnCodepoint>)>;

/// A server in slow start with much to send on a path of 40 ms, and a window
/// of its packets under way.
fn under_way(congestion: Congestion) -> (Pair, Flight) {
    let mut p = pair(Config {
        congestion,
        pacing: false,
        stream_window: 8 << 20,
        ..Config::default()
    });
    p.client.remote = Some(at(SERVER_AT));
    p.server.remote = Some(at(CLIENT_AT));
    let mut id = None;
    p.run_delayed(
        20 * MS,
        Duration::from_secs(2),
        |_| at(CLIENT_AT),
        |_, _| false,
        |c, s, _| {
            if id.is_none() && s.confirmed {
                let i = s.open(Dir::Uni).unwrap();
                s.write(i, Bytes::from(vec![7; 8 << 20]));
                id = Some(i);
            }
            if let Some(id) = id {
                c.read(id, |_| {});
            }
            s.cc.window() > 100_000
        },
    );
    // What was under way arrives, and the next window leaves.
    p.now += 40 * MS;
    let left: Vec<(u64, bool)> = p.server.spaces[2].sent().map(|s| (s.pn, s.ecn)).collect();
    for (pn, ecn) in left {
        let (policy, space) = (p.client.config.ack, &mut p.client.spaces[2]);
        if space.is_duplicate(pn) {
            continue;
        }
        space.on_received(p.now, pn, true, &policy);
        if ecn {
            space.on_ecn(EcnCodepoint::Ect0, true);
        }
    }
    acknowledge(&mut p);
    assert_eq!(p.server.in_flight, 0);
    let flight = next_flight(&mut p);
    assert!(flight.len() > 70, "{} packets", flight.len());
    (p, flight)
}

/// What the server sends now, and when half a round trip has passed.
fn next_flight(p: &mut Pair) -> Flight {
    let mut buf = vec![0; 65536];
    let mut flight = Flight::new();
    while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
        flight.push((buf[..t.len].to_vec(), t.ecn));
    }
    p.now += 40 * MS;
    flight
}

/// The client acknowledges what it has, at once.
fn acknowledge(p: &mut Pair) {
    let mut buf = vec![0; 65536];
    p.client.spaces[2].ack_again();
    while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
        p.server
            .handle_from(p.now, at(CLIENT_AT), &mut buf[..t.len], t.ecn);
    }
}

/// Packets `which` of the flight arrive, each acknowledged.
fn arrive(p: &mut Pair, flight: &mut Flight, which: impl IntoIterator<Item = usize>) {
    for i in which {
        let (data, ecn) = &mut flight[i];
        p.client.handle_from(p.now, at(SERVER_AT), data, *ecn);
        acknowledge(p);
    }
}

/// The first packet of a flight arrives behind the next five, by when it was
/// taken for lost: the window is what it was before, slow start goes on, and
/// the next packet as late as that is waited for.
#[test]
fn a_packet_that_was_only_late_costs_the_window_nothing() {
    for kind in [Congestion::Cubic, Congestion::NewReno] {
        let (mut p, mut flight) = under_way(kind);
        let window = p.server.cc.window();
        arrive(&mut p, &mut flight, 1..6);
        assert_eq!(p.server.lost_packets, 1);
        assert!(p.server.cc.window() < window, "{kind:?}: a loss so far");
        p.now += 2 * MS;
        arrive(&mut p, &mut flight, [0]);
        let after = p.server.cc.window();
        assert!(after >= window, "{kind:?}: from {window} to {after}");
        arrive(&mut p, &mut flight, 6..20);
        let grown = p.server.cc.window();
        assert!(
            grown >= after + 14 * 1200,
            "{kind:?}: slow start is over, at {after} and then {grown}"
        );
        // Late again, but by two less: a packet number may be left out.
        arrive(&mut p, &mut flight, (21..24).chain([20]));
        assert_eq!(p.server.lost_packets, 1, "{kind:?}: not patient");
    }
}

/// Of two packets taken for lost one was: that is what the window is smaller
/// for.
#[test]
fn a_loss_among_late_packets_keeps_the_window_down() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let window = p.server.cc.window();
    // The second is lost later than the first, in the same flight.
    arrive(&mut p, &mut flight, (1..10).chain(11..16));
    assert_eq!(p.server.lost_packets, 2);
    arrive(&mut p, &mut flight, [0]);
    assert!(p.server.cc.window() < window);
    // It was late as well.
    arrive(&mut p, &mut flight, [10]);
    assert!(p.server.cc.window() >= window);
}

/// A probe for a larger MTU that the path does not carry is lost among them:
/// the window was not made smaller for it (RFC 9000, 14.4).
#[test]
fn a_lost_mtu_probe_among_late_packets_does_not_keep_the_window_down() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let all = 0..flight.len();
    arrive(&mut p, &mut flight, all);
    p.server.mtu = MtuSearch::new(p.server.mtu.current(), 1500);
    let mut flight = next_flight(&mut p);
    assert_eq!(flight[0].0.len(), 1500, "the probe");
    let window = p.server.cc.window();
    arrive(&mut p, &mut flight, 4..10);
    assert!(p.server.cc.window() < window, "a loss so far");
    p.now += 2 * MS;
    arrive(&mut p, &mut flight, 1..4);
    let after = p.server.cc.window();
    assert!(after >= window, "from {window} to {after}");
}

/// A router marks packets because its queue is long, and the window was just
/// made smaller for a packet that was late: the mark counts all the same.
#[test]
fn a_late_packet_does_not_undo_what_a_ce_mark_asked_for() {
    for mark_first in [false, true] {
        let (mut p, mut flight) = under_way(Congestion::Cubic);
        assert!(p.server.ecn_capable());
        let window = p.server.cc.window();
        flight[if mark_first { 1 } else { 7 }].1 = Some(EcnCodepoint::Ce);
        arrive(&mut p, &mut flight, 1..8);
        assert_eq!((p.server.lost_packets, p.server.ce_events), (1, 1));
        arrive(&mut p, &mut flight, [0]);
        assert!(p.server.cc.window() < window, "marked first: {mark_first}");
    }
}

/// The client is elsewhere by the time the late packet is acknowledged: what
/// the old path carried is no window for the new one.
#[test]
fn a_late_packet_of_the_old_path_does_not_open_the_window_of_the_new_one() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    arrive(&mut p, &mut flight, 1..6);
    assert_eq!(p.server.lost_packets, 1);
    let elsewhere = at("203.0.113.9:4433");
    let from_elsewhere = |p: &mut Pair| {
        let mut buf = vec![0; 65536];
        p.client.probes[2] = 1;
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            p.server
                .handle_from(p.now, elsewhere, &mut buf[..t.len], t.ecn);
        }
    };
    from_elsewhere(&mut p);
    assert_eq!(p.server.remote_addr(), Some(elsewhere));
    let (data, ecn) = &mut flight[0];
    p.client.handle_from(p.now, at(SERVER_AT), data, *ecn);
    from_elsewhere(&mut p);
    let window = p.server.cc.window();
    assert!(window <= 14_720, "{window} on a path never used");
}

/// It was elsewhere for a moment, or someone else sent a copy of a packet of
/// its: the reduction of the path it is back on is final.
#[test]
fn a_late_packet_changes_nothing_on_a_path_that_was_left() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let window = p.server.cc.window();
    arrive(&mut p, &mut flight, 1..6);
    p.server.on_peer_migrated(p.now, at("203.0.113.9:4433"));
    p.server.on_peer_migrated(p.now, at(CLIENT_AT));
    arrive(&mut p, &mut flight, [0]);
    assert!(p.server.cc.window() < window);
}

/// An ACK later than a probe timeout after the loss brings nothing back: a
/// peer cannot save it for when it likes.
#[test]
fn an_acknowledgement_much_later_does_not_bring_the_window_back() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let window = p.server.cc.window();
    arrive(&mut p, &mut flight, 1..6);
    p.now += 2 * p.server.pto();
    arrive(&mut p, &mut flight, [0]);
    assert!(p.server.cc.window() < window);
}

/// A peer acknowledges each packet that was lost as soon as the sender must
/// have sent its data again. It cannot be told from a path that reorders, so
/// that brings the window back three times and no more, also if it goes to
/// another address and returns.
#[test]
fn a_peer_that_acknowledges_what_was_lost_is_believed_three_times() {
    for returns in [false, true] {
        let (mut p, mut flight) = under_way(Congestion::Cubic);
        let mut back = 0;
        for lost in 1..=5 {
            let pn = p.server.spaces[2].sent().next().unwrap().pn;
            let window = p.server.cc.window();
            let all = flight.len();
            arrive(&mut p, &mut flight, 1..6);
            // Those five are not enough later on, and time has to tell.
            if let Some(t) = p.server.spaces[2].loss_time {
                p.now = t;
                p.server.on_timeout(t);
            }
            assert_eq!(p.server.lost_packets, lost);
            assert!(p.server.cc.window() < window);
            let policy = p.client.config.ack;
            p.client.spaces[2].on_received(p.now, pn, true, &policy);
            acknowledge(&mut p);
            back += u32::from(p.server.cc.window() >= window);
            arrive(&mut p, &mut flight, 6..all);
            if returns {
                p.server.on_peer_migrated(p.now, at("203.0.113.9:4433"));
                p.server.on_peer_migrated(p.now, at(CLIENT_AT));
            }
            flight = next_flight(&mut p);
        }
        assert_eq!(back, 3, "returns: {returns}");
    }
}

/// Nothing arrived for so long that the window is at its minimum: it stays
/// there when what was lost turns up after all.
#[test]
fn persistent_congestion_is_final() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let all = flight.len();
    arrive(&mut p, &mut flight, 0..all);
    let large = p.server.cc.clone();
    // A few packets at a time.
    p.server.cc.on_persistent_congestion();
    let mut flight = Flight::new();
    for _ in 0..10 {
        flight.extend(next_flight(&mut p));
        p.now += 60 * MS;
        // Room for the next one, though nothing was acknowledged.
        p.server.in_flight = 0;
    }
    p.server.cc = large;
    let last = flight.len() - 1;
    let lost = p.server.lost_packets;
    arrive(&mut p, &mut flight, [last]);
    assert!((5..60).contains(&(p.server.lost_packets - lost)));
    let minimum = 2 * p.server.mtu.current() as u64;
    assert!(p.server.cc.window() <= 2 * minimum);
    arrive(&mut p, &mut flight, 0..last);
    let window = p.server.cc.window();
    assert!(window <= 100_000, "{window} after an outage");
}

/// The window grew past what it was, and the path turned out to carry larger
/// packets, before the late one came: both count.
#[test]
fn a_late_packet_takes_nothing_back() {
    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let mtu = p.server.mtu.current();
    p.server.cc.on_mtu(mtu - 100);
    arrive(&mut p, &mut flight, 1..6);
    let reduced = p.server.cc.clone();
    arrive(&mut p, &mut flight, [0]);
    assert!(p.server.cc.window() > reduced.window());
    p.server.cc.on_persistent_congestion();
    assert_eq!(p.server.cc.window(), 2 * mtu as u64);

    let (mut p, mut flight) = under_way(Congestion::Cubic);
    let larger = p.server.cc.clone();
    p.server.cc.on_persistent_congestion();
    arrive(&mut p, &mut flight, 1..6);
    p.server.cc = larger;
    let window = p.server.cc.window();
    arrive(&mut p, &mut flight, [0]);
    assert!(p.server.cc.window() >= window);
}
