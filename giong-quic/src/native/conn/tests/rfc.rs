//! What RFC 9001 (QUIC-TLS), RFC 9002 (recovery), RFC 9221 (datagrams) and
//! RFC 9368 (version information) ask of an endpoint, sentence by sentence,
//! where no other test holds the engine to it. Packets a peer or somebody on
//! the path could send are sealed here with the keys of the end they claim
//! to come from.

use super::*;

const MS: Duration = Duration::from_millis(1);

/// A packet of `kind` with `payload`, numbered `pn`, sealed with `keys`, its
/// IDs taken from `from`: what `from` would send if it wrote that.
pub(super) fn sealed_with(
    from: &Connection,
    keys: keys::Pair<'_>,
    (kind, version, phase): (Kind, u32, bool),
    pn: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = vec![0; 1500];
    let (dcid, scid) = (&from.remote_cid, &from.local_cid);
    let (header, at) = if kind == Kind::Short {
        packet::write_short(&mut out, dcid, phase, pn, 4).unwrap()
    } else {
        let len = payload.len();
        packet::write_long(&mut out, kind, version, dcid, scid, &[], pn, 4, len, 16).unwrap()
    };
    out.truncate(header + payload.len() + 16);
    out[header..header + payload.len()].copy_from_slice(payload);
    packet::seal(&mut out, at, pn, keys).unwrap();
    out
}

/// [`sealed_with`] the keys `from` has now for `kind`.
fn sealed(from: &Connection, kind: Kind, version: u32, pn: u64, payload: &[u8]) -> Vec<u8> {
    let space = match kind {
        Kind::Initial => 0,
        Kind::Handshake => 1,
        _ => 2,
    };
    let keys = from.keys[space].as_ref().unwrap().local();
    sealed_with(from, keys, (kind, version, from.key_phase), pn, payload)
}

/// A PING and padding, enough for a client's Initial datagram.
fn ping_padded() -> Vec<u8> {
    let mut payload = vec![0; MIN_INITIAL];
    payload[0] = 0x01;
    payload
}

/// A client and server up, their one path without delay.
fn up() -> Pair {
    let mut p = pair(Config::default());
    p.run(|_, _| {});
    assert!(p.client.confirmed && p.server.confirmed);
    p
}

/// The next datagram `c` has to send now.
fn next(c: &mut Connection, now: Instant) -> Option<Vec<u8>> {
    let mut buf = vec![0; 2048];
    let n = c.poll_transmit(now, &mut buf)?;
    buf.truncate(n);
    Some(buf)
}

/// The kinds of the packets in a datagram to a connection with 8-byte IDs.
fn kinds(mut datagram: &[u8]) -> Vec<Kind> {
    let mut out = Vec::new();
    while !datagram.is_empty() {
        let Ok(h) = packet::parse(datagram, 8) else {
            break;
        };
        out.push(h.kind);
        datagram = &datagram[h.len..];
    }
    out
}

// ----------------------------------------------- versions (RFC 9000, 9368, 9369)

/// A long header of another version is not of this connection (RFC 9000, 5.2;
/// RFC 9369, 4.1), whatever keys it was sealed with: anyone who sees a
/// client's first packet has the Initial ones.
#[test]
fn a_packet_of_another_version_is_dropped() {
    let mut p = pair(Config::default());
    let before = p.server.opened();
    let mut v2 = sealed(
        &p.client,
        Kind::Initial,
        packet::V2,
        1 << 20,
        &ping_padded(),
    );
    p.server.handle(p.now, &mut v2);
    assert_eq!(p.server.opened(), before, "a version 2 Initial was read");
    let mut v1 = sealed(
        &p.client,
        Kind::Initial,
        packet::V1,
        1 << 20,
        &ping_padded(),
    );
    p.server.handle(p.now, &mut v1);
    assert_eq!(p.server.opened(), before + 1, "a version 1 Initial was not");
}

/// The same for a Retry: of version 2, with a tag made as version 1 has it.
#[test]
fn a_retry_of_another_version_is_dropped() {
    for (version, taken) in [(packet::V2, false), (packet::V1, true)] {
        let (_, cc) = configs();
        let now = Instant::now();
        let name = "localhost".try_into().unwrap();
        let mut c = Connection::connect(cc, Config::default(), name, cid(1), cid(7), now).unwrap();
        next(&mut c, now).unwrap();
        let mut retry = [0; 256];
        let n = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), b"token").unwrap();
        retry[1..5].copy_from_slice(&version.to_be_bytes());
        if version == packet::V2 {
            // A Retry of version 2 has type 0.
            retry[0] &= !0x30;
        }
        let tag = packet::retry_tag(&cid(7), &retry[..n - 16]);
        retry[n - 16..n].copy_from_slice(&tag);
        c.handle(now, &mut retry[..n]);
        assert_eq!(c.retry_scid.is_some(), taken, "version {version:#x}");
    }
}

/// RFC 9002, 6.3: a Retry starts the probe timeouts over.
#[test]
fn a_retry_ends_the_backoff() {
    let (_, cc) = configs();
    let mut now = Instant::now();
    let name = "localhost".try_into().unwrap();
    let mut c = Connection::connect(cc, Config::default(), name, cid(1), cid(7), now).unwrap();
    for fired in 0..3 {
        assert_eq!(c.pto_count, fired);
        while next(&mut c, now).is_some() {}
        now = c.next_timeout().unwrap();
        c.on_timeout(now);
    }
    let mut retry = [0; 256];
    let n = packet::write_retry(&mut retry, &cid(1), &cid(9), &cid(7), b"token").unwrap();
    c.handle(now, &mut retry[..n]);
    assert_eq!((c.retry_scid, c.pto_count), (Some(cid(9)), 0));
    // Nor is anything of before in flight (RFC 9002, 6.3).
    assert_eq!(c.in_flight, 0);
    // The ClientHello goes again, and is given one probe timeout.
    assert!(next(&mut c, now).is_some());
    let first = recovery::pto(c.rtt.pto_base(), 0);
    assert!(c.next_timeout().unwrap() <= now + first);
}

/// RFC 9000, 6.2: nor does one that has followed a Retry take a Version
/// Negotiation, from the address the Retry names or any other.
#[test]
fn no_version_negotiation_behind_a_retry() {
    let (_, cc) = configs();
    let now = Instant::now();
    let name = "localhost".try_into().unwrap();
    let mut c = Connection::connect(cc, Config::default(), name, cid(1), cid(7), now).unwrap();
    next(&mut c, now).unwrap();
    let mut buf = [0; 256];
    let n = packet::write_retry(&mut buf, &cid(1), &cid(9), &cid(7), b"token").unwrap();
    c.handle(now, &mut buf[..n]);
    assert_eq!(c.retry_scid, Some(cid(9)));
    let n = packet::write_version_negotiation(&mut buf, &cid(9), &cid(1), &[0x0a0a_0a0a], 3);
    c.handle(now, &mut buf[..n.unwrap()]);
    assert!(!c.is_closed());
}

