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
//! enough for all. And if less goes out than did with the kernel's buffers,
//! by a fifth or more, they get those back for as long as that is so.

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
/// It is never longer than this: long before, the sockets have the kernel's
/// buffers back, or [`MORE`] than those.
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
/// How long the kernel's buffers stay once more has gone out with them. Twice
/// as long if that is found again soon after, and at most `OWN_MOST`.
const OWN: Duration = Duration::from_secs(8);
const OWN_MOST: Duration = Duration::from_secs(128);
/// Less goes out without them, and more again with them: that may have been a
/// pause of whoever sends or receives. It has to be so twice, with fewer looks
/// than this between at the rate that find nothing wrong.
const DOUBT: u32 = 4;
/// How many times as long as that is soon.
const SOON: u32 = 8;
/// A batch that waits this long, and longer than the kernel's buffers would
/// take to go out, waits for more than the interface: datagrams for a machine
/// that no longer answers in its own network stay in the socket until the
/// kernel gives it up, after 3 s, and half of a small buffer is soon full of
/// them. It counts as waiting only for as long as the worker is there to see
/// it, every `OFTEN`: the machine may have stood still.
const LONG: Duration = Duration::from_millis(100);
const OFTEN: Duration = Duration::from_millis(25);
/// A socket nothing has waited for this long has the kernel's buffer.
const QUIET: Duration = Duration::from_secs(1);
/// What went in is remembered for as many times what a socket holds, at least
/// half of that: it holds no more than `MORE` times that and one batch.
const KNOWN: i64 = 8;

/// What the sockets bound to one address share.
pub(crate) struct Pool {
    /// What each is to hold, `usize::MAX` for what its own buffer does; one
    /// with a short answer to send, [`SHORT`] times that.
    size: AtomicUsize,
    /// It gets no more than its own buffer by that, or than this, if that is
    /// more, the same [`SHORT`] times; and never `MORE` times its own.
    limit: AtomicUsize,
    /// Sockets whose connections wait in line, and the same with [`SHORT`]
    /// for each that has a short answer.
    socks: AtomicUsize,
    parts: AtomicUsize,
    /// Bytes that went into the sockets while there were any, without those
    /// that are still in one of these.
    gone: AtomicI64,
    state: Mutex<State>,
}

struct State {
    /// Since when no connection waits in line.
    rests: Option<Instant>,
    /// When this look at the rate began, what was gone by then, and what the
    /// sockets held at most.
    since: Option<(Instant, i64, usize)>,
    /// Bytes a second that went out with the kernel's buffers; 0 before the
    /// first look.
    best: u64,
    hold: Duration,
    /// When that changed, whether it became less, and how long it stays if no
    /// socket is found empty.
    changed: Option<Instant>,
    lowered: bool,
    calm: Duration,
    /// Whether a socket was found empty since they held as little as can be.
    dry: bool,
    phase: Phase,
    /// How many looks have to find nothing wrong until one may again.
    doubt: u32,
    /// How long the kernel's buffers stayed the last time they were better,
    /// and until when.
    own: Duration,
    owned: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// The kernel's buffers, to see what goes out with them. If less did
    /// without, that is it.
    Compare { less: Option<u64> },
    /// The kernel's buffers, until then.
    Own(Instant),
    /// As little as is enough.
    Little,
}

impl Default for Pool {
    fn default() -> Pool {
        Pool {
            size: AtomicUsize::new(usize::MAX),
            limit: AtomicUsize::new(0),
            socks: AtomicUsize::new(0),
            parts: AtomicUsize::new(0),
            gone: AtomicI64::new(0),
            state: Mutex::new(State {
                rests: None,
                since: None,
                best: 0,
                hold: HOLD,
                changed: None,
                lowered: false,
                calm: CALM,
                dry: false,
                phase: Phase::Compare { less: None },
                doubt: 0,
                own: OWN,
                owned: None,
            }),
        }
    }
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
    /// Since when a batch waits for room, and how often that was seen.
    waits: Option<(Instant, u32)>,
    /// There was room again for a batch that waited since then, and nothing
    /// was left in the socket. That says nothing the first time after its
    /// buffer became smaller: what it held then went in by larger batches,
    /// and the last goes out as a whole.
    empty: Option<Instant>,
    fresh: bool,
    /// Bytes the pool counts as gone though the socket may still hold them.
    told: i64,
    /// Bytes that are still in the socket, and what the kernel counts for
    /// them: when it was last asked, and what went in since.
    holds: i64,
    counts: i64,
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

