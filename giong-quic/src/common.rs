//! What the drivers of both engines ([`crate::proto`], [`crate::drive`])
//! have in common.

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Mutex;
use std::task::Waker;
use std::time::{Duration, Instant};

use bytes::Bytes;
use giong::net::{SendOptions, UdpSocket};

use crate::depth::Depth;
use crate::engine::wake;

/// Tasks that wait for something, to be woken when it is there.
#[derive(Default)]
pub(crate) struct Waiters {
    list: Vec<Waker>,
    /// When they were woken last to see which of them still wait.
    asked: Option<Instant>,
}

/// So many may be over and still in a list of [`Waiters`].
const MAY_BE_OVER: usize = 32;
/// Who waits is woken no more often than this only to say so.
const ASK_AFTER: Duration = Duration::from_secs(1);

/// Adds `w`, unless the last one added wakes the same task: a future polled
/// again and again before anything happens would otherwise add itself
/// each time. So would two tasks that ask in turns, each under a time limit:
/// before the list grows, those that wake the same task become one. (They
/// do not leave with the future that put them there: a caller may poll one
/// once, drop it and count on being woken.)
///
/// Nor does a waker say whether its task still lives, and it keeps the
/// task's memory. A program that gives each request a task and a time limit
/// would have all of them kept while the peer lets no stream be opened. So
/// before the list grows, but not twice in [`ASK_AFTER`], everyone in it is
/// woken: who still waits comes back.
pub(crate) fn add_waker(waiting: &mut Waiters, w: &Waker) {
    let list = &mut waiting.list;
    if list.last().is_some_and(|last| last.will_wake(w)) {
        return;
    }
    if list.len() == list.capacity() {
        let mut seen = std::collections::HashSet::new();
        list.retain(|w| seen.insert((w.data(), std::ptr::from_ref(w.vtable()))));
        if list.len() > MAY_BE_OVER {
            let now = Instant::now();
            if waiting.asked.is_none_or(|at| now >= at + ASK_AFTER) {
                waiting.asked = Some(now);
                list.drain(..).for_each(wake);
                list.shrink_to(MAY_BE_OVER);
            }
        }
        // Room for as many again, so that this is not done for each one.
        list.reserve_exact(list.len().max(4));
    }
    list.push(w.clone());
}

pub(crate) fn wake_all(waiting: &mut Waiters) {
    for w in waiting.list.drain(..) {
        wake(w);
    }
}

impl Waiters {
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.list.len()
    }
}

/// Bytes a turn of a driver makes before it hands them to the socket, which
/// says only then whether it is full; less while that is to hold less (see
/// [`Depth`](crate::depth::Depth)). The connections that have more go first
/// in the next one, which comes at once.
pub(crate) const MADE_AT_ONCE: usize = 128 << 10;

/// What a batch of `len` bytes counts for in [`MADE_AT_ONCE`]: a small one
/// is a system call too.
pub(crate) fn made(len: usize) -> usize {
    len.max(2048)
}

/// How many a batch of `len` bytes is, `segment` each but the last; 0 for one.
pub(crate) fn datagrams(len: usize, segment: usize) -> usize {
    if segment == 0 {
        1
    } else {
        len.div_ceil(segment)
    }
}

/// Answers to packets of no connection that wait for a full socket: any
/// number of those packets may come meanwhile, and more answers are dropped.
pub(crate) const ANSWERS_WAITING: usize = 256;

/// The connections that wait for room in the socket, by their slots in the
/// driver. The one that has sent least goes first: a short answer, or a
/// handshake, does not queue behind every download. How much that is counts
/// from when the peer last had everything, in classes that each hold four
/// times what the one before does; connections of one class take turns. One
/// in [`OLDEST`] is whoever has waited longest, so that nobody waits for
/// good.
#[derive(Default)]
pub(crate) struct Line {
    /// Slots, and since when they wait.
    classes: [VecDeque<(Instant, usize)>; 7],
    len: usize,
    served: u64,
}

/// See [`Line`].
const OLDEST: u64 = 4;

impl Line {
    /// The connection in slot `i` waits, and has sent `sent` bytes.
    pub(crate) fn push(&mut self, i: usize, sent: u64, now: Instant) {
        // From 16 KiB to 16 MiB.
        let class = (sent >> 14)
            .checked_ilog2()
            .map_or(0, |n| n as usize / 2 + 1);
        self.classes[class.min(6)].push_back((now, i));
        self.len += 1;
    }

