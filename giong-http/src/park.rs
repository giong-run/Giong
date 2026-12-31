//! Idle connections parked out of their tasks: plain TCP ones of
//! `Server::serve` and TLS ones of `Server::serve_tls` (a TLS stream first
//! gives back its record keys, see `giong_tls::TlsStream::idle`), and those
//! of `Server::serve_h3` on Gióng's own QUIC engine. HTTP/1.1 first; what is different with HTTP/2 and
//! HTTP/3 is below.
//!
//! A keep-alive connection waiting for its next request needs nothing but
//! its socket, its place under `max_connections` and its idle deadline, yet
//! its task keeps the whole connection future (the read and write state, the
//! alarm, the handler's room: about 800 bytes), an entry in the executor's
//! task table and one in the timer wheel. Once a connection has been idle
//! for `Server::park_idle_after`, it hands its socket and slot to the accept
//! loop's [`Parking`] and its task ends. The socket's receive stays armed in
//! the driver, with a waker that names the parked entry: data, the end of
//! the stream or an error wakes it, and a new task serves the connection
//! again, reading what arrived as the old one would have.
//!
//! One sweeper task per `Parking` revives the connections woken and closes
//! those whose idle deadline passes, with one alarm for all of them: they
//! park in the order they went idle and share the idle timeout, so the first
//! parked is the first to expire. It is spawned with the accept loop, so
//! that it holds one of the first entries of the worker's task table: a task
//! spawned in the middle of a burst of connections would keep the table at
//! the size the burst grew it to, as would an alarm armed then in the timer
//! wheel (the sweeper arms a new alarm after each burst for that reason).
//!
//! A parked connection costs its entry (80 bytes: the socket, the slot, the
//! generation and the deadline), its place in the deadline queue (12) and
//! the driver's registration of its receive, instead of about 1.2 KiB
//! (`bench/results/idle-park`). A TLS one's entry holds its `TlsStream`,
//! whose session (its traffic secrets and key schedule) stays on the heap:
//! 1.2 KiB of resident memory per idle HTTPS connection instead of 3.0 KiB
//! (`bench/results/tls-park`, `bench/results/tls-schedule`). After a burst
//! of connections parks, the
//! memory of their tasks goes back to the system (see
//! `giong::release_free_memory`). A connection busier than one request per
//! `park_idle_after` never parks, and the request path pays nothing: the
//! wait for the next request arms the connection's alarm for the park time
//! instead of the idle deadline (`Config::park_after`), and parking itself
//! is out of line.
//!
//! An HTTP/2 connection parks when no stream of it is open and nothing is
//! left to send (`h2::server::Session::rest`). What its session cannot make
//! again (the header tables, the windows, the last stream) is written into
//! some hundred bytes on the [`Shelves`], and read back when the client
//! sends its next frame. It never moves to a new process, and is served
//! again to say GOAWAY when it expires or the server shuts down.
//!
//! An HTTP/3 connection (`h3::server::Away`) hands in its QUIC connection
//! without the handles of its streams, of which it keeps the numbers
//! (`giong_quic::Connection::park`). QUIC sees to its idle timeout and to
//! its keep-alives, and wakes it for the client's next stream, for more on
//! one of the client's control streams and once it is over. It is served
//! again whenever it leaves its entry, and never moves either.

use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering as Order;
use std::collections::{BinaryHeap, VecDeque};
use std::future::{poll_fn, Future};
use std::net::{Ipv4Addr, SocketAddr};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU16, Ordering};
#[cfg(all(feature = "rescue", target_os = "linux"))]
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, RawWaker, RawWakerVTable, Waker};
use std::time::{Duration, Instant};

use giong::shelf::{Place, Shelves};
use giong::time::{Alarm, Rang};

use crate::h2::Rested;
use crate::server::{give_buffer, take_buffer, Slot};

#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
use crate::handoff;

/// What a parked connection's task is rebuilt with: the stream and the
/// slot, given to a new connection task of the accept loop's server, with
/// what the connection was. The address is the client's, if the parked entry
/// kept it.
pub(crate) type Revive<S> = Box<dyn Fn(S, Slot, Option<SocketAddr>, Was)>;

/// What a connection was when it parked.
pub(crate) enum Was {
    /// HTTP/1.1 between requests, with bytes received for it that the stream
    /// does not hold (a plain TCP connection handed over from another
    /// process; otherwise empty).
    Http1(Vec<u8>),
    /// HTTP/2 with no stream open: what its [`Rested`] kept.
    Http2(Vec<u8>),
}

/// A stream that can park: its receive is left armed in the driver with the
/// parked entry's waker, and what it no longer needs while parked goes.
pub(crate) trait Parkable: 'static {
    /// Other threads wake the stream's entry too (a connection of
    /// `Server::rescue_after`, which other workers answer requests on):
    /// its waker then finds the `Parking` from any thread (see [`Remote`]).
    const SHARED: bool = false;

    /// A parked one is served again to end: at its deadline and at shutdown,
    /// when it tells its client, as an HTTP/2 connection does. It never moves
    /// to a new process.
    const COMES_BACK: bool = false;

    /// Called as the stream parks, after its receive was polled with the
    /// entry's waker: `waker`, for what the stream still has to arm.
    fn parked(&mut self, waker: &Waker);

    /// Whether a parked stream that reaches its idle deadline is closed.
    /// One that says no is served again in a task instead, which knows
    /// what to do with it: it was not idle for all that time.
    fn expires(&mut self) -> bool {
        true
    }

    /// What the stream is in a hand-over (`crate::handoff::KIND_TCP`, `_TLS`).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    const KIND: u8;

    /// Takes the connection out of this process (see `crate::handoff`).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn detach(self) -> impl Future<Output = Result<handoff::Outgoing, Self>>
    where
        Self: Sized;

    /// Takes up a connection another process handed over, and the bytes
    /// received for it that the stream does not hold.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn attach(fd: std::os::fd::OwnedFd, state: handoff::Secret) -> std::io::Result<(Self, Vec<u8>)>
    where
        Self: Sized;
}