/// RFC 9000, 6.2 and 17.2.5.2: a client that has processed an Initial of
/// the server takes no Version Negotiation any more and no Retry, however
/// right its tag. Whoever saw the client's first Initial can write both.
#[test]
fn nothing_starts_the_attempt_over_behind_an_initial() {
    let mut p = pair(Config::default());
    let mut first = next(&mut p.server, p.now).unwrap();
    p.client.handle(p.now, &mut first);
    let c = &mut p.client;
    let (ours, server, odcid) = (c.local_cid, c.remote_cid, c.original_dcid);
    let mut buf = [0; 256];
    let n = packet::write_retry(&mut buf, &ours, &cid(9), &odcid, b"token").unwrap();
    c.handle(p.now, &mut buf[..n]);
    assert_eq!((c.retry_scid, c.remote_cid), (None, server));
    let versions = [0x0a0a_0a0a];
    let n = packet::write_version_negotiation(&mut buf, &server, &ours, &versions, 3).unwrap();
    c.handle(p.now, &mut buf[..n]);
    assert!(!c.is_closed());
    p.run(|_, _| {});
    assert!(p.client.confirmed && p.server.confirmed);
}

/// RFC 9368, 4: the version a client says it chose is the one its packets
/// are in, or the connection ends with VERSION_NEGOTIATION_ERROR.
#[test]
fn a_chosen_version_that_is_not_in_use_ends_the_connection() {
    for (chosen, ok) in [(packet::V1, true), (packet::V2, false)] {
        for side in [Initiator::Client, Initiator::Server] {
            let p = pair(Config::default());
            let mut c = if side == Initiator::Client {
                p.client
            } else {
                p.server
            };
            let mut params = Connection::local_params(&Config::default(), &c.remote_cid);
            params.original_dcid = Some(c.original_dcid);
            params.version_information = Some(crate::native::params::VersionInfo {
                chosen,
                available: vec![packet::V1, packet::V2],
            });
            let got = c.apply_peer_params(params).map_err(|e| e.code);
            let want = if ok { Ok(()) } else { Err(0x11) };
            assert_eq!(got, want, "{side:?}, chosen {chosen:#x}");
        }
    }
}

// ------------------------------------------------------- key updates (RFC 9001, 6)

/// RFC 9001, 6.4: a packet under newer keys with a lower number than one
/// under older keys ends the connection with KEY_UPDATE_ERROR, whichever end
/// began the update.
#[test]
fn a_key_update_below_a_packet_of_the_old_phase_is_an_error() {
    for ours in [false, true] {
        let mut p = up();
        if ours {
            p.server.phase_acked = true;
            assert!(p.server.initiate_key_update());
        }
        let pn = p.client.spaces[2].next_pn() + 100;
        let mut newest = sealed(&p.client, Kind::Short, 1, pn, &[0x01]);
        p.server.handle(p.now, &mut newest);
        assert_eq!(p.server.key_updates, u32::from(ours));
        p.client.phase_acked = true;
        assert!(p.client.initiate_key_update());
        let mut below = sealed(&p.client, Kind::Short, 1, pn - 1, &[0x01]);
        p.server.handle(p.now, &mut below);
        assert!(
            closed_with(&mut p.server, code::KEY_UPDATE_ERROR),
            "ours: {ours}, {:?}",
            p.server.state
        );
    }
}

/// What was sent under the old keys and overtaken is no such packet, also
/// where nothing under the new ones has come yet.
#[test]
fn an_overtaken_packet_of_the_old_phase_is_read() {
    let mut p = up();
    p.server.phase_acked = true;
    assert!(p.server.initiate_key_update());
    let pn = p.client.spaces[2].next_pn();
    for pn in [pn + 100, pn] {
        let opened = p.server.opened;
        let mut d = sealed(&p.client, Kind::Short, 1, pn, &[0x01]);
        p.server.handle(p.now, &mut d);
        assert_eq!(p.server.opened, opened + 1);
        assert!(p.server.is_established(), "{:?}", events(&mut p.server));
    }
}

/// RFC 9000, 5.2: a server takes packets to an ID it gave, and to the one
/// the client made up only what comes before the client can know better.
#[test]
fn packets_to_ids_not_given_are_dropped() {
    let mut p = pair(Config::default());
    while let Some(mut d) = next(&mut p.server, p.now) {
        p.client.handle(p.now, &mut d);
    }
    let ours = p.client.remote_cid;
    let first = p.client.original_dcid;
    for (kind, to, read) in [
        (Kind::Initial, cid(66), false),
        (Kind::Initial, first, true),
        (Kind::Initial, ours, true),
        (Kind::Handshake, first, false),
        (Kind::Handshake, ours, true),
    ] {
        p.client.remote_cid = to;
        let mut d = sealed(&p.client, kind, 1, 1_000, &ping_padded());
        p.server.spaces[usize::from(kind == Kind::Handshake)] =
            crate::native::space::Space::new(SpaceId::Initial);
        let opened = p.server.opened;
        p.server.handle(p.now, &mut d);
        assert_eq!(p.server.opened > opened, read, "{kind:?} to {to:?}");
    }
}

/// RFC 9001, 9.5: whether the key phase bit of a forged packet was right
/// must not show in the time it takes: each goes through the AEAD once, and
/// counts against its integrity limit (6.6).
#[test]
fn a_forged_packet_is_opened_whatever_its_key_phase() {
    let mut p = up();
    let first = p.server.phase_first_received.unwrap();
    for (what, phase, pn) in [
        ("this phase", false, first + 1000),
        ("the next phase", true, first + 1001),
        ("the other phase, an old number", true, first),
    ] {
        let before = p.server.auth_failures;
        let keys = p.client.keys[2].as_ref().unwrap().local();
        let mut d = sealed_with(&p.client, keys, (Kind::Short, 1, phase), pn, &[1; 40]);
        let last = d.len() - 1;
        d[last] ^= 1;
        p.server.handle(p.now, &mut d);
        assert_eq!(p.server.auth_failures, before + 1, "{what}");
    }
    assert!(p.server.is_established());
}

/// RFC 9001, 6.1: a client whose 1-RTT packets are acknowledged, but whose
/// handshake is not confirmed (HANDSHAKE_DONE was lost), begins no update.
#[test]
fn no_key_update_before_the_handshake_is_confirmed() {
    let mut p = pair(Config::default());
    while let Some(mut d) = next(&mut p.server, p.now) {
        p.client.handle(p.now, &mut d);
    }
    let id = p.client.open(Dir::Uni).unwrap();
    for lost in [true, false] {
        p.client.write(id, Bytes::from_static(b"hello"));
        while let Some(mut d) = next(&mut p.client, p.now) {
            p.server.handle(p.now, &mut d);
        }
        p.now += p.server.config.ack.max_delay;
        while let Some(mut d) = next(&mut p.server, p.now) {
            if !lost {
                p.client.handle(p.now, &mut d);
            }
        }
    }
    let c = &mut p.client;
    assert!(c.phase_acked && c.next_secrets.is_some() && !c.confirmed);
    assert!(!c.initiate_key_update());
    p.run(|_, _| {});
    assert!(p.client.confirmed && p.client.initiate_key_update());
}

/// RFC 9001, 6.2: the ACK of the packet that updated the keys goes out under
/// the new ones.
#[test]
fn the_answer_to_a_key_update_is_in_the_new_phase() {
    let mut p = up();
    p.client.phase_acked = true;
    assert!(p.client.initiate_key_update());
    p.client.probes[2] = 2;
    for _ in 0..2 {
        let mut d = next(&mut p.client, p.now).unwrap();
        p.server.handle(p.now, &mut d);
    }
    assert_eq!((p.server.key_updates, p.server.own_key_updates), (1, 0));
    let mut ack = next(&mut p.server, p.now).unwrap();
    let acked = p.client.phase_acked;
    p.client.handle(p.now, &mut ack);
    assert!(!acked && p.client.phase_acked, "acknowledged");
    assert!(p.client.prev_remote_until.is_some(), "under new keys");
}

