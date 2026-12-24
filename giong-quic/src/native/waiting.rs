//! The server connections the application has not taken yet, handshakes
//! included, and which of them gives way when there are too many: who opens
//! connections and leaves them there keeps no one else out.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// How long a server goes on with a handshake, whatever the client sends
/// meanwhile: every packet starts the idle timeout again, so without this
/// bound a client could keep one going for good.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// What a client gets to finish its handshake in when others wait for its
/// place: time for its packets to be lost, and sent again, twice.
pub const PATIENCE: Duration = Duration::from_secs(3);

/// How far a connection that holds a place is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    /// Closed, by either side: only its last packets are waited for.
    Over,
    Handshake,
    /// Its handshake is done; the application has not taken it.
    Done,
}

/// The networks an address is in, from what one client has for sure to what
/// one may have at most: an IPv4 address, its /24 and its /16, or the /64,
/// the /48 and the /32 of an IPv6 one.
fn networks(ip: IpAddr) -> [u64; 3] {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let ip = u64::from(u32::from(ip));
            [ip, ip & !0xff, ip & !0xffff]
        }
        IpAddr::V6(ip) => {
            let ip = (u128::from(ip) >> 64) as u64;
            [ip, ip & !0xffff, ip & !0xffff_ffff]
        }
    }
}

/// Connections by slot, each with when it came, the oldest first.
#[derive(Default)]
pub struct Waiting(Vec<(usize, Instant)>);

impl Waiting {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn push(&mut self, slot: usize, now: Instant) {
        self.0.push((slot, now));
    }

    /// The connection in `slot` was taken, or is over: its place is free.
    /// Nothing if it has none.
    pub fn remove(&mut self, slot: usize) {
        if let Some(at) = self.0.iter().position(|&(s, _)| s == slot) {
            self.0.remove(at);
        }
    }

    /// The connection whose place a client at `from` gets when none is
    /// free; `look` tells of the one in a slot how far it is, and the
    /// address of its client. In this order:
    ///
    /// - One that is over.
    /// - One of the network that holds the most places, if that is more
    ///   than the client's own would hold with this one: counted by
    ///   address first, then by ever larger networks, for who has many
    ///   addresses. Its oldest handshake, else its newest connection.
    /// - The oldest handshake that had [`PATIENCE`], if its network holds
    ///   as many as the client's at least.
    #[cold]
    pub fn gives_way(
        &self,
        now: Instant,
        from: IpAddr,
        look: impl Fn(usize) -> Option<(Stage, IpAddr)>,
    ) -> Option<usize> {
        let mut all = Vec::with_capacity(self.0.len());
        for &(slot, since) in &self.0 {
            let Some((stage, ip)) = look(slot) else {
                continue;
            };
            if stage == Stage::Over {
                return Some(slot);
            }
            all.push((slot, since, stage, networks(ip)));
        }
        let own = networks(from);
        // How many places each network holds, and the first of them.
        let count = |level: usize| {
            let mut held: HashMap<u64, (usize, Reverse<usize>)> = HashMap::new();
            for (at, (.., nets)) in all.iter().enumerate() {
                held.entry(nets[level]).or_insert((0, Reverse(at))).0 += 1;
            }
            held
        };
        for (level, own) in own.iter().enumerate() {
            let held = count(level);
            let mine = held.get(own).map_or(0, |h| h.0);
            let (&most, &(n, _)) = held.iter().max_by_key(|(_, &h)| h)?;
            if n > mine + 1 {
                let its = || all.iter().filter(|(.., nets)| nets[level] == most);
                let handshake = its().find(|(_, _, stage, _)| *stage == Stage::Handshake);
                return handshake.or_else(|| its().next_back()).map(|c| c.0);
            }
        }
        let held = count(0);
        let mine = held.get(&own[0]).map_or(0, |h| h.0);
        let old = all.iter().find(|(_, since, stage, nets)| {
            *stage == Stage::Handshake
                && now.saturating_duration_since(*since) >= PATIENCE
                && held[&nets[0]].0 >= mine
        });
        old.map(|c| c.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Who gives way to a client at `from` when clients at these addresses
    /// hold the places, `age` after they came.
    fn gives_way(clients: &[(&str, Stage)], from: &str, age: Duration) -> Option<usize> {
        let start = Instant::now();
        let mut waiting = Waiting::default();
        for slot in 0..clients.len() {
            waiting.push(slot, start);
        }
        assert_eq!(waiting.len(), clients.len());
        waiting.gives_way(start + age, from.parse().unwrap(), |slot| {
            let (ip, stage) = clients[slot];
            Some((stage, ip.parse().unwrap()))
        })
    }

    fn going_on<'a>(clients: &[&'a str]) -> Vec<(&'a str, Stage)> {
        clients.iter().map(|&ip| (ip, Stage::Handshake)).collect()
    }

