//! Connections put away: what keeps one from it, and what it keeps.

use super::attacks::copies_freed;
use super::*;
use crate::native::conn::rest::{Cupboard, NAPS};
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
    let closing = Closing {
        app: true,
        code: 0,
        frame_type: 0,
        reason: Vec::new(),
    };
    let path = PrevPath {
        remote: c.remote,
        cid: cid(1),
        dcid: cid(2),
        path: 0,
        rtt: c.rtt,
        cc: c.cc.clone(),
        reordering: c.reordering.clone(),
        pacer: c.pacer.clone(),
        mtu: c.mtu.clone(),
        ecn: c.ecn.clone(),
        in_flight: 0,
    };
    let old_path = OldPath {
        to: SocketAddr::from(([127, 0, 0, 1], 1)),
        dcid: cid(1),
        data: [0; 8],
        room: 0,
    };
    let given_up = GivenUp {
        to: SocketAddr::from(([127, 0, 0, 1], 1)),
        room: 0,
        same_cid: true,
    };
    let challenge = Challenge::new(now, Duration::ZERO);
    // Packets lost, or only late: until `now`.
    let mut reordering = Reordering::default();
    let before = Some(c.cc.clone());
    reordering.on_lost(SpaceId::Data, [1].into_iter(), before, now);
    let mut queue = SendQueue::default();
    queue.push_back(0, id);
    // As in a connection that has not been at rest: the keys of the next
    // phase are a field of their own.
    c.keys_apart();
    keeps! {
        c.side => Initiator::Client;
        c.state => State::Closing;
        c.state => State::Draining;
        c.confirmed => false;
        c.in_flight => 1;
        c.events => [Event::Closed(Closed::Idle)].into();
        c.keys[2] => None;
        c.next_secrets => None;
        c.zero_rtt_until => Some(now);
        c.handshake_until => Some(now);
        c.remembered => Some(Box::new(PeerParams::NONE));
        c.datagrams_in => [Bytes::new()].into();
        c.datagrams_out => [Bytes::new()].into();
        c.new_cids_due => vec![1];
        c.retires_due => vec![1];
        c.probed => vec![(1, SocketAddr::from(([127, 0, 0, 1], 1)))];
        c.token => vec![1];
        c.retry_scid => Some(cid(1));
        c.close => Some(closing);
        c.accept_queue => [id].into();
        c.retx => [(1, vec![Retx::HandshakeDone])].into_iter().collect();
        c.handshake_done_due => true;
        c.new_tokens_due => vec![vec![1]];
        c.new_tokens => vec![vec![1]];
        c.path_response => [[0; 8]].into();
        c.off_path_responses => vec![(SocketAddr::from(([127, 0, 0, 1], 1)), [0; 8], 1, 1, false)];
        c.challenge => Some(Box::new(challenge));
        c.prev_path => Some(Box::new(path));
        c.old_path => Some(old_path);
        c.path_given_up => Some(given_up);
        c.early_short => vec![(Vec::new(), None, None)];
        c.room_wanted => true;
        c.resets_due => vec![(id, 0, 0)];
        c.stops_due => vec![(id, 0)];
        c.send_queue => queue;
        c.stops_heard => vec![(id, 0)];
        c.wake_writers => true;
        c.windows_due => vec![id];
        c.blocked_due => vec![Scope::Connection];
        c.flow.max_data_due => true;
        c.bidi.max_streams_due => true;
        c.uni.max_streams_due => true;
        c.close_sent => true;
        c.given_up => true;
        c.drain_deadline => Some(now);
        c.paced_until => Some(now);
        c.reordering => reordering;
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
    let Some(SpaceKeys::Made(keys)) = p.client.keys[2].take() else {
        panic!("a client's keys are as they were made");
    };
    c.zero_rtt = Some(keys.local);
    assert!(!c.can_rest(now), "0-RTT keys");
    c.zero_rtt = None;
    // The peer's previous key: until its first packet with the next one, for
    // however long that takes, and a while after.
    p.client.make_next_keys();
    c.prev_remote = p.client.next_keys.take().map(|k| k.remote);
    assert!(!c.can_rest(now), "the previous key, still in use");
    c.prev_remote_until = Some(now + Duration::from_millis(1));
    assert!(!c.can_rest(now), "the previous key");
    assert!(c.can_rest(now + Duration::from_millis(1)), "its time is up");
    (c.prev_remote, c.prev_remote_until) = (None, None);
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
        // Too late to take back, so not kept.
        assert!(p.server.can_rest(p.now));
        p.server.reordering.no_undo();
        // Compares the connection before and after.
        let naps = NAPS.get();
        p.server.nap();
        assert_eq!(NAPS.get(), naps + 1);
    }
}

