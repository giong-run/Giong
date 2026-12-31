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
//! # Which worker takes a connection
//!
//! The old process sends over one stream per accept loop, and the kernel
//! gives a stream to any accept loop of the new process that waits for one,
//! often the same for all. So the loop that reads a batch does not keep it:
//! it deals the connections round, one at a time, to every accept loop of
//! its process that serves the same path and kind ([`deal`]), each of which
//! takes its share up on its own worker. The batch is acknowledged once all
//! of them run. A loop leaves the round at its shutdown; what a loop did
//! not take (it ended, its slots are full, or its worker did not come to it
//! within [`TAKE_WITHIN`]) is dealt to the others, and what nobody takes
//! waits for a slot of the loop that read the batch.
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
use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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
    /// Nanoseconds from having received connections to having them all run
    /// in the new process, on whichever of its workers.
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

/// A hand-over path of this process.
struct Bound {
    path: PathBuf,
    listener: std::os::unix::net::UnixListener,
    /// The accept loops that take connections over from it.
    takers: Vec<Taker>,
    /// How many connections were dealt to them: whose turn it is.
    dealt: usize,
}

/// An accept loop that takes connections over, as the others know it.
#[derive(Clone)]
struct Taker {
    id: usize,
    kind: u8,
    runtime: giong::Handle,
    worker: usize,
    /// Shares it did not come to in time, and has not come to since: while
    /// there are any it is left out, so that each batch need not wait for it.
    missed: Arc<AtomicUsize>,
}

static BOUND: Mutex<Vec<Bound>> = Mutex::new(Vec::new());

fn bound() -> MutexGuard<'static, Vec<Bound>> {
    BOUND.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection received and not yet taken up.
pub(crate) type Incoming = (OwnedFd, Secret);

/// The connections dealt to one accept loop that it has not taken up yet.
pub(crate) struct Share(Mutex<Dealt>);

#[derive(Default)]
struct Dealt {
    conns: Vec<Incoming>,
    /// The loop came to it.
    came: bool,
    /// It was taken back before that ([`Taker::missed`]).
    missed: bool,
}

impl Share {
    fn lock(&self) -> MutexGuard<'_, Dealt> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn next(&self) -> Option<Incoming> {
        self.lock().conns.pop()
    }
}

/// Takes up what it can of a share at once, on the accept loop's worker.
type TakeUp = Rc<dyn Fn(&Share)>;

thread_local! {
    /// The accept loops of this worker that take connections over, by
    /// [`Taker::id`].
    static HERE: RefCell<Vec<(usize, TakeUp)>> = const { RefCell::new(Vec::new()) };
}

/// An accept loop's place in the round of [`deal`], until dropped.
pub(crate) struct InRound(usize);

impl Drop for InRound {
    fn drop(&mut self) {
        for b in bound().iter_mut() {
            b.takers.retain(|t| t.id != self.0);
        }
        // Dropped outside the borrow, and not at all once the thread's
        // locals are gone.
        let left = HERE.try_with(|here| {
            let mut here = here.borrow_mut();
            let at = here.iter().position(|(id, _)| *id == self.0)?;
            Some(here.swap_remove(at))
        });
        drop(left);
    }
}

/// Puts the calling accept loop, which has the [`listener`] of `path`, into
/// the round of [`deal`]: its share of each batch is given to `take_up`.
pub(crate) fn join_round(path: &Path, kind: u8, take_up: TakeUp) -> InRound {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    HERE.with(|here| here.borrow_mut().push((id, take_up)));
    if let Some(b) = bound().iter_mut().find(|b| b.path == path) {
        b.takers.push(Taker {
            id,
            kind,
            runtime: giong::handle(),
            worker: giong::worker_id(),
            missed: Arc::default(),
        });
    }
    InRound(id)
}

/// How long an accept loop has to take its share up ([`deal`]). A worker
/// held up in one task must not keep the others' connections, and the old
/// process, waiting: after this its share is dealt to the other loops, and
/// it gets no other until it has come.
pub(crate) const TAKE_WITHIN: Duration = Duration::from_secs(1);