    fn of(most: usize, pool: Arc<Pool>) -> Depth {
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
            empty: None,
            fresh: false,
            told: 0,
            holds: 0,
            counts: 0,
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
        let first = self.by_pool && self.waits.is_none();
        if first && 2 * queued(sock) > self.size {
            self.waits = Some((now, 0));
        }
    }

    /// A batch waits for room in the socket. Returns after how long to say
    /// so again if it still does.
    pub(crate) fn waits(&mut self, sock: &UdpSocket, now: Instant) -> Option<Duration> {
        if !self.by_pool {
            return None;
        }
        if self.is_stuck(now) {
            // The kernel says at once that there is room.
            resize(sock, self.most);
            return None;
        }
        Some(OFTEN)
    }

    fn is_stuck(&mut self, now: Instant) -> bool {
        let (since, seen) = self.waits.get_or_insert((now, 0));
        let waited = (OFTEN * *seen).min(now.saturating_duration_since(*since));
        *seen += 1;
        // Its own buffer is to be more room than it has.
        if self.size >= self.most || waited < LONG {
            return false;
        }
        let mut state = self.pool.state();
        let most = self.pool.socks.load(Ordering::Relaxed).max(1) * self.most;
        if waited.as_secs_f64() * (state.best as f64) < most as f64 {
            return false;
        }
        state.more(now, *since, HOLD_MOST);
        drop(state);
        self.gets_its_own();
        true
    }

    fn gets_its_own(&mut self) {
        (self.size, self.by_pool, self.fresh) = (self.most, false, false);
    }

    /// The socket took a batch of `bytes` in so many `datagrams`.
    pub(crate) fn took(&mut self, sock: &UdpSocket, bytes: usize, datagrams: usize) {
        self.tell(bytes);
        if let Some((since, _)) = self.waits.take().filter(|_| self.by_pool) {
            self.found(queued(sock), bytes + datagrams * BESIDE, since);
        }
    }

    fn tell(&mut self, bytes: usize) {
        self.holds += bytes as i64;
        self.counts += (bytes + HEAD) as i64;
        if self.counts > KNOWN * self.most as i64 {
            (self.holds, self.counts) = (self.holds / 2, self.counts / 2);
        }
        if self.pool.socks.load(Ordering::Relaxed) > 0 {
            self.pool.gone.fetch_add(bytes as i64, Ordering::Relaxed);
            self.told += bytes as i64;
        } else {
            self.told = 0;
        }
    }

    /// There was room again, and the socket holds `queued` with the batch
    /// that waited for it `since` then, which counts for `batch` at most.
    fn found(&mut self, queued: usize, batch: usize, since: Instant) {
        if queued <= batch && !std::mem::take(&mut self.fresh) {
            self.empty = Some(since);
        }
    }