    /// Who goes next, and how long it has waited.
    pub(crate) fn pop(&mut self, now: Instant) -> Option<(usize, Duration)> {
        if self.len == 0 {
            return None;
        }
        self.served += 1;
        let oldest = self.served % OLDEST == 0;
        let waiting = self.classes.iter_mut().filter(|c| !c.is_empty());
        let class = waiting.min_by_key(|c| oldest.then(|| c[0].0));
        self.len -= 1;
        let (since, i) = class?.pop_front()?;
        Some((i, now.saturating_duration_since(since)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether one of them has sent less than 1 MiB. Not if it is less than
    /// 16 KiB: that may be a client's upload, which has only ACKs to send, and
    /// the first datagrams of an answer have no need of more turns.
    pub(crate) fn has_short(&self) -> bool {
        self.classes[1..4].iter().any(|c| !c.is_empty())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.classes.iter().flatten().map(|&(_, i)| i)
    }
}

/// How much a connection has sent at most, since its peer last had
/// everything, of what goes into a full socket past all that waits: a short
/// answer whole, or the first of a longer one.
pub(crate) const SHORT_ANSWER: u64 = 16 << 10;

/// What goes past the batches that wait for a full socket. The kernel says
/// that there is room only when half of the buffer is, which a short answer
/// behind such a batch would wait for twice.
#[derive(Default)]
pub(crate) struct Past {
    /// Where the batch goes that waits for room, and how much has gone past it.
    going: Option<SocketAddr>,
    gone: usize,
    /// Bytes that may still go in this turn, as the kernel counts them.
    room: usize,
    /// How many could not go at once after all. Nobody follows them.
    waits: usize,
}

impl Past {
    /// The next batch waits, or none does.
    pub(crate) fn waits_next(&mut self, to: Option<SocketAddr>) {
        (self.going, self.gone) = (to, 0);
    }

    /// A turn begins, with the socket full or not.
    pub(crate) fn turn(&mut self, depth: &Depth, sock: &UdpSocket, full: bool) {
        let may = full && self.waits == 0;
        self.room = if may {
            depth.room_past(sock, self.gone)
        } else {
            0
        };
    }

    /// So many bytes may go.
    #[cfg(test)]
    pub(crate) fn of(room: usize) -> Past {
        Past {
            room,
            ..Past::default()
        }
    }

    /// Whether more goes of a connection that has `sent` so much.
    pub(crate) fn takes(&self, sent: u64) -> bool {
        self.room > 0 && sent < SHORT_ANSWER
    }

    /// The same for the first of it, to the peer at `to`: not if some of the
    /// batches that wait are for the same one, which would take them for lost.
    pub(crate) fn opens(
        &self,
        sent: u64,
        to: SocketAddr,
        mut waiting: impl Iterator<Item = SocketAddr>,
    ) -> bool {
        self.takes(sent) && self.going != Some(to) && waiting.all(|other| other != to)
    }

    /// A batch of `bytes` goes.
    pub(crate) fn took(&mut self, bytes: usize) {
        self.room = self.room.saturating_sub(made(bytes));
        self.gone += made(bytes);
    }

    /// One of them has to wait, or no longer does.
    pub(crate) fn waits(&mut self, more: bool) {
        self.waits = if more { self.waits + 1 } else { self.waits - 1 };
    }
}

/// Ends a send that did not go at its first poll, and calls `full` if that is
/// for want of room in the socket, then again each time as long after as that
/// says; with `false` before that is sure. It may also be that the task had made all
/// the system calls giong allows it in one poll, or that io_uring still had
/// an operation to hand over before: that is over when the task comes up
/// again, after the runtime has been to the kernel.
pub(crate) async fn sent<T>(
    send: impl Future<Output = T>,
    mut full: impl FnMut(bool) -> Option<Duration>,
) -> T {
    let mut send = pin!(send);
    let (mut again, mut first) = (false, true);
    let (mut alarm, mut at) = (giong::time::Alarm::new(), None);
    poll_fn(|cx| {
        let sent = send.as_mut().poll(cx);
        if sent.is_ready() {
            return sent;
        }
        if !std::mem::replace(&mut again, true) {
            full(false);
            cx.waker().wake_by_ref();
            return sent;
        }
        while std::mem::take(&mut first)
            || at.is_some_and(|at| alarm.poll_deadline(at, cx).is_ready())
        {
            at = full(true).map(|after| Instant::now() + after);
        }
        sent
    })
    .await
}

/// Calls `f` should the task that holds this panic.
pub(crate) struct IfPanics<F: Fn()>(pub(crate) F);

impl<F: Fn()> Drop for IfPanics<F> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            (self.0)();
        }
    }
}

/// Why a batch of datagrams sent as one was refused as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The route does not do `UDP_SEGMENT` (no checksum offload on a tun,
    /// VPN or veth device): Linux answers `EIO` where the device cannot
    /// sum, `EINVAL` where the segments do not fit it. `EINVAL` also comes
    /// for a source address the machine no longer has.
    Offload,
    /// The datagrams are larger than the interface's MTU (`EMSGSIZE`).
    Size,
}

impl Refused {
    pub(crate) fn of(sent: &io::Result<usize>) -> Option<Refused> {
        #[cfg(unix)]
        const OFFLOAD: [i32; 2] = [5, 22]; // EIO, EINVAL
        #[cfg(windows)]
        const OFFLOAD: [i32; 2] = [10022, 10045]; // WSAEINVAL, WSAEOPNOTSUPP
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const SIZE: i32 = 90;
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        const SIZE: i32 = 40;
        #[cfg(windows)]
        const SIZE: i32 = 10040;
        match sent.as_ref().err()?.raw_os_error()? {
            SIZE => Some(Refused::Size),
            code if OFFLOAD.contains(&code) => Some(Refused::Offload),
            _ => None,
        }
    }

    /// Sends the batch's datagrams, `segment` bytes each, on their own.
    /// Returns whether it was the offload that was refused, as they go
    /// without it: every send is then one datagram from now on. What does
    /// not go is lost, which QUIC recovers from: an MTU probe that does
    /// not fit says so by that.
    pub(crate) async fn one_by_one(
        self,
        sock: &UdpSocket,
        batch: &[u8],
        segment: usize,
        to: SocketAddr,
        options: &SendOptions,
    ) -> bool {
        let mut first = false;
        for (i, one) in batch.chunks(segment).enumerate() {
            let (alone, _) = sock.send_to_with(one.to_vec(), to, options).await;
            match i {
                0 => first = alone.is_ok(),
                // Neither goes: it is the address.
                1 if !first && alone.is_err() => break,
                _ => {}
            }
        }
        first && self == Refused::Offload
    }
}

/// The address validation tokens servers gave a client (NEW_TOKEN, RFC 9000,
/// 8.1.3), by the server's name: the last [`TOKENS`] of each of the last
/// [`SERVERS`].
#[derive(Default)]
pub(crate) struct Tokens(Mutex<VecDeque<(Box<str>, VecDeque<Bytes>)>>);

/// Servers whose tokens are kept. The one heard of least lately goes first.
const SERVERS: usize = 256;
/// Tokens kept of one server: a server of giong's gives two.
const TOKENS: usize = 2;
/// A longer token is not kept. Every Initial packet of the next connection
/// carries it, in 1,200 bytes with the ClientHello: one that leaves no room
/// ends that connection before it starts (quinn-proto).
const LONGEST: usize = 512;

