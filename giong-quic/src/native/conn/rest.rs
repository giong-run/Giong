//! A connection at rest: one that has been silent for a while, owes the
//! peer nothing and waits for nothing but the peer, put away in under a
//! kilobyte instead of the ten that a [`Connection`] takes with its keys
//! and streams. Its numbers become a run of bytes ([`super::super::pack`]),
//! its keys what they were made of ([`super::super::keys`]). The next
//! datagram, call or timer brings it back as it was ([`Rest::wake`]).

use std::mem::take;
use std::rc::Rc;
use std::time::Instant;

use giong::shelf::{take_out, Place, Record, Shelves, Spares};
use rustls::quic::Secrets;

use super::super::cid::{ConnectionId, Issued};
use super::super::keys::{self, Again, Raw};
use super::super::pack::Pack;
use super::super::space::Sent;
use super::*;

/// The room to unpack a connection in: enough for most, and no more than what
/// glibc keeps at hand for the next one.
const PACKED: usize = 1000;

/// The most bytes a connection is packed in; one that could need more
/// ([`Connection::packed_most`]) stays awake. How many streams it has is up to
/// its peer, within [`Config::max_streams_bidi`], and little is won by putting
/// away one that has much. Some fifty streams, usually packed in a quarter of
/// it.
const MOST: usize = 8 * 1024;
const _: () = assert!(MOST <= Record::MOST);

/// Where connections at rest lie, and the blocks that they left and those
/// that come back take.
#[derive(Default)]
pub struct Cupboard {
    shelves: Shelves,
    keys: Spares<Again>,
    /// No more than there are blocks in `keys`.
    rooms: Vec<Room>,
    /// What a connection is packed in, and unpacked from, empty in between.
    bytes: Vec<u8>,
}

impl Cupboard {
    /// [`Spares::settle`]: to be called every now and then.
    pub fn settle(&mut self) {
        self.keys.settle();
        self.rooms.truncate(self.keys.len());
        self.rooms.shrink_to(self.keys.len());
        if self.keys.is_empty() {
            self.bytes = Vec::new();
        }
    }
}

/// Streams as new, for the map that holds them in boxes: the boxes are what
/// is kept.
#[allow(clippy::vec_box)]
type Blanks = Vec<Box<StreamState>>;

/// The lists of a connection put away, empty, with the room they had: the
/// next one that comes back does not have to ask the allocator for each. None
/// of the connection is left in them.
#[derive(Default)]
struct Room {
    streams: Blanks,
    sent: VecDeque<Sent>,
    events: VecDeque<Event>,
    accept_queue: VecDeque<StreamId>,
    local_cids: Issued<[u8; 16]>,
    remote_cids: Issued<Option<[u8; 16]>>,
    retx: Records,
    retx_spare: Vec<Vec<Retx>>,
    send_queue: SendQueue,
}

/// The longest list that is kept, and the most streams: a connection with a
/// request now and then needs no more.
const ROOM: usize = 32;

impl Room {
    /// The lists of `c`, which was just put away.
    fn of(c: &mut Connection) -> Room {
        let mut room = Room {
            streams: Blanks::new(),
            sent: take(c.spaces[2].sent_room()),
            events: take(&mut c.events),
            accept_queue: take(&mut c.accept_queue),
            local_cids: take(&mut c.local_cids),
            remote_cids: take(&mut c.remote_cids),
            retx: take(&mut c.retx),
            retx_spare: take(&mut c.retx_spare),
            send_queue: take(&mut c.send_queue),
        };
        macro_rules! empty {
            ($($list:ident)*) => {$(
                room.$list.clear();
                if room.$list.capacity() > ROOM {
                    room.$list = Default::default();
                }
            )*};
        }
        empty!(sent events accept_queue local_cids remote_cids retx);
        room.retx_spare.truncate(4);
        room.retx_spare.retain(|r| r.capacity() <= ROOM);
        debug_assert!(room.send_queue.is_empty());
        let streams = take(&mut c.streams).into_values().take(ROOM);
        room.streams.extend(streams.map(|mut s| {
            *s = StreamState::default();
            s
        }));
        room
    }