    /// Nobody waits in line any more.
    pub(crate) fn rest(&mut self, now: Instant) {
        if let Some(queued) = self.queued.take() {
            self.at = Some(now);
            let mut state = self.pool.state();
            // It goes out by itself.
            self.pool.gone.fetch_add(queued, Ordering::Relaxed);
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
            self.holds = self.holds * queued / self.counts;
        }
        self.counts = queued;
        self.holds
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
                let mut state = pool.state();
                pool.parts.fetch_add(more, Ordering::Relaxed);
                if pool.socks.fetch_add(1, Ordering::Relaxed) == 0 {
                    pool.gone.fetch_sub(held, Ordering::Relaxed);
                    state.goes_on(now, held);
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
                pool.gone.fetch_add(before - held, Ordering::Relaxed);
                // If another socket is at it, that one decides.
                pool.state.try_lock().ok()
            }
        };
        if let Some(mut state) = state {
            let gone = pool.gone.load(Ordering::Relaxed);
            let socks = pool.socks.load(Ordering::Relaxed);
            let parts = pool.parts.load(Ordering::Relaxed);
            let own = (self.most, self.sized);
            let (size, limit) = state.look(now, gone, (socks, parts), self.empty, own);
            pool.size.store(size, Ordering::Relaxed);
            pool.limit.store(limit, Ordering::Relaxed);
        }
        let (size, by_pool) = self.wants();
        self.by_pool = by_pool;
        let before = std::mem::replace(&mut self.size, size);
        self.fresh |= size < before;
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
    // As both are where nobody has set them.
    bytes <= 212_992
        || std::fs::read_to_string("/proc/sys/net/core/wmem_max").is_ok_and(|most| {
            most.trim()
                .parse()
                .is_ok_and(|most: usize| bytes / 2 <= most)
        })
}

impl Pool {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl State {
    /// No connection waits in line any more. The time does not count from
    /// here on, and neither do the `queued` bytes that still go out.
    fn rests(&mut self, now: Instant, queued: i64) {
        self.rests = Some(now);
        if let Some((_, gone, _)) = &mut self.since {
            *gone += queued;
        }
    }

    /// One does again, and its socket holds `queued` bytes.
    fn goes_on(&mut self, now: Instant, queued: i64) {
        let rested = self.rests.take().map(|t| now.saturating_duration_since(t));
        if let (Some(rested), Some((since, gone, _))) = (rested, &mut self.since) {
            *since += rested;
            *gone -= queued;
        }
    }

    /// What [`Pool::size`] and [`Pool::limit`] are to be. `gone` bytes have
    /// gone out by now, `empty` says a socket had nothing left, and since when
    /// a batch waited for room in it; `most` is its own buffer, and it counts
    /// for so many parts, `sized`.
    fn look(
        &mut self,
        now: Instant,
        gone: i64,
        (socks, parts): (usize, usize),
        empty: Option<Instant>,
        (most, sized): (usize, usize),
    ) -> (usize, usize) {
        if let Some(since) = empty {
            // What it cannot get would only have the others hold more.
            let limit = up_to(self.share(HOLD_MORE, parts), sized, most);
            if self.size(parts).saturating_mul(sized) < limit {
                self.dry |= self.more(now, since, self.hold * 2);
            }
        }
        if self.hold > HOLD && self.after(now) >= self.calm {
            self.hold /= 2;
            self.dry &= self.hold > HOLD;
            (self.changed, self.lowered) = (Some(now), true);
        }
        // Not what they get beyond their own buffers: that is out in 16 ms.
        let holds = parts.saturating_mul(self.size(parts)).min(socks * most);
        let (since, before, held) = *self.since.get_or_insert((now, gone, holds));
        let took = now.saturating_duration_since(since);
        let (secs, bytes) = (took.as_secs_f64(), (gone - before) as f64);
        let usual = match self.phase {
            Phase::Little => self.best as f64 * secs,
            _ => 0.0,
        };
        // A socket says only at its next turn what went out of it: what they
        // all hold is how wrong this may be.
        let enough = |times| bytes.max(usual) >= (times * held.max(holds)) as f64;
        if took >= LOOK && enough(2) {
            let rate = (bytes / secs) as u64;
            if !self.is_new(rate) || took >= 4 * LOOK && enough(8) {
                self.since = Some((now, gone, holds));
                self.rate(now, rate);
            }
        }
        (self.size(parts), self.limit(parts))
    }

    /// How long ago what they hold changed.
    fn after(&self, now: Instant) -> Duration {
        let long = |t| now.saturating_duration_since(t);
        self.changed.map_or(Duration::MAX, long)
    }

