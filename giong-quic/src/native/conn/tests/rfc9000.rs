//! What RFC 9000, RFC 8999 and RFC 9287 require of an endpoint, one
//! requirement after the other in the order of the text, where no other
//! test would notice it broken. A broken peer is played by the other
//! connection of the pair, by frames handed in as if authenticated, or by
//! a datagram made by hand.

use super::*;
use crate::native::varint;

const REBOUND: &str = "198.51.100.7:61000";
const ELSEWHERE: &str = "203.0.113.9:4433";

fn v(out: &mut Vec<u8>, value: u64) {
    let mut b = [0; 8];
    let n = varint::encode(value, &mut b).expect("a varint");
    out.extend_from_slice(&b[..n]);
}

/// A frame of type `ty` with varint fields `fields` and then `bytes`.
pub(super) fn fr(ty: u64, fields: &[u64], bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    v(&mut out, ty);
    for &f in fields {
        v(&mut out, f);
    }
    out.extend_from_slice(bytes);
    out
}

/// Packet numbers for packets made here, above anything a pair sent.
pub(super) const PN: u64 = 1 << 20;

/// An established pair.
fn up() -> Pair {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    assert!(p.client.is_established() && p.server.is_established());
    events(&mut p.client);
    events(&mut p.server);
    p
}

/// `payload` as the frames of an authenticated packet of `kind`; the error
/// the connection closed with, if it did.
pub(super) fn takes(
    c: &mut Connection,
    now: Instant,
    kind: Kind,
    pn: u64,
    payload: &[u8],
) -> Option<u64> {
    let space = match kind {
        Kind::Initial => SpaceId::Initial,
        Kind::Handshake => SpaceId::Handshake,
        _ => SpaceId::Data,
    };
    if let Err(e) = c.handle_payload(now, space, kind, pn, payload) {
        c.fail(now, e);
    }
    c.close.as_ref().map(|c| c.code)
}

/// The Destination Connection ID of a 1-RTT packet to a peer whose IDs are
/// eight bytes long.
fn dcid_of(datagram: &[u8]) -> ConnectionId {
    ConnectionId::new(packet::parse(datagram, 8).unwrap().dcid).unwrap()
}

/// The frames of the 1-RTT packet `datagram` as `to` reads them, each by its
/// type and its bytes.
pub(super) fn frames_for(to: &Connection, datagram: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let mut d = datagram.to_vec();
    let h = packet::parse(datagram, to.local_cid.len()).unwrap();
    assert_eq!(h.kind, Kind::Short);
    let keys = to.keys[2].as_ref().unwrap().remote();
    let largest = to.spaces[2].largest_received();
    let (_, range) = packet::open(&mut d, &h, keys.0, keys.1, largest).unwrap();
    let mut rest = &d[range];
    let mut out = Vec::new();
    while !rest.is_empty() {
        let (f, n) = frame::parse(rest).unwrap();
        out.push((f.ty(), rest[..n].to_vec()));
        rest = &rest[n..];
    }
    out
}

// ------------------------------------------------- 8.2, path validation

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
    t.len
}

/// What the server sends now, by destination, not delivered.
fn server_sends(p: &mut Pair) -> Vec<(SocketAddr, Vec<u8>)> {
    let mut buf = vec![0; 65536];
    let mut out = Vec::new();
    while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
        out.push((t.to.unwrap(), buf[..t.len].to_vec()));
    }
    out
}

/// The data of the PATH_CHALLENGE in `datagram`, if there is one.
fn challenge_in(to: &Connection, datagram: &[u8]) -> Option<[u8; 8]> {
    let frames = frames_for(to, datagram);
    let mut found = frames.iter().filter(|(ty, _)| *ty == 0x1a);
    let data = found.next().map(|(_, b)| b[1..].try_into().unwrap());
    assert!(found.next().is_none(), "two challenges in a packet");
    data
}

/// RFC 9000, 8.2.1 and 8.2.3: a small datagram moves the path, and three
/// times its size leaves no room for a challenge of 1,200 bytes. The answer
/// to the short one proves the address, not that the path carries what QUIC
/// needs: another must go, in 1,200 bytes.
#[test]
fn a_path_validated_by_a_short_challenge_is_challenged_again_in_full() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    let got = arrives_from(&mut p, ELSEWHERE);
    assert!(3 * got < MIN_INITIAL, "{got} bytes");
    let mut challenges = Vec::new();
    let mut buf = vec![0; 65536];
    for _ in 0..200 {
        for (to, mut d) in server_sends(&mut p) {
            if to == at(ELSEWHERE) {
                if challenge_in(&p.client, &d).is_some() {
                    challenges.push(d.len());
                }
                p.client.handle_from(p.now, at(SERVER_AT), &mut d, None);
            }
        }
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            p.server
                .handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], t.ecn);
        }
        p.now += Duration::from_millis(20);
        p.client.on_timeout(p.now);
        p.server.on_timeout(p.now);
    }
    assert!(challenges[0] < MIN_INITIAL, "{challenges:?}");
    assert!(
        challenges.iter().any(|&n| n >= MIN_INITIAL),
        "the path was only ever asked with {challenges:?} bytes"
    );
    assert!(challenges.len() <= 3, "{challenges:?}");
    // It carries them: the server stays there.
    assert_eq!(p.server.remote_addr(), Some(at(ELSEWHERE)));
    assert_eq!(p.server.validated_addr(), Some(at(ELSEWHERE)));
    assert!(p.server.path_validated() && p.server.prev_path.is_none());
}

/// RFC 9000, 13.2.1: what moves the path is acknowledged with the first
/// challenge there, though that takes all that three times its size allows.
/// A client whose window is full may say nothing before, not even answer.
#[test]
fn a_challenge_that_takes_the_whole_limit_brings_the_ack_along() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    let got = arrives_from(&mut p, ELSEWHERE);
    assert!(3 * got < MIN_INITIAL, "{got} bytes");
    let mut out = Vec::new();
    for _ in 0..10 {
        out.extend(server_sends(&mut p));
        p.now += Duration::from_millis(10);
        p.server.on_timeout(p.now);
    }
    out.retain(|(to, _)| *to == at(ELSEWHERE));
    assert!(challenge_in(&p.client, &out[0].1).is_some());
    for (_, mut d) in out {
        p.client.handle_from(p.now, at(SERVER_AT), &mut d, None);
    }
    assert_eq!(p.client.in_flight, 0, "nothing was acknowledged");
}

/// The same where the path does not carry 1,200 bytes: the address is the
/// client's, and may be sent more than three times what came from it, but
/// the connection cannot stay there (RFC 9000, 14).
#[test]
fn a_path_too_narrow_for_quic_is_left_though_its_address_is_proven() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, ELSEWHERE);
    let mut buf = vec![0; 65536];
    let start = p.now;
    let mut proven = false;
    while p.now - start < Duration::from_secs(10) {
        for (to, mut d) in server_sends(&mut p) {
            if to == at(ELSEWHERE) && d.len() < MIN_INITIAL {
                p.client.handle_from(p.now, at(SERVER_AT), &mut d, None);
            }
        }
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            // Its answer, and nothing after.
            if !proven {
                p.server
                    .handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], t.ecn);
            }
        }
        proven |= p.server.validated;
        p.now += Duration::from_millis(20);
        p.server.on_timeout(p.now);
    }
    assert!(proven, "the short challenge was answered");
    assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
}

/// RFC 9000, 9.3.2: what a connection falls back to is the last address
/// validated in full. One proven by a short challenge alone may not carry
/// 1,200 bytes, and is not it.
#[test]
fn a_path_proven_only_in_short_is_none_to_fall_back_to() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, ELSEWHERE);
    let mut buf = vec![0; 65536];
    for (to, mut d) in server_sends(&mut p) {
        if to == at(ELSEWHERE) {
            assert!(d.len() < MIN_INITIAL);
            p.client.handle_from(p.now, at(SERVER_AT), &mut d, None);
        }
    }
    while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
        p.server
            .handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], t.ecn);
    }
    assert!(p.server.path_validated() && p.server.challenge.is_some());
    // The address is the client's, and the application may know it.
    assert_eq!(p.server.validated_addr(), Some(at(ELSEWHERE)));
    // On to a third address, from where nothing comes back.
    assert!(p.client.write(id, Bytes::from_static(b"y")));
    arrives_from(&mut p, "192.0.2.200:777");
    while p.server.remote_addr() == Some(at("192.0.2.200:777")) {
        server_sends(&mut p);
        p.now = p.now.max(p.server.next_timeout().expect("a timer"));
        p.server.on_timeout(p.now);
    }
    assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
}

/// RFC 9000, 8.2.1 and 13.3: each PATH_CHALLENGE has data of its own, and
/// they do not come more often than Initial packets would, which double
/// their distance each time.
#[test]
fn each_path_challenge_has_new_data_and_they_grow_apart() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, REBOUND);
    // The client goes on sending, so the limit of three times what came is
    // out of the way; it hears nothing.
    p.server.bytes_in += 1 << 30;
    let mut seen: Vec<(Instant, [u8; 8])> = Vec::new();
    while p.server.remote_addr() == Some(at(REBOUND)) {
        for (to, d) in server_sends(&mut p) {
            if let Some(data) = challenge_in(&p.client, &d).filter(|_| to == at(REBOUND)) {
                seen.push((p.now, data));
            }
        }
        p.now = p.now.max(p.server.next_timeout().expect("a timer"));
        p.server.on_timeout(p.now);
    }
    assert!(seen.len() >= 3, "{} challenges", seen.len());
    for (i, (_, data)) in seen.iter().enumerate() {
        assert!(
            seen[..i].iter().all(|(_, d)| d != data),
            "challenge {i} of {} repeats the data of one before",
            seen.len()
        );
    }
    let gaps: Vec<Duration> = seen.windows(2).map(|w| w[1].0 - w[0].0).collect();
    for w in gaps.windows(3) {
        assert!(w[2] >= w[0] * 2, "sent after {gaps:?}");
    }
}

/// The answer to any of the last few challenges validates the path: with a
/// round trip longer than the first timeout, it is never the last one's.
#[test]
fn the_answer_to_an_earlier_challenge_validates_the_path() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, REBOUND);
    p.server.bytes_in += 1 << 30;
    let mut seen = Vec::new();
    while seen.len() < 3 {
        for (_, d) in server_sends(&mut p) {
            seen.extend(challenge_in(&p.client, &d));
        }
        p.now = p.now.max(p.server.next_timeout().expect("a timer"));
        p.server.on_timeout(p.now);
    }
    // Data never sent does nothing.
    let now = p.now;
    let wrong = fr(0x1b, &[], &[0; 8]);
    assert_eq!(takes(&mut p.server, now, Kind::Short, PN, &wrong), None);
    assert!(!p.server.path_validated());
    // The first went to the new address or, behind it, to the old one.
    for (i, data) in seen[..2].iter().enumerate() {
        let answer = fr(0x1b, &[], data);
        let pn = PN + 1 + i as u64;
        assert_eq!(takes(&mut p.server, now, Kind::Short, pn, &answer), None);
    }
    assert!(p.server.path_validated());
}

