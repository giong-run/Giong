//! One transfer over a simulated path, on virtual time: what a loopback
//! benchmark cannot show. Each side is quinn-proto or giong's own engine,
//! without I/O; the path has a round trip, a bottleneck rate with a queue
//! in front of it, jitter, and random or bursty loss, all from a seed, so two runs
//! see the same path.
//!
//!   path --sender native --receiver quinn --rtt-ms 100 --mbit 200
//!        --queue-ms 50 --loss 0.001 --burst 1 --size 67108864 --seed 1
//!
//! `goodput` is the payload over the virtual time from the first byte
//! written to the last one read; `snd_ns_kib` and `rcv_ns_kib` are the
//! CPU time each side's engine took for a KiB of payload (this machine's,
//! real time), `sent_x` the bytes sent over the payload, `snd_dgrams` and
//! `rcv_dgrams` the datagrams each sent, handshake included.
//!
//! With `--back 16777216` the receiver sends that much the other way at the
//! same time, and the run goes on until both are done.
//!
//! `--reorder 0.01` holds a hundredth of the datagrams back, each until 1 to
//! `--reorder-pkts` later ones of its direction have landed (or 10 ms have
//! passed), or, without that, 1 to `--reorder-ms` ms longer than the others.
//! `--jitter-ms` keeps the order. `late` counts those of the sender's.
//!
//! With `--rival quinn` a second transfer, sent by that engine, takes the
//! same links from `--rival-ms` on. Both go on until one is done, and
//! `rival_mbit` and `share` say what each got from `--warm-s` seconds after
//! the later one began: `share` is the part of `--sender`'s flow, 0.5 where
//! the two are fair to each other.
//!
//! With `--fetches 20` the client asks for `--size` bytes that many times on
//! one connection, `--req` bytes on a stream each time, `--gap-ms` after it
//! read the answer before. `cold_ms` is the first answer from the start of
//! the handshake on, `mean_ms` the mean of the others from their request on,
//! and `fetch_ms` has them all.
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use giong_quic::native::conn::{Config, Event as NEvent};
use giong_quic::native::endpoint::{Endpoint as NEndpoint, EndpointConfig as NConfig, Received};
use giong_quic::native::recovery::EcnCodepoint;
use giong_quic::native::stream::{Dir as NDir, StreamId as NStreamId};
use quinn_proto as qp;

include!("../args.rs");

static ZEROS: [u8; 1 << 16] = [0; 1 << 16];

fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid timespec for the kernel to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// What a side reports at the end.
#[derive(Default, Debug)]
struct Stats {
    cwnd: u64,
    lost: u64,
    events: u64,
    mtu: usize,
}

/// What each side has to do: send `left` bytes on streams of its own, in
/// pieces of `chunk`, and read what comes.
struct Work {
    /// Bytes left to write, per stream not finished yet.
    left: Vec<u64>,
    chunk: usize,
    got: u64,
    /// Streams of the peer's read to their end.
    ended: usize,
}

type Out = Vec<(Vec<u8>, Option<u8>)>;

trait Peer {
    fn handle(&mut self, now: Instant, data: Vec<u8>, ecn: Option<u8>, out: &mut Out);
    fn timeout(&mut self) -> Option<Instant>;
    /// Timers, events, the application's part, then what goes out.
    fn drive(&mut self, now: Instant, out: &mut Out);
    fn stats(&mut self) -> Stats;
    fn work(&mut self) -> &mut Work;
    fn connected(&self) -> bool;
}

struct Native {
    ep: NEndpoint,
    conn: Option<usize>,
    connected: bool,
    other: SocketAddr,
    work: Work,
    writing: Vec<NStreamId>,
    reading: Vec<NStreamId>,
    answer: Vec<u8>,
    buf: Vec<u8>,
}

fn native_config(window: u64) -> Config {
    Config {
        stream_window: window,
        conn_window: window,
        send_buffer: window,
        ..Config::default()
    }
}