impl Tokens {
    pub(crate) fn insert(&self, server: &str, token: Bytes) {
        if token.len() > LONGEST {
            return;
        }
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = all.iter().position(|(name, _)| **name == *server);
        let (name, mut tokens) = match at.and_then(|at| all.remove(at)) {
            Some(known) => known,
            None => (server.into(), VecDeque::with_capacity(TOKENS)),
        };
        if tokens.len() == TOKENS {
            tokens.pop_front();
        }
        tokens.push_back(token);
        if all.len() == SERVERS {
            all.pop_front();
        }
        all.push_back((name, tokens));
    }

    /// The oldest token of `server`, which is good for one connection.
    pub(crate) fn take(&self, server: &str) -> Option<Bytes> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = all.iter().position(|(name, _)| **name == *server)?;
        let tokens = &mut all[at].1;
        let token = tokens.pop_front();
        if tokens.is_empty() {
            all.remove(at);
        }
        token
    }
}

/// A socket whose send buffer fills up, as behind an interface that is slower
/// than its senders. Loopback takes everything at once, so tests put this in
/// front of it.
#[cfg(test)]
#[cfg_attr(not(feature = "unstable-native-quic"), allow(dead_code))]
pub(crate) mod slow {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    /// How much slower it is under ThreadSanitizer, where a sender makes
    /// about 1 MB a second.
    const SLOWER: u64 = if cfg!(giong_tsan) { 20 } else { 1 };
    /// Bytes a second that leave it.
    const RATE: u64 = 4_000_000 / SLOWER;
    /// What it holds, unless [`Depth`](crate::depth::Depth) has set that.
    const HOLDS: usize = 80_000;

    thread_local! {
        /// The port of the socket that is slow, and when it will be empty.
        static BUSY: Cell<Option<(u16, Instant)>> = const { Cell::new(None) };
        /// Sends that wait for room, and the most there were at once.
        static WAITING: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        /// What it holds, and the least and the most that was.
        static HOLDS_NOW: Cell<usize> = const { Cell::new(HOLDS) };
        static HELD_LEAST: Cell<usize> = const { Cell::new(HOLDS) };
        static HELD_MOST: Cell<usize> = const { Cell::new(HOLDS) };
        /// What it says that it holds, if not that.
        static SAYS: Cell<Option<usize>> = const { Cell::new(None) };
        /// Whether a tenant's budget paid for a wait.
        static CHARGED: Cell<bool> = const { Cell::new(false) };
        /// The next send that waits panics.
        static BREAKS: Cell<bool> = const { Cell::new(false) };
        /// What stays in it, whatever the time is.
        static STANDS: Cell<Option<Duration>> = const { Cell::new(None) };
    }

    /// Says whether it was woken.
    #[derive(Default)]
    pub(crate) struct Woken(pub(crate) std::sync::atomic::AtomicBool);

    impl std::task::Wake for Woken {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub(crate) fn socket(port: Option<u16>) {
        BUSY.set(port.map(|p| (p, Instant::now())));
        HOLDS_NOW.set(HOLDS);
        HELD_LEAST.set(HOLDS);
        HELD_MOST.set(HOLDS);
        SAYS.set(None);
        STANDS.set(None);
        WAITING.set((0, 0));
        // That is asked for once the test has set the socket free.
        CHARGED.set(CHARGED.get() && port.is_none());
    }

    /// It holds only `bytes`, and what is in it stays there for `long`.
    pub(crate) fn keeps(bytes: usize, long: Duration) {
        HOLDS_NOW.set(bytes);
        BUSY.set(BUSY.get().map(|(port, _)| (port, Instant::now() + long)));
    }

    /// It holds only `bytes`, there are `queued` in it, and none leave. What is
    /// no more than it holds then goes in all the same.
    pub(crate) fn stands(bytes: usize, queued: usize) {
        HOLDS_NOW.set(bytes);
        STANDS.set(Some(time(queued)));
    }

    /// Nothing leaves the one on `port`, and nothing goes in.
    pub(crate) fn stuck(port: u16) {
        let for_good = Duration::from_secs(3600);
        BUSY.set(Some((port, Instant::now() + for_good)));
    }

    pub(crate) fn breaks() {
        BREAKS.set(true);
    }

    pub(crate) fn is_on() -> bool {
        BUSY.get().is_some()
    }

    pub(crate) fn most_waiting() -> usize {
        WAITING.get().1
    }

    pub(crate) fn is_charged() -> bool {
        CHARGED.get()
    }

    pub(crate) fn holds() -> usize {
        HOLDS_NOW.get()
    }

    pub(crate) fn held_least() -> usize {
        HELD_LEAST.get()
    }

    pub(crate) fn held_most() -> usize {
        HELD_MOST.get()
    }

    pub(crate) fn time(bytes: usize) -> Duration {
        Duration::from_nanos(bytes as u64 * 1_000_000_000 / RATE)
    }

    /// When the socket will be empty, if it is this one.
    fn busy(sock: &giong::net::UdpSocket) -> Option<Instant> {
        let (port, busy) = BUSY.get()?;
        let busy = STANDS.get().map_or(busy, |left| Instant::now() + left);
        (sock.local_addr().unwrap().port() == port).then_some(busy)
    }

    pub(crate) fn says(bytes: usize) {
        SAYS.set(Some(bytes));
    }

    /// What is still in it.
    pub(crate) fn queued(sock: &giong::net::UdpSocket) -> Option<usize> {
        let left = leaves(busy(sock)?.saturating_duration_since(Instant::now()));
        Some(SAYS.get().unwrap_or(left))
    }

    /// Bytes that leave it in that time.
    pub(crate) fn leaves(time: Duration) -> usize {
        (time.as_nanos() as u64 * RATE / 1_000_000_000) as usize
    }