/// RFC 9000, 8.2.2: the answer to a challenge may come on another path than
/// the challenge went.
#[test]
fn a_path_response_from_another_address_validates_the_path() {
    let mut p = addressed_pair();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from(vec![7; 1_000])));
    arrives_from(&mut p, ELSEWHERE);
    let sent = server_sends(&mut p);
    let data = sent
        .iter()
        .filter(|(to, _)| *to == at(ELSEWHERE))
        .find_map(|(_, d)| challenge_in(&p.client, d))
        .expect("a challenge");
    let frames = PathFrames {
        response: Some(data),
        ..PathFrames::default()
    };
    let mut buf = vec![0; 65536];
    let t = p
        .client
        .build_path(p.now, &mut buf[..MIN_INITIAL], frames, None)
        .unwrap();
    p.server
        .handle_from(p.now, at(REBOUND), &mut buf[..t.len], None);
    assert_eq!(p.server.remote_addr(), Some(at(ELSEWHERE)));
    assert!(p.server.path_validated() && p.server.challenge.is_none());
}

/// RFC 9000, 9.3.3: a client answers a challenge on the path in use with
/// more than a probe, which brings back a server that followed a copy of one
/// of its packets elsewhere.
#[test]
fn a_challenge_on_the_path_in_use_is_answered_with_more_than_a_probe() {
    let mut p = addressed_pair();
    let ask = fr(0x1a, &[], &[5; 8]);
    let now = p.now;
    assert_eq!(takes(&mut p.client, now, Kind::Short, PN, &ask), None);
    let mut buf = vec![0; 65536];
    let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
    let types: Vec<u64> = frames_for(&p.server, &buf[..t.len])
        .iter()
        .map(|(ty, _)| *ty)
        .collect();
    assert!(types.contains(&0x1b), "{types:x?}");
    // Not PADDING, PATH_CHALLENGE, PATH_RESPONSE or NEW_CONNECTION_ID.
    assert!(
        types
            .iter()
            .any(|ty| ![0x00, 0x18, 0x1a, 0x1b].contains(ty)),
        "only a probe: {types:x?}"
    );
}

/// RFC 9000, 8.2.4: a new path has three PTOs of a round trip nobody knows
/// yet to answer in, about three seconds, however short the round trip of
/// the one before was.
#[test]
fn a_new_path_has_three_initial_ptos_to_answer() {
    // A new port, which keeps what was learned, and a new network.
    for to in [REBOUND, ELSEWHERE] {
        let mut p = addressed_pair();
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        assert!(p.server.pto() < Duration::from_millis(500));
        arrives_from(&mut p, to);
        let start = p.now;
        while p.server.remote_addr() == Some(at(to)) {
            server_sends(&mut p);
            p.now = p.now.max(p.server.next_timeout().expect("a timer"));
            p.server.on_timeout(p.now);
        }
        let took = p.now - start;
        let want = Duration::from_millis(3 * 999)..Duration::from_millis(3 * 1_100);
        assert!(want.contains(&took), "{to} was given up after {took:?}");
    }
}

// ----------------------------------------------- 9.5, connection IDs

/// RFC 9000, 9.5: a connection ID is used towards one address. The answer to
/// a probe from another goes to an ID the client's own path has not seen,
/// and the server stays with that one if the client moves there.
#[test]
fn a_probe_is_answered_to_an_id_of_its_own() {
    let mut p = addressed_pair();
    let in_use = p.server.remote_cid;
    assert!(p.client.migrate(p.now));
    let mut buf = vec![0; 65536];
    let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
    p.server
        .handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], t.ecn);
    assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
    let sent = server_sends(&mut p);
    let ids: Vec<_> = sent
        .iter()
        .filter(|(to, _)| *to == at(ELSEWHERE))
        .map(|(_, d)| dcid_of(d))
        .collect();
    assert_eq!(ids.len(), 1);
    assert_ne!(ids[0], in_use, "the ID links the two paths");
    assert_eq!(p.server.remote_cid, in_use, "nothing moved");
    // The client moves there for good.
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, ELSEWHERE);
    for (to, d) in server_sends(&mut p) {
        let want = if to == at(ELSEWHERE) { ids[0] } else { in_use };
        assert_eq!(dcid_of(&d), want, "to {to}");
    }
}

/// A probe to the ID already in use says that the network, not the client,
/// changed the address: the ID in use may answer (RFC 9000, 9.5), and a
/// packet copied from anywhere costs no spare one.
#[test]
fn a_probe_to_the_id_in_use_is_answered_to_the_id_in_use() {
    let mut p = addressed_pair();
    let in_use = p.server.remote_cid;
    let frames = PathFrames {
        challenge: Some([9; 8]),
        ..PathFrames::default()
    };
    let mut buf = vec![0; 65536];
    let t = p
        .client
        .build_path(p.now, &mut buf[..1200], frames, None)
        .unwrap();
    p.server
        .handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], None);
    let sent = server_sends(&mut p);
    let (to, d) = &sent[0];
    assert_eq!((*to, dcid_of(d)), (at(ELSEWHERE), in_use));
}

/// A probe of the client's from `from`, to an ID the server has not seen in
/// use. Returns the ID the server answers to, there.
fn probed_from(p: &mut Pair, from: &str) -> ConnectionId {
    let spare = p.client.remote_cids.after(p.client.remote_seq);
    let frames = PathFrames {
        challenge: Some([9; 8]),
        dcid: spare.map(|(_, c)| c),
        ..PathFrames::default()
    };
    let mut buf = vec![0; 65536];
    let t = p
        .client
        .build_path(p.now, &mut buf[..MIN_INITIAL], frames, None)
        .unwrap();
    p.server
        .handle_from(p.now, at(from), &mut buf[..t.len], None);
    let sent = server_sends(p);
    let ids: Vec<_> = sent
        .iter()
        .filter(|(to, _)| *to == at(from))
        .map(|(_, d)| dcid_of(d))
        .collect();
    assert_eq!(ids.len(), 1, "one answer to {from}");
    ids[0]
}

/// The client moves to `to` on purpose, with a new ID of the server's.
/// Returns the ID the server sends to, there.
fn moved_to(p: &mut Pair, to: &str) -> ConnectionId {
    assert!(p.client.switch_remote_cid(None));
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(p, to);
    let sent = server_sends(p);
    let there = sent.iter().find(|(a, _)| *a == at(to));
    dcid_of(&there.expect("a challenge").1)
}

/// RFC 9000, 9.5: probes from two addresses are answered to two IDs, and a
/// client that then moves to a third gets one neither has seen; one that
/// moves to where it probed keeps the one of that address.
#[test]
fn an_id_seen_at_a_probed_address_is_used_at_no_other() {
    let mut p = addressed_pair();
    let in_use = p.server.remote_cid;
    let b = probed_from(&mut p, ELSEWHERE);
    let c = probed_from(&mut p, REBOUND);
    assert_ne!(b, in_use);
    assert_ne!(c, in_use);
    assert_ne!(b, c, "one ID for two probed addresses");
    assert_eq!(probed_from(&mut p, ELSEWHERE), b, "asked again");
    let d = moved_to(&mut p, "192.0.2.200:777");
    assert!(![in_use, b, c].contains(&d), "{d:?} was seen elsewhere");
    // What is behind it is let go of: the client gives new ones for them.
    assert_eq!(p.server.remote_cids.len(), 1);

    let mut p = addressed_pair();
    let b = probed_from(&mut p, ELSEWHERE);
    let c = probed_from(&mut p, REBOUND);
    assert_eq!(moved_to(&mut p, REBOUND), c);
    assert_ne!(b, c);
}

/// The same for the way back: what the server sends to the old address once
/// the new one failed goes to an ID the new one has not seen.
#[test]
fn the_way_back_from_a_failed_path_has_an_id_of_its_own() {
    let mut p = addressed_pair();
    let there = moved_to(&mut p, ELSEWHERE);
    while p.server.remote_addr() == Some(at(ELSEWHERE)) {
        p.now = p.now.max(p.server.next_timeout().expect("a timer"));
        p.server.on_timeout(p.now);
        server_sends(&mut p);
    }
    assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
    let back = p.server.remote_cid;
    assert_ne!(back, there, "the ID links the two paths");
    // The client is there after all, and has not changed its own ID since.
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"x")));
    arrives_from(&mut p, ELSEWHERE);
    for (to, d) in server_sends(&mut p) {
        if to == at(ELSEWHERE) {
            assert_ne!(dcid_of(&d), back, "the ID links the two paths");
        }
    }
}

/// RFC 9000, 21.5.6: who can send with the address of a client does not have
/// the server send to its own machine. Between loopback addresses, and away
/// from them, a client moves as anywhere.
#[test]
fn a_client_from_elsewhere_does_not_move_to_a_loopback_address() {
    let (near, far) = ("127.0.0.1:53", CLIENT_AT);
    for (from, to, follows) in [
        (far, near, false),
        (far, "[::1]:53", false),
        (far, "[::ffff:127.0.0.1]:53", false),
        (near, "[::1]:4433", true),
        (near, far, true),
    ] {
        let mut p = addressed_pair();
        p.server.remote = Some(at(from));
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        let mut buf = vec![0; 65536];
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        p.server.handle_from(p.now, at(to), &mut buf[..t.len], None);
        let there = server_sends(&mut p).iter().any(|(sent, _)| *sent == at(to));
        let moved = p.server.remote_addr() == Some(at(to));
        assert_eq!((moved, there), (follows, follows), "{from} to {to}");
    }
}

/// A client that began on a loopback address is there until another is
/// proven, as anyone's: it is heard from there, and followed back.
#[test]
fn a_client_goes_back_to_the_loopback_address_it_has_proven() {
    for home in ["127.0.0.1:53", CLIENT_AT] {
        let mut p = addressed_pair();
        p.server.remote = Some(at(home));
        for from in [ELSEWHERE, home] {
            let id = p.client.open(Dir::Uni).unwrap();
            assert!(p.client.write(id, Bytes::from_static(b"x")));
            arrives_from(&mut p, from);
            server_sends(&mut p);
        }
        assert!(p.server.path_validated());
    }
}

/// A client that moves to `there` while it downloads `size` bytes over
/// 50 ms, of whose datagrams `loss` percent go astray each way from then on.
/// The address before is gone. How often the server gave the new one up, and
/// whether the connection lived.
fn moves_under_loss(seed: u64, there: &str, size: usize, loss: u64) -> (usize, bool) {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut lost = |loss| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) % 100 < loss
    };
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; size])));
    assert!(p.server.finish(id));
    let (mut at_client, mut at_server) = (VecDeque::new(), VecDeque::new());
    let (mut got, mut moved, mut left) = (0, false, 0);
    let mut buf = vec![0; 65536];
    let mut before = p.server.remote_addr();
    loop {
        let home = if moved { there } else { CLIENT_AT };
        while let Some(t) = p.server.poll_transmit_to(p.now, &mut buf) {
            if t.to == Some(at(home)) && !lost(if moved { loss } else { 0 }) {
                at_client.push_back((p.now + Duration::from_millis(25), buf[..t.len].to_vec()));
            }
        }
        while let Some(t) = p.client.poll_transmit_to(p.now, &mut buf) {
            if !lost(if moved { loss } else { 0 }) {
                let d = buf[..t.len].to_vec();
                at_server.push_back((p.now + Duration::from_millis(25), at(home), d));
            }
        }
        let next = [
            p.client.next_timeout(),
            p.server.next_timeout(),
            at_client.front().map(|d| d.0),
            at_server.front().map(|d| d.0),
        ];
        p.now = next.into_iter().flatten().min().unwrap().max(p.now);
        while at_client.front().is_some_and(|d| d.0 <= p.now) {
            let (_, mut d) = at_client.pop_front().unwrap();
            p.client.handle_from(p.now, at(SERVER_AT), &mut d, None);
        }
        while at_server.front().is_some_and(|d| d.0 <= p.now) {
            let (_, from, mut d) = at_server.pop_front().unwrap();
            p.server.handle_from(p.now, from, &mut d, None);
        }
        p.client.on_timeout(p.now);
        p.server.on_timeout(p.now);
        p.client.read(id, |b| got += b.len());
        moved |= got > size / 4;
        if moved && p.server.remote_addr() == Some(at(CLIENT_AT)) && before == Some(at(there)) {
            left += 1;
        }
        before = p.server.remote_addr();
        if p.client.has_ended() || p.server.has_ended() || got == size {
            return (left, got == size);
        }
    }
}