impl Parkable for giong::net::TcpStream {
    fn parked(&mut self, _: &Waker) {
        self.recv_idle();
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    const KIND: u8 = handoff::KIND_TCP;

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    async fn detach(self) -> Result<handoff::Outgoing, Self> {
        match giong::net::TcpStream::detach(self).await {
            Ok(d) => Ok(handoff::Outgoing {
                fd: d.fd,
                state: handoff::Secret(d.received),
            }),
            Err((stream, _)) => Err(stream),
        }
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn attach(
        fd: std::os::fd::OwnedFd,
        mut state: handoff::Secret,
    ) -> std::io::Result<(Self, Vec<u8>)> {
        let stream = giong::net::TcpStream::from_std(std::net::TcpStream::from(fd));
        let _ = stream.set_nodelay(true);
        Ok((stream, std::mem::take(&mut state.0)))
    }
}

#[cfg(feature = "tls")]
impl Parkable for giong_tls::TlsStream {
    fn parked(&mut self, _: &Waker) {
        self.tcp().recv_idle();
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    const KIND: u8 = handoff::KIND_TLS;

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    async fn detach(self) -> Result<handoff::Outgoing, Self> {
        match giong_tls::TlsStream::detach(self).await {
            Ok((fd, state)) => Ok(handoff::Outgoing {
                fd,
                state: handoff::Secret(state.as_bytes().to_vec()),
            }),
            Err((stream, _)) => Err(stream),
        }
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn attach(
        fd: std::os::fd::OwnedFd,
        mut state: handoff::Secret,
    ) -> std::io::Result<(Self, Vec<u8>)> {
        let tcp = giong::net::TcpStream::from_std(std::net::TcpStream::from(fd));
        let _ = tcp.set_nodelay(true);
        let state = giong_tls::HandoffState::from_bytes(std::mem::take(&mut state.0));
        Ok((giong_tls::TlsStream::attach(tcp, state)?, Vec::new()))
    }
}

/// What a connection's slot knows of its accept loop's [`Parking`], whatever
/// the stream: enough to reserve an entry and wake the sweeper, and the
/// `Parking` itself to park in.
pub(crate) trait AnyParking {
    fn reserve(&self, deadline: Instant) -> (Reserved, Waker);
    fn unreserve(&self, reserved: Reserved);
    fn wake_sweeper(&self);
    fn into_any(self: Rc<Self>) -> Rc<dyn Any>;
    /// Whether connections on streams of the type `stream` park here.
    fn holds(&self, stream: TypeId) -> bool;
    /// A time before any of the accept loop's connections was there.
    fn epoch(&self) -> Instant;
    /// The accept loop hands its connections to a new process at shutdown
    /// (or will try): a connection answers without `Connection: close`, and
    /// once idle in a shutdown parks at once.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn hands_over(&self) -> bool;
}

/// What a waker reaches, whatever the stream.
trait WakeEntry {
    /// Entry `idx`'s full generation, if it can be read now.
    fn generation(&self, idx: u32) -> Option<Option<u32>>;
    fn woken(&self, idx: u32, generation: Option<u32>);
    /// Its streams are [`Parkable::SHARED`].
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    fn shared(&self) -> bool;
}

/// What other threads reach of a `Parking` whose streams they wake
/// ([`Parkable::SHARED`]): the entries they woke, which its sweeper takes
/// from here, and the sweeper's task to wake for them.
#[cfg(all(feature = "rescue", target_os = "linux"))]
#[derive(Default)]
struct Remote {
    inner: Mutex<RemoteInner>,
}

#[cfg(all(feature = "rescue", target_os = "linux"))]
#[derive(Default)]
struct RemoteInner {
    /// Entries woken from other threads, as `(index, generation)` with the
    /// 16 bits of the generation that a waker carries.
    woken: Vec<(u32, u32)>,
    /// The sweeper's task, to wake for the next entry: taken by the thread
    /// that wakes it, and put back by the sweeper when it next runs.
    sweeper: Option<Waker>,
}

/// The `Remote`s of the process, by the id of their `Parking`: unlike the
/// ids of the other `Parking`s, unique among all the threads.
#[cfg(all(feature = "rescue", target_os = "linux"))]
static REMOTES: Mutex<Vec<(u16, std::sync::Weak<Remote>)>> = Mutex::new(Vec::new());

#[cfg(all(feature = "rescue", target_os = "linux"))]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The parked connections of one accept loop on one worker.
pub(crate) struct Parking<S> {
    /// Unique among the `Parking`s of the process (wrapping), so that a
    /// waker can name this one in the registry of its thread.
    id: u16,
    /// `Server::shutdown_linger`: how long parked connections stay open
    /// once the runtime shuts down, for a request already on its way.
    linger: Duration,
    /// What deadlines in the queue count from, in milliseconds.
    epoch: Instant,
    revive: Revive<S>,
    inner: RefCell<Inner<S>>,
    /// Entries woken since the sweeper last ran, as `(index, generation)`;
    /// no generation for any connection in the entry. Apart from `inner`,
    /// so that a wake-up never finds it borrowed.
    ready: RefCell<Vec<(u32, Option<u32>)>>,
    /// The sweeper task's waker, while it waits.
    sweeper: Cell<Option<Waker>>,
    /// When the sweeper's alarm rings, in milliseconds as in [`Queued`] (none
    /// for no alarm): a park with an earlier deadline must wake it.
    armed: Cell<Option<u32>>,
    /// Connections parked since the allocator was last asked to give free
    /// memory back (see `giong::release_free_memory`), when the first of them
    /// parked, and when the last did.
    unreleased: Cell<u32>,
    first_unreleased: Cell<Option<Instant>>,
    last_park: Cell<Option<Instant>>,
    /// When the allocator was last asked.
    released: Cell<Option<Instant>>,
    /// For the wake-ups of other threads, with [`Parkable::SHARED`] streams.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    remote: Option<Arc<Remote>>,
    /// `Server::handoff_path` and `handoff_allow_exe`: where connections
    /// go at shutdown.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    handoff: Option<handoff::Config>,
    /// The hand-over failed (or nothing took the connections): the
    /// shutdown goes on as without one.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    handoff_failed: Cell<bool>,
    /// The sweeper is handing connections over: every park wakes it.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    handing: Cell<bool>,
    /// The hand-over has sent every connection that parked, has none in
    /// flight, and waits for more to park.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    handed_all: Cell<bool>,
    /// The accept loop, which at shutdown waits for its hand-over (see
    /// [`Parking::poll_handed_over`]).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    shutdown_waiter: Cell<Option<Waker>>,
}

struct Inner<S> {
    entries: Vec<Entry<S>>,
    /// Free entries, by index.
    free: Vec<u32>,
    /// Parked entries, with their idle deadlines. Entries revived since stay
    /// until they reach the front, and are then skipped (their generation has
    /// moved on).
    queue: Deadlines,
    /// Where in `rested` is what the HTTP/2 connections among them keep, by
    /// entry: apart from the entries, which cost HTTP/1.1 connections nothing
    /// for it, and only as long as the highest entry an HTTP/2 connection has
    /// been in.
    http2: Vec<Option<Place>>,
    rested: Shelves,
    /// Connections parked now.
    parked: usize,
}

/// A connection taken out of its entry.
struct Taken<S> {
    stream: S,
    slot: Slot,
    peer: Option<SocketAddr>,
    http2: Option<Vec<u8>>,
}

impl<S> Inner<S> {
    /// Queues a parked connection by its idle deadline.
    fn enqueue(&mut self, queued: Queued) {
        // Entries of connections revived since are left in the queue: once
        // they are most of it, they go.
        if self.queue.len() >= 2 * self.parked + STALE_KEPT {
            let entries = &self.entries;
            self.queue
                .retain(|q| entries[q.idx as usize].generation == q.generation);
        }
        self.queue.push(queued);
    }

    /// Takes the connection parked in entry `idx` out, and frees the entry.
    fn take(&mut self, idx: u32) -> Option<Taken<S>> {
        let at = idx as usize;
        let (stream, slot, peer) = self.entries.get_mut(at)?.take()?;
        let http2 = self.http2.get_mut(at).and_then(Option::take).map(|place| {
            let mut bytes = take_buffer();
            self.rested.take(place, &mut bytes);
            bytes
        });
        free(self, idx);
        self.parked -= 1;
        Some(Taken {
            stream,
            slot,
            peer,
            http2,
        })
    }
}

/// 12 bytes: one for every connection parked, and for each revived since
/// that has not reached the front of the queue yet.
struct Queued {
    idx: u32,
    generation: u32,
    /// Milliseconds from `Parking::epoch`, rounded up and wrapping (see
    /// `Parking::millis`).
    deadline: u32,
}

/// The heap of [`Deadlines`] has the earliest on top.
impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Order {
        (other.deadline.wrapping_sub(self.deadline) as i32).cmp(&0)
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Order> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
    }
}

impl Eq for Queued {}

/// Parked entries by their idle deadlines, the earliest first.
#[derive(Default)]
struct Deadlines {
    /// Those that parked in the order of their deadlines, as nearly all do.
    in_order: VecDeque<Queued>,
    /// Those that parked after one with a later deadline: HTTP/2 connections
    /// that park again after a PING, which does not make them less idle. Put
    /// in their place in `in_order`, each would move up to half of it: 8 µs
    /// with 100,000 parked, 0.15 ms with a million.
    late: BinaryHeap<Queued>,
}

impl Deadlines {
    fn len(&self) -> usize {
        self.in_order.len() + self.late.len()
    }

    fn push(&mut self, queued: Queued) {
        match self.in_order.back() {
            Some(last) if after(last.deadline, queued.deadline) => self.late.push(queued),
            _ => self.in_order.push_back(queued),
        }
    }

    /// Whether the earliest is in `late`.
    fn late_first(&self) -> bool {
        match (self.late.peek(), self.in_order.front()) {
            (Some(late), Some(front)) => after(front.deadline, late.deadline),
            (late, _) => late.is_some(),
        }
    }

    fn front(&self) -> Option<&Queued> {
        if self.late_first() {
            self.late.peek()
        } else {
            self.in_order.front()
        }
    }

    fn pop_front(&mut self) -> Option<Queued> {
        if self.late_first() {
            self.late.pop()
        } else {
            self.in_order.pop_front()
        }
    }

    fn retain(&mut self, keep: impl Fn(&Queued) -> bool) {
        self.in_order.retain(&keep);
        self.late.retain(&keep);
    }

    fn clear(&mut self) {
        self.in_order.clear();
        self.late.clear();
    }
}

impl<S> Default for Inner<S> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            free: Vec::new(),
            queue: Deadlines::default(),
            http2: Vec::new(),
            rested: Shelves::default(),
            parked: 0,
        }
    }
}

