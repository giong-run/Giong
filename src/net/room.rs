//! Waiting for room at the receiver of a Unix datagram.
//!
//! A message for a Unix datagram socket goes straight into the receiver's
//! queue. Two things can refuse it for now: that queue is at its limit
//! (`net.unix.max_dgram_qlen`), or the sender's own buffer is used up by
//! messages of its that nobody has read yet. Neither driver may wait inside
//! the send for that to change:
//!
//! - Linux takes the bytes out of a message before it looks at the
//!   receiver's queue, and io_uring then waits and tries the same message
//!   again: what is left of it, an empty one, is sent, and the send
//!   completes with 0 (a plain `send` from Linux 6.10 on, the others on all
//!   kernels with the ring).
//! - A socket that is not connected to the receiver is "writable" however
//!   full that is, and each refused try frees its copy of the message,
//!   which epoll reports as the next "writable": the send was tried again
//!   without a pause, on a whole CPU, until there was room.
//!
//! So a datagram is sent with `MSG_DONTWAIT`, each try as an operation of
//! its own, and between two tries the sender waits here. For a connected
//! socket, "writable" takes the receiver's queue into account. For an
//! address, a second socket is connected to it, which sends nothing: its
//! "writable" says when the receiver has room.
//!
//! "Writable" may also come too late, or never, though a try would get
//! through: a socket whose unread messages take more than a quarter of its
//! buffer is not writable, whoever holds them, and the second socket goes on
//! watching a receiver whose name has gone to another one. So no wait goes on
//! without a try for longer than a pause, which doubles from a millisecond to
//! a second.
//!
//! While the sender's own buffer is used up, that is what a message waits
//! for, whatever its receiver: the sending socket tells by itself.
//!
//! The messages of a socket that wait for the same thing stand in line,
//! and only the first listens to the kernel: room for one message makes one
//! try, however many wait. (On io_uring they would not even come to rest: a
//! try that finds no room reports "writable" to all that listen to its
//! socket.) The pauses hold for the others too, so a send that nobody polls
//! any more does not hold up those behind it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::panic::AssertUnwindSafe;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::fds::Peer;
use super::UnixDatagram;
use crate::companion::kept_waker;
use crate::driver::Io;
use crate::op::{writable, Op};
use crate::sys::socket::SockRef;

/// The first pause between two tries of a message that finds no room.
const FIRST_PAUSE: Duration = Duration::from_millis(1);
/// The longest one: they double up to it.
const LONGEST_PAUSE: Duration = Duration::from_secs(1);
/// The longest one where nothing can tell when there is room.
const LONGEST_BLIND_PAUSE: Duration = Duration::from_millis(32);

/// What a message waits for.
#[derive(Clone, Copy)]
enum Goal<'a> {
    /// Room at the peer that the sending socket is connected to.
    Peer,
    /// Room in the buffer of the sending socket, for a message to an address:
    /// while that is used up, nothing gets through to anybody.
    Buffer,
    /// Room at the receiver with this address.
    Receiver(&'a Peer),
}

/// Says when there is room, to the messages of one socket that wait for it.
struct Lookout {
    watches: Watched,
    line: Line,
}

/// The [`Goal`] of those who wait with a [`Lookout`]. The sending socket
/// tells of the first two by itself.
// Each is in an allocation of its own already, and few exist at a time.
#[allow(clippy::large_enum_variant)]
enum Watched {
    Peer,
    Buffer,
    /// The address of a receiver, and a socket that is connected to it.
    Receiver(Peer, UnixDatagram),
}

/// The lookouts of a socket that sends: one for each receiver that messages
/// wait for, and the last one that was needed, since whoever had to wait for
/// a receiver often has to again with the next message. That one is closed by
/// the next message that finds room at once.
#[derive(Default)]
pub(super) struct Lookouts(AssertUnwindSafe<RefCell<Vec<Rc<Lookout>>>>);

/// The waits of one message for room.
struct Room<'a> {
    /// The socket that sends.
    fd: RawFd,
    lookouts: &'a Lookouts,
    /// Where to, if not to the peer that it is connected to.
    to: Option<&'a Peer>,
    /// The lookout, and the message's place in its line.
    lookout: Option<(Rc<Lookout>, u64)>,
    /// The receiver has had its turn (see `wait`).
    turn: bool,
    /// The lookout may watch a receiver that no longer has the address.
    doubt: bool,
    /// How many times in a row there was room, yet the next try found none.
    misled: u32,
    pause: Duration,
    sent: bool,
}