/// What a client that only receives sends from its new address leaves room
/// there for little (RFC 9000, 8.1): it goes to challenges, short ones, and
/// not to data, so that one lost is not the end. (71 of 400 such connections
/// ended when one took all the room and data the rest.)
///
/// The seed does not say all: IDs, signatures and keys are random, and with
/// them which datagram is lost. Of these 120 connections, taken 750 times, 0.8%
/// gave the path up, about as often as three challenges in a row fail, five
/// at most in one run; more than ten would be one run in a hundred million.
#[test]
fn a_good_path_under_loss_is_seldom_given_up() {
    let runs = (0..120).map(|seed| moves_under_loss(seed, ELSEWHERE, 400_000, 10));
    let (left, dead) = runs.fold((0, 0), |(left, dead), (l, lived)| {
        (left + usize::from(l > 0), dead + usize::from(!lived))
    });
    assert!(
        left <= 10 && dead <= 3,
        "of 120 {left} paths were given up and {dead} connections ended"
    );
}

/// However little may go to an address not proven yet (RFC 9000, 8.1), and
/// however long the client's IDs are, a challenge that is due goes, or waits
/// for more to come from there. Its time never stays in the past, where the
/// driver would wake for it again and again.
#[test]
fn a_challenge_that_is_due_goes_or_waits_for_the_client() {
    for (len, sent) in [(0, 0), (8, 0), (20, 0), (20, 1 << 15)] {
        let mut p = addressed_pair();
        let mut buf = vec![0; 65536];
        p.client.probes[2] = 1;
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        let s = &mut p.server;
        s.handle_from(p.now, at(ELSEWHERE), &mut buf[..t.len], None);
        assert!(!s.validated && s.remote_addr() == Some(at(ELSEWHERE)));
        s.remote_cid = ConnectionId::new(&[9; 20][..len]).unwrap();
        // Nothing acknowledged for so long makes packet numbers longer.
        for _ in 0..sent {
            s.spaces[2].on_sent(p.now, 50, false, false, 0, false);
        }
        for (room, owed) in (0..200).flat_map(|room| [(room, 0), (room, 1), (room, 2)]) {
            s.start_challenge(p.now);
            s.path_response = vec![[1; 8]; owed].into();
            (s.bytes_in, s.bytes_out) = (100, 300 - room as u64);
            let mut out = 0;
            while let Some(t) = s.poll_transmit_to(p.now, &mut buf) {
                let there = t.to == Some(at(ELSEWHERE));
                out += if there { t.len } else { 0 };
            }
            let case = format!("ID of {len}, {sent} sent, room {room}, {owed} answers owed");
            assert!(out <= room, "{out} bytes: {case}");
            assert!(out > 0 || room < CHALLENGE_ROOM, "nothing: {case}");
            assert!(s.next_timeout().unwrap() > p.now, "still due: {case}");
        }
    }
}

/// A NAT gives a client that only receives a new port, and for a moment
/// nothing of the server's gets there: it gives the new address up and goes
/// back to the one before (RFC 9000, 9.3.2), where nobody is any more. The
/// client does not know. What came from it last leaves room for a few more
/// challenges (8.1), and they find it.
#[test]
fn a_path_given_up_is_asked_again_while_the_old_one_is_silent() {
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 20_000])));
    assert!(p.server.finish(id));
    // Two ACKs of the client's, from its new port, one of them late.
    let mut acks = Vec::new();
    for pair in server_sends(&mut p).chunks_mut(2).take(2) {
        for (_, d) in pair {
            p.client.handle_from(p.now, at(SERVER_AT), d, None);
        }
        let mut buf = vec![0; 65536];
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        acks.push(buf[..t.len].to_vec());
        assert!(p.client.poll_transmit_to(p.now, &mut buf).is_none());
    }
    assert!(
        p.client.spaces[2].last_eliciting().is_none(),
        "it only receives"
    );
    p.server.handle_from(p.now, at(REBOUND), &mut acks[0], None);
    let late = p.server.challenge.as_ref().unwrap().deadline - Duration::from_millis(10);
    while p.server.remote_addr() == Some(at(REBOUND)) {
        server_sends(&mut p);
        let next = p.server.next_timeout().unwrap();
        if p.now < late && next >= late {
            p.now = late;
            p.server.handle_from(p.now, at(REBOUND), &mut acks[1], None);
        } else {
            p.now = next;
            p.server.on_timeout(p.now);
        }
    }
    // Two probe timeouts and the way there and back. (The late ACK makes a
    // long round trip of it.)
    let (gave_up, soon) = (p.now, p.server.pto() * 4);
    let mut got = 0;
    p.run_at(
        Duration::from_secs(40),
        |_| at(REBOUND),
        |c, s| {
            assert!(!s.has_ended(), "it was never found");
            c.read(id, |b| got += b.len());
            got == 20_000
        },
    );
    assert_eq!(p.server.remote_addr(), Some(at(REBOUND)));
    let took = p.now - gave_up;
    assert!(took < soon, "{took:?}, not {soon:?}");
}

// ---------------------------------------------- 10.3, stateless reset

/// RFC 9000, 10.3: any datagram that ends in the token is a stateless reset,
/// also one with a long header, as other versions may send.
#[test]
fn a_stateless_reset_may_look_like_a_long_packet() {
    let mut p = up();
    let token = p.client.peer_reset_token().unwrap();
    let mut wrong = [0x5a; 60];
    wrong[0] = 0xda;
    p.client.handle(p.now, &mut wrong);
    assert!(!p.client.has_ended());
    // Of a version nobody knows, and one that looks like a Handshake packet
    // for this very connection.
    let mut unknown = [0x5a; 60];
    unknown[0] = 0xda;
    let mut ours = [0x5a; 60];
    ours[..5].copy_from_slice(&[0xe0, 0, 0, 0, 1]);
    ours[5] = 8;
    ours[6..14].copy_from_slice(&cid(1));
    ours[14] = 8;
    ours[15..23].copy_from_slice(&cid(2));
    ours[23..25].copy_from_slice(&[0x40, 35]);
    for mut d in [unknown, ours] {
        let mut p = up();
        // Each pair has a server of its own, with a token of its own.
        d[44..].copy_from_slice(&p.client.peer_reset_token().unwrap());
        p.client.handle(p.now, &mut d);
        assert_eq!(events(&mut p.client), [Event::Closed(Closed::Reset)]);
    }
    let _ = token;
}

/// RFC 9000, 10.3 and 18.2: the token in the transport parameters goes with
/// the ID of the handshake, also where that one is empty.
#[test]
fn a_server_without_connection_ids_can_reset() {
    let (sc, cc) = configs();
    let now = Instant::now();
    let empty = ConnectionId::default();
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
    let mut server = Connection::accept(sc, Config::default(), empty, cid(7), cid(1), now).unwrap();
    server.handle(now, &mut buf[..n]);
    let mut p = Pair {
        client,
        server,
        now,
        sent: [1, 0],
        largest: n,
    };
    p.run(|_, _| {});
    assert!(p.client.is_established() && p.client.remote_cid.is_empty());
    events(&mut p.client);
    let token = p.server.local_cids.get(0).unwrap().1;
    let mut out = [0; 64];
    let n = packet::write_stateless_reset(&mut out, 40, &token, &[0x5a; 64]).unwrap();
    p.client.handle(p.now, &mut out[..n]);
    assert_eq!(events(&mut p.client), [Event::Closed(Closed::Reset)]);
}

// ------------------------------------- 7.3 and 18.2, transport parameters

/// What the server of an established pair could have said, to a client that
/// takes it now.
fn server_params(c: &Connection) -> TransportParams {
    TransportParams {
        initial_scid: Some(c.remote_cid),
        original_dcid: Some(c.original_dcid),
        ..TransportParams::default()
    }
}

/// RFC 9000, 18.2: a server without connection IDs offers no preferred
/// address, whose use needs one.
#[test]
fn a_preferred_address_from_a_server_without_connection_ids_is_refused() {
    let mut p = up();
    let c = &mut p.client;
    c.remote_cid = ConnectionId::default();
    c.remote_cids.clear();
    let mut params = server_params(c);
    c.apply_peer_params(params.clone()).unwrap();
    params.preferred_address = Some(crate::native::params::PreferredAddress {
        v4: Some("192.0.2.1:444".parse().unwrap()),
        v6: None,
        cid: cid(41),
        reset_token: [2; 16],
    });
    let e = c.apply_peer_params(params).unwrap_err();
    assert_eq!(e.code, code::TRANSPORT_PARAMETER_ERROR);
}

// ---------------------------------------------------- 5.2.1, versions

/// RFC 9000, 5.2.1: a packet of another version than the connection's is
/// dropped, though its keys are the connection's.
#[test]
fn a_packet_of_another_version_is_dropped() {
    // The client's Initial, then the server's.
    let (sc, cc) = configs();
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
    client.version = packet::V2;
    let mut buf = vec![0; 65536];
    let n = client.poll_transmit(now, &mut buf).unwrap();
    let mut server =
        Connection::accept(sc, Config::default(), cid(2), cid(7), cid(1), now).unwrap();
    server.handle(now, &mut buf[..n]);
    assert_eq!(server.opened, 0, "a server took it");

    let mut p = pair(Config::default());
    p.server.version = packet::V2;
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    p.client.handle(p.now, &mut buf[..n]);
    assert_eq!(p.client.opened, 0, "a client took it");
    p.server.version = packet::V1;
}

// ------------------------------------------------------ 12.4, frames

/// RFC 9000, 12.4: a frame of a type this endpoint never said it takes is of
/// an unknown type, known extensions (ACK frequency) among them.
#[test]
fn frames_of_unknown_types_are_an_encoding_error() {
    for (name, payload) in [
        ("0x21", vec![0x21]),
        ("a reserved one", fr(31 * 1000 + 27, &[], &[])),
        ("ACK_FREQUENCY", fr(0xaf, &[0, 10, 25_000, 1], &[])),
        ("IMMEDIATE_ACK", fr(0x1f, &[], &[])),
    ] {
        let mut p = up();
        let got = takes(&mut p.server, p.now, Kind::Short, PN, &payload);
        assert_eq!(got, Some(code::FRAME_ENCODING_ERROR), "{name}");
    }
}

// ------------------------------------- 17.2.1, version negotiation

/// RFC 9000, 17.2.1: the bit where other packets have the fixed one is set,
/// for whoever tells QUIC from other protocols by it.
#[test]
fn version_negotiation_looks_like_quic() {
    let mut out = [0; 64];
    for random in [0, 0x3f, 0x40, 0xff] {
        packet::write_version_negotiation(&mut out, &[1; 8], &[2; 8], &[1], random).unwrap();
        assert_eq!(out[0] & 0xc0, 0xc0);
        assert_eq!(out[0] & 0x3f, random & 0x3f);
    }
}