/// The pacer held a datagram back last, and by now all is acknowledged: after
/// a rest it still waits for a whole batch.
#[test]
fn an_empty_pacer_is_as_it_was() {
    let mut p = silent(Config::default());
    let (now, s) = (p.now, &mut p.server);
    let (size, window, rtt) = (s.mtu.current() as u64, s.cc.window(), s.rtt.smoothed);
    while s.pacer.delay(now, size, window, rtt, size).is_none() {
        s.pacer.on_sent(size);
    }
    let naps = NAPS.get();
    s.nap();
    assert_eq!(NAPS.get(), naps + 1);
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

/// How many streams a connection has is up to the client: with too many it
/// stays awake, whole, and rests once they are over.
#[test]
fn a_connection_with_many_streams_stays_awake() {
    let mut p = silent(Config {
        max_streams_bidi: 10_000,
        ..Config::default()
    });
    let ids: Vec<_> = (0..4001)
        .map(|_| p.client.open(Dir::Bi).expect("as many as it may"))
        .collect();
    // One empty frame opens all of them.
    assert!(p.client.finish(ids[4000]));
    let mut heard = 0;
    p.run(|_, s| {
        while s.accept_stream().is_some() {
            heard += 1;
        }
        events(s);
    });
    assert_eq!((heard, p.server.streams.len()), (4001, 4001));
    let mut cupboard = Cupboard::default();
    assert!(!p.server.can_rest(p.now));
    assert!(p.server.try_rest(p.now, &mut cupboard).is_none());

    // The answers end them, in the order they came.
    let naps = NAPS.get();
    for &id in &ids {
        let _ = p.client.finish(id);
        assert!(p.server.write(id, Bytes::from_static(b"over")) && p.server.finish(id));
    }
    let mut left = usize::MAX;
    p.run(|c, s| {
        for &id in &ids {
            while c.read_chunk(id).is_some() {}
            while s.read_chunk(id).is_some() {}
        }
        events(c);
        events(s);
        left = s.streams.len();
    });
    assert_eq!(left, 0);
    assert!(p.server.can_rest(p.now));
    p.server.nap();
    assert!(NAPS.get() > naps);
}

/// What a connection takes at rest is known before it is put away: no more
/// than it is said to, however large its numbers, and so with as many streams
/// as may be.
#[test]
fn a_connection_is_packed_in_no_more_than_it_was_said_to_take() {
    let mut p = silent(Config::default());
    let (now, c) = (p.now, &mut p.server);
    c.fill(now);
    let (said, counted) = c.packed_and_counted();
    assert_eq!(said, counted, "the most that the fields can take");
    let mut streams = 0;
    while c.can_rest(now) {
        streams = c.streams.len();
        let mut cupboard = Cupboard::default();
        *c = c
            .try_rest(now, &mut cupboard)
            .expect("it can")
            .wake(&mut cupboard);
        let mut s = Box::new(StreamState::default());
        s.recv = Some(Recv::new(1 << 20));
        assert!(c.streams.insert(StreamId(4 * streams as u64), s).is_none());
    }
    assert!((40..100).contains(&streams), "{streams} streams");
}

/// An idle timeout of a thousand years, all that is left to wait for: a rest
/// moves none of the connection's times.
#[test]
fn a_timeout_of_ages_changes_no_time() {
    let mut p = silent(Config {
        idle_timeout: Duration::from_secs(1000 * 365 * 24 * 3600),
        ..Config::default()
    });
    let sent = p.server.last_sent;
    let timeout = p.server.next_timeout().expect("an idle timeout");
    let naps = NAPS.get();
    p.server.nap();
    assert_eq!(NAPS.get(), naps + 1);
    assert_eq!(p.server.last_sent, sent);
    assert_eq!(p.server.next_timeout(), Some(timeout));
    assert!(timeout > p.now + Duration::from_secs(999 * 365 * 24 * 3600));
}

/// The values in what `{:#?}` says, each with where it is: the names and
/// places of what it is in.
fn leaves(field: &str, told: &str) -> Vec<(String, String)> {
    // What is open: its name, and how many values it has had without one.
    let (mut open, mut found) = (vec![(field.to_owned(), 0)], Vec::new());
    for line in told.lines() {
        let mut line = line.trim();
        while let Some(rest) = line.strip_prefix([')', ']', '}']) {
            open.pop();
            line = rest.trim_start_matches([',', ':', ' ']);
        }
        if line.is_empty() {
            continue;
        }
        let value = line.trim_end_matches(',');
        let (name, value) = match value.split_once(": ") {
            Some((name, value)) => (name.to_owned(), value),
            None => {
                let (_, nameless) = open.last_mut().expect("something open");
                *nameless += 1;
                (nameless.to_string(), value)
            }
        };
        if value.ends_with(['(', '[', '{']) {
            open.push((name, 0));
        } else {
            let path: Vec<_> = open.iter().map(|(name, _)| &name[..]).collect();
            found.push((format!("{}.{name}", path.join(".")), value.to_owned()));
        }
    }
    found
}

/// Every field kept comes back, with every value in it: each is given one of
/// its own that no new connection has, and is still there after a rest. A
/// value that is as in a new connection was not given one, so
/// [`Connection::fields`] does not keep it: only those named here, which a
/// connection at rest has no use for, may be.
#[test]
fn every_field_is_kept() {
    const AS_NEW: [&str; 25] = [
        "spaces.early",
        "spaces.data.id",
        "spaces.data.sent",
        "spaces.data.unacked_eliciting",
        "spaces.data.ack_deadline",
        "spaces.data.ack_now",
        "spaces.data.eliciting_in_flight",
        "spaces.data.loss_time",
        // Its time is up.
        "reordering.undo",
        "pacer.due",
        "flow.max_data_due",
        "bidi.max_streams_due",
        "uni.max_streams_due",
        // Their numbers: the new connection is given the same.
        "streams",
        "streams.send.buf.head",
        "streams.send.buf.rest",
        "streams.send.buf.cursor",
        "streams.send.buf.acked.ranges",
        "streams.send.buf.lost.ranges",
        "streams.send.queued",
        "streams.recv.asm.last",
        "streams.recv.asm.below",
        "streams.recv.asm.buffered",
        "streams.readable_queued",
        "streams.writable_queued",
    ];
    let show = |field: &dyn std::fmt::Debug| format!("{field:#?}");
    for congestion in [Congestion::Cubic, Congestion::NewReno] {
        let mut p = silent(Config {
            congestion,
            ..Config::default()
        });
        let (now, c) = (p.now, &mut p.server);
        let id = ConnectionId::default();
        let over = Handshake::over();
        let mut new = Connection::blank(c.side, c.config.clone(), over, id, id, id, now);
        new.peer_params = Some(PeerParams::NONE);
        // What the handshake left in lists.
        (c.local_cids, c.remote_cids) = Default::default();
        c.spaces = Spaces::late();
        c.fill(now);
        for id in c.streams.keys() {
            let mut s = Box::new(StreamState::default());
            (s.send, s.recv) = (Some(Send::new(0)), Some(Recv::new(0)));
            new.streams.insert(*id, s);
        }

        let mut as_new = std::collections::BTreeSet::new();
        for (new, (name, kept, told)) in new.told(show).into_iter().zip(c.told(show)) {
            if !kept {
                continue;
            }
            let new: HashMap<_, _> = leaves(name, &new.2).into_iter().collect();
            for (path, value) in leaves(name, &told) {
                let none = ["0", "0.0", "0ns", "false", "None", "[]", "{}"];
                // Of a list or an option, a new connection has nothing.
                if new
                    .get(&path)
                    .map_or(!none.contains(&&value[..]), |new| *new != value)
                {
                    continue;
                }
                // Without the places in lists.
                let named = path.split('.').filter(|n| n.parse::<u32>().is_err());
                as_new.insert(named.collect::<Vec<_>>().join("."));
            }
        }
        let known = AS_NEW.map(str::to_owned).into_iter().collect();
        let forgotten: Vec<_> = as_new.symmetric_difference(&known).collect();
        assert!(
            forgotten.is_empty(),
            "not kept, or no longer: {forgotten:?}"
        );

        let (before, secrets, timeout) = (c.told(show), c.secrets(), c.next_timeout());
        let mut cupboard = Cupboard::default();
        let rest = c.try_rest(now, &mut cupboard).expect("at rest");
        assert_eq!(rest.next_timeout(), timeout);
        let mut back = rest.wake(&mut cupboard);
        for _ in 0..2 {
            for (after, before) in back.told(show).iter().zip(&before) {
                assert_eq!(after, before);
            }
            assert_eq!(back.secrets(), secrets);
            // Once more, in the blocks and lists it left.
            let rest = back.try_rest(now, &mut cupboard).expect("at rest");
            back = rest.wake(&mut cupboard);
        }
        // Said in one piece, an address has to be given one part at a time.
        let ip = std::net::Ipv6Addr::from([0xfe80, 0, 0, 1, 2, 3, 4, 5]);
        for remote in [
            None,
            Some(SocketAddr::from(([203, 0, 113, 9], 65_535))),
            Some(std::net::SocketAddrV6::new(ip, 65_534, 0xf_ffff, u32::MAX).into()),
        ] {
            back.remote = remote;
            let rest = back.try_rest(now, &mut cupboard).expect("at rest");
            back = rest.wake(&mut cupboard);
            assert_eq!(back.remote, remote);
        }
    }
}

/// Only a server's connection rests, so only it keeps what its keys were made
/// of; a client's secrets are not left lying either.
#[test]
fn a_client_keeps_no_raw_keys() {
    let mut p = silent(Config::default());
    for update in 0..3 {
        assert!(p.client.raw_keys.is_none() && !p.server.secrets().is_empty());
        assert_eq!(keys::made(), 0, "secrets left lying");
        assert_eq!(p.client.key_updates, update);
        assert!(p.client.initiate_key_update());
        assert_eq!(keys::made(), 0, "secrets left lying");
        // The server follows, and the client hears of it.
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"next")));
        p.run(|_, s| {
            while s.accept_stream().is_some() {}
            s.read_chunk(id);
        });
    }
}