    /// It holds `bytes` from now on.
    pub(crate) fn resize(sock: &giong::net::UdpSocket, bytes: usize) {
        if busy(sock).is_some() {
            HOLDS_NOW.set(bytes);
            HELD_LEAST.set(bytes.min(held_least()));
            HELD_MOST.set(bytes.max(held_most()));
        }
    }

    /// Returns once there is room, and takes it. Like the kernel's, whoever
    /// asks first when there is some gets it.
    pub(crate) async fn room(sock: &giong::net::UdpSocket, len: usize) {
        let mut waits = false;
        while let Some(until) = busy(sock) {
            let now = Instant::now();
            let (left, full) = (until.saturating_duration_since(now), time(holds()));
            if left < full {
                let port = sock.local_addr().unwrap().port();
                BUSY.set(Some((port, until.max(now) + time(len))));
                break;
            }
            if !waits {
                waits = true;
                let (n, most) = WAITING.get();
                WAITING.set((n + 1, most.max(n + 1)));
                if BREAKS.take() {
                    giong::time::sleep(Duration::from_millis(1)).await;
                    panic!("a send panics, as the test asks");
                }
            }
            // Linux says so when half of it is free.
            giong::time::sleep(left - full / 2).await;
            CHARGED.set(CHARGED.get() || giong::budget::current().is_some());
        }
        if waits {
            // None, if the test has ended since.
            WAITING.set((WAITING.get().0.saturating_sub(1), WAITING.get().1));
        }
    }
}

/// A waker that an application wrote itself, and that panics when it is
/// called.
#[cfg(test)]
pub(crate) mod panics {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};
    use std::time::Duration;

    #[derive(Default)]
    pub(crate) struct Panics(AtomicBool);

    /// What it panics with, which panics when it is dropped.
    pub(crate) struct Payload;