/// Deals a batch round the accept loops of this process that serve `kind`
/// at `path`, a connection each in turn, and returns once they took them up.
/// What a loop leaves (it ended, is full, or did not come to it `within`
/// that time) is dealt again to those that left nothing. Returns what
/// nobody took: the caller's to take up.
///
/// Not cancel safe: connections still here when it is dropped close.
pub(crate) async fn deal(
    path: &Path,
    kind: u8,
    mut batch: Vec<Incoming>,
    within: Duration,
) -> Vec<Incoming> {
    let (mut takers, mut turn) = {
        let mut bound = bound();
        let Some(b) = bound.iter_mut().find(|b| b.path == path) else {
            return batch;
        };
        let takers: Vec<_> = (b.takers.iter())
            .filter(|t| t.kind == kind && t.missed.load(Ordering::Relaxed) == 0)
            .cloned()
            .collect();
        let turn = b.dealt;
        b.dealt = turn.wrapping_add(batch.len());
        (takers, turn)
    };
    while !batch.is_empty() && !takers.is_empty() {
        let mut shares: Vec<Vec<Incoming>> = Vec::new();
        shares.resize_with(takers.len(), Vec::new);
        for conn in batch.drain(..) {
            shares[turn % takers.len()].push(conn);
            turn = turn.wrapping_add(1);
        }
        let asked: Vec<_> = (takers.into_iter().zip(shares))
            .map(|(taker, conns)| {
                let asked = (!conns.is_empty()).then(|| ask(&taker, conns));
                (taker, asked)
            })
            .collect();
        let deadline = Instant::now() + within;
        takers = Vec::new();
        for (taker, asked) in asked {
            if let Some((share, came)) = asked {
                let left = deadline.saturating_duration_since(Instant::now());
                let _ = giong::time::timeout(left, came).await;
                // Whether it came, was cancelled with its worker or is late:
                // what is still in the share was not taken up, and once out
                // of it cannot be.
                let mut share = share.lock();
                if !share.came {
                    share.missed = true;
                    taker.missed.fetch_add(1, Ordering::Relaxed);
                }
                if !share.conns.is_empty() {
                    batch.append(&mut share.conns);
                    continue;
                }
            }
            takers.push(taker);
        }
    }
    batch
}

/// Has an accept loop take up `conns`, on its worker.
fn ask(taker: &Taker, conns: Vec<Incoming>) -> (Arc<Share>, giong::RemoteJoinHandle<()>) {
    let share = Arc::new(Share(Mutex::new(Dealt {
        conns,
        ..Dealt::default()
    })));
    let (id, missed, its) = (taker.id, taker.missed.clone(), share.clone());
    let came = taker.runtime.spawn_on(taker.worker, move || {
        {
            let mut share = its.lock();
            share.came = true;
            if share.missed {
                missed.fetch_sub(1, Ordering::Relaxed);
            }
        }
        // Not under the borrow: taking up starts tasks.
        let take_up = HERE.with(|here| {
            let here = here.borrow();
            let found = here.iter().find(|(i, _)| *i == id);
            found.map(|(_, take_up)| take_up.clone())
        });
        if let Some(take_up) = take_up {
            take_up(&its);
        }
        std::future::ready(())
    });
    (share, came)
}

/// The listening socket at `path` that old processes hand their connections
/// to, shared by every accept loop of this process (each gets a duplicate,
/// as all accept from one queue). Bound once per path.
///
/// Under a capability grant the path has to lie in a directory it allows
/// changing, with no link on the way, and is made absolute, without `..`. The
/// one returned is what [`join_round`] and [`deal`] know the socket by.
pub(crate) fn listener(path: &Path) -> io::Result<(UnixListener, PathBuf)> {
    let entry = giong::companion::EntryAt::new(path, "create")?;
    let mut bound = bound();
    if let Some(b) = bound.iter().find(|b| b.path == entry.real()) {
        let l = UnixListener::from_std(b.listener.try_clone()?);
        return Ok((l, b.path.clone()));
    }
    // Bound beside the path, then renamed over it: the path always leads to
    // a process that listens (the old one until the rename).
    let l = entry.with(|path| {
        let mut beside = path.as_os_str().to_owned();
        // SAFETY: plain system call.
        beside.push(format!(".{}", unsafe { libc::getpid() }));
        let beside = PathBuf::from(beside);
        let _ = std::fs::remove_file(&beside);
        let l = std::os::unix::net::UnixListener::bind(&beside)?;
        std::fs::rename(&beside, path)?;
        Ok(l)
    })?;
    let path = entry.real().to_path_buf();
    bound.push(Bound {
        path: path.clone(),
        listener: l.try_clone()?,
        takers: Vec::new(),
        dealt: 0,
    });
    Ok((UnixListener::from_std(l), path))
}

