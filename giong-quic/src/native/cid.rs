//! Connection IDs that name the endpoint owning the connection: its worker,
//! and its place among the endpoints that worker has at the address.
//!
//! The kernel spreads datagrams over the workers' sockets by a hash of the
//! sender's address. When a client changes address (NAT rebinding, moving
//! from Wi-Fi to cellular), its packets can land on another worker. Every
//! connection ID a server worker issues carries that worker's index at a
//! fixed place, so the packet can be steered back without a shared table:
//! first by forwarding between workers, later by a `SO_REUSEPORT` eBPF
//! program that reads the same bytes (see DESIGN.md). A service that binds
//! its new endpoint before it drops the old one has two on a worker for a
//! while, and the kernel spreads the old one's clients over both sockets:
//! the place tells them apart.
//!
//! Layout of the 8-byte IDs issued here (in the spirit of QUIC-LB,
//! draft-ietf-quic-load-balancers): byte 0 holds 2 bits of configuration
//! rotation and the place, almost always 0; bytes 1-2 the worker index,
//! big-endian; bytes 3-7 random. Worker and place are visible on the wire:
//! what they tell an observer is which core of the server, not which
//! client.

/// Length of the connection IDs a giong server issues.
pub const LEN: usize = 8;

/// The rotation codepoint of the IDs issued here. `0b11` is reserved by
/// QUIC-LB for IDs that carry no routing information.
pub const ROTATION: u8 = 0;

/// The endpoint a connection ID names.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Home {
    pub worker: u16,
    /// Among the endpoints the worker has at the address, below
    /// [`PLACES`].
    pub place: u8,
}

/// Places an ID can name.
pub const PLACES: u8 = 64;

/// A connection ID of `home`'s, filled from `random` (8 bytes from a
/// cryptographic generator).
pub fn issue(home: Home, random: [u8; LEN]) -> [u8; LEN] {
    let mut id = random;
    id[0] = (ROTATION << 6) | (home.place & (PLACES - 1));
    id[1..3].copy_from_slice(&home.worker.to_be_bytes());
    id
}

/// The endpoint that issued `dcid`, if it is one of ours.
pub fn home_of(dcid: &[u8]) -> Option<Home> {
    if dcid.len() != LEN || dcid[0] >> 6 != ROTATION {
        return None;
    }
    Some(Home {
        worker: u16::from_be_bytes([dcid[1], dcid[2]]),
        place: dcid[0] & (PLACES - 1),
    })
}

/// The destination connection ID of a packet with a long header (RFC 9000,
/// section 17.2): after the first byte and the version, its length and the
/// ID.
pub fn long_dcid(datagram: &[u8]) -> Option<&[u8]> {
    if datagram.first()? & 0x80 == 0 {
        return None;
    }
    let len = usize::from(*datagram.get(5)?);
    datagram.get(6..6 + len)
}

/// The endpoint a datagram belongs to, when it is another than `me`: the
/// one named by the connection ID of a packet with a short header.
pub fn owner(datagram: &[u8], me: Home) -> Option<Home> {
    // A long header stays. The fixed bit is not looked at: a peer that
    // was told it may (RFC 9287) sends short headers without it.
    if datagram.first()? & 0x80 != 0 {
        return None;
    }
    let home = home_of(datagram.get(1..1 + LEN)?)?;
    (home != me).then_some(home)
}

/// Random bytes for connection IDs and the like, drawn from the system a
/// kilobyte at a time: a connection takes five or six IDs as it is set up,
/// and each would be a system call.
#[derive(Default)]
pub struct Entropy(Vec<u8>);

impl Entropy {
    /// The next `N` bytes (up to a kilobyte), given out once.
    pub fn draw<const N: usize>(&mut self) -> [u8; N] {
        if self.0.len() < N {
            self.0.clear();
            self.0.extend_from_slice(&super::random::<1024>());
        }
        let at = self.0.len() - N;
        let bytes = self.0[at..].try_into().expect("as many as asked for");
        self.0.truncate(at);
        bytes
    }
}

/// A connection ID of any length QUIC allows (0 to 20 bytes), held inline:
/// copying one does not allocate.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct ConnectionId {
    len: u8,
    bytes: [u8; MAX],
}

/// The longest connection ID QUIC versions 1 and 2 allow.
pub const MAX: usize = 20;

