//! A connection at rest: one that has been silent for a while, owes the
//! peer nothing and waits for nothing but the peer, put away in under a
//! kilobyte instead of the ten that a [`Connection`] takes with its keys
//! and streams. Its numbers become a run of bytes ([`super::super::pack`]),
//! its keys what they were made of ([`super::super::keys`]). The next
//! datagram, call or timer brings it back as it was ([`Rest::wake`]).

use std::rc::Rc;
use std::time::Instant;

use giong::shelf::{Place, Shelves};
use rustls::quic::Secrets;

use super::super::cid::{ConnectionId, Issued};
use super::super::keys::{self, Raw};
use super::super::pack::Pack;
use super::*;

/// The room to pack a connection in: enough for most, so that no copy of the
/// secrets is left behind by its growing; and no more than what glibc keeps
/// at hand for the next one.
const PACKED: usize = 1000;

/// A [`Connection`] put away ([`Connection::rest`]).
pub struct Rest {
    config: Rc<Config>,
    next_secrets: Secrets,
    keys: Put,
    /// The connection's next timeout, which is also what the times in
    /// `bytes` are written against.
    timeout: Instant,
    /// Where the keys' secrets are, and then the fields.
    bytes: Place,
}

/// The 1-RTT keys of a connection at rest, and the next key phase's.
enum Put {
    /// Their secrets are the first of [`Rest::bytes`].
    Away(&'static keys::Suite),
    /// Made elsewhere (a TLS configuration of the application's own): as
    /// they are.
    Aside(Box<(Keys, rq::PacketKeySet)>),
}

impl Rest {
    /// When the connection is to be woken for its timers.
    pub fn next_timeout(&self) -> Instant {
        self.timeout
    }

    /// The connection as it was, from the `shelves` it was put on.
    pub fn wake(self, shelves: &mut Shelves) -> Connection {
        let none = ConnectionId::default();
        let mut c = Connection::blank(
            Initiator::Server,
            self.config,
            Handshake::over(),
            none,
            none,
            none,
            self.timeout,
        );
        // As large as the one it was packed in.
        let mut bytes = Vec::with_capacity(PACKED);
        shelves.take(self.bytes, &mut bytes);
        let mut fields = &bytes[..];
        let (keys, next) = match self.keys {
            Put::Away(suite) => {
                let secrets;
                (secrets, fields) = fields.split_at(Raw::bytes_len(suite));
                let raw = Raw::from_bytes(suite, secrets);
                let made = raw.keys();
                c.raw_keys = Some(raw);
                made
            }
            Put::Aside(keys) => *keys,
        };
        c.keys[2] = Some(keys);
        c.next_keys = Some(next);
        c.fields(&mut Pack::load(fields, self.timeout));
        keys::wipe(&mut bytes);
        c.next_secrets = Some(self.next_secrets);
        c.spaces.drop_early();
        c
    }
}

fn issued<T: Copy>(
    p: &mut Pack<'_>,
    ids: &mut Issued<T>,
    none: T,
    mut f: impl FnMut(&mut Pack<'_>, &mut T),
) {
    let mut len = ids.len();
    p.usize(&mut len);
    if p.is_loading() {
        for _ in 0..len {
            let (mut seq, mut id, mut with) = (0, ConnectionId::default(), none);
            p.u64(&mut seq);
            p.cid(&mut id);
            f(p, &mut with);
            ids.insert(seq, id, with);
        }
    } else {
        for &(mut seq, mut id, mut with) in ids.iter() {
            p.u64(&mut seq);
            p.cid(&mut id);
            f(p, &mut with);
        }
    }
}

impl StreamState {
    fn is_quiet(&self) -> bool {
        self.send.as_ref().is_none_or(Send::is_quiet)
            && self.recv.as_ref().is_none_or(Recv::is_quiet)
            && !self.readable_queued
            && !self.writable_queued
    }

    fn pack(&mut self, p: &mut Pack<'_>) {
        let StreamState {
            send,
            recv,
            early,
            readable_queued: _,
            writable_queued: _,
        } = self;
        let (mut sends, mut receives) = (send.is_some(), recv.is_some());
        p.flags([&mut sends, &mut receives, early]);
        if sends {
            send.get_or_insert_with(|| Send::new(0)).pack(p);
        }
        if receives {
            recv.get_or_insert_with(|| Recv::new(0)).pack(p);
        }
    }
}

impl PeerParams {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let PeerParams {
            max_idle_timeout,
            max_udp_payload_size,
            initial_max_data,
            initial_max_stream_data_bidi_local,
            initial_max_stream_data_bidi_remote,
            initial_max_stream_data_uni,
            initial_max_streams_bidi,
            initial_max_streams_uni,
            ack_delay_exponent,
            max_ack_delay,
            active_connection_id_limit,
            max_datagram_frame_size,
            disable_active_migration,
        } = self;
        p.u64s([max_idle_timeout, max_udp_payload_size, initial_max_data]);
        p.u64s([
            initial_max_stream_data_bidi_local,
            initial_max_stream_data_bidi_remote,
            initial_max_stream_data_uni,
        ]);
        p.u64s([initial_max_streams_bidi, initial_max_streams_uni]);
        p.u64s([ack_delay_exponent, max_ack_delay]);
        p.u64(active_connection_id_limit);
        p.option_u64(max_datagram_frame_size);
        p.flags([disable_active_migration]);
    }
}

impl Stats {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let Stats {
            rtt,
            congestion_window,
            congestion_events,
            sent_packets,
            lost_packets,
            lost_bytes,
            sent_datagrams,
            sent_bytes,
            received_datagrams,
            received_bytes,
            mtu,
        } = self;
        p.duration(rtt);
        p.u64s([congestion_window, congestion_events, sent_packets]);
        p.u64s([lost_packets, lost_bytes, sent_datagrams, sent_bytes]);
        p.u64s([received_datagrams, received_bytes]);
        p.usize(mtu);
    }
}