struct Entry<S> {
    /// Bumped every time the entry is freed, so that a late wake-up or a
    /// queue entry for an earlier connection does not reach a later one.
    generation: u32,
    /// While the entry is reserved, the connection's idle deadline as in
    /// [`Queued`], which has it once the connection has parked. From then
    /// on, the client's IPv4 address, if the slot has its port: so the
    /// kernel is not asked again (`getpeername`) as the connection wakes.
    note: u32,
    conn: Option<(S, Slot)>,
}

impl<S> Entry<S> {
    /// Takes the parked connection out, with its client's address if that
    /// was kept.
    fn take(&mut self) -> Option<(S, Slot, Option<SocketAddr>)> {
        let (stream, slot) = self.conn.take()?;
        let port = slot.port.take();
        let peer = (port != 0).then(|| (Ipv4Addr::from(self.note), port).into());
        Some((stream, slot, peer))
    }
}

/// A place reserved in a [`Parking`] for a connection that is about to
/// park, by index: its waker is registered with the socket before the
/// socket is handed over (see [`Parking::reserve`]). Four bytes, in the
/// connection's state that says why it stopped reading.
pub(crate) struct Reserved(u32);

/// Connections parked since the last release of free memory before there
/// is another (about 64 KiB of tasks).
const RELEASE_MIN: u32 = 64;
/// How long parking pauses before a release.
const RELEASE_QUIET: Duration = Duration::from_millis(50);
/// The longest a release waits for parking to pause, and the shortest time
/// between two releases.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// How many entries of revived connections the queue of deadlines may hold
/// beyond twice as many as are parked.
const STALE_KEPT: usize = 64;

static NEXT_ID: AtomicU16 = AtomicU16::new(0);

#[cfg(test)]
thread_local! {
    /// Connections parked on this thread so far.
    pub(crate) static PARKS: Cell<usize> = const { Cell::new(0) };
}

thread_local! {
    /// The `Parking`s of this thread, for their wakers.
    static REGISTRY: RefCell<Vec<(u16, Weak<dyn WakeEntry>)>> = const { RefCell::new(Vec::new()) };
}