/// Receives the connections an old process's accept loop sends on
/// `stream`, and hands each batch to `adopt` (their descriptors and states);
/// once that has taken them up, acknowledges. Ends when the old process
/// closes its side.
pub(crate) async fn receive<F, Fut>(stream: UnixStream, kind: u8, adopt: F) -> io::Result<()>
where
    F: Fn(Vec<Incoming>) -> Fut,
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
        let start = Instant::now();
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
        adopt(fds.drain(..count).zip(states).collect()).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Only a hang takes this long.
    const LONG: Duration = Duration::from_secs(60);

    fn batch(n: usize) -> Vec<Incoming> {
        let null = || std::fs::File::open("/dev/null").unwrap().into();
        (0..n).map(|_| (null(), Secret(Vec::new()))).collect()
    }

    fn path(name: &str) -> PathBuf {
        let pid = std::process::id();
        std::env::temp_dir().join(format!("giong-deal-{name}-{pid}"))
    }

    /// Runs three workers that serve `path`; worker `w` takes up at most
    /// `room[w]` connections. Once all are in the round, worker 0 runs
    /// `then`. How many connections each took up.
    fn round<Fut: Future<Output = ()>>(
        path: &Path,
        room: [usize; 3],
        then: impl Fn(PathBuf) -> Fut + Send + Sync + 'static,
    ) -> [usize; 3] {
        let took: Arc<[AtomicUsize; 3]> = Arc::default();
        let (path_, took_, then) = (path.to_path_buf(), took.clone(), Arc::new(then));
        let joined = Arc::new(AtomicUsize::new(0));
        let rt = giong::Builder::new().workers(3).build().unwrap();
        rt.run(move |worker| {
            let (path, took, then) = (path_.clone(), took_.clone(), then.clone());
            let joined = joined.clone();
            async move {
                let _listener = listener(&path).unwrap();
                let take_up = move |share: &Share| {
                    while took[worker].load(Ordering::Relaxed) < room[worker] {
                        if share.next().is_none() {
                            return;
                        }
                        took[worker].fetch_add(1, Ordering::Relaxed);
                    }
                };
                let _round = join_round(&path, KIND_TCP, Rc::new(take_up));
                joined.fetch_add(1, Ordering::SeqCst);
                if worker == 0 {
                    while joined.load(Ordering::SeqCst) < 3 {
                        giong::yield_now().await;
                    }
                    then(path).await;
                    giong::handle().shutdown();
                }
                giong::shutdown_signal().await;
            }
        })
        .unwrap();
        let _ = std::fs::remove_file(path);
        assert!(bound()
            .iter()
            .all(|b| b.path != path || b.takers.is_empty()));
        [0, 1, 2].map(|w| took[w].load(Ordering::Relaxed))
    }

    /// Batches of any size, one connection at a time included, keep the
    /// round even; a batch of another kind has nobody to take it.
    #[test]
    fn a_batch_is_dealt_round_the_accept_loops() {
        let took = round(&path("even"), [usize::MAX; 3], |path| async move {
            for n in [1, 1, 1, 7, 128, 1, 4, 1] {
                assert!(deal(&path, KIND_TCP, batch(n), LONG).await.is_empty());
            }
            assert_eq!(deal(&path, KIND_TLS, batch(5), LONG).await.len(), 5);
        });
        assert_eq!(took, [48; 3]);
    }

    /// What an accept loop has no room for goes to the others, and what none
    /// has room for comes back.
    #[test]
    fn connections_a_full_accept_loop_leaves_go_to_the_others() {
        let took = round(&path("full"), [20, 9, 3], |path| async move {
            assert!(deal(&path, KIND_TCP, batch(30), LONG).await.is_empty());
            assert_eq!(deal(&path, KIND_TCP, batch(30), LONG).await.len(), 28);
        });
        assert_eq!(took, [20, 9, 3]);
    }

    /// A worker held up in one task does not keep its share, nor is it given
    /// more until it runs again.
    #[test]
    fn a_held_up_worker_does_not_keep_its_share() {
        let took = round(&path("held"), [usize::MAX; 3], |path| async move {
            let (held_tx, held) = mpsc::channel();
            let (free, freed) = mpsc::channel::<()>();
            let blocked = giong::handle().spawn_on(1, move || async move {
                held_tx.send(()).unwrap();
                let _ = freed.recv();
            });
            held.recv().unwrap();
            let missed = |worker: usize| {
                let bound = bound();
                let b = bound.iter().find(|b| b.path == path).unwrap();
                let taker = b.takers.iter().find(|t| t.worker == worker).unwrap();
                taker.missed.load(Ordering::Relaxed)
            };
            // The others may be late too, on a machine that stops: then
            // some come back.
            let _ = deal(&path, KIND_TCP, batch(30), Duration::from_millis(20)).await;
            assert_eq!(missed(1), 1);
            // Only a wait for worker 1 would take this long.
            let _ = deal(&path, KIND_TCP, batch(30), LONG).await;
            assert_eq!(missed(1), 1);
            drop(free);
            blocked.await.unwrap();
            while (0..3).any(|w| missed(w) != 0) {
                giong::yield_now().await;
            }
            assert!(deal(&path, KIND_TCP, batch(3), LONG).await.is_empty());
        });
        assert_eq!(took[1], 1);
    }

    /// Binding the path removes, makes and renames files there.
    #[cfg(feature = "unstable-grants")]
    #[test]
    fn the_hand_over_path_needs_a_grant() {
        use giong::error::{code, Code};
        use giong::grant::{Access, Grant};
        // A rule names no link, and the directory is behind one on macOS.
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let base = tmp.join(format!("giong-handoff-g-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in")).unwrap();
        std::fs::create_dir_all(base.join("out")).unwrap();
        let (dir, out) = (base.join("in"), base.join("out"));
        std::fs::write(out.join("victim"), "victim").unwrap();
        std::os::unix::fs::symlink(&out, dir.join("link")).unwrap();
        let grant = Grant::builder("one directory")
            .files(&dir, Access::ReadWrite)
            .build()
            .unwrap();
        let work = async {
            for path in [out.join("victim"), dir.join("link/victim"), out.join("new")] {
                let e = listener(&path).map(drop).expect_err("it was bound");
                assert_eq!(code(&e), Some(Code::GrantDenied), "{e}");
            }
            listener(&dir.join("handoff.sock")).map(drop)
        };
        giong::block_on(grant.scope(|| work)).unwrap();
        assert_eq!(std::fs::read(out.join("victim")).unwrap(), b"victim");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The socket is bound, and moved into place, in the directory the grant
    /// was built for, also when another directory has taken its name.
    #[cfg(feature = "unstable-grants")]
    #[test]
    fn the_hand_over_socket_is_bound_where_it_was_granted() {
        use giong::grant::{Access, Grant};
        // A rule names no link, and the directory is behind one on macOS.
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let base = tmp.join(format!("giong-handoff-d-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("run")).unwrap();
        let (dir, moved) = (base.join("run"), base.join("moved"));
        let grant = Grant::builder("one directory")
            .files(&dir, Access::ReadWrite)
            .build()
            .unwrap();
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let work = async { listener(&dir.join("handoff.sock")).map(drop) };
        giong::block_on(grant.scope(|| work)).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let names = std::fs::read_dir(&moved).unwrap();
        let names: Vec<_> = names.map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["handoff.sock"]);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
