//! Streams, paths and what may be sent to an address that has not
//! answered yet.

use super::*;
use crate::native::varint;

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

const REBOUND: &str = "198.51.100.7:61000";
const ELSEWHERE: &str = "203.0.113.9:4433";

/// The client's next datagram, from another address: the server follows.
/// Returns its length.
fn arrives_from(p: &mut Pair, from: &str) -> usize {
    let mut buf = vec![0; 65536];
    let t = p
        .client
        .poll_transmit_to(p.now, &mut buf)
        .expect("a datagram");
    p.server
        .handle_from(p.now, at(from), &mut buf[..t.len], t.ecn);
    assert_eq!(p.server.remote_addr(), Some(at(from)));
    assert!(!p.server.path_validated());
    t.len
}

/// Everything the server sends now, dropped: bytes by destination.
fn server_sends(p: &mut Pair) -> Vec<(SocketAddr, usize)> {
    let mut buf = vec![0; 65536];
    let mut out = Vec::new();
    while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
        out.push((t.to.unwrap(), t.len));
    }
    out
}

/// Fires the server's timers as a driver does, nothing arriving: each time
/// the deadline must move on, or the driver comes straight back.
fn timers_move_on(p: &mut Pair) {
    for n in 0..20 {
        let t = p.server.next_timeout().expect("a timer");
        p.now = p.now.max(t);
        p.server.on_timeout(p.now);
        server_sends(p);
        if p.server.path_validated() {
            return;
        }
        let next = p.server.next_timeout().expect("a timer");
        assert!(
            next > p.now,
            "timer {n}: due {:?} ago and nothing can be done about it; the path has {:?} left \
             to be validated (ack {:?}, paced {:?}, challenge {:?})",
            p.now - next,
            p.server.challenge.as_ref().map(|c| c.deadline - p.now),
            p.server.spaces[2].ack_deadline().map(|t| t <= p.now),
            p.server.paced_until.map(|t| t <= p.now),
            p.server.challenge.as_ref().map(|c| c.next_send <= p.now),
        );
    }
}

/// A delayed ACK the limit holds back leaves no deadline in the past.
#[test]
fn a_delayed_ack_the_amplification_limit_holds_does_not_spin() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"GET /")));
    assert!(arrives_from(&mut p, REBOUND) <= 400);
    server_sends(&mut p);
    timers_move_on(&mut p);
}

/// Nor does the pacer's deadline, left from the download the rebinding
/// found.
#[test]
fn a_pacer_deadline_the_amplification_limit_holds_does_not_spin() {
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 4 << 20])));
    let mut buf = vec![0; 65536];
    // The client reads until the pacer holds the server.
    for _ in 0..1000 {
        while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
            p.client
                .handle_from(p.now, at(SERVER_AT), &mut buf[..t.len], t.ecn);
        }
        while p.client.accept_stream().is_some() {}
        p.client.read(id, |_| {});
        if p.server.paced_until.is_some() {
            break;
        }
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            p.server
                .handle_from(p.now, at(CLIENT_AT), &mut buf[..t.len], t.ecn);
        }
        p.now += Duration::from_millis(1);
    }
    assert!(p.server.paced_until.is_some(), "the pacer never held it");
    // Its next datagram, an ACK and nothing else, comes from a new port.
    let n = arrives_from(&mut p, REBOUND);
    assert!(n <= 400, "{n}");
    assert!(p.server.spaces[2].ack_deadline().is_none());
    server_sends(&mut p);
    timers_move_on(&mut p);
}

/// Nor does a challenge that was lost, its next copy held back.
#[test]
fn a_lost_challenge_the_amplification_limit_holds_does_not_spin() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"GET /")));
    arrives_from(&mut p, REBOUND);
    // The server's ACK is out of the way.
    p.server.spaces[2].on_ack_sent(false);
    server_sends(&mut p);
    timers_move_on(&mut p);
}

/// RFC 9000, 8.2.1 and 14.4: a probe is a datagram like others.
#[test]
fn an_mtu_probe_counts_against_the_amplification_limit() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    let got = arrives_from(&mut p, ELSEWHERE);
    let sent = server_sends(&mut p);
    let bytes: usize = sent
        .iter()
        .filter(|(to, _)| *to == at(ELSEWHERE))
        .map(|(_, n)| n)
        .sum();
    assert!(
        bytes <= 3 * got,
        "{bytes} bytes to an address that sent {got} and proved nothing: {sent:?}"
    );
}

