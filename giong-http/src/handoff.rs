//! Handing live HTTP/1.1 connections to a new process on deploy
//! (`unstable-handoff`, Linux).
//!
//! # What moves
//!
//! Most servers that reload (nginx, HAProxy, Envoy's hot restart,
//! Cloudflare's ecdysis) pass their *listening* sockets to the new process;
//! established connections stay with the old one until it exits, and their
//! clients then connect again: a TCP handshake, a TLS handshake (more costly
//! with post-quantum key exchange), and a cold start on the new process,
//! all at once for every keep-alive client. (MOSN, a proxy, has passed
//! established connections as well since 2020.) Here the old process
//! also hands over its idle HTTP/1.1 connections, plain and TLS: the socket's
//! descriptor (`SCM_RIGHTS`) and, for TLS, the record state giong-tls keeps
//! after the handshake (`giong_tls::TlsStream::detach`, about 100 bytes).
//! The new process goes on with each connection where the old one stopped;
//! the client sees nothing.
//!
//! # How
//!
//! `Server::handoff_path(path)` names a Unix socket path. A server that
//! starts with it binds the path (replacing it atomically: bind beside it,
//! then `rename`), so the next deploy's process finds it there; the old
//! process, at its shutdown, connects to the path and so reaches the newest
//! process that bound it. Each of the old process's accept loops (one per
//! worker) then:
//!
//! 1. stops accepting (the listening socket is shared with the new process,
//!    by systemd socket activation or a supervisor, as for any zero-drop
//!    restart);
//! 2. takes every parked connection out of the driver (its armed receive
//!    cancelled, the bytes it had received kept with the connection), sends
//!    them in batches of at most [`BATCH`] descriptors, and waits for each
//!    batch's acknowledgement;
//! 3. lets connections that were busy finish their request (their response
//!    keeps the connection open: no `Connection: close`) and park at once,
//!    then sends them too, until it has none left.
//!
//! A connection that cannot move (HTTP/2, kernel TLS, TLS 1.2, a request
//! still being answered when the runtime's grace runs out, records waiting
//! to be sent) ends as at any shutdown. If the path does not answer, or
//! answers with the process itself (no newer process started), the old
//! process shuts down as it would without a hand-over, quietly; any other
//! failure is printed on stderr with its code (`GIONG-E0055` to
//! `GIONG-E0058`) and counted in [`handoff_stats`].
//!
//! # Who may receive
//!
//! TLS state carries the connection's traffic keys. Before sending anything
//! the old process checks the process that bound the path, through the
//! kernel's record of the connected socket (`SO_PEERCRED`, then a pidfd so
//! that a reused process id cannot pass): same effective user, not itself,
//! and the same executable file as its own (`/proc/<pid>/exe`, compared by
//! device and inode), or the one `Server::handoff_allow_exe` names. A
//! refusal is `GIONG-E0055`. The receiver checks the sender's user too.
//! Keep the path in a directory only the service's user can write.
//!
//! A process that can pass these checks runs as the same user from the same
//! binary, and could read the old process's memory with `ptrace` unless
//! `kernel.yama.ptrace_scope` forbids it; the hand-over gives it nothing
//! more in that case. With `ptrace_scope` at 1 or more it does: the
//! executable check is what keeps another program of the same user out.
//!
//! The state is zeroed in memory as soon as it is sent (and on the
//! receiving side as soon as the stream is rebuilt). It crosses the kernel
//! in a Unix socket's buffer only.
//!
//! # Wire format (version 1)
//!
//! Old to new, per batch: `u32` length of what follows, `u8` version, `u8`
//! kind (0 TCP, 1 TLS), `u16` count, then per connection `u32` length and
//! its state (TCP: bytes received and not read; TLS: giong-tls' state); the
//! batch's descriptors travel with its first byte, in the same order. New
//! to old: `u16` count, per batch, once its connections run. The old
//! process closes its side when it has no connection left.

use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use giong::error::{Code, Error};
use giong::net::{UnixListener, UnixStream};

