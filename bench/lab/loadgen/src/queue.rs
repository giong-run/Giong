//! The system's event queue: epoll and a timerfd on Linux, kqueue on macOS.

/// What an event says, in epoll's terms.
pub const IN: u32 = 1;
pub const OUT: u32 = 2;
/// The peer closed or the socket has an error.
pub const HUP: u32 = 4;

/// The token of the timer's event.
pub const TIMER: u64 = u64::MAX;

/// Events taken by one wait.
const EVENTS: usize = 1024;

#[cfg(target_os = "linux")]
pub use linux::Queue;
#[cfg(target_os = "macos")]
pub use macos::Queue;

#[cfg(target_os = "linux")]
mod linux {
    use super::{EVENTS, HUP, IN, OUT, TIMER};

    pub struct Queue {
        ep: i32,
        timer: i32,
        events: Vec<libc::epoll_event>,
    }

    impl Queue {
        pub fn new() -> Self {
            let q = Queue {
                ep: unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) },
                timer: unsafe {
                    libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
                },
                events: vec![libc::epoll_event { events: 0, u64: 0 }; EVENTS],
            };
            q.add(q.timer, TIMER);
            q
        }

        /// Watches `fd` for reading and writing, edge-triggered.
        pub fn add(&self, fd: i32, token: u64) {
            let mut ev = libc::epoll_event {
                events: (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET | libc::EPOLLRDHUP) as u32,
                u64: token,
            };
            unsafe { libc::epoll_ctl(self.ep, libc::EPOLL_CTL_ADD, fd, &mut ev) };
        }

        /// The timer fires at `at`, in nanoseconds of [`mono_ns`](crate::mono_ns).
        pub fn arm(&self, at: u64) {
            let spec = libc::itimerspec {
                it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
                it_value: libc::timespec {
                    tv_sec: (at / 1_000_000_000) as i64,
                    tv_nsec: (at % 1_000_000_000) as i64,
                },
            };
            unsafe {
                libc::timerfd_settime(self.timer, libc::TFD_TIMER_ABSTIME, &spec, std::ptr::null_mut())
            };
        }

        /// Takes the timer's event off.
        pub fn timer_seen(&self) {
            let mut buf = [0u8; 8];
            unsafe { libc::read(self.timer, buf.as_mut_ptr() as *mut libc::c_void, 8) };
        }

        pub fn wait(&mut self, ms: i32) -> usize {
            let n = unsafe { libc::epoll_wait(self.ep, self.events.as_mut_ptr(), EVENTS as i32, ms) };
            n.max(0) as usize
        }

        pub fn event(&self, i: usize) -> (u64, u32) {
            let e = self.events[i];
            let has = |bits: i32| e.events & bits as u32 != 0;
            let mut what = 0;
            if has(libc::EPOLLIN) {
                what |= IN;
            }
            if has(libc::EPOLLOUT) {
                what |= OUT;
            }
            if has(libc::EPOLLRDHUP) {
                what |= IN;
            }
            if has(libc::EPOLLHUP | libc::EPOLLERR) {
                what |= HUP;
            }
            (e.u64, what)
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{EVENTS, HUP, IN, OUT, TIMER};

    pub struct Queue {
        kq: i32,
        events: Vec<libc::kevent>,
    }

    fn change(ident: usize, filter: i16, flags: u16, token: u64) -> libc::kevent {
        libc::kevent { ident, filter, flags, fflags: 0, data: 0, udata: token as usize as *mut _ }
    }

    impl Queue {
        pub fn new() -> Self {
            let kq = unsafe { libc::kqueue() };
            Queue { kq, events: vec![change(0, 0, 0, 0); EVENTS] }
        }

        fn apply(&self, changes: &[libc::kevent]) {
            let (n, none) = (changes.len() as i32, std::ptr::null_mut());
            unsafe { libc::kevent(self.kq, changes.as_ptr(), n, none, 0, std::ptr::null()) };
        }

        /// Watches `fd` for reading and writing, edge-triggered.
        pub fn add(&self, fd: i32, token: u64) {
            let flags = libc::EV_ADD | libc::EV_CLEAR;
            self.apply(&[
                change(fd as usize, libc::EVFILT_READ, flags, token),
                change(fd as usize, libc::EVFILT_WRITE, flags, token),
            ]);
        }

        /// The timer fires at `at`, in nanoseconds of [`mono_ns`](crate::mono_ns),
        /// without the system's timer slack.
        pub fn arm(&self, at: u64) {
            let mut ev = change(0, libc::EVFILT_TIMER, libc::EV_ADD | libc::EV_ONESHOT, TIMER);
            ev.fflags = libc::NOTE_NSECONDS | libc::NOTE_CRITICAL;
            ev.data = at.saturating_sub(crate::mono_ns()).max(1) as isize;
            self.apply(&[ev]);
        }

        /// Takes the timer's event off: it is one-shot.
        pub fn timer_seen(&self) {}

        pub fn wait(&mut self, ms: i32) -> usize {
            let limit = libc::timespec { tv_sec: 0, tv_nsec: i64::from(ms) * 1_000_000 };
            let (none, n) = (std::ptr::null(), EVENTS as i32);
            let n = unsafe { libc::kevent(self.kq, none, 0, self.events.as_mut_ptr(), n, &limit) };
            n.max(0) as usize
        }

        pub fn event(&self, i: usize) -> (u64, u32) {
            let e = &self.events[i];
            let mut what = if e.filter == libc::EVFILT_WRITE { OUT } else { IN };
            if e.filter == libc::EVFILT_WRITE && e.flags & libc::EV_EOF != 0 {
                what |= HUP;
            }
            (e.udata as usize as u64, what)
        }
    }
}
