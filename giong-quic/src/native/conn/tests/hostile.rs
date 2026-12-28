//! A client that was let in and turned on the server: it sends from its own
//! addresses and from others' (which anyone can write on a packet), asks and
//! answers PATH_CHALLENGEs in any order, acknowledges what it likes and
//! hands out and takes back connection IDs. Whatever it does, no address
//! that has not answered is sent more than three times what came from there
//! (RFC 9000, 8.1 and 9.3), the server remembers a bounded number of
//! packets, and its timers move on.
//!
//! `GIONG_HOSTILE_FROM` and `GIONG_HOSTILE_RUNS` try other seeds than CI.

use super::rfc9000::fr;
use super::*;

pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 11
    }

    pub(super) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub(super) fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

/// What went from and to an address, until it answered.
#[derive(Default)]
struct Book {
    got: usize,
    sent: usize,
    proven: bool,
}

struct Hostile {
    r: Rng,
    p: Pair,
    /// Its own addresses, where it reads what comes, and others'.
    own: [SocketAddr; 4],
    forged: [SocketAddr; 4],
    /// The server's connection IDs.
    ids: Vec<ConnectionId>,
    books: HashMap<SocketAddr, Book>,
    /// The number of its last packet, and those it can acknowledge.
    pn: u64,
    heard: Vec<u64>,
    /// The server's PATH_CHALLENGEs, and where each came.
    asked: Vec<([u8; 8], SocketAddr)>,
    /// Every one of them, and some that were never asked.
    answers: Vec<([u8; 8], Option<SocketAddr>)>,
    /// How seldom it acknowledges; never for 0.
    acks: usize,
}

impl Hostile {
    fn new(seed: u64) -> Self {
        let mut r = Rng::new(seed);
        let mut p = addressed_pair_with(Config {
            max_mtu: 1452,
            idle_timeout: Duration::from_secs(60),
            ..Config::default()
        });
        if r.below(3) == 0 {
            for b in 0..r.below(3) as u8 {
                p.client.add_cid(cid(60 + b));
            }
        }
        // The server has much to send, or nothing.
        if r.below(3) > 0 {
            let id = p.server.open(Dir::Uni).unwrap();
            p.server.write(id, Bytes::from(vec![3; 300_000]));
        }
        let own = [
            CLIENT_AT,
            "198.51.100.7:61000",
            "203.0.113.9:4433",
            "203.0.113.10:4433",
        ];
        let forged = [
            "192.0.2.50:53",
            "192.0.2.51:53",
            "192.0.2.52:53",
            "198.51.100.7:53",
        ];
        let mut books = HashMap::<_, Book>::new();
        books.entry(at(CLIENT_AT)).or_default().proven = true;
        Hostile {
            own: own.map(at),
            forged: forged.map(at),
            ids: p.server.local_cids().copied().collect(),
            books,
            pn: p.client.spaces[2].next_pn() + 10,
            heard: Vec::new(),
            asked: Vec::new(),
            answers: vec![([1; 8], None)],
            acks: r.below(4),
            r,
            p,
        }
    }

    /// A packet of the client's, sealed by hand.
    fn send(&mut self) {
        let r = &mut self.r;
        let from = if r.below(2) == 0 {
            r.pick(&self.own)
        } else {
            r.pick(&self.forged)
        };
        let mut frames = Vec::new();
        let mut proves = None;
        if r.below(3) == 0 {
            for _ in 0..1 + r.below(2) {
                frames.extend(fr(0x1a, &[], &r.next().to_be_bytes()));
            }
        }
        if r.below(3) == 0 && !self.asked.is_empty() {
            let (data, there) = self.asked.remove(r.below(self.asked.len()));
            frames.extend(fr(0x1b, &[], &data));
            proves = Some(there);
        } else if r.below(20) == 0 {
            let (data, there) = r.pick(&self.answers);
            frames.extend(fr(0x1b, &[], &data));
            proves = there;
        }
        if self.acks > 0 && r.below(self.acks * 2) == 0 && !self.heard.is_empty() {
            let back = 1 + r.below(self.heard.len().min(5));
            let pn = self.heard[self.heard.len() - back];
            frames.extend(fr(0x02, &[pn, 0, 0, 0], &[]));
        }
        if r.below(3) > 0 {
            frames.push(1);
        }
        if r.below(30) == 0 {
            // A new ID, and at times all the others taken back.
            let seq = self
                .p
                .server
                .remote_cids
                .keys()
                .next_back()
                .map_or(1, |s| s + 1);
            let retire = if r.below(2) == 0 { seq } else { 0 };
            let b = seq as u8;
            let body = [&[8][..], &[b; 8], &[b; 16]].concat();
            frames.extend(fr(0x18, &[seq, retire], &body));
        }
        if frames.is_empty() {
            frames.push(0);
        }
        let size = match r.below(4) {
            0 => 1200,
            1 => 30 + r.below(200),
            _ => 0,
        };
        let dcid = r.pick(&self.ids);
        // Now and then an old number, which moves nothing.
        let pn = if r.below(10) == 0 {
            self.pn - 5
        } else {
            self.pn += 1;
            self.pn
        };
        let c = &self.p.client;
        let mut d = vec![0; 1 + dcid.len() + 4];
        let (header, at) = packet::write_short(&mut d, &dcid, c.key_phase, pn, 4).unwrap();
        d.extend_from_slice(&frames);
        d.resize(d.len().max(header + 4).max(size.saturating_sub(16)), 0);
        d.extend_from_slice(&[0; 16]);
        packet::seal(&mut d, at, pn, &c.keys[2].as_ref().unwrap().local).unwrap();
        self.books.entry(from).or_default().got += d.len();
        if let Some(there) = proves {
            self.books.entry(there).or_default().proven = true;
        }
        self.p.server.handle_from(self.p.now, from, &mut d, None);
    }