impl Connection {
    /// Whether the connection could be put away now ([`Connection::rest`]).
    pub fn can_rest(&self, now: Instant) -> bool {
        // Most likely to say no first.
        self.side == Initiator::Server
            && self.state == State::Established
            && self.confirmed
            && self.in_flight == 0
            && self.events.is_empty()
            && self.keys[2].is_some()
            && self.next_keys.is_some()
            && self.next_secrets.is_some()
            // The peer's previous key is only kept for a while, and nothing
            // but the next packet looks whether it is over.
            && self.prev_remote_until.is_none_or(|t| now >= t)
            && self.hs.settled()
            && self.is_quiet()
    }

    /// The connection put away, to come back with [`Rest::wake`]; `None`
    /// while it owes the peer something or waits for an answer, has
    /// something for the application, or is a client's (whose TLS connection
    /// stays). Most of it goes on `shelves`. What is left behind is of no use:
    /// drop it.
    pub fn rest(&mut self, now: Instant, shelves: &mut Shelves) -> Option<Rest> {
        if !self.can_rest(now) {
            return None;
        }
        let timeout = self.next_timeout()?;
        let mut bytes = Vec::with_capacity(PACKED);
        let keys = match self.raw_keys.take().filter(|raw| raw.is_whole()) {
            Some(raw) => {
                raw.to_bytes(&mut bytes);
                Put::Away(raw.suite())
            }
            None => Put::Aside(Box::new((self.keys[2].take()?, self.next_keys.take()?))),
        };
        self.fields(&mut Pack::save(&mut bytes, timeout));
        let kept = shelves.put(&bytes);
        keys::wipe(&mut bytes);
        Some(Rest {
            config: self.config.clone(),
            next_secrets: self.next_secrets.take()?,
            keys,
            timeout,
            bytes: kept,
        })
    }