#[test]
fn the_answers_to_one_datagram_share_its_amplification_limit() {
    let mut p = addressed_pair();
    let mut payload = Vec::new();
    for i in 0..4u64 {
        fr(&mut payload, 0x1a, &[], &i.to_be_bytes());
    }
    // As `handle_from` leaves them for the frames of a datagram.
    let len = 1 + 8 + 2 + payload.len() + 16;
    p.server.rx_from = Some(at(ELSEWHERE));
    p.server.rx_len = len;
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, 1 << 20, &payload)
        .unwrap();
    p.server.rx_from = None;
    let sent = server_sends(&mut p);
    let bytes: usize = sent
        .iter()
        .filter(|(to, _)| *to == at(ELSEWHERE))
        .map(|(_, n)| n)
        .sum();
    assert!(
        bytes <= 3 * len,
        "{bytes} bytes to an address that sent {len}: {sent:?}"
    );
}

/// One datagram that both asks for an answer and moves the path there: its
/// PATH_RESPONSE and what else goes to the new address share the limit.
#[test]
fn a_challenge_that_moves_the_path_draws_three_times_its_size_and_no_more() {
    let mut p = addressed_pair();
    let mut buf = vec![0; 65536];
    // PATH_CHALLENGE, PING and PADDING: 400 bytes.
    let frames = PathFrames {
        challenge: Some([9; 8]),
        ping: true,
        ..PathFrames::default()
    };
    let t = p
        .client
        .build_path(p.now, &mut buf[..400], frames, None)
        .unwrap();
    assert_eq!(t.len, 400);
    p.server
        .handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], None);
    assert_eq!(p.server.remote_addr(), Some(at(ELSEWHERE)));
    let mut bytes = 0;
    let mut answered = false;
    while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
        if t.to == Some(at(ELSEWHERE)) {
            bytes += t.len;
            // What the client, if it is there, makes of it.
            let mut asked = Challenge::new(p.now, Duration::from_secs(1));
            asked.data = [9; 8];
            asked.on_sent(p.now, true, Duration::from_secs(1));
            p.client.challenge = Some(Box::new(asked));
            p.client
                .handle_from(p.now, at(SERVER_AT), &mut buf[..t.len], t.ecn);
            answered |= p.client.challenge.is_none();
        }
    }
    assert!(
        bytes <= 3 * 400,
        "{bytes} bytes to an address that sent 400 and proved nothing"
    );
    assert!(answered, "the challenge has its answer");
}

#[test]
fn the_path_the_peer_left_is_challenged_too() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, ELSEWHERE);
    let mut sent = Vec::new();
    while !p.server.path_validated() {
        sent.extend(server_sends(&mut p));
        p.now += Duration::from_millis(50);
        p.server.on_timeout(p.now);
    }
    assert!(
        sent.iter().any(|(to, _)| *to == at(CLIENT_AT)),
        "nothing went to the previous address (RFC 9000, 9.3.3): {sent:?}"
    );
}