/// Goes on with a message that found no room: waits, and tries again, until it
/// is sent or fails. Returns the last result, and `data`.
///
/// Apart from the first try, and in a box, so that a message that finds room
/// does not pay for this.
///
/// # Safety
///
/// `io` sends from `fd`, without waiting for room (`MSG_DONTWAIT`), and what
/// it points at belongs to `data`, as for [`Op::new`].
#[cold]
pub(super) unsafe fn send<'a, T: 'static>(
    fd: RawFd,
    lookouts: &'a Lookouts,
    to: Option<&'a Peer>,
    io: Io,
    mut data: T,
) -> Pin<Box<dyn Future<Output = (i32, T)> + 'a>> {
    Box::pin(async move {
        let mut room = Room::new(fd, lookouts, to);
        loop {
            if let Err(res) = room.wait().await {
                return (res, data);
            }
            // An operation of another type than the first try's, whose code
            // the compiler then puts in line there, with its only user.
            // SAFETY: the caller's promise; each try is over before the next
            // one begins.
            let (res, _, (back,)) = unsafe { Op::new(io, (data,)) }.await;
            data = back;
            if res != -libc::EAGAIN {
                room.sent = res >= 0;
                return (res, data);
            }
        }
    })
}

impl<'a> Room<'a> {
    fn new(fd: RawFd, lookouts: &'a Lookouts, to: Option<&'a Peer>) -> Self {
        Self {
            fd,
            lookouts,
            to,
            lookout: None,
            turn: false,
            doubt: false,
            misled: 0,
            pause: FIRST_PAUSE,
            sent: false,
        }
    }

    /// Waits after a send that got `EAGAIN` until it is worth another try.
    /// `-errno` if that fails.
    ///
    /// Cancel safe: it sends nothing.
    async fn wait(&mut self) -> Result<(), i32> {
        if self.lookout.is_none() {
            let mut goal = self.to.map_or(Goal::Peer, Goal::Receiver);
            let mut lookout = self.lookouts.find(goal);
            if lookout.is_none() {
                if self.to.is_some() {
                    if !self.turn {
                        // The receiver may be a task of this worker, or about
                        // to read: it gets a turn before a second socket is
                        // made.
                        self.turn = true;
                        crate::yield_now().await;
                        return Ok(());
                    }
                    if is_used_up(self.fd) {
                        goal = Goal::Buffer;
                    }
                }
                lookout = self.lookouts.find(goal).or_else(|| self.lookouts.add(goal));
            }
            self.lookout = lookout.map(|lookout| {
                let place = lookout.line.join();
                (lookout, place)
            });
        }
        let Some((lookout, place)) = self.lookout.clone() else {
            // No descriptor left, a sandbox, or a receiver that is connected
            // to another socket: the next try may say so. (One that is
            // connected to this very socket has no limit for it but the
            // buffer.)
            self.blind_pause().await;
            return Ok(());
        };
        if !lookout.line.is_first(place) {
            let first = poll_fn(|cx| lookout.line.poll_first(place, cx));
            self.at_most_a_pause(first).await;
            return Ok(());
        }
        if self.doubt {
            self.doubt = false;
            if !lookout.connect() {
                self.lookouts.remove(&lookout);
                self.leave();
                return Ok(());
            }
        }
        let receiver = match &lookout.watches {
            Watched::Receiver(_, receiver) => receiver.as_raw_fd(),
            Watched::Buffer if !is_used_up(self.fd) => {
                // It is the receiver that has no room now.
                self.leave();
                return Ok(());
            }
            Watched::Buffer => return self.listen_for_buffer().await,
            Watched::Peer => {
                let fd = self.fd;
                return self.listen(fd, || is_writable(fd)).await.map(drop);
            }
        };
        if !is_writable(receiver) {
            match self.listen(receiver, || is_writable(receiver)).await {
                Ok(said) => self.doubt = !said,
                Err(_) => {
                    // The kernel is out of memory, or watches no more sockets
                    // for this user: nothing that the message is refused for.
                    self.lookouts.remove(&lookout);
                    self.leave();
                    self.blind_pause().await;
                }
            }
            return Ok(());
        }
        if is_used_up(self.fd) {
            return self.listen_for_buffer().await;
        }
        // There is room by now, or another sender was faster; or the lookout
        // watches a receiver that is gone, and the next one is full.
        self.doubt = self.misled > 0;
        if !self.rest_if_misled().await {
            crate::yield_now().await;
        }
        Ok(())
    }

    /// Counts that there was room at once, yet the last try found none. From
    /// the third time in a row on, lets a pause go by: `true` then.
    async fn rest_if_misled(&mut self) -> bool {
        self.misled += 1;
        if self.misled <= 2 {
            return false;
        }
        crate::time::sleep(self.pause).await;
        self.pause = longer(self.pause);
        true
    }

    /// Lets a pause go by where nothing can tell when there is room.
    async fn blind_pause(&mut self) {
        crate::time::sleep(self.pause.min(LONGEST_BLIND_PAUSE)).await;
        self.pause = longer(self.pause);
    }

    /// Waits for room in the buffer of the sending socket. That it is not used
    /// up any more is enough: a socket that is connected as well is "writable"
    /// only if its peer has room too, which this message does not go to.
    async fn listen_for_buffer(&mut self) -> Result<(), i32> {
        let fd = self.fd;
        self.listen(fd, || !is_used_up(fd)).await.map(drop)
    }

