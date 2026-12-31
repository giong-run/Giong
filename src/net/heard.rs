//! Where the datagrams of a server came from, which is where it may answer.
//!
//! Under a capability grant a datagram goes where the grant allows
//! connecting. A server is asked by whoever finds it, as over TCP, where the
//! rule to listen is all it takes: an answer needs no other here either. But
//! an address alone does not say that somebody asked from there, so what a
//! receive gives does, and only that. For giong-quic, which sends a client
//! that has not proven its address a few datagrams of its handshake at most:
//! the sender of a datagram is easily made up, and a program that answers on
//! a [`UdpSocket`](super::UdpSocket) itself needs the rule for connecting.
//!
//! Without the feature `unstable-grants` all of this is the address alone.

use std::net::SocketAddr;

/// Where a datagram came from
/// ([`recv_heard`](super::UdpSocket::recv_heard)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    addr: SocketAddr,
    /// It came to a socket that may listen under the grants it was bound
    /// under.
    #[cfg(feature = "unstable-grants")]
    pub(super) asked: bool,
}

impl Heard {
    pub(super) fn new(addr: SocketAddr, _asked: bool) -> Self {
        Self {
            addr,
            #[cfg(feature = "unstable-grants")]
            asked: _asked,
        }
    }

    /// The address.
    #[inline]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

/// An address that nothing came from: what goes there is checked.
impl From<SocketAddr> for Heard {
    fn from(addr: SocketAddr) -> Self {
        Self::new(addr, false)
    }
}

/// Where the datagrams of one connection came from.
///
/// Whoever saw one datagram can send copies of it from as many addresses as
/// they like. So the addresses the connection was at, which only a datagram
/// it took as its client's changes, are kept apart from the others, and no
/// copy puts them out.
#[derive(Debug, Default)]
pub struct HeardFrom {
    /// Where the connection was: the last few, as a client may move to
    /// another address, and the one before is still probed then. Among them
    /// always the last one it has answered from.
    #[cfg(feature = "unstable-grants")]
    paths: Vec<SocketAddr>,
    /// The last few others. A client that looks whether it can move to an
    /// address is answered there.
    #[cfg(feature = "unstable-grants")]
    others: Vec<SocketAddr>,
}

impl HeardFrom {
    /// The connection got a datagram that came from `from`. `peer` gives the
    /// address it is at now, and the last one its peer has answered from,
    /// which it goes back to when nobody answers at the other: a client that
    /// moves faster than it answers (or somebody who sends its datagrams on
    /// as from elsewhere, before they arrive) does not put that one out.
    #[inline]
    pub fn add(
        &mut self,
        _from: Heard,
        _peer: impl FnOnce() -> (Option<SocketAddr>, Option<SocketAddr>),
    ) {
        #[cfg(feature = "unstable-grants")]
        if _from.asked {
            let (at, proven) = _peer();
            let known = match at == Some(_from.addr) {
                true => &mut self.paths,
                false => &mut self.others,
            };
            if known.last() != Some(&_from.addr) {
                known.retain(|addr| *addr != _from.addr);
                if known.len() == 4 {
                    let first = known.iter().position(|addr| Some(*addr) != proven);
                    known.remove(first.unwrap_or(0));
                }
                known.push(_from.addr);
            }
        }
    }

    /// `to`, for an answer if a datagram came from there.
    #[inline]
    pub fn answer(&self, to: SocketAddr) -> Heard {
        #[cfg(feature = "unstable-grants")]
        return Heard::new(to, self.paths.contains(&to) || self.others.contains(&to));
        #[cfg(not(feature = "unstable-grants"))]
        to.into()
    }
}

#[cfg(all(test, feature = "unstable-grants"))]
mod tests {
    use super::*;
    use crate::error::{code, Code};
    use crate::grant::Grant;
    use crate::net::{SendOptions, UdpSocket};