/// RFC 9001, 6.6: no key protects more packets than its confidentiality
/// limit, the CONNECTION_CLOSE that says so among them, however often the
/// peer has it sent again.
#[test]
fn a_used_up_key_protects_not_one_packet_more() {
    let mut p = up();
    // Nothing of this phase is acknowledged, so no update may start.
    p.server.phase_acked = false;
    let limit = p.server.phase_sent + 100;
    p.server.aead_limits.0 = limit;
    let id = p.server.open(Dir::Uni).unwrap();
    p.server.write(id, Bytes::from(vec![0; 1 << 20]));
    let first = p.server.stats().sent_packets - p.server.phase_sent;
    let mut buf = vec![0; 2048];
    for _ in 0..1000 {
        while p.server.poll_transmit(p.now, &mut buf).is_some() {}
        if p.server.has_ended() {
            break;
        }
        p.server.probes[2] = 2;
    }
    assert!(closed_with(&mut p.server, code::AEAD_LIMIT_REACHED));
    for _ in 0..5000 {
        p.server.handle(p.now, &mut [0x40; 50]);
        while p.server.poll_transmit(p.now, &mut buf).is_some() {}
    }
    let sent = p.server.stats().sent_packets - first;
    assert!(sent <= limit, "{sent} packets under a key good for {limit}");
}

/// The three PTOs of 6.5 start with the peer's first packet under the new
/// keys. A second update starts afresh: until the peer follows it, what it
/// sends is under the key before.
#[test]
fn a_second_key_update_keeps_the_key_the_peer_still_uses() {
    let mut p = up();
    p.client.phase_acked = true;
    assert!(p.client.initiate_key_update());
    p.client.probes[2] = 1;
    let mut ping = next(&mut p.client, p.now).unwrap();
    p.server.handle(p.now, &mut ping);
    assert_eq!(p.server.key_updates, 1);
    p.server.probes[2] = 1;
    let mut pong = next(&mut p.server, p.now).unwrap();
    p.client.handle(p.now, &mut pong);
    let until = p.client.prev_remote_until.expect("the server followed");
    assert!(p.client.phase_sent > 0 && p.client.phase_first_sent.is_some());
    p.client.phase_acked = true;
    assert!(p.client.initiate_key_update());
    // The limits of the key count from here (6.6), and only an ACK of a
    // packet from here on lets us update again (6.1).
    assert_eq!((p.client.phase_sent, p.client.phase_first_sent), (0, None));
    let pn = p.server.spaces[2].next_pn() + 5;
    let mut old = sealed(&p.server, Kind::Short, 1, pn, &[0x01]);
    let before = p.client.opened();
    p.client.handle(until + MS, &mut old);
    assert_eq!(p.client.opened(), before + 1);
}

/// RFC 9001, 6.5: the peer's old key goes three PTOs after the first packet
/// under the new one, and what is still under way then is dropped.
#[test]
fn the_old_key_is_kept_for_three_ptos() {
    for (late, read) in [(false, true), (true, false)] {
        let mut p = up();
        let pn = p.client.spaces[2].next_pn() + 5;
        let mut old = sealed(&p.client, Kind::Short, 1, pn, &[0x01]);
        p.client.phase_acked = true;
        assert!(p.client.initiate_key_update());
        let mut new = sealed(&p.client, Kind::Short, 1, pn + 1, &[0x01]);
        p.server.handle(p.now, &mut new);
        assert_eq!(p.server.key_updates, 1);
        let before = p.server.opened();
        let wait = p.server.drain_time();
        let at = p.now + if late { wait + MS } else { wait - MS };
        p.server.handle(at, &mut old);
        assert_eq!(p.server.opened() > before, read, "late: {late}");
    }
}

// ------------------------------------------------------------ keys and TLS

/// RFC 9001, 4.9: a client is done with Initial keys once it sent a
/// Handshake packet, a server once it read one; both are done with Handshake
/// keys as the handshake is confirmed, which a client hears from
/// HANDSHAKE_DONE alone.
#[test]
fn keys_go_when_rfc_9001_says() {
    let mut p = pair(Config::default());
    let now = p.now;
    let have = |c: &Connection| [0, 1, 2].map(|i| c.keys[i].is_some());
    let mut flight = Vec::new();
    while let Some(d) = next(&mut p.server, now) {
        flight.push(d);
    }
    assert_eq!(have(&p.server), [true; 3]);
    for d in &mut flight {
        p.client.handle(now, d);
    }
    assert_eq!(have(&p.client), [true; 3], "nothing sent yet");
    // As if probe timeouts had fired: they start over with the keys gone
    // (RFC 9002, 6.2.2).
    p.client.pto_count = 3;
    let mut finished = next(&mut p.client, now).unwrap();
    assert!(kinds(&finished).contains(&Kind::Handshake));
    assert_eq!(p.client.pto_count, 0);
    assert_eq!(have(&p.client), [false, true, true]);
    assert!(p.client.is_established() && !p.client.confirmed);
    // Any Handshake packet will do, one without the Finished as well.
    let pn = p.client.spaces[1].next_pn();
    let mut ping = sealed(&p.client, Kind::Handshake, packet::V1, pn, &[0x01]);
    p.server.handle(now, &mut ping);
    assert_eq!(have(&p.server), [false, true, true]);
    assert!(!p.server.is_established());
    p.server.handle(now, &mut finished);
    // The server's handshake is complete, and so confirmed.
    assert_eq!(have(&p.server), [false, false, true]);
    // HANDSHAKE_DONE goes first, ahead of the search for a larger MTU.
    let mut done = next(&mut p.server, now).unwrap();
    p.client.handle(now, &mut done);
    assert!(p.client.confirmed, "{} bytes", done.len());
    assert_eq!(have(&p.client), [false, false, true]);
}

/// RFC 9001, 4.4 and 4.6.1: a CertificateRequest after the handshake, and a
/// ticket whose early data limit is not 0xffffffff, are PROTOCOL_VIOLATIONs;
/// a TLS KeyUpdate is unexpected_message (6).
#[test]
fn messages_tls_allows_after_the_handshake_and_quic_does_not() {
    // NewSessionTicket: lifetime, age_add, nonce, ticket, extensions with
    // early_data (42).
    let ticket = |max: u32| {
        let mut m = vec![4, 0, 0, 0];
        m.extend_from_slice(&[0, 0, 1, 0, 1, 2, 3, 4, 1, 9, 0, 2, 7, 7]);
        m.extend_from_slice(&[0, 8, 0, 42, 0, 4]);
        m.extend_from_slice(&max.to_be_bytes());
        m[3] = m.len() as u8 - 4;
        m
    };
    // An empty context, and signature_algorithms (13) with one scheme.
    let request = vec![13, 0, 0, 11, 0, 0, 8, 0, 13, 0, 4, 0, 2, 4, 3];
    let mut results = Vec::new();
    for (what, message, want) in [
        ("a ticket", ticket(u32::MAX), None),
        (
            "a ticket for 1024 early bytes",
            ticket(1024),
            Some(code::PROTOCOL_VIOLATION),
        ),
        (
            "a CertificateRequest",
            request,
            Some(code::PROTOCOL_VIOLATION),
        ),
        (
            "a KeyUpdate",
            vec![24, 0, 0, 1, 0],
            Some(code::CRYPTO_ERROR + 10),
        ),
    ] {
        let mut p = up();
        let at = p.client.hs.crypto_received(SpaceId::Data);
        let got = p.client.hs.on_crypto(SpaceId::Data, at, &message);
        results.push((what, got.err().map(|e| e.code), want));
    }
    assert!(
        results.iter().all(|(_, got, want)| got == want),
        "{results:?}"
    );
}

