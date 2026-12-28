//! Rescue of waiting requests (`Server::rescue_after`): a worker with
//! nothing to do answers the HTTP/1.1 requests that wait on the connections
//! of a worker held up in one task.
//!
//! A connection belongs to the worker that accepted it, and nothing of it
//! ever moves: its task, its handler and what they hold stay where they
//! are. What another worker can take is a request nobody has read yet. It
//! reads it from the socket through a descriptor of its own, answers it
//! with its own copy of the handler, and gives the connection back.
//!
//! # The claim
//!
//! Every connection has a [`Link`], shared by the threads, whose state says
//! who may read the socket:
//!
//! ```text
//!            awaits_request            claim (rescuer)
//!   BUSY  ------------------>  IDLE  ------------------>  RESCUED
//!         <------------------        <------------------
//!            claim (owner)             hand-back
//! ```
//!
//! Only the owner moves between `BUSY` and `IDLE`, only a rescuer between
//! `IDLE` and `RESCUED`, each with a compare-and-swap, so one side reads at
//! a time. A connection is `IDLE` only between requests, with every
//! response sent and nothing of the next request received: whoever claims
//! it starts at a request boundary, and responses keep the order of the
//! requests. The owner ends in `GONE` (it closes its descriptor afterwards)
//! or, while a rescuer has the connection, in `ORPHAN`: the rescuer then
//! finds its hand-back refused and closes the socket with its own
//! descriptor.
//!
//! For bytes to be there for whoever claims, the owner never asks its
//! driver to receive: on io_uring a receive would move the bytes to the
//! owner's buffers as they arrive, out of everyone else's reach. It waits
//! until the socket is readable (`TcpStream::readable`), claims, and reads
//! with a system call of its own (`TcpStream::recv_now`). That is what
//! `rescue_after` costs when it is on.
//!
//! A rescuer never waits for input. When the socket has nothing more, or
//! holds something it leaves to the owner (the first bytes of a request
//! that is not all there, a body read as a stream, an upgrade, HTTP/2, a
//! request to refuse), it hands the connection back with the bytes it read
//! and did not answer, which the owner then reads first.
//!
//! # Idle time
//!
//! The owner still keeps the connection's deadlines, and it sees nothing
//! of a request another worker answered. So a visit that answered
//! something writes the time it ended into the link before it gives the
//! connection back, and an owner whose wait for the next request reaches
//! its deadline looks there first (`Transport::answered_elsewhere`): the
//! idle timeout counts from the last answer, whoever gave it, and a
//! connection whose first request was answered elsewhere has had its first
//! request. While another worker has the connection, it is not idle at
//! all.
//!
//! # Parked connections
//!
//! A connection without a request for `Server::park_idle_after` gives its
//! task up as any connection of `serve` does (`crate::park`), and stays
//! `IDLE`: its next request is still for whoever claims it. Its entry in
//! the accept loop's `Parking` is woken when the socket turns readable, by
//! the owner's driver, and by every hand-back, from the thread of the
//! worker that answered: the connection then gets a task again, which finds
//! what was handed back and counts the idle time from that answer, and
//! parks again when that is long enough ago. An entry whose deadline passes
//! while another worker is answering on the connection gets a task too
//! instead of being closed.
//!
//! # Finding connections
//!
//! Each worker's connections are in an epoll set of its own (its
//! [`Member`]), which only other workers read: `epoll_wait` there names the
//! connections with something to read. They are registered edge-triggered,
//! so one that cannot be claimed (its owner is in the middle of a request)
//! is named once and not again until more arrives.
//!
//! # When
//!
//! Each worker runs a watcher task. While nothing arrives anywhere it
//! sleeps on an epoll set of the other workers' sets, without a timer.
//! While requests arrive it looks at the other workers every tick
//! (`rescue_after`): one that is in the same task poll as at the last look
//! is held up, and if the watcher's worker went to sleep since its own
//! last look (it ran out of work), it starts serving that worker's waiting
//! connections, until the worker moves on.
//!
//! # Where it stays off
//!
//! Everything here waits on descriptors that several threads read from: a
//! connection's socket, a worker's set. With the io_uring driver on Linux
//! 6.0, and on 6.1 before 6.1.7, the kernel can lose such a wait when
//! another thread takes what the descriptor was ready with (see
//! `giong::net::readable_when_shared`): an owner would sleep on a request
//! that has arrived. [`join`] gives `None` there, and the server serves as
//! it does without `rescue_after`.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::io;
use std::net::{Shutdown, SocketAddr};
use std::ops::Deref;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use giong::net::TcpStream;
use giong::process::PipeReader;
use giong::time::{sleep, timeout};

use crate::response::Body;
use crate::server::{give_buffer, take_buffer, Transport};

/// The owner is serving a request, or reading one.
const BUSY: u8 = 0;
/// Between requests: the next one is for whoever claims the connection.
const IDLE: u8 = 1;
/// Another worker is answering the connection's requests.
const RESCUED: u8 = 2;
/// The owner is done with the connection (closed, or no longer HTTP/1.1).
const GONE: u8 = 3;
/// The owner closed while another worker had the connection.
const ORPHAN: u8 = 4;

/// Connections one worker serves for others at a time: past it, waiting
/// requests wait for the next look.
const MAX_ACTIVE: usize = 256;
/// Looks without any worker moving after which a watcher stops ticking.
const QUIET_AFTER: u32 = 8;
/// A watcher that finds nothing moving while something stays readable (a
/// connection closed by its client under a handler that is waiting, say)
/// looks less and less often, down to once in this many ticks.
const LAZIEST: u32 = 64;
/// The shortest tick: `rescue_after` below it is raised to it.
pub(crate) const SHORTEST: Duration = Duration::from_micros(100);

