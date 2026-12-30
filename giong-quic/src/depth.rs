//! How much the sockets of an address hold while the interface behind them is
//! slower than their connections.
//!
//! The kernel's buffer of 200 kB is 35 ms at 50 Mbit/s, on each round trip of
//! every connection, and a queue that no short answer gets past; with one
//! socket a worker it is that many times as much. What the interface takes in
//! a few milliseconds keeps it as busy, as long as a socket is never empty
//! when its driver comes. That is asked of the kernel, and a socket found
//! empty has all of them hold twice as much.
//!
//! In a queue shared with others, though, who has less in it gets less of the
//! interface. So the workers' sockets hold the same, each a part of what is
//! enough for all, but four times that while they have a short answer to send.
//! And if less goes out than did, by a fifth or more, they hold four times as
//! much for one look at the rate. If more goes out with that, twice in a row,
//! they get the kernel's buffers back for a while; if not, the interface has
//! become slower.

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use giong::net::UdpSocket;

use crate::common::MADE_AT_ONCE;

/// What the interface takes in this time is what the sockets hold together.
/// The kernel says there is room once less than half of a buffer is taken, and
/// a batch is less than a quarter of it, so that two are left then: that is
/// the time the driver has to come.
const HOLD: Duration = Duration::from_millis(4);
/// It is never longer than this: long before, unless it is a very slow one, the
/// sockets have the kernel's buffers, or [`MORE`] than those.
const HOLD_MOST: Duration = Duration::from_millis(1_024);
/// The kernel's buffer may be less than a fast interface takes while a busy
/// worker makes one pass. If sockets are found empty with that, they get up to
/// so many times as much, as long as that is out in this time.
const MORE: usize = 2;
const HOLD_MORE: Duration = Duration::from_millis(16);
/// The least a socket is left: a few datagrams go out while the next are made.
const LEAST: usize = 8 << 10;
/// A socket with a short answer to send holds this many times as much as one
/// with downloads only, and so gets that much more of the interface: what
/// [`Line`](crate::common::Line) does for the connections of one socket.
const SHORT: usize = 4;
/// What the kernel counts for a datagram beside its bytes, or a little more.
const BESIDE: usize = 1_280;
/// The same for a batch of them, which is one packet to it.
const HEAD: usize = 832;
/// What the kernel counts for a batch beyond the bytes it ends after: the rest
/// of its last datagram, and what it takes beside its bytes.
const OVER: usize = 2_450;
/// With the least to hold, a batch has two datagrams.
const OVER_LEAST: usize = 1_500;
/// How long the rate is measured for, at least.
const LOOK: Duration = Duration::from_millis(100);
/// Without a socket found empty for this long, they hold half of that again.
/// Twice as long each time that was too little, and at most `CALM_MOST`.
const CALM: Duration = Duration::from_secs(1);
const CALM_MOST: Duration = Duration::from_secs(64);
/// A socket that is found empty now and then is no reason to hold more, since
/// all the others' datagrams wait longer for that. It is if all of them were
/// empty at once, and the interface had nothing to send, for more than this
/// part of the time; or if one is so often that its worker gets less of the
/// interface than the others. That is not worth more than the kernel's
/// buffers, though. So much time may be lost at once if none was for long.
const IDLE: u32 = 50;
const BEHIND: u32 = 4;
const NO_MATTER: Duration = Duration::from_millis(16);
/// One that is out so many times as soon as it should be has too little: the
/// interface has become faster.
const FASTER: u32 = 4;
/// How long the kernel's buffers stay once more has gone out with [`TIMES`] as
/// much. Twice as long if that is found again soon after, and at most
/// `OWN_MOST`.
const OWN: Duration = Duration::from_secs(8);
const OWN_MOST: Duration = Duration::from_secs(128);
/// If less goes out than did, they hold so many times as much for a look, to
/// see whether more does then: next to a program that keeps much in the queue
/// of the interface, up to so many times as much. If the interface has become
/// slower, the kernel's buffers would be a long queue for nothing.
const TIMES: usize = 4;
/// Less goes out, and more again with so much: that may have been a pause of
/// whoever sends or receives. It has to be so twice, with fewer looks than this
/// between that find nothing wrong with the rate.
const DOUBT: u32 = 4;
/// Something is found again soon after if that is within so many times as long
/// as what was done about it lasted: `calm` or `own`.
const SOON: u32 = 8;
/// A batch that waits this long may wait for more than the interface:
/// datagrams for a machine in the server's own network that no longer answers
/// stay in the socket until the kernel gives it up, after 3 s, and half of a
/// small buffer is soon full of them. There may be more to come, so there is
/// room for them for `HELD`: all the sockets have the kernel's buffers, since
/// who has more in the interface's queue gets more of it. Time counts only as
/// far as the worker was there to look, every `OFTEN`: the machine may have
/// stood still.
///
/// The socket is full of such datagrams if next to nothing leaves it, less than
/// a `SHARE`th of its part, while `TURNS` times what was in all the sockets
/// leaves the others. If the interface sends what came first, once is enough,
/// and once more as they tell it late; but it may let the connections take
/// turns, and then one batch of each may go before the next of the same.
const LONG: Duration = Duration::from_millis(100);
const TURNS: i64 = 8;
const SHARE: i64 = 64;
/// All of them may be. Then nothing leaves any for longer than all that may be
/// in the interface's queue takes. But that is by the rate it had, and a batch
/// goes out as a whole: one of 64 kB, as those sockets make that have their own
/// buffers, takes 0.1 s at 5 Mbit/s. It is `LARGE` while there may be such ones.
const LARGE: Duration = Duration::from_millis(400);
/// Or, as some are given up now and then and more come, less than was in them
/// leaves them for this long.
const STILL: Duration = Duration::from_secs(1);
const OFTEN: Duration = Duration::from_millis(25);
const HELD: Duration = Duration::from_secs(30);
/// A socket nothing has waited for this long has the kernel's buffer.
const QUIET: Duration = Duration::from_secs(1);
/// What went in is remembered for up to so many times the socket's own buffer,
/// and at least half of that: there is never more in it than `MORE` times its
/// own and one batch.
const KNOWN: i64 = 8;

/// What the sockets bound to one address share.
pub(crate) struct Pool {
    /// What each is to hold, `usize::MAX` for what its own buffer does; one
    /// with a short answer to send, [`SHORT`] times that.
    size: AtomicUsize,
    /// It gets no more than its own buffer by that, or than this, if that is
    /// more, the same [`SHORT`] times; and at most `MORE` times its own.
    limit: AtomicUsize,
    /// All the sockets, those whose connections wait in line, and these with
    /// [`SHORT`] for each that has a short answer.
    all: AtomicUsize,
    socks: AtomicUsize,
    parts: AtomicUsize,
    /// Bytes that went into the sockets while connections waited in line for
    /// any, without those that are still in one of these.
    gone: AtomicI64,
    /// Bytes that sockets with connections in line have said went out of them,
    /// and those that are in these as far as they have said.
    out: AtomicI64,
    holds: AtomicI64,
    /// Bytes that went into sockets no connection waited in line for, and
    /// those left in one when the last there stopped to: nobody says when they
    /// are out.
    others: AtomicI64,
    /// [`Pool::out`] once all is out that was in the sockets when one last got
    /// less than its own buffer: until then there may be large batches.
    large: AtomicI64,
    state: Mutex<State>,
}

struct State {
    /// Since when no connection waits in line.
    rests: Option<Instant>,
    /// When this look at the rate began, what was gone by then, what the
    /// sockets held at most, those in line and the others.
    since: Option<(Instant, i64, usize, usize)>,
    /// [`Pool::others`] at a time from which nothing is in the interface's
    /// queue any more, and at a later one, with [`Pool::out`] then. If that is
    /// first in, first out, all that was in the queue at the second time is out
    /// when those in line have got out what they held then: twice that is
    /// waited for. If it takes turns by connection, some may be left.
    others: (i64, i64),
    marked: i64,
    /// Bytes a second the interface takes, by the last look that changed it; 0
    /// before the first look.
    best: u64,
    hold: Duration,
    /// When that changed, but for a new rate, whether it became less, and how
    /// long it stays if no socket is found empty.
    changed: Option<Instant>,
    lowered: bool,
    calm: Duration,
    /// Whether the interface had nothing to send since they held as little as
    /// can be.
    dry: bool,
    /// When the last sockets that were found empty all were, how many that is,
    /// and which time this is; and how much more of that is no matter, as of
    /// when.
    empty: Option<(Instant, Instant, usize)>,
    times: u64,
    idle: Credit,
    earned: Option<Instant>,
    phase: Phase,
    /// How many more looks have to find nothing wrong until one that finds
    /// larger buffers better is the first again.
    doubt: u32,
    /// How long the kernel's buffers stayed the last time they were better,
    /// and until when.
    own: Duration,
    owned: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// A look with more in the sockets than is enough: the first of all with
    /// the kernel's buffers, and later ones, when less goes out than did, with
    /// [`TIMES`] what they held. `less` is what did then.
    Compare { less: Option<u64> },
    /// The kernel's buffers, until then: more goes out with them, or a socket
    /// was stuck.
    Own(Instant),
    /// As little as is enough.
    Little,
}

impl Default for Pool {
    fn default() -> Pool {
        Pool {
            size: AtomicUsize::new(usize::MAX),
            limit: AtomicUsize::new(0),
            all: AtomicUsize::new(0),
            socks: AtomicUsize::new(0),
            parts: AtomicUsize::new(0),
            gone: AtomicI64::new(0),
            out: AtomicI64::new(0),
            holds: AtomicI64::new(0),
            others: AtomicI64::new(0),
            large: AtomicI64::new(0),
            state: Mutex::new(State {
                rests: None,
                since: None,
                others: (0, 0),
                marked: 0,
                best: 0,
                hold: HOLD,
                changed: None,
                lowered: false,
                calm: CALM,
                dry: false,
                empty: None,
                times: 0,
                idle: Credit::default(),
                earned: None,
                phase: Phase::Compare { less: None },
                doubt: 0,
                own: OWN,
                owned: None,
            }),
        }
    }
}

/// Time that may be lost before it matters.
#[derive(Clone, Copy, Debug, Default)]
struct Credit(Duration);

impl Credit {
    /// One in `part` of that time, in which nothing was lost.
    fn earns(&mut self, long: Duration, part: u32) {
        self.0 = (self.0 + long / part).min(NO_MATTER);
    }

    /// Returns whether so much is too much.
    fn is_short(&mut self, long: Duration) -> bool {
        let left = self.0.checked_sub(long);
        self.0 = left.unwrap_or_default();
        left.is_none()
    }
}

/// What a socket that was found empty says.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ran {
    /// The interface has nothing to send too often.
    Idle,
    /// This socket gets less of it than the others.
    Behind,
}

/// One socket's part.
pub(crate) struct Depth {
    pool: Arc<Pool>,
    /// The buffer the socket came with, as the kernel counts it, 0 where it
    /// is left alone; and what it has now.
    most: usize,
    size: usize,
    /// Whether that is what the pool says, and not the socket's own.
    by_pool: bool,
    /// What the socket still held when this was last looked at, while
    /// connections wait in line, and what it counts for in the pool.
    queued: Option<i64>,
    parts: usize,
    /// When that was, and how many parts its size was made for.
    at: Option<Instant>,
    sized: usize,
    /// Since when a batch waits for room.
    waits: Option<Instant>,
    /// Who got something out while batches did, since this one is in line.
    moves: Option<Moves>,
    /// Bytes that left the socket.
    left: i64,
    /// There was room again for a batch that waited since then, and nothing
    /// was left in the socket. That says nothing the first time after its
    /// buffer became smaller: what it held then went in by larger batches,
    /// and the last goes out as a whole.
    empty: Option<(Instant, Instant)>,
    fresh: bool,
    /// The last of [`State::times`] this one was empty at, whether it is so too
    /// often, and how much more is no matter.
    times: u64,
    is_behind: bool,
    behind: Credit,
    /// Bytes the pool counts as gone though the socket may still hold them,
    /// and those that went in since this was last looked at.
    told: i64,
    put: i64,
    /// Bytes that are still in the socket, and what the kernel counts for
    /// them: when it was last asked, and what went in since.
    holds: i64,
    counts: i64,
}

/// Since when, who was in the queue then, how much had left the socket by then,
/// and how often that was looked at.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Since {
    at: Instant,
    line: Line,
    left: i64,
    looks: u32,
}

impl Since {
    fn new(at: Instant, line: Line, left: i64) -> Since {
        let looks = 0;
        Since {
            at,
            line,
            left,
            looks,
        }
    }