/// RFC 9001, 5.4.2: a packet too short for the header protection sample is
/// dropped, which is no failed authentication, and what we send always has
/// room for one.
#[test]
fn a_packet_too_short_for_the_sample_is_dropped() {
    let mut p = up();
    let from_pn = 1 + p.client.remote_cid.len();
    let whole = sealed(&p.client, Kind::Short, 1, 1 << 20, &[0x01; 40]);
    for len in 0..whole.len() {
        let before = p.server.auth_failures;
        p.server.handle(p.now, &mut whole[..len].to_vec());
        let tried = p.server.auth_failures - before;
        assert_eq!(tried, u64::from(len >= from_pn + 4 + 16), "{len} bytes");
    }
    assert!(p.server.is_established());
    p.client.probes[2] = 1;
    let ping = next(&mut p.client, p.now).unwrap();
    assert!(ping.len() >= from_pn + 4 + 16, "{} bytes", ping.len());
    let before = p.server.opened();
    p.server.handle(p.now, &mut ping.clone());
    assert_eq!(p.server.opened(), before + 1);
}

/// RFC 9001, 4.9.3: the server's 0-RTT keys go three PTOs after the first
/// 1-RTT packet, and a client that has 1-RTT keys sends no 0-RTT packet.
#[test]
fn early_data_keys_go_three_ptos_after_the_first_1rtt_packet() {
    let (sc, cc) = early_configs(true);
    let (mut p, _) = early_pair(sc, cc, b"early");
    let late = |p: &Pair, pn| {
        let keys = p.client.zero_rtt.as_ref().unwrap();
        let what = (Kind::ZeroRtt, packet::V1, false);
        sealed_with(&p.client, keys::pair(keys), what, pn, &[0x01])
    };
    let (mut first, mut second) = (late(&p, 500), late(&p, 501));
    assert!(p.server.zero_rtt_until.is_none());
    for _ in 0..4 {
        while let Some(mut d) = next(&mut p.server, p.now) {
            p.client.handle(p.now, &mut d);
        }
        // The client has its 1-RTT keys from the first round on.
        while let Some(mut d) = next(&mut p.client, p.now) {
            assert!(!kinds(&d).contains(&Kind::ZeroRtt));
            p.server.handle(p.now, &mut d);
        }
        p.client.probes[2] = 1;
    }
    let until = p.server.zero_rtt_until.expect("a 1-RTT packet came");
    assert_eq!(until, p.now + p.server.drain_time());
    let opened = p.server.opened();
    p.server.handle(until - MS, &mut first);
    assert_eq!(p.server.opened(), opened + 1, "still in time");
    p.server.handle(until, &mut second);
    assert_eq!(p.server.opened(), opened + 1, "too late");
    assert!(p.server.zero_rtt.is_none());
}

/// RFC 9001, 4.6.2: a server that refused early data cannot have read the
/// packets it came in, so an ACK of one is a PROTOCOL_VIOLATION.
#[test]
fn an_ack_of_refused_early_data_is_an_error() {
    let (sc, cc) = early_configs(false);
    let (mut p, _) = early_pair(sc, cc, b"early");
    while let Some(mut d) = next(&mut p.client, p.now) {
        p.server.handle(p.now, &mut d);
    }
    let early = p.client.spaces[2].next_pn();
    assert!((1..64).contains(&early) && p.client.has_0rtt());
    p.run(|_, _| {});
    assert!(p.client.confirmed && !p.client.accepted_0rtt());
    // Largest, delay, no further range, and how far the first goes down.
    let ack = [0x02, early as u8 - 1, 0, 0, early as u8 - 1];
    let pn = p.server.spaces[2].next_pn();
    let mut d = sealed(&p.server, Kind::Short, packet::V1, pn, &ack);
    p.client.handle(p.now, &mut d);
    assert!(closed_with(&mut p.client, code::PROTOCOL_VIOLATION));
}

// -------------------------------------------------------- datagrams (RFC 9221)

/// RFC 9221, 3: max_datagram_frame_size 0 is no support, and none goes to a
/// peer that has none, an empty one neither; and no frame is larger than the
/// peer said.
#[test]
fn no_datagram_goes_to_a_peer_that_takes_none() {
    for (size, fits) in [
        (None, None),
        (Some(0), None),
        (Some(1), None),
        (Some(2), Some(0)),
    ] {
        let server = Config {
            datagram_frame_size: size,
            ..Config::default()
        };
        let mut p = up();
        p.server.config = Rc::new(server);
        p.client
            .peer_params
            .as_mut()
            .unwrap()
            .max_datagram_frame_size = size;
        assert_eq!(p.client.max_datagram_size(), fits, "{size:?}");
        let sent = p.client.send_datagram(Bytes::new()).is_ok();
        assert_eq!(sent, fits.is_some(), "{size:?}");
        p.run(|_, _| {});
        assert!(
            !p.server.has_ended(),
            "{size:?}: {:?}",
            events(&mut p.server)
        );
    }
}

/// RFC 9221, 3: a DATAGRAM to an endpoint that offered to take none, or one
/// larger than it offered, type and length among its bytes, is a
/// PROTOCOL_VIOLATION. One that ends the packet may go without a length.
#[test]
fn a_datagram_past_the_limit_offered_is_an_error() {
    for (offered, length, size, taken) in [
        (None, true, 2, false),
        (Some(20), true, 20, true),
        (Some(20), true, 21, false),
        (None, false, 1, false),
        (Some(20), false, 20, true),
        (Some(20), false, 21, false),
    ] {
        let mut p = pair(Config {
            datagram_frame_size: offered,
            ..Config::default()
        });
        p.run(|_, _| {});
        let mut frame = vec![7; size];
        frame[0] = 0x30;
        if length {
            (frame[0], frame[1]) = (0x31, size as u8 - 2);
        }
        let pn = p.client.spaces[2].next_pn();
        let mut d = sealed(&p.client, Kind::Short, packet::V1, pn, &frame);
        p.server.handle(p.now, &mut d);
        let what = format!("{size} bytes, {offered:?} offered, length: {length}");
        let got = p.server.recv_datagram().map(|d| d.len());
        let data = size - 1 - usize::from(length);
        assert_eq!(got, taken.then_some(data), "{what}");
        let closed = closed_with(&mut p.server, code::PROTOCOL_VIOLATION);
        assert_eq!(closed, !taken, "{what}");
    }
}

/// RFC 9000, 7.4.1, and RFC 9221, 3: a server that takes early data may not
/// lower what the ticket's connection allowed, each limit on its own.
#[test]
fn a_limit_that_shrank_under_early_data_is_an_error() {
    type Raise = fn(&mut PeerParams);
    let raise: [(&str, Raise); 7] = [
        ("none", |_| {}),
        ("data", |p| p.initial_max_data += 1),
        ("bidirectional stream data", |p| {
            p.initial_max_stream_data_bidi_remote += 1
        }),
        ("unidirectional stream data", |p| {
            p.initial_max_stream_data_uni += 1
        }),
        ("bidirectional streams", |p| p.initial_max_streams_bidi += 1),
        ("unidirectional streams", |p| p.initial_max_streams_uni += 1),
        ("datagrams", |p| p.max_datagram_frame_size = Some(1200)),
    ];
    let (sc, cc) = early_configs(true);
    for (what, raise) in raise {
        // The ticket.
        pair_with(Config::default(), sc.clone(), cc.clone()).run(|_, _| {});
        let (mut p, _) = early_pair(sc.clone(), cc.clone(), b"early");
        raise(p.client.remembered.as_mut().unwrap());
        p.run(|_, _| {});
        let closed = closed_with(&mut p.client, code::PROTOCOL_VIOLATION);
        assert_eq!(closed, what != "none", "{what}");
    }
}