    /// Waits until the kernel says that `fd` is writable and there `is_room`,
    /// but for no longer than the pause. `false` if that is over.
    async fn listen(&mut self, fd: RawFd, is_room: impl Fn() -> bool) -> Result<bool, i32> {
        let mut polls = 0;
        let mut said_so = pin!(async {
            let gone = i32::from(libc::POLLERR | libc::POLLHUP);
            loop {
                let res = writable(fd).await;
                // The epoll driver has looked, and says 0. The ring passes on
                // what woke it, which a refused try of another owner of this
                // socket does as well. If that made a try here, which would
                // wake the other one, neither would ever rest. But it says of
                // a socket that is shut down so each time: the next try ends
                // that.
                if res <= 0 || res & gone != 0 || is_room() {
                    return res;
                }
            }
        });
        let event = poll_fn(|cx| {
            polls += 1;
            said_so.as_mut().poll(cx)
        });
        let pause = self.pause;
        let said = self.at_most_a_pause(event).await;
        if polls > 1 || said.is_none() {
            self.misled = 0;
        }
        match said {
            Some(res) if res < 0 => {
                // No news of room: the pauses go on growing.
                self.pause = pause;
                Err(res)
            }
            Some(_) if polls == 1 => {
                // It was writable from the start. On Linux another sender was
                // faster then; gVisor calls a socket writable that has no room
                // for a large message.
                self.pause = pause;
                self.rest_if_misled().await;
                Ok(true)
            }
            said => Ok(said.is_some()),
        }
    }

    /// Waits for `event`, but for no longer than the pause: `None` then, and
    /// the next pause is longer.
    async fn at_most_a_pause<T>(&mut self, event: impl Future<Output = T>) -> Option<T> {
        let mut event = pin!(event);
        let mut pause = pin!(crate::time::sleep(self.pause));
        // The pause comes first: whatever `event` does, it ends.
        let came = poll_fn(|cx| {
            if pause.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            event.as_mut().poll(cx).map(Some)
        });
        let came = came.await;
        self.pause = match came {
            Some(_) => FIRST_PAUSE,
            None => longer(self.pause),
        };
        came
    }

    /// Leaves the line, and returns the lookout.
    fn leave(&mut self) -> Option<Rc<Lookout>> {
        let (lookout, place) = self.lookout.take()?;
        lookout.line.leave(place);
        Some(lookout)
    }
}

impl Drop for Room<'_> {
    fn drop(&mut self) {
        // The next message may need the lookout again: held while the others
        // are closed, it stays.
        let last = self.leave().filter(|_| self.sent);
        self.lookouts.close_idle();
        drop(last);
    }
}

fn longer(pause: Duration) -> Duration {
    (pause * 2).min(LONGEST_PAUSE)
}

impl Lookouts {
    fn find(&self, goal: Goal<'_>) -> Option<Rc<Lookout>> {
        let all = self.0.borrow();
        all.iter().find(|l| l.watches.is(goal)).cloned()
    }

    /// Makes a lookout for `goal`. `None` if that is not possible.
    fn add(&self, goal: Goal<'_>) -> Option<Rc<Lookout>> {
        let watches = match goal {
            Goal::Peer => Watched::Peer,
            Goal::Buffer => Watched::Buffer,
            Goal::Receiver(to) => Watched::Receiver(to.clone(), connected_to(to)?),
        };
        let line = Line::default();
        let lookout = Rc::new(Lookout { watches, line });
        self.0.borrow_mut().push(lookout.clone());
        Some(lookout)
    }

    fn remove(&self, lookout: &Rc<Lookout>) {
        let mut all = self.0.borrow_mut();
        if let Some(at) = all.iter().position(|l| Rc::ptr_eq(l, lookout)) {
            // The caller has it too, so nothing is closed in here.
            all.swap_remove(at);
        }
    }

    /// Closes the lookouts that no message waits with. For a message that
    /// found room at once, too.
    #[inline]
    pub(super) fn close_idle(&self) {
        if !self.0.borrow().is_empty() {
            self.close_idle_ones();
        }
    }

    #[cold]
    fn close_idle_ones(&self) {
        let mut idle = Vec::new();
        let mut all = self.0.borrow_mut();
        let mut at = 0;
        while at < all.len() {
            if Rc::strong_count(&all[at]) == 1 {
                idle.push(all.swap_remove(at));
            } else {
                at += 1;
            }
        }
        // Closed after the list is free again: closing one may drop what
        // other operations left, which can be the application's.
        drop(all);
        drop(idle);
    }
}

impl Lookout {
    /// Connects its socket to whoever has the address now. `false` if that
    /// fails.
    fn connect(&self) -> bool {
        match &self.watches {
            Watched::Receiver(to, socket) => can_watch(socket.sock().connect(to.addr()).is_ok()),
            Watched::Peer | Watched::Buffer => true,
        }
    }
}