/// RFC 9287, 3.1, and RFC 9000, 10.3 and 17.2.5: whatever the peer said of
/// the QUIC bit, a Retry and a stateless reset have it set: whoever sends
/// them knows of no parameters.
#[test]
fn a_retry_and_a_stateless_reset_keep_the_quic_bit() {
    let mut out = [0; 128];
    for random in [0u8, 0x3f, 0x40, 0xbf, 0xff] {
        packet::write_stateless_reset(&mut out, 40, &[7; 16], &[random; 64]).unwrap();
        assert_eq!(out[0] & 0xc0, 0x40, "a short header, the bit set");
    }
    packet::write_retry(&mut out, &[1; 8], &[2; 8], &[3; 8], b"token").unwrap();
    assert_eq!(out[0] & 0xf0, 0xf0);
}

/// RFC 9000, 10.3: what we send is at least 22 bytes longer than the IDs we
/// ask for. A stateless reset is shorter than the packet it answers, and
/// one that answers a shorter packet could not look like one of the peer's.
#[test]
fn no_packet_is_too_short_to_be_answered_with_a_reset() {
    let mut p = up();
    let mut buf = vec![0; 65536];
    for from_client in [true, false] {
        let c = if from_client {
            &mut p.client
        } else {
            &mut p.server
        };
        c.probes[2] = 1;
        let n = c.poll_transmit(p.now, &mut buf).unwrap();
        assert!(n >= 8 + 22, "a PING in {n} bytes");
    }
    // To a client without connection IDs, as browsers are.
    p.server.remote_cid = ConnectionId::default();
    p.server.probes[2] = 1;
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    assert!(n >= 8 + 22, "a PING in {n} bytes, without an ID in it");
}

/// RFC 9000, 8.2.2: a PATH_RESPONSE goes in a datagram of 1,200 bytes, also
/// the answer to a challenge that came in early data.
#[test]
fn a_challenge_in_early_data_is_answered_in_full() {
    let (sc, cc) = early_configs(true);
    let (mut p, _) = early_pair(sc, cc, b"early");
    assert!(p.server.has_0rtt() && !p.server.is_established());
    let ask = Frame::PathChallenge([3; 8]);
    assert!(ask.allowed_in(Kind::ZeroRtt));
    let taken = p.server.handle_frame(p.now, SpaceId::Data, ask);
    assert_eq!(taken, Ok(()));
    let mut buf = vec![0; 65536];
    let mut answered = false;
    for _ in 0..20 {
        while !p.server.path_response.is_empty() {
            let Some(n) = p.server.poll_transmit(p.now, &mut buf) else {
                break;
            };
            if p.server.path_response.is_empty() {
                assert!(n >= MIN_INITIAL, "the answer went in {n} bytes");
                answered = true;
            }
            p.client.handle(p.now, &mut buf[..n]);
        }
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
        p.now += Duration::from_millis(30);
        p.client.on_timeout(p.now);
        p.server.on_timeout(p.now);
    }
    assert!(answered);
}

/// RFC 9000, 8.2.2: nor does the answer wait for the end of the handshake,
/// once the server's part of it went.
#[test]
fn a_challenge_in_early_data_is_answered_before_the_handshake_ends() {
    let (sc, cc) = early_configs(true);
    let (mut p, _) = early_pair(sc, cc, b"early");
    let ask = Frame::PathChallenge([3; 8]);
    let taken = p.server.handle_frame(p.now, SpaceId::Data, ask);
    assert_eq!(taken, Ok(()));
    // Of the handshake nothing waits behind it.
    let mut buf = vec![0; 65536];
    let mut last = 0;
    while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
        last = n;
    }
    assert!(!p.server.is_established());
    assert!(p.server.path_response.is_empty(), "the answer waits");
    assert!(last >= MIN_INITIAL, "the last datagram has {last} bytes");
    assert!(!p.server.hs_send_pending(SpaceId::Initial));
    assert!(!p.server.hs_send_pending(SpaceId::Handshake));
    // The handshake comes first where the limit of three times what came
    // has no room for both.
    let (sc, cc) = early_configs(true);
    let (mut p, _) = early_pair(sc, cc, b"early");
    p.server.bytes_out = 3 * p.server.bytes_in - 2_000;
    let ask = Frame::PathChallenge([3; 8]);
    p.server
        .handle_frame(p.now, SpaceId::Data, ask)
        .expect("taken");
    while p.server.poll_transmit(p.now, &mut buf).is_some() {}
    assert!(p.server.bytes_out <= 3 * p.server.bytes_in);
    assert_eq!(p.server.path_response.len(), 1);
}

/// RFC 9000, 8.1 and 9.3.1: early data may come late, from an address of
/// which nothing is known, in several packets that share a datagram. Each
/// asked for an answer, and each answer was three times the datagram: twelve
/// times what came went to whoever has the address.
#[test]
fn the_packets_of_one_datagram_share_its_amplification_limit() {
    let (sc, cc) = early_configs(true);
    let (mut p, _) = early_pair(sc, cc, b"early");
    p.server.remote = Some(at(CLIENT_AT));
    let keys = p.client.zero_rtt.take().unwrap();
    let mut buf = vec![0; 65536];
    while !p.server.confirmed {
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            p.client.handle(p.now, &mut buf[..n]);
        }
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            p.server.handle(p.now, &mut buf[..n]);
        }
    }
    while p.server.poll_transmit(p.now, &mut buf).is_some() {}
    assert!(p.server.zero_rtt.is_some(), "early data may still come");
    let mut d = Vec::new();
    for i in 0..6u8 {
        let ask = fr(0x1a, &[], &[i; 8]);
        let form = (Kind::ZeroRtt, packet::V1, false);
        d.extend(super::rfc::sealed_with(
            &p.client,
            keys::pair(&keys),
            form,
            900 + u64::from(i),
            &ask,
        ));
    }
    let len = d.len();
    let opened = p.server.opened;
    p.server.handle_from(p.now, at(ELSEWHERE), &mut d, None);
    assert_eq!(p.server.opened, opened + 6);
    let sent = server_sends(&mut p);
    let there = sent.iter().filter(|(to, _)| *to == at(ELSEWHERE));
    let bytes: usize = there.map(|(_, d)| d.len()).sum();
    assert!(bytes > 0, "no answer");
    assert!(bytes <= 3 * len, "{bytes} bytes for {len}");
}

// --------------------------------------------- 12.2, coalesced packets

/// RFC 9000, 12.2: a packet that cannot be read does not keep the ones
/// behind it from being read; one to another ID than the first is ignored.
#[test]
fn packets_behind_an_unreadable_one_are_read_if_to_the_same_id() {
    for (first_to, want) in [(cid(2), 1), (cid(3), 0)] {
        let mut p = up();
        // A Handshake packet, whose keys are gone.
        let mut d = vec![0; 100];
        let (h, _) = packet::write_long(
            &mut d,
            Kind::Handshake,
            packet::V1,
            &first_to,
            &cid(1),
            b"",
            0,
            4,
            40,
            16,
        )
        .unwrap();
        d.truncate(h + 40 + 16);
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"behind")));
        let mut buf = vec![0; 65536];
        let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
        d.extend_from_slice(&buf[..n]);
        let before = p.server.opened;
        p.server.handle(p.now, &mut d);
        assert_eq!(p.server.opened - before, want, "behind one to {first_to:?}");
    }
}

/// RFC 9000, 19.19: CONNECTION_CLOSE names the frame that broke the rule.
#[test]
fn a_close_names_the_frame_at_fault() {
    let far = 1 << 40;
    for (what, payload, error, ty) in [
        (
            "STREAM past the window",
            fr(0x0e, &[0, far, 1], b"x"),
            code::FLOW_CONTROL_ERROR,
            0x0e,
        ),
        (
            "RESET_STREAM past the window",
            fr(0x04, &[0, 0, far], &[]),
            code::FLOW_CONTROL_ERROR,
            0x04,
        ),
        (
            "a stream past the limit",
            fr(0x0a, &[4 * 100, 1], b"x"),
            code::STREAM_LIMIT_ERROR,
            0x0a,
        ),
    ] {
        let mut p = up();
        let got = takes(&mut p.server, p.now, Kind::Short, PN, &payload);
        assert_eq!(got, Some(error), "{what}");
        assert_eq!(p.server.close.as_ref().unwrap().frame_type, ty, "{what}");
    }
}

// ----------------------------- RFC 9287 and RFC 9000, 17.4: header bits

/// The first bytes of `n` 1-RTT packets of the client.
fn first_bytes(p: &mut Pair, n: usize) -> Vec<u8> {
    let mut buf = vec![0; 65536];
    (0..n)
        .map(|_| {
            p.client.probes[2] = 1;
            let len = p.client.poll_transmit(p.now, &mut buf).expect("a PING");
            let first = buf[0];
            p.server.handle(p.now, &mut buf[..len]);
            first
        })
        .collect()
}

/// RFC 9287, 3.1: once the peer said it takes either value, the QUIC bit is
/// unpredictable, and never clear before or to a peer that did not say so.
#[test]
fn the_quic_bit_is_greased_only_for_a_peer_that_takes_it() {
    let clear = |b: &&u8| **b & 0x40 == 0;
    let mut p = up();
    let opened = p.server.opened;
    let firsts = first_bytes(&mut p, 100);
    assert_eq!(p.server.opened, opened + 100, "the server reads them all");
    let n = firsts.iter().filter(clear).count();
    assert!((10..=90).contains(&n), "{n} of 100 clear");
    // The peer never said it.
    p.client.peer_params = Some(PeerParams::from(&server_params(&p.client)));
    let firsts = first_bytes(&mut p, 100);
    assert_eq!(firsts.iter().filter(clear).count(), 0);
    // It is not known yet: a client's first packets.
    let (_, cc) = configs();
    let mut buf = vec![0; 65536];
    for _ in 0..20 {
        let mut c = Connection::connect(
            cc.clone(),
            Config::default(),
            "localhost".try_into().unwrap(),
            cid(1),
            cid(7),
            p.now,
        )
        .unwrap();
        c.poll_transmit(p.now, &mut buf).unwrap();
        assert_ne!(buf[0] & 0x40, 0, "clear before the server said it may be");
    }
}

/// RFC 9000, 17.4: an endpoint without the spin bit sets it at random.
#[test]
fn the_spin_bit_says_nothing() {
    let mut p = up();
    let n = first_bytes(&mut p, 100)
        .iter()
        .filter(|b| **b & 0x20 != 0)
        .count();
    assert!((10..=90).contains(&n), "{n} of 100 set");
}

// ------------------------------------- 12.4 and 19, frames one by one