    /// How long ago that was, as far as the worker was there to see it.
    fn long(&mut self, now: Instant) -> Duration {
        self.looks += 1;
        let long = now.saturating_duration_since(self.at);
        long.min(OFTEN * (self.looks - 1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Moves {
    /// Since less than a [`SHARE`]th of its part has left the socket.
    own: Since,
    /// Since less has left all of them than was in them then.
    all: Since,
    /// Since nothing has left any of them.
    any: Since,
}

impl Moves {
    fn new(since: Since) -> Moves {
        let (own, all, any) = (since, since, since);
        Moves { own, all, any }
    }
}

/// Who is in the interface's queue.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Line {
    /// Sockets whose connections wait in line, what they count for, and the
    /// other ones.
    socks: usize,
    parts: usize,
    quiet: usize,
    /// [`Pool::out`], [`Pool::holds`] and [`Pool::others`].
    out: i64,
    holds: i64,
    others: i64,
}

impl Depth {
    pub(crate) fn new(sock: &UdpSocket, pool: Option<Arc<Pool>>) -> Depth {
        // Where the kernel does not say what is still in the socket, its
        // buffer means something else, too, or nothing.
        let known = sock.send_queued().is_ok();
        let most = sock.send_buffer_size().ok().filter(|_| known);
        let most = most.filter(|&most| can_ask_for(most));
        Depth::of(most.unwrap_or(0), pool.unwrap_or_default())
    }

    pub(crate) fn of(most: usize, pool: Arc<Pool>) -> Depth {
        pool.all.fetch_add(1, Ordering::Relaxed);
        Depth {
            pool,
            most,
            size: most,
            by_pool: false,
            queued: None,
            parts: 0,
            at: None,
            sized: 0,
            waits: None,
            moves: None,
            left: 0,
            empty: None,
            fresh: false,
            times: 0,
            is_behind: false,
            behind: Credit::default(),
            told: 0,
            put: 0,
            holds: 0,
            counts: 0,
        }
    }

    /// Another endpoint gets the socket, or nobody. It has the buffer then that
    /// it had at first, which is what the next one takes for its own, and
    /// this one no longer counts among the sockets of the address.
    pub(crate) fn leave(&mut self, sock: &UdpSocket) {
        let last = std::mem::replace(self, Depth::of(0, Arc::default()));
        if last.size != last.most {
            resize(sock, last.most);
        }
    }

    /// Bytes after which a turn of the driver, and a batch, ends.
    pub(crate) fn at_once(&self) -> usize {
        if self.size < self.most {
            let batch = (self.size / 4).saturating_sub(OVER);
            batch.clamp(OVER_LEAST, MADE_AT_ONCE)
        } else {
            MADE_AT_ONCE
        }
    }

    /// How many datagrams of `mtu` bytes a batch has, of `most`, in a turn
    /// that has `made` some already.
    pub(crate) fn batch(&self, made: usize, mtu: usize, most: usize) -> usize {
        if self.size < self.most {
            let left = self.at_once().saturating_sub(made);
            left.div_ceil(mtu).clamp(1, most)
        } else {
            most
        }
    }

    /// The socket did not take a batch at once. That is for want of room if
    /// it holds much: the task may also have made all the system calls it may
    /// in a turn. Asked for again only in the task's next turns, there may be
    /// room, and long since.
    pub(crate) fn refused(&mut self, sock: &UdpSocket, now: Instant) {
        if self.by_pool && self.waits.is_none() && 2 * queued(sock) > self.size {
            self.waits = Some(now);
        }
    }

    /// A batch waits for room in the socket. Returns after how long to say
    /// so again if it still does.
    pub(crate) fn waits(&mut self, sock: &UdpSocket, now: Instant) -> Option<Duration> {
        if self.most == 0 {
            return None;
        }
        let (queued, size) = (queued(sock), self.size);
        let since = *self.waits.get_or_insert(now);
        if self.by_pool && !self.is_stuck(now, queued) && size < self.most {
            return Some(OFTEN);
        }
        // What stays in it may be more than half of the buffer. There is room
        // then, but the kernel says so, and io_uring sends, only when half is
        // free: now or as it becomes larger. On epoll each look tries again.
        let long = now.saturating_duration_since(since) >= OFTEN;
        let is_told = long && queued < self.size;
        if is_told {
            resize(sock, MORE * self.size);
        }
        if is_told || self.size != size {
            resize(sock, self.size);
        }
        Some(OFTEN)
    }

    /// Whether the socket is to have its own buffer from now on, though a
    /// batch waits for room.
    fn is_stuck(&mut self, now: Instant, queued: usize) -> bool {
        if !self.wants().1 {
            // All of them are: another was stuck, or more goes out with these.
            self.gets_its_own();
            return true;
        }
        // The others hear of it now, and not only at the next turn.
        let held = self.still(queued as i64);
        if let Some(before) = self.queued {
            self.queued = Some(held);
            self.says(before, held);
        }
        let (line, left) = (self.pool.line(), self.left);
        let new = Since::new(now, line, left);
        let Moves { own, all, any } = self.moves.get_or_insert(Moves::new(new));
        let out = |since: &Since| line.out - since.line.out;
        let parts = SHARE * line.parts as i64;
        if (left - own.left) * parts >= out(own) * self.sized as i64 {
            *own = new;
        }
        if out(all) >= all.line.holds {
            *all = new;
        }
        if out(any) + left - any.left > 0 {
            *any = new;
        }
        // The kernel's buffer is to be more room than it has.
        if self.size >= self.most {
            return false;
        }
        let mut state = self.pool.state();
        let quiet = |since: &Since| state.quiet(since.line, self.most) as i64;
        // For longer than the least, and than twice what is in them takes, as
        // they tell late what is out.
        let long = |since: &mut Since, least| {
            let holds = 2 * since.line.holds + quiet(since);
            let long = since.long(now);
            long >= least && long.as_secs_f64() >= holds as f64 / state.known() as f64
        };
        let passed = out(own) >= TURNS * own.line.holds + quiet(own);
        let is_long = own.long(now) >= LONG && passed;
        let large = line.out < self.pool.large.load(Ordering::Relaxed) || quiet(any) > 0;
        let least = if large { LARGE } else { LONG };
        // Each of them counts how often it is looked at.
        let is_long = long(any, least) || is_long;
        let is_long = long(all, STILL) || is_long;
        if !is_long {
            return false;
        }
        // All of them: who has more in the interface's queue gets more of it.
        state.phase = Phase::Own(now + HELD);
        self.pool.size.store(usize::MAX, Ordering::Relaxed);
        drop(state);
        self.gets_its_own();
        true
    }

    fn gets_its_own(&mut self) {
        (self.size, self.by_pool, self.fresh) = (self.most, false, false);
        self.moves = None;
    }

    /// The socket took a batch of `bytes` in so many `datagrams`.
    pub(crate) fn took(&mut self, sock: &UdpSocket, bytes: usize, datagrams: usize) {
        self.tell(bytes);
        if let Some(waits) = self.waits.take().filter(|_| self.by_pool) {
            let queued = queued(sock);
            self.found(queued, bytes + datagrams * BESIDE, waits, Instant::now());
        }
    }

    /// How much may go into the socket past the batch that waits for room in
    /// it, when so much has `gone`: half as much as it holds, or that batch
    /// would wait for as long as others have something to send, and until it
    /// holds half more than it should. Nothing where it is left alone.
    pub(crate) fn room_past(&self, sock: &UdpSocket, gone: usize) -> usize {
        if self.most == 0 {
            return 0;
        }
        let half = self.size / 2;
        let left = (self.size + half).saturating_sub(queued(sock));
        left.min(half.saturating_sub(gone))
    }

    /// The kernel takes more from now on if the socket is full. Who waits for
    /// room hears nothing of that, as less than half is free. Returns whether
    /// it is, and [`Depth::is_full_again`] has to be said.
    pub(crate) fn opens(&self, sock: &UdpSocket) -> bool {
        let full = queued(sock) >= self.size;
        if full {
            resize(sock, 2 * self.size);
        }
        full
    }

    pub(crate) fn is_full_again(&self, sock: &UdpSocket) {
        resize(sock, self.size);
    }

    /// The socket took `bytes` in a batch.
    pub(crate) fn tell(&mut self, bytes: usize) {
        self.holds += bytes as i64;
        self.counts += (bytes + HEAD) as i64;
        self.put += bytes as i64;
        if self.counts > KNOWN * self.most as i64 {
            (self.holds, self.counts) = (self.holds / 2, self.counts / 2);
        }
        let whose = match self.queued {
            Some(_) => &self.pool.holds,
            None => &self.pool.others,
        };
        whose.fetch_add(bytes as i64, Ordering::Relaxed);
        if self.pool.socks.load(Ordering::Relaxed) > 0 {
            self.pool.gone.fetch_add(bytes as i64, Ordering::Relaxed);
            self.told += bytes as i64;
        } else {
            self.told = 0;
        }
    }

    /// There was room again, and the socket holds `queued` with the batch
    /// that waited for it `since` then, `until` now, which counts for `batch`
    /// at most.
    fn found(&mut self, queued: usize, batch: usize, since: Instant, until: Instant) {
        let long = until.saturating_duration_since(since);
        if queued > batch {
            self.behind.earns(long, BEHIND);
        } else if !std::mem::take(&mut self.fresh) {
            self.empty = Some((since, until));
            self.is_behind |= self.behind.is_short(long);
        }
    }

    /// Nobody waits in line any more.
    pub(crate) fn rest(&mut self, now: Instant) {
        self.moves = None;
        if let Some(queued) = self.queued.take() {
            let holds = queued + std::mem::take(&mut self.put);
            self.pool.holds.fetch_sub(holds, Ordering::Relaxed);
            self.at = Some(now);
            let mut state = self.pool.state();
            // It goes out by itself.
            self.pool.gone.fetch_add(queued, Ordering::Relaxed);
            self.pool.others.fetch_add(queued, Ordering::Relaxed);
            self.told = queued;
            let parts = std::mem::take(&mut self.parts);
            self.pool.parts.fetch_sub(parts, Ordering::Relaxed);
            if self.pool.socks.fetch_sub(1, Ordering::Relaxed) == 1 {
                state.rests(now, queued);
            }
        }
    }

    /// A turn of the driver begins, for connections that wait in line, one
    /// of them with a `short` answer or none.
    pub(crate) fn turn(&mut self, sock: &UdpSocket, now: Instant, short: bool) {
        if self.most == 0 {
            return;
        }
        if let Some(size) = self.next(now, queued(sock), short) {
            resize(sock, size);
        }
    }

    /// The socket is full, and a short answer waits, too: it is to have now
    /// what it would get in the next turn, which comes sooner by that.
    pub(crate) fn hurry(&mut self, sock: &UdpSocket) {
        if self.by_pool && self.hurries() {
            resize(sock, self.size);
        }
    }

    fn hurries(&mut self) -> bool {
        self.sized = SHORT;
        let before = self.size;
        self.size = before.max(self.wants().0);
        self.size > before
    }

    /// A turn begins, and nothing waits for the socket.
    pub(crate) fn quiet(&mut self, sock: &UdpSocket, now: Instant) {
        if self.by_pool && self.over(now) {
            resize(sock, self.most);
        }
    }

    fn over(&mut self, now: Instant) -> bool {
        let long = |at| now.saturating_duration_since(at) >= QUIET;
        let over = self.queued.is_none() && self.at.is_some_and(long);
        if over {
            self.gets_its_own();
        }
        over
    }

    /// What its buffer is to be by what the pool says now, and whether that is
    /// not just its own.
    fn wants(&self) -> (usize, bool) {
        let size = self.pool.size.load(Ordering::Relaxed);
        if size == usize::MAX {
            return (self.most, false);
        }
        let limit = self.pool.limit.load(Ordering::Relaxed);
        let limit = up_to(limit, self.sized, self.most);
        (size.saturating_mul(self.sized).min(limit), true)
    }

    /// How many bytes are left of what went in, now that the kernel counts
    /// `queued`. By that alone, less would seem to go out with each batch
    /// that goes in: by what is beside its bytes.
    fn still(&mut self, queued: i64) -> i64 {
        if queued < self.counts {
            let held = self.holds * queued / self.counts;
            self.left += self.holds - held;
            self.holds = held;
        }
        self.counts = queued;
        self.holds
    }

    /// Of `before` and what went in since, `held` bytes are still in it.
    fn says(&mut self, before: i64, held: i64) {
        self.pool.gone.fetch_add(before - held, Ordering::Relaxed);
        let out = before + std::mem::take(&mut self.put) - held;
        self.pool.out.fetch_add(out, Ordering::Relaxed);
        self.pool.holds.fetch_sub(out, Ordering::Relaxed);
    }

    /// Whether that matters that the socket was found empty, and since when a
    /// batch waited for room in it.
    fn ran_empty(&mut self, state: &mut State, line: Line) -> Option<(Instant, Ran)> {
        let (since, until) = self.empty.take()?;
        let is_behind = std::mem::take(&mut self.is_behind);
        // One that waited before the last change says nothing about it: all of
        // them run empty at once when the machine or the interface stands still
        // for a while.
        if state.changed.is_some_and(|at| since < at) {
            return None;
        }
        // It should have been out after this long, as all of them hold as much.
        let holds = self.size * line.parts / self.sized.max(1);
        let usual = holds as f64 / state.known().max(1) as f64;
        let long = until.saturating_duration_since(since);
        let is_faster = long.as_secs_f64() < usual / f64::from(FASTER);
        let is_idle = state.were_empty(since, until, line.socks, &mut self.times);
        if is_faster || is_idle {
            return Some((since, Ran::Idle));
        }
        is_behind.then_some((since, Ran::Behind))
    }

    /// What the socket's buffer is to be from now on, if that changes; the
    /// kernel still counts `queued` bytes in it.
    fn next(&mut self, now: Instant, queued: usize, short: bool) -> Option<usize> {
        let pool = self.pool.clone();
        self.at = Some(now);
        let held = self.still(queued as i64);
        let parts = if short { SHORT } else { 1 };
        self.sized = parts;
        // Wraps round where it becomes less.
        let more = parts.wrapping_sub(std::mem::replace(&mut self.parts, parts));
        let state = match self.queued.replace(held) {
            None => {
                self.put = 0;
                self.moves = None;
                pool.holds.fetch_add(held, Ordering::Relaxed);
                let mut state = pool.state();
                pool.parts.fetch_add(more, Ordering::Relaxed);
                if pool.socks.fetch_add(1, Ordering::Relaxed) == 0 {
                    pool.gone.fetch_sub(held, Ordering::Relaxed);
                    state.goes_on(now, held, pool.others.load(Ordering::Relaxed));
                } else {
                    // The others' look has these, but not what it held before.
                    pool.gone.fetch_sub(held.min(self.told), Ordering::Relaxed);
                }
                Some(state)
            }
            Some(before) => {
                if more != 0 {
                    pool.parts.fetch_add(more, Ordering::Relaxed);
                }
                self.says(before, held);
                // If another socket is at it, that one decides.
                pool.state.try_lock().ok()
            }
        };
        if let Some(mut state) = state {
            let gone = pool.gone.load(Ordering::Relaxed);
            let own = (self.most, self.sized);
            let line = pool.line();
            let ran = self.ran_empty(&mut state, line);
            let (size, limit) = state.look(now, gone, line, ran, own);
            pool.size.store(size, Ordering::Relaxed);
            pool.limit.store(limit, Ordering::Relaxed);
        }
        let (size, by_pool) = self.wants();
        self.by_pool = by_pool;
        let before = std::mem::replace(&mut self.size, size);
        self.fresh |= size < before;
        if size < self.most && before >= self.most {
            let line = pool.line();
            let large = line.out + line.holds;
            pool.large.fetch_max(large, Ordering::Relaxed);
        }
        (size != before).then_some(size)
    }
}

#[cfg(test)]
impl Depth {
    /// Of a socket that is to hold `size` since `at`.
    pub(crate) fn less(size: usize, at: Instant) -> Depth {
        let mut depth = Depth::of(1 << 20, Arc::default());
        (depth.size, depth.sized, depth.at) = (size, 1, Some(at));
        depth.by_pool = true;
        depth.pool.size.store(size, Ordering::Relaxed);
        depth.pool.state().best = 1 << 30;
        depth
    }

    /// Of one that holds the least there is, whatever its driver finds.
    pub(crate) fn least(at: Instant) -> Depth {
        let depth = Depth::less(LEAST, at);
        let mut state = depth.pool.state();
        (state.phase, state.best) = (Phase::Little, 1);
        drop(state);
        depth
    }

    /// The socket is to hold `size` from now on.
    #[cfg(target_os = "linux")]
    pub(crate) fn holds_less(&mut self, sock: &UdpSocket, size: usize) {
        self.size = size;
        resize(sock, size);
    }

    /// What it holds, and what its own buffer does.
    #[cfg(target_os = "linux")]
    pub(crate) fn sizes(&self) -> (usize, usize) {
        (self.size, self.most)
    }

    /// Another socket was stuck.
    pub(crate) fn are_stuck(&self) {
        self.pool.size.store(usize::MAX, Ordering::Relaxed);
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.waits.is_some()
    }

    pub(crate) fn was_empty(&mut self) -> bool {
        self.empty.take().is_some()
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        self.rest(Instant::now());
        self.pool.all.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What is still in the socket.
fn queued(sock: &UdpSocket) -> usize {
    #[cfg(test)]
    if let Some(queued) = crate::common::slow::queued(sock) {
        return queued;
    }
    sock.send_queued().unwrap_or(0)
}

fn resize(sock: &UdpSocket, bytes: usize) {
    // The kernel doubles it, for what a datagram takes beside its bytes.
    let _ = sock.set_send_buffer_size(bytes / 2);
    #[cfg(test)]
    crate::common::slow::resize(sock, bytes);
}

/// Whether a socket gets a buffer of `bytes` if it asks: a new one may come
/// with more than that (`net.core.wmem_default` and `wmem_max`).
fn can_ask_for(bytes: usize) -> bool {
    let most = std::fs::read_to_string("/proc/sys/net/core/wmem_max").ok();
    may_ask_for(bytes, most.as_deref())
}

fn may_ask_for(bytes: usize, most: Option<&str>) -> bool {
    match most.and_then(|most| most.trim().parse::<usize>().ok()) {
        Some(most) => bytes / 2 <= most,
        // A container may not see it. Nobody has set the other one, either, if
        // the socket has this much.
        None => bytes <= 212_992,
    }
}

impl Pool {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn line(&self) -> Line {
        let socks = self.socks.load(Ordering::Relaxed);
        Line {
            socks,
            parts: self.parts.load(Ordering::Relaxed),
            quiet: self.all.load(Ordering::Relaxed).saturating_sub(socks),
            out: self.out.load(Ordering::Relaxed),
            holds: self.holds.load(Ordering::Relaxed),
            others: self.others.load(Ordering::Relaxed),
        }
    }
}

impl State {
    /// No connection waits in line any more. The time does not count from
    /// here on, and neither do the `queued` bytes that still go out.
    fn rests(&mut self, now: Instant, queued: i64) {
        self.rests = Some(now);
        if let Some((_, gone, ..)) = &mut self.since {
            *gone += queued;
        }
    }

    /// One does again, and its socket holds `queued` bytes; the `others` had
    /// that much by now.
    fn goes_on(&mut self, now: Instant, queued: i64, others: i64) {
        let rested = self.rests.take().map(|t| now.saturating_duration_since(t));
        if rested.unwrap_or(QUIET) >= QUIET {
            self.others = (others, others);
        }
        if let (Some(rested), Some(earned)) = (rested, &mut self.earned) {
            *earned += rested;
        }
        if let (Some(rested), Some((since, gone, ..))) = (rested, &mut self.since) {
            *since += rested;
            *gone -= queued;
        }
    }

    /// A socket was found empty, one of so many in line, `socks`, and has been
    /// for a time between these. `times` is the last time it said so. Returns
    /// whether all of them were, for longer than is no matter.
    fn were_empty(&mut self, a: Instant, b: Instant, socks: usize, times: &mut u64) -> bool {
        let both = self.empty.filter(|_| *times != self.times);
        let both = both.map(|(since, until, n)| (since.max(a), until.min(b), n + 1));
        let (a, b, n) = both.filter(|(a, b, _)| a < b).unwrap_or_else(|| {
            self.times += 1;
            (a, b, 1)
        });
        (*times, self.empty) = (self.times, Some((a, b, n)));
        if n < socks {
            return false;
        }
        self.empty = None;
        self.idle.is_short(b.saturating_duration_since(a))
    }

    /// What [`Pool::size`] and [`Pool::limit`] are to be. `gone` bytes have
    /// gone out by now, `ran` says what a socket had nothing left for, and
    /// since when a batch waited for room in it; `most` is its own buffer, and
    /// it counts for so many parts, `sized`.
    fn look(
        &mut self,
        now: Instant,
        gone: i64,
        line: Line,
        ran: Option<(Instant, Ran)>,
        (most, sized): (usize, usize),
    ) -> (usize, usize) {
        let parts = line.parts;
        let last = self.earned.replace(now).unwrap_or(now);
        self.idle.earns(now.saturating_duration_since(last), IDLE);
        if let Some((since, ran)) = ran {
            // What it cannot get would only have the others hold more.
            let limit = match ran {
                Ran::Idle => up_to(self.share(HOLD_MORE, parts), sized, most),
                Ran::Behind => most,
            };
            let has = up_to(self.limit(parts), sized, most);
            if self.size(parts).saturating_mul(sized).min(has) < limit {
                self.dry |= self.more(now, since) && ran == Ran::Idle;
            }
        }
        if self.hold > HOLD && self.after(now) >= self.calm {
            self.hold = (self.hold / 2).max(HOLD);
            self.dry &= self.hold > HOLD;
            (self.changed, self.lowered) = (Some(now), true);
        }
        let in_line = self.in_line(line, most);
        if line.out - self.marked >= 2 * in_line as i64 {
            (self.others, self.marked) = ((self.others.1, line.others), line.out);
        }
        let quiet = self.quiet(line, most);
        let look = self.since.get_or_insert((now, gone, in_line, quiet));
        let (since, before, _, other) = *look;
        let holds = in_line + quiet.max(other);
        let took = now.saturating_duration_since(since);
        let (secs, bytes) = (took.as_secs_f64(), (gone - before) as f64);
        let usual = match self.phase {
            Phase::Little => self.best as f64 * secs,
            _ => 0.0,
        };
        // A socket says only at its next turn what went out of it, or each
        // `OFTEN` while a batch waits: what they all hold is how wrong this may
        // be.
        let enough = |times| bytes.max(usual) >= (times * holds) as f64;
        if took >= LOOK && enough(2) {
            let rate = (bytes / secs) as u64;
            if !self.is_new(rate) || took >= 4 * LOOK && enough(8) {
                self.since = Some((now, gone, self.now(line, most), quiet));
                self.rate(now, rate);
            }
        }
        (self.size(parts), self.limit(parts))
    }

    /// What the interface takes for sure, also while that is being looked at:
    /// it may have become slower only at the end of the look before.
    fn known(&self) -> u64 {
        match self.phase {
            Phase::Compare { less: Some(less) } => less / TIMES as u64,
            _ => self.best,
        }
    }

    /// What the sockets in line hold at most, of `most` bytes each: none gives
    /// back at once what it had when this look began.
    fn in_line(&self, line: Line, most: usize) -> usize {
        let held = self.since.map_or(0, |(_, _, held, ..)| held);
        self.now(line, most).max(held)
    }

    /// What they are to hold now.
    fn now(&self, line: Line, most: usize) -> usize {
        // Not what they get beyond their own buffers: that is out in 16 ms.
        let holds = line.parts.saturating_mul(self.size(line.parts));
        holds.min(line.socks * most)
    }

    /// What those hold at most that no connection waits in line for.
    fn quiet(&self, line: Line, most: usize) -> usize {
        let lately = (line.others - self.others.0).max(0) as usize;
        lately.min(line.quiet * most)
    }

    /// How long ago what they hold changed.
    fn after(&self, now: Instant) -> Duration {
        let long = |t| now.saturating_duration_since(t);
        self.changed.map_or(Duration::MAX, long)
    }

    /// It was too little for a batch that waited `since` then: they hold twice
    /// as much from now on. If they had held more not long before, that was
    /// given up too soon. One that waited before the last change says nothing
    /// about it: all of them run empty at once when the machine or the
    /// interface stands still for a while. Returns whether it did.
    fn more(&mut self, now: Instant, since: Instant) -> bool {
        if self.changed.is_some_and(|at| since < at) {
            return false;
        }
        if std::mem::take(&mut self.lowered) {
            self.calm = if self.after(now) < self.calm * SOON {
                (self.calm * 2).min(CALM_MOST)
            } else {
                (self.calm / 2).max(CALM)
            };
        }
        self.hold = (self.hold * 2).min(HOLD_MOST);
        self.changed = Some(now);
        self.idle = Credit::default();
        true
    }

    /// Whether `rate` is another one than before; in a short look it may only
    /// seem so.
    fn is_new(&self, rate: u64) -> bool {
        let known = self.best / 100 * 80..=self.best / 100 * 125;
        self.phase == Phase::Little && !known.contains(&rate)
    }

    /// `rate` bytes a second went out in the last look.
    fn rate(&mut self, now: Instant, rate: u64) {
        self.phase = match self.phase {
            Phase::Compare { less } => {
                self.best = rate;
                let better = less.is_some_and(|less| rate > less / 100 * 115);
                let doubt = std::mem::replace(&mut self.doubt, if better { DOUBT } else { 0 });
                if better && doubt > 0 {
                    if let Some(owned) = self.owned {
                        let soon = now.saturating_duration_since(owned) < self.own * SOON;
                        self.own = if soon {
                            (self.own * 2).min(OWN_MOST)
                        } else {
                            (self.own / 2).max(OWN)
                        };
                    }
                    let until = now + self.own;
                    self.owned = Some(until);
                    Phase::Own(until)
                } else {
                    Phase::Little
                }
            }
            Phase::Own(until) if now < until => {
                self.best = rate;
                self.phase
            }
            Phase::Own(_) => Phase::Little,
            Phase::Little if self.is_new(rate) && rate < self.best => {
                Phase::Compare { less: Some(rate) }
            }
            Phase::Little => {
                self.doubt = self.doubt.saturating_sub(1);
                if self.is_new(rate) {
                    // Sockets were found empty for that, too, and have as
                    // much as they need at this rate.
                    let hold = self.hold.mul_f64(self.best as f64 / rate as f64);
                    // Up to so many times as much may go out just because the
                    // buffers are larger.
                    if rate / MORE as u64 >= self.best {
                        (self.calm, self.lowered) = (CALM, false);
                    }
                    (self.hold, self.best) = (hold.max(HOLD), rate);
                    self.dry &= self.hold > HOLD;
                }
                Phase::Little
            }
        };
    }

    /// Each part of what the interface takes in so long.
    fn share(&self, long: Duration, parts: usize) -> usize {
        (self.best as f64 * long.as_secs_f64()) as usize / parts.max(1)
    }

    fn size(&self, parts: usize) -> usize {
        match self.phase {
            Phase::Little => self.share(self.hold, parts).max(LEAST),
            Phase::Compare { less: Some(_) } => TIMES * self.share(self.hold, parts).max(LEAST),
            _ => usize::MAX,
        }
    }

    fn limit(&self, parts: usize) -> usize {
        if self.dry {
            self.share(HOLD_MORE, parts)
        } else {
            0
        }
    }
}

/// The most that a socket gets which counts for so many parts, `sized`, where
/// the limit for each is `limit`, and `own` is its own buffer.
fn up_to(limit: usize, sized: usize, own: usize) -> usize {
    limit.saturating_mul(sized).clamp(own, MORE * own)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// The kernel's buffer.
    const OWN_SIZE: usize = 212_992;
    const DATAGRAM: usize = 1_452;
    const BATCH: usize = 10 * DATAGRAM;
    /// Seconds of a step.
    const STEP: f64 = 50e-6;

    /// A socket, and the driver that fills it.
    struct Sender {
        depth: Depth,
        /// How late the driver comes, in seconds, if it is called at this
        /// time.
        late: Box<dyn Fn(f64) -> f64>,
        /// What it has to send, and what went out of that.
        left: f64,
        sent: f64,
        /// What the kernel counts for it; when the driver comes, if it is
        /// called, and whether connections wait in line.
        queued: usize,
        comes: Option<f64>,
        slow: bool,
        /// A batch that waits for room.
        waits: usize,
        /// Whether it has a short answer to send.
        short: bool,
    }

    /// So many sockets in line, and no others.
    fn line(socks: usize, parts: usize) -> Line {
        Line {
            socks,
            parts,
            quiet: 0,
            out: 0,
            holds: 0,
            others: 0,
        }
    }

    /// Senders whose datagrams leave through one interface, in order.
    struct Interface {
        start: Instant,
        now: f64,
        rate: Box<dyn Fn(f64) -> f64>,
        /// The kernel hears only every so many seconds what has gone out,
        /// and of a batch as a whole or a datagram at a time.
        hears: f64,
        whole: bool,
        /// The most that is in one.
        batch: usize,
        queue: VecDeque<(usize, usize, usize)>,
        /// Went out and is not heard of yet, by sender.
        unheard: Vec<(usize, usize)>,
        credit: f64,
        senders: Vec<Sender>,
        /// What the last run gave, and what the queue held in it on average.
        got: Vec<f64>,
        held: f64,
    }

    impl Interface {
        fn new(rate: impl Fn(f64) -> f64 + 'static) -> Interface {
            Interface {
                start: Instant::now(),
                now: 0.0,
                rate: Box::new(rate),
                hears: 0.0,
                whole: true,
                batch: BATCH,
                queue: VecDeque::new(),
                unheard: Vec::new(),
                credit: 0.0,
                senders: Vec::new(),
                got: Vec::new(),
                held: 0.0,
            }
        }

        fn sender(&mut self, pool: &Arc<Pool>, late: impl Fn(f64) -> f64 + 'static) {
            self.senders.push(Sender {
                depth: Depth::of(OWN_SIZE, pool.clone()),
                late: Box::new(late),
                left: f64::INFINITY,
                sent: 0.0,
                queued: 0,
                comes: Some(self.now),
                slow: false,
                waits: 0,
                short: false,
            });
        }

        /// One that keeps the kernel's buffer, whatever happens.
        fn stranger(&mut self) {
            self.sender(&Arc::default(), |_| 100e-6);
            self.senders.last_mut().unwrap().depth.most = 0;
        }

        fn step(&mut self) {
            self.now += STEP;
            let now = self.start + Duration::from_secs_f64(self.now);
            self.credit += (self.rate)(self.now) * STEP;
            while let Some((i, all, left)) = self.queue.front_mut() {
                let part = (*left).min(DATAGRAM);
                if self.credit < part as f64 {
                    break;
                }
                self.credit -= part as f64;
                self.senders[*i].sent += part as f64;
                *left -= part;
                if !self.whole {
                    self.unheard.push((*i, part));
                }
                if *left == 0 {
                    if self.whole {
                        self.unheard.push((*i, *all));
                    }
                    self.unheard.push((*i, HEAD));
                    self.queue.pop_front();
                }
            }
            if self.queue.is_empty() {
                self.credit = self.credit.min(1_452.0);
            }
            let hears = self.hears == 0.0 || self.now % self.hears < STEP;
            for (i, bytes) in self
                .unheard
                .drain(..if hears { self.unheard.len() } else { 0 })
            {
                self.senders[i].queued -= bytes;
            }
            for (i, s) in self.senders.iter_mut().enumerate() {
                let size = |s: &Sender| match s.depth.most {
                    0 => OWN_SIZE,
                    _ => s.depth.size,
                };
                if s.waits > 0 && s.depth.most > 0 {
                    s.depth.waits.get_or_insert(now);
                    s.depth.is_stuck(now, s.queued);
                }
                if s.comes.is_none() && (s.waits > 0 || s.left > 0.0) && s.queued < size(s) / 2 {
                    s.comes = Some(self.now + (s.late)(self.now));
                }
                if !s.comes.is_some_and(|at| at <= self.now) || s.waits == 0 && s.left <= 0.0 {
                    continue;
                }
                s.comes = Some(self.now + STEP);
                let mut takes = |s: &mut Sender, batch: usize| {
                    s.queued += batch + HEAD;
                    s.depth.tell(batch);
                    self.queue.push_back((i, batch, batch));
                };
                // What waited goes in before the driver has its turn.
                let batch = std::mem::take(&mut s.waits);
                if batch > 0 {
                    takes(s, batch);
                    let waits = s.depth.waits.take();
                    if let Some(waits) = waits.filter(|_| s.depth.by_pool) {
                        let counts = batch + batch.div_ceil(DATAGRAM) * BESIDE;
                        s.depth.found(s.queued, counts, waits, now);
                    }
                }
                // Of its turns, which follow at once, this many in a step.
                for _ in 0..5 {
                    if s.slow && s.depth.most > 0 && s.left > 0.0 {
                        s.depth.next(now, s.queued, s.short);
                    } else if !s.slow {
                        s.depth.over(now);
                    }
                    let mut made = 0;
                    while made < s.depth.at_once() && s.left > 0.0 && s.waits == 0 {
                        let batch = (s.depth.at_once() - made).next_multiple_of(DATAGRAM);
                        let batch = batch.min(self.batch).min(s.left as usize).max(1);
                        s.left -= batch as f64;
                        made += batch;
                        if s.queued >= size(s) {
                            (s.slow, s.comes, s.waits) = (true, None, batch);
                        } else {
                            takes(s, batch);
                        }
                    }
                    if s.waits > 0 {
                        break;
                    }
                }
                // The line is empty once all is made, though the last batch
                // may wait.
                if s.left <= 0.0 {
                    s.slow = false;
                    s.depth.rest(now);
                }
            }
        }

        /// Goes on for `secs`; gives what each sender got out, a second.
        fn run(&mut self, secs: f64) -> Vec<f64> {
            let before: Vec<_> = self.senders.iter().map(|s| s.sent).collect();
            let (end, mut held) = (self.now + secs, 0);
            while self.now < end {
                self.step();
                held += self.senders.iter().map(|s| s.queued).sum::<usize>();
            }
            self.held = held as f64 / (secs / STEP);
            let got = self.senders.iter().zip(before);
            got.map(|(s, b)| (s.sent - b) / secs).collect()
        }

        /// The same, while the senders from `first` on take turns with answers
        /// of `bytes` that nothing waits for, `rate` a second together.
        fn run_beside(&mut self, secs: f64, first: usize, rate: f64, bytes: f64) {
            let (from, all) = (self.now, self.senders.len() - first);
            let times = if all > 0 {
                (secs * rate / bytes) as usize
            } else {
                0
            };
            for n in 0..times {
                let s = &mut self.senders[first + n % all];
                (s.left, s.comes) = (s.left + bytes, Some(self.now));
                self.run(from + (n + 1) as f64 * bytes / rate - self.now);
            }
            self.run(from + secs - self.now);
        }

        fn sizes(&self) -> Vec<usize> {
            self.senders.iter().map(|s| s.depth.size).collect()
        }

        /// How long it takes until `bytes` of the sender `i` are out.
        fn burst(&mut self, i: usize, bytes: usize) -> f64 {
            let from = self.now;
            self.senders[i].left = bytes as f64;
            self.senders[i].comes = Some(self.now);
            while self.senders[i].left > 0.0 || self.senders[i].queued + self.senders[i].waits > 0 {
                self.step();
            }
            self.now - from
        }
    }

    const MBIT: f64 = 125_000.0;
    const AT_ONCE: f64 = 100e-6;

    /// All of these cases, or the first two under ThreadSanitizer: it needs
    /// many times as long for them, and nothing here has a second thread.
    fn cases<T, const N: usize>(all: [T; N]) -> impl Iterator<Item = T> {
        let some = if cfg!(giong_tsan) { 2 } else { N };
        all.into_iter().take(some)
    }

    /// The same with the kernel's buffers and with a pool, after a while
    /// `settle`: what went out for each sender in `secs`, a second.
    fn both(settle: f64, secs: f64, build: impl Fn(&mut Interface, &Arc<Pool>)) -> [Interface; 2] {
        [false, true].map(|pooled| {
            let mut i = Interface::new(|_| 0.0);
            build(&mut i, &Arc::default());
            if !pooled {
                i.senders.iter_mut().for_each(|s| s.depth.most = 0);
            }
            i.run(settle);
            i.got = i.run(secs);
            i
        })
    }

    /// No less goes out for all together, and for one not much less: who comes
    /// late to a short queue misses some of its turns.
    fn no_less(what: &str, [own, pooled]: &[Interface; 2]) {
        let all = |i: &Interface| i.got.iter().sum::<f64>();
        let line = format!(
            "{what}: {:?} of {:?}, {:?}",
            pooled.got,
            own.got,
            pooled.sizes()
        );
        assert!(all(pooled) > 0.99 * all(own), "{line}");
        for (own, pooled) in own.got.iter().zip(&pooled.got) {
            assert!(*pooled > 0.8 * own, "{line}");
        }
    }

    /// Together they hold what the interface takes in a few milliseconds,
    /// more or less as it becomes faster or slower.
    #[test]
    fn the_sockets_hold_what_a_slow_interface_takes_soon() {
        for n in [1, 4] {
            for mbit in cases([10.0, 50.0, 200.0, 1_000.0]) {
                let runs = both(4.0, 10.0, |i, pool| {
                    i.rate = Box::new(move |_| mbit * MBIT);
                    (0..n).for_each(|_| i.sender(pool, |_| AT_ONCE));
                });
                no_less(&format!("{n} at {mbit} Mbit/s"), &runs);
                let soon = (mbit * MBIT * HOLD.as_secs_f64()) as usize / n;
                let most = soon.clamp(LEAST, OWN_SIZE) * 11 / 10;
                assert!(
                    runs[1].sizes().iter().all(|s| *s <= most),
                    "{mbit}: {:?}",
                    runs[1].sizes()
                );
            }
        }
        // Each comes up when half of its buffer is out: until all have done
        // so twice, the time it took says little.
        let (pool, start) = (Pool::default(), Instant::now());
        for n in 0..=16 {
            assert_eq!(pool.state().best, 0, "{n}");
            let gone = n * OWN_SIZE as i64 / 2;
            let now = start + Duration::from_millis(60 * n as u64);
            // It holds no more for a short answer.
            let parts = 4 * SHORT;
            pool.state()
                .look(now, gone, line(4, parts), None, (OWN_SIZE, SHORT));
        }
        assert_eq!(pool.state().best, OWN_SIZE as u64 / 2 * 1_000 / 60);
        // Many sockets, and a slow interface.
        for (n, mbit) in [(4, 1.0), (8, 10.0), (16, 50.0)] {
            let mut i = Interface::new(move |_| mbit * MBIT);
            let pool = Arc::default();
            (0..n).for_each(|k| i.sender(&pool, move |_| AT_ONCE * f64::from(k % 3 + 1)));
            i.run(40.0);
            let long = (0..600).filter(|_| {
                i.run(0.1);
                i.sizes().iter().any(|s| *s > 2 * LEAST)
            });
            assert_eq!(long.count(), 0, "{n} at {mbit} Mbit/s");
        }
        let rates = [50.0, 10.0, 100.0, 50.0];
        let mut i = Interface::new(move |t| rates[(t / 5.0) as usize % 4] * MBIT);
        i.sender(&Arc::default(), |_| AT_ONCE);
        for mbit in rates {
            i.run(3.0);
            let got = i.run(2.0)[0] / MBIT;
            assert!(got > 0.99 * mbit, "{got} of {mbit} Mbit/s");
            let soon = mbit * MBIT * HOLD.as_secs_f64();
            let near = i.sizes()[0] as f64 / soon.max(LEAST as f64);
            assert!((0.8..1.1).contains(&near), "{mbit} Mbit/s: {near}");
        }
    }

    /// A driver that comes late, always or for a while, one of two or the
    /// only one; and an interface whose kernel hears late what has gone out.
    #[test]
    fn a_socket_found_empty_gets_more_to_hold() {
        for late in cases([1e-3, 3e-3, 8e-3, 30e-3]) {
            for n in [1, 2] {
                let runs = both(2.0, 20.0, |i, pool| {
                    i.rate = Box::new(|_| 50.0 * MBIT);
                    i.sender(pool, move |_| late);
                    (1..n).for_each(|_| i.sender(pool, |_| AT_ONCE));
                });
                no_less(&format!("{late} s late, {n}"), &runs);
            }
        }
        // As much as is needed, and not for longer.
        let mut i = Interface::new(|_| 50.0 * MBIT);
        let pool = Arc::default();
        (0..4).for_each(|_| i.sender(&pool, |t| if t < 5.0 { 3e-3 } else { AT_ONCE }));
        i.run(5.0);
        assert!(i.sizes().iter().all(|s| *s < OWN_SIZE), "{:?}", i.sizes());
        i.run(60.0);
        assert_eq!(i.sizes(), [LEAST; 4]);
        // Less is tried again, but not all the time.
        let mut i = Interface::new(|_| 50.0 * MBIT);
        i.sender(&Arc::default(), |_| 3e-3);
        i.run(60.0);
        let (mut less, mut size) = (0, i.sizes()[0]);
        for _ in 0..6_000 {
            i.run(0.01);
            less += usize::from(i.sizes()[0] < size);
            size = i.sizes()[0];
        }
        assert!(less < 5, "{less} times in 60 s");
        for stall in [5e-3, 10e-3, 50e-3] {
            let runs = both(2.0, 20.0, |i, pool| {
                i.rate = Box::new(|_| 50.0 * MBIT);
                i.sender(pool, move |t| (stall - t % 0.1).max(AT_ONCE));
            });
            no_less(&format!("{stall} s away of 0.1"), &runs);
        }
        for hears in [1e-3, 5e-3] {
            let runs = both(2.0, 20.0, |i, pool| {
                i.rate = Box::new(|_| 100.0 * MBIT);
                i.hears = hears;
                i.sender(pool, |_| AT_ONCE);
            });
            no_less(&format!("heard of after {hears} s"), &runs);
        }
    }

    /// The kernel's buffer is too little for a fast interface and a busy
    /// worker: more goes out with a larger one.
    #[test]
    fn a_busy_worker_gets_more_than_the_kernels_buffer() {
        for (n, short, mbit, late, more) in cases([
            (1, false, 200.0, 6e-3, 1.15),
            (1, true, 200.0, 6e-3, 1.15),
            (1, false, 400.0, 3e-3, 1.15),
            (2, false, 800.0, 6e-3, 1.15),
            (2, true, 800.0, 6e-3, 1.15),
            (1, false, 1_000.0, 2e-3, 1.4),
            // It has enough.
            (1, false, 200.0, 1e-3, 0.99),
            (1, false, 50.0, 20e-3, 0.99),
        ]) {
            let runs = both(2.0, 20.0, |i, pool| {
                i.rate = Box::new(move |_| mbit * MBIT);
                (0..n).for_each(|_| i.sender(pool, move |_| late));
                i.senders[0].short = short;
            });
            let what = format!("{n} at {mbit} Mbit/s, {late} s late, {short}");
            no_less(&what, &runs);
            let [own, pooled] = runs.each_ref().map(|r| r.got.iter().sum::<f64>());
            assert!(pooled > more * own, "{what}: {pooled} of {own}");
            let most = if more > 1.0 { 2 * OWN_SIZE } else { OWN_SIZE };
            let sizes = runs[1].sizes();
            assert!(sizes.iter().all(|s| *s <= most), "{what}: {sizes:?}");
        }
        // Also if that is so only once the rate is known.
        let mut i = Interface::new(|_| 957.0 * MBIT);
        i.sender(&Arc::default(), |t| if t < 5.0 { 5e-4 } else { 1e-3 });
        i.run(5.0);
        let got = i.run(20.0)[0] / MBIT;
        assert!(got > 0.97 * 957.0, "{got}");
        // Not for longer than it is needed, also where the least they hold
        // would be more than that.
        let mut i = Interface::new(|_| 1_000.0 * MBIT);
        i.sender(&Arc::default(), |t| if t < 5.0 { 2e-3 } else { AT_ONCE });
        i.run(5.0);
        assert_eq!(i.sizes(), [2 * OWN_SIZE]);
        i.run(30.0);
        assert_eq!(i.sizes(), [OWN_SIZE]);
        // Never less than the least, whatever that was before.
        let (pool, start) = (Pool::default(), Instant::now());
        let mut state = pool.state();
        (state.phase, state.best, state.dry) = (Phase::Little, 1 << 30, true);
        (state.hold, state.changed) = (HOLD * 5 / 4, Some(start));
        state.look(start + CALM, 0, line(1, 1), None, (OWN_SIZE, 1));
        assert_eq!((state.hold, state.dry), (HOLD, false));
        // Nor because it has become fast.
        let mut i = Interface::new(|t| if t < 5.0 { 50.0 } else { 1_000.0 } * MBIT);
        i.sender(&Arc::default(), |_| AT_ONCE);
        i.run(15.0);
        assert_eq!(i.sizes(), [OWN_SIZE]);
    }

    /// One of several workers that is late now and then finds its socket empty,
    /// but the interface has the others' to send: they hold no more for that,
    /// which would only be a longer way for all that is sent. Not if all are,
    /// or if it is one that is late most of the time.
    #[test]
    fn a_socket_empty_now_and_then_is_no_reason_to_hold_more() {
        for (n, mbit) in cases([(4, 1_000.0), (4, 5_000.0), (8, 1_000.0)]) {
            let runs = both(2.0, 8.0, |i, pool| {
                i.rate = Box::new(move |_| mbit * MBIT);
                for k in 0..n {
                    // One after the other: 6 ms every 0.5 s.
                    let begins = 0.5 * f64::from(k) / f64::from(n);
                    let late = move |t: f64| (6e-3 - (t - begins).rem_euclid(0.5)).max(AT_ONCE);
                    i.sender(pool, late);
                }
            });
            let what = format!("{n} at {mbit} Mbit/s");
            no_less(&what, &runs);
            let [_, mut i] = runs;
            let soon = (mbit * MBIT * HOLD.as_secs_f64()) as usize / n as usize;
            let most = soon.clamp(LEAST, OWN_SIZE) * 11 / 10;
            for _ in 0..150 {
                i.run(0.02);
                assert!(
                    i.sizes().iter().all(|s| *s <= most),
                    "{what}: {:?}",
                    i.sizes()
                );
            }
        }
    }

    /// The interface has nothing to send only while all of them are empty.
    #[test]
    fn all_have_to_be_empty_at_once() {
        let (start, pool) = (Instant::now(), Pool::default());
        let at = |ms| start + Duration::from_millis(ms);
        let mut state = pool.state();
        let mut told = [0; 3];
        let mut empty = |state: &mut State, i: usize, a, b, socks| {
            state.were_empty(at(a), at(b), socks, &mut told[i])
        };
        // One alone, and the same one twice.
        assert!(empty(&mut state, 0, 0, 5, 1));
        assert!(!empty(&mut state, 0, 10, 20, 2));
        assert!(!empty(&mut state, 0, 21, 30, 2));
        // The other one before that, and then during it.
        assert!(!empty(&mut state, 1, 12, 21, 2));
        assert!(!empty(&mut state, 0, 40, 50, 2));
        assert!(empty(&mut state, 1, 49, 60, 2));
        // Three, with a time in common or none.
        for (last, all) in [((74, 90), true), ((76, 90), false)] {
            assert!(!empty(&mut state, 0, 70, 80, 3));
            assert!(!empty(&mut state, 1, 65, 75, 3));
            assert_eq!(empty(&mut state, 2, last.0, last.1, 3), all);
        }
        // So much in so long is no matter.
        state.idle.earns(IDLE * Duration::from_millis(3), IDLE);
        assert!(!empty(&mut state, 0, 100, 102, 1));
        assert!(!empty(&mut state, 0, 110, 111, 1));
        assert!(empty(&mut state, 0, 120, 121, 1));
    }

    /// What is no matter is a part of the time in which connections wait in
    /// line, and was one of what the sockets held then.
    #[test]
    fn only_time_in_line_counts_and_only_since_the_last_change() {
        let (mut now, pool) = (Instant::now(), Pool::default());
        let mut state = pool.state();
        let look = |state: &mut State, now| state.look(now, 0, line(1, 1), None, (800_000, 1));
        let ms = Duration::from_millis(1);
        look(&mut state, now);
        state.rests(now, 0);
        now += 200 * ms;
        state.goes_on(now, 0, 0);
        look(&mut state, now);
        assert_eq!(state.idle.0, Duration::ZERO);
        now += 100 * ms;
        look(&mut state, now);
        assert_eq!(state.idle.0, 2 * ms);
        assert!(state.more(now, now));
        assert_eq!(state.idle.0, Duration::ZERO);
    }

    /// For a socket that gets less than the others no more than the kernel's
    /// buffer is worth it; for an interface with nothing to send it is.
    #[test]
    fn only_an_idle_interface_is_worth_more_than_the_kernels_buffer() {
        for (ran, sizes) in [(Ran::Behind, [2, 4, 8, 8]), (Ran::Idle, [2, 4, 8, 16])] {
            let (mut now, pool) = (Instant::now(), Pool::default());
            let mut state = pool.state();
            (state.phase, state.best) = (Phase::Little, 25_000_000);
            for times in sizes {
                now += Duration::from_millis(1);
                state.since = None;
                let own = (8 * 100_000, 1);
                let (size, limit) = state.look(now, 0, line(1, 1), Some((now, ran)), own);
                let size = size.min(up_to(limit, 1, own.0));
                let most = up_to(state.share(HOLD_MORE, 1), 1, own.0);
                assert_eq!(size, (times * 100_000).min(most), "{ran:?} {times}");
            }
        }
    }

    /// Whoever has more in a queue shared with others gets more of it: the
    /// sockets do not make way for one that keeps the kernel's buffer.
    #[test]
    fn a_stranger_in_the_queue_gets_no_more_than_before() {
        for n in [1, 2] {
            let mut runs = both(30.0, 60.0, |i, pool| {
                i.rate = Box::new(|_| 50.0 * MBIT);
                (0..n).for_each(|_| i.sender(pool, |_| AT_ONCE));
                i.stranger();
            });
            // What the stranger gets is not what this is about.
            for r in &mut runs {
                r.got.pop();
            }
            let [own, pooled] = &runs;
            for (own, pooled) in own.got.iter().zip(&pooled.got) {
                assert!(*pooled > 0.98 * own, "{pooled} of {own}");
            }
        }
    }

    /// A rate that is another one all the time, as over the air.
    #[test]
    fn a_rate_that_varies_is_no_reason_to_hold_more() {
        for by in [0.1, 0.2, 0.4] {
            let runs = both(2.0, 60.0, |i, pool| {
                i.rate = Box::new(move |t| {
                    let n = ((t / 0.05) as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
                    (1.0 + by * ((n % 2_001) as f64 / 1_000.0 - 1.0)) * 50.0 * MBIT
                });
                i.sender(pool, |_| AT_ONCE);
            });
            no_less(&format!("+-{by}"), &runs);
            assert!(runs[1].held < 100_000.0, "+-{by}: {}", runs[1].held);
        }
    }

    /// Short answers after a slow time, on an interface that has become fast:
    /// each is over long before a look at the rate is.
    #[test]
    fn short_answers_after_a_slow_time_are_not_held_up() {
        let took = [0, OWN_SIZE].map(|most| {
            let mut i = Interface::new(|t| if t < 2.0 { 10.0 } else { 1_000.0 } * MBIT);
            i.sender(&Arc::default(), |_| 2.0 * AT_ONCE);
            i.senders[0].depth.most = most;
            i.run(2.0);
            i.senders[0].left = 0.0;
            i.run(0.5);
            let took = (0..12).map(|_| {
                let took = i.burst(0, 1_000_000);
                i.run(0.2);
                took
            });
            took.collect::<Vec<_>>()
        });
        for (n, (own, pooled)) in took[0].iter().zip(&took[1]).enumerate() {
            let most = if n < 3 { 1.4 } else { 1.02 };
            assert!(*pooled < most * own, "{n}: {took:?}");
        }
    }

    /// Answers with pauses between them, each of which waits for room once or
    /// twice, and a driver that comes too late for that: soon they are not
    /// held up any more.
    #[test]
    fn answers_that_wait_only_once_get_enough_to_hold() {
        let took = [0, OWN_SIZE].map(|most| {
            let mut i = Interface::new(|_| 50.0 * MBIT);
            i.sender(&Arc::default(), |t| if t < 2.0 { AT_ONCE } else { 5e-3 });
            i.senders[0].depth.most = most;
            i.run(2.0);
            i.senders[0].left = 0.0;
            i.run(0.3);
            let took = (0..12).map(|_| {
                i.run(0.4);
                i.burst(0, 45_000)
            });
            took.collect::<Vec<_>>()
        });
        let [own, pooled] = &took;
        assert!(pooled[8..].iter().all(|t| *t < 1.05 * own[0]), "{took:?}");
    }

    /// Datagrams for a machine that no longer answers stay in the socket for
    /// 3 s: the others are not held up by that, and no socket gets less than
    /// its part because another has room for them.
    #[test]
    fn what_the_kernel_keeps_does_not_block_a_small_buffer() {
        for (mbit, stuck, busy, idle, part) in cases([
            (10.0, 1, 1, 0, 0.85),
            (50.0, 1, 1, 0, 0.85),
            (100.0, 1, 1, 0, 0.85),
            (10.0, 1, 1, 15, 0.85),
            (50.0, 1, 1, 63, 0.85),
            (10.0, 1, 4, 0, 0.85),
            (50.0, 1, 4, 12, 0.85),
            (50.0, 2, 4, 12, 0.85),
            // There is nobody to say that it is not the interface.
            (50.0, 4, 4, 12, 0.85),
            (10.0, 4, 4, 0, 0.6),
        ]) {
            let what = format!("{mbit} Mbit/s, {stuck} of {busy} busy, {idle} idle");
            let mut i = Interface::new(move |_| mbit * MBIT);
            let pool = Arc::default();
            (0..busy + idle).for_each(|_| i.sender(&pool, |_| AT_ONCE));
            i.senders[busy..].iter_mut().for_each(|s| s.left = 0.0);
            i.run(30.0);
            let kept = i.sizes()[0] / 2;
            assert!(kept < 4 * LEAST, "{kept}");
            for s in &mut i.senders[..stuck] {
                s.queued += kept;
                s.depth.tell(kept - HEAD);
            }
            let before: Vec<_> = i.senders.iter().map(|s| s.sent).collect();
            i.run_beside(3.0, busy, 0.3 * mbit * MBIT, 3_000.0);
            // They have the rest for themselves.
            let rest = if idle > 0 { 0.7 } else { 1.0 };
            let share = 3.0 * rest * mbit * MBIT / busy as f64;
            for (s, before) in i.senders[..stuck].iter().zip(before) {
                let got = (s.sent - before) / share;
                assert!(got > part, "{what}: {got}");
            }
            i.senders[..stuck].iter_mut().for_each(|s| s.queued -= kept);
            let before: Vec<_> = i.senders.iter().map(|s| s.sent).collect();
            i.run(20.0);
            let part = 0.8 * 20.0 * mbit * MBIT / busy as f64;
            for (s, before) in i.senders[..busy].iter().zip(before) {
                assert!(s.sent - before > part, "{what}: {}", s.sent - before);
            }
            i.run(HELD.as_secs_f64() - 15.0);
            assert!(i.sizes()[0] < 3 * kept, "{what}: {:?}", i.sizes());
        }
    }

    /// What is for such machines fills all the buffers, as soon as these are
    /// small or later: at most a second after nothing goes out any more, it
    /// does.
    #[test]
    fn sockets_that_are_all_stuck_send_again_after_a_second() {
        for (mbit, n) in cases([(2.5, 4), (5.0, 1), (10.0, 16), (50.0, 4), (100.0, 16)]) {
            for later in [0.0, 0.5, 5.0, 30.0] {
                let mut i = Interface::new(move |_| mbit * MBIT);
                let pool = Arc::default();
                (0..n).for_each(|_| i.sender(&pool, |_| AT_ONCE));
                i.run(0.2);
                while i.sizes().contains(&OWN_SIZE) {
                    i.run(0.05);
                }
                i.run(later);
                let queued: usize = i.senders.iter().map(|s| s.queued).sum();
                let still = queued as f64 / (mbit * MBIT);
                let sizes = i.sizes();
                for (s, size) in i.senders.iter_mut().zip(sizes) {
                    s.queued += size;
                    s.depth.tell(size - HEAD);
                }
                i.run(still + STILL.as_secs_f64() + 0.1);
                let got = i.run(1.5).iter().sum::<f64>() / (mbit * MBIT);
                assert!(got > 0.9, "{n} at {mbit} Mbit/s, {later} s: {got}");
            }
        }
    }

    /// Many machines that no longer answer, one after another, and what is for
    /// them goes into all the sockets: these are not held up for long, and hold
    /// little again when that is over.
    #[test]
    fn many_dead_neighbours_do_not_fill_the_queue() {
        for (mbit, n) in cases([
            (5.0, 1),
            (5.0, 2),
            (10.0, 1),
            (10.0, 2),
            (10.0, 6),
            (20.0, 4),
            (30.0, 12),
            (40.0, 16),
            (50.0, 8),
        ]) {
            for seed in 0..4 {
                let what = format!("{n} at {mbit} Mbit/s, {seed}");
                let mut i = Interface::new(move |_| mbit * MBIT);
                let pool = Arc::default();
                (0..n).for_each(|_| i.sender(&pool, |_| AT_ONCE));
                i.run(5.0);
                // Two datagrams for each, about twice a second.
                let mut kept = VecDeque::new();
                let (mut got, mut random) = (0.0, seed + 1u64);
                for step in 0..180 {
                    for (k, s) in i.senders.iter_mut().enumerate() {
                        random = random * 48_271 % 0x7FFF_FFFF;
                        if step < 120 && random % 10 == 0 {
                            s.queued += 4_600;
                            s.depth.tell(4_600 - HEAD);
                            kept.push_back((step + 60, k));
                        }
                    }
                    while kept.front().is_some_and(|(until, _)| *until <= step) {
                        i.senders[kept.pop_front().unwrap().1].queued -= 4_600;
                    }
                    got += i.run(0.05).iter().sum::<f64>() * 0.05;
                }
                let part = got / (9.0 * mbit * MBIT);
                assert!(part > 0.9, "{what}: {part}");
                if seed > 0 {
                    continue;
                }
                i.run(HELD.as_secs_f64() + 5.0);
                let sizes = i.sizes();
                assert!(sizes.iter().all(|s| *s <= 2 * LEAST), "{what}: {sizes:?}");
            }
        }
    }

    /// An interface that becomes much slower: what the sockets hold by then
    /// takes much longer than it did, and still goes out. They are not stuck,
    /// and hold little again soon.
    #[test]
    fn an_interface_that_slows_down_is_no_reason_to_hold_more() {
        for (n, whole) in cases([(1, true), (4, true), (1, false), (4, false)]) {
            for (from, to) in cases([(200.0, 5.0), (200.0, 20.0), (1_000.0, 50.0)]) {
                let mut i = Interface::new(move |t| if t % 60.0 < 5.0 { from } else { to } * MBIT);
                i.whole = whole;
                let pool = Arc::default();
                // A driver that is late now and then has them hold more.
                (0..n).for_each(|_| {
                    i.sender(&pool, |t| if t % 60.0 < 5.0 { 3e-3 } else { AT_ONCE });
                });
                for again in 0..2 {
                    for (after, soon) in [(5.0 + 8.0, 34e-3), (12.0, 17e-3), (35.0, 9e-3)] {
                        i.run(after);
                        let most = ((to * MBIT * soon) as usize / n).max(2 * LEAST);
                        assert!(
                            i.sizes().iter().all(|s| *s <= most),
                            "{n} from {from} to {to}, time {again}, {after} s: {:?}",
                            i.sizes()
                        );
                    }
                }
            }
        }
    }

    /// The same during a pause: then they have their own buffers and make large
    /// batches at first, and each takes long to go out.
    #[test]
    fn an_interface_that_slows_down_in_a_pause_is_not_stuck() {
        for (n, from, to) in cases([
            (1, 50.0, 5.0),
            (4, 200.0, 20.0),
            (1, 200.0, 5.0),
            (4, 100.0, 20.0),
        ]) {
            let mut i = Interface::new(move |t| if t < 6.0 { from } else { to } * MBIT);
            i.batch = 45 * DATAGRAM;
            let pool = Arc::default();
            (0..n).for_each(|_| i.sender(&pool, |_| AT_ONCE));
            i.run(5.0);
            i.senders.iter_mut().for_each(|s| s.left = 0.0);
            i.run(3.0);
            for s in &mut i.senders {
                (s.left, s.comes) = (f64::INFINITY, Some(i.now));
            }
            for _ in 0..1_000 {
                i.run(0.01);
                let own = matches!(pool.state().phase, Phase::Own(_));
                assert!(!own, "{n} from {from} to {to}, {}", i.now);
            }
            let most = ((to * MBIT * 34e-3) as usize / n).max(2 * LEAST);
            let sizes = i.sizes();
            assert!(
                sizes.iter().all(|s| *s <= most),
                "{n} from {from} to {to}: {sizes:?}"
            );
        }
    }

    /// Nor do they need the kernel's buffers to see that it is the interface.
    #[test]
    fn an_interface_that_slows_down_is_soon_seen_to_be_slower() {
        for n in cases([1, 2, 3, 4, 8, 16]) {
            for (from, to) in cases([
                (50.0, 5.0),
                (100.0, 5.0),
                (200.0, 5.0),
                (200.0, 20.0),
                (200.0, 100.0),
            ]) {
                let mut i = Interface::new(move |t| if t < 10.0 { from } else { to } * MBIT);
                let pool = Arc::default();
                (0..n).for_each(|_| i.sender(&pool, |_| AT_ONCE));
                i.run(10.0);
                let held = i.sizes().iter().sum::<usize>();
                // A look with four times that, twice as long as it takes.
                let secs = 1.0 + 10.0 * held as f64 / (to * MBIT);
                let mut most = 0;
                for _ in 0..(secs / 5e-3) as usize {
                    i.run(5e-3);
                    most = most.max(i.senders.iter().map(|s| s.queued).sum());
                    let own = matches!(pool.state().phase, Phase::Own(_));
                    assert!(!own, "{n} from {from} to {to}, {}", i.now);
                }
                let what = format!("{n} from {from} to {to}: {most} after {held}");
                assert!(most < 5 * held, "{what}");
                // As near as a look at the rate has it.
                let best = pool.state().best as f64 / MBIT;
                assert!((0.8..1.25).contains(&(best / to)), "{what}: {best}");
            }
        }
    }

    /// Those of idle workers hold nothing: the rate is known as soon without
    /// them, at the start, after a change, and after a pause.
    #[test]
    fn idle_sockets_put_off_no_look_at_the_rate() {
        for (idle, part, soon) in cases([
            (0, 0.0, 1.5),
            (15, 0.0, 1.5),
            (63, 0.0, 1.5),
            (15, 0.5, 4.0),
        ]) {
            let rate = |t| {
                if (10.0..20.0).contains(&t) {
                    200.0
                } else {
                    5.0
                }
            };
            let mut i = Interface::new(move |t| rate(t) * MBIT);
            let pool = Arc::default();
            (0..=idle).for_each(|_| i.sender(&pool, |_| AT_ONCE));
            i.senders[1..].iter_mut().for_each(|s| s.left = 0.0);
            // They have short answers, too, that nothing waits for.
            let beside = |i: &mut Interface, secs| {
                let bytes = part * rate(i.now) * MBIT * secs;
                if bytes > 0.0 {
                    i.run_beside(secs, 1, bytes / secs, 20_000.0);
                } else {
                    i.run(secs);
                }
            };
            let known = |i: &mut Interface| {
                beside(i, soon);
                let state = pool.state();
                let what = format!(
                    "{idle} idle, {part}, {} s: {:?} {}",
                    i.now, state.phase, state.best
                );
                // Much less than before, while they have as much in the queue as
                // the busy one: that may be something that is stuck.
                let stuck = part > 0.0 && i.now > 20.0 && matches!(state.phase, Phase::Own(_));
                assert!(stuck || state.phase == Phase::Little, "{what}");
                let near = state.best as f64 / (rate(i.now) * MBIT);
                assert!((0.8..1.25).contains(&near), "{what}");
            };
            known(&mut i);
            beside(&mut i, 10.0 - soon);
            known(&mut i);
            beside(&mut i, 10.0 - soon);
            known(&mut i);
            // Short answers of each, for which nothing waits.
            i.senders[0].left = 0.0;
            i.run(1.0);
            for _ in 0..4 {
                (1..=idle).for_each(|k| _ = i.burst(k, 60_000));
            }
            i.senders[0].comes = Some(i.now);
            i.senders[0].left = f64::INFINITY;
            i.run(1.0);
            pool.state().best *= 40;
            // Nothing leaves the busy one while those are before it, which looks
            // like what the kernel keeps.
            i.run(HELD.as_secs_f64() + 2.0);
            known(&mut i);
        }
    }

    /// Sockets with short bursts fill the interface's queue, too, and do not
    /// say what is left of them: on a slow one that is much.
    #[test]
    fn who_does_not_wait_in_line_is_in_the_queue_too() {
        for (from, to) in cases([(50.0, 5.0), (5.0, 50.0), (200.0, 10.0)]) {
            for burst in [30_000.0, 60_000.0] {
                let mut i = Interface::new(move |t| if t < 20.0 { from } else { to } * MBIT);
                let pool = Arc::default();
                (0..4).for_each(|_| i.sender(&pool, |_| AT_ONCE));
                i.senders[1..].iter_mut().for_each(|s| s.left = 0.0);
                let what = format!("{burst} each 0.1 s, {from} to {to}");
                let mut more = 0;
                for n in 0..600 {
                    let s = &mut i.senders[1 + n % 3];
                    (s.left, s.comes) = (s.left + burst, Some(i.now));
                    i.run(0.1);
                    let phase = pool.state().phase;
                    if matches!(phase, Phase::Own(_)) {
                        // As much as 5 Mbit/s comes from the others, and nothing
                        // leaves this one for so long that it may be stuck.
                        let full = from == 5.0 && n < 560 || to == 5.0 && n >= 200;
                        assert!(full, "{what}: {n}");
                    } else {
                        more += usize::from(phase != Phase::Little);
                    }
                }
                // The first look, and one more.
                assert!(more < 60, "{what}: {more}");
            }
        }
    }

    /// Pauses do not look like an interface that takes less.
    #[test]
    fn answers_with_pauses_keep_the_queue_short() {
        for (bytes, pause) in [(100_000, 5e-3), (300_000, 60e-3), (60_000, 1e-3)] {
            let mut i = Interface::new(|_| 50.0 * MBIT);
            i.sender(&Arc::default(), |_| AT_ONCE);
            i.run(2.0);
            i.senders[0].left = 0.0;
            i.run(0.5);
            let mut sizes = Vec::new();
            for _ in 0..600 {
                i.burst(0, bytes);
                i.run(pause);
                sizes.push(i.sizes()[0]);
            }
            let long = sizes.iter().filter(|s| **s > 60_000).count();
            assert!(long < 20, "{bytes} each {pause} s: {long}, {sizes:?}");
        }
    }

    /// A worker's short answer does not take its turns with the downloads of
    /// the others: that would be 640 ms here.
    #[test]
    fn a_short_answer_gets_more_than_the_downloads_of_other_workers() {
        let mut i = Interface::new(|_| 50.0 * MBIT);
        let pool = Arc::default();
        (0..4).for_each(|_| i.sender(&pool, |_| AT_ONCE));
        i.senders[3].left = 0.0;
        i.senders[3].short = true;
        i.run(2.0);
        for _ in 0..4 {
            let took = i.burst(3, 1_000_000);
            assert!(took < 0.35, "{took} s, {:?}", i.sizes());
            i.run(0.2);
        }
        let got = i.run(2.0);
        assert!(got[..3].iter().all(|g| *g > 0.3 * 50.0 * MBIT), "{got:?}");
    }

    /// A batch is less than a quarter of what the socket is to hold, but at
    /// least two datagrams.
    #[test]
    fn a_batch_leaves_room_for_more() {
        let batch = |size, made| Depth::less(size, Instant::now()).batch(made, DATAGRAM, 10);
        let sizes = [LEAST, 2 * LEAST, 4 * LEAST, 8 * LEAST, 100_000, 1 << 20];
        assert_eq!(sizes.map(|size| batch(size, 0)), [2, 2, 4, 10, 10, 10]);
        assert_eq!([0, 2, 4].map(|n| batch(4 * LEAST, n * DATAGRAM)), [4, 2, 1]);
        for size in &sizes[1..5] {
            let counts = batch(*size, 0) * DATAGRAM + HEAD;
            assert!(counts < size / 4, "{counts} of {size}");
        }
    }

    /// All sockets run empty when the machine stands still for a while. That
    /// is said once, whoever comes up first, and again only by a batch that
    /// has waited since; and not by the first after the buffer became smaller.
    #[test]
    fn who_ran_empty_says_so_once() {
        let (pool, start) = (Arc::new(Pool::default()), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        let mut two = [(); 2].map(|()| Depth::of(OWN_SIZE, pool.clone()));
        (pool.state().best, pool.state().phase) = (6_250_000, Phase::Little);
        // Each turn follows on a batch that waited so long and then went in.
        let mut turn = |i: usize, since, now, ran_empty: bool| {
            let queued = if ran_empty { 2_000 } else { 9_000 };
            two[i].found(queued, 5_000, at(since), at(now));
            two[i].next(at(now), queued, false);
            pool.state().hold.as_millis()
        };
        let ms = HOLD.as_millis();
        // The buffers become smaller, and what is in them goes out.
        for _ in 0..2 {
            assert_eq!([turn(0, 0, 1, false), turn(1, 0, 1, false)], [ms, ms]);
        }
        assert_eq!([turn(0, 1, 9, true), turn(1, 1, 9, true)], [ms, ms]);
        assert_eq!([turn(0, 10, 20, true), turn(1, 10, 21, true)], [2 * ms; 2]);
        assert_eq!(
            [turn(0, 22, 30, false), turn(1, 22, 30, false)],
            [2 * ms; 2]
        );
        assert_eq!(
            [turn(0, 31, 40, true), turn(1, 41, 50, true)],
            [4 * ms, 8 * ms]
        );
    }

    /// What waits in a full socket would wait longer in a smaller one.
    #[test]
    fn a_full_socket_becomes_no_smaller_for_a_short_answer() {
        let mut depth = Depth::less(50_000, Instant::now());
        for (each, size) in [(10_000, 50_000), (15_000, 60_000), (15_000, 60_000)] {
            depth.pool.size.store(each, Ordering::Relaxed);
            let before = depth.size;
            assert_eq!((depth.hurries(), depth.size), (size > before, size));
        }
        // It may get more than its own buffer, which it has already.
        giong::block_on(async {
            use crate::common::slow;

            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            slow::socket(Some(sock.local_addr().unwrap().port()));
            depth.size = 1 << 20;
            depth.pool.size.store(1 << 20, Ordering::Relaxed);
            depth.pool.limit.store(1 << 19, Ordering::Relaxed);
            depth.hurry(&sock);
            assert_eq!(slow::holds(), 2 << 20);
            depth.gets_its_own();
            slow::resize(&sock, 1 << 20);
            depth.hurry(&sock);
            assert_eq!(slow::holds(), 1 << 20);
            slow::socket(None);
        });
    }

    /// One in line, on an interface that takes `best` bytes a second, with
    /// `holds` bytes in it.
    fn in_line(best: u64, holds: usize, now: Instant) -> Depth {
        let mut depth = Depth::of(1 << 20, Arc::default());
        (depth.pool.state().best, depth.pool.state().phase) = (best, Phase::Little);
        depth.next(now, 0, false);
        depth.tell(holds);
        depth
    }

    /// If nobody gets anything out, a batch waits for as long as twice what
    /// the sockets hold takes.
    #[test]
    fn a_batch_may_wait_for_as_long_as_what_is_before_it_takes() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        // 2 MiB at 200 MiB a second, and at 8; two times 8,750 bytes at 100 kB,
        // and 2 MiB; and 3 MiB more of others.
        for (best, holds, long, beside) in [
            (200 << 20, 1 << 20, 100, 400),
            (8 << 20, 1 << 20, 250, 625),
            (100_000, 8_750, 175, 31_650),
            (100_000, 1 << 20, 20_975, 52_450),
        ] {
            let mut depth = in_line(best, holds, start);
            let (small, full) = (depth.size, holds + HEAD);
            assert!(small < 1 << 20 && depth.by_pool);
            for after in (0..long).step_by(25) {
                assert!(!depth.is_stuck(start + after * ms, full), "{best} {after}");
            }
            let then = start + long * ms;
            assert!(depth.is_stuck(then, full), "{best}");
            // All of them have their own buffers then, as there may be more of
            // that to come.
            let mut other = Depth::of(1 << 20, depth.pool.clone());
            for (at, own) in [(then, true), (then + HELD - ms, true), (then + HELD, false)] {
                {
                    // A look ends, and another begins.
                    let mut state = depth.pool.state();
                    (state.since, state.marked) = (None, i64::MAX);
                    if at > then {
                        state.rate(at, best);
                    }
                }
                for depth in [&mut depth, &mut other] {
                    depth.next(at, 0, false);
                    assert_eq!((depth.size == 1 << 20, depth.by_pool), (own, !own));
                }
            }
            // Some goes out of others, and then nothing, but at first that was
            // the machine.
            let mut depth = in_line(best, holds, start);
            for n in 0..30 {
                depth.pool.out.fetch_add(1, Ordering::Relaxed);
                assert!(!depth.is_stuck(start + n * 25 * ms, full), "{best} {n}");
            }
            let then = start + 7_000 * ms;
            // The batch had waited before that, but that counts from a second.
            let all = long.max(1_000);
            let still = long.min(all - 725);
            for after in (25..still).step_by(25) {
                assert!(!depth.is_stuck(then + after * ms, full), "{best} {after}");
            }
            assert!(depth.is_stuck(then + still * ms, full), "{best}");
            // The machine stood still, and not the interface alone.
            let mut depth = in_line(best, holds, start);
            assert!(!depth.is_stuck(start, full));
            assert!(!depth.is_stuck(start + 2_000 * ms, full), "{best}");
            // Others have as much that may be before it, and say nothing.
            // What they had long ago is no more in the queue.
            let mut depth = in_line(best, holds, start);
            let pool = depth.pool.clone();
            let mut others = [0; 3].map(|_| Depth::of(1 << 20, pool.clone()));
            others.iter_mut().for_each(|d| d.tell(2 << 20));
            let had = pool.others.load(Ordering::Relaxed);
            pool.state().others = (had, had);
            others.iter_mut().for_each(|d| d.tell(1 << 20));
            for after in (0..beside).step_by(25) {
                assert!(!depth.is_stuck(start + after * ms, full), "{best} {after}");
            }
            assert!(depth.is_stuck(start + beside * ms, full), "{best}");
            drop(others);
            assert_eq!(pool.all.load(Ordering::Relaxed), 1);
            // Something leaves the socket now and then, but in a second less
            // than would.
            let mut depth = in_line(best, holds, start);
            for (n, after) in (0..all.min(3_000)).step_by(25).enumerate() {
                let queued = full - n / 4 * (full / 40);
                let at = start + after * ms;
                assert!(!depth.is_stuck(at, queued), "{best} {after}");
            }
            // And the machine stood still right after that.
            let then = start + all.min(3_000) * ms;
            assert_eq!(depth.is_stuck(then, 1_000), all < 3_000, "{best}");
            assert!(all < 3_000 || !depth.is_stuck(then + 60_000 * ms, 1_000));
        }
    }

    /// If others in line say what goes out, that tells when all is out that may
    /// go before a batch, whatever the time: [`TURNS`] times what was in all of
    /// them when something last left the socket.
    #[test]
    fn who_is_stuck_is_seen_by_what_the_others_get_out() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        let pool = Arc::new(Pool::default());
        let [mut a, mut b] = [(); 2].map(|()| Depth::of(1 << 20, pool.clone()));
        // Each is to hold 20 kB.
        (pool.state().best, pool.state().phase) = (10_000_000, Phase::Little);
        for _ in 0..2 {
            a.next(start, 0, false);
            b.next(start, 0, false);
        }
        assert_eq!((a.size, b.size), (20_000, 20_000));
        // By the rate alone, that would take for ever.
        pool.state().best = 1;
        a.tell(12_000);
        b.tell(8_000);
        let holds = || pool.holds.load(Ordering::Relaxed);
        assert_eq!(holds(), 20_000);
        let mut after = 0;
        let mut stuck = |a: &mut Depth, out: i64, queued: usize, later| {
            pool.out.fetch_add(out, Ordering::Relaxed);
            after += later;
            a.is_stuck(start + after * ms, queued + HEAD)
        };
        // Some goes out all the time, but no more than may have been before.
        for _ in 0..101 {
            assert!(!stuck(&mut a, 1, 12_000, 25));
        }
        assert!(!stuck(&mut a, TURNS * 20_000 - 102, 12_000, 25));
        // Then something leaves this one, too, and it counts from there.
        assert!(!stuck(&mut a, 1, 12_000 - 2 * HEAD, 25));
        let now = holds();
        assert!((18_000..19_000).contains(&now), "{now}");
        for _ in 0..3 {
            assert!(!stuck(&mut a, 1, 12_000 - 2 * HEAD, 25));
        }
        // What comes later does not count for that.
        b.tell(1_000);
        assert!(!stuck(&mut a, TURNS * now - 4, 12_000 - 2 * HEAD, 25));
        assert!(stuck(&mut a, 1, 12_000 - 2 * HEAD, 25));
        // Both have their own buffers then: the other is not to get less.
        assert_eq!((a.size, a.by_pool), (1 << 20, false));
        assert!(b.size < 1 << 20 && stuck(&mut b, 0, 9_000, 0));
        assert_eq!((b.size, b.by_pool), (1 << 20, false));
        assert_eq!(a.next(start, 0, false), None);
        assert_eq!(holds(), 9_000);
        // The machine stands still at first.
        pool.state().phase = Phase::Little;
        b.next(start, 9_000 + 2 * HEAD, false);
        assert_eq!(b.size, LEAST);
        assert!(!stuck(&mut b, 0, 9_000 + HEAD, 25));
        let all = TURNS * 9_000;
        assert!(!stuck(&mut b, all, 9_000 + HEAD, 400));
        assert!(!stuck(&mut b, 100 - all, 9_000 + HEAD, 0));
        for _ in 0..3 {
            assert!(!stuck(&mut b, 1, 9_000 + HEAD, 25));
        }
        assert!(!stuck(&mut b, all - 104, 9_000 + HEAD, 25));
        assert!(stuck(&mut b, 1, 9_000 + HEAD, 25));
        // Only what was in one in line and is not any more is out. What is left
        // there when nobody waits any more is not.
        let mut c = Depth::of(1 << 20, pool.clone());
        b.next(start, 0, false);
        let Line { out, others, .. } = pool.line();
        assert_eq!(holds(), 0);
        c.tell(1 << 19);
        for (put, queued) in [(5_000, 5_000 + HEAD); 2] {
            b.tell(put);
            b.next(start, queued, false);
        }
        assert_eq!(holds(), 5_000);
        b.tell(300);
        b.rest(start);
        let line = pool.line();
        assert_eq!(
            (line.out - out, line.others - others, line.holds),
            (5_000, (1 << 19) + 5_000, 0)
        );
        // What it holds when somebody waits again is in line.
        b.next(start, 5_300 + 2 * HEAD, false);
        assert_eq!(holds(), 5_300);
        // If none of two gets anything out, twice what they hold is 32 ms, and
        // 500 what was put into another before that.
        let pool = Arc::new(Pool::default());
        let [mut a, mut b, mut c] = [(); 3].map(|()| Depth::of(1 << 20, pool.clone()));
        (pool.state().best, pool.state().phase) = (1 << 20, Phase::Little);
        a.next(start, 0, false);
        b.next(start, 0, false);
        for d in [&mut a, &mut b] {
            d.tell(LEAST);
        }
        for after in (0..550).step_by(25) {
            c.tell(if after % 100 == 0 { 1 << 19 } else { 0 });
            assert!(!a.is_stuck(start + after * ms, LEAST + HEAD), "{after}");
        }
        assert!(a.is_stuck(start + 550 * ms, LEAST + HEAD));
    }

    /// A batch may wait for long while the interface is busy with the others,
    /// but not if less goes out in a second than was in all of them.
    #[test]
    fn a_batch_may_wait_while_the_others_get_out_enough() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        for (others, long) in [(500, None), (498, Some(1_000))] {
            let mut depth = in_line(1_000_000, 20_000, start);
            let stuck = (0..4_000).step_by(25).zip(0..).find(|&(after, n)| {
                depth.pool.out.fetch_add(others, Ordering::Relaxed);
                depth.is_stuck(start + after * ms, 20_000 + HEAD - n)
            });
            assert_eq!(stuck.map(|(after, _)| after), long, "{others}");
        }
    }

    /// Somebody in the server's own network has it answer to many addresses,
    /// and says of one after the other where it is: each time a datagram
    /// leaves the socket, and the next batch that waits is one of these.
    #[test]
    fn a_trickle_does_not_hide_that_a_socket_is_stuck() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        // It is full of so many of so many bytes; what the others get out while
        // one of these leaves; and it is to get so many parts.
        for (many, own, others, parts, long) in [
            (24, 60, 5_000, 1, Some(800)),
            (24, 60, 0, 1, Some(1_000)),
            (24, 100, 5_000, 1, None),
            (24, 100, 5_000, SHORT, Some(800)),
            (12, 1_000, 0, 1, None),
        ] {
            let mut depth = in_line(10_000_000, 0, start);
            depth.sized = parts;
            (0..many).for_each(|_| depth.tell(own));
            let holds = 20_000 - (many * own) as i64;
            depth.pool.holds.fetch_add(holds, Ordering::Relaxed);
            let queued = many * (own + HEAD);
            let stuck = (0..4_000).step_by(25).find(|&after| {
                depth.pool.out.fetch_add(others, Ordering::Relaxed);
                if depth.is_stuck(start + after * ms, queued) {
                    return true;
                }
                depth.tell(own);
                false
            });
            assert_eq!(stuck, long, "{own} {others} {parts}");
        }
    }

    /// The last batch of a line waits when nobody is in it any more, and says
    /// what leaves the socket.
    #[test]
    fn a_socket_out_of_line_waits_for_what_the_others_put_in() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        for (drains, in_line_too, long) in [
            (0, false, Some(575)),
            (1, false, None),
            (0, true, Some(1_025)),
        ] {
            // 710 kB are 568 ms.
            let mut depth = in_line(1_250_000, 10_000, start);
            let pool = depth.pool.clone();
            let [mut quiet, mut other] = [(); 2].map(|()| Depth::of(1 << 20, pool.clone()));
            quiet.tell(700_000);
            depth.next(start, 10_000 + HEAD, false);
            depth.rest(start);
            assert!(depth.by_pool && pool.holds.load(Ordering::Relaxed) == 0);
            let stuck = (0..1_500).step_by(25).zip(0..).find(|&(after, n)| {
                if in_line_too && n == 1 {
                    other.next(start, 0, false);
                    other.tell(8_000);
                }
                pool.out
                    .fetch_add(i64::from(in_line_too), Ordering::Relaxed);
                depth.is_stuck(start + after * ms, 10_000 + HEAD - n * drains)
            });
            assert_eq!(stuck.map(|(after, _)| after), long, "{drains}");
        }
    }

    /// What the others got out while it had nothing to send, or its own buffer,
    /// says nothing about it.
    #[test]
    fn what_was_seen_before_does_not_make_a_socket_stuck() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        let mut depth = in_line(1_250_000, 10_000, start);
        let pool = depth.pool.clone();
        // Its last batch waits, while the others get a little out, and goes.
        let full = 10_000 + HEAD;
        depth.next(start, full, false);
        depth.rest(start);
        for after in (0..150).step_by(25) {
            pool.out.fetch_add(100, Ordering::Relaxed);
            assert!(!depth.is_stuck(start + after * ms, full), "{after}");
        }
        pool.out.fetch_add(10_000_000, Ordering::Relaxed);
        depth.next(start + 1_000 * ms, full, false);
        assert!(!depth.is_stuck(start + 1_000 * ms, full));
        assert!(depth.moves.is_some());
        depth.gets_its_own();
        assert!(depth.moves.is_none());
    }

    /// One batch of 64 kB takes long if the interface has become much slower:
    /// there may be such ones until all is out that was in the sockets when one
    /// of them got less than its own buffer, and while others put more in.
    #[test]
    fn a_batch_may_wait_longer_for_large_ones() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        for (out, others, long) in [
            (3, 0, 400),
            (100_000, 0, 400),
            (100_001, 0, 100),
            (100_001, 1, 400),
        ] {
            let pool = Arc::new(Pool::default());
            let [mut depth, _other] = [(); 2].map(|()| Depth::of(1 << 20, pool.clone()));
            (pool.state().best, pool.state().phase) = (100_000_000, Phase::Little);
            // It has its own buffer, and still has the next time.
            pool.state().phase = Phase::Own(start + HELD);
            depth.next(start, 0, false);
            depth.tell(100_000);
            for (phase, best, large) in [
                (Phase::Own(start + HELD), 100_000_000, 0),
                (Phase::Little, 100_000_000, 100_001),
                // Less again, but it had no more than that before.
                (Phase::Little, 50_000_000, 100_001),
            ] {
                (pool.state().phase, pool.state().best) = (phase, best);
                let before = depth.size;
                depth.next(start, 100_000 + HEAD, false);
                assert_eq!(depth.size < before, phase == Phase::Little);
                assert_eq!(pool.large.load(Ordering::Relaxed), large);
                pool.out.fetch_add(1, Ordering::Relaxed);
            }
            pool.out.store(out, Ordering::Relaxed);
            pool.others.fetch_add(others, Ordering::Relaxed);
            let stuck = (0..1_000)
                .step_by(25)
                .find(|&after| depth.is_stuck(start + after * ms, 100_000 + HEAD));
            assert_eq!(stuck, Some(long), "{out} {others}");
        }
    }