    impl Drop for Payload {
        fn drop(&mut self) {
            panic!("what the application's code panicked with panics, as the test asks");
        }
    }

    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
            std::panic::panic_any(Payload);
        }
    }

    impl Panics {
        /// Has `wait` wait with such a waker.
        #[track_caller]
        pub(crate) fn wait(wait: Pin<&mut impl Future>) -> Arc<Panics> {
            let panics = Arc::new(Panics::default());
            let waker = Waker::from(panics.clone());
            assert!(wait.poll(&mut Context::from_waker(&waker)).is_pending());
            panics
        }

        /// Until it is called.
        pub(crate) async fn called(&self) {
            while !self.0.load(Ordering::Relaxed) {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }
}

/// What an endpoint asks for as the receive buffer of its socket. Linux
/// doubles it for its own bookkeeping, and gives no more than twice
/// `net.core.rmem_max`.
const RECEIVE_BUFFER: usize = 2 << 20;
/// Twice Linux's default of 212,992 bytes. Whoever has set more than this for
/// the machine (`net.core.rmem_default`) keeps it.
const SET_BY_HAND: usize = 425_984;

/// Makes room for what comes while the worker is busy. Linux's default holds
/// 270 small datagrams, less with most network cards, and a worker with 128
/// busy connections is sent more than that in one turn: the kernel drops the
/// rest, and each of those requests waits for a timeout of its client.
/// Without the room the endpoint works, only worse.
pub(crate) fn room_to_receive(sock: &UdpSocket) {
    if sock.recv_buffer_size().is_ok_and(|now| now < SET_BY_HAND) {
        let _ = sock.set_recv_buffer_size(RECEIVE_BUFFER);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::*;

    /// Runs `f` on each engine with a server whose socket is slow, and the
    /// two ends of a connection to it: the client's, and the server's. Again
    /// if it fails: on a machine with much else to do the kernel drops
    /// datagrams, as nobody reads the client's socket for a while. The
    /// endpoints are a tenant's, and what waits for the socket is not: it is to
    /// need none of the tenant's I/O slots.
    #[cfg(feature = "unstable-native-quic")]
    fn on_both<F, Fut>(f: F)
    where
        F: Fn(crate::Endpoint, crate::Connection, crate::Connection) -> Fut + Copy + 'static,
        Fut: Future<Output = Result<(), String>>,
    {
        on_both_with(move |listener, [(ours, theirs)]| f(listener, ours, theirs));
    }

    /// The same with so many connections, each from a socket of its own.
    #[cfg(feature = "unstable-native-quic")]
    fn on_both_with<const N: usize, F, Fut>(f: F)
    where
        F: Fn(crate::Endpoint, [(crate::Connection, crate::Connection); N]) -> Fut + Copy + 'static,
        Fut: Future<Output = Result<(), String>>,
    {
        use crate::engine::start;
        use crate::{drive, proto, ClientConfig, Endpoint, ServerConfig, TransportConfig};

        let run = |native| {
            let tenant = giong::budget::Budget::new("tenant", giong::budget::Limits::new());
            let work = async move {
                let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
                let pem = cert.cert.pem();
                let key = cert.key_pair.serialize_pem();
                let limits = TransportConfig::default().windows(4 << 20, 4 << 20);
                let server = ServerConfig::from_pem(pem.as_bytes(), key.as_bytes())
                    .unwrap()
                    .alpn(&[b"t"]);
                let client = ClientConfig::with_root_pem(pem.as_bytes())
                    .unwrap()
                    .alpn(&[b"t"])
                    .transport(limits);
                let bind = |server: Option<&ServerConfig>| {
                    let at = "127.0.0.1:0".parse().unwrap();
                    let sh = if native {
                        start(drive::bind(at, server).unwrap())
                    } else {
                        start(proto::bind(at, server).unwrap())
                    };
                    Endpoint { sh }
                };
                let listener = bind(Some(&server));
                let to = listener.local_addr().unwrap();
                let mut pairs = Vec::new();
                for _ in 0..N {
                    let ep = bind(None);
                    let ours = ep.connect(to, "localhost", &client).await.unwrap();
                    pairs.push((ours, listener.accept().await.unwrap()));
                }
                slow::socket(Some(to.port()));
                let r = f(listener, pairs.try_into().ok().unwrap()).await;
                assert!(!slow::is_charged());
                slow::socket(None);
                r
            };
            giong::block_on(async move { tenant.spawn(work).await.await.unwrap() })
        };
        for native in [true, false] {
            let mut r = run(native);
            for _ in 0..4 {
                r = r.or_else(|_| run(native));
            }
            r.unwrap();
        }
    }

    #[cfg(feature = "unstable-native-quic")]
    async fn give(c: &crate::Connection, len: usize) {
        let mut tx = c.open_uni().await.unwrap();
        tx.write_chunk(vec![7; len].into()).await.unwrap();
        tx.finish().unwrap();
        tx.acknowledged().await.unwrap();
    }

    #[cfg(feature = "unstable-native-quic")]
    async fn take(c: &crate::Connection, len: usize) {
        let mut rx = c.accept_uni().await.unwrap();
        assert_eq!(rx.read_to_end(len).await.unwrap().len(), len);
    }

    /// The kernel says that there is room only once half of the buffer is free.
    /// If more than half stays full, but not all, it is made to say so.
    #[test]
    fn a_socket_that_stays_half_full_is_not_waited_for() {
        use crate::depth::Depth;

        giong::block_on(async {
            let at: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let (sock, now) = (UdpSocket::bind(at).unwrap(), Instant::now());
            let port = sock.local_addr().unwrap().port();
            let looks = |depth: &mut Depth, queued| {
                slow::socket(Some(port));
                slow::says(queued);
                // At once there may be room as usual.
                assert_eq!(depth.waits(&sock, now).is_some(), queued > 0);
                assert_eq!(slow::held_most(), 80_000);
                let again = depth.waits(&sock, now + Duration::from_millis(25));
                let again = again.is_some();
                let held = (slow::held_least(), slow::held_most(), slow::holds());
                slow::socket(None);
                (again, held)
            };
            let own = 1 << 20;
            // It is small, and a batch may wait.
            let mut depth = Depth::less(20_000, now);
            assert_eq!(looks(&mut depth, 15_000), (true, (80_000, 80_000, 80_000)));
            // It has its own buffer.
            let mut depth = Depth::of(own, Arc::default());
            for queued in [700_000, own - 1] {
                assert_eq!(looks(&mut depth, queued), (true, (80_000, 2 * own, own)));
            }
            let same = (80_000, 80_000, 80_000);
            assert_eq!(looks(&mut depth, own), (true, same));
            // Or a larger one.
            let mut depth = Depth::less(own + 2, now);
            let larger = (80_000, 2 * own + 4, own + 2);
            assert_eq!(looks(&mut depth, own + 1), (true, larger));
            // Another was stuck: it has its own at once.
            let mut depth = Depth::less(20_000, now);
            depth.are_stuck();
            slow::socket(Some(port));
            slow::says(15_000);
            assert!(depth.waits(&sock, now).is_some());
            assert_eq!((slow::held_most(), slow::holds()), (own, own));
            // The kernel does not say what is in it.
            let mut depth = Depth::of(0, Arc::default());
            assert_eq!(looks(&mut depth, 0), (false, (80_000, 80_000, 80_000)));
        });
    }

    /// RFC 9000, 14: the kernel must not fragment our datagrams.
    #[cfg(target_os = "linux")]
    #[test]
    fn datagrams_are_not_to_be_fragmented() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        extern "C" {
            fn getsockopt(fd: i32, level: i32, name: i32, val: *mut i32, len: *mut u32) -> i32;
        }
        // The descriptor is not public: the sockets bound to the port.
        let check = |port: u16| {
            let mut found = 0;
            for fd in 3..1024 {
                let is_open = std::path::Path::new(&format!("/proc/self/fd/{fd}")).exists();
                if !is_open {
                    continue;
                }
                // SAFETY: only asked for its address and an option, and
                // forgotten below, so its owner stays the one to close it.
                let sock = unsafe { OwnedFd::from_raw_fd(fd) };
                let sock = std::net::UdpSocket::from(sock);
                if sock.local_addr().is_ok_and(|a| a.port() == port) {
                    let (mut val, mut len) = (-1, 4);
                    // IPPROTO_IP, IP_MTU_DISCOVER.
                    // SAFETY: `val` and `len` are valid for the call, and
                    // `len` is the size of `val`.
                    let r = unsafe { getsockopt(sock.as_raw_fd(), 0, 10, &mut val, &mut len) };
                    assert_eq!(r, 0);
                    // IP_PMTUDISC_DO is 2 and IP_PMTUDISC_PROBE 3;
                    // IP_PMTUDISC_WANT, 1, fragments what is larger than the
                    // route's MTU.
                    assert!(val == 2 || val == 3, "IP_MTU_DISCOVER is {val}");
                    found += 1;
                }
                std::mem::forget(sock);
            }
            assert!(found > 0, "the endpoint's socket");
        };
        giong::block_on(async move {
            let at = "127.0.0.1:0".parse().unwrap();
            let bound = crate::proto::bind(at, None).unwrap();
            check(bound.0.local_addr().unwrap().port());
            #[cfg(feature = "unstable-native-quic")]
            {
                let bound = crate::drive::bind(at, None).unwrap();
                check(bound.0.local_addr().unwrap().port());
            }
        });
    }

    /// An endpoint's socket holds what a few hundred clients send at once
    /// while its worker is busy: more than Linux's default, 212,992 bytes,
    /// and all of it where `net.core.rmem_max` allows it.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_socket_has_room_for_a_burst() {
        giong::block_on(async {
            let at = "127.0.0.1:0".parse().unwrap();
            let most = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(212_992);
            let check = |sock: &UdpSocket| {
                let got = sock.recv_buffer_size().unwrap();
                let plain = UdpSocket::bind(at).unwrap().recv_buffer_size().unwrap();
                assert!(got >= plain, "{got} is less than the default, {plain}");
                assert!(
                    got >= 2 * RECEIVE_BUFFER.min(most) || plain >= SET_BY_HAND,
                    "{got}"
                );
            };
            check(&crate::proto::bind(at, None).unwrap().1);
            #[cfg(feature = "unstable-native-quic")]
            check(&crate::drive::bind(at, None).unwrap().1);
        });
    }

    /// Each datagram of a refused batch goes on its own, and only a refusal
    /// of the offload turns it off: a batch too large for the path says
    /// nothing of the next one.
    #[test]
    fn a_batch_too_large_does_not_turn_the_offload_off() {
        giong::block_on(async {
            let at: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let from = UdpSocket::bind(at).unwrap();
            let to = UdpSocket::bind(at).unwrap();
            let addr = to.local_addr().unwrap();
            let batch = [[1; 100], [2; 100], [3; 100]].concat();
            for (why, off) in [(Refused::Size, false), (Refused::Offload, true)] {
                let options = SendOptions::default();
                let r = why.one_by_one(&from, &batch[..250], 100, addr, &options);
                assert_eq!(r.await, off, "{why:?}");
                for sent in batch[..250].chunks(100) {
                    let (got, _) = to.recv_from().await.unwrap();
                    assert_eq!(&got[..], sent);
                }
            }
        });
    }

    /// Who has sent less goes first, the same in turn, and nobody waits for
    /// good while others keep coming.
    #[test]
    fn a_short_answer_goes_before_downloads_and_none_starves() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        let mut line = Line::default();
        assert!(line.is_empty() && line.pop(start).is_none());
        for (i, sent) in [50 << 20, 200_000, 0, 20 << 20, 65_535, 70_000]
            .into_iter()
            .enumerate()
        {
            line.push(i, sent, start + ms * i as u32);
        }
        assert_eq!(line.iter().count(), 6);
        let now = start + 10 * ms;
        let order: Vec<_> = std::iter::from_fn(|| line.pop(now)).collect();
        // The fourth is whoever has waited longest.
        let waited = [2, 4, 1, 0, 5, 3].map(|i| (i, now - (start + ms * i as u32)));
        assert_eq!(order, waited);
        assert!(line.is_empty());

        for (sent, short) in [(0, false), (1 << 20, false), (20_000, true)] {
            line.push(0, sent, start);
            assert_eq!(line.has_short(), short, "{sent}");
        }
        line = Line::default();

        line.push(0, 1 << 30, start);
        let pops = (1..100).find(|&n| {
            line.push(n, 0, start + ms * n as u32);
            line.pop(now).unwrap().0 == 0
        });
        assert!(pops.unwrap() as u64 <= OLDEST);
    }

    /// A sender faster than its interface: the socket is full most of the
    /// time. Nothing is lost on the way, so nothing may count as lost, and
    /// what cannot go yet is not built. The window grows to what the socket
    /// and one turn of the driver hold, and no further: that much is on its
    /// way at once when something behind the interface becomes narrower. The
    /// socket holds what goes out in 4 ms, and more only for a worker that is
    /// kept from its processor. If that is for long, the client's socket gets
    /// more at once than it has room for, and the kernel drops the rest.
    #[test]
    #[cfg(feature = "unstable-native-quic")]
    fn a_full_socket_neither_reorders_nor_piles_up() {
        use crate::engine::Engine;

        const SIZE: usize = if cfg!(giong_tsan) {
            1_500_000
        } else {
            3_000_000
        };
        // Under ThreadSanitizer the socket is not full most of the time: the
        // sender is held back by the processor between, which says nothing
        // of the window.
        const WINDOW: u64 = if cfg!(giong_tsan) {
            u64::MAX
        } else {
            1_000_000
        };
        on_both(|listener, ours, theirs| async move {
            let watch = giong::spawn(async move {
                let (mut most, mut away, ms) = (0, 0, Duration::from_millis(1));
                while slow::is_on() {
                    most = most.max(match &listener.engine() {
                        Engine::Native(sh) => sh.waiting(),
                        Engine::Quinn(sh) => sh.waiting(),
                    });
                    let at = Instant::now();
                    giong::time::sleep(ms).await;
                    away = away.max(slow::leaves(at.elapsed().saturating_sub(ms)));
                }
                (most, away)
            });
            let sent = giong::spawn(async move {
                give(&theirs, SIZE).await;
                theirs.stats()
            });
            take(&ours, SIZE).await;
            let (stats, most) = (sent.await.unwrap(), slow::most_waiting());
            let holds = slow::held_least();
            slow::socket(None);
            assert!(most > 0, "the socket was never full");
            let (built, away) = watch.await.unwrap();
            let window = stats.congestion_window;
            let good = (stats.lost_packets, stats.congestion_events) == (0, 0)
                && (80_000..WINDOW).contains(&window)
                // What goes out in 4 ms, or a little more.
                && (holds < 20_000 + away || cfg!(not(target_os = "linux")));
            let good = (good || away > 100_000) && most == 1 && built <= 64;
            let what = format!("{most} sends, {built} batches, {holds}, {away}, {stats:?}");
            good.then_some(()).ok_or(what)
        });
    }

    /// A short answer does not wait behind what another connection has in
    /// line for a full socket.
    #[test]
    #[cfg(all(feature = "unstable-native-quic", target_os = "linux"))]
    fn a_short_answer_goes_past_what_waits() {
        let Some(own) = giong::block_on(async {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.send_queued().ok()?;
            sock.send_buffer_size().ok()
        }) else {
            return;
        };
        on_both_with(
            move |listener, [(ours, theirs), (other, others)]| async move {
                // What is left of the handshakes goes first: an answer never
                // goes past what its own peer is to get.
                slow::socket(None);
                giong::time::sleep(Duration::from_millis(60)).await;
                slow::socket(Some(listener.local_addr().unwrap().port()));
                // Fuller than full, but by less than such answers may add.
                slow::stands(80_000, own / 4 * 5);
                giong::spawn(async move { give(&theirs, 200_000).await });
                giong::time::sleep(Duration::from_millis(3)).await;
                let came = std::rc::Rc::new(std::cell::Cell::new(false));
                let first = giong::spawn({
                    let came = came.clone();
                    async move {
                        let mut rx = ours.accept_uni().await.unwrap();
                        rx.read().await.unwrap();
                        came.set(true);
                        ours
                    }
                });
                giong::spawn(async move { give(&others, 100).await });
                let short = giong::time::timeout(Duration::from_secs(2), take(&other, 100)).await;
                let before = short.is_ok() && !came.get();
                let holds = (slow::held_most(), slow::holds());
                slow::socket(None);
                first.await.unwrap();
                // It was larger only for the time of the send.
                let good = before && holds.0 >= 2 * holds.1;
                good.then_some(()).ok_or(format!("{short:?}, {holds:?}"))
            },
        );
    }

    /// Only the first of an answer, only so much of all, and never past what
    /// the same peer is to get before.
    #[test]
    fn who_goes_past_what_waits() {
        let at = |n: u16| SocketAddr::from(([203, 0, 113, 1], n));
        let mut past = Past::of(3_000);
        past.waits_next(Some(at(1)));
        let opens = |past: &Past, sent, n| past.opens(sent, at(n), [at(2), at(3)].into_iter());
        assert!(opens(&past, 0, 4) && opens(&past, SHORT_ANSWER - 1, 4));
        assert!(!opens(&past, SHORT_ANSWER, 4));
        assert_eq!([1, 2, 3].map(|n| opens(&past, 0, n)), [false; 3]);
        past.took(1_200);
        assert!(past.takes(0));
        past.took(1_200);
        assert!(!past.takes(0) && !opens(&past, 0, 4));

        giong::block_on(async {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            slow::socket(Some(sock.local_addr().unwrap().port()));
            let depth = Depth::of(100_000, Default::default());
            for (queued, full, waits, takes) in [
                (149_999, true, false, true),
                (150_000, true, false, false),
                (10_000, true, true, false),
                (10_000, false, false, false),
            ] {
                slow::says(queued);
                let mut past = Past::default();
                if waits {
                    past.waits(true);
                }
                past.turn(&depth, &sock, full);
                assert_eq!(past.takes(0), takes, "{queued} {full} {waits}");
            }
            // No batch has more than half of the buffer go past it.
            slow::says(10_000);
            let mut past = Past::default();
            for takes in [true, false] {
                past.turn(&depth, &sock, true);
                assert_eq!(past.takes(0), takes);
                past.took(50_000);
            }
            past.waits_next(None);
            past.turn(&depth, &sock, true);
            assert!(past.takes(0));
            // It has room for the time of a send.
            for (queued, most) in [(99_999, 80_000), (100_000, 200_000)] {
                slow::socket(Some(sock.local_addr().unwrap().port()));
                slow::says(queued);
                if depth.opens(&sock) {
                    assert_eq!(slow::holds(), 200_000);
                    depth.is_full_again(&sock);
                    assert_eq!(slow::holds(), 100_000);
                }
                assert_eq!(slow::held_most(), most);
            }
            slow::socket(None);
        });
    }

    /// A worker with something else to do comes late to a socket that holds
    /// little: it is empty by then, and is to hold more.
    #[test]
    #[cfg(all(feature = "unstable-native-quic", target_os = "linux"))]
    fn a_driver_that_comes_late_gets_a_fuller_socket() {
        // Under ThreadSanitizer the socket is slower than that.
        const LATE: Duration = Duration::from_millis(if cfg!(giong_tsan) { 200 } else { 12 });
        on_both(|_listener, ours, theirs| async move {
            giong::spawn(async move {
                while slow::is_on() {
                    std::thread::sleep(LATE);
                    giong::time::sleep(LATE / 12).await;
                }
            });
            giong::spawn(async move { give(&theirs, 1_500_000).await });
            take(&ours, 1_500_000).await;
            let holds = slow::holds();
            slow::socket(None);
            // What goes out in 4 ms is 16,000 bytes, and 48,000 while the
            // worker is away. The rate it measures may be a little less.
            (holds > 40_000).then_some(()).ok_or(format!("{holds}"))
        });
    }

    /// A task may send so many datagrams at once, and one more is put off:
    /// the socket has room for it all the same.
    #[test]
    fn a_send_that_is_put_off_does_not_find_the_socket_full() {
        giong::block_on(async {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let to = sock.local_addr().unwrap();
            let mut put_off = 0;
            for _ in 0..1000 {
                let mut send = Box::pin(sock.send_to(vec![0; 100], to));
                let mut cx = std::task::Context::from_waker(Waker::noop());
                if send.as_mut().poll(&mut cx).is_pending() {
                    put_off += 1;
                    let full = |sure: bool| {
                        assert!(!sure, "the socket is not full");
                        None
                    };
                    let (r, _) = sent(send, full).await;
                    r.unwrap();
                }
            }
            assert!(put_off > 0);
        });
    }

    /// Who waits for room says so again when asked to, and not else.
    #[test]
    fn a_send_that_waits_for_long_says_so_again() {
        giong::block_on(async {
            for (after, says) in [(None, &[false, true][..]), (Some(1), &[false, true, true])] {
                let said = RefCell::new(Vec::new());
                let send = async {
                    while said.borrow().len() < says.len() {
                        giong::time::sleep(Duration::from_millis(5)).await;
                    }
                    // Time for once more.
                    giong::time::sleep(Duration::from_millis(5)).await;
                };
                sent(send, |sure| {
                    said.borrow_mut().push(sure);
                    after.map(Duration::from_millis)
                })
                .await;
                let said = said.into_inner();
                assert!(said.starts_with(says), "{after:?}: {said:?}");
                assert!(after.is_some() || said == says, "{said:?}");
            }
        });
    }

    #[test]
    // Two different wakers are needed, which `Waker::noop` cannot give.
    #[allow(clippy::manual_noop_waker)]
    fn a_task_polled_again_is_not_added_again() {
        struct Task;
        impl std::task::Wake for Task {
            fn wake(self: Arc<Self>) {}
        }
        let a = Waker::from(Arc::new(Task));
        let b = Waker::from(Arc::new(Task));
        let mut list = Waiters::default();
        for _ in 0..100 {
            add_waker(&mut list, &a);
        }
        assert_eq!(list.len(), 1);
        add_waker(&mut list, &b);
        add_waker(&mut list, &b);
        assert_eq!(list.len(), 2);
        // Many of them, in turns: the list stays within twice their number,
        // and has all of them, the first first.
        let tasks: Vec<_> = (0..20).map(|_| Waker::from(Arc::new(Task))).collect();
        let mut list = Waiters::default();
        for w in tasks.iter().cycle().take(2000) {
            add_waker(&mut list, w);
        }
        assert!(list.len() <= 2 * tasks.len(), "{}", list.len());
        for (kept, w) in list.list.iter().zip(&tasks) {
            assert!(kept.will_wake(w));
        }
    }

    /// What a list of [`Waiters`] keeps of tasks that are over, each of which
    /// waited once, is bounded; those that still wait are woken for it, but
    /// not again and again.
    #[test]
    fn tasks_that_are_over_do_not_pile_up() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Task(AtomicUsize);
        impl std::task::Wake for Task {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut list = Waiters::default();
        // They wait for good, and ask again when they are woken.
        let waiting: Vec<Arc<Task>> = (0..100).map(|_| Arc::default()).collect();
        let mut woken = vec![0; waiting.len()];
        let mut over = Vec::new();
        for round in 0..10_000 {
            for (task, was) in waiting.iter().zip(&mut woken) {
                let is = task.0.load(Ordering::Relaxed);
                if is > *was || round == 0 {
                    *was = is;
                    add_waker(&mut list, &task.clone().into());
                }
            }
            let task = Arc::<Task>::default();
            over.push(Arc::downgrade(&task));
            add_waker(&mut list, &task.into());
            // A hundred of them a second.
            if round % 100 == 99 {
                list.asked = list.asked.and_then(|at| at.checked_sub(ASK_AFTER));
            }
        }
        let kept = over.iter().filter(|t| t.strong_count() > 0).count();
        assert!(kept <= 400, "{kept} of {} tasks kept", over.len());
        for (n, task) in waiting.iter().enumerate() {
            let w = Waker::from(task.clone());
            assert!(
                list.list.iter().any(|k| k.will_wake(&w)),
                "the {n}th is not there"
            );
        }
        assert!(woken.iter().all(|&n| n <= 100), "{woken:?}");
    }

    /// Nor does one that panics when it is woken keep the others in the list
    /// from being woken, be it for the event or for the list's sake.
    #[test]
    fn a_waker_that_panics_leaves_the_others_theirs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Panics;
        impl std::task::Wake for Panics {
            fn wake(self: Arc<Self>) {
                panic!("the application's waker panics, as the test asks");
            }
        }
        #[derive(Default)]
        struct Counts(AtomicUsize);
        impl std::task::Wake for Counts {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let counts = Arc::new(Counts::default());
        let mut list = Waiters::default();
        add_waker(&mut list, &Arc::new(Panics).into());
        add_waker(&mut list, &counts.clone().into());
        wake_all(&mut list);
        assert_eq!(counts.0.load(Ordering::Relaxed), 1);

        add_waker(&mut list, &Arc::new(Panics).into());
        add_waker(&mut list, &counts.clone().into());
        while list.asked.is_none() {
            add_waker(&mut list, &Arc::new(Counts::default()).into());
        }
        assert_eq!(counts.0.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_refused_segmentation_offload_is_told_from_other_errors() {
        use std::io::{Error, ErrorKind};

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (offload, size, other) = ([5, 22], 90, 11);
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        let (offload, size, other) = ([5, 22], 40, 35);
        // WSAEINVAL and WSAEOPNOTSUPP, WSAEMSGSIZE; WSAEWOULDBLOCK is
        // something else.
        #[cfg(windows)]
        let (offload, size, other) = ([10022, 10045], 10040, 10035);
        let of = |code| Refused::of(&Err(Error::from_raw_os_error(code)));
        for code in offload {
            assert_eq!(of(code), Some(Refused::Offload));
        }
        assert_eq!(of(size), Some(Refused::Size));
        assert_eq!(of(other), None);
        assert_eq!(Refused::of(&Err(Error::from(ErrorKind::Other))), None);
        assert_eq!(Refused::of(&Ok(1200)), None);
    }

    #[test]
    fn a_client_keeps_two_tokens_of_each_of_256_servers() {
        let tokens = Tokens::default();
        assert_eq!(tokens.take("a"), None);
        for token in ["1", "2", "3"] {
            tokens.insert("a", token.into());
        }
        tokens.insert("b", "4".into());
        assert_eq!(tokens.take("a").as_deref(), Some(&b"2"[..]));
        assert_eq!(tokens.take("a").as_deref(), Some(&b"3"[..]));
        assert_eq!(tokens.take("a"), None);
        // "b" is heard of again, so it outlives the ones after it.
        for n in 0..SERVERS - 1 {
            tokens.insert(&n.to_string(), "x".into());
        }
        tokens.insert("b", "5".into());
        tokens.insert("last", "y".into());
        assert_eq!(tokens.take("0"), None);
        assert_eq!(tokens.take("1").as_deref(), Some(&b"x"[..]));
        assert_eq!(tokens.take("b").as_deref(), Some(&b"4"[..]));
        assert_eq!(tokens.take("b").as_deref(), Some(&b"5"[..]));
        assert_eq!(tokens.take("b"), None);
        assert_eq!(tokens.take("last").as_deref(), Some(&b"y"[..]));
    }
}