// ------------------------------------------------------- recovery (RFC 9002)

/// RFC 9002, 7.6: nothing the client sends arrives for well over three PTOs,
/// while the server is heard: its data draws ACKs between the client's own
/// packets. `middle`: one of those ACKs, half way, gets through. Returns the
/// congestion window after, in minimum windows: at most two of them once it
/// was put back to one, which the first two datagrams after may double.
fn outage(rounds: u32, middle: bool, tweak: impl FnOnce(&mut Connection, Instant)) -> f64 {
    let mut p = up();
    let up_id = p.client.open(Dir::Uni).unwrap();
    let down = p.server.open(Dir::Uni).unwrap();
    // Let the MTU search finish, and the round trip be known.
    for _ in 0..20 {
        p.client.write(up_id, Bytes::from_static(b"x"));
        p.run(|_, _| {});
    }
    let start = p.now;
    let mut tweak = Some(tweak);
    for round in 0..rounds {
        p.now = start + 10 * MS * round;
        p.client.write(up_id, Bytes::from(vec![0; 100]));
        while next(&mut p.client, p.now).is_some() {}
        if let Some(tweak) = tweak.take() {
            tweak(&mut p.client, p.now);
        }
        for _ in 0..2 {
            p.server.write(down, Bytes::from(vec![0; 100]));
            let mut d = next(&mut p.server, p.now).unwrap();
            p.client.handle(p.now, &mut d);
        }
        while let Some(mut ack) = next(&mut p.client, p.now) {
            if middle && round == rounds / 2 {
                p.server.handle(p.now, &mut ack);
            }
        }
    }
    let lost = p.client.lost_packets;
    p.now += 10 * MS;
    p.client.write(up_id, Bytes::from_static(b"x"));
    p.run(|_, _| {});
    assert!(p.client.lost_packets >= lost + u64::from(rounds));
    let minimum = 2 * p.client.mtu.current() as u64;
    p.client.cc.window() as f64 / minimum as f64
}

/// Packets that carry ACKs alone, lost as well, do not end the period.
#[test]
fn an_outage_with_acks_between_the_data_is_persistent_congestion() {
    let window = outage(40, false, |_, _| {});
    assert!(window <= 2.0, "{window} minimum windows");
}

/// One of them that was acknowledged does: what is lost before and after it
/// is under three PTOs each.
#[test]
fn an_ack_of_anything_in_between_is_no_persistent_congestion() {
    // Three PTOs are about 81 ms: 12 rounds of 10 ms are more, halves less.
    let window = outage(12, false, |_, _| {});
    assert!(window <= 2.0, "{window} minimum windows");
    let window = outage(12, true, |_, _| {});
    assert!(window > 2.0, "{window} minimum windows");
}

/// What went out before the first round-trip sample does not count, and what
/// went out after it does, both lost at once (7.6.2).
#[test]
fn an_outage_that_began_before_the_first_sample_counts_from_it() {
    let window = outage(40, false, |c, now| {
        c.rtt.first_sample = Some(now + MS);
    });
    assert!(window <= 2.0, "{window} minimum windows");
}

/// A client whose round trip is known, a stream of its own, and what `write`
/// of it takes to be sent, all of it lost, up to the probe timeout: the two
/// probes.
fn probes(write: usize) -> (Pair, StreamId, [Vec<u8>; 2]) {
    let mut p = up();
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, Bytes::from_static(b"x"));
    p.run(|_, _| {});
    p.client.write(id, Bytes::from(vec![7; write]));
    while next(&mut p.client, p.now).is_some() {}
    let t = p.client.loss_timer().unwrap();
    assert_eq!((t.1, t.2), (SpaceId::Data, false));
    p.now = t.0;
    p.client.on_timeout(p.now);
    let sent = [next(&mut p.client, p.now), next(&mut p.client, p.now)];
    assert!(p.client.probes.iter().all(|p| *p == 0));
    (p, id, sent.map(Option::unwrap))
}

/// RFC 9002, 6.2.4: probes carry new data where there is some. Most often it
/// is the ACK that was lost, and what is in flight would arrive twice.
#[test]
fn a_probe_timeout_sends_new_data() {
    let (mut p, id, probes) = probes(100_000);
    let sent = p.client.streams[&id]
        .send
        .as_ref()
        .unwrap()
        .buf
        .next_offset();
    for mut probe in probes {
        let len = probe.len() as u64;
        p.server.handle(p.now, &mut probe);
        let got = p.server.streams[&id].recv.as_ref().unwrap().highest();
        assert!(got + len > sent, "{got} of {sent} bytes");
    }
    // What was lost comes behind the ACK.
    p.run(|_, _| {});
    assert_eq!(p.server.read(id, |_| {}), Some(100_001));
}

/// A DATAGRAM frame that waits does not keep the stream data in flight out of
/// the probes: one as long as the path carries does not fit in a probe.
#[test]
fn a_waiting_datagram_does_not_keep_stream_data_out_of_the_probes() {
    for (write, lost) in [(3000, 0), (3000, 1), (100, 0), (100, 1)] {
        let mut p = pair(Config {
            datagram_frame_size: Some(65_535),
            pacing: false,
            ..Config::default()
        });
        p.run(|_, _| {});
        let id = p.client.open(Dir::Uni).unwrap();
        p.client.write(id, Bytes::from(vec![7; write]));
        while next(&mut p.client, p.now).is_some() {}
        let max = p.client.max_datagram_size().unwrap();
        assert!(max > MIN_INITIAL, "{max} bytes fit in a probe");
        while p.client.datagrams_out.is_empty() {
            p.client.send_datagram(Bytes::from(vec![1; max])).unwrap();
            while next(&mut p.client, p.now).is_some() {}
        }
        p.now = p.client.loss_timer().unwrap().0;
        p.client.on_timeout(p.now);
        let mut probes = [0; 2].map(|_| next(&mut p.client, p.now).unwrap());
        p.server.handle(p.now, &mut probes[1 - lost]);
        let got = p.server.streams.get(&id).and_then(|s| s.recv.as_ref());
        assert!(
            got.is_some_and(|r| r.highest() > 0),
            "{write} bytes in flight, probe {lost} lost"
        );
    }
}

/// With nothing new to send either of the two brings what is in flight, not
/// one of them a PING.
#[test]
fn either_probe_brings_the_only_packet_in_flight() {
    for lost in 0..2 {
        let (mut p, id, mut probes) = probes(100);
        p.server.handle(p.now, &mut probes[1 - lost]);
        assert_eq!(p.server.read(id, |_| {}), Some(101), "probe {lost} lost");
        // Once is enough.
        p.run(|_, _| {});
        assert!(p.client.streams[&id].send.as_ref().unwrap().buf.all_acked());
    }
}