impl<S: Parkable> Parking<S> {
    /// A `Parking` for an accept loop, and its sweeper task (see the module
    /// documentation for why it starts now).
    pub(crate) fn start(
        linger: Duration,
        revive: Revive<S>,
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))] handoff: Option<
            handoff::Config,
        >,
    ) -> Rc<Self> {
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        let remote = S::SHARED.then(Arc::<Remote>::default);
        let parking = Rc::new(Self {
            #[cfg(all(feature = "rescue", target_os = "linux"))]
            id: unused_id(remote.as_ref()),
            #[cfg(not(all(feature = "rescue", target_os = "linux")))]
            id: unused_id(),
            linger,
            epoch: giong::time::turn_clock(),
            revive,
            inner: RefCell::new(Inner::default()),
            ready: RefCell::new(Vec::new()),
            sweeper: Cell::new(None),
            armed: Cell::new(None),
            unreleased: Cell::new(0),
            first_unreleased: Cell::new(None),
            last_park: Cell::new(None),
            released: Cell::new(None),
            #[cfg(all(feature = "rescue", target_os = "linux"))]
            remote,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            handoff,
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            handoff_failed: Cell::new(false),
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            handing: Cell::new(false),
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            handed_all: Cell::new(false),
            #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
            shutdown_waiter: Cell::new(None),
        });
        REGISTRY.with(|r| {
            let mut r = r.borrow_mut();
            r.retain(|(_, p)| p.strong_count() > 0);
            let weak: Weak<dyn WakeEntry> = Rc::downgrade(&parking) as Weak<Self>;
            r.push((parking.id, weak));
        });
        drop(giong::spawn(sweep(parking.clone())));
        parking
    }

    /// Reserves an entry for a connection about to park until `deadline`
    /// at most, and the waker its socket's receive is to be polled with.
    pub(crate) fn reserve(&self, deadline: Instant) -> (Reserved, Waker) {
        let deadline = self.millis(deadline);
        let mut inner = self.inner.borrow_mut();
        let idx = match inner.free.pop() {
            Some(idx) => idx,
            None => {
                let idx = u32::try_from(inner.entries.len()).expect("fewer than 2^32 connections");
                inner.entries.push(Entry {
                    generation: 0,
                    note: 0,
                    conn: None,
                });
                idx
            }
        };
        let entry = &mut inner.entries[idx as usize];
        entry.note = deadline;
        let waker = entry_waker(self.id, idx, entry.generation, S::SHARED);
        (Reserved(idx), waker)
    }

    /// Gives a reserved entry back unused: what the connection waited for
    /// arrived as its waker was registered.
    pub(crate) fn unreserve(&self, reserved: Reserved) {
        let mut inner = self.inner.borrow_mut();
        free(&mut inner, reserved.0);
    }

    /// Parks a connection in the entry `reserved`, until its idle deadline
    /// at most. `peer`: its client's address. `http2`: what it keeps, if it is
    /// an HTTP/2 connection.
    pub(crate) fn park(
        &self,
        reserved: Reserved,
        mut stream: S,
        slot: Slot,
        peer: Option<SocketAddr>,
        http2: Option<Rested>,
    ) {
        let idx = reserved.0;
        let generation = self.inner.borrow().entries[idx as usize].generation;
        // Out of the borrow: a stream that finds it has something to read
        // already wakes its entry here.
        stream.parked(&entry_waker(self.id, idx, generation, S::SHARED));
        let deadline = {
            let mut inner = self.inner.borrow_mut();
            let entry = &mut inner.entries[idx as usize];
            debug_assert!(entry.conn.is_none());
            let (generation, deadline) = (entry.generation, entry.note);
            slot.port.set(match peer {
                Some(SocketAddr::V4(peer)) => {
                    entry.note = (*peer.ip()).into();
                    peer.port()
                }
                _ => 0,
            });
            entry.conn = Some((stream, slot));
            if let Some(Rested(record)) = http2 {
                let at = idx as usize;
                if inner.http2.len() <= at {
                    inner.http2.resize_with(at + 1, || None);
                }
                inner.http2[at] = Some(inner.rested.put(&record));
                give_buffer(record.into_inner());
            }
            inner.enqueue(Queued {
                idx,
                generation,
                deadline,
            });
            inner.parked += 1;
            deadline
        };
        #[cfg(test)]
        PARKS.with(|n| n.set(n.get() + 1));
        let now = giong::time::turn_clock();
        self.last_park.set(Some(now));
        if self.first_unreleased.get().is_none() {
            self.first_unreleased.set(Some(now));
        }
        let unreleased = self.unreleased.get() + 1;
        self.unreleased.set(unreleased);
        // The sweeper's alarm rings after this deadline (or is not armed), or
        // it is to arm its alarm for the release (see `release_at`).
        if self
            .armed
            .get()
            .map_or(true, |armed| after(armed, deadline))
            || unreleased == 1
            || unreleased == RELEASE_MIN
            || self.handing_now()
        {
            self.wake_sweeper();
        }
    }

    /// `at` in milliseconds from `epoch`, rounded up, so that a deadline in
    /// the queue is never earlier than the connection's.
    ///
    /// The count wraps (every 49.7 days): deadlines are compared with
    /// [`after`], and are never more than `i32::MAX` milliseconds from now
    /// (`Server::serve` parks only with an idle timeout below [`LONGEST_IDLE`]).
    fn millis(&self, at: Instant) -> u32 {
        let since = at.saturating_duration_since(self.epoch);
        let ms = since.as_millis() + u128::from(since.subsec_nanos() % 1_000_000 != 0);
        ms as u32
    }

    /// When the memory the parked connections' tasks held should go back to
    /// the system: once at least [`RELEASE_MIN`] have parked since the last
    /// time, when parking has paused for [`RELEASE_QUIET`] (a burst of
    /// connections going idle together is over) or [`RELEASE_WAIT`] after
    /// the first of them; fewer, once parking has paused for `RELEASE_WAIT`
    /// (the tail of a burst, or a quiet server's few connections); and never
    /// twice within `RELEASE_WAIT`.
    fn release_at(&self) -> Option<Instant> {
        let unreleased = self.unreleased.get();
        if unreleased == 0 {
            return None;
        }
        // Fewer: once parking has paused for `RELEASE_WAIT`, so that the
        // tail of a burst does not keep its tasks' memory for good.
        let quiet = self.last_park.get()?
            + if unreleased < RELEASE_MIN {
                RELEASE_WAIT
            } else {
                RELEASE_QUIET
            };
        let at = if unreleased < RELEASE_MIN {
            quiet
        } else {
            quiet.min(self.first_unreleased.get()? + RELEASE_WAIT)
        };
        Some(match self.released.get() {
            Some(released) => at.max(released + RELEASE_WAIT),
            None => at,
        })
    }

    /// Asks for the release; if another release in the process ran too
    /// recently, asks again [`RELEASE_WAIT`] later.
    fn release(&self, now: Instant) {
        self.released.set(Some(now));
        if giong::release_free_memory() {
            self.unreleased.set(0);
            self.first_unreleased.set(None);
        }
    }

    fn woken(&self, idx: u32, generation: Option<u32>) {
        if let Ok(mut ready) = self.ready.try_borrow_mut() {
            ready.push((idx, generation));
        }
        self.wake_sweeper();
    }

    /// The sweeper's task is over: no thread keeps its waker.
    fn sweeper_gone(&self) {
        self.sweeper.set(None);
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if let Some(remote) = &self.remote {
            lock(&remote.inner).sweeper = None;
        }
    }

    /// Wakes the sweeper: a connection was woken or parked, or the accept
    /// loop's slots are gone (it then ends once nothing is parked).
    pub(crate) fn wake_sweeper(&self) {
        if let Some(waker) = self.sweeper.take() {
            waker.wake();
        }
    }

    /// Takes the connection out of entry `idx` if it is still the one
    /// `generation` names (any, for `None`).
    fn take(&self, idx: u32, generation: Option<u32>) -> Option<Taken<S>> {
        let mut inner = self.inner.borrow_mut();
        let entry = inner.entries.get(idx as usize)?;
        if generation.is_some_and(|g| g != entry.generation) {
            return None;
        }
        inner.take(idx)
    }

    /// Serves a connection taken out of its entry again.
    fn serve_again(&self, conn: Taken<S>) {
        let was = conn.http2.map_or(Was::Http1(Vec::new()), Was::Http2);
        (self.revive)(conn.stream, conn.slot, conn.peer, was);
    }

    /// At shutdown: serves the parked HTTP/2 and HTTP/3 connections again,
    /// which tell their clients (GOAWAY) and close. They never move to a new
    /// process.
    fn revive_to_end(&self) {
        let conns: Vec<_> = {
            let mut inner = self.inner.borrow_mut();
            let at = |(idx, http2): (usize, &Option<_>)| http2.is_some().then_some(idx as u32);
            let idxs: Vec<u32> = if S::COMES_BACK {
                (0..inner.entries.len() as u32).collect()
            } else {
                inner.http2.iter().enumerate().filter_map(at).collect()
            };
            idxs.into_iter().filter_map(|i| inner.take(i)).collect()
        };
        for conn in conns {
            self.serve_again(conn);
        }
    }

    /// Closes the parked connections whose deadline (or `shut_at`, the
    /// end of the shutdown's linger) is not after `now`, and returns the
    /// next deadline. An HTTP/2 connection is served again instead, to
    /// tell its client (GOAWAY) before it closes, and so is, before a
    /// shutdown, one whose stream says it was not idle until now
    /// ([`Parkable::expires`]).
    fn expire(&self, now: Instant, shut_at: Option<Instant>) -> Option<Instant> {
        let now_ms = self.millis(now);
        let shut_ms = shut_at.map(|at| self.millis(at));
        let mut expired = Vec::new();
        let mut revived = Vec::new();
        let next = {
            let mut inner = self.inner.borrow_mut();
            loop {
                let Some(front) = inner.queue.front() else {
                    break None;
                };
                let (idx, generation) = (front.idx, front.generation);
                let deadline = match shut_ms {
                    Some(shut) if after(front.deadline, shut) => shut,
                    _ => front.deadline,
                };
                let entry = &inner.entries[idx as usize];
                if entry.generation != generation || entry.conn.is_none() {
                    inner.queue.pop_front();
                    continue;
                }
                if after(deadline, now_ms) {
                    // From `now` rather than `epoch`, which the count wraps
                    // around: when the alarm rings, `millis` is at least
                    // `deadline` (`now_ms` is rounded up).
                    let wait = deadline.wrapping_sub(now_ms);
                    break Some(now + Duration::from_millis(u64::from(wait)));
                }
                inner.queue.pop_front();
                if let Some(mut conn) = inner.take(idx) {
                    let ends_itself = S::COMES_BACK || conn.http2.is_some();
                    if ends_itself || (shut_ms.is_none() && !conn.stream.expires()) {
                        revived.push(conn);
                    } else {
                        expired.push(conn);
                    }
                }
            }
        };
        // Closed out of the borrow: dropping a slot may wake the accept loop.
        drop(expired);
        for conn in revived {
            self.serve_again(conn);
        }
        next
    }

    /// Moves the entries other threads woke to `ready`, and makes sure the
    /// next of them wakes the sweeper, whose task `waker` is.
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    #[allow(clippy::disallowed_methods)] // the server's own tasks
    fn take_remote(&self, waker: &Waker) {
        let Some(remote) = &self.remote else {
            return;
        };
        let woken = {
            let mut inner = lock(&remote.inner);
            if !inner
                .sweeper
                .as_ref()
                .is_some_and(|sweeper| sweeper.will_wake(waker))
            {
                inner.sweeper = Some(waker.clone());
            }
            std::mem::take(&mut inner.woken)
        };
        for (idx, generation) in woken {
            if let Some(Some(full)) = WakeEntry::generation(self, idx) {
                if full & 0xffff == generation {
                    self.ready.borrow_mut().push((idx, Some(full)));
                }
            }
        }
    }

    #[inline(always)]
    fn handing_now(&self) -> bool {
        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
        return self.handing.get();
        #[cfg(not(all(feature = "unstable-handoff", target_os = "linux")))]
        false
    }

    /// For the accept loop at shutdown, which must not end before its
    /// hand-over does: the runtime then drops every task, the sweeper's
    /// included (with its default `shutdown_grace` of zero), and with them
    /// the connections not sent yet. `Ready(true)` once the hand-over has
    /// sent every connection that parked and has none in flight; it may
    /// still send those that park later. `Ready(false)` once there is no
    /// hand-over: none was asked for, it failed, or no newer process took
    /// the connections. `Pending` meanwhile, with `waker` woken at each
    /// change.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub(crate) fn poll_handed_over(&self, waker: &Waker) -> Poll<bool> {
        if !AnyParking::hands_over(self) {
            return Poll::Ready(false);
        }
        if self.handed_all.get() && self.inner.borrow().parked == 0 {
            return Poll::Ready(true);
        }
        // The accept loop is polled by the program's own code.
        let replace = match self.shutdown_waiter.take() {
            Some(w) if giong::companion::wakes_same(&w, waker) => w,
            _ => giong::companion::kept_waker(waker),
        };
        self.shutdown_waiter.set(Some(replace));
        Poll::Pending
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn wake_shutdown_waiter(&self) {
        if let Some(waker) = self.shutdown_waiter.take() {
            // The program's own, maybe: a panic of it must not end the
            // hand-over, which calls this.
            crate::wake(waker);
        }
    }

    /// Takes every parked connection out, woken or not (the hand-over).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn take_all(&self) -> Vec<(S, Slot)> {
        let mut inner = self.inner.borrow_mut();
        let mut out = Vec::with_capacity(inner.parked);
        for idx in 0..inner.entries.len() {
            if let Some(conn) = inner.entries[idx].conn.take() {
                free(&mut inner, idx as u32);
                out.push(conn);
            }
        }
        inner.parked = 0;
        inner.queue.clear();
        drop(inner);
        self.ready.borrow_mut().clear();
        out
    }

    /// Serves a connection another process handed over, as a revived one.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub(crate) fn adopt(&self, stream: S, slot: Slot, received: Vec<u8>) {
        // Whether it had a request is not known: taken as one that had.
        slot.allow_idle();
        (self.revive)(stream, slot, None, Was::Http1(received));
    }

    /// Drops every parked connection (the sweeper task is gone: the runtime
    /// is shutting down). This also ends the cycle between the parked
    /// slots and the accept loop's slots, which hold this.
    fn clear(&self) {
        let conns: Vec<_> = {
            let mut inner = self.inner.borrow_mut();
            inner.queue.clear();
            inner.parked = 0;
            inner.free.clear();
            inner.http2.clear();
            inner.rested = Shelves::default();
            inner.entries.drain(..).filter_map(|e| e.conn).collect()
        };
        drop(conns);
    }
}