impl Watched {
    fn is(&self, goal: Goal<'_>) -> bool {
        match (self, goal) {
            (Self::Peer, Goal::Peer) | (Self::Buffer, Goal::Buffer) => true,
            (Self::Receiver(at, _), Goal::Receiver(to)) => at.is(to),
            _ => false,
        }
    }
}

/// A new socket that is connected to `to`. `None` if that is not possible.
fn connected_to(to: &Peer) -> Option<UnixDatagram> {
    let socket = UnixDatagram::unbound().ok();
    let connected = |socket: &UnixDatagram| socket.sock().connect(to.addr()).is_ok();
    // One answer for both steps, also when there was no socket to connect: a
    // replay takes the same way.
    let can = can_watch(socket.as_ref().is_some_and(connected));
    socket.filter(|_| can)
}

/// Whether a receiver can be watched: the kernel's word, for a replay the
/// recorded one.
fn can_watch(connected: bool) -> bool {
    #[cfg(feature = "unstable-record")]
    let connected = crate::record::flag(crate::record::FLAG_LOOKOUT, connected);
    connected
}

/// The messages that wait for the same room, in the order in which they
/// began to.
#[derive(Default)]
struct Line {
    /// The places, in ascending order, with the waker of whoever waits to be
    /// the first.
    places: RefCell<VecDeque<(u64, Option<Waker>)>>,
    next: Cell<u64>,
}

impl Line {
    /// A place at the end of the line, for [`leave`](Self::leave) to give
    /// back.
    fn join(&self) -> u64 {
        let place = self.next.replace(self.next.get() + 1);
        self.places.borrow_mut().push_back((place, None));
        place
    }

    fn is_first(&self, place: u64) -> bool {
        self.places.borrow().front().is_some_and(|f| f.0 == place)
    }

    fn poll_first(&self, place: u64, cx: &Context<'_>) -> Poll<()> {
        if self.is_first(place) {
            return Poll::Ready(());
        }
        let waker = Some(kept_waker(cx.waker()));
        let mut places = self.places.borrow_mut();
        let at = places.partition_point(|p| p.0 < place);
        let old = std::mem::replace(&mut places[at].1, waker);
        // The application's code may run in here.
        drop(places);
        drop(old);
        Poll::Pending
    }

    /// Gives `place` back, and wakes the next one if it was the first.
    fn leave(&self, place: u64) {
        let mut places = self.places.borrow_mut();
        let at = places.partition_point(|p| p.0 < place);
        let left = places.remove(at);
        let next = match at {
            0 => places.front_mut().and_then(|first| first.1.take()),
            _ => None,
        };
        drop(places);
        drop(left);
        if let Some(next) = next {
            next.wake();
        }
    }
}

/// `true` if `fd` is writable now. If not, the kernel notes that somebody
/// wants to know when it is, so that a wait which starts after this misses
/// nothing.
fn is_writable(fd: RawFd) -> bool {
    let mut fd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one valid `pollfd`, and a timeout of zero.
    let writable = unsafe { libc::poll(&mut fd, 1, 0) != 0 };
    #[cfg(feature = "unstable-record")]
    let writable = crate::record::flag(crate::record::FLAG_ROOM, writable);
    writable
}