/// A stream's data, with the FIN if `fin`, lost and then brought again by the
/// second probe, which is on its way, while the ACK of the first tells the
/// client of the loss: the data waits to go a third time.
fn copy_under_way(fin: bool) -> (Pair, StreamId, Vec<u8>) {
    let mut p = up();
    let [a, b] = [(); 2].map(|_| p.client.open(Dir::Bi).unwrap());
    for id in [a, b] {
        p.client.write(id, Bytes::from_static(b"x"));
    }
    p.run(|_, _| {});
    p.client.write(a, Bytes::from(vec![7; 100]));
    if fin {
        p.client.finish(a);
    }
    next(&mut p.client, p.now).expect("the data, lost");
    // Something new goes in the first probe.
    p.now = p.client.loss_timer().unwrap().0;
    p.client.write(b, Bytes::from(vec![7; 100]));
    p.client.on_timeout(p.now);
    let [mut new, again] = [0; 2].map(|_| next(&mut p.client, p.now).unwrap());
    p.server.handle(p.now, &mut new);
    let mut ack = next(&mut p.server, p.now).expect("an ACK at once");
    p.client.handle(p.now, &mut ack);
    assert!(p.client.streams[&a].send.as_ref().unwrap().buf.has_lost());
    (p, a, again)
}

/// The copy arrives, and the ACK of it.
fn copy_arrives(p: &mut Pair, mut copy: Vec<u8>) {
    p.server.handle(p.now, &mut copy);
    p.now += Duration::from_millis(25);
    p.server.on_timeout(p.now);
    let mut ack = next(&mut p.server, p.now).expect("the ACK of the copy");
    p.client.handle(p.now, &mut ack);
}

/// The FIN goes with the data the third time and is lost, and the copy without
/// it arrives: there is no data to go again with, so it goes by itself.
#[test]
fn a_fin_lost_with_data_that_another_packet_brought_goes_again() {
    let (mut p, id, copy) = copy_under_way(false);
    p.client.finish(id);
    next(&mut p.client, p.now).expect("the data and the FIN, lost");
    copy_arrives(&mut p, copy);
    p.run(|_, _| {});
    assert_eq!(p.server.read(id, |_| {}), Some(101));
    assert!(p.server.is_finished(id), "the FIN never came");
}

/// The copy had the FIN as well: nothing is left to send.
#[test]
fn a_fin_that_one_of_two_packets_brought_does_not_go_again() {
    let (mut p, _, copy) = copy_under_way(true);
    copy_arrives(&mut p, copy);
    assert!(next(&mut p.client, p.now).is_none());
}

/// A probe leaves out a packet number: the peer may have had all that was
/// sent before, and would wait for a second packet with its ACK (RFC 9000,
/// 13.2.1).
#[test]
fn a_lone_probe_is_acknowledged_at_once() {
    let mut p = up();
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, Bytes::from(vec![7; 100]));
    p.run(|_, _| {});
    p.client.write(id, Bytes::from(vec![7; 100]));
    let mut data = next(&mut p.client, p.now).unwrap();
    p.server.handle(p.now, &mut data);
    p.now += Duration::from_millis(25);
    p.server.on_timeout(p.now);
    assert!(next(&mut p.server, p.now).is_some(), "the ACK, lost");
    p.now = p.client.loss_timer().unwrap().0;
    p.client.on_timeout(p.now);
    let mut probe = next(&mut p.client, p.now).unwrap();
    p.server.handle(p.now, &mut probe);
    let mut ack = next(&mut p.server, p.now).expect("an ACK at once");
    p.client.handle(p.now, &mut ack);
    assert_eq!(p.client.pto_count, 0);
    // Nobody takes the number left out for one that was sent.
    p.run(|_, _| {});
    assert!(p.client.is_established() && p.server.is_established());
}

/// RFC 9002, 6.2.4: a probe timeout sends what two datagrams carried, not all
/// that is in flight, however much room the window has.
#[test]
fn a_probe_timeout_sends_what_two_datagrams_carried() {
    let mut p = up();
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, Bytes::from(vec![7; 4_500]));
    let mut sent = 0;
    while next(&mut p.client, p.now).is_some() {
        sent += 1;
    }
    assert!(sent >= 3 && !p.client.window_full(), "{sent} datagrams");
    assert_eq!(p.client.flow.sent, 4_500);
    p.now = p.client.loss_timer().unwrap().0;
    p.client.on_timeout(p.now);
    let mut probes = Vec::new();
    while let Some(d) = next(&mut p.client, p.now) {
        probes.push(d.len());
    }
    // They need not fit in two again: with room in the window a few bytes
    // may go in a third.
    assert!(probes.len() >= 2, "{probes:?}");
    assert!(probes.iter().sum::<usize>() < 3_200, "{probes:?}");
}

/// RFC 9002, 6.2.4: a probe timeout brings what is in flight in the next
/// space too, in each of its two datagrams: a peer that has the keys of one
/// of the two spaces only can go on.
#[test]
fn a_probe_timeout_probes_the_next_space_too() {
    // The server's first flight is lost.
    let mut p = pair(Config::default());
    while next(&mut p.server, p.now).is_some() {}
    let t = p.server.loss_timer().unwrap();
    assert_eq!((t.1, t.2), (SpaceId::Initial, false));
    p.now = t.0;
    // The client asks again, so that the server may send.
    p.server.bytes_in += 3 * MIN_INITIAL as u64;
    p.server.on_timeout(p.now);
    let mut flight = Vec::new();
    while let Some(d) = next(&mut p.server, p.now) {
        flight.push(d);
    }
    assert!(flight.len() <= 2, "{} datagrams", flight.len());
    let sent: Vec<_> = flight.iter().map(|d| kinds(d)).collect();
    let both = |k: &Vec<Kind>| k.contains(&Kind::Initial) && k.contains(&Kind::Handshake);
    assert!(sent.iter().all(both), "{sent:?}");
    // Either is enough: the first is lost.
    assert_eq!(flight.len(), 2);
    p.client.handle(p.now, &mut flight[1]);
    // The client's Finished and a request behind it are lost.
    assert!(p.client.is_established());
    let id = p.client.open(Dir::Bi).unwrap();
    p.client.write(id, Bytes::from_static(b"request"));
    p.client.finish(id);
    while next(&mut p.client, p.now).is_some() {}
    let t = p.client.loss_timer().unwrap();
    assert_eq!((t.1, t.2), (SpaceId::Handshake, false));
    p.now = t.0;
    p.client.on_timeout(p.now);
    let mut flight = Vec::new();
    while let Some(d) = next(&mut p.client, p.now) {
        flight.push(d);
    }
    assert!(flight.len() <= 2, "{} datagrams", flight.len());
    assert_eq!(flight.len(), 2);
    p.server.handle(p.now, &mut flight[1]);
    assert!(p.server.is_established());
    assert_eq!(p.server.accept_stream(), Some(id), "the request came too");
}