    /// It was too little for a batch that waited `since` then: they `hold`
    /// this much from now on. If they had held more not long before, that was
    /// given up too soon. One that waited before the last change says nothing
    /// about it: all of them run empty at once, or are stuck, when the machine
    /// or the interface stands still for a while. Returns whether it did.
    fn more(&mut self, now: Instant, since: Instant, hold: Duration) -> bool {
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
        self.hold = hold.min(HOLD_MOST);
        self.changed = Some(now);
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
                    self.best = rate;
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

    /// Senders whose datagrams leave through one interface, in order.
    struct Interface {
        start: Instant,
        now: f64,
        rate: Box<dyn Fn(f64) -> f64>,
        /// The kernel hears only every so many seconds what has gone out,
        /// and of a batch as a whole or a datagram at a time.
        hears: f64,
        whole: bool,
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
                    s.depth.is_stuck(now);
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
                    let since = s.depth.waits.take();
                    if let Some((since, _)) = since.filter(|_| s.depth.by_pool) {
                        let counts = batch + batch.div_ceil(DATAGRAM) * BESIDE;
                        s.depth.found(s.queued, counts, since);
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
                        let batch = batch.min(BATCH).min(s.left as usize).max(1);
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
            for mbit in [10.0, 50.0, 200.0, 1_000.0] {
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
                .look(now, gone, (4, parts), None, (OWN_SIZE, SHORT));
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
        for late in [1e-3, 3e-3, 8e-3, 30e-3] {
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
        assert!(
            i.sizes().iter().all(|s| *s < OWN_SIZE / 2),
            "{:?}",
            i.sizes()
        );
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
        for (n, short, mbit, late, more) in [
            (1, false, 200.0, 6e-3, 1.15),
            (1, true, 200.0, 6e-3, 1.15),
            (1, false, 400.0, 3e-3, 1.15),
            (2, false, 800.0, 6e-3, 1.15),
            (2, true, 800.0, 6e-3, 1.15),
            // It has enough.
            (1, false, 200.0, 1e-3, 0.99),
            (1, false, 50.0, 20e-3, 0.99),
        ] {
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
        // Not for longer than it is needed, also where the least they hold
        // would be more than that.
        let mut i = Interface::new(|_| 1_000.0 * MBIT);
        i.sender(&Arc::default(), |t| if t < 5.0 { 2e-3 } else { AT_ONCE });
        i.run(5.0);
        assert_eq!(i.sizes(), [2 * OWN_SIZE]);
        i.run(30.0);
        assert_eq!(i.sizes(), [OWN_SIZE]);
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
    /// 3 s: the others are not held up by that.
    #[test]
    fn what_the_kernel_keeps_does_not_block_a_small_buffer() {
        for mbit in [10.0, 50.0, 100.0] {
            let mut i = Interface::new(move |_| mbit * MBIT);
            i.sender(&Arc::default(), |_| AT_ONCE);
            i.run(30.0);
            let kept = i.sizes()[0] / 2;
            assert!(kept < 4 * LEAST, "{kept}");
            i.senders[0].queued += kept;
            let got = i.run(3.0)[0] / MBIT;
            assert!(got > 0.93 * mbit, "{got} of {mbit}");
            i.senders[0].queued -= kept;
            i.run(20.0);
            assert!(i.sizes()[0] < 3 * kept, "{mbit}: {:?}", i.sizes());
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
            for _ in 0..400 {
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
            two[i].found(queued, 5_000, at(since));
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

    /// Not every wait is for what the kernel keeps.
    #[test]
    fn a_batch_may_wait_for_as_long_as_a_full_buffer_takes() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        // 1 MiB at 1 GiB a second, and at 4 MiB.
        for (best, long) in [(1 << 30, 100), (4 << 20, 250)] {
            let mut depth = Depth::less(20_000, start);
            depth.pool.state().best = best;
            for after in (0..long).step_by(25) {
                assert!(!depth.is_stuck(start + after * ms), "{best} {after}");
            }
            assert!(depth.is_stuck(start + long * ms), "{best}");
            assert_eq!((depth.size, depth.by_pool), (1 << 20, false));
            // All get the kernel's buffers for now, and that says nothing
            // about smaller ones. More they get only if one was found empty,
            // and so much is not made less.
            let soon = start + long * ms;
            for (phase, dry, size) in [
                (Phase::Little, false, 1 << 20),
                (Phase::Own(start + SOON * OWN), true, 1 << 20),
                (Phase::Little, true, 2 << 20),
            ] {
                let mut state = depth.pool.state();
                (state.phase, state.dry) = (phase, dry);
                drop(state);
                depth.next(soon, 0, false);
                if best == 1 << 30 {
                    assert_eq!(depth.size, size);
                    for after in (0..4 * long).step_by(25) {
                        assert!(!depth.is_stuck(soon + after * ms));
                    }
                    assert_eq!(depth.size, size);
                }
            }
            // The machine stood still, and not the interface alone.
            let mut depth = Depth::less(20_000, start);
            depth.pool.state().best = best;
            assert!(!depth.is_stuck(start));
            assert!(!depth.is_stuck(start + 400 * ms), "{best}");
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
                assert_eq!(depth.waits, waits.map(|w| (start + w * ms, 0)), "{after}");
            }
            let mut own = Depth::of(20_000, Arc::default());
            own.refused(&sock, start);
            assert_eq!(own.waits, None);
            slow::socket(None);
        });
    }

    /// One pause of the interface has all of them stuck: each gets its own
    /// buffer, and that was one time that they held too little.
    #[test]
    fn sockets_that_are_stuck_together_count_once() {
        let (start, ms) = (Instant::now(), Duration::from_millis(1));
        let pool = Arc::<Pool>::default();
        // They held more until just now.
        let mut state = pool.state();
        (state.best, state.changed, state.lowered) = (1 << 30, Some(start), true);
        drop(state);
        let sender = |_| {
            let mut depth = Depth::of(1 << 20, pool.clone());
            (depth.size, depth.by_pool) = (20_000, true);
            depth.waits = Some((start + ms, 8));
            depth
        };
        for (i, mut depth) in (0..8).map(sender).enumerate().collect::<Vec<_>>() {
            assert!(depth.is_stuck(start + 200 * ms));
            assert_eq!(depth.size, 1 << 20);
            if i == 4 {
                // Nor do those that were stuck before they held less again.
                let mut state = pool.state();
                (state.changed, state.lowered) = (Some(start + 199 * ms), true);
            }
        }
        let state = pool.state();
        assert_eq!((state.hold, state.calm), (HOLD_MOST, 2 * CALM));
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
            state.look(now, 0, (1, 1), empty.then_some(now), (OWN_SIZE, 1));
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
            state.look(now, 0, (1, SHORT), Some(now), (OWN_SIZE, SHORT));
            assert_eq!(state.hold, times * HOLD);
        }
        // One that waited before all that says nothing about it.
        (state.dry, state.hold) = (false, HOLD);
        state.changed = Some(now + ms);
        state.look(now + 2 * ms, 0, (1, 1), Some(now), (OWN_SIZE, 1));
        assert!(!state.dry && state.hold == HOLD);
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
        state.since = Some((start, 0, 4 * OWN_SIZE));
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
            state.look(now, gone, (4, 4), None, (OWN_SIZE, 1));
            assert_eq!(state.phase, phase, "{ms} ms");
        }
        // A short answer in line gives a socket no more than its own buffer.
        let (now, gone) = (start + LOOK, 2 * OWN_SIZE as i64);
        (state.best, state.phase) = (20 * OWN_SIZE as u64, Phase::Little);
        (state.hold, state.changed) = (HOLD_MOST, Some(now));
        state.since = Some((start, 0, 0));
        state.look(now, gone, (1, SHORT), None, (OWN_SIZE, SHORT));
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
        let (since, before, _) = pool.state().since.unwrap();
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