impl ConnectionId {
    /// `None` if `id` is longer than [`MAX`].
    pub fn new(id: &[u8]) -> Option<ConnectionId> {
        let mut bytes = [0; MAX];
        bytes.get_mut(..id.len())?.copy_from_slice(id);
        Some(ConnectionId {
            len: id.len() as u8,
            bytes,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The ID's bytes and nothing else: a map looks one up for every datagram,
/// and need not hash the room for the longest ID each time.
impl std::hash::Hash for ConnectionId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write(self.as_slice());
    }
}

impl std::ops::Deref for ConnectionId {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::fmt::Debug for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in self.as_slice() {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// The connection IDs one side issued and has not retired, by sequence
/// number, each with `T` (its stateless reset token). A handful, looked at
/// only when one is issued or retired: a sorted list, of a third of the
/// memory a map takes for them.
#[derive(Debug)]
pub struct Issued<T>(Vec<(u64, ConnectionId, T)>);

impl<T> Default for Issued<T> {
    fn default() -> Self {
        Issued(Vec::new())
    }
}

impl<T: Copy> Issued<T> {
    /// Forgets them all, and keeps the room they had.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Room for `n` more.
    pub fn reserve(&mut self, n: usize) {
        self.0.reserve(n);
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// In the order of their numbers.
    pub fn iter(&self) -> impl Iterator<Item = &(u64, ConnectionId, T)> {
        self.0.iter()
    }

    /// Whether `id` is among them.
    pub fn has(&self, id: &ConnectionId) -> bool {
        self.0.iter().any(|(_, c, _)| c == id)
    }

    pub fn get(&self, seq: u64) -> Option<(ConnectionId, T)> {
        let at = self.0.binary_search_by_key(&seq, |x| x.0).ok()?;
        Some((self.0[at].1, self.0[at].2))
    }

    /// The lowest number above `seq`, and its ID.
    pub fn after(&self, seq: u64) -> Option<(u64, ConnectionId)> {
        let at = self.0.partition_point(|x| x.0 <= seq);
        self.0.get(at).map(|x| (x.0, x.1))
    }

    /// The one with the lowest number.
    pub fn first(&self) -> Option<(u64, ConnectionId)> {
        self.0.first().map(|x| (x.0, x.1))
    }

    /// Adds one, or replaces the one of that number.
    pub fn insert(&mut self, seq: u64, id: ConnectionId, with: T) {
        match self.0.binary_search_by_key(&seq, |x| x.0) {
            Ok(at) => self.0[at] = (seq, id, with),
            Err(at) => self.0.insert(at, (seq, id, with)),
        }
    }

    /// Takes one out; returns whether it was there.
    pub fn remove(&mut self, seq: u64) -> bool {
        let at = self.0.binary_search_by_key(&seq, |x| x.0);
        at.map(|at| self.0.remove(at)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_destination_id_of_a_long_header_is_read() {
        let mut initial = vec![0xc0, 0, 0, 0, 1, 8];
        let home = Home {
            worker: 3,
            place: 1,
        };
        initial.extend_from_slice(&issue(home, [9; 8]));
        initial.extend_from_slice(&[0; 30]);
        assert_eq!(long_dcid(&initial), Some(&initial[6..14]));
        assert_eq!(home_of(long_dcid(&initial).unwrap()), Some(home));
        // A short header, or one cut before its ID ends: none.
        assert_eq!(long_dcid(&[0x40, 1, 2, 3, 4, 5, 6]), None);
        assert_eq!(long_dcid(&initial[..10]), None);
        assert_eq!(long_dcid(&[]), None);
    }

    #[test]
    fn the_endpoint_comes_back_from_the_id() {
        for (worker, place, random) in [
            (0u16, 0u8, [0xff; 8]),
            (7, 2, [0x12; 8]),
            (u16::MAX, PLACES - 1, [0; 8]),
        ] {
            let home = Home { worker, place };
            let id = issue(home, random);
            assert_eq!(home_of(&id), Some(home));
            assert_eq!(id[0] >> 6, ROTATION);
            assert_eq!(&id[3..], &random[3..]);
        }
        assert_eq!(home_of(&[0; 7]), None);
        assert_eq!(home_of(&[0xc0, 0, 1, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn random_bytes_are_given_out_once() {
        let mut entropy = Entropy::default();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..300 {
            assert!(seen.insert(entropy.draw::<12>().to_vec()));
            assert!(seen.insert(entropy.draw::<8>().to_vec()));
        }
        assert_ne!(entropy.draw::<1024>(), entropy.draw::<1024>());
    }

    #[test]
    fn connection_ids_up_to_20_bytes_are_held_inline() {
        let id = ConnectionId::new(&[1, 2, 3]).unwrap();
        assert_eq!(
            (id.as_slice(), id.len(), format!("{id:?}")),
            (&[1, 2, 3][..], 3, "010203".into())
        );
        assert!(ConnectionId::new(&[]).unwrap().is_empty());
        assert!(ConnectionId::new(&[0; MAX]).is_some());
        assert_eq!(ConnectionId::new(&[0; MAX + 1]), None);
    }
}