/// RFC 9000, 12.4 and 12.5: what early data may not carry. `Initial` and
/// `Handshake` packets are in `attacks.rs`.
#[test]
fn frames_early_data_may_not_carry_are_a_protocol_violation() {
    for (name, payload) in [
        ("ACK", fr(0x02, &[0, 0, 0, 0], &[])),
        ("CRYPTO", fr(0x06, &[0, 1], b"x")),
        ("NEW_TOKEN", fr(0x07, &[4], b"abcd")),
        ("RETIRE_CONNECTION_ID", fr(0x19, &[0], &[])),
        ("PATH_RESPONSE", fr(0x1b, &[], &[1; 8])),
        ("HANDSHAKE_DONE", fr(0x1e, &[], &[])),
    ] {
        let mut p = up();
        let got = takes(&mut p.server, p.now, Kind::ZeroRtt, PN, &payload);
        assert_eq!(got, Some(code::PROTOCOL_VIOLATION), "{name}");
    }
    for (name, payload) in [
        ("PING", fr(0x01, &[], &[])),
        ("STREAM", fr(0x0a, &[0, 1], b"x")),
        ("RESET_STREAM", fr(0x04, &[0, 0, 0], &[])),
        ("MAX_DATA", fr(0x10, &[1 << 20], &[])),
        ("NEW_CONNECTION_ID", fr(0x18, &[1, 0, 8], &[9; 24])),
        ("PATH_CHALLENGE", fr(0x1a, &[], &[1; 8])),
    ] {
        let mut p = up();
        let got = takes(&mut p.server, p.now, Kind::ZeroRtt, PN, &payload);
        assert_eq!(got, None, "{name}");
    }
}

/// RFC 9000, 12.4: a packet without a frame.
#[test]
fn a_packet_without_frames_is_a_protocol_violation() {
    for kind in [Kind::Initial, Kind::Handshake, Kind::Short] {
        let mut p = pair(Config::default());
        let got = takes(&mut p.server, p.now, kind, PN, &[]);
        assert_eq!(got, Some(code::PROTOCOL_VIOLATION), "{kind:?}");
    }
}

/// RFC 9000, 19.4, 19.5, 19.8, 19.10 and 19.13: frames for the half of a
/// stream that is not there, or for a stream of ours never opened, at
/// either end.
#[test]
fn frames_for_the_wrong_half_of_a_stream_are_a_stream_state_error() {
    // As the server sees it: 1 and 3 are its own (3 one-way), 2 is the
    // client's one-way. The client sees them with the last bit changed.
    let cases = [
        ("STREAM on our one-way stream", 0x0a, vec![3, 1], true),
        (
            "RESET_STREAM on our one-way stream",
            0x04,
            vec![3, 0, 0],
            true,
        ),
        (
            "STREAM_DATA_BLOCKED on our one-way stream",
            0x15,
            vec![3, 0],
            true,
        ),
        (
            "STOP_SENDING on the peer's one-way stream",
            0x05,
            vec![2, 0],
            false,
        ),
        (
            "MAX_STREAM_DATA on the peer's one-way stream",
            0x11,
            vec![2, 9],
            false,
        ),
        ("STREAM on a stream not opened", 0x0a, vec![1, 1], false),
        (
            "RESET_STREAM on a stream not opened",
            0x04,
            vec![1, 0, 0],
            false,
        ),
        (
            "STOP_SENDING on a stream not opened",
            0x05,
            vec![1, 0],
            false,
        ),
        (
            "MAX_STREAM_DATA on a stream not opened",
            0x11,
            vec![1, 9],
            false,
        ),
        (
            "STOP_SENDING on a one-way stream not opened",
            0x05,
            vec![3, 0],
            false,
        ),
    ];
    for (name, ty, mut fields, open) in cases {
        for server in [true, false] {
            let mut p = up();
            let (c, flip) = match server {
                true => (&mut p.server, 0),
                false => (&mut p.client, 1),
            };
            if open {
                // Also where the stream is there.
                assert_eq!(c.open(Dir::Uni), Some(StreamId(3 ^ flip)));
            }
            fields[0] ^= flip;
            let data: &[u8] = if ty == 0x0a { b"x" } else { b"" };
            let got = takes(c, p.now, Kind::Short, PN, &fr(ty, &fields, data));
            assert_eq!(got, Some(code::STREAM_STATE_ERROR), "{name} ({server})");
            fields[0] ^= flip;
        }
    }
}

/// RFC 9000, 4.1, 4.5, 4.6 and 19.8 to 19.11: the peer goes past what it
/// was given, over one stream or several, with data or with a final size.
#[test]
fn going_past_a_limit_closes_with_its_code() {
    let stream = |id, at, data: &[u8], fin: bool| {
        fr(0x0e | u64::from(fin), &[id, at, data.len() as u64], data)
    };
    let reset = |id, size| fr(0x04, &[id, 0, size], &[]);
    for (name, frames, want) in [
        (
            "the connection's window over two streams",
            vec![stream(0, 0, &[1; 6], false), stream(4, 0, &[1; 5], false)],
            code::FLOW_CONTROL_ERROR,
        ),
        (
            "the connection's window by a gap",
            vec![stream(0, 10, &[1; 1], false)],
            code::FLOW_CONTROL_ERROR,
        ),
        (
            "the connection's window by the final size of a reset",
            vec![stream(0, 0, &[1; 6], false), reset(4, 5)],
            code::FLOW_CONTROL_ERROR,
        ),
        (
            "data past the final size",
            vec![stream(0, 0, &[1; 5], true), stream(0, 5, &[1; 1], false)],
            code::FINAL_SIZE_ERROR,
        ),
        (
            "another final size",
            vec![stream(0, 0, &[1; 5], true), stream(0, 5, &[1; 1], true)],
            code::FINAL_SIZE_ERROR,
        ),
        (
            "a final size below what came",
            vec![stream(0, 0, &[1; 5], false), stream(0, 0, &[1; 4], true)],
            code::FINAL_SIZE_ERROR,
        ),
        (
            "a reset with another final size",
            vec![stream(0, 0, &[1; 5], true), reset(0, 6)],
            code::FINAL_SIZE_ERROR,
        ),
        (
            "a reset below what came",
            vec![stream(0, 0, &[1; 5], false), reset(0, 4)],
            code::FINAL_SIZE_ERROR,
        ),
    ] {
        let mut p = up();
        p.server.flow.recv_max = 10;
        let mut got = None;
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(got, None, "{name}: too early");
            got = takes(&mut p.server, p.now, Kind::Short, PN + i as u64, f);
        }
        assert_eq!(got, Some(want), "{name}");
    }
    // Every frame that names a stream counts against the limit of streams.
    for (name, ty, rest) in [
        ("RESET_STREAM", 0x04, vec![0, 0]),
        ("STOP_SENDING", 0x05, vec![0]),
        ("MAX_STREAM_DATA", 0x11, vec![9]),
        ("STREAM_DATA_BLOCKED", 0x15, vec![0]),
    ] {
        let mut p = up();
        let mut fields = vec![4 * p.server.bidi.remote_max];
        fields.extend(rest);
        let got = takes(&mut p.server, p.now, Kind::Short, PN, &fr(ty, &fields, &[]));
        assert_eq!(got, Some(code::STREAM_LIMIT_ERROR), "{name}");
    }
}

/// RFC 9000, 4.6, 19.3.1, 19.7, 19.11, 19.14 and 19.15: values no frame may
/// have.
#[test]
fn values_no_frame_may_have_are_an_encoding_error() {
    let over = (1 << 60) + 1;
    let id = |seq, prior, len: usize| {
        let mut f = fr(0x18, &[seq, prior], &[len as u8]);
        f.extend(vec![9; len + 16]);
        f
    };
    for (name, payload) in [
        ("MAX_STREAMS, bidirectional", fr(0x12, &[over], &[])),
        ("MAX_STREAMS, one-way", fr(0x13, &[over], &[])),
        ("STREAMS_BLOCKED, bidirectional", fr(0x16, &[over], &[])),
        ("STREAMS_BLOCKED, one-way", fr(0x17, &[over], &[])),
        ("an empty NEW_TOKEN", fr(0x07, &[0], &[])),
        ("a first ACK range below 0", fr(0x02, &[2, 0, 0, 3], &[])),
        (
            "a later ACK range below 0",
            fr(0x02, &[9, 0, 1, 0, 6, 3], &[]),
        ),
        ("a connection ID of no bytes", id(1, 0, 0)),
        ("a connection ID of 21 bytes", id(1, 0, 21)),
        ("Retire Prior To above the number", id(1, 2, 8)),
        ("half a frame", vec![0x1a, 1, 2, 3]),
    ] {
        let mut p = up();
        let got = takes(&mut p.client, p.now, Kind::Short, PN, &payload);
        assert_eq!(got, Some(code::FRAME_ENCODING_ERROR), "{name}");
    }
}

/// RFC 9000, 4.1, 4.6 and 13.3: a limit does not go down, whatever comes
/// late.
#[test]
fn limits_do_not_go_down() {
    let mut p = up();
    let id = p.client.open(Dir::Bi).unwrap();
    let limits = |c: &Connection| {
        let send = c.streams[&id].send.as_ref().unwrap();
        (
            c.flow.send_max,
            send.max_data,
            c.bidi.local_max,
            c.uni.local_max,
        )
    };
    let before = limits(&p.client);
    events(&mut p.client);
    for (i, f) in [
        fr(0x10, &[1], &[]),
        fr(0x11, &[id.0, 1], &[]),
        fr(0x12, &[1], &[]),
        fr(0x13, &[0], &[]),
    ]
    .iter()
    .enumerate()
    {
        let got = takes(&mut p.client, p.now, Kind::Short, PN + i as u64, f);
        assert_eq!(got, None);
    }
    assert_eq!(limits(&p.client), before);
    assert_eq!(events(&mut p.client), []);
}

/// A writer that waits hears of a raised limit, its stream's (RFC 9000,
/// 19.10) and the connection's (19.9), and what is queued then goes.
#[test]
fn a_raised_limit_wakes_writers_and_sends_what_waited() {
    for per_stream in [true, false] {
        let window = |own| if own { 4_000 } else { 1 << 20 };
        let mut p = pair(Config {
            stream_window: window(per_stream),
            conn_window: window(!per_stream),
            ..Config::default()
        });
        p.run(|_, _| {});
        let id = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(id, Bytes::from(vec![7; 20_000])));
        p.run(|_, _| {});
        events(&mut p.client);
        let got = p.server.streams[&id].recv.as_ref().unwrap().highest();
        assert_eq!(got, 4_000, "per stream: {per_stream}");
        let raise = match per_stream {
            true => fr(0x11, &[id.0, 20_000], &[]),
            false => fr(0x10, &[20_000], &[]),
        };
        // The server takes as much, for this test.
        p.server.flow.recv_max = 1 << 20;
        p.server.streams.get_mut(&id).unwrap().recv = Some(Recv::new(1 << 20));
        let mut d = vec![0; 1_200];
        d[..raise.len()].copy_from_slice(&raise);
        // Behind a datagram, as the driver hands them in.
        assert_eq!(takes(&mut p.client, p.now, Kind::Short, 0, &d), None);
        p.client.handle(p.now, &mut []);
        assert!(events(&mut p.client).contains(&Event::Writable(id)));
        p.run(|_, _| {});
        let sent = p.client.streams[&id].send.as_ref().unwrap();
        assert_eq!(sent.buf.next_offset(), 20_000, "per stream: {per_stream}");
    }
}

/// RFC 9000, 4.6 and 19.14: a peer that says it waits for streams is told
/// of the ones closed since, though they are few.
#[test]
fn a_peer_blocked_on_streams_is_told_of_one_more() {
    for (ty, uni) in [(0x16, false), (0x17, true)] {
        let mut p = up();
        let l = match uni {
            true => &mut p.server.uni,
            false => &mut p.server.bidi,
        };
        let max = l.remote_max;
        l.remote_closed += 1;
        assert!(!l.max_streams_due);
        let blocked = fr(ty, &[max], &[]);
        assert_eq!(takes(&mut p.server, p.now, Kind::Short, PN, &blocked), None);
        let l = if uni { &p.server.uni } else { &p.server.bidi };
        assert_eq!((l.remote_max, l.max_streams_due), (max + 1, true));
    }
}