/// The data of a stream that was reset is not sent again: it does not wait
/// for the acknowledgement of the RESET_STREAM.
#[test]
fn what_a_reset_stream_queued_is_let_go() {
    const KIB: u64 = 1024;
    let mut p = pair(Config {
        send_buffer: 256 * KIB,
        ..Config::default()
    });
    p.run(|_, _| {});
    let mut buf = vec![0; 2048];
    for i in 0..20u64 {
        // A client that never ends a stream and acknowledges nothing.
        let id = StreamId(i << 2);
        let mut payload = Vec::new();
        fr(&mut payload, 0x0a, &[id.0, 5], b"GET /");
        p.server
            .handle_payload(
                p.now,
                SpaceId::Data,
                Kind::Short,
                (1 << 20) + 2 * i,
                &payload,
            )
            .unwrap();
        assert_eq!(p.server.accept_stream(), Some(id));
        p.server.read(id, |_| {});
        // The response fills the send buffer; then the client asks to
        // stop, and the handler goes away: both halves dropped.
        let room = p.server.write_room();
        assert_eq!(room, 256 * KIB, "stream {i}");
        assert!(p.server.write(id, Bytes::from(vec![7; room as usize])));
        let mut payload = Vec::new();
        fr(&mut payload, 0x05, &[id.0, 0x10c], &[]);
        p.server
            .handle_payload(
                p.now,
                SpaceId::Data,
                Kind::Short,
                (1 << 20) + 2 * i + 1,
                &payload,
            )
            .unwrap();
        p.server.stop(id, 0);
        p.server.reset(id, 0);
        while p.server.poll_transmit(p.now, &mut buf).is_some() {}
    }
    let held: u64 = p
        .server
        .streams
        .values()
        .filter_map(|s| s.send.as_ref())
        .map(|s| s.buf.unacked())
        .sum();
    assert!(
        held <= 256 * KIB,
        "{} KiB of {} reset streams held under a send buffer of 256 KiB, {} KiB of it free",
        held / KIB,
        p.server.streams.len(),
        p.server.write_room() / KIB,
    );
}

#[test]
fn early_data_goes_again_after_a_retry() {
    let (_, cc) = early_configs(true);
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
    let id = client.open(Dir::Bi).unwrap();
    client.write(id, Bytes::from_static(b"early"));
    client.finish(id);
    let mut buf = vec![0; 65536];
    let early = |c: &mut Connection, buf: &mut [u8]| {
        let mut early = 0;
        while let Some(n) = c.poll_transmit(now, buf) {
            let mut at = 0;
            while at < n {
                let Ok(h) = packet::parse(&buf[at..n], 8) else {
                    break;
                };
                early += usize::from(h.kind == Kind::ZeroRtt);
                at += h.len;
            }
        }
        early
    };
    assert!(early(&mut client, &mut buf) > 0);
    let token = crate::native::token::TokenKey::random().retry_token(&[127, 0, 0, 1], &cid(7), 100);
    let mut retry = [0; 256];
    let r = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), &token).unwrap();
    client.handle(now, &mut retry[..r]);
    assert!(client.retry_scid.is_some());
    assert!(
        early(&mut client, &mut buf) > 0,
        "the ClientHello went again without the early data (RFC 9000, 17.2.3)"
    );
}

/// RFC 9002, 6.3: a Retry starts congestion control over. The pacer counted
/// the early data in front of it, at the round trip a client starts with, and
/// held the ClientHello back for 26 ms on the shortest path.
#[test]
fn a_retry_gives_the_pacer_its_burst_back() {
    let (_, cc) = early_configs(true);
    let start = Instant::now();
    let name = "localhost".try_into().unwrap();
    let mut client =
        Connection::connect(cc, Config::default(), name, cid(1), cid(7), start).unwrap();
    let id = client.open(Dir::Bi).unwrap();
    client.write(id, vec![7; 100_000].into());
    let mut buf = vec![0; 65536];
    let mut flight = |c: &mut Connection, now| {
        let mut n = 0;
        while c.poll_transmit(now, &mut buf).is_some() {
            n += 1;
        }
        n
    };
    let first = flight(&mut client, start);
    assert_eq!(first, 10, "datagrams of a whole initial window");
    let now = start + Duration::from_micros(400);
    let mut retry = [0; 256];
    let n = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), b"token").unwrap();
    client.handle(now, &mut retry[..n]);
    assert_eq!(client.retry_scid, Some(cid(9)));
    assert_eq!(flight(&mut client, now), first);
}

#[test]
fn a_path_response_that_does_not_fit_yet_waits() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, REBOUND);
    server_sends(&mut p);
    // From the new address, two challenges in one small datagram.
    let mut payload = Vec::new();
    for i in 0..2u64 {
        fr(&mut payload, 0x1a, &[], &i.to_be_bytes());
    }
    p.server.rx_from = Some(at(REBOUND));
    p.server.rx_len = 1 + 8 + 2 + payload.len() + 16;
    p.server.bytes_in += p.server.rx_len as u64;
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, 1 << 20, &payload)
        .unwrap();
    p.server.rx_from = None;
    // The first answer takes the allowance; the second waits for more.
    server_sends(&mut p);
    assert_eq!(p.server.path_response.len(), 1);
    // Our own challenge falls due again, with no more allowance.
    p.now = p.server.challenge.as_ref().unwrap().next_send;
    assert!(server_sends(&mut p).is_empty());
    assert_eq!(
        p.server.path_response.len(),
        1,
        "the answer is gone, unsent"
    );
}

