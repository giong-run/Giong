//! Connections put away: what keeps one from it, and what it keeps.

use super::*;
use crate::native::conn::rest::NAPS;
use crate::native::recovery::Congestion;

fn silent(config: Config) -> Pair {
    let mut p = pair(config);
    p.run(|_, _| {});
    while p.server.poll_event().is_some() {}
    assert!(p.server.can_rest(p.now), "a new connection, all said");
    p
}

/// Everything a rest leaves out, one at a time: a connection that has it
/// stays as it is.
#[test]
fn whatever_is_left_to_do_keeps_a_connection_awake() {
    let mut p = silent(Config::default());
    let (now, c) = (p.now, &mut p.server);
    let id = StreamId(0);
    macro_rules! keeps {
        ($($field:expr => $value:expr;)*) => {$(
            let mut old = $value;
            std::mem::swap(&mut $field, &mut old);
            assert!(!c.can_rest(now), "{}", stringify!($field));
            $field = old;
            assert!(c.can_rest(now), "{} as it was", stringify!($field));
        )*};
    }
    let error = TransportError {
        code: 0,
        frame_type: 0,
        reason: String::new(),
    };
    let path = PrevPath {
        remote: c.remote,
        rtt: c.rtt,
        cc: c.cc.clone(),
        mtu: c.mtu.clone(),
        ecn: c.ecn.clone(),
    };
    let challenge = Challenge {
        data: [0; 8],
        next_send: now,
        deadline: now,
    };
    let mut queue = SendQueue::default();
    queue.push_back(0, id);
    keeps! {
        c.side => Initiator::Client;
        c.state => State::Closing;
        c.state => State::Draining;
        c.confirmed => false;
        c.in_flight => 1;
        c.events => [Event::Closed(Closed::Idle)].into();
        c.keys[2] => None;
        c.next_keys => None;
        c.next_secrets => None;
        c.prev_remote_until => Some(now + Duration::from_millis(1));
        c.remembered => Some(Box::new(PeerParams::NONE));
        c.datagrams_in => [Bytes::new()].into();
        c.datagrams_out => [Bytes::new()].into();
        c.new_cids_due => vec![1];
        c.retires_due => vec![1];
        c.server_scid => Some(cid(1));
        c.token => vec![1];
        c.retry_scid => Some(cid(1));
        c.close => Some((true, error));
        c.accept_queue => [id].into();
        c.retx => [(1, vec![Retx::HandshakeDone])].into_iter().collect();
        c.handshake_done_due => true;
        c.new_tokens_due => vec![vec![1]];
        c.new_tokens => vec![vec![1]];
        c.path_response => [[0; 8]].into();
        c.off_path_responses => vec![(SocketAddr::from(([127, 0, 0, 1], 1)), [0; 8], 1)];
        c.challenge => Some(challenge);
        c.prev_path => Some(Box::new(path));
        c.early_short => vec![(Vec::new(), None, None)];
        c.room_wanted => true;
        c.resets_due => vec![(id, 0, 0)];
        c.stops_due => vec![(id, 0)];
        c.send_queue => queue;
        c.resets_unacked => vec![id];
        c.windows_due => vec![id];
        c.flow.max_data_due => true;
        c.bidi.max_streams_due => true;
        c.uni.max_streams_due => true;
        c.close_sent => true;
        c.drain_deadline => Some(now);
        c.paced_until => Some(now);
        c.pto_count => 1;
        c.probes => [0, 0, 1];
        c.buffered => 1;
    }
    // Keys of the packet number spaces that are over, and of 0-RTT.
    for i in 0..2 {
        std::mem::swap(&mut c.keys[i], &mut p.client.keys[2]);
        assert!(!c.can_rest(now), "keys of space {i}");
        std::mem::swap(&mut c.keys[i], &mut p.client.keys[2]);
    }
    c.zero_rtt = p.client.keys[2].take().map(|k| k.local);
    assert!(!c.can_rest(now), "0-RTT keys");
    c.zero_rtt = None;
    // A server still in its handshake.
    let (sc, cc) = configs();
    let mut early = pair_with(Config::default(), sc, cc);
    std::mem::swap(&mut c.hs, &mut early.server.hs);
    assert!(!c.can_rest(now), "TLS not done");
    std::mem::swap(&mut c.hs, &mut early.server.hs);
    assert!(c.can_rest(now));
}

/// What a connection learned of its path in a transfer with losses is what
/// it goes on with after a rest, with every congestion controller.
#[test]
fn what_a_path_taught_is_kept() {
    for congestion in [Congestion::Cubic, Congestion::NewReno] {
        let mut p = silent(Config {
            congestion,
            ..Config::default()
        });
        let id = p.server.open(Dir::Uni).unwrap();
        assert!(p.server.write(id, Bytes::from(vec![7; 600_000])));
        let mut got = 0;
        p.run_lossy(
            Duration::from_secs(60),
            |dir, k, _| {
                if dir == 1 && k % 97 == 50 {
                    Fate::Drop
                } else {
                    Fate::Deliver
                }
            },
            |c, _| {
                while let Some(b) = c.read_chunk(id) {
                    got += b.len();
                }
                got == 600_000
            },
        );
        p.run(|c, s| {
            events(c);
            events(s);
        });
        assert!(p.server.lost_packets > 0);
        let fresh = Controller::new(p.server.config.congestion, p.server.config.max_datagram);
        assert_ne!(format!("{:?}", p.server.cc), format!("{fresh:?}"));
        // Compares the connection before and after.
        let naps = NAPS.get();
        p.server.nap();
        assert_eq!(NAPS.get(), naps + 1);
    }
}

/// Streams in every state a silent connection may have them in: with a
/// priority, finished by one side, reset, refused.
#[test]
fn streams_are_as_they_were() {
    let mut p = silent(Config::default());
    let c = &mut p.client;
    let ids: Vec<_> = (0..4).map(|_| c.open(Dir::Bi).unwrap()).collect();
    for &id in &ids {
        assert!(c.write(id, Bytes::from_static(b"hello")));
    }
    assert!(c.finish(ids[1]));
    let mut heard = 0;
    p.run(|_, s| {
        while let Some(id) = s.accept_stream() {
            heard += 1;
            assert!(s.set_priority(id, -3) && s.write(id, Bytes::from_static(b"yes")));
        }
        for &id in &ids {
            s.read_chunk(id);
        }
    });
    assert_eq!(heard, 4);
    p.client.reset(ids[2], 7);
    p.client.stop(ids[3], 8);
    p.run(|c, s| {
        for &id in &ids {
            c.read_chunk(id);
        }
        events(c);
        events(s);
    });
    let naps = NAPS.get();
    p.server.nap();
    assert_eq!(NAPS.get(), naps + 1);
    // And they go on: the one the client finished gets its answer's end.
    let s = &mut p.server;
    assert!(s.is_finished(ids[1]) && s.finish(ids[1]));
    assert_eq!(s.recv_reset(ids[2]), Some(7));
    assert_eq!(s.streams[&ids[0]].send.as_ref().unwrap().priority, -3);
    p.run(|_, _| {});
    assert!(p.client.is_finished(ids[1]));
}