/// RFC 9000, 13.2: a hole in a stream is most likely a loss, and the
/// sender hears of what came behind it within a millisecond.
#[test]
fn data_behind_a_hole_is_acknowledged_soon() {
    for (offset, soon) in [(0, false), (100, true)] {
        let mut p = up();
        let next = p.server.spaces[2].largest_received().unwrap() + 1;
        let data = fr(0x0e, &[0, offset, 1], b"x");
        assert_eq!(takes(&mut p.server, p.now, Kind::Short, next, &data), None);
        let wait = p.server.spaces[2].ack_deadline().unwrap() - p.now;
        assert_eq!(wait <= Duration::from_millis(1), soon, "{wait:?}");
    }
}

/// RFC 9000, 18.2: no probe is larger than what the peer says it takes.
#[test]
fn the_mtu_search_stops_at_what_the_peer_takes() {
    let mut p = up();
    let params = crate::native::params::TransportParams {
        initial_scid: Some(p.server.remote_cid),
        max_udp_payload_size: 1_300,
        ..Default::default()
    };
    let config = &p.server.config;
    p.server.mtu = MtuSearch::new(config.max_datagram, config.max_mtu);
    p.server.apply_peer_params(params).unwrap();
    assert_eq!(p.server.mtu.next_probe(p.now), Some(1_300));
}

/// RFC 9000, 19.15 and 19.16: connection ID frames where there are no IDs,
/// and none sent for them (19.15).
#[test]
fn connection_id_frames_without_connection_ids_are_a_protocol_violation() {
    let mut p = up();
    p.client.remote_cid = ConnectionId::default();
    p.client.remote_cids.clear();
    let new = fr(0x18, &[1, 0, 8], &[9; 24]);
    let got = takes(&mut p.client, p.now, Kind::Short, PN, &new);
    assert_eq!(got, Some(code::PROTOCOL_VIOLATION));
    assert!(p.server.cids_wanted() > 0);
    p.server.add_cid(cid(33));
    p.server.local_cid = ConnectionId::default();
    assert_eq!(p.server.cids_wanted(), 0);
    let got = takes(&mut p.server, p.now, Kind::Short, PN, &fr(0x19, &[1], &[]));
    assert_eq!(got, Some(code::PROTOCOL_VIOLATION));
}

/// RFC 9000, 3.5: STOP_SENDING is answered with a RESET_STREAM of the same
/// code, which says how much was sent, and nothing more of the stream.
#[test]
fn stop_sending_is_answered_with_its_code() {
    let mut p = up();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"hello")));
    let mut buf = vec![0; 65536];
    let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
    p.server.handle(p.now, &mut buf[..n]);
    assert_eq!(p.server.accept_stream(), Some(id));
    assert!(p.server.write(id, Bytes::from_static(b"four")));
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    p.client.handle(p.now, &mut buf[..n]);
    // The frame goes on both the stream's halves that are open.
    let stop = fr(0x05, &[id.0, 77], &[]);
    assert_eq!(takes(&mut p.server, p.now, Kind::Short, PN, &stop), None);
    p.server.write(id, Bytes::from_static(b"more"));
    let mut resets = 0;
    while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
        for (ty, bytes) in frames_for(&p.client, &buf[..n]) {
            assert!(!(0x08..=0x0f).contains(&ty), "data of a stopped stream");
            if ty == 0x04 {
                assert_eq!(bytes, fr(0x04, &[id.0, 77, 4], &[]));
                resets += 1;
            }
        }
    }
    assert_eq!(resets, 1);
}

// ------------------------------------ 7.3, 8.1, 9, 10 and 17.2.5

/// RFC 9000, 7.3: each connection ID the transport parameters authenticate,
/// missing or another one.
#[test]
fn connection_ids_that_do_not_match_the_parameters_are_refused() {
    let mut p = up();
    let good = server_params(&p.client);
    p.client.apply_peer_params(good.clone()).unwrap();
    let mut bad = |what, change: fn(&mut TransportParams)| {
        let mut params = good.clone();
        change(&mut params);
        let e = p.client.apply_peer_params(params).unwrap_err();
        assert_eq!(e.code, code::TRANSPORT_PARAMETER_ERROR, "{what}");
    };
    bad("no initial_scid", |p| p.initial_scid = None);
    bad("another initial_scid", |p| p.initial_scid = Some(cid(50)));
    bad("no original_dcid", |p| p.original_dcid = None);
    bad("another original_dcid", |p| p.original_dcid = Some(cid(50)));
    bad("a retry_scid without a Retry", |p| {
        p.retry_scid = Some(cid(50))
    });
    p.client.retry_scid = Some(cid(9));
    let mut bad = |what, id| {
        let mut params = good.clone();
        params.retry_scid = id;
        let e = p.client.apply_peer_params(params).unwrap_err();
        assert_eq!(e.code, code::TRANSPORT_PARAMETER_ERROR, "{what}");
    };
    bad("no retry_scid after a Retry", None);
    bad("another retry_scid", Some(cid(50)));
    let params = TransportParams {
        initial_scid: Some(cid(50)),
        ..TransportParams::default()
    };
    let e = p.server.apply_peer_params(params).unwrap_err();
    assert_eq!(e.code, code::TRANSPORT_PARAMETER_ERROR);
}

/// RFC 9000, 12.3: a packet that comes twice is processed once.
#[test]
fn a_packet_that_comes_twice_is_processed_once() {
    let mut p = addressed_pair();
    let frames = PathFrames {
        challenge: Some([9; 8]),
        ..PathFrames::default()
    };
    let mut buf = vec![0; 1200];
    p.client.build_path(p.now, &mut buf, frames, None).unwrap();
    for _ in 0..2 {
        let from = at(CLIENT_AT);
        p.server.handle_from(p.now, from, &mut buf.clone(), None);
        assert_eq!(p.server.path_response.len(), 1);
    }
}

/// RFC 9000, 9: a client does not move before the handshake is confirmed,
/// nor from a server that asks it not to.
#[test]
fn a_client_does_not_move_when_it_may_not() {
    // The client has a spare ID and could go, but for one thing.
    let mut p = addressed_pair();
    p.client.confirmed = false;
    assert!(!p.client.migrate(p.now), "not confirmed");
    p.client.confirmed = true;
    let params = p.client.peer_params.as_mut().unwrap();
    params.disable_active_migration = true;
    assert!(!p.client.migrate(p.now), "the server asks it not to");
    let params = p.client.peer_params.as_mut().unwrap();
    params.disable_active_migration = false;
    assert!(p.client.migrate(p.now));
    // RFC 9000, 9.5: nor without an ID the old path has not seen.
    let mut p = up();
    assert!(!p.client.migrate(p.now), "no spare ID");
}

/// RFC 9000, 9: a client takes nothing from an address that is not the
/// server's.
#[test]
fn a_client_takes_nothing_from_another_address() {
    let mut p = addressed_pair();
    p.server.probes[2] = 1;
    let mut buf = vec![0; 65536];
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    let opened = p.client.opened;
    let from = at("192.0.2.99:443");
    p.client
        .handle_from(p.now, from, &mut buf[..n].to_vec(), None);
    assert_eq!(p.client.opened, opened);
    p.client
        .handle_from(p.now, at(SERVER_AT), &mut buf[..n], None);
    assert_eq!(p.client.opened, opened + 1);
}

/// RFC 9000, 9: before the handshake is confirmed a server takes nothing
/// from another address than the client's, or a copy of its second flight
/// would take part of it elsewhere.
#[test]
fn a_server_takes_nothing_from_another_address_before_it_is_confirmed() {
    let mut p = pair(Config::default());
    p.server.remote = Some(at(CLIENT_AT));
    let mut buf = vec![0; 65536];
    while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
        p.client.handle(p.now, &mut buf[..n]);
    }
    let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
    let opened = p.server.opened;
    for (from, more) in [(ELSEWHERE, false), (CLIENT_AT, true)] {
        let mut copy = buf[..n].to_vec();
        p.server.handle_from(p.now, at(from), &mut copy, None);
        assert_eq!(p.server.opened > opened, more, "{from}");
    }
}

/// RFC 9000, 9.5: a client that changes its ID when it moves has the server
/// change its own once, not again when the address then changes under the
/// same ID: where it moved to a new address, came back to the last, or
/// changed the ID where it was.
#[test]
fn an_id_changes_with_the_peers_and_not_with_the_address() {
    for (before, with_new) in [
        (CLIENT_AT, ELSEWHERE),
        (REBOUND, CLIENT_AT),
        (CLIENT_AT, CLIENT_AT),
    ] {
        let mut p = addressed_pair();
        ping(&mut p, before);
        assert!(p.client.switch_remote_cid(None));
        ping(&mut p, with_new);
        let id = p.server.remote_cid;
        ping(&mut p, "192.0.2.200:777");
        assert_eq!(p.server.remote_cid, id, "{before}, then {with_new}");
    }
}

/// The client's next packet, a PING, from `from`; the server follows.
fn ping(p: &mut Pair, from: &str) {
    p.client.probes[2] = 1;
    arrives_from(p, from);
}

/// RFC 9000, 8.2.2: the answer to a challenge is for the path the challenge
/// came on. One not given yet when the peer moves, to a new address or back
/// to the last one, does not follow it there.
#[test]
fn an_answer_owed_to_one_address_does_not_go_to_the_next() {
    for path in [&[ELSEWHERE][..], &[ELSEWHERE, CLIENT_AT]] {
        let mut p = addressed_pair();
        let (last, before) = path.split_last().unwrap();
        for from in before {
            ping(&mut p, from);
        }
        p.server.path_response.push_back([5; 8]);
        ping(&mut p, last);
        assert!(p.server.path_response.is_empty(), "to {last}");
    }
}

/// RFC 9000, 10.1: the idle timeout is no shorter than three PTOs.
#[test]
fn a_short_idle_timeout_waits_for_three_probes() {
    let mut p = up();
    p.client.peer_params.as_mut().unwrap().max_idle_timeout = 1;
    p.client.restart_idle_timer(p.now);
    let three = p.client.pto() * 3;
    assert!(three > Duration::from_millis(30));
    p.client
        .on_timeout(p.now + three - Duration::from_millis(1));
    assert!(!p.client.has_ended());
    p.client.on_timeout(p.now + three);
    assert_eq!(events(&mut p.client), [Event::Closed(Closed::Idle)]);
}

/// RFC 9000, 10.2: closing and draining last three PTOs, and a draining end
/// says nothing, whatever it hears.
#[test]
fn a_draining_end_is_silent_for_three_probes() {
    let mut p = up();
    let mut buf = vec![0; 65536];
    p.client.probes[2] = 1;
    let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
    let late = buf[..n].to_vec();
    p.client.close(p.now, 7, "bye");
    let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
    p.server.handle(p.now, &mut buf[..n]);
    assert_eq!(p.server.state, State::Draining);
    p.server.handle(p.now, &mut late.clone());
    p.server.handle(p.now, &mut buf[..n]);
    assert!(p.server.poll_transmit(p.now, &mut buf).is_none());
    for c in [&mut p.client, &mut p.server] {
        let end = p.now + c.pto() * 3;
        c.on_timeout(end - Duration::from_millis(1));
        assert!(!c.is_closed());
        c.on_timeout(end);
        assert!(c.is_closed());
        assert!(c.poll_transmit(end, &mut buf).is_none());
    }
}