impl Native {
    fn new(client: bool, other: SocketAddr, window: u64, work: Work, now: Instant) -> Native {
        let config = native_config(window);
        let tls = (!client).then(|| Arc::new(bench_quic::server_tls()));
        let mut ep = NEndpoint::new(NConfig::new(config, tls.map(Into::into), 0));
        let conn = client.then(|| {
            ep.connect(
                now,
                Arc::new(bench_quic::client_tls()),
                "localhost".try_into().unwrap(),
                other,
            )
            .unwrap()
        });
        Native {
            ep,
            conn,
            connected: false,
            other,
            work,
            writing: Vec::new(),
            reading: Vec::new(),
            answer: vec![0; 2048],
            buf: vec![0; 2048],
        }
    }
}

impl Peer for Native {
    fn handle(&mut self, now: Instant, mut data: Vec<u8>, ecn: Option<u8>, out: &mut Out) {
        let ecn = ecn.and_then(EcnCodepoint::from_bits);
        match self
            .ep
            .handle(now, self.other, &mut data, ecn, &mut self.answer)
        {
            Received::New(i) => self.conn = Some(i),
            Received::Answer(n) => out.push((self.answer[..n].to_vec(), None)),
            _ => {}
        }
    }

    fn timeout(&mut self) -> Option<Instant> {
        self.ep.conn(self.conn?).next_timeout()
    }

    fn drive(&mut self, now: Instant, out: &mut Out) {
        let Some(h) = self.conn else { return };
        if self.ep.conn(h).next_timeout().is_some_and(|t| t <= now) {
            self.ep.conn(h).on_timeout(now);
        }
        while let Some(ev) = self.ep.poll_event(h) {
            match ev {
                NEvent::Connected => self.connected = true,
                NEvent::StreamOpened(id) => {
                    let _ = self.ep.conn(h).accept_stream();
                    self.reading.push(id);
                }
                NEvent::Closed(why) => panic!("native side lost the connection: {why:?}"),
                _ => {}
            }
        }
        let conn = self.ep.conn(h);
        if self.connected {
            while self.writing.len() < self.work.left.len() {
                match conn.open(NDir::Uni) {
                    Some(id) => self.writing.push(id),
                    None => break,
                }
            }
            for (left, id) in self.work.left.iter_mut().zip(&self.writing) {
                while *left > 0 {
                    let room = conn.write_room().min(conn.stream_credit(*id).unwrap_or(0));
                    let n = room.min(*left).min(self.work.chunk as u64) as usize;
                    if n == 0 {
                        conn.want_room();
                        break;
                    }
                    conn.write(*id, Bytes::copy_from_slice(&ZEROS[..n]));
                    *left -= n as u64;
                    if *left == 0 {
                        conn.finish(*id);
                    }
                }
            }
        }
        let work = &mut self.work;
        self.reading.retain(|id| {
            while let Some(b) = conn.read_chunk(*id) {
                work.got += b.len() as u64;
            }
            let over = conn.is_finished(*id);
            work.ended += usize::from(over);
            !over
        });
        while let Some(t) = self.ep.poll_transmit(h, now, &mut self.buf) {
            out.push((self.buf[..t.len].to_vec(), t.ecn.map(EcnCodepoint::bits)));
        }
    }

    fn stats(&mut self) -> Stats {
        let s = self.ep.conn(self.conn.unwrap()).stats();
        Stats {
            cwnd: s.congestion_window,
            lost: s.lost_packets,
            events: s.congestion_events,
            mtu: s.mtu,
        }
    }

    fn work(&mut self) -> &mut Work {
        &mut self.work
    }

    fn connected(&self) -> bool {
        self.connected
    }
}

struct Quinn {
    ep: qp::Endpoint,
    conn: Option<(qp::ConnectionHandle, qp::Connection)>,
    connected: bool,
    other: SocketAddr,
    work: Work,
    writing: Vec<qp::StreamId>,
    reading: Vec<qp::StreamId>,
    buf: Vec<u8>,
}

impl Quinn {
    fn new(
        client: bool,
        other: SocketAddr,
        window: u64,
        work: Work,
        now: Instant,
        seed: u8,
    ) -> Quinn {
        let mut t = qp::TransportConfig::default();
        t.stream_receive_window((window as u32).into())
            .receive_window((window as u32).into())
            .send_window(window);
        let t = Arc::new(t);
        let server = (!client).then(|| {
            let mut c = bench_quic::server_config();
            c.transport_config(t.clone());
            Arc::new(c)
        });
        let mut ep = qp::Endpoint::new(
            Arc::new(qp::EndpointConfig::default()),
            server,
            true,
            Some([seed; 32]),
        );
        let conn = client.then(|| {
            let mut c = bench_quic::client_config();
            c.transport_config(t);
            ep.connect(now, c, other, "localhost").unwrap()
        });
        Quinn {
            ep,
            conn,
            connected: false,
            other,
            work,
            writing: Vec::new(),
            reading: Vec::new(),
            buf: Vec::new(),
        }
    }
}