/// What [`stamp`] counts from: the first time anything here asked.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Now, in microseconds from [`epoch`], and never zero: a time every
/// thread reads the same way, in one word of a [`Link`].
fn stamp() -> u64 {
    let since = Instant::now().saturating_duration_since(epoch());
    (since.as_micros() as u64).max(1)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Links a worker makes at a time (see [`new_link`]).
const LINKS_AT_ONCE: usize = 64;

thread_local! {
    /// The links this worker has made and not given to a connection yet.
    static SPARE: RefCell<Vec<Arc<Link>>> = const { RefCell::new(Vec::new()) };
}

/// A link for a connection just accepted. Links are made
/// [`LINKS_AT_ONCE`], so that they lie next to each other in memory and
/// not one beside each connection's task: a link lives as long as its
/// connection, a task only until the connection parks, and the memory of a
/// burst of parked tasks goes back to the system only where nothing else
/// lives in between (`crate::park`).
fn new_link(fd: RawFd, peer: Option<SocketAddr>) -> Arc<Link> {
    let mut link = SPARE.with(|spare| {
        let mut spare = spare.borrow_mut();
        if spare.is_empty() {
            spare.extend((0..LINKS_AT_ONCE).map(|_| {
                Arc::new(Link {
                    fd: -1,
                    state: AtomicU8::new(BUSY),
                    handed: AtomicBool::new(false),
                    waiting: AtomicBool::new(false),
                    answered: AtomicU64::new(0),
                    peer: None,
                    back: Mutex::new(Back::default()),
                })
            }));
        }
        spare.pop().expect("just filled")
    });
    let new = Arc::get_mut(&mut link).expect("nobody else has had it");
    new.fd = fd;
    new.peer = peer;
    link
}

/// What the threads share of one connection.
struct Link {
    /// The owner's descriptor: open until the state is `GONE` or `ORPHAN`.
    fd: RawFd,
    state: AtomicU8,
    /// `back` holds something for the owner, which reads it before the
    /// socket: no other worker takes the connection meanwhile.
    handed: AtomicBool,
    /// The owner found the connection `RESCUED` and waits for the hand-back.
    waiting: AtomicBool,
    /// When a visit of another worker that answered something last ended,
    /// as [`stamp`] counts time; zero for never. The owner's idle timeout
    /// counts from it.
    answered: AtomicU64,
    peer: Option<SocketAddr>,
    back: Mutex<Back>,
}

#[derive(Default)]
struct Back {
    /// Bytes a rescuer received and did not answer.
    prefix: Vec<u8>,
    /// The rescuer closed the connection (it answered `Connection: close`,
    /// met the end of the stream or an error, or was dropped): the owner
    /// reads the end of the stream.
    dead: bool,
    /// The owner's task, woken by a hand-back.
    waker: Option<Waker>,
}

impl Link {
    /// A rescuer gives the connection back, with the bytes it leaves to the
    /// owner.
    fn release(&self, unread: &[u8], dead: bool) {
        if dead || !unread.is_empty() {
            let mut back = lock(&self.back);
            back.prefix.extend_from_slice(unread);
            back.dead |= dead;
            // Before the state: whoever finds the connection idle again
            // finds this too.
            self.handed.store(true, SeqCst);
        }
        if self
            .state
            .compare_exchange(RESCUED, IDLE, SeqCst, SeqCst)
            .is_err()
        {
            // `ORPHAN`: the owner closed meanwhile, and the rescuer's
            // descriptor is the socket's last.
            return;
        }
        // The owner is woken if it waits for this (it found the connection
        // `RESCUED`) or has something to read that its socket will not tell
        // it about. Its waker is read after the state is written, as the
        // owner stores it before it reads the state: one of the two sees
        // the other.
        if self.handed.load(SeqCst) || self.waiting.load(SeqCst) {
            let waker = lock(&self.back).waker.clone();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

/// One worker's side of an accept loop with `rescue_after`.
pub(crate) struct Member {
    handle: giong::Handle,
    worker: usize,
    /// The worker's thread: a worker is not looked at from itself (two
    /// `serve` calls of one worker on one address).
    thread: std::thread::ThreadId,
    kind: giong::DriverKind,
    /// The worker's connections, edge-triggered. Read by other workers.
    set: OwnedFd,
    /// The other members' `set`s: readable while one of their connections
    /// has something to read.
    watch: OwnedFd,
    conns: Mutex<Slab>,
    /// Requests the worker took from its own connections: while it goes
    /// up, requests arrive and are being served.
    beat: AtomicU64,
}

#[derive(Default)]
struct Slab {
    entries: Vec<(u32, Option<Arc<Link>>)>,
    free: Vec<u32>,
}

impl Member {
    /// Registers a connection: its token in `set`.
    fn insert(&self, link: &Arc<Link>) -> io::Result<u64> {
        let token = {
            let mut slab = lock(&self.conns);
            let index = match slab.free.pop() {
                Some(index) => index,
                None => {
                    slab.entries.push((0, None));
                    (slab.entries.len() - 1) as u32
                }
            };
            let entry = &mut slab.entries[index as usize];
            entry.1 = Some(link.clone());
            u64::from(entry.0) << 32 | u64::from(index)
        };
        let events = (libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLET) as u32;
        if let Err(e) = ctl(&self.set, libc::EPOLL_CTL_ADD, link.fd, events, token) {
            self.forget(token);
            return Err(e);
        }
        Ok(token)
    }

    /// The token names no connection from now on.
    fn forget(&self, token: u64) {
        let mut slab = lock(&self.conns);
        let index = token as u32;
        if let Some(entry) = slab.entries.get_mut(index as usize) {
            if entry.0 == (token >> 32) as u32 && entry.1.take().is_some() {
                entry.0 = entry.0.wrapping_add(1);
                slab.free.push(index);
            }
        }
    }

    fn get(&self, token: u64) -> Option<Arc<Link>> {
        let slab = lock(&self.conns);
        let entry = slab.entries.get(token as u32 as usize)?;
        if entry.0 == (token >> 32) as u32 {
            entry.1.clone()
        } else {
            None
        }
    }

    /// Whether the two can take each other's waiting requests: workers on
    /// the same driver (a socket's descriptors share its non-blocking mode,
    /// which the readiness drivers set and io_uring does not), on two
    /// threads.
    fn mate(&self, other: &Member) -> bool {
        self.kind == other.kind && self.thread != other.thread
    }

    fn pulse(&self) -> giong::observe::Pulse {
        self.handle.pulse(self.worker)
    }
}

/// The members that serve one address.
struct Group {
    addr: SocketAddr,
    members: Mutex<Vec<Arc<Member>>>,
    /// Goes up when `members` changes.
    version: AtomicU64,
}

static GROUPS: Mutex<Vec<Weak<Group>>> = Mutex::new(Vec::new());

fn group_of(addr: SocketAddr) -> Arc<Group> {
    let mut groups = lock(&GROUPS);
    groups.retain(|group| group.strong_count() != 0);
    if let Some(group) = groups
        .iter()
        .filter_map(Weak::upgrade)
        .find(|group| group.addr == addr)
    {
        return group;
    }
    let group = Arc::new(Group {
        addr,
        members: Mutex::new(Vec::new()),
        version: AtomicU64::new(0),
    });
    groups.push(Arc::downgrade(&group));
    group
}

fn epoll() -> io::Result<OwnedFd> {
    // SAFETY: no pointers.
    let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor just created, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn ctl(set: &OwnedFd, op: i32, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
    let mut event = libc::epoll_event { events, u64: token };
    // SAFETY: `event` is valid for the call.
    if unsafe { libc::epoll_ctl(set.as_raw_fd(), op, fd, &mut event) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A descriptor of its own for what `fd` names.
fn dup(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: no pointers; an `fd` that is not open is an error.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor just created, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

/// A descriptor of this worker's own for an epoll set that other threads
/// hold too, for its driver to wait on. The epoll driver keeps a descriptor
/// in its own set from the first wait on, and closing one takes it out only
/// when it was the last of what it names, which this one is not: left in, it
/// would wake the worker for every event of the set, waited for or not. So
/// it is handed back to this code, which takes it out, whenever nothing
/// waits on it.
struct Watched(Option<PipeReader>);

impl Watched {
    fn new(fd: OwnedFd) -> Self {
        Watched(Some(PipeReader::from_owned_fd(fd)))
    }

    async fn readable(&self) -> io::Result<()> {
        match &self.0 {
            Some(reader) => reader.readable().await,
            None => unreachable!("taken only by `into_fd` and `drop`"),
        }
    }

    /// The descriptor, out of the driver's care.
    fn into_fd(mut self) -> Option<OwnedFd> {
        self.0.take().map(PipeReader::into_owned_fd)
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if let Some(reader) = self.0.take() {
            drop(reader.into_owned_fd());
        }
    }
}

/// When a watcher takes on another worker's waiting requests.
#[derive(Clone, Copy, PartialEq)]
enum Policy {
    /// The worker has been in one task poll from one look to the next.
    Stuck,
    /// The worker is in a task poll at the look. A benchmark hook
    /// (`GIONG_HTTP_RESCUE=now`), like `GIONG_RECV_MODE`.
    Now,
}

/// What a worker's `serve` holds of its membership, on its thread.
pub(crate) struct Mine {
    member: Arc<Member>,
    group: Arc<Group>,
    tick: Duration,
    policy: Policy,
    /// Connections of other workers being served here.
    active: Cell<usize>,
    /// The `serve` call ended.
    left: Cell<bool>,
    /// Serves a connection taken from another worker, with this worker's
    /// handler, as a task of its own.
    run: Box<dyn Fn(Rescued)>,
}

/// A worker's `serve` with `rescue_after`, for as long as it accepts.
pub(crate) struct Joined {
    mine: Rc<Mine>,
    watcher: giong::JoinHandle<()>,
}

/// Joins the workers that serve `addr`, each from its own `serve`. `None`
/// where that is not possible (no epoll set to be had, or a kernel that
/// can lose the waits all this is built on): the accept loop then serves
/// its connections as it does without `rescue_after`.
pub(crate) fn join(addr: SocketAddr, after: Duration, run: Box<dyn Fn(Rescued)>) -> Option<Joined> {
    // See "Where it stays off" in the module's documentation.
    if !giong::net::readable_when_shared() {
        return None;
    }
    let member = Arc::new(Member {
        handle: giong::handle(),
        worker: giong::worker_id(),
        thread: std::thread::current().id(),
        kind: giong::driver_kind(),
        set: epoll().ok()?,
        watch: epoll().ok()?,
        conns: Mutex::new(Slab::default()),
        beat: AtomicU64::new(0),
    });
    // The watcher's own descriptor for `watch`: a driver waits on it, and
    // what a driver holds is not shared between threads.
    let quiet = dup(member.watch.as_raw_fd()).ok()?;
    let group = group_of(addr);
    {
        let mut members = lock(&group.members);
        for other in members.iter().filter(|other| member.mate(other)) {
            let _ = ctl(
                &other.watch,
                libc::EPOLL_CTL_ADD,
                member.set.as_raw_fd(),
                libc::EPOLLIN as u32,
                0,
            );
            let _ = ctl(
                &member.watch,
                libc::EPOLL_CTL_ADD,
                other.set.as_raw_fd(),
                libc::EPOLLIN as u32,
                0,
            );
        }
        members.push(member.clone());
        group.version.fetch_add(1, SeqCst);
    }
    let policy = match std::env::var_os("GIONG_HTTP_RESCUE") {
        Some(v) if v == "now" => Policy::Now,
        _ => Policy::Stuck,
    };
    let mine = Rc::new(Mine {
        member,
        group,
        tick: after.max(SHORTEST),
        policy,
        active: Cell::new(0),
        left: Cell::new(false),
        run,
    });
    let watcher = giong::spawn(watch(mine.clone(), quiet));
    Some(Joined { mine, watcher })
}

impl Joined {
    /// A connection just accepted, as one other workers can take requests
    /// from. `Err` hands the stream back where that cannot be arranged.
    pub(crate) fn share(&self, stream: TcpStream) -> Result<Shared, TcpStream> {
        let link = new_link(stream.as_raw_fd(), stream.peer_addr().ok());
        let member = self.mine.member.clone();
        match member.insert(&link) {
            Ok(token) => Ok(Shared {
                stream,
                own: Own {
                    link,
                    member,
                    token,
                    waker: RefCell::new(None),
                    answered: Cell::new(0),
                },
            }),
            Err(_) => Err(stream),
        }
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        let mine = &self.mine;
        mine.left.set(true);
        self.watcher.abort();
        let mut members = lock(&mine.group.members);
        members.retain(|member| !Arc::ptr_eq(member, &mine.member));
        // The worker's connections go on, as its own alone: nobody looks
        // at them any more, so nobody is to be woken for them either.
        for other in members.iter() {
            let _ = ctl(
                &other.watch,
                libc::EPOLL_CTL_DEL,
                mine.member.set.as_raw_fd(),
                0,
                0,
            );
        }
        mine.group.version.fetch_add(1, SeqCst);
    }
}

/// A buffer of the worker's pool with what a receive brought, or the bytes
/// a rescuer handed back.
pub(crate) struct Buf(Vec<u8>);

impl Deref for Buf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Buf {
    fn drop(&mut self) {
        give_buffer(std::mem::take(&mut self.0));
    }
}

/// What the socket holds right now.
fn recv_now(stream: &TcpStream) -> io::Result<Buf> {
    let mut buf = Buf(take_buffer());
    stream.recv_now(&mut buf.0)?;
    Ok(buf)
}

/// A connection of an accept loop with `rescue_after`, on the worker that
/// accepted it.
pub(crate) struct Shared {
    /// Before `stream`, and dropped before it: the connection has left
    /// `IDLE` and `RESCUED` for good by the time its descriptor closes.
    /// [`Mine::sweep`] counts on it: a claim that succeeds proves that the
    /// descriptor it duplicated was still this connection's. The other way
    /// round, the number would be free while the state can still be
    /// claimed (the epoll driver closes at once), and the next socket to
    /// get it would be read by a worker that takes it for this one.
    own: Own,
    stream: TcpStream,
}

/// The owner's hold on a connection's [`Link`]: given up when the
/// connection is dropped, or goes on as a plain stream.
struct Own {
    link: Arc<Link>,
    member: Arc<Member>,
    token: u64,
    /// The waker `link` holds, to tell without its lock that it is still
    /// the task's.
    waker: RefCell<Option<Waker>>,
    /// `link.answered` when the owner last asked.
    answered: Cell<u64>,
}

impl Own {
    /// Makes sure a hand-back wakes the task that is waiting.
    #[allow(clippy::disallowed_methods)] // the server's own tasks
    fn listen(&self, waker: &Waker) {
        let mut mine = self.waker.borrow_mut();
        if mine.as_ref().is_some_and(|mine| mine.will_wake(waker)) {
            return;
        }
        lock(&self.link.back).waker = Some(waker.clone());
        *mine = Some(waker.clone());
    }
}

impl Drop for Own {
    /// The owner is done with the connection as one others can take.
    fn drop(&mut self) {
        let link = &self.link;
        let mut state = link.state.load(SeqCst);
        loop {
            let to = if state == RESCUED { ORPHAN } else { GONE };
            match link.state.compare_exchange(state, to, SeqCst, SeqCst) {
                Ok(_) => break,
                Err(now) => state = now,
            }
        }
        // The waker holds the task, which holds the link.
        lock(&link.back).waker = None;
        self.member.forget(self.token);
    }
}

/// A [`Shared`] connection that has been idle for a while, out of its task
/// (see `crate::park`). Its link stays as it was, `IDLE`: another worker
/// can still take the next request. What is left of the owner is this, in
/// its accept loop's `Parking`, woken by what would have woken its task:
/// the socket turning readable, and a hand-back.
pub(crate) struct Parked {
    /// The owner's wait for the socket, which nothing reads from the
    /// driver for (see the module's documentation), so nothing stays armed
    /// there by itself as a plain stream's receive does: the entry keeps
    /// the wait. Before `shared`: it ends before the stream is dropped.
    wait: Option<giong::net::Readable>,
    shared: Shared,
}

impl Parked {
    pub(crate) fn new(shared: Shared) -> Self {
        Self { wait: None, shared }
    }

    /// The connection, for the task that serves it again.
    pub(crate) fn revive(self) -> Shared {
        let Parked { wait, shared } = self;
        drop(wait);
        // Its task says so itself when it waits for a hand-back.
        shared.own.link.waiting.store(false, SeqCst);
        shared
    }
}

impl crate::park::Parkable for Parked {
    const SHARED: bool = true;

    fn parked(&mut self, waker: &Waker) {
        let own = &self.shared.own;
        let link = &*own.link;
        own.listen(waker);
        // Every hand-back wakes the entry from here on: a connection that
        // another worker answered on is served again in a task, which
        // counts its idle time from that answer.
        link.waiting.store(true, SeqCst);
        // This wait replaces the task's, and is the only one on the socket
        // while the connection is parked. A stream's readable waits keep
        // the waker of their latest poll only (one reader at a time, see
        // `TcpStream::readable`), so the owner's waits (`recv_idle`, `recv`,
        // `recv_into`, here) must never run at once on one connection: a
        // second one would take the first one's wake-up. They do not: the
        // task's ended when it went idle, and its next starts on `revive`.
        //
        // SAFETY: the wait goes into `self.wait`, which is declared before
        // `shared` and so dropped before the stream, and `revive`, the one
        // place that takes the stream out, drops it first.
        let mut wait = unsafe { self.shared.stream.readable_unbound() };
        let ready = Pin::new(&mut wait)
            .poll(&mut Context::from_waker(waker))
            .is_ready();
        // What a hand-back that did not see `waiting` left behind, and what
        // arrived since the connection's task last asked.
        if ready || link.handed.load(SeqCst) || link.answered.load(SeqCst) != own.answered.get() {
            waker.wake_by_ref();
        }
        if !ready {
            self.wait = Some(wait);
        }
    }

    fn expires(&mut self) -> bool {
        // Not while another worker answers on it, nor at a deadline counted
        // from before an answer.
        self.shared.answered_elsewhere().is_none()
    }

    #[cfg(feature = "unstable-handoff")]
    const KIND: u8 = crate::handoff::KIND_TCP;

    /// Never asked: an accept loop with `rescue_after` hands nothing over.
    #[cfg(feature = "unstable-handoff")]
    async fn detach(self) -> Result<crate::handoff::Outgoing, Self> {
        Err(self)
    }

    #[cfg(feature = "unstable-handoff")]
    fn attach(_: OwnedFd, _: crate::handoff::Secret) -> io::Result<(Self, Vec<u8>)> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// `stream` as a plain stream if it is a [`Shared`] one, for a connection
/// that stops being HTTP/1.1 (HTTP/2, a WebSocket): nothing of it waits for
/// another worker from then on, and it is served by the code every other
/// TCP connection is served by, instead of a copy of that code for this
/// type.
pub(crate) fn plain<T: 'static>(stream: T) -> Result<TcpStream, T> {
    let mut held = Some(stream);
    let any: &mut dyn std::any::Any = &mut held;
    if let Some(shared) = any.downcast_mut::<Option<Shared>>() {
        if let Some(shared) = shared.take() {
            return Ok(shared.into_plain());
        }
    }
    Err(held.expect("left where it was"))
}

impl Shared {
    /// The stream, no longer one that others can take requests from. Only
    /// in the middle of a request, which is the owner's.
    fn into_plain(self) -> TcpStream {
        let Shared { stream, own } = self;
        let member = own.member.clone();
        drop(own);
        let _ = ctl(&member.set, libc::EPOLL_CTL_DEL, stream.as_raw_fd(), 0, 0);
        stream
    }

    /// The next bytes of the connection between two requests: when it is
    /// the owner that gets to read them. Like `recv` and `recv_into`, never
    /// at the same time as another wait of the owner's on this socket (see
    /// `Parked::parked`).
    async fn recv_idle(&self) -> io::Result<Buf> {
        let link = &*self.own.link;
        loop {
            let ready = {
                let mut readable = pin!(self.stream.readable());
                poll_fn(|cx| {
                    self.own.listen(cx.waker());
                    loop {
                        if link.state.load(SeqCst) == RESCUED {
                            link.waiting.store(true, SeqCst);
                            if link.state.load(SeqCst) == RESCUED {
                                return Poll::Pending;
                            }
                            continue;
                        }
                        if link.handed.load(SeqCst) {
                            return Poll::Ready(Ok(()));
                        }
                        return readable.as_mut().poll(cx);
                    }
                })
                .await
            };
            link.waiting.store(false, Relaxed);
            ready?;
            if link
                .state
                .compare_exchange(IDLE, BUSY, SeqCst, SeqCst)
                .is_err()
            {
                // Another worker got there first: once it hands the
                // connection back.
                continue;
            }
            self.own.member.beat.fetch_add(1, Relaxed);
            if link.handed.load(SeqCst) {
                let mut back = lock(&link.back);
                link.handed.store(false, SeqCst);
                if back.dead {
                    return Ok(Buf(Vec::new()));
                }
                return Ok(Buf(std::mem::take(&mut back.prefix)));
            }
            match recv_now(&self.stream) {
                // Taken and answered by another worker since the socket
                // became readable.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => link.state.store(IDLE, SeqCst),
                received => return received,
            }
        }
    }
}

impl Transport for Shared {
    type Chunk = Buf;

    async fn recv(&self) -> io::Result<Buf> {
        if self.own.link.state.load(Relaxed) != BUSY {
            return self.recv_idle().await;
        }
        // The rest of a request: the connection is the owner's until it is
        // answered.
        loop {
            self.stream.readable().await?;
            match recv_now(&self.stream) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                received => return received,
            }
        }
    }

    const RECEIVES_INTO: Option<usize> = Some(0);

    async fn recv_into(&self, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
        loop {
            if let Err(e) = self.stream.readable().await {
                return (Err(e), buf);
            }
            match self.stream.recv_now(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                received => return (received, buf),
            }
        }
    }

    fn taken(&self) -> Option<u32> {
        Transport::taken(&self.stream)
    }

    fn acknowledged(&self) -> Option<u32> {
        self.stream.acknowledged()
    }

    fn write_all(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        self.stream.write_all(buf)
    }

    async fn write_all_with_body(&self, head: Vec<u8>, body: Body) -> (io::Result<()>, Vec<u8>) {
        <TcpStream as Transport>::write_all_with_body(&self.stream, head, body).await
    }

    async fn write_all_with_shared(
        &self,
        head: Vec<u8>,
        piece: Arc<[u8]>,
        end: &'static [u8],
    ) -> (io::Result<()>, Vec<u8>) {
        <TcpStream as Transport>::write_all_with_shared(&self.stream, head, piece, end).await
    }

    async fn write_all_with_file(
        &self,
        head: Vec<u8>,
        file: &giong::fs::File,
        offset: u64,
        len: u64,
    ) -> (io::Result<()>, Vec<u8>) {
        <TcpStream as Transport>::write_all_with_file(&self.stream, head, file, offset, len).await
    }

    async fn close_write(&self) {
        // The connection is the owner's to close from here: no other worker
        // takes a request that arrives now. While one answers on the
        // connection, the end of what is sent is its to tell, and the owner
        // closing only gives its descriptor up (`ORPHAN`).
        let claim = self
            .own
            .link
            .state
            .compare_exchange(IDLE, BUSY, SeqCst, SeqCst);
        if claim != Err(RESCUED) {
            let _ = self.stream.shutdown(Shutdown::Write);
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.own.link.peer
    }

    #[inline]
    fn awaits_request(&self) {
        // From `BUSY` only: a wait that starts again (see
        // `answered_elsewhere`) finds the connection idle already, or
        // another worker's for now, and that worker's it stays.
        let _ = self
            .own
            .link
            .state
            .compare_exchange(BUSY, IDLE, SeqCst, SeqCst);
    }

    fn served_elsewhere(&self) -> bool {
        // Written before the connection came back to its owner.
        self.own.link.answered.load(Relaxed) != 0
    }

    fn answered_elsewhere(&self) -> Option<Instant> {
        let link = &*self.own.link;
        // The state first: a visit writes its time before it gives the
        // connection back, so one that is over by now has written it.
        if link.state.load(SeqCst) == RESCUED {
            return Some(Instant::now());
        }
        let answered = link.answered.load(SeqCst);
        if self.own.answered.replace(answered) == answered {
            return None;
        }
        Some(epoch() + Duration::from_micros(answered))
    }
}

/// A connection of another worker, taken for the requests that wait on it:
/// the same socket through a descriptor of this worker's own.
pub(crate) struct Rescued {
    /// Taken only by `drop`.
    stream: Option<TcpStream>,
    link: Arc<Link>,
    mine: Rc<Mine>,
    /// Handed back already.
    back: Cell<bool>,
    /// Something was sent on this visit.
    answered: Cell<bool>,
}

impl Drop for Rescued {
    fn drop(&mut self) {
        if !self.back.get() {
            // Closed by this worker, or dropped with its task: its owner
            // closes it.
            self.release(&[], true);
        }
        self.mine.active.set(self.mine.active.get() - 1);
        // One of the socket's descriptors, not its last unless the owner
        // closed meanwhile.
        if let Some(stream) = self.stream.take() {
            stream.close_copy();
        }
    }
}

impl Rescued {
    fn stream(&self) -> &TcpStream {
        self.stream.as_ref().expect("taken only by `drop`")
    }

    /// The stream, to send an answer on.
    fn answering(&self) -> &TcpStream {
        self.answered.set(true);
        self.stream()
    }

    /// The connection goes back to its owner, which learns when it was
    /// last answered if this visit answered anything.
    fn release(&self, unread: &[u8], dead: bool) {
        if self.answered.get() {
            self.link.answered.store(stamp(), SeqCst);
        }
        self.link.release(unread, dead);
    }
}

impl Transport for Rescued {
    type Chunk = Buf;

    const RESCUED: bool = true;

    /// Only where a connection being closed discards input for a moment
    /// (`lingering_close`): requests are read with `recv_at_once`.
    async fn recv(&self) -> io::Result<Buf> {
        loop {
            self.stream().readable().await?;
            match recv_now(self.stream()) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                received => return received,
            }
        }
    }

    fn recv_at_once(&self) -> io::Result<Buf> {
        recv_now(self.stream())
    }

    fn hand_back(&self, unread: &[u8]) {
        if !self.back.replace(true) {
            self.release(unread, false);
        }
    }

    fn taken(&self) -> Option<u32> {
        Transport::taken(self.stream())
    }

    fn acknowledged(&self) -> Option<u32> {
        self.stream().acknowledged()
    }

    fn write_all(&self, buf: Vec<u8>) -> impl Future<Output = (io::Result<()>, Vec<u8>)> {
        self.answering().write_all(buf)
    }

    async fn write_all_with_body(&self, head: Vec<u8>, body: Body) -> (io::Result<()>, Vec<u8>) {
        <TcpStream as Transport>::write_all_with_body(self.answering(), head, body).await
    }

    async fn write_all_with_shared(
        &self,
        head: Vec<u8>,
        piece: Arc<[u8]>,
        end: &'static [u8],
    ) -> (io::Result<()>, Vec<u8>) {
        <TcpStream as Transport>::write_all_with_shared(self.answering(), head, piece, end).await
    }

    async fn write_all_with_file(
        &self,
        head: Vec<u8>,
        file: &giong::fs::File,
        offset: u64,
        len: u64,
    ) -> (io::Result<()>, Vec<u8>) {
        <TcpStream as Transport>::write_all_with_file(self.answering(), head, file, offset, len)
            .await
    }

    async fn close_write(&self) {
        let _ = self.stream().shutdown(Shutdown::Write);
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.link.peer
    }
}

impl Mine {
    /// Takes the connections of `victim` that have something to read and
    /// that nobody is reading, each to be served as a task of this worker.
    /// `false` when this worker has as many as it takes.
    fn sweep(self: &Rc<Self>, victim: &Member) -> bool {
        loop {
            let room = MAX_ACTIVE.saturating_sub(self.active.get()).min(64);
            if room == 0 {
                return false;
            }
            let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
            // SAFETY: room for `room` events, at most 64.
            let n = unsafe {
                libc::epoll_wait(victim.set.as_raw_fd(), events.as_mut_ptr(), room as i32, 0)
            };
            if n <= 0 {
                return true;
            }
            for event in &events[..n as usize] {
                let token = event.u64;
                let Some(link) = victim.get(token) else {
                    continue;
                };
                if link.state.load(Relaxed) != IDLE || link.handed.load(Relaxed) {
                    continue;
                }
                // The descriptor first: the owner closes its own only after
                // it has left `IDLE` for good (the order of `Shared`'s
                // fields), so a claim that succeeds holds the connection's
                // socket, and one that fails closes whatever this was.
                let Ok(fd) = dup(link.fd) else {
                    continue;
                };
                if link
                    .state
                    .compare_exchange(IDLE, RESCUED, SeqCst, SeqCst)
                    .is_err()
                {
                    continue;
                }
                if link.handed.load(SeqCst) {
                    // Handed back with bytes for its owner since the look
                    // above.
                    link.release(&[], false);
                    continue;
                }
                self.active.set(self.active.get() + 1);
                (self.run)(Rescued {
                    stream: Some(TcpStream::from_std(std::net::TcpStream::from(fd))),
                    link,
                    mine: self.clone(),
                    back: Cell::new(false),
                    answered: Cell::new(false),
                });
            }
            if (n as usize) < room {
                return true;
            }
        }
    }
}

/// The watcher's clock: a timer of the kernel's that ticks by itself, which
/// the worker waits on like any descriptor. Not the runtime's timers: with
/// one of those due every tick, every sleep of the worker would be a sleep
/// with a deadline, which costs more than the looks themselves where setting
/// a timer is dear (in a virtual machine: measured in `bench/results/rescue`),
/// and they are no finer than a millisecond. They are what is left when the
/// kernel gives no timer.
enum Ticker {
    Wheel,
    Kernel {
        timer: PipeReader,
        /// The period the timer is set to; zero for stopped.
        every: Cell<Duration>,
        /// Where a tick's count of expirations is read to.
        count: Cell<Vec<u8>>,
    },
}

impl Ticker {
    fn new() -> Self {
        // SAFETY: no pointers.
        let fd = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return Ticker::Wheel;
        }
        // SAFETY: a descriptor just created, owned by nothing else.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ticker::Kernel {
            timer: PipeReader::from_owned_fd(fd),
            every: Cell::new(Duration::ZERO),
            count: Cell::new(Vec::new()),
        }
    }

    /// Ticks every `every` from now on; `ZERO` stops the clock.
    fn set(&self, every: Duration) {
        let Ticker::Kernel {
            timer, every: set, ..
        } = self
        else {
            return;
        };
        if set.replace(every) == every {
            return;
        }
        let time = libc::timespec {
            tv_sec: every.as_secs() as _,
            tv_nsec: every.subsec_nanos() as _,
        };
        let spec = libc::itimerspec {
            it_interval: time,
            it_value: time,
        };
        // SAFETY: a valid timer specification, and no old one asked for.
        unsafe { libc::timerfd_settime(timer.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
    }

    /// Waits for the next tick of a clock that ticks every `every`.
    async fn tick(&self, every: Duration) {
        let coarse = every.max(Duration::from_millis(1));
        let Ticker::Kernel { timer, count, .. } = self else {
            return sleep(coarse).await;
        };
        self.set(every);
        // Reading the timer is what waits for its tick: the count of
        // expirations since the last read, which nobody needs.
        let mut buf = count.take();
        buf.clear();
        buf.reserve_exact(8);
        let (read, buf) = timer.read(buf).await;
        count.set(buf);
        if !matches!(read, Ok(8)) {
            // Never a loop that spins.
            sleep(coarse).await;
        }
    }
}

/// A worker the watcher looks at.
struct Victim {
    member: Arc<Member>,
    /// Its task polls at the last look.
    polls: u64,
    /// Its `beat` at the last look.
    beat: u64,
    /// An episode of this worker is serving its connections.
    serving: Rc<Cell<bool>>,
}

/// Looks at the other workers of the group every tick while requests
/// arrive, and starts serving the waiting connections of one that is held
/// up. With nothing arriving it sleeps without a timer, on `quiet`: the
/// other workers' sets.
async fn watch(mine: Rc<Mine>, mut quiet: OwnedFd) {
    let ticker = Ticker::new();
    let mut victims: Vec<Victim> = Vec::new();
    let mut version = u64::MAX;
    let mut parks = mine.member.pulse().parks;
    let mut lazy = 1;
    loop {
        ticker.set(Duration::ZERO);
        let before = Instant::now();
        // In the driver's care only for this wait: while the watcher looks
        // every tick, what arrives elsewhere is not to wake this worker.
        let waiting = Watched::new(quiet);
        if waiting.readable().await.is_err() {
            return;
        }
        let Some(fd) = waiting.into_fd() else {
            return;
        };
        quiet = fd;
        if before.elapsed() >= mine.tick {
            lazy = 1;
        }
        let mut calm = 0;
        while calm < QUIET_AFTER {
            ticker.tick(mine.tick * lazy).await;
            calm += 1;
            let now = mine.group.version.load(SeqCst);
            if now != version {
                version = now;
                let members = lock(&mine.group.members).clone();
                victims.retain(|v| members.iter().any(|m| Arc::ptr_eq(m, &v.member)));
                for member in members {
                    let known = victims.iter().any(|v| Arc::ptr_eq(&v.member, &member));
                    if !known && mine.member.mate(&member) {
                        victims.push(Victim {
                            polls: member.pulse().polls,
                            beat: member.beat.load(Relaxed),
                            member,
                            serving: Rc::new(Cell::new(false)),
                        });
                    }
                }
            }
            // Only a worker that ran out of work since its last look takes
            // on another's: a busy one would only move the queue around.
            let now = mine.member.pulse().parks;
            let idle = now != parks;
            parks = now;
            for victim in &mut victims {
                let pulse = victim.member.pulse();
                let moved = pulse.polls != victim.polls;
                victim.polls = pulse.polls;
                // Not its polls, which every watcher's look adds to: the
                // watchers would keep each other looking.
                let beat = victim.member.beat.load(Relaxed);
                if beat != victim.beat {
                    victim.beat = beat;
                    calm = 0;
                    lazy = 1;
                }
                let held = pulse.polling.is_some() && (mine.policy == Policy::Now || !moved);
                if held && idle && !victim.serving.replace(true) {
                    drop(giong::spawn(episode(
                        mine.clone(),
                        victim.member.clone(),
                        victim.serving.clone(),
                        pulse.polls,
                    )));
                }
            }
        }
        lazy = (lazy * 2).min(LAZIEST);
    }
}

/// Serves the waiting connections of `victim`, as their requests come,
/// until it leaves the task poll it was in at `polls`.
async fn episode(mine: Rc<Mine>, victim: Arc<Member>, serving: Rc<Cell<bool>>, polls: u64) {
    struct Over(Rc<Cell<bool>>);
    impl Drop for Over {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }
    let _over = Over(serving);
    // A descriptor of this task's own for the worker's set, to wait on.
    let Ok(set) = dup(victim.set.as_raw_fd()) else {
        return;
    };
    let set = Watched::new(set);
    loop {
        // Out of that poll (a task that ends its poll waiting leaves the
        // count as it was, and the worker between batches or asleep), or
        // in a later one.
        let pulse = victim.pulse();
        if pulse.polls != polls || pulse.polling.is_none() || mine.left.get() {
            return;
        }
        let room = mine.sweep(&victim);
        if room {
            let _ = timeout(mine.tick, set.readable()).await;
        } else {
            sleep(mine.tick).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSEEN: u8 = 0;
    const OPEN: u8 = 1;
    const CLOSED: u8 = 2;

    /// A waker that notes, when its last copy is dropped, whether a
    /// descriptor is open.
    struct Probe {
        fd: RawFd,
        seen: Arc<AtomicU8>,
    }

    impl std::task::Wake for Probe {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            // SAFETY: no pointers; a descriptor that is not open is an error.
            let open = unsafe { libc::fcntl(self.fd, libc::F_GETFD) } != -1;
            self.seen.store(if open { OPEN } else { CLOSED }, SeqCst);
        }
    }

    /// `Own` drops the owner's waker after it has written the connection's
    /// last state, so the waker's end is a look at the descriptor from
    /// inside that moment.
    fn dropped(kind: giong::DriverKind, rescued: bool) {
        let ran = giong::Builder::new()
            .driver(kind)
            .workers(1)
            .block_on(async move {
                let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let _client = std::net::TcpStream::connect(addr).unwrap();
                let stream = listener.accept().await.unwrap();
                let joined = join(addr, Duration::from_millis(1), Box::new(|_| {}));
                if !giong::net::readable_when_shared() {
                    // Nothing is shared where the kernel can lose a wait
                    // on what is ("Where it stays off").
                    assert!(joined.is_none(), "{kind:?}: the worker joined");
                    return;
                }
                let joined = joined.expect("an epoll set for the worker");
                let Ok(shared) = joined.share(stream) else {
                    panic!("{kind:?}: the connection is not shared");
                };
                let seen = Arc::new(AtomicU8::new(UNSEEN));
                let waker = Waker::from(Arc::new(Probe {
                    fd: shared.stream.as_raw_fd(),
                    seen: seen.clone(),
                }));
                shared.own.listen(&waker);
                drop(waker);
                let link = shared.own.link.clone();
                shared.awaits_request();
                if rescued {
                    // As another worker would have taken it.
                    link.state
                        .compare_exchange(IDLE, RESCUED, SeqCst, SeqCst)
                        .unwrap();
                }
                assert_eq!(seen.load(SeqCst), UNSEEN);
                drop(shared);
                let left = if rescued { ORPHAN } else { GONE };
                assert_eq!(link.state.load(SeqCst), left, "{kind:?}");
                assert_eq!(
                    seen.load(SeqCst),
                    OPEN,
                    "{kind:?}: the descriptor was closed while the connection could still be taken"
                );
            });
        if let Err(e) = ran {
            // No io_uring here: the epoll half is the one that closes at once.
            assert_eq!(kind, giong::DriverKind::IoUring, "{e}");
        }
    }

    /// `write_timeout` goes by the kernel's count for a connection that others
    /// can take requests from, and for one that was taken: without it every
    /// poll of a write would pass for progress.
    #[test]
    fn what_the_client_acknowledged_is_known_of_a_shared_connection() {
        giong::block_on(async {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut client = std::net::TcpStream::connect(addr).unwrap();
            let stream = listener.accept().await.unwrap();
            stream.write_all(b"x".to_vec()).await.0.unwrap();
            std::io::Read::read_exact(&mut client, &mut [0]).unwrap();
            let count = stream.acknowledged();
            // gVisor has no such count.
            let gvisor = std::env::var_os("GIONG_TEST_GVISOR").is_some();
            assert_eq!(count.is_some(), !gvisor);
            let Some(joined) = join(addr, Duration::from_millis(1), Box::new(|_| {})) else {
                assert!(!giong::net::readable_when_shared());
                return;
            };
            let Ok(shared) = joined.share(stream) else {
                panic!("the connection is not shared");
            };
            assert_eq!(shared.acknowledged(), count);
            // As `Mine::sweep` takes it.
            let link = shared.own.link.clone();
            shared.awaits_request();
            link.state
                .compare_exchange(IDLE, RESCUED, SeqCst, SeqCst)
                .unwrap();
            let mine = joined.mine.clone();
            mine.active.set(mine.active.get() + 1);
            let copy = dup(shared.stream.as_raw_fd()).unwrap();
            let rescued = Rescued {
                stream: Some(TcpStream::from_std(copy.into())),
                link,
                mine,
                back: Cell::new(false),
                answered: Cell::new(false),
            };
            assert_eq!(rescued.acknowledged(), count);
        });
    }

    #[test]
    fn a_connection_is_given_up_before_its_descriptor_closes() {
        for kind in [giong::DriverKind::Epoll, giong::DriverKind::IoUring] {
            dropped(kind, false);
        }
    }

    #[test]
    fn a_connection_another_worker_has_is_given_up_before_its_descriptor_closes() {
        for kind in [giong::DriverKind::Epoll, giong::DriverKind::IoUring] {
            dropped(kind, true);
        }
    }
}