/// RFC 9000, 10.2.3: the application's code and reason stay out of packets
/// that whoever saw the first one can read.
#[test]
fn an_early_close_does_not_give_the_applications_reason_away() {
    let mut p = pair(Config::default());
    p.server.close(p.now, 0x77, "a secret");
    let mut buf = vec![0; 65536];
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    // The Initial packet alone.
    let h = packet::parse(&buf[..n], 8).unwrap();
    assert_eq!(h.kind, Kind::Initial);
    let len = h.len;
    p.client.handle(p.now, &mut buf[..len]);
    let closed = events(&mut p.client);
    let want = Event::Closed(Closed::Peer {
        code: code::APPLICATION_ERROR,
        app: false,
        reason: Vec::new(),
    });
    assert!(closed.contains(&want), "{closed:?}");
}

/// RFC 9000, 17.2.5.2 and 17.2.5.3: after a Retry the client keeps its own
/// connection ID and goes on counting packets, and every Initial has the
/// token (8.1.2).
#[test]
fn a_retry_changes_the_token_and_the_servers_id_alone() {
    let (_, cc) = configs();
    let now = Instant::now();
    let mut c = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    let mut buf = vec![0; 65536];
    c.poll_transmit(now, &mut buf).unwrap();
    let mut retry = [0; 256];
    let r = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), b"token").unwrap();
    c.handle(now, &mut retry[..r]);
    let keys = initial_keys(&cid(9), rustls::Side::Server).remote;
    let mut last = 0;
    let mut now = now;
    for _ in 0..3 {
        let n = c.poll_transmit(now, &mut buf).unwrap();
        assert!(n >= MIN_INITIAL);
        let d = buf[..n].to_vec();
        let h = packet::parse(&d, 8).unwrap();
        assert_eq!((h.dcid, h.scid), (&cid(9)[..], &cid(1)[..]));
        assert_eq!(h.token, b"token");
        let mut open = d.clone();
        let (pn, _) = packet::open(
            &mut open,
            &h,
            keys.header.as_ref(),
            keys.packet.as_ref(),
            Some(last),
        )
        .unwrap();
        assert!(pn > last, "{pn} after {last}");
        last = pn;
        // The next probe.
        while c.poll_transmit(now, &mut buf).is_some() {}
        now = c.next_timeout().unwrap();
        c.on_timeout(now);
    }
}

/// RFC 9000, 3.5 and 13.3: what was lost of a stream that was reset does not
/// go again, and its RESET_STREAM goes again as it was.
#[test]
fn a_lost_reset_goes_again_and_the_data_before_it_does_not() {
    let mut p = up();
    let id = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(id, Bytes::from_static(b"lost")));
    let mut buf = vec![0; 65536];
    p.client.poll_transmit(p.now, &mut buf).unwrap();
    assert!(p.client.reset(id, 5));
    p.client.reset(id, 6);
    let other = p.client.open(Dir::Uni).unwrap();
    let mut resets = 0;
    for round in 0..3 {
        // None of it arrives but the last of the packets behind it.
        for _ in 0..5 {
            while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
                for (ty, bytes) in frames_for(&p.server, &buf[..n]) {
                    let data = (0x08..=0x0f).contains(&ty);
                    assert!(!data || bytes[1] != id.0 as u8, "data of a reset stream");
                    if ty == 0x04 {
                        assert_eq!(bytes, fr(0x04, &[id.0, 5, 4], &[]));
                        resets += 1;
                    }
                }
            }
            p.client.write(other, Bytes::from_static(b"x"));
        }
        assert_eq!(resets, round + 1);
        // Of a packet that went: the number before the next one may have
        // been left out.
        let last = p.client.spaces[2].sent().last().unwrap().pn;
        let ack = fr(0x02, &[last, 0, 0, 0], &[]);
        let got = takes(&mut p.client, p.now, Kind::Short, PN + round, &ack);
        assert_eq!(got, None);
    }
}

/// The two probes of a PTO carry the same frames. With both of them lost
/// each goes again once.
#[test]
fn what_two_lost_probes_carried_goes_again_once() {
    let mut p = up();
    let [reset, stopped, other] = [Dir::Bi, Dir::Bi, Dir::Uni].map(|d| p.client.open(d).unwrap());
    p.client.write(reset, Bytes::from_static(b"x"));
    p.client.write(stopped, Bytes::from_static(b"x"));
    p.run(|_, _| {});
    assert!(p.client.reset(reset, 5) && p.client.stop(stopped, 6));
    assert!(p.client.add_cid(cid(33)));
    let new = fr(0x18, &[1, 1, 8], &[9; 24]);
    let got = takes(&mut p.client, p.now, Kind::Short, PN, &new);
    assert_eq!(got, None, "an ID of the peer's to retire");
    let mut buf = vec![0; 65536];
    let mut sent = |p: &mut Pair| {
        let mut types = Vec::new();
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            types.extend(frames_for(&p.server, &buf[..n]).iter().map(|f| f.0));
        }
        types.retain(|ty| [0x04, 0x05, 0x18, 0x19].contains(ty));
        types.sort_unstable();
        types
    };
    assert_eq!(sent(&mut p), [0x04, 0x05, 0x18, 0x19]);
    p.now = p.client.loss_timer().unwrap().0;
    p.client.on_timeout(p.now);
    let both = [0x04, 0x04, 0x05, 0x05, 0x18, 0x18, 0x19, 0x19];
    assert_eq!(sent(&mut p), both, "in two probes");
    for _ in 0..4 {
        p.client.write(other, Bytes::from_static(b"x"));
        assert_eq!(sent(&mut p), []);
    }
    let last = p.client.spaces[2].sent().last().unwrap().pn;
    let ack = fr(0x02, &[last, 0, 0, 0], &[]);
    let got = takes(&mut p.client, p.now, Kind::Short, PN + 1, &ack);
    assert_eq!(got, None);
    assert_eq!(sent(&mut p), [0x04, 0x05, 0x18, 0x19]);
}

/// RFC 9000, 8.1: with nothing in flight and nothing heard of its
/// Handshake packets, a client goes on sending, or a server held by the
/// amplification limit would never say more.
#[test]
fn a_client_with_nothing_in_flight_still_probes() {
    let (_, cc) = configs();
    let now = Instant::now();
    let mut c = Connection::connect(
        cc,
        Config::default(),
        "localhost".try_into().unwrap(),
        cid(1),
        cid(7),
        now,
    )
    .unwrap();
    let mut buf = vec![0; 65536];
    let mut pns = 0;
    while c.poll_transmit(now, &mut buf).is_some() {
        pns += 1;
    }
    let ack = fr(0x02, &[pns - 1, 0, 0, pns - 1], &[]);
    assert_eq!(takes(&mut c, now, Kind::Initial, 0, &ack), None);
    assert_eq!(c.in_flight, 0);
    let t = c.next_timeout().unwrap();
    assert!(t <= now + Duration::from_secs(1), "{:?}", t - now);
    c.on_timeout(t);
    let n = c.poll_transmit(t, &mut buf).expect("a probe");
    assert!(n >= MIN_INITIAL);
    assert_eq!(packet::parse(&buf[..n], 8).unwrap().kind, Kind::Initial);
}

/// RFC 9000, 12.2 and 19.20: the packets of one datagram go to one ID, and
/// HANDSHAKE_DONE waits for the handshake.
#[test]
fn a_servers_first_datagram_goes_to_one_id() {
    let mut p = pair(Config::default());
    let mut buf = vec![0; 65536];
    let n = p.server.poll_transmit(p.now, &mut buf).unwrap();
    let (mut at, mut kinds) = (0, Vec::new());
    while at < n {
        let h = packet::parse(&buf[at..n], 8).unwrap();
        assert_eq!(h.dcid, &cid(1)[..]);
        kinds.push(h.kind);
        at += h.len;
    }
    assert!(kinds.len() > 1, "{kinds:?}");
    assert!(!p.server.is_established() && !p.server.handshake_done_due);
}

/// RFC 9000, 10.3.1: only the token of the ID in use resets, not that of a
/// spare one or of one that was retired.
#[test]
fn tokens_of_ids_not_in_use_reset_nothing() {
    let mut p = up();
    let old = p.client.peer_reset_token().unwrap();
    let new = |seq, prior, fill| fr(0x18, &[seq, prior, 8], &[fill; 24]);
    let now = p.now;
    let reset = |c: &mut Connection, token: &[u8; 16]| {
        let mut d = [0x5a; 40];
        d[0] = 0x41;
        d[24..].copy_from_slice(token);
        c.handle(now, &mut d);
        c.has_ended()
    };
    assert_eq!(
        takes(&mut p.client, now, Kind::Short, PN, &new(1, 0, 9)),
        None
    );
    assert!(!reset(&mut p.client, &[9; 16]), "a spare one");
    let next = new(2, 2, 8);
    assert_eq!(takes(&mut p.client, now, Kind::Short, PN + 1, &next), None);
    assert!(!reset(&mut p.client, &old), "a retired one");
    assert!(!reset(&mut p.client, &[9; 16]), "one never used");
    assert!(reset(&mut p.client, &[8; 16]), "the one in use");
}

// ------------------------------- limits other tests go by but never reach

/// Polls `c` until it has no more to send: the bytes for `to`.
fn drains(c: &mut Connection, now: Instant, to: Option<SocketAddr>) -> usize {
    let mut buf = vec![0; 65536];
    let mut out = 0;
    while let Some(t) = c.poll_transmit_to(now, &mut buf) {
        if t.to == to {
            out += t.len;
        }
    }
    out
}

/// RFC 9000, 8, 8.1 and 9.3: an address not validated gets three times what
/// came from it, with more than that waiting, and no more as time goes by; in
/// the handshake, on a new path, and from an end that closes (10.2.1).
#[test]
fn an_address_not_validated_gets_three_times_what_it_sent() {
    // As much as the limit leaves, to within the smallest packet.
    let all_of = |out: usize, limit: u64, what: &str| {
        let limit = limit as usize;
        assert!(
            out <= limit && out + 100 > limit,
            "{what}: {out} of {limit}"
        );
    };
    // A server with data to send before the client's Finished.
    let mut p = pair(Config::default());
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 100_000])));
    drains(&mut p.server, p.now, None);
    for _ in 0..50 {
        p.now += Duration::from_millis(100);
        p.server.on_timeout(p.now);
        drains(&mut p.server, p.now, None);
    }
    assert!(!p.server.has_ended());
    assert!(!p.server.validated);
    all_of(
        p.server.bytes_out as usize,
        3 * p.server.bytes_in,
        "handshake",
    );
    // The close waits for the client to send more.
    p.server.close(p.now, 0, "");
    assert_eq!(drains(&mut p.server, p.now, None), 0);
    p.server.handle(p.now, &mut [0xe0; 40]);
    drains(&mut p.server, p.now, None);
    assert!(p.server.bytes_out <= 3 * p.server.bytes_in);

    // A client that moved, seen by one datagram.
    let mut p = addressed_pair();
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from(vec![7; 100_000])));
    let ask = p.client.open(Dir::Bi).unwrap();
    assert!(p.client.write(ask, Bytes::from(vec![7; 1_000])));
    let into = arrives_from(&mut p, ELSEWHERE);
    let mut out = 0;
    while p.server.remote_addr() == Some(at(ELSEWHERE)) {
        out += drains(&mut p.server, p.now, Some(at(ELSEWHERE)));
        p.now = p.now.max(p.server.next_timeout().unwrap());
        p.server.on_timeout(p.now);
    }
    all_of(out, 3 * into as u64, "a new path");
}