    /// Whether every field that [`Connection::fields`] leaves out is as in
    /// a new connection.
    fn is_quiet(&self) -> bool {
        self.keys[0].is_none()
            && self.keys[1].is_none()
            && self.zero_rtt.is_none()
            && self.remembered.is_none()
            && self.datagrams_in.is_empty()
            && self.datagrams_out.is_empty()
            && self.new_cids_due.is_empty()
            && self.retires_due.is_empty()
            && self.server_scid.is_none()
            && self.token.is_empty()
            && self.retry_scid.is_none()
            && self.close.is_none()
            && self.accept_queue.is_empty()
            && self.retx.is_empty()
            && !self.handshake_done_due
            && self.new_tokens_due.is_empty()
            && self.new_tokens.is_empty()
            && self.path_response.is_empty()
            && self.off_path_responses.is_empty()
            && self.challenge.is_none()
            && self.prev_path.is_none()
            && self.early_short.is_empty()
            && !self.room_wanted
            && self.resets_due.is_empty()
            && self.stops_due.is_empty()
            && self.send_queue.is_empty()
            && self.resets_unacked.is_empty()
            && self.windows_due.is_empty()
            && !self.flow.max_data_due
            && !self.bidi.max_streams_due
            && !self.uni.max_streams_due
            && !self.close_sent
            && self.drain_deadline.is_none()
            && self.paced_until.is_none()
            && self.pto_count == 0
            && self.probes == [0; 3]
            && self.buffered == 0
            && self.spaces[2].is_quiet()
            && self.streams.values().all(|s| s.is_quiet())
    }

    /// The fields a connection at rest keeps, written or read.
    fn fields(&mut self, p: &mut Pack<'_>) {
        let Connection {
            // Kept apart, or the same in every connection at rest.
            side: _,
            config: _,
            state: _,
            keys: _,
            next_secrets: _,
            next_keys: _,
            raw_keys: _,
            // As in a new connection ([`Connection::is_quiet`]).
            prev_remote: _,
            prev_remote_until: _,
            zero_rtt: _,
            remembered: _,
            datagrams_in: _,
            datagrams_in_bytes: _,
            datagrams_out: _,
            datagrams_out_bytes: _,
            new_cids_due: _,
            retires_due: _,
            server_scid: _,
            token: _,
            retry_scid: _,
            close: _,
            accept_queue: _,
            retx: _,
            retx_spare: _,
            handshake_done_due: _,
            new_tokens_due: _,
            new_tokens: _,
            path_response: _,
            off_path_responses: _,
            challenge: _,
            prev_path: _,
            early_short: _,
            room_wanted: _,
            resets_due: _,
            stops_due: _,
            send_queue: _,
            resets_unacked: _,
            windows_due: _,
            close_sent: _,
            drain_deadline: _,
            events: _,
            paced_until: _,
            in_flight: _,
            pto_count: _,
            probes: _,
            buffered: _,
            // Of the datagram being handled or built, set by each.
            rx_dcid: _,
            rx_from: _,
            rx_len: _,
            rx_non_probing: _,
            rx_zero_rtt: _,
            rx_ecn: _,
            path_only: _,
            ack_only: _,
            probe_only: _,
            tx_ecn: _,
            tx_eliciting: _,
            #[cfg(test)]
                reserved_out: _,
            #[cfg(test)]
                no_packets_in: _,
            // The rest.
            version,
            hs,
            spaces,
            key_phase,
            key_updates,
            own_key_updates,
            phase_first_sent,
            phase_acked,
            phase_sent,
            phase_first_received,
            aead_limits: (confidentiality, integrity),
            auth_failures,
            discarded: [initial_discarded, handshake_discarded, data_discarded],
            early,
            early_accepted,
            datagrams_dropped,
            local_cid,
            remote_cid,
            local_cids,
            next_local_seq,
            remote_cids,
            remote_seq,
            remote_token,
            retire_prior_to,
            path_dcid,
            original_dcid,
            remote_cid_set,
            peer_params,
            streams,
            bidi,
            uni,
            flow,
            next_token,
            confirmed,
            remote,
            stats,
            keep_alive_at,
            validated,
            bytes_in,
            opened,
            bytes_out,
            idle_deadline,
            rtt,
            cc,
            pacer,
            speedups,
            last_sent,
            lost_packets,
            app_limited,
            mtu,
            ecn,
            ce_events,
        } = self;
        p.u32(version);
        p.flags([
            key_phase,
            phase_acked,
            initial_discarded,
            handshake_discarded,
            data_discarded,
            early,
            early_accepted,
        ]);
        p.flags([remote_cid_set, confirmed, validated, app_limited]);
        hs.pack(p);
        spaces[2].pack(p);
        p.u32(key_updates);
        p.u32(own_key_updates);
        p.option_u64(phase_first_sent);
        p.option_u64(phase_first_received);
        p.u64s([phase_sent, confidentiality, integrity, auth_failures]);
        p.u64s([datagrams_dropped, next_local_seq, remote_seq]);
        p.u64s([retire_prior_to, bytes_in, opened, bytes_out]);
        p.u64s([lost_packets, ce_events]);
        for id in [local_cid, remote_cid, path_dcid, original_dcid] {
            p.cid(id);
        }
        issued(p, local_cids, [0; 16], |p, token| p.raw(token));
        issued(p, remote_cids, None, |p, token| {
            p.option(token, [0; 16], |p, t| p.raw(t))
        });
        p.option(remote_token, [0; 16], |p, t| p.raw(t));
        peer_params.get_or_insert(PeerParams::NONE).pack(p);
        bidi.pack(p);
        uni.pack(p);
        flow.pack(p);
        p.u32(next_token);
        address(p, remote);
        stats.pack(p);
        p.option_instant(keep_alive_at);
        p.instant(idle_deadline);
        p.instant(last_sent);
        rtt.pack(p);
        cc.pack(p);
        pacer.pack(p);
        let mut n = u32::from(*speedups);
        p.u32(&mut n);
        *speedups = n as u8;
        mtu.pack(p);
        ecn.pack(p);
        let mut len = streams.len();
        p.usize(&mut len);
        if p.is_loading() {
            for _ in 0..len {
                let mut id = 0;
                p.u64(&mut id);
                let mut s = Box::new(StreamState {
                    send: None,
                    recv: None,
                    early: false,
                    readable_queued: false,
                    writable_queued: false,
                });
                s.pack(p);
                streams.insert(StreamId(id), s);
            }
            self.state = State::Established;
        } else {
            for (id, s) in streams {
                p.u64(&mut { id.0 });
                s.pack(p);
            }
        }
    }
}