    #[test]
    fn who_holds_the_most_gives_way_to_who_holds_less() {
        let new = Duration::ZERO;
        // Two addresses of one IPv6 network, and three others.
        let mut clients = going_on(&[
            "192.0.2.1",
            "2001:db8::1",
            "2001:db8::2",
            "198.51.100.2",
            "2001:db9::1",
        ]);
        assert_eq!(gives_way(&clients, "203.0.113.1", new), Some(1));
        assert_eq!(gives_way(&clients, "::ffff:203.0.113.1", new), Some(1));
        // One that has a place itself gets no second one for it.
        assert_eq!(gives_way(&clients, "192.0.2.1", new), None);
        assert_eq!(gives_way(&clients, "2001:db8::3", new), None);
        // Of one network, a handshake goes before a connection that is
        // there, and of those the one that would be taken last.
        clients[1].1 = Stage::Done;
        assert_eq!(gives_way(&clients, "203.0.113.1", new), Some(2));
        clients[2].1 = Stage::Done;
        assert_eq!(gives_way(&clients, "203.0.113.1", new), Some(2));
        // One that is over goes before all others, whoever asks.
        clients[3].1 = Stage::Over;
        assert_eq!(gives_way(&clients, "2001:db8::3", new), Some(3));
    }

    /// A client with a network of its own is one client, however many
    /// addresses it comes from.
    #[test]
    fn many_addresses_of_one_network_count_as_one() {
        let new = Duration::ZERO;
        for (many, other) in [
            (["2001:db8:0:1::1", "2001:db8:0:2::1"], "2001:db9::1"),
            (["2001:db8:1::1", "2001:db8:2::1"], "2001:db9::1"),
            (["192.0.2.1", "192.0.2.2"], "198.51.100.1"),
            (["192.0.2.1", "192.0.3.1"], "198.51.100.1"),
        ] {
            let clients = going_on(&[other, many[0], many[1]]);
            assert_eq!(gives_way(&clients, "203.0.113.1", new), Some(1), "{many:?}");
            assert_eq!(gives_way(&clients, many[0], new), None, "{many:?}");
        }
    }

    /// Where no one holds more than the next would, a handshake that had its
    /// time gives way, but not to who holds more than its own client.
    #[test]
    fn an_old_handshake_gives_way_to_who_holds_no_more() {
        let clients = going_on(&["192.0.2.1", "198.51.100.1", "198.51.100.1"]);
        let just = PATIENCE - Duration::from_millis(1);
        let ask = |from, age| gives_way(&clients, from, age);
        assert_eq!(ask("192.0.2.1", just), None);
        assert_eq!(ask("192.0.2.1", PATIENCE), Some(0));
        assert_eq!(ask("198.51.100.1", PATIENCE), Some(1));
        // A connection whose handshake is done has no such time.
        let done = [("192.0.2.1", Stage::Done)];
        assert_eq!(gives_way(&done, "192.0.2.1", PATIENCE), None);
    }
}