/// `true` if the buffer of `fd` is used up by messages that are not read yet,
/// so that it can send none to anybody. That it is not "writable" does not
/// say so: that begins at a quarter of the buffer.
fn is_used_up(fd: RawFd) -> bool {
    // SAFETY: the socket that sends, open while its message waits.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let socket = SockRef::from(&fd);
    let room = match (socket.send_queued(), socket.send_buffer_size()) {
        (Ok(queued), Ok(size)) => queued < size,
        _ => true,
    };
    #[cfg(feature = "unstable-record")]
    let room = crate::record::flag(crate::record::FLAG_ROOM, room);
    !room
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::socket::SockAddr;
    use std::net::Shutdown;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::path::Path;
    use std::time::Instant;

    /// Fills the queue of the receiver at `path` from other sockets, each
    /// until its own buffer is used up. Returns the number of messages.
    fn fill(path: &Path) -> usize {
        let mut queued = 0;
        loop {
            let other = std::os::unix::net::UnixDatagram::unbound().unwrap();
            other.set_nonblocking(true).unwrap();
            let refused = (0..).find(|_| other.send_to(b"another's", path).is_err());
            match refused.unwrap() {
                0 => return queued,
                sent => queued += sent,
            }
        }
    }

    /// Where no second socket can watch the receiver, the tries come on a
    /// timer, further and further apart.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn without_a_lookout_the_pauses_grow() {
        crate::block_on(async {
            let path = std::env::temp_dir().join(format!("giong-{}-room.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            // Connected to another socket, so nobody else may connect to it.
            let (receiver, _other) = UnixDatagram::pair().unwrap();
            receiver
                .sock()
                .bind(&SockAddr::unix(&path).unwrap())
                .unwrap();
            let to = Peer::from(SockAddr::unix(&path).unwrap());
            let sender = UnixDatagram::unbound().unwrap();
            let lookouts = Lookouts::default();
            assert!(lookouts.add(Goal::Receiver(&to)).is_none());
            let mut room = Room::new(sender.as_raw_fd(), &lookouts, Some(&to));
            let start = Instant::now();
            room.wait().await.unwrap(); // the receiver's turn
            for pause in [1, 2, 4, 8, 16, 32, 64, 128] {
                assert_eq!(room.pause, Duration::from_millis(pause));
                room.wait().await.unwrap();
            }
            assert!(start.elapsed() >= Duration::from_millis(63 + 2 * 32));
            let longest = (0..10).fold(FIRST_PAUSE, |pause, _| longer(pause));
            assert_eq!(longest, Duration::from_secs(1));
            std::fs::remove_file(&path).unwrap();
        });
    }

    /// A receiver that reads nothing is tried again less and less often, on
    /// either driver.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn the_pauses_grow_while_there_is_no_room() {
        let wait = || async {
            let path = std::env::temp_dir().join(format!("giong-{}-full.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let _receiver = UnixDatagram::bind(&path).unwrap();
            fill(&path);
            let to = Peer::from(SockAddr::unix(&path).unwrap());
            for connected in [false, true] {
                let sender = UnixDatagram::unbound().unwrap();
                if connected {
                    sender.connect(&path).unwrap();
                }
                let to = (!connected).then_some(&to);
                let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, to);
                if !connected {
                    room.wait().await.unwrap(); // the receiver's turn
                }
                for pause in [1, 2, 4, 8, 16, 32] {
                    let pause = Duration::from_millis(pause);
                    assert_eq!(room.pause, pause, "connected: {connected}");
                    let start = Instant::now();
                    room.wait().await.unwrap();
                    assert!(start.elapsed() >= pause, "connected: {connected}");
                }
            }
            let _ = std::fs::remove_file(&path);
        };
        crate::block_on(wait());
        crate::runtime::Builder::new()
            .driver(crate::DriverKind::Epoll)
            .block_on(wait())
            .unwrap();
    }

    /// In gVisor a connected socket hears nothing of room, and one message read
    /// makes a socket "writable" only when three quarters of the queue are
    /// empty: a wait ends with its pause there.
    fn hears_of_room() -> bool {
        std::env::var_os("GIONG_TEST_GVISOR").is_none()
    }

    /// The kernel says when there is room, so that nobody waits for the end of
    /// a pause: at a peer, at an address, and in the sender's own buffer.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn room_ends_a_wait() {
        async fn wait(what: &str) {
            // The ring tells of its buffer though the peer that the socket is
            // connected to has no room. epoll does not: there the pause has to
            // end.
            let beside = what == "buffer beside a full peer";
            if beside && crate::driver_kind() != crate::DriverKind::IoUring {
                return;
            }
            let path = |name| {
                let name = format!("giong-{}-ends-{name}.sock", std::process::id());
                std::env::temp_dir().join(name)
            };
            let (path, own, full) = (path("to"), path("from"), path("full"));
            for path in [&path, &own, &full] {
                let _ = std::fs::remove_file(path);
            }
            let receiver = UnixDatagram::bind(&path).unwrap();
            let sender = UnixDatagram::bind(&own).unwrap();
            let _peer = UnixDatagram::bind(&full).unwrap();
            let to = Peer::from(SockAddr::unix(&path).unwrap());
            let queued = match what {
                "buffer" | "buffer beside a full peer" => {
                    // The queue of a socket that is connected to the sender
                    // has no limit for that.
                    receiver.connect(&own).unwrap();
                    if beside {
                        fill(&full);
                        sender.connect(&full).unwrap();
                    }
                    let sender = sender.as_fd().try_clone_to_owned().unwrap();
                    let sender = std::os::unix::net::UnixDatagram::from(sender);
                    sender.set_nonblocking(true).unwrap();
                    (0..).find(|_| sender.send_to(b"ours", &path).is_err())
                }
                _ => Some(fill(&path)),
            };
            if what == "peer" {
                sender.connect(&path).unwrap();
            }
            let to = (what != "peer").then_some(&to);
            let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, to);
            if to.is_some() {
                room.wait().await.unwrap(); // the receiver's turn
            }
            room.pause = Duration::from_secs(60);
            let reads = crate::spawn(async move {
                crate::time::sleep(Duration::from_millis(5)).await;
                for _ in 0..queued.unwrap() {
                    receiver.recv(Vec::with_capacity(64)).await.0.unwrap();
                }
                receiver
            });
            room.wait().await.unwrap();
            assert_eq!(
                room.pause, FIRST_PAUSE,
                "nothing said that there is room: {what}"
            );
            let (lookout, _) = room.lookout.as_ref().unwrap();
            let goal = match what {
                "peer" => Goal::Peer,
                "receiver" => Goal::Receiver(to.unwrap()),
                _ => Goal::Buffer,
            };
            assert!(lookout.watches.is(goal), "{what}");
            drop(reads.await);
            for path in [&path, &own, &full] {
                let _ = std::fs::remove_file(path);
            }
        }
        if !hears_of_room() {
            return;
        }
        for what in ["peer", "receiver", "buffer", "buffer beside a full peer"] {
            crate::block_on(wait(what));
            crate::runtime::Builder::new()
                .driver(crate::DriverKind::Epoll)
                .block_on(wait(what))
                .unwrap();
        }
    }

    /// Each try that finds no room wakes those who wait for some on the same
    /// socket, also when it is another owner's: that is no room.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn a_try_that_finds_no_room_ends_no_wait() {
        if !hears_of_room() {
            return;
        }
        let wait = || async {
            let path =
                std::env::temp_dir().join(format!("giong-{}-tries.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let receiver = UnixDatagram::bind(&path).unwrap();
            fill(&path);
            let sender = UnixDatagram::unbound().unwrap();
            sender.connect(&path).unwrap();
            let other = sender.as_fd().try_clone_to_owned().unwrap();
            let other = std::os::unix::net::UnixDatagram::from(other);
            other.set_nonblocking(true).unwrap();
            let waits = crate::spawn(async move {
                let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, None);
                room.pause = Duration::from_secs(60);
                room.wait().await
            });
            for _ in 0..5 {
                crate::time::sleep(Duration::from_millis(5)).await;
                let refused = other.send(b"another's").unwrap_err();
                assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
                assert!(!waits.is_finished());
            }
            receiver.recv(Vec::with_capacity(64)).await.0.unwrap();
            waits.await.unwrap().unwrap();
            let _ = std::fs::remove_file(&path);
        };
        crate::block_on(wait());
        crate::runtime::Builder::new()
            .driver(crate::DriverKind::Epoll)
            .block_on(wait())
            .unwrap();
    }

    /// The thread's own, so that tests beside this one do not count.
    fn cpu_time() -> Duration {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid timespec to fill.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }

    /// A socket that receives nothing more waits for room as any other, though
    /// the ring says of it, each time it is asked, that it was shut down. One
    /// that sends nothing more ends the wait, and the next try fails.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn a_socket_that_is_shut_down_waits_quietly_or_not_at_all() {
        async fn wait(full_peer: bool, how: Shutdown) {
            let path = |name| {
                let name = format!("giong-{}-shut-{name}.sock", std::process::id());
                std::env::temp_dir().join(name)
            };
            let (path, own) = (path("to"), path("from"));
            for path in [&path, &own] {
                let _ = std::fs::remove_file(path);
            }
            let receiver = UnixDatagram::bind(&path).unwrap();
            let sender = UnixDatagram::bind(&own).unwrap();
            let to = Peer::from(SockAddr::unix(&path).unwrap());
            let ours = sender.as_fd().try_clone_to_owned().unwrap();
            let ours = std::os::unix::net::UnixDatagram::from(ours);
            ours.set_nonblocking(true).unwrap();
            if full_peer {
                fill(&path);
                sender.connect(&path).unwrap();
            } else {
                receiver.connect(&own).unwrap();
                while ours.send_to(b"ours", &path).is_ok() {}
            }
            let waits = crate::spawn(async move {
                let to = (!full_peer).then_some(&to);
                let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, to);
                if to.is_some() {
                    room.wait().await.unwrap(); // the receiver's turn
                }
                room.pause = Duration::from_secs(60);
                room.wait().await.unwrap();
                room.pause
            });
            crate::time::sleep(Duration::from_millis(20)).await;
            ours.shutdown(how).unwrap();
            if how == Shutdown::Read {
                let before = cpu_time();
                crate::time::sleep(Duration::from_millis(200)).await;
                let took = cpu_time() - before;
                assert!(took < Duration::from_millis(100), "{took:?} of 200 ms");
                assert!(!waits.is_finished());
                while !waits.is_finished() {
                    let read = receiver.recv(Vec::with_capacity(64));
                    let _ = crate::time::timeout(Duration::from_millis(5), read).await;
                }
            }
            // Not by its pause.
            assert_eq!(waits.await.unwrap(), FIRST_PAUSE, "{full_peer} {how:?}");
            for path in [&path, &own] {
                let _ = std::fs::remove_file(path);
            }
        }
        if !hears_of_room() {
            return;
        }
        for full_peer in [true, false] {
            for how in [Shutdown::Read, Shutdown::Both] {
                crate::block_on(wait(full_peer, how));
                crate::runtime::Builder::new()
                    .driver(crate::DriverKind::Epoll)
                    .block_on(wait(full_peer, how))
                    .unwrap();
            }
        }
    }

    /// A socket that says that it has room, though it has none for the message
    /// (in gVisor, for a large one), is not tried over and over.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no epoll")]
    fn a_socket_that_is_always_writable_is_tried_with_pauses() {
        let wait = async {
            let (sender, _receiver) = UnixDatagram::pair().unwrap();
            let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, None);
            // Longer than this thread is likely to be stopped for in between.
            room.pause = Duration::from_millis(16);
            for pause in [16, 16, 16, 32, 64] {
                assert_eq!(room.pause, Duration::from_millis(pause));
                room.wait().await.unwrap();
            }
        };
        crate::runtime::Builder::new()
            .driver(crate::DriverKind::Epoll)
            .block_on(wait)
            .unwrap();
    }

    /// Room for one message is told to one: the first in line, and to the next
    /// when that one is gone.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn room_is_told_to_the_first_in_line() {
        if !hears_of_room() {
            return;
        }
        crate::block_on(async {
            let path = std::env::temp_dir().join(format!("giong-{}-line.sock", std::process::id()));
            for connected in [false, true] {
                let _ = std::fs::remove_file(&path);
                let receiver = UnixDatagram::bind(&path).unwrap();
                fill(&path);
                let sender = Rc::new(UnixDatagram::unbound().unwrap());
                if connected {
                    sender.connect(&path).unwrap();
                }
                let told = Rc::new(RefCell::new(Vec::new()));
                let done = Rc::new(crate::sync::Semaphore::new(0));
                for message in 0..3 {
                    let (sender, told, done) = (sender.clone(), told.clone(), done.clone());
                    let to = Peer::from(SockAddr::unix(&path).unwrap());
                    crate::spawn(async move {
                        let to = (!connected).then_some(&to);
                        let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, to);
                        if !connected {
                            room.wait().await.unwrap(); // the receiver's turn
                        }
                        room.pause = Duration::from_secs(60);
                        room.wait().await.unwrap();
                        told.borrow_mut().push(message);
                        done.acquire().await.unwrap().forget();
                    });
                }
                for told_to in 0..3 {
                    crate::time::sleep(Duration::from_millis(20)).await;
                    assert_eq!(*told.borrow(), Vec::from_iter(0..told_to));
                    match told_to {
                        0 => drop(receiver.recv(Vec::with_capacity(64)).await),
                        _ => done.add_permits(1),
                    }
                    let start = Instant::now();
                    while told.borrow().len() == told_to {
                        assert!(start.elapsed() < Duration::from_secs(30), "{told_to}");
                        crate::time::sleep(Duration::from_millis(1)).await;
                    }
                }
                assert_eq!(*told.borrow(), [0, 1, 2]);
                done.add_permits(1);
            }
            let _ = std::fs::remove_file(&path);
        });
    }

    /// A lookout that the kernel does not watch (the user may have too many of
    /// them, or its memory is used up) is given up, and the message is tried
    /// on a timer: that is no failure of the send.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no epoll")]
    fn a_lookout_that_cannot_be_watched_fails_no_send() {
        // An epoll instance is not "writable". One that watches one that
        // watches one, and so on, is watched by none from some depth on.
        let mut nested: Vec<OwnedFd> = Vec::new();
        loop {
            // SAFETY: no pointers, and the new descriptor is ours.
            let outer = unsafe { OwnedFd::from_raw_fd(libc::epoll_create1(libc::EPOLL_CLOEXEC)) };
            if let Some(inner) = nested.last() {
                let mut event = libc::epoll_event { events: 1, u64: 0 };
                let (outer, inner) = (outer.as_raw_fd(), inner.as_raw_fd());
                // SAFETY: open descriptors and a valid event.
                if unsafe { libc::epoll_ctl(outer, libc::EPOLL_CTL_ADD, inner, &mut event) } != 0 {
                    break;
                }
            }
            nested.push(outer);
        }
        let deep = std::os::unix::net::UnixDatagram::from(nested.pop().unwrap());
        let wait = async {
            let path = std::env::temp_dir().join(format!("giong-{}-deep.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let receiver = UnixDatagram::bind(&path).unwrap();
            let queued = fill(&path);
            let to = Peer::from(SockAddr::unix(&path).unwrap());
            let sender = UnixDatagram::unbound().unwrap();
            let watches = Watched::Receiver(to.clone(), UnixDatagram::from_std(deep));
            let line = Line::default();
            let lookout = Rc::new(Lookout { watches, line });
            sender.lookouts.0.borrow_mut().push(lookout.clone());
            let mut room = Room::new(sender.as_raw_fd(), &sender.lookouts, Some(&to));
            // Longer than this thread is likely to be stopped for in between.
            room.pause = Duration::from_millis(16);
            for pause in [16, 32, 64] {
                assert_eq!(room.pause, Duration::from_millis(pause));
                room.wait().await.unwrap();
                assert!(room.lookout.is_none());
                assert!(sender.lookouts.0.borrow().is_empty());
                sender.lookouts.0.borrow_mut().push(lookout.clone());
            }
            drop(room);
            let read = crate::spawn(async move {
                crate::time::sleep(Duration::from_millis(5)).await;
                for _ in 0..queued {
                    receiver.recv(Vec::with_capacity(64)).await.0.unwrap();
                }
                receiver.recv(Vec::with_capacity(64)).await.1
            });
            let sent = sender.send_to(b"late".to_vec(), &path).await.0;
            assert_eq!(sent.unwrap(), 4);
            assert_eq!(read.await.unwrap(), b"late");
            let _ = std::fs::remove_file(&path);
        };
        crate::runtime::Builder::new()
            .driver(crate::DriverKind::Epoll)
            .block_on(wait)
            .unwrap();
    }

    /// However many messages wait for a receiver, one lookout tells them all,
    /// and at most one is left when none waits.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn messages_that_wait_share_their_lookouts() {
        crate::block_on(async {
            let sender = Rc::new(UnixDatagram::unbound().unwrap());
            let open = || sender.lookouts.0.borrow().len();
            // As long as another's: a queue that counts bytes, as gVisor's,
            // may still have room for a shorter one.
            let ours = || b"this task".to_vec();
            let receivers = ["a", "b"].map(|name| {
                let name = format!("giong-{}-shared-{name}.sock", std::process::id());
                let path = std::env::temp_dir().join(name);
                let _ = std::fs::remove_file(&path);
                let receiver = UnixDatagram::bind(&path).unwrap();
                (receiver, fill(&path), path)
            });
            let [to_a, to_b] = receivers.each_ref().map(|(_, _, path)| {
                let send = |_| {
                    let (sender, path) = (sender.clone(), path.clone());
                    crate::spawn(async move { sender.send_to(ours(), path).await.0 })
                };
                (0..20).map(send).collect::<Vec<_>>()
            });
            // It takes each message a few turns to get there.
            let in_line = |lookout: &Rc<Lookout>| lookout.line.places.borrow().len();
            let start = Instant::now();
            while sender
                .lookouts
                .0
                .borrow()
                .iter()
                .map(in_line)
                .sum::<usize>()
                < 40
            {
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "some do not wait"
                );
                crate::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(open(), 2);
            for task in to_a {
                task.abort();
            }
            crate::time::sleep(Duration::from_millis(5)).await;
            assert_eq!(open(), 1);
            let (b, queued, path) = &receivers[1];
            for _ in 0..queued + to_b.len() {
                b.recv(Vec::with_capacity(64)).await.0.unwrap();
            }
            for task in to_b {
                assert_eq!(task.await.unwrap().unwrap(), 9);
            }
            assert_eq!(open(), 1, "for the next message");
            let sent = sender.send_to(ours(), path).await.0;
            assert_eq!(sent.unwrap(), 9);
            assert_eq!(open(), 0);
            for (_, _, path) in &receivers {
                let _ = std::fs::remove_file(path);
            }
        });
    }

    /// Under a grant each message has a descriptor of its own for the file of
    /// the receiver. One lookout does for all of them, and keeps that file
    /// open: the number may not become another receiver's meanwhile.
    #[test]
    #[cfg(feature = "unstable-grants")]
    #[cfg_attr(miri, ignore = "Miri has no datagram sockets")]
    fn a_lookout_knows_its_receiver_by_any_descriptor() {
        crate::block_on(async {
            let receivers = ["one", "other"].map(|name| {
                let name = format!("giong-{}-granted-{name}.sock", std::process::id());
                let path = std::env::temp_dir().canonicalize().unwrap().join(name);
                let _ = std::fs::remove_file(&path);
                (UnixDatagram::bind(&path).unwrap(), path)
            });
            let [one, other] = receivers.each_ref().map(|(_, path)| path);
            let granted = |path: &Path| Peer::beneath(path, path).unwrap();
            let lookouts = Lookouts::default();
            drop(lookouts.add(Goal::Receiver(&granted(one))).unwrap());
            for _ in 0..3 {
                assert!(lookouts.find(Goal::Receiver(&granted(one))).is_some());
                assert!(lookouts.find(Goal::Receiver(&granted(other))).is_none());
            }
            let ungranted = Peer::from(SockAddr::unix(one).unwrap());
            assert!(lookouts.find(Goal::Receiver(&ungranted)).is_none());
            drop(lookouts.add(Goal::Receiver(&ungranted)).unwrap());
            assert!(lookouts.find(Goal::Receiver(&ungranted)).is_some());
            // Another socket has the path now.
            std::fs::remove_file(one).unwrap();
            let _next = UnixDatagram::bind(one).unwrap();
            assert!(lookouts.find(Goal::Receiver(&granted(one))).is_none());
            for (_, path) in &receivers {
                let _ = std::fs::remove_file(path);
            }
        });
    }
}
