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

use crate::server::Transport;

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
    /// The write's own news says nothing (see [`Stall::counts`]).
    counts: bool,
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
            counts: true,
            still: 0,
        }
    }

    /// When to call [`given_up`](Self::given_up).
    pub(crate) fn look_at(&self) -> Instant {
        self.look
    }

    /// Whether the kernel's count of what the peer acknowledged decides, as
    /// far as is known: until the first look, and after one that found it.
    /// That the write was polled again then says nothing. A write is polled
    /// for other reasons too, and while the system is short of memory for
    /// sockets it tries again and again without a byte moving.
    ///
    /// The count of late sends does not decide: it stands still while the
    /// peer takes all there is at once.
    pub(crate) fn counts(&self) -> bool {
        self.counts
    }

    /// [`given_up`](Self::given_up) for a write that is seen from outside
    /// (see [`counts`](Self::counts)).
    pub(crate) fn given_up_by<T: Transport>(
        &mut self,
        now: Instant,
        timeout: Duration,
        stream: &T,
    ) -> bool {
        let acknowledged = stream.acknowledged();
        self.counts = acknowledged.is_some();
        self.given_up(now, timeout, acknowledged.or_else(|| stream.taken()))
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
///
/// Only that it moves means something. Over Multipath TCP (a listener made
/// with `IPPROTO_MPTCP` and handed over) it is the sum of two counts: that of
/// the first path, which stands still once the peer goes on over another, and
/// that of the whole connection. `None` where the system does not say the
/// second (Linux before 5.16).
#[cfg(target_os = "linux")]
pub(crate) fn taken(fd: i32) -> Option<u32> {
    // The kernel's `struct tcp_info` up to `tcpi_bytes_acked` (Linux 4.1 and
    // newer; the libc crate's struct ends before it), and its `struct
    // mptcp_info` up to `mptcpi_snd_una`.
    let first_path = count_of::<128>(fd, libc::IPPROTO_TCP, libc::TCP_INFO)?;
    if first_path == 0 {
        return None;
    }
    let protocol = option_of::<4>(fd, libc::SOL_SOCKET, libc::SO_PROTOCOL)?;
    let connection = if i32::from_ne_bytes(protocol) == libc::IPPROTO_MPTCP {
        // Without it no count: that of the first path alone may stand still.
        count_of::<32>(fd, SOL_MPTCP, MPTCP_INFO)?
    } else {
        0
    };
    Some(first_path.wrapping_add(connection) as u32)
}

/// Not in the libc crate.
#[cfg(target_os = "linux")]
const SOL_MPTCP: i32 = 284;
#[cfg(target_os = "linux")]
const MPTCP_INFO: i32 = 1;

/// The u64 that ends the first `LEN` bytes of a socket option of `fd`.
#[cfg(target_os = "linux")]
fn count_of<const LEN: usize>(fd: i32, level: i32, option: i32) -> Option<u64> {
    let info = option_of::<LEN>(fd, level, option)?;
    info.last_chunk().map(|count| u64::from_ne_bytes(*count))
}

/// The first `LEN` bytes of a socket option of `fd`. `None` if `fd` has no
/// such option, or a shorter one.
#[cfg(target_os = "linux")]
fn option_of<const LEN: usize>(fd: i32, level: i32, option: i32) -> Option<[u8; LEN]> {
    let mut info = [0u8; LEN];
    let mut len = LEN as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to `info`, which has
    // that many. A descriptor without such an option only fails the call.
    let failed =
        unsafe { libc::getsockopt(fd, level, option, info.as_mut_ptr().cast(), &mut len) } != 0;
    (!failed && len as usize >= LEN).then_some(info)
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
        let (theirs, _) = listener.accept().unwrap();
        // Nothing was sent from this side, so its count is 0. That says
        // nothing: gVisor's is 0 whatever the peer took.
        assert_eq!(taken(theirs.as_raw_fd()), None);
        if std::env::var_os("GIONG_TEST_GVISOR").is_some() {
            return assert_eq!(taken(ours.as_raw_fd()), None);
        }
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

    /// The first path's count alone would stand still for a client that lost
    /// that path and goes on over another.
    #[cfg(target_os = "linux")]
    #[test]
    fn over_multipath_tcp_the_count_of_the_whole_connection_moves_it_too() {
        use std::io::Write;
        use std::net::{SocketAddr, TcpListener, TcpStream};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let socket = || {
            let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
            // SAFETY: takes no pointer, and gives a descriptor of our own.
            let fd = unsafe { libc::socket(libc::AF_INET, kind, libc::IPPROTO_MPTCP) };
            // SAFETY: the descriptor is open, and nothing else has it.
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let Some(listener) = socket() else {
            return eprintln!("skipped: no Multipath TCP");
        };
        // SAFETY: takes no pointer. Without an address the kernel picks a port.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let listener = TcpListener::from(listener);
        let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!("made with AF_INET")
        };
        let to = libc::sockaddr_in {
            sin_family: libc::AF_INET as _,
            sin_port: addr.port().to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
            },
            sin_zero: [0; 8],
        };
        let ours = socket().unwrap();
        // SAFETY: `to` is an address of the length given.
        let connected = unsafe {
            let len = std::mem::size_of_val(&to) as libc::socklen_t;
            libc::connect(ours.as_raw_fd(), std::ptr::from_ref(&to).cast(), len)
        };
        assert_eq!(connected, 0, "{}", std::io::Error::last_os_error());
        let ours = TcpStream::from(ours);
        let _theirs = listener.accept().unwrap();
        let count = || count_of::<32>(ours.as_raw_fd(), SOL_MPTCP, MPTCP_INFO);
        if count().is_none() {
            // Linux before 5.16, which counts the first path alone.
            assert!(count_of::<128>(ours.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO).is_some());
            assert_eq!(taken(ours.as_raw_fd()), None);
            return eprintln!("skipped: no count of a whole connection");
        }
        let connection = || count().unwrap();
        let before = (connection(), taken(ours.as_raw_fd()).unwrap());
        (&ours).write_all(&[7; 3000]).unwrap();
        // Both counts move by what the peer acknowledged.
        let start = Instant::now();
        while connection() != before.0 + 3000
            || taken(ours.as_raw_fd()).unwrap() != before.1.wrapping_add(6000)
        {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