    /// While nothing leaves any of them, all that is in them counts, also what
    /// came in after the batch began to wait.
    #[test]
    fn a_batch_may_wait_for_what_came_later() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        let mut depth = in_line(1_000_000, 20_000, start);
        let full = 20_000 + HEAD;
        assert!(!depth.is_stuck(start, full));
        depth.pool.holds.fetch_add(230_000, Ordering::Relaxed);
        depth.pool.out.fetch_add(1, Ordering::Relaxed);
        for after in (25..525).step_by(25) {
            assert!(!depth.is_stuck(start + after * ms, full), "{after}");
        }
        assert!(depth.is_stuck(start + 525 * ms, full));
    }

    /// The kernel's buffer is no help for one that has as much or more.
    #[test]
    fn a_large_socket_is_not_stuck() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        for (size, stuck) in [(1 << 20, false), (2 << 20, false), ((1 << 20) - 1, true)] {
            let mut depth = in_line(1_000_000, 20_000, start);
            depth.size = size;
            let is_stuck = (0..40).any(|n| depth.is_stuck(start + n * 250 * ms, 20_000 + HEAD));
            assert_eq!(
                (is_stuck, depth.size == 1 << 20),
                (stuck, stuck || size == 1 << 20)
            );
        }
    }

    /// A socket is left alone if it would not get the buffer back it came with.
    #[test]
    fn a_socket_is_to_get_its_own_buffer_back() {
        for (own, most, may) in [
            (212_992, Some("212992\n"), true),
            (212_992, Some("106496\n"), true),
            (212_992, Some("106495\n"), false),
            (8 << 20, Some("4194304\n"), true),
            (212_992, None, true),
            (212_994, None, false),
            (212_992, Some("no number"), true),
        ] {
            assert_eq!(may_ask_for(own, most), may, "{own} {most:?}");
        }
    }

    /// What sockets put in that nobody waits for may be in the queue until
    /// those in line have got out twice what they hold, or have rested.
    #[test]
    fn what_others_put_in_is_out_once_the_queue_is() {
        let (pool, mut now) = (Pool::default(), Instant::now());
        let mut state = pool.state();
        (state.best, state.phase) = (5_000_000, Phase::Little);
        let line = |out, others| Line {
            quiet: 1,
            out,
            others,
            ..line(1, 1)
        };
        // One in line holds 20 kB.
        for (out, others, quiet) in [
            (0, 0, 0),
            (10_000, 100_000, 100_000),
            (39_999, 150_000, 150_000),
            // It is marked by now, and once that is out, all until then is.
            (40_000, 160_000, 160_000),
            (79_999, 170_000, 170_000),
            (80_000, 170_000, 10_000),
            (120_000, 170_000, 0),
            (120_000, 1_000_000, OWN_SIZE),
        ] {
            state.look(now, 0, line(out, others), None, (OWN_SIZE, 1));
            assert_eq!(state.quiet(line(out, others), OWN_SIZE), quiet, "{out}");
        }
        for (rested, quiet) in [(QUIET - Duration::from_millis(1), OWN_SIZE), (QUIET, 0)] {
            state.rests(now, 0);
            now += rested;
            state.goes_on(now, 0, 1_000_000);
            assert_eq!(state.quiet(line(0, 1_000_000), OWN_SIZE), quiet);
        }
        // It may be wrong with a look by what was in the queue when that began,
        // and by what is now.
        state.best = 1_000_000;
        for (before, after) in [(100_000, 0), (0, 100_000)] {
            state.others = (0, 0);
            state.since = Some((now, 0, LEAST, before));
            for (ms, over) in [(150, false), (220, true)] {
                let (then, gone) = (now + Duration::from_millis(ms), 1_000 * ms as i64);
                let line = line(state.marked, after);
                state.look(then, gone, line, None, (OWN_SIZE, 1));
                let next = Some((then, gone, LEAST, after as usize));
                assert_eq!(state.since == next, over, "{before} {after} {ms}");
            }
        }
    }

    /// A batch the socket did not take waits for room from then on, unless
    /// there is some.
    #[test]
    fn who_is_refused_waits_if_the_socket_holds_much() {
        use crate::common::slow;

        giong::block_on(async {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            slow::socket(Some(sock.local_addr().unwrap().port()));
            let (start, ms) = (Instant::now(), Duration::from_millis(1));
            let mut depth = Depth::less(20_000, start);
            for (after, holds, waits) in [
                (0, 10_000, None),
                (1, 10_001, Some(1)),
                (2, 10_001, Some(1)),
            ] {
                slow::says(holds);
                depth.refused(&sock, start + after * ms);
                let waits = waits.map(|w| start + w * ms);
                assert_eq!(depth.waits, waits, "{after}");
            }
            let mut own = Depth::of(20_000, Arc::default());
            own.refused(&sock, start);
            assert_eq!(own.waits, None);
            slow::socket(None);
        });
    }

    /// Only what was given up too soon is given up later the next time.
    #[test]
    fn what_is_given_up_too_soon_is_kept_for_longer() {
        let (mut now, ms) = (Instant::now(), Duration::from_millis(1));
        let pool = Pool::default();
        let mut state = pool.state();
        // The first time, it is no more than the least there is.
        (state.phase, state.best) = (Phase::Little, 1_000_000);
        let hold = |state: &mut State, now, empty: bool| {
            // This is not about the rate.
            state.since = None;
            state.look(
                now,
                0,
                line(1, 1),
                empty.then_some((now, Ran::Idle)),
                (OWN_SIZE, 1),
            );
            (state.hold / HOLD.as_millis() as u32, state.calm)
        };
        for times in [2, 4, 8, 16] {
            now += ms;
            assert_eq!(hold(&mut state, now, true), (times * ms, CALM));
        }
        now += CALM - ms;
        assert_eq!(hold(&mut state, now, false), (16 * ms, CALM));
        now += ms;
        assert_eq!(hold(&mut state, now, false), (8 * ms, CALM));
        now += ms;
        assert_eq!(hold(&mut state, now, true), (16 * ms, 2 * CALM));
        now += 2 * CALM - ms;
        assert_eq!(hold(&mut state, now, false), (16 * ms, 2 * CALM));
        now += ms;
        assert_eq!(hold(&mut state, now, false), (8 * ms, 2 * CALM));
        // It was enough for long.
        now += 2 * CALM - ms;
        assert_eq!(hold(&mut state, now, false), (8 * ms, 2 * CALM));
        state.changed = now.checked_sub(2 * CALM * SOON);
        assert_eq!(hold(&mut state, now, true), (16 * ms, CALM));
        // With twice the kernel's buffer there is no more to be had: what goes
        // out of it in 16 ms is that much from 26.6 MB a second on.
        for (best, times) in [(20_000_000, 4), (30_000_000, 4), (6_000_000, 16)] {
            (state.hold, state.best, state.changed) = (HOLD, best, None);
            let mut last = ms;
            for _ in 0..10 {
                now += ms;
                last = hold(&mut state, now, true).0;
            }
            assert_eq!(last, times * ms, "{best}");
        }
        // One with a short answer has a limit of its own, here all there is.
        (state.hold, state.best, state.changed) = (HOLD, 50_000_000, None);
        for times in [2, 4, 4, 4] {
            now += ms;
            state.since = None;
            state.look(
                now,
                0,
                line(1, SHORT),
                Some((now, Ran::Idle)),
                (OWN_SIZE, SHORT),
            );
            assert_eq!(state.hold, times * HOLD);
        }
        // One that waited before all that says nothing about it.
        (state.dry, state.hold) = (false, HOLD);
        state.changed = Some(now + ms);
        state.look(
            now + 2 * ms,
            0,
            line(1, 1),
            Some((now, Ran::Idle)),
            (OWN_SIZE, 1),
        );
        assert!(!state.dry && state.hold == HOLD);
        // What was too soon at one rate need not be at a higher one, and what
        // it held for that is less time now.
        state.best = 1_000_000;
        (state.hold, state.calm, state.lowered) = (16 * HOLD, CALM_MOST, true);
        state.rate(now, 1_200_000);
        assert_eq!((state.hold, state.calm), (16 * HOLD, CALM_MOST));
        state.rate(now, 1_600_000);
        assert_eq!((state.hold, state.calm), (10 * HOLD, CALM_MOST));
        state.rate(now, 3_200_000);
        assert_eq!((state.hold, state.calm), (5 * HOLD, CALM));
        now += ms;
        assert_eq!(hold(&mut state, now, true), (10 * ms, CALM));
    }

    /// Nor does the time count when nobody waits in line, or what goes out
    /// then: 10 MB a second is what an interface takes that is asked for more
    /// for 30 ms, again and again.
    #[test]
    fn the_rate_is_that_of_the_time_in_which_somebody_waits() {
        let (pool, mut now) = (Arc::new(Pool::default()), Instant::now());
        let mut depth = Depth::of(OWN_SIZE, pool.clone());
        for _ in 0..10 {
            depth.tell(100_000);
            depth.next(now, 100_000, false);
            for _ in 0..6 {
                now += Duration::from_millis(5);
                depth.tell(50_000);
                depth.next(now, 100_000, false);
            }
            depth.rest(now);
            now += Duration::from_millis(10);
        }
        let best = pool.state().best;
        assert!((9_900_000..10_100_000).contains(&best), "{best}");
    }

    /// Sockets that still hold much may say late what has gone out of them.
    #[test]
    fn a_look_that_may_be_wrong_changes_nothing() {
        let (pool, start) = (Pool::default(), Instant::now());
        let mut state = pool.state();
        (state.best, state.phase) = (6_250_000, Phase::Little);
        state.since = Some((start, 0, 4 * OWN_SIZE, 0));
        for (ms, percent, phase) in [
            (110, 60, Phase::Little),
            (300, 60, Phase::Little),
            (500, 70, Phase::Little),
            (1_000, 75, Phase::Little),
            (
                1_100,
                75,
                Phase::Compare {
                    less: Some(4_687_500),
                },
            ),
        ] {
            let gone = 6_250 * ms * percent / 100;
            let now = start + Duration::from_millis(ms as u64);
            state.look(now, gone, line(4, 4), None, (OWN_SIZE, 1));
            assert_eq!(state.phase, phase, "{ms} ms");
        }
        // A short answer in line gives a socket no more than its own buffer.
        let (now, gone) = (start + LOOK, 2 * OWN_SIZE as i64);
        (state.best, state.phase) = (20 * OWN_SIZE as u64, Phase::Little);
        (state.hold, state.changed) = (HOLD_MOST, Some(now));
        state.since = Some((start, 0, 0, 0));
        state.look(now, gone, line(1, SHORT), None, (OWN_SIZE, SHORT));
        assert!(state.since.is_some_and(|(at, ..)| at == now));
    }

    /// What was put in before anybody waited counts as it goes out; what went
    /// in since, once, whoever's it is.
    #[test]
    fn what_goes_out_is_counted_once() {
        let (pool, now) = (Arc::new(Pool::default()), Instant::now());
        let [mut a, mut b, mut c] = [(); 3].map(|()| Depth::of(OWN_SIZE, pool.clone()));
        a.tell(50_000);
        b.tell(50_000);
        a.next(now, 50_000 + HEAD, false);
        let before = pool.gone.load(Ordering::Relaxed);
        b.next(now, 50_000 + HEAD, false);
        c.tell(30_000);
        c.next(now, 30_000 + HEAD, false);
        // Of one that nobody waits for, too.
        Depth::of(OWN_SIZE, pool.clone()).tell(20_000);
        for d in [&mut a, &mut b, &mut c] {
            d.next(now, 0, false);
        }
        let gone = pool.gone.load(Ordering::Relaxed) - before;
        assert_eq!(gone, 150_000);
    }

    /// Downloads that wait for their peers more than for the interface are in
    /// line for short, again and again: nothing goes out in that time, and
    /// nothing comes back.
    #[test]
    fn a_batch_that_goes_in_takes_nothing_from_the_rate() {
        let (pool, mut now) = (Arc::new(Pool::default()), Instant::now());
        let mut depth = Depth::of(OWN_SIZE, pool.clone());
        let mut queued = 0;
        for _ in 0..1_000 {
            // The first has waited, and the line is empty once the last is
            // made.
            for turn in 0..4 {
                if turn > 0 {
                    depth.next(now, queued, false);
                }
                if turn == 3 {
                    depth.rest(now);
                }
                depth.tell(8_712);
                queued += 8_712 + HEAD;
            }
            now += Duration::from_millis(4);
            queued -= 4 * (8_712 + HEAD);
        }
        let gone = pool.gone.load(Ordering::Relaxed);
        let (since, before, ..) = pool.state().since.unwrap();
        assert_eq!(now - since, Duration::from_millis(4));
        assert_eq!(gone - before, 0);
        // Half of a batch is half of its bytes, and of what is beside them.
        depth.tell(8_712);
        assert_eq!(depth.still((8_712 + HEAD as i64) / 2), 4_356);
        // Not all is remembered that ever went out of a socket which was never
        // full, but as much as is in it for sure, and the last of it best.
        (0..10_000).for_each(|_| depth.tell(100));
        (0..1_000).for_each(|_| depth.tell(8_712));
        let known = KNOWN * OWN_SIZE as i64;
        assert!((known / 2..=known).contains(&depth.counts));
        let still = depth.still(95_440);
        assert!((87_000..=87_120).contains(&still), "{still}");
    }

    /// Dips of the rate that look like a queue shared with others cost the
    /// kernel's buffers for ever longer only if they are not far apart.
    #[test]
    fn a_dip_now_and_then_does_not_give_the_queue_away() {
        let pool = Pool::default();
        let (mut state, mut now) = (pool.state(), Instant::now());
        let mut dip = |after: u64| {
            now += Duration::from_secs(after);
            (state.best, state.phase) = (100_000, Phase::Little);
            // One is not enough, and neither are two with enough between.
            state.doubt = 0;
            for between in [DOUBT, DOUBT - 1] {
                state.rate(now, 50_000);
                state.rate(now, 100_000);
                assert_eq!(state.phase, Phase::Little);
                (0..between).for_each(|_| state.rate(now, 100_000));
            }
            state.rate(now, 50_000);
            state.rate(now, 100_000);
            let Phase::Own(until) = state.phase else {
                panic!("{:?}", state.phase)
            };
            let own = until - now;
            now = until;
            // The next one is once more in the same row.
            let mut again = |rate| {
                state.rate(now, rate);
                state.phase
            };
            assert_eq!(again(100_000), Phase::Little);
            assert_eq!(again(50_000), Phase::Compare { less: Some(50_000) });
            assert_eq!(again(100_000), Phase::Own(now + 2 * own.min(OWN_MOST / 2)));
            // As if that had not been.
            (state.own, state.owned) = (own, Some(until));
            own.as_secs()
        };
        assert_eq!([1; 6].map(&mut dip), [8, 16, 32, 64, 128, 128]);
        assert_eq!([3_600; 6].map(&mut dip), [64, 32, 16, 8, 8, 8]);
    }

    /// The kernel's buffer comes back when nothing has waited for a while.
    #[test]
    fn a_socket_nobody_waits_for_has_its_own_buffer_again() {
        let mut i = Interface::new(|_| 10.0 * MBIT);
        i.sender(&Arc::default(), |_| AT_ONCE);
        i.run(5.0);
        i.senders[0].left = 0.0;
        i.run(0.5);
        i.burst(0, 1_000);
        assert_eq!(i.sizes(), [LEAST]);
        i.run(1.0);
        i.burst(0, 1_000);
        assert_eq!(i.sizes(), [OWN_SIZE]);

        // It may also have more, and that is asked of the kernel.
        giong::block_on(async {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let own = Depth::new(&sock, None).most;
            if own == 0 {
                // It is left alone here, as on macOS and Windows.
                return;
            }
            let start = Instant::now();
            for size in [own / 2, own * 2] {
                let mut depth = Depth::of(own, Arc::default());
                (depth.size, depth.by_pool, depth.at) = (size, true, Some(start));
                resize(&sock, size);
                depth.quiet(&sock, start + QUIET - Duration::from_millis(1));
                assert_eq!(depth.size, size);
                depth.fresh = true;
                depth.quiet(&sock, start + QUIET);
                assert_eq!((depth.size, depth.fresh), (own, false));
                assert_eq!(sock.send_buffer_size().unwrap(), own);
                // That is asked for once.
                resize(&sock, own / 2);
                depth.quiet(&sock, start + QUIET);
                assert_eq!(sock.send_buffer_size().unwrap(), own / 2);
            }
        });
    }

    /// Four times as much for a short answer is no more than the kernel's
    /// buffer, or four times the limit, and that is twice that buffer at most.
    #[test]
    fn what_a_socket_is_to_have_depends_on_what_waits_there() {
        for (size, limit, plain, short) in [
            (usize::MAX, 0, 1_000, 1_000),
            (100, 0, 100, 400),
            (400, 0, 400, 1_000),
            (1_500, 0, 1_000, 1_000),
            (400, 300, 400, 1_200),
            (400, 450, 400, 1_600),
            (1_500, 450, 1_000, 1_800),
            (1_500, 1_200, 1_200, 2_000),
            (3_000, 3_000, 2_000, 2_000),
        ] {
            let mut depth = Depth::of(1_000, Arc::default());
            depth.pool.size.store(size, Ordering::Relaxed);
            depth.pool.limit.store(limit, Ordering::Relaxed);
            for (sized, wants) in [(1, plain), (SHORT, short)] {
                depth.sized = sized;
                let by_pool = size != usize::MAX;
                assert_eq!(depth.wants(), (wants, by_pool), "{size} {limit} {sized}");
            }
        }
    }

    /// One that goes away while its connections wait is not waited for.
    #[test]
    fn a_socket_that_is_closed_leaves_the_pool() {
        let pool = Arc::default();
        let mut i = Interface::new(|_| 50.0 * MBIT);
        (0..2).for_each(|_| i.sender(&pool, |_| AT_ONCE));
        i.run(2.0);
        assert_eq!(pool.socks.load(Ordering::Relaxed), 2);
        i.senders.clear();
        assert_eq!(pool.socks.load(Ordering::Relaxed), 0);
        assert!(pool.state().rests.is_some());
    }
}
