//! Waiting out a shortage of network buffers (macOS).
//!
//! When macOS has no network buffer for a call, `send` and `connect` fail
//! at once with `ENOBUFS`, where Linux makes the sender wait. Sockets
//! holding much unread data bring it on, and the CI runners (virtual
//! machines) also get it in short bursts with buffers far from any limit.
//! The socket itself usually has room, so it stays writable and a wait for
//! readiness would spin, and nothing reports that buffers are back. So a
//! stream send or connect
//! that gets `ENOBUFS` is tried again on a timer: after 1 ms, then 2, 4, 8,
//! 16 and every 32 ms, each step varied by up to a quarter so that many
//! waiting tasks spread out, for at most [`GIVE_UP`]. The operation stays
//! pending meanwhile, like one waiting for readiness, so the worker runs its
//! other tasks (readers among them, whose reads free buffers), and dropping
//! the future cancels it as usual.
//!
//! Only a send that the kernel took whole or not at all is tried again. macOS
//! hands a stream write to the protocol in chains of 64 KiB, and when a chain
//! after the first gets no buffer, the call fails with `ENOBUFS` although the
//! chains before it are queued (see `net::nobufs::ONE_CHAIN`): trying that
//! send again from its start sent those bytes twice (#945). The stream sends
//! of `net` take one chain at most, which macOS queues whole or not at all; a
//! longer send that gets `ENOBUFS` fails at once, as do all sends while
//! `kern.ipc.sosendminchain` is 0, which makes every mbuf a chain of its own.
//!
//! A UDP send that gets `EAGAIN` waits here too, on the same timer, and
//! without a time limit. A UDP socket on macOS keeps nothing in its send
//! buffer (a datagram goes straight on to the interface), so it stays
//! writable, and its edge-triggered write filter reports that once, when it
//! is added, and never again: an `EAGAIN` there is not a full buffer, and a
//! send that waited for the next "writable" event waited for ever. Sends
//! that met the send buffer's lock did (see `sys::SEND_DONTWAIT`, which
//! removes that cause); anything else that refuses a datagram with
//! `EAGAIN`, such as a content filter, would too. A level-triggered filter
//! would report the socket writable at once and spin instead. The send is
//! tried again until the kernel takes it, as a send on Linux waits for room;
//! dropping the future cancels it.
//!
//! A read or write on a named pipe waits here too, beside its wait for
//! readiness: macOS does not report everything that happens to one (see
//! [`is_named_pipe`]). Its steps begin at [`FIRST_BESIDE_EVENTS`].
//!
//! What this keeps lives only while an operation waits here: in a map apart
//! from the operations, empty otherwise.

use std::collections::HashMap;
use std::os::fd::RawFd;
use std::task::Waker;
use std::time::{Duration, Instant};

use crate::driver::Io;
use crate::executor::KeptWaker;
use crate::net::nobufs::ONE_CHAIN;

/// How long an operation is tried again before its `ENOBUFS` is returned.
pub(crate) const GIVE_UP: Duration = Duration::from_secs(2);
/// The first wait.
pub(crate) const FIRST: Duration = Duration::from_millis(1);
/// The first wait beside events (see [`is_named_pipe`]): a writer in the
/// middle of a long write fills the pipe again within microseconds of a read.
pub(crate) const FIRST_BESIDE_EVENTS: Duration = Duration::from_micros(50);
/// The longest wait: steps double up to it.
pub(crate) const MOST: Duration = Duration::from_millis(32);

/// `true` if `res`, the result of `io`, is to be waited out on the timer: an
/// `ENOBUFS` of a send of one chain or less on a stream socket, or of a
/// connect refused before it began (`connecting` false); or an `EAGAIN` of a
/// send on a UDP socket (see the module docs). A connect that the shortage
/// broke after it began has a dead socket, so the net layer starts over with
/// a new one; a datagram may be dropped, so its `ENOBUFS` fails the send at
/// once; a longer stream send may have been queued in part, so it fails too.
pub(super) fn retries(io: &Io, connecting: bool, res: i32) -> bool {
    if res == -libc::EAGAIN {
        return match *io {
            Io::Send { fd, .. } | Io::SendMsg { fd, .. } | Io::SendTo { fd, .. } => is_udp(fd),
            _ => false,
        };
    }
    if res != -libc::ENOBUFS {
        return false;
    }
    match *io {
        Io::Send { fd, len, .. } => is_stream(fd) && whole_or_nothing(len as usize),
        // SAFETY: the header of a live operation, as `io` is (see `Op`).
        Io::SendMsg { fd, msg, .. } => is_stream(fd) && whole_or_nothing(unsafe { msg_len(msg) }),
        Io::Connect { .. } => !connecting,
        _ => false,
    }
}

