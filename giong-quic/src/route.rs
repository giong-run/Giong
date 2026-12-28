//! Datagrams that reach the wrong endpoint of an address go to the one that
//! owns their connection.
//!
//! Every server worker binds its own socket to the same address, and the
//! kernel picks the socket by the sender's address. A client whose address
//! changes (NAT rebinding, Wi-Fi to cellular) can so land on a worker that
//! does not know its connection. The connection IDs a giong endpoint
//! issues name it ([`crate::native::cid`]), which is enough to pass the
//! datagram on, with no table of connections shared between workers.
//!
//! The same happens on one worker when a service binds its new endpoint
//! before it drops the old: the kernel spreads the old one's clients over
//! both sockets from then on. Without the endpoint's place in the ID, the
//! new one answered their packets with stateless resets, which were valid.
//! And the old one's socket goes on receiving until its last connection is
//! gone: it passes the clients that would open a new one on too.
//!
//! A client's first Initial packets stay where the kernel put them: their
//! destination connection ID is the client's choice, which names no one.
//! Only an endpoint that is closed, which takes no new client, passes them
//! on to one that does.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use bytes::BytesMut;
use giong::net::Heard;
use giong::sync::mpsc::{bounded, Receiver, Sender, TrySendError};
use quinn_proto::{ConnectionId, ConnectionIdGenerator, InvalidCid};

use crate::depth::Pool;
use crate::native::cid::{self, owner, Entropy, Home};

/// Datagrams one endpoint holds from the others before it drops new ones, as a
/// full socket buffer would.
const QUEUE: usize = 1024;

/// Bytes of datagrams one endpoint holds from the others, at most: a receive
/// with GRO is up to 64 KiB, so `QUEUE` of them alone would let a worker
/// that falls behind hold 64 MiB. The kernel bounds the same traffic to
/// the socket's receive buffer. The connection IDs that steer a datagram
/// are plaintext, so anyone can aim datagrams at one worker.
const QUEUE_BYTES: usize = 4 << 20;

/// A datagram on its way to the endpoint that owns its connection. Its
/// bytes are copied once, by the endpoint that received it, into what the
/// owner hands to QUIC.
pub(crate) struct Forwarded {
    pub(crate) data: BytesMut,
    pub(crate) from: Heard,
    pub(crate) ecn: u8,
    pub(crate) segment: Option<usize>,
    /// The local address it was sent to, on a wildcard bind.
    pub(crate) local: Option<std::net::IpAddr>,
}

/// An endpoint among those bound to its address.
struct Seat {
    id: u64,
    worker: u16,
    home: Home,
    /// Takes new connections: it is not closed.
    open: bool,
    /// The key of its Retry tokens, which its configuration's clones share.
    tokens: TokenSecret,
    peer: Peer,
    pool: Arc<Pool>,
}

/// What address validation tokens are made with.
type TokenSecret = Arc<[u8; 64]>;

/// The endpoints bound to one address, in the order they were bound. A
/// worker normally has one.
type Group = Vec<Seat>;

/// Where an endpoint takes datagrams from the others.
#[derive(Clone)]
struct Peer {
    tx: Sender<Forwarded>,
    /// Bytes in its queue, shared with its [`Inbox`]: senders add before
    /// they copy, so a full queue costs no allocation.
    held: Arc<AtomicUsize>,
}

/// The datagrams the other endpoints pass on to this one.
pub(crate) struct Inbox {
    rx: Receiver<Forwarded>,
    held: Arc<AtomicUsize>,
}

impl Inbox {
    pub(crate) async fn recv(&mut self) -> Option<Forwarded> {
        let d = self.rx.recv().await?;
        Some(self.took(d))
    }

    pub(crate) fn try_recv(&mut self) -> Option<Forwarded> {
        self.rx.try_recv().ok().map(|d| self.took(d))
    }

    fn took(&self, d: Forwarded) -> Forwarded {
        self.held.fetch_sub(d.data.len(), Ordering::Relaxed);
        d
    }
}

fn groups() -> &'static Mutex<HashMap<SocketAddr, Group>> {
    static GROUPS: OnceLock<Mutex<HashMap<SocketAddr, Group>>> = OnceLock::new();
    GROUPS.get_or_init(Default::default)
}