/// A challenge nobody answers goes out no more often than an Initial would
/// (RFC 9000, 8.2.1): not with every probe timeout of a short path for the
/// two seconds and more that validation takes.
#[test]
fn an_unanswered_challenge_goes_out_ever_less_often() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, REBOUND);
    let (pto, began) = (p.server.pto(), p.now);
    let mut sent = Vec::new();
    while p.server.challenge.is_some() {
        // The client is heard from all the while: no limit holds.
        p.server.bytes_in += 10_000;
        let to_it = server_sends(&mut p);
        if to_it.contains(&(at(REBOUND), 1200)) {
            sent.push(p.now - began);
        }
        p.now = p.now.max(p.server.next_timeout().expect("a timer"));
        p.server.on_timeout(p.now);
    }
    // Three in the three timeouts validation takes at least, so that it
    // outlives the loss of one (RFC 9000, 8.2.4).
    assert!(sent.len() >= 3 && sent[2] <= pto * 3, "{pto:?}: {sent:?}");
    assert!(
        sent.windows(2).all(|w| w[1] >= w[0] * 2),
        "{} challenges, one each {pto:?}: {sent:?}",
        sent.len()
    );
}

/// Everything the client had under way is lost, and its probe timeout is
/// long by now. The server, which hears its ACKs from a new address, asks
/// whether it is there: the answer must not wait for the next probe with
/// the congestion window full of what will never be acknowledged. Path
/// validation failed over it, again and again, for as long as the probe
/// took to come. One answer goes, and no more until the next probe.
#[test]
fn a_challenge_is_answered_when_the_window_is_full_of_what_is_lost() {
    let mut p = addressed_pair_with(Config {
        idle_timeout: Duration::ZERO,
        ..Config::default()
    });
    let mut buf = vec![0; 65536];
    let up = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(up, Bytes::from(vec![7; 1 << 20])));
    while p.client.pto_count < 7 {
        while p.client.poll_transmit_to(p.now, &mut buf).is_some() {}
        p.now = p.now.max(p.client.next_timeout().expect("a timer"));
        p.client.on_timeout(p.now);
    }
    while p.client.poll_transmit_to(p.now, &mut buf).is_some() {}
    assert!(p.client.window_full());
    let probe = p.client.next_timeout().unwrap() - p.now;
    assert!(probe > Duration::from_secs(2), "{probe:?}");

    // The network is good again, and the server has something to say.
    let to_client = |p: &mut Pair| {
        let mut buf = vec![0; 65536];
        while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
            p.client
                .handle_from(p.now, at(SERVER_AT), &mut buf[..t.len], t.ecn);
        }
    };
    let down = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(down, Bytes::from_static(b"x")));
    to_client(&mut p);
    p.now += Duration::from_millis(25);
    p.client.on_timeout(p.now);
    arrives_from(&mut p, REBOUND);
    to_client(&mut p);
    let t = p.client.poll_transmit_to(p.now, &mut buf);
    let t = t.expect("an answer to the challenge");
    assert!(t.len >= 1200, "{} bytes", t.len);

    // Whoever asks and acknowledges nothing gets the one.
    let mut again = Vec::new();
    fr(&mut again, 0x1a, &[], &[9; 8]);
    let pn = p.client.spaces[2].largest_received().unwrap() + 50;
    let mut more = vec![0; 65536];
    p.client
        .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &again)
        .unwrap();
    while let Some(t) = p.client.poll_transmit_to(p.now, &mut more) {
        assert!(t.len < 100, "{} bytes more", t.len);
    }

    p.server
        .handle_from(p.now, at(REBOUND), &mut buf[..t.len], t.ecn);
    assert!(p.server.path_validated());
    // Its acknowledgement shows what was lost: the upload goes on.
    p.now += Duration::from_millis(25);
    p.server.on_timeout(p.now);
    to_client(&mut p);
    assert_eq!(p.client.pto_count, 0);
    let t = p.client.poll_transmit_to(p.now, &mut buf);
    assert!(t.is_some_and(|t| t.len > 1000), "the upload still waits");
}