impl<S: Parkable> AnyParking for Parking<S> {
    fn reserve(&self, deadline: Instant) -> (Reserved, Waker) {
        Parking::reserve(self, deadline)
    }

    fn unreserve(&self, reserved: Reserved) {
        Parking::unreserve(self, reserved);
    }

    fn wake_sweeper(&self) {
        Parking::wake_sweeper(self);
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }

    fn holds(&self, stream: TypeId) -> bool {
        stream == TypeId::of::<S>()
    }

    fn epoch(&self) -> Instant {
        self.epoch
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn hands_over(&self) -> bool {
        self.handoff.is_some() && !self.handoff_failed.get()
    }
}

impl<S: Parkable> WakeEntry for Parking<S> {
    fn generation(&self, idx: u32) -> Option<Option<u32>> {
        let inner = self.inner.try_borrow().ok()?;
        Some(inner.entries.get(idx as usize).map(|e| e.generation))
    }

    fn woken(&self, idx: u32, generation: Option<u32>) {
        Parking::woken(self, idx, generation);
    }

    #[cfg(all(feature = "rescue", target_os = "linux"))]
    fn shared(&self) -> bool {
        S::SHARED
    }
}

impl<S> Drop for Parking<S> {
    fn drop(&mut self) {
        let id = self.id;
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if let Some(remote) = self.remote.take() {
            lock(&REMOTES).retain(|(i, r)| *i != id && r.strong_count() > 0);
            // The sweeper's task is gone, or going.
            lock(&remote.inner).sweeper = None;
        }
        let _ = REGISTRY.try_with(|r| {
            if let Ok(mut r) = r.try_borrow_mut() {
                r.retain(|(i, p)| *i != id && p.strong_count() > 0);
            }
        });
    }
}

/// An id no live `Parking` of this thread has: ids wrap after 65,536, and
/// a waker must not reach another `Parking` than its own. (One that was
/// dropped left no waker behind: it closed its sockets.) With `remote`,
/// for a `Parking` other threads wake entries of, an id no such `Parking`
/// of any thread has, under which `remote` is registered.
fn unused_id(
    #[cfg(all(feature = "rescue", target_os = "linux"))] remote: Option<&Arc<Remote>>,
) -> u16 {
    REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|(_, p)| p.strong_count() > 0);
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        let mut remotes = remote.map(|_| lock(&REMOTES));
        #[cfg(all(feature = "rescue", target_os = "linux"))]
        if let Some(remotes) = &mut remotes {
            remotes.retain(|(_, r)| r.strong_count() > 0);
        }
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            if r.iter().any(|(i, _)| *i == id) {
                continue;
            }
            #[cfg(all(feature = "rescue", target_os = "linux"))]
            if let (Some(remotes), Some(remote)) = (&mut remotes, remote) {
                if remotes.iter().any(|(i, _)| *i == id) {
                    continue;
                }
                remotes.push((id, Arc::downgrade(remote)));
            }
            return id;
        }
    })
}