/// What a server's accept loops hand over with: `Server::handoff_path`
/// and `Server::handoff_allow_exe`.
#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) path: PathBuf,
    pub(crate) allow_exe: Option<PathBuf>,
}

/// The most connections in one batch (one message; Linux takes up to 253
/// descriptors in one).
pub(crate) const BATCH: usize = 128;

const VERSION: u8 = 1;
pub(crate) const KIND_TCP: u8 = 0;
pub(crate) const KIND_TLS: u8 = 1;

/// The longest batch accepted (a TLS state is ~100 bytes, plus at most
/// 64 KiB of received bytes per connection).
const MAX_BATCH_BYTES: usize = 32 << 20;

/// Bytes zeroed when dropped: a connection's state on its way.
pub(crate) struct Secret(pub(crate) Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        let ptr = self.0.as_mut_ptr();
        for i in 0..cap {
            // SAFETY: within the vector's allocation; volatile, so that the
            // writes are kept.
            unsafe { std::ptr::write_volatile(ptr.add(i), 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// A connection taken out of the old process, waiting to be sent.
pub(crate) struct Outgoing {
    pub(crate) fd: OwnedFd,
    pub(crate) state: Secret,
}

/// What this process has handed over and taken up so far, from
/// [`handoff_stats`]: counts and time spent, summed over every server of
/// the process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HandoffStats {
    /// Connections sent and acknowledged.
    pub sent: u64,
    /// Connections that could not move and were closed instead.
    pub dropped: u64,
    /// Connections taken up from an old process.
    pub adopted: u64,
    /// Bytes of state sent (headers and per-connection lengths included).
    pub state_bytes: u64,
    /// Nanoseconds spent taking connections out of the driver and sending
    /// them, acknowledgements included.
    pub send_ns: u64,
    /// Nanoseconds spent rebuilding connections in the new process.
    pub adopt_ns: u64,
    /// Of `send_ns`: taking connections out of the driver (and the TLS
    /// state out of the stream).
    pub detach_ns: u64,
    /// Batches sent.
    pub batches: u64,
    /// Hand-overs that failed, on either side (not counting a shutdown
    /// with no newer process to hand to).
    pub failures: u64,
    /// The code of the latest failure: `GIONG-E0055` to `GIONG-E0058`, or
    /// `None` for an I/O error without one.
    pub last_failure: Option<Code>,
}

static STATS: Mutex<HandoffStats> = Mutex::new(HandoffStats {
    sent: 0,
    dropped: 0,
    adopted: 0,
    state_bytes: 0,
    send_ns: 0,
    adopt_ns: 0,
    detach_ns: 0,
    batches: 0,
    failures: 0,
    last_failure: None,
});

/// What this process has handed over to a newer process of the service and
/// taken up from an older one so far (`Server::handoff_path`): connections,
/// bytes, time, and failures with their codes.
///
/// ```no_run
/// // At the end of `main`, after the runtime shut down:
/// let stats = giong_http::handoff_stats();
/// eprintln!("handed over {} connections ({} closed instead)", stats.sent, stats.dropped);
/// ```
pub fn handoff_stats() -> HandoffStats {
    *STATS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn note(f: impl FnOnce(&mut HandoffStats)) {
    f(&mut STATS.lock().unwrap_or_else(|e| e.into_inner()));
}

/// Counts a failed hand-over, with its code.
pub(crate) fn note_failure(e: &io::Error) {
    let code = giong::error::code(e);
    note(|s| {
        s.failures += 1;
        s.last_failure = code;
    });
}

fn refused(why: impl Into<Cow<'static, str>>) -> io::Error {
    Error::new(
        Code::HandoffRefused,
        why,
        "run the new process as the same user from the same executable, or name its file with \
         Server::handoff_allow_exe.",
    )
    .into()
}

fn unreadable(why: impl Into<Cow<'static, str>>) -> io::Error {
    Error::new(
        Code::HandoffFormat,
        why,
        "deploy builds that write the same hand-over format, with the same listeners in the same \
         order.",
    )
    .into()
}

fn broken(why: impl Into<Cow<'static, str>>) -> io::Error {
    Error::new(
        Code::HandoffBroken,
        why,
        "keep the new process running until the old one has handed over; see its stderr for why \
         it stopped.",
    )
    .into()
}

/// An I/O error on the hand-over socket, as a broken hand-over.
fn broken_by(e: io::Error) -> io::Error {
    if giong::error::code(&e).is_some() {
        return e;
    }
    let msg = format!("the hand-over socket failed: {e}");
    Error::new(
        Code::HandoffBroken,
        msg,
        "keep the new process running until the old one has handed over; see its stderr for why \
         it stopped.",
    )
    .with_source(e)
    .into()
}

/// `(device, inode)` of the executable of the process `pidfd` refers to,
/// read through `/proc/<pid>/exe` and checked against the pidfd after the
/// read, so that a process that exited and whose id was reused meanwhile is
/// not taken for it.
fn exe_of(pid: i32, pidfd: &OwnedFd) -> io::Result<(u64, u64)> {
    let meta = std::fs::metadata(format!("/proc/{pid}/exe"))?;
    // The pidfd still refers to a live process with this id: signal 0 to it.
    // SAFETY: a valid pidfd, signal 0 (no signal is sent), no info.
    let alive = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if alive != 0 {
        let e = io::Error::last_os_error();
        return Err(refused(if e.raw_os_error() == Some(libc::ESRCH) {
            format!("process {pid} at the hand-over path exited during the check")
        } else {
            format!(
                "process {pid} at the hand-over path cannot be checked (pidfd_send_signal: {e})"
            )
        }));
    }
    Ok((meta.dev(), meta.ino()))
}

/// A pidfd of the peer of `sock`: `SO_PEERPIDFD` (Linux 6.5), else
/// `pidfd_open` of its `SO_PEERCRED` pid (Linux 5.3; racy only if that
/// process exits and its id is reused between the two calls).
fn peer_pidfd(sock: BorrowedFd<'_>, pid: i32) -> io::Result<OwnedFd> {
    const SO_PEERPIDFD: libc::c_int = 77;
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: an int-sized option read into an int.
    let res = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&mut fd as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if res == 0 && fd >= 0 {
        // SAFETY: the kernel gave this process a new pidfd.
        return Ok(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) });
    }
    // SAFETY: plain system call.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    Ok(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd as i32) })
}

/// Checks the process at the other end of `stream` may take this
/// process's connections (see the module documentation). `Ok(false)`: the
/// other end is this process (no newer one bound the path).
fn check_receiver(stream: &UnixStream, allow_exe: Option<&Path>) -> io::Result<bool> {
    let cred = stream.peer_cred()?;
    // SAFETY: plain system calls.
    let (uid, pid) = unsafe { (libc::geteuid(), libc::getpid()) };
    if cred.uid != uid {
        return Err(refused(format!(
            "the process at the hand-over path runs as user {}, not {uid}",
            cred.uid
        )));
    }
    if cred.pid == pid {
        return Ok(false);
    }
    if cred.pid <= 0 {
        return Err(refused("the process at the hand-over path is not visible"));
    }
    let pidfd = peer_pidfd(stream.as_fd(), cred.pid).map_err(|e| {
        refused(format!(
            "the process at the hand-over path cannot be checked: {e}"
        ))
    })?;
    let theirs = exe_of(cred.pid, &pidfd).map_err(|e| match giong::error::code(&e) {
        Some(_) => e,
        None => refused(format!(
            "the executable of process {} cannot be read: {e}",
            cred.pid
        )),
    })?;
    let (allowed, named) = match allow_exe {
        Some(path) => (std::fs::metadata(path), path.display().to_string()),
        None => (
            std::fs::metadata("/proc/self/exe"),
            "this process's executable".to_string(),
        ),
    };
    let allowed = allowed.map_err(|e| refused(format!("{named} cannot be read: {e}")))?;
    if theirs != (allowed.dev(), allowed.ino()) {
        return Err(refused(format!(
            "process {} at the hand-over path runs another executable than {named}",
            cred.pid
        )));
    }
    Ok(true)
}

/// Connects to the process that bound the hand-over path and checks it may
/// take this process's connections. `None`: no newer process to hand to
/// (nothing at the path, nothing listening, or this process itself).
pub(crate) async fn connect(cfg: &Config) -> io::Result<Option<UnixStream>> {
    let stream = match UnixStream::connect(&cfg.path).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(broken_by(e)),
    };
    if !check_receiver(&stream, cfg.allow_exe.as_deref())? {
        return Ok(None);
    }
    Ok(Some(stream))
}

/// Sends a batch of connections of one kind and waits for its
/// acknowledgement. On `Err` the receiver may or may not have taken them;
/// it acknowledges only once it runs them, so the caller may take them up
/// again only if no acknowledgement can come (the stream is broken).
pub(crate) async fn send_batch(
    stream: &UnixStream,
    kind: u8,
    batch: &[Outgoing],
) -> io::Result<()> {
    let mut msg = Vec::with_capacity(8 + batch.iter().map(|o| 4 + o.state.0.len()).sum::<usize>());
    msg.extend_from_slice(&[0; 4]);
    msg.push(VERSION);
    msg.push(kind);
    msg.extend_from_slice(&(batch.len() as u16).to_be_bytes());
    for out in batch {
        msg.extend_from_slice(&(out.state.0.len() as u32).to_be_bytes());
        msg.extend_from_slice(&out.state.0);
    }
    let len = (msg.len() - 4) as u32;
    msg[..4].copy_from_slice(&len.to_be_bytes());
    let mut msg = Secret(msg);
    let total = msg.0.len();
    let fds: Vec<BorrowedFd<'_>> = batch.iter().map(|o| o.fd.as_fd()).collect();
    // The buffers go to the driver and come back, to be zeroed here.
    let (res, back) = stream.send_with_fds(std::mem::take(&mut msg.0), &fds).await;
    msg.0 = back;
    let sent = res.map_err(broken_by)?;
    if sent < total {
        let mut rest = Secret(msg.0[sent..].to_vec());
        let (res, back) = stream.write_all(std::mem::take(&mut rest.0)).await;
        rest.0 = back;
        res.map_err(broken_by)?;
    }
    note(|s| s.state_bytes += total as u64);
    let mut ack = [0u8; 2];
    let mut got = 0;
    while got < 2 {
        let (res, buf) = stream.read(vec![0u8; 2 - got]).await;
        let n = res.map_err(broken_by)?;
        if n == 0 {
            return Err(broken(
                "the new process closed the hand-over before acknowledging a batch",
            ));
        }
        ack[got..got + n].copy_from_slice(&buf[..n]);
        got += n;
    }
    let acked = u16::from_be_bytes(ack);
    if usize::from(acked) != batch.len() {
        return Err(broken(format!(
            "the new process acknowledged {acked} connections of a batch of {}",
            batch.len()
        )));
    }
    Ok(())
}

/// The listening socket at `path` that old processes hand their connections
/// to, shared by every accept loop of this process (each gets a duplicate,
/// as all accept from one queue). Bound once per path.
pub(crate) fn listener(path: &Path) -> io::Result<UnixListener> {
    static BOUND: OnceLock<Mutex<Vec<(PathBuf, std::os::unix::net::UnixListener)>>> =
        OnceLock::new();
    let bound = BOUND.get_or_init(|| Mutex::new(Vec::new()));
    let mut bound = bound.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, l)) = bound.iter().find(|(p, _)| p == path) {
        return Ok(UnixListener::from_std(l.try_clone()?));
    }
    // Bound beside the path, then renamed over it: the path always leads to
    // a process that listens (the old one until the rename).
    let mut beside = path.as_os_str().to_owned();
    // SAFETY: plain system call.
    beside.push(format!(".{}", unsafe { libc::getpid() }));
    let beside = PathBuf::from(beside);
    let _ = std::fs::remove_file(&beside);
    let l = std::os::unix::net::UnixListener::bind(&beside)?;
    std::fs::rename(&beside, path)?;
    bound.push((path.to_path_buf(), l.try_clone()?));
    Ok(UnixListener::from_std(l))
}