/// A stream whose last bytes leave no room in their packet keeps its turn
/// for the next one. If there is none before all is acknowledged, the stream
/// goes, and its place in the queue with it.
#[test]
fn a_stream_that_is_over_waits_in_no_queue() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    for n in 1..1500 {
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from(vec![7; n])) && p.client.finish(id));
        p.run(|c, s| {
            while s.accept_stream().is_some() {}
            s.read(id, |_| {});
            let gone = c.streams.is_empty();
            assert!(!gone || c.send_queue.is_empty(), "{n} bytes: still queued");
        });
        assert!(p.client.streams.is_empty(), "{n} bytes: not over");
    }
}

/// A queue of small writes is walked once as it is sent, not once for each
/// frame: in 16,384 frames it takes some 30 times as long as in one, and
/// would take some 4,000 times as long.
#[test]
fn a_queue_of_small_writes_is_walked_once() {
    let took = |frames: usize| {
        let mut b = crate::native::stream::SendBuf::default();
        for _ in 0..1 << 14 {
            b.push(Bytes::from(vec![7; 64]));
        }
        let start = Instant::now();
        let mut n = 0;
        while let Some(r) = b.next_range((1 << 20) / frames as u64, u64::MAX) {
            n += b.slices(r).map(<[u8]>::len).sum::<usize>();
        }
        assert_eq!(n, 1 << 20);
        start.elapsed()
    };
    // The shortest of several runs, in turns: one may lose its CPU in the
    // middle.
    let runs = (0..5).map(|_| (took(1), took(1 << 14)));
    let (one, many) = runs
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
        .expect("five runs");
    assert!(many < one * 600, "{one:?} in one frame, {many:?} in 16,384");
}

/// A writer without room hears of it once there is some, and once.
#[test]
fn a_writer_hears_of_room_once_and_when_there_is_some() {
    let mut p = pair(Config {
        send_buffer: 2_000,
        ..Config::default()
    });
    p.run(|_, _| {});
    let id = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(id, Bytes::from(vec![7; 20_000])));
    events(&mut p.client);
    p.client.want_room();
    let mut seen = Vec::new();
    p.run(|c, _| {
        if events(c).contains(&Event::WriteRoom) {
            seen.push(c.buffered);
        }
    });
    assert!(matches!(seen[..], [n] if n < 2_000), "{seen:?}");
}

/// A stream whose FIN comes in a frame of its own, read as the driver
/// reads (`read_chunk`, then `is_finished`): the stream goes, and the
/// peer gets its credit back.
#[test]
fn a_stream_that_ends_with_a_fin_alone_is_let_go() {
    let mut p = pair(Config {
        max_streams_uni: 4,
        ..Config::default()
    });
    p.run(|_, _| {});
    for n in 0..20 {
        let id = p.client.open(Dir::Uni).unwrap_or_else(|| {
            panic!("stream {n}: no credit, the server holds {:?}", {
                p.server.streams.keys().collect::<Vec<_>>()
            })
        });
        p.client.write(id, Bytes::from_static(b"body"));
        p.run(|_, _| {});
        while p.server.accept_stream().is_some() {}
        assert_eq!(p.server.read_chunk(id).as_deref(), Some(&b"body"[..]));
        // The end, later.
        p.client.finish(id);
        p.run(|_, _| {});
        assert!(p.server.read_chunk(id).is_none());
        assert!(p.server.is_finished(id));
        p.run(|_, _| {});
    }
}