fn free<S>(inner: &mut Inner<S>, idx: u32) {
    let entry = &mut inner.entries[idx as usize];
    entry.generation = entry.generation.wrapping_add(1);
    inner.free.push(idx);
}

/// Revives the connections woken, closes those whose deadline passed, and
/// gives the parked tasks' memory back after a burst. Ends once nothing is
/// parked and either the runtime is shutting down or the accept loop's
/// slots are gone (this task then holds the last reference).
#[allow(clippy::disallowed_methods)] // the server's own tasks
fn sweep<S: Parkable>(parking: Rc<Parking<S>>) -> impl Future<Output = ()> {
    /// Drops the parked connections if the task is dropped before it ends
    /// (at the runtime's teardown).
    struct Clear<S: Parkable>(Rc<Parking<S>>);
    impl<S: Parkable> Drop for Clear<S> {
        fn drop(&mut self) {
            self.0.sweeper_gone();
            self.0.clear();
        }
    }
    let guard = Clear(parking);
    let mut alarm = Alarm::new();
    let mut shut_at: Option<Instant> = None;
    let mut woken = Vec::new();
    async move {
        let parking = &*guard.0;
        // Without the hand-over the wait ends only once.
        #[cfg_attr(
            not(all(feature = "unstable-handoff", target_os = "linux")),
            allow(clippy::never_loop)
        )]
        loop {
            let swept = poll_fn(|cx| loop {
                #[cfg(all(feature = "rescue", target_os = "linux"))]
                parking.take_remote(cx.waker());
                std::mem::swap(&mut woken, &mut *parking.ready.borrow_mut());
                for (idx, generation) in woken.drain(..) {
                    if let Some(conn) = parking.take(idx, generation) {
                        parking.serve_again(conn);
                    }
                }
                let now = giong::time::turn_clock();
                let next = parking.expire(now, shut_at);
                if !parking.ready.borrow().is_empty() {
                    continue;
                }
                if parking.inner.borrow().parked == 0
                    && (shut_at.is_some() || Rc::strong_count(&guard.0) == 1)
                {
                    return Poll::Ready(Swept::Done);
                }
                let release_at = parking.release_at();
                if release_at.is_some_and(|at| at <= now) {
                    parking.release(now);
                    // A new alarm, low in the timer wheel, which the burst grew.
                    alarm = Alarm::new();
                    continue;
                }
                let replace = match parking.sweeper.take() {
                    Some(w) if w.will_wake(cx.waker()) => w,
                    _ => cx.waker().clone(),
                };
                parking.sweeper.set(Some(replace));
                let next = match (next, release_at) {
                    (Some(next), Some(at)) => Some(next.min(at)),
                    (next, at) => next.or(at),
                };
                let rang = match (next, shut_at) {
                    (None, Some(_)) => {
                        parking.armed.set(None);
                        return Poll::Pending;
                    }
                    // Not armed for a deadline, but for the shutdown.
                    (None, None) => alarm.poll_until(far_future(now), cx),
                    (Some(next), Some(_)) => alarm.poll_deadline(next, cx),
                    (Some(next), None) => alarm.poll_until(next, cx),
                };
                parking.armed.set(next.map(|at| parking.millis(at)));
                match rang {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Rang::Deadline) => {}
                    Poll::Ready(Rang::Shutdown) => {
                        parking.revive_to_end();
                        #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
                        if parking.hands_over() {
                            return Poll::Ready(Swept::HandOver);
                        }
                        shut_at = Some(giong::time::turn_clock() + parking.linger);
                    }
                }
            })
            .await;
            match swept {
                Swept::Done => break,
                #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
                Swept::HandOver => {
                    if hand_over(&guard.0).await.is_ok() {
                        break;
                    }
                    // As at a shutdown without a hand-over.
                    shut_at = Some(giong::time::turn_clock() + parking.linger);
                }
            }
        }
        // Ended with nothing parked.
        parking.sweeper_gone();
    }
}