    /// Gives them to `c`, which has none yet. Returns the streams.
    fn furnish(self, c: &mut Connection) -> Blanks {
        *c.spaces[2].sent_room() = self.sent;
        c.events = self.events;
        c.accept_queue = self.accept_queue;
        c.local_cids = self.local_cids;
        c.remote_cids = self.remote_cids;
        c.retx = self.retx;
        c.retx_spare = self.retx_spare;
        c.send_queue = self.send_queue;
        self.streams
    }
}

/// A [`Connection`] put away ([`Connection::try_rest`]).
pub struct Rest {
    config: Rc<Config>,
    next_secrets: Secrets,
    keys: Put,
    /// What the times in `bytes` are written against: the connection's next
    /// timeout, if `timed`.
    base: Instant,
    /// Not without an idle timeout.
    timed: bool,
    /// Where the keys' secrets are, and then the fields.
    bytes: Place,
}

/// The 1-RTT keys of a connection at rest, and the next key phase's if they
/// were made.
enum Put {
    /// Their secrets are the first of [`Rest::bytes`]; whether the next key
    /// phase's are among them.
    Away(&'static keys::Suite, bool),
    /// Made elsewhere (a TLS configuration of the application's own): as
    /// they are.
    Aside(Box<(SpaceKeys, Option<PacketKeySet>)>),
}

impl Rest {
    /// When the connection is to be woken for its timers.
    pub fn next_timeout(&self) -> Option<Instant> {
        self.timed.then_some(self.base)
    }