/// Room under the connection's send buffer that comes back with a reset,
/// not with an acknowledgement, is told to the writers that wait for it.
#[test]
fn room_that_a_stop_or_a_reset_frees_is_told() {
    for stop in [false, true] {
        let mut p = pair(Config {
            conn_window: 64 * 1024,
            stream_window: 64 * 1024,
            send_buffer: 64 * 1024,
            ..Config::default()
        });
        p.run(|_, _| {});
        // The peer reads nothing of the first stream: its connection
        // window is full, everything sent is acknowledged.
        let first = p.client.open(Dir::Uni).unwrap();
        p.client.write(first, Bytes::from(vec![1; 64 * 1024]));
        p.run(|_, _| {});
        // The second one fills the send buffer, nothing of it goes out.
        let second = p.client.open(Dir::Bi).unwrap();
        p.client.write(second, Bytes::from(vec![2; 64 * 1024]));
        p.run(|_, _| {});
        // A writer waits for room, as the driver does.
        assert_eq!(p.client.write_room(), 0);
        p.client.want_room();
        events(&mut p.client);
        if stop {
            // The peer cancels the second (it knows it from its number).
            p.server.open_remote(second, 0).unwrap();
            p.server.stop(second, 0x10c);
        } else {
            p.client.reset(second, 0x10c);
        }
        p.run(|_, _| {});
        assert_eq!(p.client.write_room(), 64 * 1024);
        let evs = events(&mut p.client);
        assert!(
            evs.contains(&Event::WriteRoom),
            "stop {stop}: room, and the writer sleeps on: {evs:?}"
        );
    }
}

/// The client has the whole answer, its end included, and says in one
/// packet that it got it and that it wants no more: what was delivered
/// stays delivered (RFC 9000, 3.1 and 3.3: "Data Recvd" is terminal, and
/// no RESET_STREAM leaves it).
#[test]
fn a_stop_after_the_last_acknowledgement_changes_nothing() {
    let answered = || {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        // The client goes on uploading, so the stream stays.
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"upload")));
        p.run(|_, _| {});
        assert_eq!(p.server.accept_stream(), Some(id));
        assert!(p.server.write(id, Bytes::from_static(b"answer")));
        assert!(p.server.finish(id));
        p.run(|_, _| {});
        assert!(p.server.send_done(id) && p.server.flushed());
        events(&mut p.server);
        (p, id)
    };
    // STOP_SENDING from the client, in a packet of its own.
    let (mut p, id) = answered();
    let mut stop = Vec::new();
    fr(&mut stop, 0x05, &[id.0, 7], &[]);
    let pn = p.server.spaces[2].largest_received().unwrap() + 1;
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &stop)
        .unwrap();
    // The application lets go of a stream it knows was acknowledged.
    let (mut q, id2) = answered();
    q.server.reset(id2, 7);
    for (what, c, id) in [
        ("STOP_SENDING", &mut p.server, id),
        ("reset()", &mut q.server, id2),
    ] {
        let after = (
            c.send_done(id),
            c.flushed(),
            c.stop_requested(id),
            c.resets_due.clone(),
            events(c),
        );
        assert_eq!(
            after,
            (true, true, None, vec![], vec![]),
            "{what}: (over, all flushed, stopped with, RESET_STREAMs due, events)"
        );
    }
}

/// A peer sends past the connection's window on a stream whose own window
/// is as large, and the application then reads all that came: the
/// connection closes with FLOW_CONTROL_ERROR, and nothing else happens.
#[test]
fn reading_what_came_past_the_connection_window_does_not_panic() {
    let mut p = pair(Config {
        stream_window: 65_536,
        conn_window: 65_536,
        ..Config::default()
    });
    p.run(|_, _| {});
    let mut pn = p.server.spaces[2].largest_received().unwrap();
    let mut send = |p: &mut Pair, id: StreamId, at: usize, len: usize| {
        pn += 1;
        let mut d = Vec::new();
        // STREAM with an offset and a length.
        fr(&mut d, 0x0e, &[id.0, at as u64, len as u64], &vec![7; len]);
        let r = p
            .server
            .handle_payload(p.now, SpaceId::Data, Kind::Short, pn, &d);
        if let Err(e) = r {
            p.server.fail(p.now, e);
        }
    };
    let [a, b] = [0, 1].map(|n| StreamId::new(Initiator::Client, Dir::Uni, n));
    send(&mut p, a, 0, 4096);
    assert_eq!(p.server.read_chunk(a).map(|c| c.len()), Some(4096));
    for i in 0..59 {
        send(&mut p, b, i * 1024, 1024);
    }
    assert!(!p.server.is_closing());
    send(&mut p, b, 60_416, 1200);
    assert!(
        matches!(
            events(&mut p.server)[..],
            [
                ..,
                Event::Closed(Closed::Local {
                    code: code::FLOW_CONTROL_ERROR,
                    ..
                })
            ]
        ),
        "the limit holds"
    );
    // What the driver's `read` does, whether the connection is lost or not.
    let read = p.server.read_chunk(b).map(|c| c.len());
    assert!(matches!(read, None | Some(60_416 | 61_616)), "{read:?}");
}