/// An address: how many bytes its IP has, 0 for none.
fn address(p: &mut Pack<'_>, v: &mut Option<SocketAddr>) {
    use std::net::IpAddr;
    let (mut len, mut ip, mut port, mut flow, mut scope) = (0, [0; 16], 0, 0, 0);
    match v {
        Some(SocketAddr::V4(a)) => {
            len = 4;
            ip[..4].copy_from_slice(&a.ip().octets());
            port = u32::from(a.port());
        }
        Some(SocketAddr::V6(a)) => {
            len = 16;
            ip = a.ip().octets();
            (port, flow, scope) = (u32::from(a.port()), a.flowinfo(), a.scope_id());
        }
        None => {}
    }
    p.usize(&mut len);
    p.raw(&mut ip[..len]);
    if len == 0 {
        *v = None;
        return;
    }
    p.u32(&mut port);
    if len == 4 {
        let [a, b, c, d, ..] = ip;
        *v = Some(SocketAddr::new(IpAddr::from([a, b, c, d]), port as u16));
    } else {
        p.u32(&mut flow);
        p.u32(&mut scope);
        let a = std::net::SocketAddrV6::new(ip.into(), port as u16, flow, scope);
        *v = Some(a.into());
    }
}

#[cfg(test)]
thread_local! {
    /// How many times a connection of this thread's tests was put away and
    /// brought back ([`Connection::nap`]).
    pub(crate) static NAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl Rest {
    /// What was written of the connection, which stays where it is.
    fn written(&mut self, shelves: &mut Shelves) -> Vec<u8> {
        let mut bytes = Vec::new();
        let elsewhere = shelves.put(&[]);
        shelves.take(std::mem::replace(&mut self.bytes, elsewhere), &mut bytes);
        let back = shelves.put(&bytes);
        shelves.take(std::mem::replace(&mut self.bytes, back), &mut Vec::new());
        bytes
    }
}

#[cfg(test)]
impl Connection {
    /// Puts the connection away and brings it back, if it can rest now. The
    /// unit tests of the engine do so at every datagram and timer, so that
    /// all of them also say that a rest changes nothing.
    pub(crate) fn nap(&mut self) {
        // Any time does without a previous key; with one, the time matters.
        let now = Instant::now();
        if self.prev_remote.is_some() || !self.can_rest(now) {
            return;
        }
        let before = self.told();
        let shelves = &mut Shelves::default();
        let mut rest = self.rest(now, shelves).expect("it can");
        let (written, timeout) = (rest.written(shelves), rest.timeout);
        let mut back = rest.wake(shelves);
        for (after, before) in back.told().lines().zip(before.lines()) {
            assert_eq!(after, before, "a rest changed the connection");
        }
        let again = back.rest(now, shelves);
        let mut again = again.expect("it could rest a moment ago");
        assert!(
            again.written(shelves) == written,
            "and reads back as it was written"
        );
        assert_eq!(again.timeout, timeout);
        let mut back = again.wake(shelves);
        (back.reserved_out, back.no_packets_in) = (self.reserved_out, self.no_packets_in);
        *self = back;
        NAPS.set(NAPS.get() + 1);
    }

    /// What the fields kept say, all but the keys, a line for each few.
    fn told(&self) -> String {
        let c = self;
        let parts: [&dyn std::fmt::Debug; 31] = [
            &c.peer_params,
            &(&c.local_cids, c.next_local_seq, c.local_cid, c.path_dcid),
            &(&c.remote_cids, c.remote_seq, c.remote_cid, c.remote_token),
            &(c.retire_prior_to, c.original_dcid, c.remote_cid_set),
            &(c.key_phase, c.phase_first_sent, c.phase_acked, c.phase_sent),
            &(c.phase_first_received, c.key_updates, c.own_key_updates),
            &(c.aead_limits, c.auth_failures, c.discarded, c.version),
            &(c.early, c.early_accepted, c.confirmed, c.validated),
            &(c.bytes_in, c.bytes_out, c.opened, c.lost_packets),
            &(c.ce_events, c.next_token, c.datagrams_dropped, c.speedups),
            &(c.idle_deadline, c.keep_alive_at, c.last_sent),
            &(&c.flow, &c.bidi, &c.uni),
            &c.streams,
            &(&c.rtt, &c.cc, &c.pacer, c.app_limited),
            &(&c.mtu, &c.ecn, c.remote),
            &c.stats,
            &c.hs.alpn(),
            &c.spaces[2],
            &c.next_timeout(),
            // What a rest leaves out, which must have been empty.
            &(c.state, c.close.is_some(), c.close_sent, c.drain_deadline),
            &(
                c.keys.each_ref().map(Option::is_some),
                c.next_keys.is_some(),
            ),
            &(
                c.next_secrets.is_some(),
                c.prev_remote.is_some(),
                c.zero_rtt.is_some(),
            ),
            &(c.hs.settled(), c.remembered.is_some(), c.early_short.len()),
            &(c.datagrams_in.len(), c.datagrams_out.len(), c.in_flight),
            &(&c.new_cids_due, &c.retires_due, c.server_scid, c.retry_scid),
            &(
                &c.token,
                &c.new_tokens_due,
                &c.new_tokens,
                c.handshake_done_due,
            ),
            &(&c.path_response, &c.off_path_responses, c.challenge),
            &(
                c.prev_path.is_some(),
                c.room_wanted,
                c.events.len(),
                c.buffered,
            ),
            &(
                &c.resets_due,
                &c.stops_due,
                c.send_queue.is_empty(),
                &c.resets_unacked,
            ),
            &(&c.windows_due, &c.accept_queue, c.retx.len()),
            &(c.paced_until, c.pto_count, c.probes),
        ];
        let told: String = parts.iter().map(|p| format!("{p:?}\n")).collect();
        // Where an empty range of received bytes would have begun means
        // nothing.
        let mut told = told.split("last: (");
        let mut kept = told.next().unwrap_or_default().to_owned();
        for part in told {
            let digits = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
            let empty = part[digits..].starts_with(", [])");
            kept += "last: (";
            kept += if empty { &part[digits..] } else { part };
        }
        kept
    }
}