/// The client's Finished is lost and a 1-RTT packet behind it is not: the
/// server, that may have nothing in flight, says so at once, and the client
/// sends it again a round trip later, not after its probe timeout. What the
/// server cannot read draws no more than that.
#[test]
fn a_lost_finished_is_asked_for_at_once() {
    let half = Duration::from_millis(15);
    // The client's ACK of the server's flight comes not at all, before the
    // 1-RTT packet, or after it, when the server has asked in vain.
    for (acked_before, acked_after) in [(false, false), (true, false), (false, true)] {
        let mut p = pair(Config::default());
        while let Some(mut d) = next(&mut p.server, p.now) {
            p.client.handle(p.now + half, &mut d);
        }
        p.now += half;
        let mut lost = Vec::new();
        while let Some(d) = next(&mut p.client, p.now) {
            lost.push(kinds(&d));
        }
        assert!(lost.concat().contains(&Kind::Handshake), "{lost:?}");
        let id = p.client.open(Dir::Uni).unwrap();
        p.client.write(id, Bytes::from_static(b"x"));
        let mut early = next(&mut p.client, p.now).unwrap();
        assert_eq!(kinds(&early), [Kind::Short]);
        p.client.spaces[1].ack_again();
        let mut ack = next(&mut p.client, p.now).unwrap();
        assert_eq!(kinds(&ack), [Kind::Handshake]);
        let timeout = p.client.loss_timer().unwrap().0;

        p.now += half;
        if acked_before {
            p.server.handle(p.now, &mut ack);
        }
        // Two that come together are one sign.
        p.server.handle(p.now, &mut early.clone());
        p.server.handle(p.now, &mut early.clone());
        if acked_after {
            assert_eq!(
                kinds(&next(&mut p.server, p.now).unwrap()),
                [Kind::Handshake]
            );
            p.server.handle(p.now, &mut ack);
        }
        let mut asked = Vec::new();
        for _ in 0..10 {
            while let Some(d) = next(&mut p.server, p.now) {
                assert_eq!(kinds(&d), [Kind::Handshake]);
                asked.push(d);
            }
            if !acked_after {
                p.server.handle(p.now, &mut early);
            }
        }
        let most = usize::from(HANDSHAKE_SPEEDUPS) - usize::from(acked_after);
        assert_eq!(asked.len(), most);

        p.now += half;
        p.client.handle(p.now, &mut asked[0]);
        while let Some(mut d) = next(&mut p.client, p.now) {
            p.server.handle(p.now + half, &mut d);
        }
        assert!(p.server.is_established());
        assert!(p.now < timeout);
    }
}

/// So does the server's probe timeout, when it has asked in vain.
#[test]
fn a_probe_timeout_of_a_server_acknowledges_what_came() {
    let mut p = pair(Config::default());
    while let Some(mut d) = next(&mut p.server, p.now) {
        p.client.handle(p.now, &mut d);
    }
    while next(&mut p.client, p.now).is_some() {}
    let id = p.client.open(Dir::Uni).unwrap();
    p.client.write(id, Bytes::from_static(b"x"));
    let mut early = next(&mut p.client, p.now).unwrap();
    p.client.spaces[1].ack_again();
    p.server
        .handle(p.now, &mut next(&mut p.client, p.now).unwrap());
    p.server.handle(p.now, &mut early);
    while next(&mut p.server, p.now).is_some() {}
    p.now = p.server.loss_timer().unwrap().0;
    p.server.on_timeout(p.now);
    let mut d = next(&mut p.server, p.now).unwrap();
    assert_eq!(kinds(&d), [Kind::Handshake]);
    let acked = p.client.spaces[1].largest_acked();
    p.client.handle(p.now, &mut d);
    assert!(p.client.spaces[1].largest_acked() > acked);
}

/// The same for a client with early data in flight behind its ClientHello.
#[test]
fn a_probe_timeout_of_a_client_brings_its_early_data() {
    let (sc, cc) = early_configs(true);
    let (mut p, id) = early_pair(sc, cc, b"early");
    // All of the first flight is lost.
    while next(&mut p.client, p.now).is_some() {}
    let t = p.client.loss_timer().unwrap();
    assert_eq!((t.1, t.2), (SpaceId::Initial, false));
    p.now = t.0;
    p.client.on_timeout(p.now);
    let mut sent = Vec::new();
    while let Some(d) = next(&mut p.client, p.now) {
        sent.push(kinds(&d));
    }
    assert!(sent.len() <= 2, "{sent:?}");
    assert!(
        sent.iter().flatten().any(|k| *k == Kind::ZeroRtt),
        "{id:?}: {sent:?}"
    );
}

/// Lost handshake data waits for no room in a window that 0.5-RTT data fills:
/// none of that is acknowledged, or probed for (RFC 9002, 6.2.1), before the
/// client has the handshake.
#[test]
fn lost_handshake_data_behind_a_full_window_is_probed_for() {
    let (sc, cc) = early_configs(true);
    let (mut p, id) = early_pair(sc, cc, b"early");
    assert_eq!(p.server.accept_stream(), Some(id));
    p.server.write(id, Bytes::from(vec![7; 100_000]));
    p.server.finish(id);
    // Of the server's first datagram the ServerHello arrives, and nothing
    // behind it. The client has the Handshake keys then, and asks.
    let mut first = next(&mut p.server, p.now).unwrap();
    assert_eq!(kinds(&first), [Kind::Initial, Kind::Handshake]);
    let hello = packet::parse(&first, 8).unwrap().len;
    p.client.handle(p.now, &mut first[..hello]);
    while next(&mut p.client, p.now).is_some() {}
    p.now = p.client.loss_timer().unwrap().0;
    p.client.on_timeout(p.now);
    let mut ask = next(&mut p.client, p.now).unwrap();
    assert_eq!(kinds(&ask), [Kind::Handshake]);
    p.server.handle(p.now, &mut ask);
    while !p.server.window_full() {
        while next(&mut p.server, p.now).is_some() {}
        // Held by the pacer.
        p.now += MS;
    }
    for lost in p.server.spaces[1].remove_lost(|_| true) {
        for r in p.server.retx.remove(&lost.token).unwrap_or_default() {
            p.server.on_lost(r);
        }
    }
    assert!(p.server.hs_send_pending(SpaceId::Handshake));
    assert_eq!(next(&mut p.server, p.now), None, "the window is full");
    let t = p.server.loss_timer().map(|t| (t.1, t.2));
    assert_eq!(t, Some((SpaceId::Handshake, false)));
    let mut got = 0;
    let done = p.run_with_delay(
        50 * MS,
        Duration::from_secs(20),
        |_, _, _| true,
        |c, _| {
            got += c.read(id, |_| {}).unwrap_or(0);
            got == 100_000 || c.has_ended()
        },
    );
    assert_eq!(got, 100_000, "{done:?}");
}

/// An ACK of packet 0 alone.
const ACK_0: [u8; 5] = [0x02, 0, 0, 0, 0];

/// RFC 9002, 6.2.2.1: with nothing in flight a client still probes, since
/// the server may wait at its amplification limit: with a Handshake packet
/// if it has the keys, else with an Initial in 1,200 bytes. An ACK of an
/// Initial does not take its backoff back (6.2.1).
#[test]
fn a_client_probes_until_the_server_knows_its_address() {
    let mut p = pair(Config::default());
    let mut ack = sealed(&p.server, Kind::Initial, packet::V1, 1, &ACK_0);
    p.client.pto_count = 2;
    p.client.handle(p.now, &mut ack);
    assert!(
        p.client.spaces[0].last_eliciting().is_none(),
        "acknowledged"
    );
    assert_eq!(p.client.pto_count, 2);
    let t = p.client.loss_timer().unwrap();
    assert_eq!((t.1, t.2), (SpaceId::Initial, false));
    p.now = t.0;
    p.client.on_timeout(p.now);
    let probe = next(&mut p.client, p.now).unwrap();
    assert_eq!((kinds(&probe)[0], probe.len()), (Kind::Initial, 1200));
    // The ServerHello, and nothing behind it.
    let mut first = next(&mut p.server, p.now).unwrap();
    let hello = packet::parse(&first, 8).unwrap().len;
    p.client.handle(p.now, &mut first[..hello]);
    while next(&mut p.client, p.now).is_some() {}
    let mut ack = [0x02, 0x40, 0, 0, 0, 0];
    ack[2] = p.client.spaces[0].next_pn() as u8 - 1;
    ack[5] = ack[2];
    let mut ack = sealed(&p.server, Kind::Initial, packet::V1, 2, &ack);
    p.client.handle(p.now, &mut ack);
    let t = p.client.loss_timer().unwrap();
    assert_eq!((t.1, t.2), (SpaceId::Handshake, false));
    p.now = t.0;
    p.client.on_timeout(p.now);
    let probe = next(&mut p.client, p.now).unwrap();
    assert_eq!(kinds(&probe), [Kind::Handshake]);
}