/// Receives the connections an old process's accept loop sends on
/// `stream`, and hands each to `adopt` (its descriptor and state); after
/// each batch, acknowledges. Ends when the old process closes its side.
pub(crate) async fn receive<F, Fut>(stream: UnixStream, kind: u8, adopt: F) -> io::Result<()>
where
    F: Fn(OwnedFd, Secret) -> Fut,
    Fut: Future<Output = ()>,
{
    let cred = stream.peer_cred().map_err(broken_by)?;
    // SAFETY: plain system call.
    let uid = unsafe { libc::geteuid() };
    if cred.uid != uid {
        return Err(refused(format!(
            "a hand-over from process {} of user {}, not {uid}",
            cred.pid, cred.uid
        )));
    }
    let mut buf = Secret(Vec::new());
    let mut fds: Vec<OwnedFd> = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        // A whole batch: its length, then that many bytes.
        let need = |buf: &Vec<u8>| -> Option<usize> {
            let len = u32::from_be_bytes(buf.get(..4)?.try_into().ok()?) as usize;
            Some(4 + len)
        };
        while need(&buf.0).map_or(true, |n| buf.0.len() < n) {
            if need(&buf.0).is_some_and(|n| n > MAX_BATCH_BYTES) {
                return Err(unreadable("a batch over 32 MiB"));
            }
            let (res, back) = stream.recv_with_fds(chunk).await;
            chunk = back;
            let (n, got) = res.map_err(broken_by)?;
            fds.extend(got);
            if n == 0 {
                return if buf.0.is_empty() {
                    Ok(())
                } else {
                    Err(broken(
                        "the old process closed the hand-over in the middle of a batch",
                    ))
                };
            }
            buf.0.extend_from_slice(&chunk[..n]);
            // Wipe what passed through the receive buffer.
            chunk[..n].fill(0);
        }
        let end = need(&buf.0).expect("checked");
        let batch = &buf.0[4..end];
        let (&[version, got_kind, c0, c1], mut rest) = batch.split_at(4.min(batch.len())) else {
            return Err(unreadable("a batch without a header"));
        };
        if version != VERSION {
            return Err(unreadable(format!(
                "a batch in hand-over format {version}; this build reads format {VERSION}"
            )));
        }
        if got_kind != kind {
            let name = |k: u8| if k == KIND_TLS { "TLS" } else { "plain TCP" };
            return Err(unreadable(format!(
                "{} connections handed to an accept loop that serves {}",
                name(got_kind),
                name(kind)
            )));
        }
        let count = usize::from(u16::from_be_bytes([c0, c1]));
        if fds.len() < count {
            return Err(unreadable(format!(
                "a batch of {count} connections with {} descriptors",
                fds.len()
            )));
        }
        let start = std::time::Instant::now();
        let mut states = Vec::with_capacity(count);
        for _ in 0..count {
            let Some((len, after)) = rest.split_first_chunk::<4>() else {
                return Err(unreadable("a batch shorter than its connections"));
            };
            let len = u32::from_be_bytes(*len) as usize;
            if after.len() < len {
                return Err(unreadable("a connection's state past the end of its batch"));
            }
            states.push(Secret(after[..len].to_vec()));
            rest = &after[len..];
        }
        for (fd, state) in fds.drain(..count).zip(states) {
            adopt(fd, state).await;
        }
        note(|s| {
            s.adopted += count as u64;
            s.adopt_ns += start.elapsed().as_nanos() as u64;
        });
        // Zero the batch's bytes, then drop them.
        let rest = buf.0.split_off(end);
        drop(std::mem::replace(&mut buf, Secret(rest)));
        let (res, _) = stream
            .write_all((count as u16).to_be_bytes().to_vec())
            .await;
        res.map_err(broken_by)?;
    }
}
