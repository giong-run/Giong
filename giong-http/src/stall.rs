//! When to give up on a peer that no longer takes what is written to it.
//!
//! A write that waits hears from the kernel once there is room for more,
//! and that says little about the peer: Linux reports a socket writable
//! again only when about a third of what it holds for the peer has gone.
//! Over TCP that can be megabytes, and minutes of a client's reading at 20
//! KB/s. So before a write is given up, the kernel is asked how much the peer
//! has taken ([`taken`]). Where it does not say (macOS; gVisor, whose
//! network stack leaves the count at zero and reports a socket writable
//! only once some 2 MB have gone), a driver that sends from the worker does:
//! to look is to poll the write, which sends whatever there is room for by
//! then, and [`TcpStream::sent_late`](giong::net::TcpStream::sent_late)
//! moves when it did. On Windows, and over Unix sockets (whose buffer is a
//! fraction of a megabyte), only the write's own news counts.
//!
//! Without a count, a look must not come often: to look is to poll the write,
//! which fills the socket up again, and the kernel then has no news until as
//! much has gone once more. Looks closer together than that would leave no
//! news to hear, and a client that reads all the time would be given up. So
//! after the first look that finds no count, the write gets a whole timeout.

use std::time::{Duration, Instant};

/// How often a write that waits is looked at within its timeout.
const LOOKS: u8 = 8;

/// Watches one write that waits. A peer that takes nothing is given up a
/// timeout after the first look: an eighth of the timeout late, and never
/// early. Nothing is asked of the kernel before the first look, so a write
/// that waits for a moment, as most do, costs no system call.
pub(crate) struct Stall {
    /// When to look next.
    look: Instant,
    /// What the peer had taken at the last look, if `known`: not before the
    /// first, nor where the system does not say. (Not an `Option`, which
    /// would make every HTTP/2 connection 8 bytes larger.)
    taken: u32,
    known: bool,
    /// Looks in a row that found the same number; or 1 after a look that found
    /// none.
    still: u8,
}

impl Stall {
    /// A write that begins to wait, or that moved, at `now`.
    pub(crate) fn new(now: Instant, timeout: Duration) -> Stall {
        Stall {
            look: now + timeout / u32::from(LOOKS),
            taken: 0,
            known: false,
            still: 0,
        }
    }

    /// When to call [`given_up`](Self::given_up).
    pub(crate) fn look_at(&self) -> Instant {
        self.look
    }

    /// The look at `now`: whether the peer took nothing for `timeout`. If
    /// not, there is a next look to wait for.
    pub(crate) fn given_up(&mut self, now: Instant, timeout: Duration, taken: Option<u32>) -> bool {
        let Some(taken) = taken else {
            // The second such look in a row: a whole timeout without news.
            let given_up = !self.known && self.still > 0;
            self.known = false;
            self.still = 1;
            self.look = now + timeout;
            return given_up;
        };
        if self.known && taken == self.taken {
            self.still += 1;
        } else {
            self.known = true;
            self.taken = taken;
            self.still = 0;
        }
        self.look = now + timeout / u32::from(LOOKS);
        self.still >= LOOKS
    }
}

/// How many bytes the peer of the TCP connection `fd` has taken so far, in
/// the low 32 bits: what its side of the connection acknowledged. `None`
/// where the system does not say, or says 0: gVisor always does, whatever
/// the peer took. Not what the socket still holds: that is the same again
/// whenever the write filled it up in between.
#[cfg(target_os = "linux")]
pub(crate) fn taken(fd: i32) -> Option<u32> {
    /// Where the kernel's `struct tcp_info` has `tcpi_bytes_acked`, a u64
    /// (Linux 4.1 and newer). The libc crate's struct ends before it.
    const AT: usize = 120;
    let mut info = [0u8; AT + 8];
    let mut len = info.len() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to `info`, which has
    // that many. Any descriptor but an open TCP socket only fails the call.
    let failed = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut len,
        )
    } != 0;
    if failed || (len as usize) < info.len() {
        return None;
    }
    let acked = u64::from_ne_bytes(info[AT..].try_into().expect("8 bytes"));
    (acked != 0).then_some(acked as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(8);

    /// Looks at `counts` one after the other, each when it is due: how long
    /// after the write began to wait it was given up, if it was.
    fn given_up_after(counts: impl IntoIterator<Item = Option<u32>>) -> Option<Duration> {
        let start = Instant::now();
        let mut stall = Stall::new(start, TIMEOUT);
        for taken in counts {
            let now = stall.look_at();
            if stall.given_up(now, TIMEOUT, taken) {
                return Some(now - start);
            }
        }
        None
    }

    #[test]
    fn a_peer_that_takes_nothing_is_given_up_after_the_timeout() {
        // From the first look on, which is the first that can tell.
        let still = given_up_after([Some(1000); 100]).unwrap();
        assert_eq!(still, TIMEOUT + TIMEOUT / 8);
        // Where the system does not say, only the write's own news counts.
        assert_eq!(given_up_after([None; 100]), Some(TIMEOUT * 9 / 8));
        // It said nothing until the peer took its first bytes.
        let late = [None, Some(1), Some(1)];
        assert_eq!(given_up_after(late), None);
    }

    /// Without a count, a look at the write must not hide the news that it
    /// moved: a system may report a socket writable once megabytes have gone,
    /// and each look fills it up again.
    #[test]
    fn looks_do_not_hide_the_news_of_a_write_that_moves() {
        // How long after the last poll of the write the kernel has news.
        let given_up_with = |news: Duration| {
            let start = Instant::now();
            let mut stall = Stall::new(start, TIMEOUT);
            let mut polled = start;
            while polled - start < TIMEOUT * 100 {
                let look = stall.look_at();
                if polled + news < look {
                    polled += news;
                    stall = Stall::new(polled, TIMEOUT);
                } else {
                    polled = look;
                    if stall.given_up(look, TIMEOUT, None) {
                        return true;
                    }
                }
            }
            false
        };
        for sixteenths in 1..16 {
            let news = TIMEOUT * sixteenths / 16;
            assert!(!given_up_with(news), "news every {news:?}");
        }
        assert!(given_up_with(TIMEOUT * 17 / 16));
    }

    #[test]
    fn a_peer_that_takes_something_within_each_timeout_is_not_given_up() {
        // One byte in seven looks out of eight's time.
        assert_eq!(given_up_after((0..1000).map(|i| Some(i / 8))), None);
        // It stops: a timeout from the last change on.
        let stops = (0..100).map(|i| Some(i.min(10)));
        assert_eq!(given_up_after(stops), Some(TIMEOUT * 19 / 8));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_says_what_a_peer_has_taken() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut ours = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _theirs = listener.accept().unwrap();
        let before = taken(ours.as_raw_fd()).unwrap();
        ours.write_all(&[7; 3000]).unwrap();
        // Acknowledged as soon as the other side's kernel has them.
        let start = Instant::now();
        while taken(ours.as_raw_fd()).unwrap() != before + 3000 {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1));
        }
        // Not a TCP socket: no answer.
        let (unix, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(taken(unix.as_raw_fd()), None);
        assert_eq!(taken(-1), None);
    }
}
