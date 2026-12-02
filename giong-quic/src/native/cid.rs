//! Connection IDs that name the worker owning the connection.
//!
//! The kernel spreads datagrams over the workers' sockets by a hash of the
//! sender's address. When a client changes address (NAT rebinding, moving
//! from Wi-Fi to cellular), its packets can land on another worker. Every
//! connection ID a server worker issues carries that worker's index at a
//! fixed place, so the packet can be steered back without a shared table:
//! first by forwarding between workers, later by a `SO_REUSEPORT` eBPF
//! program that reads the same bytes (see DESIGN.md).
//!
//! Layout of the 8-byte IDs issued here (in the spirit of QUIC-LB,
//! draft-ietf-quic-load-balancers): byte 0 holds 2 bits of configuration
//! rotation and 6 random bits; bytes 1-2 the worker index, big-endian;
//! bytes 3-7 random. The worker index is visible on the wire: what it tells
//! an observer is which core of the server, not which client.

/// Length of the connection IDs a giong server issues.
pub const LEN: usize = 8;

/// The rotation codepoint of the IDs issued here. `0b11` is reserved by
/// QUIC-LB for IDs that carry no routing information.
pub const ROTATION: u8 = 0;

/// A connection ID for `worker`, filled from `random` (8 bytes from a
/// cryptographic generator).
pub fn issue(worker: u16, random: [u8; LEN]) -> [u8; LEN] {
    let mut id = random;
    id[0] = (ROTATION << 6) | (random[0] & 0x3f);
    id[1..3].copy_from_slice(&worker.to_be_bytes());
    id
}

/// The worker that issued `dcid`, if it is one of ours.
pub fn worker_of(dcid: &[u8]) -> Option<u16> {
    if dcid.len() != LEN || dcid[0] >> 6 != ROTATION {
        return None;
    }
    Some(u16::from_be_bytes([dcid[1], dcid[2]]))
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

/// The worker a datagram belongs to, when it is another than `me`: the
/// one named by the connection ID of a packet with a short header.
pub fn owner(datagram: &[u8], me: u16) -> Option<u16> {
    // A long header stays. The fixed bit is not looked at: a peer that
    // was told it may (RFC 9287) sends short headers without it.
    if datagram.first()? & 0x80 != 0 {
        return None;
    }
    let worker = worker_of(datagram.get(1..1 + LEN)?)?;
    (worker != me).then_some(worker)
}

/// A connection ID of any length QUIC allows (0 to 20 bytes), held inline:
/// copying one does not allocate.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_destination_id_of_a_long_header_is_read() {
        let mut initial = vec![0xc0, 0, 0, 0, 1, 8];
        initial.extend_from_slice(&issue(3, [9; 8]));
        initial.extend_from_slice(&[0; 30]);
        assert_eq!(long_dcid(&initial), Some(&initial[6..14]));
        assert_eq!(worker_of(long_dcid(&initial).unwrap()), Some(3));
        // A short header, or one cut before its ID ends: none.
        assert_eq!(long_dcid(&[0x40, 1, 2, 3, 4, 5, 6]), None);
        assert_eq!(long_dcid(&initial[..10]), None);
        assert_eq!(long_dcid(&[]), None);
    }

    #[test]
    fn the_worker_comes_back_from_the_id() {
        for (w, r) in [(0u16, [0xff; 8]), (7, [0x12; 8]), (u16::MAX, [0; 8])] {
            let id = issue(w, r);
            assert_eq!(worker_of(&id), Some(w));
            assert_eq!(id[0] >> 6, ROTATION);
            assert_eq!(&id[3..], &r[3..]);
        }
        assert_eq!(worker_of(&[0; 7]), None);
        assert_eq!(worker_of(&[0xc0, 0, 1, 0, 0, 0, 0, 0]), None);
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