/// Goes up whenever an endpoint joins, closes or leaves, so that the others
/// look their peers up again.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Names every member, so that one can leave its group's list.
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Closes a server endpoint for new clients, from wherever its handle is.
pub(crate) struct Door {
    addr: SocketAddr,
    id: u64,
}

impl Door {
    /// The endpoint takes no more connections: from now on a client's first
    /// packets go to one that does.
    pub(crate) fn close(&self) {
        let mut groups = groups().lock().unwrap_or_else(|e| e.into_inner());
        let group = groups.get_mut(&self.addr).into_iter().flatten();
        for seat in group.filter(|s| s.id == self.id) {
            seat.open = false;
        }
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// A server endpoint's place among the endpoints bound to its address, and
/// what the others pass on to it.
pub(crate) type Route = (Member, Inbox);

/// A server endpoint's place among the endpoints bound to its address.
pub(crate) struct Member {
    addr: SocketAddr,
    id: u64,
    home: Home,
    seen: u64,
    peers: HashMap<Home, Peer>,
    tokens: TokenSecret,
    pool: Arc<Pool>,
    /// Where a client's first packets may go: of every worker, the first
    /// endpoint that is open, sorted, and whether that takes the tokens of
    /// this one; kept with `peers` so that an Initial packet allocates
    /// nothing.
    takers: Vec<(Home, bool)>,
}

impl Member {
    /// Joins the endpoints bound to `addr`; gives where the datagrams the
    /// others pass on arrive.
    pub(crate) fn join(addr: SocketAddr, worker: u16, tokens: &TokenSecret) -> Route {
        let (tx, rx) = bounded(QUEUE);
        let held = Arc::new(AtomicUsize::new(0));
        let inbox = Inbox {
            rx,
            held: held.clone(),
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut groups = groups().lock().unwrap_or_else(|e| e.into_inner());
        let group = groups.entry(addr).or_default();
        // The worker's lowest place that is free, or one of the next
        // worker's: endpoints of one worker that drain for days may be more
        // than an ID has places for, and no two may share one.
        let home = (0..=u16::MAX)
            .map(|n| worker.wrapping_add(n))
            .flat_map(|worker| (0..cid::PLACES).map(move |place| Home { worker, place }))
            .find(|home| group.iter().all(|s| s.home != *home))
            .expect("fewer endpoints on one address than 2^22");
        let pool = group.first().map(|s| s.pool.clone()).unwrap_or_default();
        group.push(Seat {
            id,
            worker,
            home,
            open: true,
            tokens: tokens.clone(),
            peer: Peer { tx, held },
            pool: pool.clone(),
        });
        GENERATION.fetch_add(1, Ordering::Release);
        let member = Member {
            addr,
            id,
            home,
            // Looked up at the first datagram that needs it.
            seen: u64::MAX,
            peers: HashMap::new(),
            tokens: tokens.clone(),
            pool,
            takers: Vec::new(),
        };
        (member, inbox)
    }

    /// What the endpoint's connection IDs name.
    pub(crate) fn home(&self) -> Home {
        self.home
    }

    /// What the sockets of the address share.
    pub(crate) fn pool(&self) -> Arc<Pool> {
        self.pool.clone()
    }

    /// What closes the endpoint for new clients.
    pub(crate) fn door(&self) -> Door {
        Door {
            addr: self.addr,
            id: self.id,
        }
    }

    /// Passes a client's first packet, which came to this endpoint while it
    /// is closed, on to an open one. `false` if there is none: the client
    /// is to be refused, and not left to wait.
    pub(crate) fn pass_new(&mut self, d: &Forwarded) -> bool {
        let Some(dcid) = cid::long_dcid(&d.data) else {
            return false;
        };
        self.refresh();
        // One that names this endpoint has a token of its Retry, which is
        // nothing to an endpoint with another key.
        let retried = cid::home_of(dcid) == Some(self.home);
        self.taker(dcid, retried)
            .is_some_and(|home| self.forward(home, &d.data, (d.from, d.local), d.ecn, None))
    }

    /// Takes what one receive brought (`segment` bytes a datagram, the last
    /// one maybe shorter): passes on what belongs to another endpoint, and
    /// gives the rest to `here`. Datagrams received as one mostly go the
    /// same way, as one; when they do not, each goes its own.
    pub(crate) fn deliver(
        &mut self,
        data: &[u8],
        segment: Option<usize>,
        from: (Heard, Option<IpAddr>),
        ecn: u8,
        mut here: impl FnMut(&[u8], Option<usize>),
    ) {
        let whole = segment.unwrap_or(data.len()).max(1);
        let mut chunks = data.chunks(whole);
        let first = chunks.next().and_then(|d| self.elsewhere(d));
        let (step, segment) = if chunks.all(|d| self.elsewhere(d) == first) {
            (data.len().max(1), segment)
        } else {
            (whole, None)
        };
        for part in data.chunks(step) {
            // Kept here when that endpoint is not there: the packet is
            // then answered as any that is not known.
            let passed = self
                .elsewhere(part)
                .is_some_and(|home| self.forward(home, part, from, ecn, segment));
            if !passed {
                here(part, segment);
            }
        }
    }

    /// The endpoint a datagram belongs to, when it is another than this
    /// one.
    fn elsewhere(&mut self, datagram: &[u8]) -> Option<Home> {
        // On Linux the kernel keeps a client on one endpoint. On macOS the
        // workers' sockets are one socket, and each datagram goes to the
        // worker that reads first.
        let spread = cfg!(not(target_os = "linux"));
        owner(datagram, self.home).or_else(|| self.long_owner(datagram, spread))
    }

    /// Passes a datagram (`data`, received from `from`, at the local address
    /// beside it on a wildcard bind) on to the endpoint `home`. `false` if
    /// there is none on this address (a connection ID from before a
    /// restart, or bytes that only look like one). A datagram for an
    /// endpoint whose queue is full, in datagrams or in bytes, is dropped,
    /// as the network drops, before it is copied.
    fn forward(
        &mut self,
        home: Home,
        data: &[u8],
        (from, local): (Heard, Option<IpAddr>),
        ecn: u8,
        segment: Option<usize>,
    ) -> bool {
        self.refresh();
        let Some(peer) = self.peers.get(&home) else {
            return false;
        };
        let len = data.len();
        if peer.held.fetch_add(len, Ordering::Relaxed) + len > QUEUE_BYTES {
            peer.held.fetch_sub(len, Ordering::Relaxed);
            return true;
        }
        let datagram = Forwarded {
            data: BytesMut::from(data),
            from,
            ecn,
            segment,
            local,
        };
        match peer.tx.try_send(datagram) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                peer.held.fetch_sub(len, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Closed(_)) => {
                peer.held.fetch_sub(len, Ordering::Relaxed);
                false
            }
        }
    }

    /// Looks the other endpoints of the address up again if one joined,
    /// closed or left since the last time.
    fn refresh(&mut self) {
        let now = GENERATION.load(Ordering::Acquire);
        if self.seen == now {
            return;
        }
        let groups = groups().lock().unwrap_or_else(|e| e.into_inner());
        self.peers.clear();
        self.takers.clear();
        let mut workers = Vec::new();
        for seat in groups.get(&self.addr).into_iter().flatten() {
            if seat.id != self.id {
                self.peers.insert(seat.home, seat.peer.clone());
            }
            if seat.open && !workers.contains(&seat.worker) {
                workers.push(seat.worker);
                let same = Arc::ptr_eq(&seat.tokens, &self.tokens);
                self.takers.push((seat.home, same));
            }
        }
        self.takers.sort_unstable();
        self.seen = now;
    }

    /// The endpoint a packet with a long header belongs to, when it is
    /// another than this one. A connection ID one of the endpoints issued
    /// names it: the kernel moves a client in the middle of its handshake
    /// when an endpoint joins. One the client chose (its first Initial
    /// packets, and its 0-RTT ones) stays, or with `spread` goes to an
    /// open endpoint (see [`taker`](Self::taker)). A closed one looks
    /// first whether it is one of its connections': only the engine can
    /// tell, and then has it passed on (`pass_new`).
    ///
    /// Right after an endpoint joins, closes or leaves, workers can briefly
    /// see different groups and choose different owners. A handshake split
    /// that way is not lost: the client sends its Initial again, and by
    /// then every worker sees the same group. A forwarded datagram is
    /// handled where it arrives and not forwarded again, but for a new
    /// client's at an endpoint that has closed (`pass_new`), which goes to
    /// one that was open after that.
    fn long_owner(&mut self, datagram: &[u8], spread: bool) -> Option<Home> {
        let dcid = cid::long_dcid(datagram)?;
        self.refresh();
        let named = cid::home_of(dcid).filter(|h| *h == self.home || self.peers.contains_key(h));
        let home = match named {
            Some(home) => home,
            // With none to take it, who has it refuses it.
            None if spread => self.taker(dcid, false)?,
            None => return None,
        };
        (home != self.home).then_some(home)
    }

    /// The open endpoint that a client's first packets with this connection
    /// ID go to: the same on every worker, so that a first flight of
    /// several datagrams meets in one place. For one that was `retried`
    /// here, among those that take this endpoint's tokens.
    fn taker(&self, dcid: &[u8], retried: bool) -> Option<Home> {
        // FNV-1a: enough to spread the IDs clients pick at random.
        let hash = dcid.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        let takers = || self.takers.iter().filter(|(_, same)| *same || !retried);
        let of = takers().count() as u64;
        let nth = hash.checked_rem(of)? as usize;
        takers().nth(nth).map(|&(home, _)| home)
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        let mut groups = groups().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(group) = groups.get_mut(&self.addr) {
            group.retain(|seat| seat.id != self.id);
            if group.is_empty() {
                groups.remove(&self.addr);
            }
        }
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// Connection IDs that name the endpoint that issued them.
pub(crate) struct HomeCids {
    home: Home,
    entropy: Entropy,
}

impl HomeCids {
    pub(crate) fn new(home: Home) -> HomeCids {
        HomeCids {
            home,
            entropy: Entropy::default(),
        }
    }
}

impl ConnectionIdGenerator for HomeCids {
    fn generate_cid(&mut self) -> ConnectionId {
        ConnectionId::new(&cid::issue(self.home, self.entropy.draw()))
    }

    // Any connection ID laid out as giong issues them, whichever endpoint it
    // names: quinn-proto drops a packet whose ID does not validate before
    // it would answer with a stateless reset, and a packet comes here for
    // another endpoint only when that one is gone (after a restart with
    // fewer workers, say), which is when the client should be told its
    // connection is gone.
    fn validate(&self, id: &ConnectionId) -> Result<(), InvalidCid> {
        if cid::home_of(id).is_some() {
            Ok(())
        } else {
            Err(InvalidCid)
        }
    }

    fn cid_len(&self) -> usize {
        cid::LEN
    }

    fn cid_lifetime(&self) -> Option<std::time::Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::net::Ipv4Addr;

    const CLIENT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1);

    fn short(home: Home) -> Vec<u8> {
        let mut d = vec![0x40];
        d.extend_from_slice(&cid::issue(home, [0xab; 8]));
        d.extend_from_slice(&[0; 20]);
        d
    }

    /// An endpoint of the one configuration these tests have.
    fn join(addr: SocketAddr, worker: u16) -> (Member, Inbox) {
        static TOKENS: OnceLock<TokenSecret> = OnceLock::new();
        Member::join(addr, worker, TOKENS.get_or_init(|| Arc::new([0; 64])))
    }

    fn home(worker: u16) -> Home {
        Home { worker, place: 0 }
    }

    /// Passes a one-byte datagram on to the first endpoint of `worker`.
    fn pass(member: &mut Member, worker: u16) -> bool {
        let from = CLIENT.into();
        member.forward(home(worker), &[1], (from, None), 0, None)
    }

    /// The datagrams of a receive that stay at `member`.
    fn stay(member: &mut Member, data: &[u8], segment: usize) -> Vec<Vec<u8>> {
        let mut kept = Vec::new();
        let from = CLIENT.into();
        member.deliver(data, Some(segment), (from, None), 0, |d, _| {
            kept.push(d.to_vec());
        });
        kept
    }

    /// A service that binds its new endpoint before it drops the old: the
    /// kernel gives each one's socket packets of the other's clients, and
    /// both keep their connections.
    #[test]
    fn two_endpoints_of_one_worker_pass_each_others_packets_on() {
        let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let (mut far, _far_in) = join(addr, 0);
        let (mut old, mut old_in) = join(addr, 1);
        let (mut new, mut new_in) = join(addr, 1);
        assert_eq!(old.home(), home(1));
        assert_eq!(new.home().worker, 1);
        assert_ne!(new.home(), old.home());
        let (olds, news) = (short(old.home()), short(new.home()));
        // Whichever endpoint has them.
        for member in [&mut far, &mut new] {
            assert_eq!(stay(member, &olds, olds.len()).len(), 0);
            assert_eq!(old_in.try_recv().unwrap().data[..], olds[..]);
        }
        for member in [&mut far, &mut old] {
            assert_eq!(stay(member, &news, news.len()).len(), 0);
            assert_eq!(new_in.try_recv().unwrap().data[..], news[..]);
        }
        // A receive with one for each: every datagram goes its own way.
        let both = [&olds[..], &news[..]].concat();
        assert_eq!(stay(&mut old, &both, olds.len()), [&olds[..]]);
        assert_eq!(new_in.try_recv().unwrap().data[..], news[..]);
        // A handshake packet of the old one's too.
        let handshake = long(&cid::issue(old.home(), [5; 8]));
        assert_eq!(stay(&mut new, &handshake, 1200).len(), 0);
        assert!(old_in.try_recv().is_some());
        // Once the old one is gone, whoever has its packets answers them.
        let was = old.home();
        drop((old, old_in));
        assert_eq!(stay(&mut new, &olds, olds.len()).len(), 1);
        assert_eq!(stay(&mut far, &olds, olds.len()).len(), 1);
        // The next endpoint has its place.
        let (next, _next_in) = join(addr, 1);
        assert_eq!(next.home(), was);
    }

    /// The socket of a closed endpoint receives until its last connection
    /// is gone, clients that would open a new one included.
    #[test]
    fn a_closed_endpoint_passes_new_clients_on() {
        let addr: SocketAddr = "127.0.0.1:11".parse().unwrap();
        let from = |dcid: &[u8]| Forwarded {
            data: BytesMut::from(&long(dcid)[..]),
            from: CLIENT.into(),
            ecn: 1,
            segment: None,
            local: None,
        };
        let first = from(&[0xff, 1, 2, 3, 4, 5, 6, 7]);
        let (mut old, _old_in) = join(addr, 1);
        // One that got a Retry from the old endpoint names it.
        let retried = from(&cid::issue(old.home(), [6; 8]));
        old.door().close();
        // To no one while there is no one: it refuses them itself.
        assert!(!old.pass_new(&first));
        // An endpoint of another configuration (a new certificate) does not
        // know the token of a Retry: a client without one is all it gets.
        let (other, mut other_in) = Member::join(addr, 2, &Arc::new([0; 64]));
        assert!(old.pass_new(&first));
        assert_eq!(other_in.try_recv().unwrap().data, first.data);
        assert!(!old.pass_new(&retried));
        let (new, mut new_in) = join(addr, 1);
        assert!(old.pass_new(&retried));
        let passed = new_in.try_recv().unwrap();
        assert_eq!((passed.data, passed.ecn), (retried.data.clone(), 1));
        // Whether a packet is one of its own connections' the engine says:
        // none goes elsewhere before it has looked.
        #[cfg(target_os = "linux")]
        assert_eq!(stay(&mut old, &first.data, 1200).len(), 1);
        for own in [short(old.home()), retried.data.to_vec()] {
            assert_eq!(stay(&mut old, &own, 1200).len(), 1);
        }
        new.door().close();
        other.door().close();
        assert!(!old.pass_new(&first) && !old.pass_new(&retried));
    }

    /// More endpoints of one worker on an address than it has places: each
    /// still gets its packets, and the open one the new clients.
    #[test]
    fn more_endpoints_than_places_keep_their_packets_apart() {
        let addr: SocketAddr = "127.0.0.1:13".parse().unwrap();
        let (other, _other_in) = join(addr, 2);
        let mut members: Vec<_> = (0..2 * usize::from(cid::PLACES) + 2)
            .map(|_| join(addr, 1))
            .collect();
        let homes: HashSet<_> = members.iter().map(|(m, _)| m.home()).collect();
        assert_eq!(homes.len(), members.len());
        assert!(!homes.contains(&other.home()));
        let (mut last, mut last_in) = members.pop().unwrap();
        let own = short(last.home());
        let first = Forwarded {
            data: BytesMut::from(&long(&[0xff, 1, 2, 3, 4, 5, 6, 7])[..]),
            from: CLIENT.into(),
            ecn: 0,
            segment: None,
            local: None,
        };
        // One worker, one share of the new clients.
        last.refresh();
        assert_eq!(last.takers.len(), 2);
        other.door().close();
        members.iter().for_each(|(m, _)| m.door().close());
        for (member, _) in &mut members {
            assert_eq!(stay(member, &own, own.len()).len(), 0);
            assert_eq!(last_in.try_recv().unwrap().data[..], own[..]);
            assert!(member.pass_new(&first));
            assert_eq!(last_in.try_recv().unwrap().data, first.data);
        }
        assert_eq!(stay(&mut last, &own, own.len()).len(), 1);
    }

    fn long(dcid: &[u8]) -> Vec<u8> {
        let mut d = vec![0xc0, 0, 0, 0, 1, dcid.len() as u8];
        d.extend_from_slice(dcid);
        d.extend_from_slice(&[0; 20]);
        d
    }

    #[test]
    fn long_headers_meet_on_one_worker_whichever_reads_them() {
        let addr: SocketAddr = "127.0.0.1:7".parse().unwrap();
        let mut members: Vec<_> = (0..3).map(|w| join(addr, w)).collect();
        // An ID one of them issued goes to its worker.
        let issued = long(&cid::issue(home(2), [5; 8]));
        for spread in [false, true] {
            let owners: Vec<_> = members
                .iter_mut()
                .map(|(m, _)| m.long_owner(&issued, spread))
                .collect();
            assert_eq!(owners, [Some(home(2)), Some(home(2)), None]);
        }
        // One the client chose, or one that names a worker the address
        // does not have: every worker sends it to the same one, where the
        // kernel does not.
        for dcid in [
            &[0xff, 1, 2, 3, 4, 5, 6, 7][..],
            &cid::issue(home(9), [1; 8]),
            &[7; 20],
        ] {
            let datagram = long(dcid);
            let picked: Vec<_> = members
                .iter_mut()
                .map(|(m, _)| m.long_owner(&datagram, true).unwrap_or(m.home()))
                .collect();
            assert!(picked.iter().all(|w| *w == picked[0]), "{picked:?}");
            assert!(picked[0].worker < 3);
            let kept = |(m, _): &mut (Member, Inbox)| m.long_owner(&datagram, false).is_none();
            assert!(members.iter_mut().all(kept));
        }
        // Spread over the workers, not all to one.
        let firsts: HashSet<_> = (0..64u8)
            .map(|i| {
                let (m, _) = &mut members[0];
                m.long_owner(&long(&[i, 0xee, 0, 0, 0, 0, 0, 1]), true)
            })
            .collect();
        assert_eq!(firsts.len(), 3);
        // A short header is not one of these.
        let (m, _) = &mut members[0];
        assert_eq!(m.long_owner(&short(home(1)), true), None);
    }

    #[test]
    fn only_short_headers_of_another_endpoint_have_an_owner() {
        assert_eq!(owner(&short(home(3)), home(1)), Some(home(3)));
        assert_eq!(owner(&short(home(3)), home(3)), None);
        let second = Home {
            worker: 3,
            place: 1,
        };
        assert_eq!(owner(&short(second), home(3)), Some(second));
        // A long header does not say.
        let mut long = short(home(3));
        long[0] = 0xc0;
        assert_eq!(owner(&long, home(1)), None);
        // Without the fixed bit, as a peer that greases it sends.
        let mut unfixed = short(home(3));
        unfixed[0] = 0x00;
        assert_eq!(owner(&unfixed, home(1)), Some(home(3)));
        // Too short, and an ID that is not one of ours.
        assert_eq!(owner(&short(home(3))[..8], home(1)), None);
        assert_eq!(owner(&[], home(1)), None);
        let mut other = short(home(3));
        other[1] |= 0xc0;
        assert_eq!(owner(&other, home(1)), None);
    }

    #[test]
    fn a_receive_of_several_datagrams_goes_as_one_when_they_agree() {
        let addr: SocketAddr = "127.0.0.1:15".parse().unwrap();
        let (mut one, _one_in) = join(addr, 1);
        let (_two, mut two_in) = join(addr, 2);
        let d = short(home(2));
        let mut all = d.repeat(3);
        all.extend_from_slice(&d[..12]);
        assert!(stay(&mut one, &all, d.len()).is_empty());
        let passed = two_in.try_recv().unwrap();
        assert_eq!(
            (&passed.data[..], passed.segment),
            (&all[..], Some(d.len()))
        );
        // All of them its own: as one too.
        let own = short(home(1)).repeat(3);
        assert_eq!(stay(&mut one, &own, d.len()), [&own[..]]);
        // Mixed, one for a worker that is not there.
        let mut mixed = d.repeat(2);
        mixed.extend_from_slice(&short(home(5)));
        assert_eq!(stay(&mut one, &mixed, d.len()), [short(home(5))]);
        for _ in 0..2 {
            let passed = two_in.try_recv().unwrap();
            assert_eq!((&passed.data[..], passed.segment), (&d[..], None));
        }
        assert!(two_in.try_recv().is_none());
        // Nothing at all is not lost either.
        assert_eq!(stay(&mut one, &[], 0).len(), 0);
    }

    #[test]
    fn ids_name_their_endpoint_and_any_giong_id_validates() {
        let mut cids = HomeCids::new(home(9));
        let id = cids.generate_cid();
        assert_eq!(id.len(), cid::LEN);
        assert_eq!(cid::home_of(&id), Some(home(9)));
        assert!(cids.validate(&id).is_ok());
        // Another worker's: valid, so that it can be answered with a
        // stateless reset when that worker is gone.
        assert!(HomeCids::new(home(8)).validate(&id).is_ok());
        // Not laid out as giong issues them.
        assert!(cids.validate(&ConnectionId::new(&[0; 7])).is_err());
        assert_ne!(id, cids.generate_cid());
    }

    #[test]
    fn members_reach_each_other_until_they_leave() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let (mut a, _a_in) = join(addr, 0);
        // No one there yet: it comes back.
        assert!(!pass(&mut a, 1));
        let (b, mut b_in) = join(addr, 1);
        assert!(pass(&mut a, 1));
        assert_eq!(b_in.try_recv().unwrap().data[..], [1]);
        // A second endpoint of the same worker does not take its place, and
        // does not take it along when it goes.
        let (c, _c_in) = join(addr, 1);
        drop(c);
        assert!(pass(&mut a, 1));
        assert!(b_in.try_recv().is_some());
        // A full queue drops.
        for _ in 0..QUEUE + 10 {
            assert!(pass(&mut a, 1));
        }
        assert_eq!(b_in.rx.len(), QUEUE);
        drop(b);
        assert!(!pass(&mut a, 1));
    }

    /// A worker's queue holds `QUEUE_BYTES` at most, whatever the number of
    /// datagrams: a sender drops past that before it copies, and the bytes
    /// count again once the owner takes them.
    #[test]
    fn a_queue_is_bounded_in_bytes_too() {
        let addr: SocketAddr = "127.0.0.1:3".parse().unwrap();
        let (mut a, _a_in) = join(addr, 0);
        let (_b, mut b_in) = join(addr, 1);
        let receive = vec![0u8; 64 * 1024];
        let from = CLIENT.into();
        for _ in 0..QUEUE {
            assert!(a.forward(home(1), &receive, (from, None), 0, Some(1200)));
        }
        let held = QUEUE_BYTES / receive.len();
        assert_eq!(b_in.rx.len(), held);
        assert_eq!(b_in.held.load(Ordering::Relaxed), held * receive.len());
        // Taking one makes room for one.
        assert_eq!(b_in.try_recv().unwrap().data.len(), receive.len());
        assert!(a.forward(home(1), &receive, (from, None), 0, Some(1200)));
        assert!(a.forward(home(1), &receive, (from, None), 0, Some(1200)));
        assert_eq!(b_in.rx.len(), held);
        while b_in.try_recv().is_some() {}
        assert_eq!(b_in.held.load(Ordering::Relaxed), 0);
    }
}
