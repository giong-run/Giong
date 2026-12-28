//! The server connections the application has not taken yet, handshakes
//! included, and which of them gives way when there are too many: who opens
//! connections and leaves them there keeps no one else out.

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

/// How long a [`Count`] is good for while every place stays with the
/// connection it had. A client that is turned away can ask again with each
/// packet, and looking at a thousand connections every time costs far more
/// than the packet does.
const RECOUNT: Duration = Duration::from_millis(10);

/// The server connections not taken yet, by slot.
#[derive(Default)]
pub struct Waiting {
    /// Each with when it came, the oldest first.
    places: Vec<(usize, Instant)>,
    /// The last one, until a place changes hands.
    count: Option<Count>,
}

impl Waiting {
    pub fn len(&self) -> usize {
        self.places.len()
    }

    pub fn push(&mut self, slot: usize, now: Instant) {
        self.places.push((slot, now));
        self.count = None;
    }

    /// The connection in `slot` was taken, or is over: its place is free.
    /// Nothing if it has none.
    pub fn remove(&mut self, slot: usize) {
        if let Some(at) = self.places.iter().position(|&(s, _)| s == slot) {
            self.places.remove(at);
            self.count = None;
        }
    }

    /// The connection in `slot` ended. If it holds a place, that is the next
    /// one to go, whoever holds how many.
    pub fn over(&mut self, slot: usize) {
        if let Some(count) = self.count.as_mut().filter(|c| c.over.is_none()) {
            if self.places.iter().any(|p| p.0 == slot) {
                count.over = Some(slot);
            }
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
    /// - The oldest handshake that had [`PATIENCE`], if its address holds
    ///   as many as the client's at least.
    ///
    /// Who holds how many may be [`RECOUNT`] old. A connection that ended
    /// since is seen at once: [`over`](Self::over) tells.
    #[cold]
    pub fn gives_way(
        &mut self,
        now: Instant,
        from: IpAddr,
        look: impl Fn(usize) -> Option<(Stage, IpAddr)>,
    ) -> Option<usize> {
        let own = networks(from);
        if let Some(count) = &self.count {
            if now.saturating_duration_since(count.taken) < RECOUNT {
                let (slot, stage) = count.gives_way(now, own)?;
                // It may have gone further since.
                if look(slot).is_some_and(|(is, _)| is == stage) {
                    return Some(slot);
                }
            }
        }
        let count = Count::new(now, &self.places, look);
        self.count.insert(count).gives_way(now, own).map(|c| c.0)
    }
}

/// Who holds how many places, and who gives way for it.
struct Count {
    taken: Instant,
    over: Option<usize>,
    /// By address, and by the larger networks.
    levels: [Level; 3],
    /// The handshakes whose address holds more places than those of all
    /// older ones, the oldest first: how many, when it came, its slot.
    handshakes: Vec<(usize, Instant, usize)>,
}

#[derive(Default)]
struct Level {
    /// How many places each network holds, in the order of the networks.
    held: Vec<(u64, usize)>,
    /// The most that one holds, and the connection of its that gives way.
    most: usize,
    gives_way: Option<(usize, Stage)>,
}

impl Level {
    fn held(&self, network: u64) -> usize {
        let at = self.held.binary_search_by_key(&network, |h| h.0);
        at.map_or(0, |at| self.held[at].1)
    }
}

impl Count {
    fn new(
        now: Instant,
        places: &[(usize, Instant)],
        look: impl Fn(usize) -> Option<(Stage, IpAddr)>,
    ) -> Count {
        #[cfg(test)]
        tests::COUNTS.with(|n| n.set(n.get() + 1));
        let mut count = Count {
            taken: now,
            over: None,
            levels: Default::default(),
            handshakes: Vec::new(),
        };
        let mut all = Vec::with_capacity(places.len());
        for &(slot, since) in places {
            let Some((stage, ip)) = look(slot) else {
                continue;
            };
            if stage == Stage::Over {
                count.over = Some(slot);
                return count;
            }
            all.push((slot, since, stage, networks(ip)));
        }
        let mut sorted = Vec::with_capacity(all.len());
        for (l, level) in count.levels.iter_mut().enumerate() {
            sorted.clear();
            sorted.extend(all.iter().enumerate().map(|(at, c)| (c.3[l], at)));
            sorted.sort_unstable();
            // Of those that hold as many, the one that came first.
            let mut first = 0;
            for its in sorted.chunk_by(|a, b| a.0 == b.0) {
                level.held.push((its[0].0, its.len()));
                if its.len() > level.most || its.len() == level.most && its[0].1 < first {
                    (level.most, first) = (its.len(), its[0].1);
                    let mut its = its.iter().map(|&(_, at)| (all[at].0, all[at].2));
                    let newest = its.clone().next_back();
                    level.gives_way = its.find(|c| c.1 == Stage::Handshake).or(newest);
                }
            }
        }
        for &(slot, since, stage, [address, ..]) in &all {
            let held = count.levels[0].held(address);
            if stage == Stage::Handshake && count.handshakes.last().is_none_or(|h| h.0 < held) {
                count.handshakes.push((held, since, slot));
            }
        }
        count
    }

    fn gives_way(&self, now: Instant, own: [u64; 3]) -> Option<(usize, Stage)> {
        if let Some(slot) = self.over {
            return Some((slot, Stage::Over));
        }
        for (level, own) in self.levels.iter().zip(own) {
            if level.most > level.held(own) + 1 {
                return level.gives_way;
            }
        }
        let mine = self.levels[0].held(own[0]);
        let old = self.handshakes.partition_point(|h| h.0 < mine);
        let &(_, since, slot) = self.handshakes.get(old)?;
        (now.saturating_duration_since(since) >= PATIENCE).then_some((slot, Stage::Handshake))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// How many times the servers of this thread counted their places.
        pub(crate) static COUNTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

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

    /// The rule in its plainest form, to hold the counted one against.
    fn plainly(all: &[(&str, Stage, Duration)], from: &str) -> Option<usize> {
        let nets = |ip: &str| networks(ip.parse().unwrap());
        let own = nets(from);
        if let Some(over) = all.iter().position(|c| c.1 == Stage::Over) {
            return Some(over);
        }
        let held = |level: usize, net: u64| {
            let its = all.iter().filter(|c| nets(c.0)[level] == net);
            its.count()
        };
        for (level, &own) in own.iter().enumerate() {
            let net = |at: usize| nets(all[at].0)[level];
            let most = (0..all.len())
                .rev()
                .max_by_key(|&at| held(level, net(at)))?;
            if held(level, net(most)) > held(level, own) + 1 {
                let its = || (0..all.len()).filter(|&at| net(at) == net(most));
                let handshake = its().find(|&at| all[at].1 == Stage::Handshake);
                return handshake.or(its().next_back());
            }
        }
        all.iter().position(|&(ip, stage, age)| {
            let more = held(0, nets(ip)[0]) >= held(0, own[0]);
            stage == Stage::Handshake && age >= PATIENCE && more
        })
    }

    #[test]
    fn the_count_follows_the_rule() {
        const IPS: [&str; 9] = [
            "192.0.2.1",
            "192.0.2.2",
            "192.0.3.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8:0:1::1",
            "2001:db8:0:2::1",
            "2001:db8:1::1",
            "2001:db9::1",
        ];
        let mut seed = 1u64;
        let mut random = |n: usize| {
            // xorshift64.
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let start = Instant::now();
        let (mut gave, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let ips = 1 + random(IPS.len());
            let over = 1 + random(40);
            let now = start + 2 * PATIENCE;
            let mut ages: Vec<_> = (0..random(9))
                .map(|_| PATIENCE / 2 * random(4) as u32)
                .collect();
            ages.sort_by(|a, b| b.cmp(a));
            let mut waiting = Waiting::default();
            let mut all = Vec::new();
            for (slot, age) in ages.into_iter().enumerate() {
                let stage = match (random(over), random(2)) {
                    (20.., _) => Stage::Over,
                    (_, 0) => Stage::Done,
                    _ => Stage::Handshake,
                };
                waiting.push(slot, now - age);
                all.push((IPS[random(ips)], stage, age));
            }
            // Clients one after the other, from one count.
            for _ in 0..3 {
                let from = IPS[random(IPS.len())];
                let its = waiting.gives_way(now, from.parse().unwrap(), |slot| {
                    Some((all[slot].1, all[slot].0.parse().unwrap()))
                });
                assert_eq!(its, plainly(&all, from), "{from} {all:?}");
                *if its.is_some() {
                    &mut gave
                } else {
                    &mut refused
                } += 1;
            }
        }
        assert!(gave > 10_000 && refused > 10_000, "{gave} {refused}");
    }

    /// Who is turned away and asks again has the places counted once, until
    /// one changes hands or some time has gone by.
    #[test]
    fn many_who_ask_are_answered_from_one_count() {
        use std::cell::Cell;
        let start = Instant::now();
        let looks = Cell::new(0);
        let stage = Cell::new(Stage::Handshake);
        let mut waiting = Waiting::default();
        let ip = |i: usize| IpAddr::from([20, i as u8, 0, 1]);
        for slot in 0..100 {
            waiting.push(slot, start);
        }
        let ask = |waiting: &mut Waiting, now, from| {
            looks.set(0);
            let its = waiting.gives_way(now, ip(from), |slot| {
                looks.set(looks.get() + 1);
                Some((stage.get(), ip(slot)))
            });
            (its, looks.get())
        };
        assert_eq!(ask(&mut waiting, start, 7), (None, 100));
        for from in 0..200 {
            assert_eq!(ask(&mut waiting, start, from), (None, 0));
        }
        // A place that changed hands.
        waiting.remove(5);
        assert_eq!(ask(&mut waiting, start, 7), (None, 99));
        waiting.push(5, start);
        assert_eq!(ask(&mut waiting, start, 7), (None, 100));
        // One that ended is seen a little later.
        stage.set(Stage::Over);
        assert_eq!(ask(&mut waiting, start, 7), (None, 0));
        assert_eq!(ask(&mut waiting, start + RECOUNT, 7), (Some(0), 1));
        stage.set(Stage::Handshake);
        waiting.remove(0);
        // At once if the server was told. One without a place has none to
        // give up.
        assert_eq!(ask(&mut waiting, start, 7), (None, 99));
        waiting.over(0);
        assert_eq!(ask(&mut waiting, start, 7), (None, 0));
        stage.set(Stage::Over);
        waiting.over(9);
        assert_eq!(ask(&mut waiting, start, 7), (Some(9), 1));
        stage.set(Stage::Handshake);
        waiting.remove(9);
        waiting.push(9, start);
        let late = start + PATIENCE;
        assert_eq!(ask(&mut waiting, late, 7), (Some(1), 99));
        assert_eq!(ask(&mut waiting, late, 7), (Some(1), 1));
        // None gives way for what it was: it finished its handshake.
        stage.set(Stage::Done);
        assert_eq!(ask(&mut waiting, late, 7), (None, 1 + 99));
    }
}