/// How the sweeper's wait ended.
enum Swept {
    /// Nothing is parked, and nothing more will be.
    Done,
    /// The runtime shuts down and the connections go to a new process.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    HandOver,
}

/// Hands the parked connections, and those that park from now on, to the
/// process at `Server::handoff_path` (see `crate::handoff`), until the
/// accept loop has no connection left. `Err` if the hand-over cannot start
/// or breaks: connections not handed over then end as at any shutdown.
#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
async fn hand_over<S: Parkable>(rc: &Rc<Parking<S>>) -> Result<(), ()> {
    let parking = &**rc;
    let cfg = parking
        .handoff
        .clone()
        .expect("hands over only with a path");
    parking.handing.set(true);
    let res = hand_over_to(rc, &cfg).await;
    parking.handing.set(false);
    parking.handed_all.set(false);
    let res = match res {
        Ok(true) => Ok(()),
        // No newer process: a plain shutdown.
        Ok(false) => {
            parking.handoff_failed.set(true);
            Err(())
        }
        Err(e) => {
            parking.handoff_failed.set(true);
            handoff::note_failure(&e);
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "giong-http: connections not handed over to {}: {e}; the rest close as at any \
                 shutdown",
                cfg.path.display()
            );
            Err(())
        }
    };
    // The accept loop need not wait for it any longer.
    parking.wake_shutdown_waiter();
    res
}

#[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
#[allow(clippy::disallowed_methods)] // the server's own tasks
async fn hand_over_to<S: Parkable>(
    rc: &Rc<Parking<S>>,
    cfg: &handoff::Config,
) -> std::io::Result<bool> {
    let parking = &**rc;
    let Some(stream) = handoff::connect(cfg).await? else {
        return Ok(false);
    };
    loop {
        let conns = parking.take_all();
        if conns.is_empty() {
            // Only this task holds the `Parking`: the accept loop and every
            // connection of it are gone.
            if Rc::strong_count(rc) == 1 {
                return Ok(true);
            }
            parking.handed_all.set(true);
            parking.wake_shutdown_waiter();
            poll_fn(|cx| {
                if parking.inner.borrow().parked > 0 || Rc::strong_count(rc) == 1 {
                    return Poll::Ready(());
                }
                let replace = match parking.sweeper.take() {
                    Some(w) if w.will_wake(cx.waker()) => w,
                    _ => cx.waker().clone(),
                };
                parking.sweeper.set(Some(replace));
                Poll::Pending
            })
            .await;
            parking.handed_all.set(false);
            continue;
        }
        let start = Instant::now();
        let mut out = Vec::with_capacity(conns.len());
        let mut dropped = 0u64;
        for (stream, slot) in conns {
            match stream.detach().await {
                Ok(o) => out.push(o),
                // Busy, closing, or not of a kind that moves: it ends here.
                Err(stream) => {
                    drop(stream);
                    dropped += 1;
                }
            }
            drop(slot);
        }
        let detach_ns = start.elapsed().as_nanos() as u64;
        let batches = out.len().div_ceil(handoff::BATCH) as u64;
        for batch in out.chunks(handoff::BATCH) {
            handoff::send_batch(&stream, S::KIND, batch).await?;
        }
        let ns = start.elapsed().as_nanos() as u64;
        handoff::note(|s| {
            s.sent += out.len() as u64;
            s.dropped += dropped;
            s.send_ns += ns;
            s.detach_ns += detach_ns;
            s.batches += batches;
        });
    }
}

/// The idle timeout below which connections park: their deadlines are
/// then less than `i32::MAX` milliseconds (24.8 days) away.
pub(crate) const LONGEST_IDLE: Duration = Duration::from_secs(24 * 86_400);

/// Whether the time `a` comes after `b`, both in the wrapping milliseconds
/// of [`Parking::millis`], less than `i32::MAX` milliseconds apart.
fn after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// A deadline that does not come, for an alarm that only waits for the
/// shutdown.
fn far_future(now: Instant) -> Instant {
    now + Duration::from_secs(86_400 * 365)
}

// A parked entry's waker: no allocation, the entry named in the data word
// (the `Parking`'s id, the low 16 bits of the entry's generation and its
// index), looked up in this thread's registry when woken. Woken only by the
// driver of this worker; a wake-up on another thread finds nothing and is
// ignored.
//
// The waker of an entry other threads wake too (`Parkable::SHARED`) has a
// vtable of its own: woken on another thread than its `Parking`'s, it finds
// the `Parking`'s `Remote` in the registry of the process, leaves the entry
// there and wakes the sweeper's task, which is one any thread can wake.

const VTABLE: RawWakerVTable = RawWakerVTable::new(clone_raw, wake_raw, wake_raw, drop_raw);

#[cfg(all(feature = "rescue", target_os = "linux"))]
const SHARED_VTABLE: RawWakerVTable =
    RawWakerVTable::new(clone_shared, wake_shared, wake_shared, drop_raw);