    /// The connection as it was, from the `cupboard` it was put in.
    pub fn wake(self, cupboard: &mut Cupboard) -> Connection {
        let Cupboard {
            shelves,
            keys: blocks,
            rooms,
            bytes,
        } = cupboard;
        let none = ConnectionId::default();
        let mut c = Connection::blank(
            Initiator::Server,
            self.config,
            Handshake::over(),
            none,
            none,
            none,
            self.base,
        );
        bytes.reserve(PACKED);
        shelves.take(self.bytes, bytes);
        let mut fields = &bytes[..];
        match self.keys {
            Put::Away(suite, next) => {
                let secrets;
                (secrets, fields) = fields.split_at(Raw::bytes_len(suite, next));
                let keys = blocks.boxed(Raw::from_bytes(suite, next, secrets).keys());
                c.keys[2] = Some(SpaceKeys::Again(keys));
            }
            Put::Aside(keys) => {
                c.keys[2] = Some(keys.0);
                c.next_keys = keys.1;
            }
        }
        let room = rooms.pop().unwrap_or_default();
        let mut streams = room.furnish(&mut c);
        c.fields(&mut Pack::load(fields, self.base), &mut streams);
        keys::wipe(bytes);
        bytes.clear();
        c.next_secrets = Some(self.next_secrets);
        c.handshake_until = None;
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
    p.count(&mut len);
    if p.is_loading() {
        ids.reserve(len);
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
            grease_quic_bit,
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
        p.flags([disable_active_migration, grease_quic_bit]);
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
    /// Whether the connection could be put away now ([`Connection::try_rest`]).
    pub fn can_rest(&self, now: Instant) -> bool {
        // Most likely to say no first.
        self.side == Initiator::Server
            && self.state == State::Established
            && self.confirmed
            && self.in_flight == 0
            && self.events.is_empty()
            && self.keys[2].is_some()
            && self.next_secrets.is_some()
            // The peer's previous key is only kept for a while, and nothing
            // but the next packet looks whether it is over.
            && (self.prev_remote.is_none() || self.prev_remote_until.is_some_and(|t| now >= t))
            && self.reordering.is_settled(now)
            && self.hs.settled()
            && self.packed_most() <= MOST
            && self.is_quiet()
    }

    /// The most bytes the connection can take at rest, by what it has of what
    /// there can be several of: its keys' secrets and [`Connection::fields`],
    /// were each number as long as they get.
    fn packed_most(&self) -> usize {
        const N: usize = Pack::NUMBER;
        // Its number, five of each half, and the flags.
        const STREAM: usize = N + 5 * N + 5 * N + 8;
        const LOCAL: usize = N + Pack::CID + 16;
        const REMOTE: usize = N + Pack::CID + 1 + 16;
        const REST: usize = Raw::MOST + 1622;
        REST + self.hs.packed()
            + self.spaces[2].received_packed()
            + self.local_cids.len() * LOCAL
            + self.remote_cids.len() * REMOTE
            + self.streams.len() * STREAM
    }

    /// The connection put away, to come back with [`Rest::wake`]; `None`
    /// while it owes the peer something or waits for an answer, has
    /// something for the application, or is a client's (whose TLS connection
    /// stays). Most of it goes in the `cupboard`. What is left behind is of no
    /// use: drop it.
    pub fn try_rest(&mut self, now: Instant, cupboard: &mut Cupboard) -> Option<Rest> {
        if !self.can_rest(now) {
            return None;
        }
        self.put_away(now, cupboard)
    }

    /// [`Connection::try_rest`], of one that can.
    fn put_away(&mut self, now: Instant, cupboard: &mut Cupboard) -> Option<Rest> {
        let Cupboard {
            shelves,
            keys: blocks,
            rooms,
            bytes,
        } = cupboard;
        let timeout = self.next_timeout();
        let base = timeout.unwrap_or(now);
        // All it can take: growing would leave a copy of the secrets behind.
        bytes.reserve(self.packed_most());
        let room = bytes.capacity();
        // First a copy of everything: until it is on the shelf, the connection
        // is as it was.
        let raw = match (self.keys[2].as_ref()?, &self.raw_keys) {
            (SpaceKeys::Again(keys), _) => Some(keys.raw()),
            (SpaceKeys::Made(_), raw) => raw.as_deref(),
        };
        let next = self.next_remote().is_some();
        let raw = raw.filter(|raw| raw.has_next() == next);
        let away = raw.map(|raw| {
            raw.to_bytes(bytes);
            Put::Away(raw.suite(), next)
        });
        self.fields(&mut Pack::save(bytes, base), &mut Vec::new());
        debug_assert_eq!(bytes.capacity(), room, "more than it can take");
        let kept = Record::new(&bytes[..]).map(|record| shelves.put(&record));
        keys::wipe(bytes);
        bytes.clear();
        let kept = kept?;
        let mut keeps = false;
        self.raw_keys = None;
        let keys = match (self.keys[2].take()?, away) {
            (SpaceKeys::Again(keys), Some(away)) => {
                keeps = blocks.keep(keys);
                away
            }
            (SpaceKeys::Made(_), Some(away)) => away,
            (keys, None) => Put::Aside(Box::new((keys, self.next_keys.take()))),
        };
        if keeps {
            rooms.push(Room::of(self));
        }
        Some(Rest {
            config: self.config.clone(),
            next_secrets: take_out(&mut self.next_secrets)?,
            keys,
            base,
            timed: timeout.is_some(),
            bytes: kept,
        })
    }

    /// Whether every field that [`Connection::fields`] leaves out is as in
    /// a new connection.
    fn is_quiet(&self) -> bool {
        self.keys[0].is_none()
            && self.keys[1].is_none()
            && self.zero_rtt.is_none()
            && self.zero_rtt_until.is_none()
            && self.handshake_until.is_none()
            && self.remembered.is_none()
            && self.datagrams_in.is_empty()
            && self.datagrams_out.is_empty()
            && self.new_cids_due.is_empty()
            && self.retires_due.is_empty()
            && self.probed.is_empty()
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
            && self.old_path.is_none()
            && self.path_given_up.is_none()
            && self.early_short.is_empty()
            && !self.room_wanted
            && self.resets_due.is_empty()
            && self.stops_due.is_empty()
            && self.send_queue.is_empty()
            && self.stops_heard.is_empty()
            && !self.wake_writers
            && self.windows_due.is_empty()
            && self.blocked_due.is_empty()
            && !self.flow.max_data_due
            && !self.bidi.max_streams_due
            && !self.uni.max_streams_due
            && !self.close_sent
            && !self.given_up
            && self.drain_deadline.is_none()
            && self.paced_until.is_none()
            && !self.pacer.catches_up()
            && self.pto_count == 0
            && self.probes == [0; 3]
            && self.buffered == 0
            && self.spaces[2].is_quiet()
            && self.streams.values().all(|s| s.is_quiet())
    }

    /// The fields a connection at rest keeps, written or read. Its streams
    /// are read into those of `spare` first.
    fn fields(&mut self, p: &mut Pack<'_>, spare: &mut Blanks) {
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
            zero_rtt_until: _,
            handshake_until: _,
            remembered: _,
            datagrams_in: _,
            datagrams_in_bytes: _,
            datagrams_out: _,
            datagrams_out_bytes: _,
            new_cids_due: _,
            retires_due: _,
            probed: _,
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
            old_path: _,
            path_given_up: _,
            early_short: _,
            room_wanted: _,
            resets_due: _,
            stops_due: _,
            send_queue: _,
            stops_heard: _,
            wake_writers: _,
            windows_due: _,
            blocked_due: _,
            close_sent: _,
            given_up: _,
            heard_closing: _,
            drain_deadline: _,
            events: _,
            paced_until: _,
            in_flight: _,
            // Counted anew: the peer has everything.
            burst: _,
            pto_count: _,
            // No ACK of what was sent before it can come.
            last_pto: _,
            probes: _,
            buffered: _,
            // Of the datagram being handled or built, set by each.
            rx_dcid: _,
            rx_from: _,
            rx_len: _,
            rx_non_probing: _,
            rx_refused: _,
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
            peer_scid,
            peer_params,
            streams,
            bidi,
            uni,
            flow,
            next_token,
            confirmed,
            remote,
            answered_past_window,
            paths,
            moves: (moves, moves_end),
            stats,
            keep_alive_at,
            validated,
            bytes_in,
            opened,
            bytes_out,
            idle_deadline,
            idle_restart,
            rtt,
            cc,
            reordering,
            pacer,
            speedups,
            last_sent,
            lost_packets,
            resend_now,
            app_limited,
            window_filled,
            held_back,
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
        p.flags([idle_restart, answered_past_window, resend_now]);
        hs.pack(p);
        spaces[2].pack(p);
        p.u32(key_updates);
        p.u32(own_key_updates);
        p.option_u64(phase_first_sent);
        p.option_u64(phase_first_received);
        p.u64s([phase_sent, confidentiality, integrity, auth_failures]);
        p.u64s([datagrams_dropped, next_local_seq, remote_seq]);
        p.u64s([retire_prior_to, bytes_in, opened, bytes_out]);
        p.u64s([lost_packets, ce_events, moves_end]);
        p.u64s([window_filled, held_back]);
        for id in [local_cid, remote_cid, path_dcid, original_dcid] {
            p.cid(id);
        }
        p.option(peer_scid, ConnectionId::default(), Pack::cid);
        p.u32(paths);
        p.u32(moves);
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
        p.option_instant(idle_deadline);
        p.instant(last_sent);
        rtt.pack(p);
        cc.pack(p);
        reordering.pack(p);
        pacer.pack(p);
        p.u8(speedups);
        mtu.pack(p);
        ecn.pack(p);
        let mut len = streams.len();
        p.count(&mut len);
        if p.is_loading() {
            for _ in 0..len {
                let mut id = 0;
                p.u64(&mut id);
                let mut s = spare.pop().unwrap_or_default();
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

/// An address, if there is one: whether it is of IPv6, then its parts.
fn address(p: &mut Pack<'_>, v: &mut Option<SocketAddr>) {
    use std::net::{IpAddr, SocketAddrV6};
    let (mut some, mut six) = (v.is_some(), false);
    let (mut ip, mut port, mut flow, mut scope) = ([0; 16], 0, 0, 0);
    match v {
        Some(SocketAddr::V4(a)) => {
            ip[..4].copy_from_slice(&a.ip().octets());
            port = a.port();
        }
        Some(SocketAddr::V6(a)) => {
            six = true;
            ip = a.ip().octets();
            (port, flow, scope) = (a.port(), a.flowinfo(), a.scope_id());
        }
        None => {}
    }
    p.flags([&mut some, &mut six]);
    if !some {
        *v = None;
        return;
    }
    p.raw(&mut ip[..if six { 16 } else { 4 }]);
    p.u16(&mut port);
    *v = Some(if six {
        p.u32(&mut flow);
        p.u32(&mut scope);
        SocketAddrV6::new(ip.into(), port, flow, scope).into()
    } else {
        let [a, b, c, d, ..] = ip;
        SocketAddr::new(IpAddr::from([a, b, c, d]), port)
    });
}

#[cfg(test)]
thread_local! {
    /// How many times a connection of this thread's tests was put away and
    /// brought back ([`Connection::nap`]).
    pub(crate) static NAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Where they lay: each comes back in what another left.
    static CUPBOARD: std::cell::RefCell<Cupboard> = std::cell::RefCell::default();
}

#[cfg(test)]
impl Rest {
    pub(crate) fn keys_away(&self) -> bool {
        matches!(self.keys, Put::Away(..))
    }

    /// What was written of the connection, which stays where it is.
    fn written(&mut self, shelves: &mut Shelves) -> Vec<u8> {
        let mut bytes = Vec::new();
        let put = |shelves: &mut Shelves, bytes: &[u8]| {
            shelves.put(&Record::new(bytes).expect("as long as it was"))
        };
        let elsewhere = put(shelves, &[]);
        shelves.take(std::mem::replace(&mut self.bytes, elsewhere), &mut bytes);
        let back = put(shelves, &bytes);
        shelves.take(std::mem::replace(&mut self.bytes, back), &mut Vec::new());
        bytes
    }
}

/// `told` without where an empty range of received bytes would have begun,
/// which means nothing.
#[cfg(test)]
fn read_from(told: &str) -> String {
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

#[cfg(test)]
impl Connection {
    /// Gives every field that a rest keeps a value of its own, far from what
    /// it starts as.
    pub(crate) fn fill(&mut self, base: Instant) {
        self.fields(&mut Pack::fill(base), &mut Vec::new());
        // Set in every connection that is not at rest.
        self.flow.max_data_due = false;
        self.bidi.max_streams_due = false;
        self.uni.max_streams_due = false;
        // Set in a new one.
        (self.app_limited, self.idle_restart) = (false, false);
    }

    /// [`Connection::packed_most`], and the same as counted from the fields.
    pub(crate) fn packed_and_counted(&mut self) -> (usize, usize) {
        let count = |p: &mut Pack<'static>| self.fields(p, &mut Vec::new());
        let fields = Pack::most(Instant::now(), count);
        (self.packed_most(), Raw::MOST + fields)
    }

    /// Puts the connection away and brings it back, if it can rest now. The
    /// unit tests of the engine do so at every datagram and timer, so that
    /// all of them also say that a rest changes nothing.
    pub(crate) fn nap(&mut self) {
        if self.rx_from.is_some() {
            // In the middle of a datagram, whose address does not go along.
            return;
        }
        // Any time does without a previous key; with one, the time matters.
        let now = Instant::now();
        if self.prev_remote.is_some() || self.reordering.may_undo() || !self.can_rest(now) {
            return;
        }
        let show = |field: &dyn std::fmt::Debug| read_from(&format!("{field:?}"));
        let before = self.told(show);
        let mut cupboard = CUPBOARD.take();
        let shelves = &mut cupboard;
        let mut rest = self.try_rest(now, shelves).expect("it can");
        let (written, timeout) = (rest.written(&mut shelves.shelves), rest.next_timeout());
        let mut back = rest.wake(shelves);
        for (after, before) in back.told(show).iter().zip(&before) {
            assert_eq!(after, before, "a rest changed the connection");
        }
        let again = back.try_rest(now, shelves);
        let mut again = again.expect("it could rest a moment ago");
        // The streams in whatever order the map has them now.
        let sorted = |mut bytes: Vec<u8>| {
            bytes.sort_unstable();
            bytes
        };
        assert!(
            sorted(again.written(&mut shelves.shelves)) == sorted(written),
            "and reads back as it was written"
        );
        assert_eq!(again.next_timeout(), timeout);
        let mut back = again.wake(shelves);
        (back.reserved_out, back.no_packets_in) = (self.reserved_out, self.no_packets_in);
        *self = back;
        cupboard.settle();
        CUPBOARD.set(cupboard);
        NAPS.set(NAPS.get() + 1);
    }

    /// Every field by its name, as `show` puts it, but for those that say
    /// nothing of a connection between two datagrams. A new field has to be
    /// named here, among the kept ones if [`Connection::fields`] keeps it:
    /// those must all come back other than in a new connection
    /// (`every_field_is_kept`).
    pub(crate) fn told(&self, show: fn(&dyn std::fmt::Debug) -> String) -> Vec<Told> {
        macro_rules! tell {
            (
                kept { $($kept:ident)* }
                as_new { $($new:ident)* }
                in_part { $($part:ident: $shown:expr,)* }
                passing { $($passing:ident)* }
            ) => {{
                let Connection { $($kept,)* $($new,)* $($part,)* $($passing: _,)* } = self;
                vec![
                    $((stringify!($kept), true, show($kept)),)*
                    $((stringify!($new), false, show($new)),)*
                    $((stringify!($part), false, show(&$shown)),)*
                ]
            }};
        }
        let of = |keys: &Option<SpaceKeys>| keys.is_some();
        let alpn = ("alpn", true, show(&self.hs.alpn()));
        let next = ("next_timeout", true, show(&self.next_timeout()));
        let keys = ("next_remote", false, show(&self.next_remote().is_some()));
        // In order, whatever the map's is.
        let streams: std::collections::BTreeMap<_, _> = self.streams.iter().collect();
        let streams = ("streams", true, show(&streams));
        let mut told = tell! {
            kept {
                version spaces key_phase key_updates own_key_updates phase_first_sent
                phase_acked phase_sent phase_first_received aead_limits auth_failures
                discarded early early_accepted datagrams_dropped local_cid remote_cid
                local_cids next_local_seq remote_cids remote_seq remote_token
                retire_prior_to path_dcid original_dcid remote_cid_set peer_scid
                peer_params bidi uni flow next_token confirmed remote
                answered_past_window paths moves
                stats keep_alive_at validated bytes_in opened bytes_out idle_deadline
                idle_restart rtt cc reordering pacer speedups last_sent lost_packets
                resend_now app_limited window_filled held_back mtu ecn ce_events
            }
            as_new {
                side state prev_remote_until zero_rtt_until handshake_until remembered
                datagrams_in datagrams_in_bytes datagrams_out datagrams_out_bytes
                new_cids_due retires_due probed token retry_scid accept_queue retx
                handshake_done_due new_tokens_due new_tokens path_response
                off_path_responses room_wanted resets_due stops_due
                stops_heard wake_writers windows_due blocked_due close_sent
                given_up heard_closing path_given_up
                drain_deadline events paced_until in_flight pto_count probes buffered
            }
            in_part {
                send_queue: send_queue.is_empty(),
                hs: hs.settled(),
                keys: keys.each_ref().map(of),
                next_secrets: next_secrets.is_some(),
                prev_remote: prev_remote.is_some(),
                zero_rtt: zero_rtt.is_some(),
                close: close.is_some(),
                challenge: challenge.is_some(),
                prev_path: prev_path.is_some(),
                old_path: old_path.is_some(),
                early_short: early_short.len(),
            }
            passing {
                burst config last_pto next_keys raw_keys retx_spare streams
                rx_dcid rx_from rx_len rx_non_probing rx_refused rx_zero_rtt rx_ecn
                path_only ack_only probe_only tx_ecn tx_eliciting
                reserved_out no_packets_in
            }
        };
        told.extend([streams, alpn, next, keys]);
        told
    }

    /// The secrets of the 1-RTT keys and the next ones.
    pub(crate) fn secrets(&self) -> Vec<u8> {
        let raw = match (&self.keys[2], &self.raw_keys) {
            (Some(SpaceKeys::Again(keys)), _) => keys.raw(),
            (_, raw) => raw.as_ref().expect("keys made here"),
        };
        let mut bytes = Vec::new();
        raw.to_bytes(&mut bytes);
        bytes
    }
}

/// A field's name, whether a rest keeps it, and what it says.
#[cfg(test)]
pub(crate) type Told = (&'static str, bool, String);