/// The bytes of a value, as they lie there.
fn bytes_of<T>(value: &T) -> Vec<u8> {
    let at = std::ptr::from_ref(value).cast::<u8>();
    // SAFETY: within `value`. Bytes that were never written may be anything,
    // which is all that is asked of them.
    let byte = |i| unsafe { at.add(i).read_volatile() };
    (0..size_of::<T>()).map(byte).collect()
}

/// The secrets of a connection that is put away and comes back, again and
/// again, are in no block that is freed, nor where they were in what it
/// leaves behind (which only an optimised build would leave there: another
/// writes over all of an option as it takes what is in it).
#[test]
fn a_rest_leaves_no_secret_behind() {
    let mut p = silent(Config::default());
    let (now, c) = (p.now, &mut p.server);
    c.make_next_keys();
    c.keys_apart();
    c.fill(now);
    let secrets = c.secrets();
    assert_eq!(secrets.len(), 6 * 32 + 4 * 12, "AES-256");
    // A packet key and its IV, which lie next to each other wherever they are
    // but in ring's keys. Seen, if it is there.
    let secret: [u8; 44] = secrets[..44].try_into().unwrap();
    let copy = secrets.clone();
    assert_eq!(copies_freed(secret, || drop(copy)), 1);

    let copies = copies_freed(secret, || {
        let mut cupboard = Cupboard::default();
        for round in 0..4 {
            let next = bytes_of(&c.next_secrets);
            let rest = c.try_rest(now, &mut cupboard).expect("at rest");
            let left = bytes_of(&c.next_secrets);
            let words = next.chunks(8).zip(left.chunks(8));
            let stayed = words.filter(|(a, b)| a == b && a.iter().filter(|&&b| b != 0).count() > 4);
            assert_eq!(stayed.count(), 0, "the next secrets");
            if round == 0 {
                // What it was packed in goes.
                cupboard.settle();
            }
            *c = rest.wake(&mut cupboard);
            // With blocks to spare and without; the keys in one and apart.
            if round % 2 == 0 {
                cupboard.settle();
            }
            if round == 2 {
                c.keys_apart();
            }
        }
    });
    assert_eq!(copies, 0, "in blocks that were freed");
    assert_eq!(c.secrets(), secrets);
    // Over while it is awake, and with the endpoint while it is not.
    let awake = silent(Config::default()).server;
    let its: [u8; 44] = awake.secrets()[..44].try_into().unwrap();
    assert_eq!(copies_freed(its, || drop(awake)), 0, "once it is over");
    let mut cupboard = Cupboard::default();
    let rest = c.try_rest(now, &mut cupboard).expect("at rest");
    let gone = (rest, cupboard);
    assert_eq!(copies_freed(secret, || drop(gone)), 0, "with its endpoint");
}

/// Most connections rest before the keys of the next key phase are made
/// ([`NEXT_KEYS_AT`]): put away without them, they come back without them, and
/// a client that updates its keys then is followed all the same, and the next
/// one after another rest.
#[test]
fn keys_not_made_before_a_rest_are_made_after_it() {
    let mut p = silent(Config::default());
    let mut cupboard = Cupboard::default();
    for update in 0..3 {
        assert_eq!(p.server.next_remote().is_some(), update > 0);
        let (now, secrets) = (p.now, p.server.secrets());
        let rest = p.server.try_rest(now, &mut cupboard).expect("at rest");
        assert!(rest.keys_away());
        p.server = rest.wake(&mut cupboard);
        assert_eq!(p.server.next_remote().is_some(), update > 0);
        assert!(p.server.secrets() == secrets);

        assert!(p.client.initiate_key_update());
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"next")));
        let mut heard = 0;
        p.run(|c, s| {
            while s.accept_stream().is_some() {}
            heard += s.read_chunk(id).map_or(0, |b| b.len());
            events(c);
            events(s);
        });
        assert_eq!((heard, p.server.key_updates), (4, update + 1));
        // Its previous key has had its time.
        p.server.prev_remote = None;
        p.server.prev_remote_until = None;
    }
}