/// RFC 9002, 6.2.1: 1-RTT packets have no probe timeout before the handshake
/// is confirmed, which a client hears from HANDSHAKE_DONE.
#[test]
fn application_data_is_not_probed_before_the_handshake_is_confirmed() {
    let mut p = pair(Config::default());
    while let Some(mut d) = next(&mut p.server, p.now) {
        p.client.handle(p.now, &mut d);
    }
    let id = p.client.open(Dir::Bi).unwrap();
    p.client.write(id, Bytes::from_static(b"request"));
    let mut flight = Vec::new();
    while let Some(d) = next(&mut p.client, p.now) {
        flight.push(d);
    }
    let mut ack = sealed(&p.server, Kind::Handshake, packet::V1, 1 << 10, &ACK_0);
    p.client.handle(p.now, &mut ack);
    assert!(
        p.client.spaces[1].last_eliciting().is_none(),
        "acknowledged"
    );
    assert!(p.client.spaces[2].last_eliciting().is_some(), "in flight");
    assert_eq!(p.client.loss_timer(), None);
    for d in &mut flight {
        p.server.handle(p.now, d);
    }
    // HANDSHAKE_DONE, with the ACK of the request lost.
    p.client.confirm();
    let t = p.client.loss_timer().map(|t| (t.1, t.2));
    assert_eq!(t, Some((SpaceId::Data, false)));
}

/// RFC 9002, 6.2.2.1: a server at its amplification limit arms no probe
/// timeout, and probes at once when the client's next datagram finds that
/// one would have fired meanwhile.
#[test]
fn a_server_at_its_amplification_limit_probes_with_the_next_datagram() {
    let mut p = pair(Config::default());
    while next(&mut p.server, p.now).is_some() {}
    assert!(p.server.loss_timer().is_some());
    p.server.bytes_in = p.server.bytes_out / 3;
    assert_eq!(p.server.loss_timer(), None);
    p.now += Duration::from_secs(5);
    let mut d = sealed(&p.client, Kind::Initial, packet::V1, 9, &ping_padded());
    p.server.handle(p.now, &mut d);
    let t = p.server.loss_timer().unwrap();
    assert!(t.0 <= p.now, "due since then");
    p.server.on_timeout(p.now);
    let probe = next(&mut p.server, p.now).unwrap();
    assert_eq!(kinds(&probe), [Kind::Initial, Kind::Handshake]);
}

/// RFC 9002, 7.1: a CE mark the peer reports takes the window down as a
/// loss would, with nothing lost.
#[test]
fn a_ce_mark_reduces_the_window() {
    let mut p = pair(Config::default());
    let limit = Duration::from_secs(60);
    let deliver = |_, _, _| Fate::Deliver;
    p.run_lossy(limit, deliver, |c, s| c.confirmed && s.confirmed);
    let id = p.client.open(Dir::Uni).unwrap();
    let mut windows = Vec::new();
    // Messages of a few bytes: the window is not used, and does not grow.
    for round in 0..40 {
        p.client.write(id, Bytes::from_static(b"a message"));
        let fate = |dir, _, _| match (dir, round) {
            (0, 30) => Fate::Ce,
            _ => Fate::Deliver,
        };
        p.run_lossy(limit, fate, |c, s| {
            s.read(id, |_| {});
            c.in_flight == 0
        });
        windows.push(p.client.cc.window());
    }
    assert_eq!((p.client.ce_events, p.client.lost_packets), (1, 0));
    let (before, after) = (windows[29], windows[30]);
    assert!(after * 10 <= before * 8, "{before} to {after}");
}

/// RFC 9002, 7.8: the window grows while a transfer uses it, and stays what
/// it is while the application has less to send.
#[test]
fn an_unused_window_does_not_grow() {
    let mut p = up();
    let id = p.client.open(Dir::Uni).unwrap();
    let mut windows = vec![p.client.cc.window()];
    for bytes in std::iter::once(400_000).chain([5000; 50]) {
        p.client.write(id, Bytes::from(vec![7; bytes]));
        p.run(|_, s| {
            s.read(id, |_| {});
        });
        windows.push(p.client.cc.window());
    }
    assert_eq!(p.client.lost_packets, 0);
    assert!(windows[1] > windows[0], "{windows:?}");
    assert!(windows[2..].iter().all(|w| *w == windows[1]), "{windows:?}");
}

/// RFC 9000, 12.3: no packet is handled twice, one whose stream data was
/// not kept (too many gaps) and which is not acknowledged for it among
/// them. Its datagram came out again with every copy.
#[test]
fn a_copy_of_a_packet_whose_data_was_refused_is_dropped() {
    let gaps = crate::native::assemble::MAX_RANGES as u32;
    let mut p = pair(Config {
        datagram_frame_size: Some(1200),
        ..Config::default()
    });
    p.run(|_, _| {});
    let id = p.client.open(Dir::Uni).unwrap();
    // One byte at `offset`: STREAM with an offset and a length.
    let piece = |offset: u32| {
        let mut f = vec![0x0e, id.0 as u8];
        f.extend_from_slice(&(offset | 0x8000_0000).to_be_bytes());
        f.extend_from_slice(&[1, 7]);
        f
    };
    let mut pn = p.client.spaces[2].next_pn() + 10;
    let mut send = |p: &mut Pair, payload: &[u8], copies: usize| {
        pn += 1;
        let d = sealed(&p.client, Kind::Short, packet::V1, pn, payload);
        for _ in 0..copies {
            p.server.handle(p.now, &mut d.clone());
        }
        pn
    };
    for k in 0..gaps / 128 {
        let payload: Vec<u8> = (0..128)
            .flat_map(|i| piece(1 + 2 * (128 * k + i)))
            .collect();
        send(&mut p, &payload, 1);
    }
    let mut payload = vec![0x31, 5];
    payload.extend_from_slice(b"hello");
    payload.extend(piece(1 + 2 * gaps));
    let refused = send(&mut p, &payload, 5);
    assert!(!p.server.has_ended());
    assert!(p.server.spaces[2].largest_received() < Some(refused));
    let got = std::iter::from_fn(|| p.server.recv_datagram()).count();
    assert_eq!(got, 1);
    // The gaps filled, what was refused is taken from another packet.
    for (at, chunk) in vec![7u8; 2 * gaps as usize + 2].chunks(1000).enumerate() {
        let mut f = vec![0x0e, id.0 as u8];
        f.extend_from_slice(&((1000 * at) as u32 | 0x8000_0000).to_be_bytes());
        f.extend_from_slice(&(chunk.len() as u16 | 0x4000).to_be_bytes());
        f.extend_from_slice(chunk);
        send(&mut p, &f, 1);
    }
    let mut read = 0;
    p.server.read(id, |b| read += b.len());
    assert_eq!(read, 2 * gaps as usize + 2);
}