    /// All the server has to send now. What comes to the client's own
    /// addresses it reads, four times of five.
    fn hear(&mut self) {
        let mut buf = vec![0; 65536];
        let mut packets = 0;
        while let Some(t) = self.p.server.poll_transmit_to(self.p.now, &mut buf) {
            packets += 1;
            assert!(packets < 5000, "the server never stops");
            let to = t.to.unwrap();
            let b = self.books.entry(to).or_default();
            b.sent += t.len;
            assert!(
                b.proven || b.sent <= 3 * b.got,
                "{} bytes to {to} for {} from there",
                b.sent,
                b.got
            );
            if !self.own.contains(&to) || self.r.below(5) == 0 {
                continue;
            }
            let mut d = buf[..t.len].to_vec();
            let h = packet::parse(&buf[..t.len], 8).unwrap();
            if h.kind != Kind::Short {
                continue;
            }
            let keys = &self.p.client.keys[2].as_ref().unwrap().remote;
            let largest = self.heard.iter().max().copied();
            let largest = largest.or(self.p.client.spaces[2].largest_received());
            let (pn, frames) = packet::open(
                &mut d,
                &h,
                keys.header.as_ref(),
                keys.packet.as_ref(),
                largest,
            )
            .unwrap();
            self.heard.push(pn);
            let mut rest = &d[frames];
            while !rest.is_empty() {
                let (f, n) = frame::parse(rest).unwrap();
                if let Frame::PathChallenge(data) = f {
                    self.asked.push((data, to));
                    self.answers.push((data, Some(to)));
                }
                rest = &rest[n..];
            }
        }
    }

    fn step(&mut self) {
        match self.r.below(100) {
            0..70 => self.send(),
            70..90 => {
                let soon = self.p.now + Duration::from_secs(20);
                if let Some(t) = self.p.server.next_timeout().filter(|t| *t < soon) {
                    self.p.now = self.p.now.max(t);
                    self.p.server.on_timeout(self.p.now);
                }
            }
            90..97 => {
                self.p.now += Duration::from_millis(self.r.below(50) as u64);
                self.p.server.on_timeout(self.p.now);
            }
            97 if self.r.below(20) == 0 => {
                self.p
                    .server
                    .close(self.p.now, 1, "a reason of some length, as they are");
            }
            98 => {
                if let Some(id) = self.p.server.open(Dir::Uni) {
                    self.p.server.write(id, Bytes::from(vec![3; 3000]));
                }
            }
            _ => {}
        }
        self.hear();
        // A deadline that has passed is served, and is another one then.
        for _ in 0..8 {
            if !self
                .p
                .server
                .next_timeout()
                .is_some_and(|t| t <= self.p.now)
            {
                break;
            }
            self.p.server.on_timeout(self.p.now);
            self.hear();
        }
        let late = self.p.server.next_timeout().filter(|t| *t <= self.p.now);
        assert_eq!(late, None, "a timer that does not move on");
        let tracked = self.p.server.spaces[2].sent().count();
        assert!(tracked <= 1024, "{tracked} packets tracked");
        if !self.p.server.has_ended() {
            self.p.server.audit().unwrap();
        }
    }
}

#[test]
fn a_hostile_client_on_the_move_gets_nobody_flooded() {
    let number = |name: &str| std::env::var(name).ok()?.parse::<u64>().ok();
    let from = number("GIONG_HOSTILE_FROM").unwrap_or(1);
    for seed in from..from + number("GIONG_HOSTILE_RUNS").unwrap_or(60) {
        let run = std::panic::AssertUnwindSafe(|| {
            let mut h = Hostile::new(seed);
            for _ in 0..300 {
                h.step();
                if h.p.server.is_closed() {
                    break;
                }
            }
        });
        if std::panic::catch_unwind(run).is_err() {
            panic!("GIONG_HOSTILE_FROM={seed} GIONG_HOSTILE_RUNS=1 fails, as said above");
        }
    }
}