/// RFC 9000, 7.5: 4,096 bytes of CRYPTO data that came before what is in
/// front of them are kept.
#[test]
fn crypto_data_out_of_order_is_kept_up_to_4096_bytes() {
    let mut p = up();
    let now = p.now;
    // Behind the session tickets, with a byte left out.
    let next = p.client.hs.crypto_received(SpaceId::Data);
    let early = fr(0x06, &[next + 1, 4_096], &[0; 4_096]);
    assert_eq!(takes(&mut p.client, now, Kind::Short, PN, &early), None);
}

/// RFC 9000, 6.2: version negotiation is of no use once a packet of the
/// server's was taken.
#[test]
fn version_negotiation_after_a_packet_is_dropped() {
    let mut p = up();
    let mut vn = [0; 64];
    let (theirs, ours) = (p.client.remote_cid, *p.client.local_cid());
    let n = packet::write_version_negotiation(&mut vn, &theirs, &ours, &[0x0a0a_0a0a], 3);
    p.client.handle(p.now, &mut vn[..n.unwrap()]);
    assert!(p.client.is_established());
    assert_eq!(events(&mut p.client), []);
}

/// RFC 9000, 9.3: only the packet with the highest number yet moves the
/// path; one that was overtaken says where the client was.
#[test]
fn an_overtaken_packet_does_not_move_the_path() {
    let mut p = addressed_pair();
    let mut sent = Vec::new();
    let mut buf = vec![0; 65536];
    for _ in 0..2 {
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        let t = p.client.poll_transmit_to(p.now, &mut buf).unwrap();
        sent.push(buf[..t.len].to_vec());
    }
    let opened = p.server.opened;
    p.server
        .handle_from(p.now, at(CLIENT_AT), &mut sent[1], None);
    p.server
        .handle_from(p.now, at(ELSEWHERE), &mut sent[0], None);
    assert_eq!(p.server.opened, opened + 2);
    assert_eq!(p.server.remote_addr(), Some(at(CLIENT_AT)));
}

/// RFC 9000, 5.1.2: a peer that has IDs retired faster than it takes note of
/// it is cut off with CONNECTION_ID_LIMIT_ERROR.
#[test]
fn retirements_nobody_acknowledges_are_bounded() {
    let mut p = up();
    let now = p.now;
    let mut closed = None;
    let mut seq = 0;
    while closed.is_none() && seq < 1_000 {
        seq += 1;
        // Each retires all before it.
        let mut frame = fr(0x18, &[seq, seq], &[8]);
        frame.extend_from_slice(&(seq << 32).to_be_bytes());
        frame.extend_from_slice(&[7; 16]);
        closed = takes(&mut p.server, now, Kind::Short, PN + seq, &frame);
    }
    assert_eq!(closed, Some(code::CONNECTION_ID_LIMIT_ERROR));
    // Twice the limit at least (5.1.2).
    let limit = p.server.config.active_cid_limit;
    assert!(seq > 2 * limit && seq < 100, "after {seq}");
}

/// RFC 9000, 9.4: another network has a window and a round trip of its own
/// to find; another port of the same address keeps them.
#[test]
fn another_network_starts_afresh_and_another_port_does_not() {
    for (to, fresh) in [(ELSEWHERE, true), (REBOUND, false)] {
        let mut p = addressed_pair();
        let c = &p.server.config;
        let start = Controller::new(c.congestion, c.max_datagram).window();
        let now = p.now;
        // One loss: the window is not the one a connection starts with.
        p.server.cc.on_congestion(now, now);
        assert_ne!(p.server.cc.window(), start);
        assert_ne!(p.server.rtt.smoothed, Rtt::default().smoothed);
        // All it sent is acknowledged: what moves the path does not end the
        // backoff by itself.
        ping(&mut p, CLIENT_AT);
        p.server.pto_count = 3;
        p.server.ecn = EcnValidation::new(false);
        p.server.peer_params.as_mut().unwrap().max_udp_payload_size = 1_300;
        let id = p.client.open(Dir::Bi).unwrap();
        assert!(p.client.write(id, Bytes::from_static(b"x")));
        arrives_from(&mut p, to);
        assert_eq!(p.server.cc.window() == start, fresh, "{to}");
        assert_eq!(p.server.pto_count == 0, fresh, "{to}");
        assert_eq!(p.server.ecn.may_mark(), fresh, "{to}");
        // What the peer takes at most (18.2) holds on every path.
        if fresh {
            assert_eq!(p.server.mtu.next_probe(now), Some(1_300));
        }
        let rtt = p.server.rtt.smoothed == Rtt::default().smoothed;
        assert_eq!(rtt, fresh, "{to}");
    }
}

/// RFC 9000, 13.2.1: a packet with a CE mark is acknowledged at once, one
/// without waits for a second or for max_ack_delay.
#[test]
fn a_ce_mark_is_acknowledged_at_once() {
    for (mark, at_once) in [
        (None, false),
        (Some(EcnCodepoint::Ect0), false),
        (Some(EcnCodepoint::Ce), true),
    ] {
        let mut p = up();
        let now = p.now;
        // In order: the number after the largest that came.
        let pn = p.server.spaces[2].largest_received().unwrap() + 1;
        assert!(!p.server.spaces[2].ack_due(now));
        p.server.rx_ecn = mark;
        let got = takes(&mut p.server, now, Kind::Short, pn, &fr(0x01, &[], &[]));
        assert_eq!(got, None);
        assert_eq!(p.server.spaces[2].ack_due(now), at_once, "{mark:?}");
    }
}

/// RFC 9000, 13.3: what was lost of a stream goes before what never went.
#[test]
fn lost_data_goes_before_new_data() {
    let mut p = up();
    let id = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(id, Bytes::from(vec![7; 100])));
    let mut buf = vec![0; 65536];
    p.client.poll_transmit(p.now, &mut buf).unwrap();
    assert!(p.client.write(id, Bytes::from(vec![8; 100])));
    p.client.on_lost(Retx::Stream {
        id,
        range: 0..100,
        fin: false,
    });
    let n = p.client.poll_transmit(p.now, &mut buf).unwrap();
    let first = frames_for(&p.server, &buf[..n])
        .into_iter()
        .find(|(ty, _)| (0x08..=0x0f).contains(ty))
        .expect("a STREAM frame");
    let (f, _) = frame::parse(&first.1).unwrap();
    assert!(
        matches!(&f, Frame::Stream(s) if s.offset == 0),
        "new data first: {f:?}"
    );
}

/// RFC 9000, 14.1: an endpoint starts no connection for an Initial in less
/// than 1,200 bytes, however it is padded.
#[test]
fn no_connection_starts_in_less_than_1200_bytes() {
    use super::handshake::made_initial;
    use crate::native::endpoint::{Endpoint, EndpointConfig, Received};
    let (sc, _) = configs();
    let now = Instant::now();
    let mut buf = vec![0; 65536];
    for (len, taken) in [(MIN_INITIAL - 1, false), (MIN_INITIAL, true)] {
        let mut server = Endpoint::new(EndpointConfig::new(
            Config::default(),
            Some(sc.clone().into()),
            1,
        ));
        let ids = (&cid(7)[..], &cid(1)[..]);
        let mut d = made_initial(rustls::Side::Client, &cid(7), ids, b"", 0, &[1; 1_100]);
        d.resize(len, 0);
        let r = server.handle(now, at(CLIENT_AT), &mut d, None, &mut buf);
        assert_eq!(r != Received::Dropped, taken, "{len} bytes: {r:?}");
    }
}

/// RFC 9000, 17.2.3: a client whose 1-RTT keys are there sends no more early
/// data.
#[test]
fn no_early_data_goes_once_there_are_1rtt_keys() {
    let (sc, cc) = early_configs(true);
    let (mut p, id) = early_pair(sc, cc, b"early");
    let mut buf = vec![0; 65536];
    let mut kinds = Vec::new();
    for _ in 0..5 {
        while let Some(n) = p.server.poll_transmit(p.now, &mut buf) {
            p.client.handle(p.now, &mut buf[..n]);
        }
        let more = p.client.open(Dir::Uni).unwrap();
        assert!(p.client.write(more, Bytes::from_static(b"more")));
        while let Some(n) = p.client.poll_transmit(p.now, &mut buf) {
            let mut at = 0;
            while at < n {
                let h = packet::parse(&buf[at..n], 8).unwrap();
                kinds.push(h.kind);
                at += h.len;
            }
            p.server.handle(p.now, &mut buf[..n]);
        }
        p.now += Duration::from_millis(30);
        p.client.on_timeout(p.now);
        p.server.on_timeout(p.now);
    }
    let _ = id;
    assert!(p.client.is_established());
    assert!(!kinds.contains(&Kind::ZeroRtt), "{kinds:?}");
    assert!(kinds.contains(&Kind::Short), "{kinds:?}");
}

/// RFC 9000, 13.3: a loss reaches the congestion controller.
#[test]
fn a_loss_makes_the_window_smaller() {
    let mut p = up();
    let id = p.client.open(Dir::Uni).unwrap();
    assert!(p.client.write(id, Bytes::from(vec![7; 10_000])));
    drains(&mut p.client, p.now, None);
    let before = p.client.cc.window();
    let last = p.client.spaces[2].sent().last().unwrap().pn;
    let ack = fr(0x02, &[last, 0, 0, 0], &[]);
    let now = p.now + Duration::from_millis(10);
    assert_eq!(takes(&mut p.client, now, Kind::Short, PN, &ack), None);
    assert!(p.client.stats().lost_packets > 0);
    assert!(p.client.cc.window() < before);
}

/// RFC 9000, 13.2: an ACK that may still wait goes with what is sent anyway.
#[test]
fn an_ack_goes_with_other_frames() {
    let mut p = up();
    let now = p.now;
    let pn = p.server.spaces[2].largest_received().unwrap() + 1;
    let got = takes(&mut p.server, now, Kind::Short, pn, &fr(0x01, &[], &[]));
    assert_eq!(got, None);
    let mut buf = vec![0; 65536];
    assert!(p.server.poll_transmit(now, &mut buf).is_none(), "too early");
    let id = p.server.open(Dir::Uni).unwrap();
    assert!(p.server.write(id, Bytes::from_static(b"x")));
    let n = p.server.poll_transmit(now, &mut buf).unwrap();
    let types: Vec<u64> = frames_for(&p.client, &buf[..n])
        .iter()
        .map(|(ty, _)| *ty)
        .collect();
    assert_eq!(types[0], 0x02, "{types:x?}");
    assert!(types.len() > 1, "{types:x?}");
}

/// RFC 9000, 10.1: what an endpoint sends restarts its idle timer once after
/// something came, not each time: a peer that is gone is given up, however
/// much is written to it.
#[test]
fn writing_to_a_peer_that_is_gone_does_not_keep_it_alive() {
    let mut p = up();
    let id = p.client.open(Dir::Bi).unwrap();
    let idle = p.client.config.idle_timeout;
    let (start, mut buf) = (p.now, vec![0; 65536]);
    while !p.client.has_ended() {
        assert!(p.now < start + 2 * idle, "still there");
        p.client.write(id, Bytes::from_static(b"x"));
        while p.client.poll_transmit(p.now, &mut buf).is_some() {}
        p.now += idle / 20;
        p.client.on_timeout(p.now);
    }
}