    #[test]
    fn a_rule_to_listen_is_for_answers_alone() {
        let asks = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let from = asks.local_addr().unwrap();
        let server = Grant::builder("server").listen("127.0.0.1:0");
        for (grant, answers) in [(server, true), (Grant::builder("client"), false)] {
            let work = async {
                let socket = UdpSocket::bind("127.0.0.1:0")?;
                asks.send_to(b"a question", socket.local_addr()?)?;
                let (_, heard) = socket.recv_heard().await?;
                let mut all = HeardFrom::default();
                all.add(heard, || (Some(from), Some(from)));
                let send = |to: Heard| {
                    let socket = &socket;
                    async move {
                        let options = SendOptions::new().answers(to);
                        let sent = socket.send_to_with(vec![1], to.addr(), &options).await;
                        sent.0.map_err(|e| code(&e))
                    }
                };
                let answered = if answers {
                    Ok(1)
                } else {
                    Err(Some(Code::GrantDenied))
                };
                assert_eq!(send(heard).await, answered);
                assert_eq!(send(all.answer(from)).await, answered);
                // Not to an address that is only known.
                let refused = Err(Some(Code::GrantDenied));
                assert_eq!(send(from.into()).await, refused);
                assert_eq!(send(HeardFrom::default().answer(from)).await, refused);
                // Nor to another one with the options of an answer.
                let options = SendOptions::new().answers(heard);
                let other = ([127, 0, 0, 1], 9).into();
                let sent = socket.send_to_with(vec![1], other, &options).await.0;
                assert_eq!(sent.map_err(|e| code(&e)), refused);
                let e = socket.send_to(vec![1], from).await.0.unwrap_err();
                assert_eq!(code(&e), Some(Code::GrantDenied));
                Ok::<_, std::io::Error>(())
            };
            let grant = grant.build().unwrap();
            crate::block_on(grant.scope(|| work)).unwrap();
        }
    }

    /// Whoever makes senders up neither makes a connection remember more nor
    /// makes it forget where its client is.
    #[test]
    fn a_connection_remembers_the_last_few() {
        let from = |port: u16| Heard::new(([127, 0, 0, 1], port).into(), true);
        let known = |all: &HeardFrom, port| all.answer(from(port).addr()) == from(port);
        let mut all = HeardFrom::default();
        for port in [1, 2, 1, 3, 4, 5, 5] {
            let at = Some(from(port).addr());
            all.add(from(port), || (at, at));
        }
        let last_few = [true, false, true, true, true, false];
        assert_eq!([1, 2, 3, 4, 5, 6].map(|port| known(&all, port)), last_few);
        for port in 11..=100 {
            let at = Some(from(5).addr());
            all.add(from(port), || (at, at));
        }
        assert_eq!([1, 2, 3, 4, 5, 6].map(|port| known(&all, port)), last_few);
        assert_eq!(
            [11, 96, 97, 100].map(|port| known(&all, port)),
            [false, false, true, true]
        );
        // The sender of a datagram of which nobody may answer is not taken in.
        let at = Some(from(7).addr());
        all.add(from(7).addr().into(), || (at, at));
        assert!(!known(&all, 7));
    }

    /// However often it moves without an answer from where it went.
    #[test]
    fn a_connection_remembers_where_it_was_answered_from() {
        let from = |port: u16| Heard::new(([127, 0, 0, 1], port).into(), true);
        let known = |all: &HeardFrom, port| all.answer(from(port).addr()) == from(port);
        let mut all = HeardFrom::default();
        for port in 1..=20 {
            all.add(from(port), || {
                (Some(from(port).addr()), Some(from(1).addr()))
            });
        }
        assert_eq!(
            [1, 2, 17, 18, 19, 20].map(|port| known(&all, port)),
            [true, false, false, true, true, true]
        );
        // It has answered from the last one: the first is one of the others.
        for port in 21..=24 {
            all.add(from(port), || {
                (Some(from(port).addr()), Some(from(20).addr()))
            });
        }
        assert_eq!(
            [1, 20, 21, 24].map(|port| known(&all, port)),
            [false, true, false, true]
        );
    }
}