impl Peer for Quinn {
    fn handle(&mut self, now: Instant, data: Vec<u8>, ecn: Option<u8>, out: &mut Out) {
        self.buf.clear();
        let ecn = ecn.and_then(qp::EcnCodepoint::from_bits);
        match self.ep.handle(
            now,
            self.other,
            None,
            ecn,
            BytesMut::from(&data[..]),
            &mut self.buf,
        ) {
            Some(qp::DatagramEvent::NewConnection(inc)) => {
                let mut b = Vec::new();
                self.conn = Some(self.ep.accept(inc, now, &mut b, None).unwrap());
            }
            Some(qp::DatagramEvent::ConnectionEvent(_, ev)) => {
                self.conn.as_mut().unwrap().1.handle_event(ev);
            }
            Some(qp::DatagramEvent::Response(t)) => out.push((self.buf[..t.size].to_vec(), None)),
            None => {}
        }
    }

    fn timeout(&mut self) -> Option<Instant> {
        self.conn.as_mut()?.1.poll_timeout()
    }

    fn drive(&mut self, now: Instant, out: &mut Out) {
        let Some((h, c)) = self.conn.as_mut() else {
            return;
        };
        if c.poll_timeout().is_some_and(|t| t <= now) {
            c.handle_timeout(now);
        }
        while let Some(ev) = c.poll_endpoint_events() {
            if let Some(cev) = self.ep.handle_event(*h, ev) {
                c.handle_event(cev);
            }
        }
        while let Some(ev) = c.poll() {
            match ev {
                qp::Event::Connected => self.connected = true,
                qp::Event::ConnectionLost { reason } => {
                    panic!("quinn side lost the connection: {reason}")
                }
                _ => {}
            }
        }
        while let Some(id) = c.streams().accept(qp::Dir::Uni) {
            self.reading.push(id);
        }
        if self.connected {
            while self.writing.len() < self.work.left.len() {
                match c.streams().open(qp::Dir::Uni) {
                    Some(id) => self.writing.push(id),
                    None => break,
                }
            }
            for (left, id) in self.work.left.iter_mut().zip(&self.writing) {
                while *left > 0 {
                    let n = (self.work.chunk as u64).min(*left) as usize;
                    match c.send_stream(*id).write(&ZEROS[..n]) {
                        Ok(n) if n > 0 => *left -= n as u64,
                        _ => break,
                    }
                    if *left == 0 {
                        c.send_stream(*id).finish().unwrap();
                    }
                }
            }
        }
        let work = &mut self.work;
        self.reading.retain(|id| {
            let mut over = false;
            let mut rs = c.recv_stream(*id);
            if let Ok(mut chunks) = rs.read(true) {
                loop {
                    match chunks.next(usize::MAX) {
                        Ok(Some(b)) => work.got += b.bytes.len() as u64,
                        Ok(None) => {
                            over = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let _ = chunks.finalize();
            }
            work.ended += usize::from(over);
            !over
        });
        loop {
            self.buf.clear();
            match c.poll_transmit(now, 1, &mut self.buf) {
                Some(t) => out.push((self.buf[..t.size].to_vec(), t.ecn.map(|e| e as u8))),
                None => break,
            }
        }
    }

    fn stats(&mut self) -> Stats {
        let s = self.conn.as_ref().unwrap().1.stats();
        Stats {
            cwnd: s.path.cwnd,
            lost: s.path.lost_packets,
            events: s.path.congestion_events,
            mtu: s.path.current_mtu.into(),
        }
    }

    fn work(&mut self) -> &mut Work {
        &mut self.work
    }

    fn connected(&self) -> bool {
        self.connected
    }
}

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What is held back until later datagrams have landed waits no longer.
const HELD_AT_MOST: Duration = Duration::from_millis(10);

/// One direction: a drop-tail queue before a link of a fixed rate, then a
/// fixed delay.
struct Link {
    /// Nanoseconds a byte takes.
    ns_byte: f64,
    delay: Duration,
    /// Up to this much more, by chance.
    jitter: Duration,
    /// How much may wait, as time on the link.
    queue: Duration,
    /// Past this much waiting, ECT datagrams are marked CE.
    mark: Option<Duration>,
    free: Instant,
    loss: f64,
    /// Datagrams lost in a row, once a loss starts.
    burst: u32,
    losing: u32,
    rng: Rng,
    /// The share of datagrams held back, by how many later ones at most, or
    /// else for how long at most.
    reorder: f64,
    reorder_pkts: u32,
    reorder_time: Duration,
    /// Those held back until so many more have landed.
    held: Vec<((Instant, u64), u32)>,
    /// When the last one that kept its place lands.
    last: Instant,
    /// When it lands and its number, whose it is (0, or 1 for the rival),
    /// and what it is.
    flying: BTreeMap<(Instant, u64), (usize, Vec<u8>, Option<u8>)>,
    /// The last number given: one that was held back gets another when it is
    /// let go.
    number: u64,
    late: u64,
    sent: [u64; 2],
    bytes: [u64; 2],
    dropped: [u64; 2],
}

impl Link {
    fn send(&mut self, now: Instant, flow: usize, data: Vec<u8>, mut ecn: Option<u8>) {
        self.sent[flow] += 1;
        self.bytes[flow] += data.len() as u64;
        if self.losing > 0 {
            self.losing -= 1;
            self.dropped[flow] += 1;
            return;
        }
        if self.loss > 0.0 && self.rng.unit() < self.loss / f64::from(self.burst) {
            self.losing = self.burst - 1;
            self.dropped[flow] += 1;
            return;
        }
        let start = self.free.max(now);
        let waits = start - now;
        if waits > self.queue {
            self.dropped[flow] += 1;
            return;
        }
        if ecn.is_some() && self.mark.is_some_and(|m| waits > m) {
            ecn = Some(3);
        }
        self.free = start + Duration::from_nanos((data.len() as f64 * self.ns_byte) as u64);
        let mut lands = self.free + self.delay;
        if self.jitter > Duration::ZERO {
            // Late by chance, and never past the one before it.
            lands += self.jitter.mul_f64(self.rng.unit());
            lands = lands.max(self.last);
        }
        self.number += 1;
        if self.reorder > 0.0 && self.rng.unit() < self.reorder {
            self.late += 1;
            let by = self.rng.unit();
            let key = if self.reorder_pkts > 0 {
                let key = (lands + HELD_AT_MOST, self.number);
                let after = 1 + (by * f64::from(self.reorder_pkts)) as u32;
                self.held.push((key, after));
                key
            } else {
                let ms = Duration::from_millis(1);
                let more = self.reorder_time.saturating_sub(ms).mul_f64(by);
                (lands + ms + more, self.number)
            };
            self.flying.insert(key, (flow, data, ecn));
            return;
        }
        self.last = lands;
        self.flying.insert((lands, self.number), (flow, data, ecn));
        for (key, after) in &mut self.held {
            *after -= 1;
            if *after == 0 {
                if let Some(d) = self.flying.remove(key) {
                    self.number += 1;
                    self.flying.insert((lands.min(key.0), self.number), d);
                }
            }
        }
        self.held.retain(|(_, after)| *after > 0);
    }

    /// When the next datagram lands.
    fn next(&self) -> Option<Instant> {
        self.flying.first_key_value().map(|((t, _), _)| *t)
    }
}

fn main() {
    let sender: String = arg("sender", "native".into());
    let receiver: String = arg("receiver", "quinn".into());
    let up: bool = arg("up", 0u8) == 1;
    let rtt = Duration::from_micros((arg("rtt-ms", 50.0) * 1e3) as u64);
    let mbit: f64 = arg("mbit", 100.0);
    let queue = Duration::from_micros((arg("queue-ms", 50.0) * 1e3) as u64);
    let jitter = Duration::from_micros((arg("jitter-ms", 0.0) * 1e3) as u64);
    let reorder: f64 = arg("reorder", 0.0);
    let reorder_pkts: u32 = arg("reorder-pkts", 0);
    let reorder_time = Duration::from_micros((arg("reorder-ms", 1.0) * 1e3) as u64);
    let mark: f64 = arg("mark-ms", 0.0);
    let loss: f64 = arg("loss", 0.0);
    let burst: u32 = arg("burst", 1);
    let size: u64 = arg("size", 16 << 20);
    let back: u64 = arg("back", 0);
    let streams: u64 = arg("streams", 1);
    let chunk: usize = arg("chunk", 1 << 16);
    let window: u64 = arg("window", 64 << 20);
    let seed: u64 = arg("seed", 1);
    // Both sides run at most this often: a driver takes what came meanwhile.
    let tick = Duration::from_micros(arg("tick-us", 50));
    let limit = Duration::from_secs(arg("limit-s", 3600));
    let rival: String = arg("rival", String::new());
    let rival_after = Duration::from_micros((arg("rival-ms", 0.0) * 1e3) as u64);
    let warm = Duration::from_secs(arg("warm-s", 0));
    let fetches: usize = arg("fetches", 0);
    let req: u64 = arg("req", 100);
    let gap = Duration::from_micros((arg("gap-ms", 100.0) * 1e3) as u64);

    let start = Instant::now();
    let mut now = start;
    let addr = |c: bool| -> SocketAddr {
        if c {
            "10.0.0.2:5555".parse().unwrap()
        } else {
            "10.0.0.1:4433".parse().unwrap()
        }
    };
    // `up`: the client sends; otherwise the server does.
    let make = |now: Instant, kind: &str, client: bool, sends: bool| -> Box<dyn Peer> {
        let work = Work {
            left: if sends && fetches == 0 {
                vec![size / streams; streams as usize]
            } else if back > 0 {
                vec![back]
            } else {
                Vec::new()
            },
            chunk,
            got: 0,
            ended: 0,
        };
        match kind {
            "native" => Box::new(Native::new(client, addr(!client), window, work, now)),
            "quinn" => Box::new(Quinn::new(
                client,
                addr(!client),
                window,
                work,
                now,
                seed as u8,
            )),
            other => panic!("no engine called {other}"),
        }
    };
    let pair = |now, sender: &str| {
        [
            make(now, sender, up, true),
            make(now, &receiver, !up, false),
        ]
    };
    // flows[f][0] sends, flows[f][1] receives.
    let mut flows = vec![pair(now, &sender)];
    let rival_at = (!rival.is_empty()).then(|| now + rival_after);
    let mut both = None;
    let mut turn = 0;
    let link = |n: u64| Link {
        ns_byte: 8e3 / mbit,
        delay: rtt / 2,
        jitter,
        queue,
        mark: (mark > 0.0).then(|| Duration::from_micros((mark * 1e3) as u64)),
        free: now,
        loss,
        burst,
        losing: 0,
        rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (n + 1)),
        reorder,
        reorder_pkts,
        reorder_time,
        held: Vec::new(),
        last: now,
        flying: BTreeMap::new(),
        number: 0,
        late: 0,
        sent: [0; 2],
        bytes: [0; 2],
        dropped: [0; 2],
    };
    // links[i] carries what flows[..][i] sends.
    let mut links = [link(0), link(1)];
    let mut cpu = [Duration::ZERO; 2];
    let mut began = None;
    let total = size / streams * streams;
    // The time each fetch took, when the last one began, and when the next
    // one is to.
    let mut took: Vec<Duration> = Vec::new();
    let mut asked = start;
    let mut ask_at = (fetches > 0).then_some(start);
    loop {
        if ask_at.is_some_and(|t| t <= now) {
            asked = now;
            ask_at = None;
            flows[0][1].work().left.push(req);
        }
        if flows.len() == 1 && rival_at.is_some_and(|t| t <= now) {
            flows.push(pair(now, &rival));
        }
        turn += 1;
        for i in 0..2 {
            let mut out: [Out; 2] = Default::default();
            let mut came: [Vec<_>; 2] = Default::default();
            let from = &mut links[1 - i];
            while from.next().is_some_and(|t| t <= now) {
                let (_, (f, d, ecn)) = from.flying.pop_first().unwrap();
                came[f].push((d, ecn));
            }
            for (f, ends) in flows.iter_mut().enumerate() {
                let t0 = thread_cpu();
                for (d, ecn) in std::mem::take(&mut came[f]) {
                    ends[i].handle(now, d, ecn, &mut out[f]);
                }
                ends[i].drive(now, &mut out[f]);
                if f == 0 {
                    cpu[i] += thread_cpu() - t0;
                }
            }
            // Neither flow is always first in the queue.
            for f in [turn % 2, 1 - turn % 2] {
                for (d, ecn) in std::mem::take(&mut out[f]) {
                    links[i].send(now, f, d, ecn);
                }
            }
        }
        if began.is_none() && flows[0][0].connected() {
            began = Some((now, cpu, links[0].bytes[0]));
        }
        let mut answers = false;
        if fetches > 0 {
            let [server, client] = &mut flows[0];
            let (heard, server) = (client.work(), server.work());
            if server.ended > server.left.len() {
                server.left.push(size);
                answers = true;
            }
            if heard.ended > took.len() {
                took.push(now - asked);
                ask_at = Some(now + gap);
            }
            if took.len() == fetches {
                break;
            }
        }
        let mut got = || [0, 1].map(|f| flows.get_mut(f).map_or(0, |e| e[1].work().got));
        if both.is_none() && rival_at.is_some_and(|t| t + warm <= now) {
            both = Some((now, got()));
        }
        if fetches == 0
            && flows.iter_mut().any(|e| {
                e[1].work().ended == streams as usize && (back == 0 || e[0].work().ended == 1)
            })
        {
            break;
        }
        let next = [
            links[0].next(),
            links[1].next(),
            rival_at.filter(|_| flows.len() == 1),
            ask_at,
        ]
        .into_iter()
        .chain(flows.iter_mut().flatten().map(|e| e.timeout()))
        .flatten()
        .min()
        .expect("nothing left to wait for");
        now += tick;
        if !answers {
            now = now.max(next);
        }
        assert!(now - start < limit, "no end after {limit:?}");
    }
    if fetches > 0 {
        let ms: Vec<f64> = took.iter().map(|t| t.as_secs_f64() * 1e3).collect();
        let list: Vec<String> = ms.iter().map(|t| format!("{t:.1}")).collect();
        println!(
            "sender={sender} receiver={receiver} rtt_ms={} mbit={mbit} loss={loss} burst={burst} size={size} seed={seed} cold_ms={:.1} mean_ms={:.1} sent_x={:.3} fetch_ms={}",
            rtt.as_secs_f64() * 1e3,
            ms[0],
            ms[1..].iter().sum::<f64>() / (ms.len() - 1).max(1) as f64,
            links[0].bytes[0] as f64 / (size * fetches as u64) as f64,
            list.join(","),
        );
        return;
    }
    let (began, cpu0, bytes0) = began.unwrap();
    let got = flows[0][1].work().got;
    assert!(got == total || rival_at.is_some());
    let took = (now - began).as_secs_f64();
    let kib = got as f64 / 1024.0;
    let s = flows[0][0].stats();
    print!(
        "sender={sender} receiver={receiver} up={} rtt_ms={} mbit={mbit} loss={loss} burst={burst} streams={streams} chunk={chunk} seed={seed} secs={took:.3} goodput_mbit={:.1} snd_ns_kib={:.0} rcv_ns_kib={:.0} sent_x={:.3} dropped={} lost={} events={} cwnd={} mtu={} reorder={reorder} late={} snd_dgrams={} rcv_dgrams={}",
        u8::from(up),
        rtt.as_secs_f64() * 1e3,
        got as f64 * 8.0 / took / 1e6,
        (cpu[0] - cpu0[0]).as_nanos() as f64 / kib,
        (cpu[1] - cpu0[1]).as_nanos() as f64 / kib,
        (links[0].bytes[0] - bytes0) as f64 / got as f64,
        links[0].dropped[0],
        s.lost,
        s.events,
        s.cwnd,
        s.mtu,
        links[0].late,
        links[0].sent[0],
        links[1].sent[0],
    );
    if let (Some((since, had)), Some(r)) = (both, flows.get_mut(1)) {
        let secs = (now - since).as_secs_f64();
        let mbit = [got - had[0], r[1].work().got - had[1]].map(|b| b as f64 * 8.0 / secs / 1e6);
        print!(
            " rival={rival} flow_mbit={:.3} rival_mbit={:.3} share={:.3} rival_dropped={}",
            mbit[0],
            mbit[1],
            mbit[0] / (mbit[0] + mbit[1]),
            links[0].dropped[1],
        );
    }
    println!();
}