/// quinn-proto writes an ACK behind the other frames of its packet, a
/// STOP_SENDING among them: a client that has the whole answer and wants
/// no more of it did not cut it off. One that does not have it did.
#[test]
fn a_stop_in_front_of_the_ack_of_everything_cuts_nothing_off() {
    for has_it in [true, false] {
        let mut p = pair(Config::default());
        p.run(|_, _| {});
        let id = p.client.open(Dir::Bi).unwrap();
        p.client.write(id, Bytes::from_static(b"ask"));
        p.run(|_, s| while s.accept_stream().is_some() {});
        events(&mut p.server);
        p.server.write(id, Bytes::from_static(b"answer"));
        p.server.finish(id);
        let mut buf = vec![0; 65536];
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            if has_it {
                p.client.handle(p.now, &mut buf[..n]);
            }
        }
        let mut payload = Vec::new();
        fr(&mut payload, 0x05, &[id.0, 7], &[]);
        let ranges: Vec<_> = p.client.spaces[2].ack_frame(p.now).0.collect();
        let (n, _) = frame::write_ack(&mut buf, &ranges, 0, None).unwrap();
        payload.extend_from_slice(&buf[..n]);
        p.server
            .handle_payload(p.now, SpaceId::Data, Kind::Short, 1_000, &payload)
            .unwrap();
        let stopped = events(&mut p.server).contains(&Event::StreamStopped(id, 7));
        assert_eq!(stopped, !has_it);
        assert_eq!(p.server.stop_requested(id), (!has_it).then_some(7));
        assert_eq!(p.server.send_done(id), has_it);
    }
}

/// A STOP_SENDING and then the CONNECTION_CLOSE in one packet: the writer
/// still learns what the peer stopped it with, as on quinn-proto.
#[test]
fn a_stop_in_front_of_a_connection_close_is_told() {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    let id = p.client.open(Dir::Bi).unwrap();
    p.client.write(id, Bytes::from_static(b"ask"));
    p.run(|_, s| while s.accept_stream().is_some() {});
    p.server.write(id, Bytes::from_static(b"answer"));
    events(&mut p.server);
    let mut payload = Vec::new();
    fr(&mut payload, 0x05, &[id.0, 0x10c], &[]);
    // CONNECTION_CLOSE of the application's, without a reason.
    fr(&mut payload, 0x1d, &[0x100, 0], &[]);
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, 1_000, &payload)
        .unwrap();
    let seen = events(&mut p.server);
    assert!(
        matches!(
            seen[..],
            [Event::StreamStopped(i, 0x10c), Event::Closed(_)] if i == id
        ),
        "{seen:?}"
    );
    assert_eq!(p.server.stop_requested(id), Some(0x10c));
}

/// A read that finds nothing says nothing about the window: with one of a
/// few bytes, it counted as due already, and the byte read next never made
/// it so. The writer waited for ever.
#[test]
fn a_window_of_one_byte_opens_after_a_read_that_found_nothing() {
    let config = Config {
        stream_window: 1,
        conn_window: 2,
        ..Config::default()
    };
    let mut p = pair(config);
    p.run(|_, _| {});
    let id = p.server.open(Dir::Bi).unwrap();
    assert!(p.server.write(id, Bytes::from_static(b"1")));
    p.run(|_, _| {});
    assert_eq!(p.server.read_chunk(id), None);
    for n in 0..5 {
        assert_eq!(p.client.stream_credit(id), Some(1), "after {n} bytes");
        assert!(p.client.write(id, Bytes::from_static(b"2")));
        p.run(|_, _| {});
        assert_eq!(p.server.read_chunk(id).as_deref(), Some(&b"2"[..]));
        assert_eq!(p.server.read_chunk(id), None);
        p.run(|_, _| {});
    }
    assert_eq!(p.server.flow.recv_max, 7);
    assert!(!p.server.flow.max_data_due);
}