/// `true` if a stream send of `len` bytes that failed with `ENOBUFS` queued
/// nothing: one chain or less (see the module docs), with chains as long as
/// macOS makes them by default.
fn whole_or_nothing(len: usize) -> bool {
    len <= ONE_CHAIN && chains_hold_many_buffers()
}

/// `false` when `kern.ipc.sosendminchain` is 0 (or cannot be read): `sosend`
/// then passes every mbuf on as a chain of its own, so a send of more than one
/// buffer can be queued in part. Read on each `ENOBUFS`, which is rare.
#[cfg(target_os = "macos")]
fn chains_hold_many_buffers() -> bool {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name; `value` and `len` are valid for the call,
    // which writes at most `len` bytes.
    let res = unsafe {
        libc::sysctlbyname(
            c"kern.ipc.sosendminchain".as_ptr(),
            (&mut value as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    res == 0 && value > 0
}

/// The test hook stands for macOS with its default chains.
#[cfg(not(target_os = "macos"))]
fn chains_hold_many_buffers() -> bool {
    true
}

/// The bytes the iovecs of `msg` cover.
///
/// # Safety
///
/// `msg` points at a live `msghdr` whose iovecs are valid.
#[allow(clippy::unnecessary_cast)] // `msg_iovlen` is a `size_t` on Linux, an `int` on macOS
unsafe fn msg_len(msg: *const crate::sys::MsgHdr) -> usize {
    // SAFETY: by the caller's promise.
    let (iov, count) = unsafe { ((*msg).msg_iov, (*msg).msg_iovlen as usize) };
    if iov.is_null() {
        return 0;
    }
    // SAFETY: `count` iovecs start at `iov` (the caller's promise).
    let iovs = unsafe { std::slice::from_raw_parts(iov, count) };
    iovs.iter().map(|v| v.iov_len).sum()
}

/// `true` if an operation that came to `res` and waits on the timer (see
/// [`retries`]) is tried again until it succeeds, without [`GIVE_UP`]: a UDP
/// send refused with `EAGAIN`.
pub(super) fn endless(res: i32) -> bool {
    res == -libc::EAGAIN
}

fn is_stream(fd: RawFd) -> bool {
    let mut ty: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `ty` and `len` are valid for the call.
    let res = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut ty as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    res == 0 && ty == libc::SOCK_STREAM
}

/// `true` for a UDP socket: a datagram socket of an IP family. A Unix
/// datagram socket is woken when its peer reads, so it waits for readiness.
pub(super) fn is_udp(fd: RawFd) -> bool {
    let mut ty: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `ty` and `len` are valid for the call.
    let res = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut ty as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if res != 0 || ty != libc::SOCK_DGRAM {
        return false;
    }
    // SAFETY: an all-zero `sockaddr_storage` is valid; `addr` and `len` are
    // valid for the call.
    let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: as above.
    let res = unsafe {
        libc::getsockname(
            fd,
            (&mut addr as *mut libc::sockaddr_storage).cast(),
            &mut len,
        )
    };
    res == 0 && matches!(i32::from(addr.ss_family), libc::AF_INET | libc::AF_INET6)
}

/// `true` for a named pipe (a FIFO with a name, now or once), about which
/// kqueue keeps things to itself (macOS 15.6, `bench/macos/probe.c pipes`):
/// no event says that the last writer closed it, and none that a writer
/// waiting inside one long write put in more, after what it put in first was
/// taken. A read that waited for the next event waited for ever. A pipe made
/// by `pipe(2)` reports both; it is on no device, which tells the two apart.
#[cfg(target_os = "macos")]
pub(super) fn is_named_pipe(fd: RawFd) -> bool {
    // SAFETY: all-zero is a valid `stat`, which fstat fills in.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid pointer to a `stat`.
    let res = unsafe { libc::fstat(fd, &mut st) };
    res == 0 && st.st_mode & libc::S_IFMT == libc::S_IFIFO && st.st_dev != 0
}

/// The test hook takes every pipe for a named one.
#[cfg(not(target_os = "macos"))]
pub(super) fn is_named_pipe(fd: RawFd) -> bool {
    crate::sys::fd_mode(fd).map(|m| m & crate::sys::mode::S_IFMT) == Some(crate::sys::mode::S_IFIFO)
}

/// What `connect(2)` returned, on a socket whose last connect may have been
/// refused with `ENOBUFS`: a connect already under way counts as one that
/// has begun, and a socket that is already connected as a success.
pub(super) fn connect_again(res: i32) -> i32 {
    match res {
        r if r == -libc::EALREADY => -libc::EINPROGRESS,
        r if r == -libc::EISCONN => 0,
        r => r,
    }
}

/// One operation waiting for buffers.
struct Wait {
    /// When it first got `ENOBUFS`.
    since: Instant,
    /// Tried again until it succeeds (see [`endless`]).
    endless: bool,
    /// It waits for readiness as well (see [`is_named_pipe`]), so it is
    /// tried whenever its task is polled.
    beside_events: bool,
    /// The step before the jitter: doubles up to [`MOST`].
    step: Duration,
    /// When it is tried again.
    due: Instant,
    /// Its task, until woken at `due`.
    waker: Option<KeptWaker>,
}

/// The operations waiting for their next try, by key.
pub(super) struct Retries {
    ops: HashMap<usize, Wait>,
    /// For the jitter (xorshift).
    seed: u32,
}

impl Default for Retries {
    fn default() -> Self {
        Self {
            ops: HashMap::new(),
            seed: 0x2545_f491,
        }
    }
}

impl Retries {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Plans the next try of operation `key`, which just got `ENOBUFS` (or a
    /// UDP send's `EAGAIN`, `endless`). `false` once it has waited
    /// [`GIVE_UP`], unless it is endless: the error is then returned, and
    /// the operation is forgotten here.
    pub(super) fn schedule(&mut self, key: usize, waker: &Waker, endless: bool) -> bool {
        self.schedule_from(FIRST, key, waker, endless)
    }

    fn schedule_from(&mut self, first: Duration, key: usize, waker: &Waker, endless: bool) -> bool {
        let now = Instant::now();
        let wait = self.ops.entry(key).or_insert(Wait {
            since: now,
            endless,
            beside_events: false,
            step: Duration::ZERO,
            due: now,
            waker: None,
        });
        let end = wait.since + GIVE_UP;
        if now >= end && !wait.endless {
            self.ops.remove(&key);
            return false;
        }
        wait.step = if wait.step.is_zero() {
            first
        } else {
            (wait.step * 2).min(MOST)
        };
        wait.due = now + jitter(wait.step, &mut self.seed);
        // The last try is made at the end, not after it.
        if !wait.endless {
            wait.due = wait.due.min(end);
        }
        wait.waker = Some(KeptWaker::new(waker));
        true
    }

    /// Plans the next try of operation `key`, which also waits for
    /// readiness (see [`is_named_pipe`]).
    pub(super) fn schedule_beside_events(&mut self, key: usize, waker: &Waker) {
        self.schedule_from(FIRST_BESIDE_EVENTS, key, waker, true);
        if let Some(wait) = self.ops.get_mut(&key) {
            wait.beside_events = true;
        }
    }

    /// `true` if operation `key` waits for its next try, which is not due
    /// yet: it is then woken through `waker` when it is.
    pub(super) fn waiting(&mut self, key: usize, waker: &Waker) -> bool {
        let Some(wait) = self.ops.get_mut(&key) else {
            return false;
        };
        if wait.beside_events || wait.due <= Instant::now() {
            return false;
        }
        match &mut wait.waker {
            Some(w) if w.wakes_same(waker) => {}
            w => *w = Some(KeptWaker::new(waker)),
        }
        true
    }

    /// Operation `key` no longer waits here: done, cancelled, or waiting for
    /// readiness instead.
    #[inline]
    pub(super) fn forget(&mut self, key: usize) {
        if !self.ops.is_empty() {
            self.ops.remove(&key);
        }
    }

    /// `timeout` for the poller, cut short to the next try that is due.
    pub(super) fn limit(&self, timeout: Option<Duration>) -> Option<Duration> {
        let now = Instant::now();
        let next = self
            .ops
            .values()
            .filter(|w| w.waker.is_some())
            .map(|w| w.due.saturating_duration_since(now))
            .min();
        match (next, timeout) {
            (Some(next), Some(t)) => Some(next.min(t)),
            (Some(next), None) => Some(next),
            (None, t) => t,
        }
    }

    /// Wakes the tasks whose next try is due.
    pub(super) fn wake_due(&mut self) {
        let now = Instant::now();
        for wait in self.ops.values_mut() {
            if wait.due <= now {
                if let Some(waker) = wait.waker.take() {
                    waker.wake();
                }
            }
        }
    }
}

/// `step`, varied by up to a quarter either way.
fn jitter(step: Duration, seed: &mut u32) -> Duration {
    let mut x = *seed;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *seed = x;
    // From 384/512 to 640/512 of the step.
    step * (384 + x % 257) / 512
}

/// Failures handed out by the tests' hook (`--cfg giong_inject_enobufs`).
#[cfg(giong_inject_enobufs)]
pub(super) mod inject {
    use super::{Io, ONE_CHAIN};
    use crate::inject_enobufs as hook;

    /// `-ENOBUFS` in place of a send or of a connect not begun yet, or
    /// `-EAGAIN` in place of a UDP send. A stream send the hook takes in part
    /// gets `-ENOBUFS` after its first chain went to the kernel, or the
    /// kernel's error for that chain.
    pub(in crate::driver) fn refused(io: &Io, connecting: bool) -> Option<i32> {
        if let Io::Send { fd, .. } | Io::SendMsg { fd, .. } | Io::SendTo { fd, .. } = *io {
            if super::is_udp(fd) && hook::datagram_send() {
                return Some(-libc::EAGAIN);
            }
        }
        if let Some(res) = in_part(io) {
            return Some(res);
        }
        let fail = match io {
            Io::Send { .. } | Io::SendMsg { .. } => hook::send(),
            Io::Connect { .. } if !connecting => hook::connect(),
            _ => false,
        };
        fail.then_some(-libc::ENOBUFS)
    }

    /// [`refused`]'s answer for a stream send that the hook takes in part
    /// (`inject_enobufs::fail_sends_in_part`), as macOS takes one whose
    /// second chain of mbufs gets no buffer: its first [`ONE_CHAIN`] bytes
    /// are sent for real, and the call fails with `ENOBUFS` all the same. A
    /// send of one chain or less fails whole.
    #[allow(clippy::unnecessary_cast)] // `msg_iovlen` is a `size_t` on Linux, an `int` on macOS
    fn in_part(io: &Io) -> Option<i32> {
        let (fd, len) = match *io {
            Io::Send { fd, len, .. } => (fd, len as usize),
            // SAFETY: the header of a live operation, as `io` is.
            Io::SendMsg { fd, msg, .. } => (fd, unsafe { super::msg_len(msg) }),
            _ => return None,
        };
        if !super::is_stream(fd) || !hook::send_in_part() {
            return None;
        }
        if len <= ONE_CHAIN {
            return Some(-libc::ENOBUFS);
        }
        let flags = crate::sys::SEND_DONTWAIT;
        // SAFETY: the buffers of a live operation, as `io` is; the first
        // `ONE_CHAIN` of their bytes are within them.
        let res = unsafe {
            match *io {
                Io::Send {
                    fd, buf, flags: f, ..
                } => libc::send(fd, buf.cast(), ONE_CHAIN, f | flags),
                Io::SendMsg {
                    fd, msg, flags: f, ..
                } => {
                    let mut hdr = *msg;
                    let iovs = std::slice::from_raw_parts(hdr.msg_iov, hdr.msg_iovlen as usize);
                    let mut room = ONE_CHAIN;
                    let mut first: Vec<libc::iovec> = Vec::new();
                    for v in iovs {
                        if room == 0 {
                            break;
                        }
                        let n = v.iov_len.min(room);
                        first.push(libc::iovec {
                            iov_base: v.iov_base,
                            iov_len: n,
                        });
                        room -= n;
                    }
                    hdr.msg_iov = first.as_mut_ptr();
                    hdr.msg_iovlen = first.len() as _;
                    libc::sendmsg(fd, &hdr, f as i32 | flags)
                }
                _ => unreachable!(),
            }
        };
        if res < 0 {
            let err = std::io::Error::last_os_error();
            return Some(-err.raw_os_error().unwrap_or(libc::EIO));
        }
        Some(-libc::ENOBUFS)
    }

    /// A connect that succeeded with `res == 0`, reported as broken by the
    /// shortage after it began.
    pub(in crate::driver) fn connected(res: i32, connecting: &mut bool) -> i32 {
        if res == 0 && hook::late_connect() {
            *connecting = true;
            return -libc::ENOBUFS;
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::task::Wake;

    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }

    #[test]
    fn jitter_stays_within_a_quarter() {
        let mut seed = 0x2545_f491;
        for _ in 0..10_000 {
            let d = jitter(Duration::from_millis(32), &mut seed);
            assert!(
                d >= Duration::from_millis(24) && d <= Duration::from_millis(40),
                "{d:?}"
            );
        }
    }

    #[test]
    fn steps_double_up_to_the_most_and_end_at_give_up() {
        let mut r = Retries::default();
        let waker = &Waker::from(Arc::new(Noop));
        assert!(r.schedule(7, waker, false));
        let mut steps = vec![r.ops[&7].step];
        for _ in 0..7 {
            assert!(r.schedule(7, waker, false));
            steps.push(r.ops[&7].step);
        }
        let ms: Vec<u64> = steps.iter().map(|d| d.as_millis() as u64).collect();
        assert_eq!(ms, [1, 2, 4, 8, 16, 32, 32, 32]);
        let end = r.ops[&7].since + GIVE_UP;
        assert!(r.ops[&7].due <= end);
        r.ops.get_mut(&7).unwrap().since -= GIVE_UP;
        assert!(!r.schedule(7, waker, false));
        assert!(r.is_empty());
    }

    /// An operation that also waits for readiness is tried whenever its task
    /// is polled, and at the latest when its try is due.
    #[test]
    fn a_try_beside_events_waits_for_neither() {
        let mut r = Retries::default();
        let waker = &Waker::from(Arc::new(Noop));
        r.schedule_beside_events(7, waker);
        assert!(!r.waiting(7, waker));
        assert!(r.limit(None).unwrap() <= FIRST_BESIDE_EVENTS * 5 / 4);
        r.ops.get_mut(&7).unwrap().since -= GIVE_UP;
        r.schedule_beside_events(7, waker);
        assert_eq!(r.ops[&7].step, FIRST_BESIDE_EVENTS * 2);
        for _ in 0..20 {
            r.schedule_beside_events(7, waker);
        }
        assert_eq!(r.ops[&7].step, MOST);
        r.forget(7);
        assert!(r.is_empty());
    }

    /// Only a stream send that macOS queues whole or not at all is tried
    /// again after `ENOBUFS` (#945): one chain at most.
    #[test]
    fn only_a_send_of_one_chain_or_less_is_tried_again() {
        use std::os::fd::AsRawFd;
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = a.as_raw_fd();
        let bytes = vec![0u8; ONE_CHAIN + 1];
        let send = |len: usize| Io::Send {
            fd,
            buf: bytes.as_ptr(),
            len: len as u32,
            flags: 0,
            zero_copy: false,
        };
        let enobufs = -libc::ENOBUFS;
        assert!(retries(&send(1), false, enobufs));
        assert!(retries(&send(ONE_CHAIN), false, enobufs));
        assert!(!retries(&send(ONE_CHAIN + 1), false, enobufs));
        // Several buffers count together.
        let (head, tail) = bytes.split_at(ONE_CHAIN / 2);
        for (cut, tried) in [(ONE_CHAIN / 2, true), (ONE_CHAIN / 2 + 1, false)] {
            let mut iov = [
                crate::sys::io_vec(head.as_ptr(), head.len()),
                crate::sys::io_vec(tail.as_ptr(), cut),
            ];
            // SAFETY: all-zero is a valid `msghdr`.
            let mut msg: crate::sys::MsgHdr = unsafe { std::mem::zeroed() };
            // SAFETY: `msg` and `iov` are live, and outlive their use below.
            unsafe { crate::sys::msg_set_iov(&mut msg, iov.as_mut_ptr(), iov.len()) };
            let io = Io::SendMsg {
                fd,
                msg: &msg,
                flags: 0,
                zero_copy: false,
            };
            assert_eq!(retries(&io, false, enobufs), tried, "{cut}");
        }
    }

    #[test]
    fn limit_cuts_the_timeout_to_the_next_try() {
        let mut r = Retries::default();
        assert_eq!(r.limit(None), None);
        assert!(r.schedule(1, &Waker::from(Arc::new(Noop)), false));
        let t = r.limit(None).unwrap();
        assert!(t <= Duration::from_millis(2));
        assert!(r.limit(Some(Duration::ZERO)).unwrap().is_zero());
        r.forget(1);
        assert_eq!(
            r.limit(Some(Duration::from_secs(1))),
            Some(Duration::from_secs(1))
        );
    }
}