fn entry_waker(id: u16, idx: u32, generation: u32, shared: bool) -> Waker {
    // 64-bit targets only (`Server::serve` parks nothing elsewhere).
    let data =
        ((u64::from(id) << 48) | (u64::from(generation & 0xffff) << 32) | u64::from(idx)) as usize;
    #[cfg(all(feature = "rescue", target_os = "linux"))]
    let vtable = if shared { &SHARED_VTABLE } else { &VTABLE };
    #[cfg(not(all(feature = "rescue", target_os = "linux")))]
    let vtable = {
        debug_assert!(!shared);
        &VTABLE
    };
    // SAFETY: the data word is a plain number, never dereferenced, and the
    // vtables' functions are sound for any data word, on any thread.
    unsafe { Waker::from_raw(RawWaker::new(data as *const (), vtable)) }
}

fn clone_raw(data: *const ()) -> RawWaker {
    RawWaker::new(data, &VTABLE)
}

#[cfg(all(feature = "rescue", target_os = "linux"))]
fn clone_shared(data: *const ()) -> RawWaker {
    RawWaker::new(data, &SHARED_VTABLE)
}

fn drop_raw(_: *const ()) {}

/// The `Parking`, the 16 bits of the generation and the entry a waker's
/// data word names.
fn named(data: *const ()) -> (u16, u32, u32) {
    let data = data as usize as u64;
    (
        (data >> 48) as u16,
        ((data >> 32) & 0xffff) as u32,
        data as u32,
    )
}

/// The `Parking` of this thread with the id `id`.
fn local(id: u16) -> Option<Rc<dyn WakeEntry>> {
    REGISTRY
        .try_with(|r| {
            r.try_borrow()
                .ok()?
                .iter()
                .find(|(i, _)| *i == id)
                .and_then(|(_, p)| p.upgrade())
        })
        .ok()
        .flatten()
}

fn wake_local(parking: &dyn WakeEntry, idx: u32, generation: u32) {
    match parking.generation(idx) {
        Some(Some(full)) if full & 0xffff == generation => parking.woken(idx, Some(full)),
        Some(_) => {}
        // Borrowed (never by the driver's wake-ups in practice): revive
        // whatever is in the entry, a spurious revival only costs a task.
        None => parking.woken(idx, None),
    }
}

fn wake_raw(data: *const ()) {
    let (id, generation, idx) = named(data);
    if let Some(parking) = local(id) {
        wake_local(&*parking, idx, generation);
    }
}

#[cfg(all(feature = "rescue", target_os = "linux"))]
fn wake_shared(data: *const ()) {
    let (id, generation, idx) = named(data);
    // On the thread of its `Parking`: the driver's wake-up. A `Parking` of
    // this thread that other threads do not wake may have the same id as
    // one of another thread that they do.
    if let Some(parking) = local(id).filter(|parking| parking.shared()) {
        wake_local(&*parking, idx, generation);
        return;
    }
    let remote = lock(&REMOTES)
        .iter()
        .find(|(i, _)| *i == id)
        .and_then(|(_, r)| r.upgrade());
    let Some(remote) = remote else {
        return;
    };
    let sweeper = {
        let mut inner = lock(&remote.inner);
        inner.woken.push((idx, generation));
        inner.sweeper.take()
    };
    if let Some(sweeper) = sweeper {
        sweeper.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(inner: &mut Inner<()>) -> u32 {
        inner.entries.push(Entry {
            generation: 0,
            note: 0,
            conn: None,
        });
        inner.parked += 1;
        inner.entries.len() as u32 - 1
    }

    #[test]
    fn a_connection_that_parks_again_is_queued_by_its_own_deadline() {
        let mut inner = Inner::<()>::default();
        // Around the wrap of the count.
        for ms in [0u32, 10, 20, 20, 30, 15, 5, 20, 40] {
            let idx = entry(&mut inner);
            inner.enqueue(Queued {
                idx,
                generation: 0,
                deadline: ms.wrapping_sub(18),
            });
        }
        let sorted = [0u32, 5, 10, 15, 20, 20, 20, 30, 40].map(|ms| ms.wrapping_sub(18));
        assert_eq!(inner.queue.len(), sorted.len());
        // As the sweeper reads them.
        for deadline in sorted {
            assert_eq!(inner.queue.front().map(|q| q.deadline), Some(deadline));
            assert_eq!(inner.queue.pop_front().map(|q| q.deadline), Some(deadline));
        }
        assert!(inner.queue.front().is_none() && inner.queue.pop_front().is_none());
        // The one it was put before is gone.
        for (generation, deadline) in [(1, 10), (0, 5)] {
            inner.enqueue(Queued {
                idx: 0,
                generation,
                deadline,
            });
        }
        inner.queue.retain(|q| q.generation == 0);
        assert_eq!(inner.queue.pop_front().map(|q| q.deadline), Some(5));
    }

    /// A connection that parks between any two of its requests leaves an
    /// entry in the queue each time: with a long idle timeout they would add
    /// up to thousands.
    #[test]
    fn the_queue_of_deadlines_does_not_grow_with_every_park() {
        let later = |park: u32| 1 + park;
        let earlier = |park: u32| 20_000 - park;
        does_not_grow(0, later);
        // A connection that pings: its deadline is before one that parked.
        does_not_grow(30_000, earlier);
        does_not_grow(30_000, |_| 20_000);
    }

    fn does_not_grow(still_at: u32, busy_at: impl Fn(u32) -> u32) {
        let mut inner = Inner::<()>::default();
        let still = entry(&mut inner);
        inner.enqueue(Queued {
            idx: still,
            generation: 0,
            deadline: still_at,
        });
        let busy = entry(&mut inner);
        for deadline in (0..10_000).map(busy_at) {
            let generation = inner.entries[busy as usize].generation;
            inner.enqueue(Queued {
                idx: busy,
                generation,
                deadline,
            });
            assert!(inner.queue.len() <= 2 * 2 + STALE_KEPT + 1);
            // Woken, and its entry freed and taken again.
            free(&mut inner, busy);
            inner.free.clear();
        }
        let mut left = std::iter::from_fn(|| inner.queue.pop_front());
        assert!(left.any(|q| q.idx == still));
    }

    #[test]
    fn deadlines_compare_across_the_wrap_of_the_millisecond_count() {
        assert!(after(10, 5));
        assert!(!after(5, 10));
        assert!(!after(7, 7));
        // 49.7 days in: a deadline just past the wrap comes after a time
        // just before it, and is not taken as long past.
        assert!(after(3, u32::MAX - 2));
        assert!(!after(u32::MAX - 2, 3));
        // Up to 24.8 days apart either way.
        let day = 86_400_000u32;
        assert!(after(u32::MAX.wrapping_add(24 * day), u32::MAX));
        assert!(!after(u32::MAX, u32::MAX.wrapping_add(24 * day)));
    }
}