/// What an application never reads of a stream it lets go gives its place in
/// the connection's window back, or the window shrinks for good (RFC 9000,
/// 4.1).
#[test]
fn a_stream_let_go_unread_gives_the_window_back() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, Bytes::from(vec![0; 10_000]));
    p.run(|_, _| {});
    assert_eq!(p.server.accept_stream(), Some(id));
    let read = p.server.flow.consumed;
    assert!(p.client.reset(id, 7));
    p.run(|_, _| {});
    // A look at the stream does not take the reset from its reader.
    assert_eq!(p.server.read_chunk(id), None);
    assert_eq!(p.server.take_reset(id), Some(7));
    p.run(|_, _| {});
    assert!(p.server.streams.is_empty());
    assert_eq!(p.server.flow.consumed, read + 10_000);
}

/// A stream whose peer asked to stop, and whose RESET_STREAM is acknowledged,
/// is kept for its writer; it goes when the writer finishes it.
#[test]
fn a_stopped_stream_goes_with_its_writer() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, Bytes::from(vec![0; 10_000]));
    p.run(|_, _| {});
    assert!(p.server.stop(id, 9));
    p.run(|_, _| {});
    assert_eq!(p.client.stop_requested(id), Some(9));
    assert!(!p.client.finish(id));
    assert!(p.client.streams.is_empty());
}

/// So does a stream stopped with bytes unread, and one stopped at its end
/// is gone.
#[test]
fn a_stop_gives_the_window_back() {
    for finished in [false, true] {
        let mut p = addressed_pair();
        let id = p.client.open(Dir::Uni).unwrap();
        p.client.write(id, Bytes::from(vec![0; 10_000]));
        if finished {
            p.client.finish(id);
        }
        p.run(|_, _| {});
        assert_eq!(p.server.accept_stream(), Some(id));
        let read = p.server.flow.consumed;
        assert!(p.server.stop(id, 9));
        assert_eq!(p.server.flow.consumed, read + 10_000);
        assert_eq!(p.server.streams.is_empty(), finished);
        // Once, and not again with the reset that answers.
        p.run(|_, _| {});
        assert_eq!(p.server.flow.consumed, read + 10_000);
        assert!(p.server.streams.is_empty());
    }
}

/// And one stopped at a hole that nothing will fill, its end being known.
#[test]
fn a_stop_at_a_hole_gives_the_window_back() {
    let mut p = addressed_pair();
    let read = p.server.flow.consumed;
    let mut last = Vec::new();
    fr(&mut last, 0x0f, &[2, 100, 1], b"x");
    p.server
        .handle_payload(p.now, SpaceId::Data, Kind::Short, 0, &last)
        .unwrap();
    let id = p.server.accept_stream().unwrap();
    assert!(p.server.stop(id, 9));
    assert!(p.server.streams.is_empty());
    assert_eq!(p.server.flow.consumed, read + 101);
}

/// All that is sent counts against what an address not proven may get
/// (RFC 9000, 8.1): the handshake, MTU probes, and the closes that answer
/// what comes behind a close.
#[test]
fn every_byte_sent_is_counted() {
    let mut p = pair(Config::default());
    let mut buf = vec![0; 65536];
    let (mut sent, mut largest) = (0, 0);
    for round in 0..200 {
        if round == 100 {
            assert!(p.server.is_established());
            p.server.close(p.now, 1, b"");
        }
        if let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            sent += n as u64;
            largest = largest.max(n);
            if round < 100 {
                p.client.handle(p.now, &mut buf[..n]);
            }
        }
        if round > 100 {
            p.server.handle(p.now, &mut [0x40; 50]);
        }
    }
    assert!(largest > MIN_INITIAL, "an MTU probe was among them");
    assert_eq!(p.server.bytes_out, sent);
}

/// An answer that goes with a challenge of ours has gone.
#[test]
fn a_response_goes_once_with_a_challenge() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, REBOUND);
    p.server.path_response.push_back([7; 8]);
    let sent = p.server.challenge.as_ref().unwrap().next_send;
    let mut buf = vec![0; 65536];
    assert!(p.server.poll_transmit_to(p.now, &mut buf).is_some());
    assert_ne!(p.server.challenge.as_ref().unwrap().next_send, sent);
    assert!(p.server.path_response.is_empty());
}
