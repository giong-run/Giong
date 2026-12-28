//! The recorder and the replayer of one worker thread, and the hooks the
//! runtime calls.
//!
//! Every hook first reads [`MODE`], a thread-local byte: with recording and
//! replay off it is the only cost, and without the `unstable-record`
//! feature none of this is compiled.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use super::format::*;
use crate::buf::RecvBuf;
use crate::driver::{Driver, Io, MultiIo, MultiKind, MultiPoll, Start, ZeroCopyHold};
use crate::error::{Code, Error};
#[cfg(target_os = "linux")]
use crate::sys::RawSock;

const OFF: u8 = 0;
const RECORDING: u8 = 1;
const REPLAYING: u8 = 2;
/// Replay is over (the worker tears down, or replay failed): hooks answer
/// without reading the recording, and nothing reaches the kernel.
const INERT: u8 = 3;

/// Bytes gathered before they go to the writer thread.
const CHUNK: usize = 64 * 1024;
/// Chunks the writer may fall behind by before recording stops.
const BACKLOG: usize = 256;

/// Set once any thread of the process records or replays: until then
/// every hook is a load of this and a branch, and reads no thread-local.
static ANY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static MODE: Cell<u8> = const { Cell::new(OFF) };
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

enum Session {
    Record(Recorder),
    Replay(Replayer),
}

#[inline(always)]
fn any() -> bool {
    ANY.load(Ordering::Relaxed)
}

/// `true` if this thread records or replays.
#[inline(always)]
pub(crate) fn on() -> bool {
    // The thread-local is read out of line: the caller's fast path is one
    // load and a branch.
    any() && mode_is_on()
}

#[cold]
#[inline(never)]
fn mode_is_on() -> bool {
    MODE.with(Cell::get) != OFF
}

#[inline]
fn mode() -> u8 {
    MODE.with(Cell::get)
}

/// `true` if this thread replays (or has replayed and now tears down).
#[inline(always)]
pub(crate) fn replaying() -> bool {
    any() && mode_is_replay()
}

#[cold]
#[inline(never)]
fn mode_is_replay() -> bool {
    matches!(mode(), REPLAYING | INERT)
}

fn with_rec<R>(f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
    SESSION.with(|s| match s.borrow_mut().as_mut() {
        Some(Session::Record(r)) => Some(f(r)),
        _ => None,
    })
}

fn with_rep<R>(f: impl FnOnce(&mut Replayer) -> R) -> R {
    SESSION.with(|s| match s.borrow_mut().as_mut() {
        Some(Session::Replay(r)) => f(r),
        _ => unreachable!("giong: replay hook without a replay"),
    })
}

/// What a runtime was asked to do (see `Builder::record`).
#[derive(Clone, Debug)]
pub(crate) enum Plan {
    Record(PathBuf),
    Replay(Arc<Recording>),
}

/// The file worker `index` records to, in the recording's directory.
fn file_name(index: usize) -> String {
    format!("worker-{index}.giongrec")
}

fn record_failed(what: impl fmt::Display, err: &io::Error) -> io::Error {
    Error::new(
        Code::RecordFailed,
        format!("{what}: {err}"),
        "give Builder::record (or GIONG_RECORD) a directory this process may create and write, \
         on a disk with room for the recording.",
    )
    .into()
}

// ------------------------------------------------------------- recorder

struct Recorder {
    buf: Vec<u8>,
    tx: Option<SyncSender<Vec<u8>>>,
    writer: Option<thread::JoinHandle<io::Result<()>>>,
    path: PathBuf,
    base: Instant,
    /// By driver key: the operation's number and what it is.
    ops: Vec<Option<(u64, Io)>>,
    multis: Vec<Option<(u64, MultiKind)>>,
    next_op: u64,
    next_multi: u64,
    /// Inside a driver call: what the driver does in it is not the
    /// program's, and replay does not do it.
    quiet: u32,
    cut: bool,
}

/// Creates `dir` and, in it, the file `name`.
fn create(dir: &Path, name: &str) -> io::Result<File> {
    // Of a runtime started on a lane thread by work under a grant: made
    // beneath the granted directory, through no link.
    #[cfg(all(unix, feature = "unstable-grants"))]
    if let Some(made) = crate::grant::create_dirs(dir, "create")? {
        let given = dir.join(name);
        return crate::fs::create_in(&made, name.as_ref(), &given, "create");
    }
    #[cfg(all(windows, feature = "unstable-grants"))]
    let dir = &*crate::grant::by_path(dir, "create")?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    #[cfg(all(windows, feature = "unstable-grants"))]
    crate::grant::by_path(&path, "create")?;
    File::create(path)
}

/// Starts recording this worker into `dir`. Call before any task runs.
pub(crate) fn begin_record(dir: &Path, header: Header) -> io::Result<()> {
    let name = file_name(header.worker);
    let path = dir.join(&name);
    let mut file = create(dir, &name).map_err(|e| match crate::error::code(&e) {
        // A refusal by a grant.
        Some(_) => e,
        None => record_failed(format_args!("cannot create {}", path.display()), &e),
    })?;
    let mut buf = Vec::with_capacity(CHUNK * 2);
    header.encode(&mut buf);
    let (tx, rx) = sync_channel::<Vec<u8>>(BACKLOG);
    let writer = crate::runtime::spawn_helper(
        thread::Builder::new().name(format!("giong-record-{}", header.worker)),
        move || {
            let mut result = Ok(());
            for chunk in rx {
                if result.is_ok() {
                    result = file.write_all(&chunk);
                }
            }
            result
        },
    )
    .map_err(|e| record_failed("cannot start the recording's writer thread", &e))?;
    SESSION.with(|s| {
        *s.borrow_mut() = Some(Session::Record(Recorder {
            buf,
            tx: Some(tx),
            writer: Some(writer),
            path,
            base: Instant::now(),
            ops: Vec::new(),
            multis: Vec::new(),
            next_op: 0,
            next_multi: 0,
            quiet: 0,
            cut: false,
        }))
    });
    ANY.store(true, Ordering::Relaxed);
    MODE.with(|m| m.set(RECORDING));
    Ok(())
}

impl Recorder {
    /// The buffer to append an event to, or `None` when nothing is logged.
    #[inline]
    fn log(&mut self) -> Option<&mut Vec<u8>> {
        if self.quiet != 0 || self.cut {
            return None;
        }
        Some(&mut self.buf)
    }

    /// Hands a full buffer to the writer. Called after each event.
    #[inline]
    fn flush_due(&mut self) {
        if self.buf.len() >= CHUNK {
            self.flush();
        }
    }

    #[cold]
    fn flush(&mut self) {
        let full = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK * 2));
        let Some(tx) = &self.tx else { return };
        match tx.try_send(full) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                // The disk fell behind: stop here rather than slow the
                // worker down. What was written still replays.
                self.cut = true;
                self.buf.push(T_TRUNCATED);
            }
        }
    }

    fn finish(&mut self) {
        if !self.cut {
            self.buf.push(T_END);
        }
        let last = std::mem::take(&mut self.buf);
        if let Some(tx) = self.tx.take() {
            // Blocks until the writer has room: the worker is done anyway.
            let _ = tx.send(last);
        }
        if let Some(writer) = self.writer.take() {
            let result = writer
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("the writer thread panicked")));
            if let Err(e) = result {
                // Recording is a diagnostic: its failure must not take the
                // service down. Said once, with its code.
                crate::error::say(format_args!(
                    "{}",
                    record_failed(format_args!("cannot write {}", self.path.display()), &e)
                ));
            }
        }
    }

    fn started(&mut self, io: &Io, start: &Start) {
        let op = self.next_op;
        self.next_op += 1;
        if let Start::Submitted(key) = *start {
            set(&mut self.ops, key, (op, *io));
        }
        let left = crate::driver::budget_left();
        let Some(buf) = self.log() else { return };
        let (kind, fd) = io_kind(io);
        buf.push(T_START);
        put_var(buf, op);
        buf.push(kind);
        put_int(buf, fd);
        match *start {
            Start::Submitted(_) => buf.push(0),
            Start::Done(res, flags) => put_done(buf, io, res, flags),
        }
        put_var(buf, u64::from(left));
        self.flush_due();
    }

    fn polled(&mut self, key: usize, poll: &Poll<(i32, u32)>) {
        let Some(&Some((op, io))) = self.ops.get(key) else {
            return;
        };
        if poll.is_ready() {
            self.ops[key] = None;
        }
        let left = crate::driver::budget_left();
        let Some(buf) = self.log() else { return };
        buf.push(T_OP_POLL);
        put_var(buf, op);
        match *poll {
            Poll::Pending => buf.push(0),
            Poll::Ready((res, flags)) => put_done(buf, &io, res, flags),
        }
        put_var(buf, u64::from(left));
        self.flush_due();
    }

    /// An operation's future went away. Not logged: a drop can be put off
    /// to the next turn (see `Worker::defer_cancel`), where the replay's
    /// loop does not follow the recorded one, and nothing comes of it.
    fn cancelled(&mut self, key: usize) {
        if let Some(slot) = self.ops.get_mut(key) {
            *slot = None;
        }
    }

    fn new_multi(&mut self, key: usize, kind: MultiKind) {
        let multi = self.next_multi;
        self.next_multi += 1;
        set(&mut self.multis, key, (multi, kind));
        let Some(buf) = self.log() else { return };
        buf.push(T_NEW_MULTI);
        put_var(buf, multi);
        buf.push(multi_code(kind));
        self.flush_due();
    }

    fn armed(&mut self, key: usize, io: &MultiIo) {
        let Some(&Some((multi, _))) = self.multis.get(key) else {
            return;
        };
        let Some(buf) = self.log() else { return };
        buf.push(T_ARM);
        put_var(buf, multi);
        put_int(buf, multi_fd(io));
        self.flush_due();
    }

    fn multi_polled(&mut self, key: usize, poll: &MultiPoll) {
        let Some(&Some((multi, _))) = self.multis.get(key) else {
            return;
        };
        let left = crate::driver::budget_left();
        let Some(buf) = self.log() else { return };
        buf.push(T_MULTI);
        put_var(buf, multi);
        match poll {
            MultiPoll::Pending => buf.push(M_PENDING),
            MultiPoll::NeedArm => buf.push(M_NEED_ARM),
            MultiPoll::Item(res) => {
                buf.push(M_ITEM);
                put_int(buf, i64::from(*res));
            }
            MultiPoll::Data(data) if data.is_eof() => buf.push(M_EOF),
            MultiPoll::Data(data) => {
                buf.push(M_DATA);
                put_bytes(buf, data.as_slice());
            }
        }
        put_var(buf, u64::from(left));
        self.flush_due();
    }

    /// Not logged, as for [`cancelled`](Self::cancelled).
    fn multi_dropped(&mut self, key: usize) {
        if let Some(slot) = self.multis.get_mut(key) {
            *slot = None;
        }
    }

    fn simple(&mut self, write: impl FnOnce(&mut Vec<u8>)) {
        let Some(buf) = self.log() else { return };
        write(buf);
        self.flush_due();
    }
}

fn set<T>(table: &mut Vec<Option<T>>, key: usize, value: T) {
    if table.len() <= key {
        table.resize_with(key + 1, || None);
    }
    table[key] = Some(value);
}

fn multi_code(kind: MultiKind) -> u8 {
    match kind {
        MultiKind::Accept => 0,
        MultiKind::Recv => 1,
    }
}

fn put_opt(buf: &mut Vec<u8>, res: Option<i32>) {
    match res {
        None => buf.push(0),
        Some(res) => {
            buf.push(1);
            put_int(buf, i64::from(res));
        }
    }
}

#[cfg(unix)]
fn fd_num(fd: crate::sys::RawFile) -> i64 {
    i64::from(fd)
}

#[cfg(windows)]
fn fd_num<T: Copy>(fd: T) -> i64 {
    // Handles and sockets are numbers in a pointer-sized field.
    debug_assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>());
    // SAFETY: both are plain integers or pointers of that size.
    unsafe { std::mem::transmute_copy::<T, usize>(&fd) as i64 }
}

fn multi_fd(io: &MultiIo) -> i64 {
    match *io {
        MultiIo::Accept { fd } | MultiIo::Recv { fd, .. } | MultiIo::RecvMsg { fd, .. } => {
            fd_num(fd)
        }
    }
}

/// An operation's kind, as `format::kind_name` names it, and the descriptor
/// it works on (-1 for none).
pub(crate) fn io_kind(io: &Io) -> (u8, i64) {
    match *io {
        Io::Connect { fd, .. } => (0, fd_num(fd)),
        Io::Recv { fd, .. } => (1, fd_num(fd)),
        Io::Send { fd, .. } => (2, fd_num(fd)),
        Io::Writable { fd } => (3, fd_num(fd)),
        Io::SendMsg { fd, .. } => (4, fd_num(fd)),
        Io::SendTo { fd, .. } => (5, fd_num(fd)),
        Io::RecvMsg { fd, .. } => (6, fd_num(fd)),
        #[cfg(unix)]
        Io::Readable { fd, .. } => (7, fd_num(fd)),
        Io::ReadReady { fd, .. } => (8, fd_num(fd)),
        Io::Read { fd, .. } => (9, fd_num(fd)),
        Io::Write { fd, .. } => (10, fd_num(fd)),
        Io::OpenAt { .. } => (11, -1),
        #[cfg(unix)]
        Io::OpenBeneath { dir, .. } => (12, fd_num(dir)),
        Io::Close { fd } => (13, fd_num(fd)),
        #[cfg(windows)]
        Io::CloseFile { fd } => (14, fd_num(fd)),
        #[cfg(unix)]
        Io::Statx { dir, .. } => (15, fd_num(dir)),
        Io::Fsync { fd, .. } => (16, fd_num(fd)),
        Io::Fallocate { fd, .. } => (17, fd_num(fd)),
        Io::UnlinkAt { .. } => (18, -1),
        Io::MkDirAt { .. } => (19, -1),
        Io::RenameAt { .. } => (20, -1),
        #[cfg(any(windows, target_os = "macos", giong_libkqueue))]
        Io::Blocking { .. } => (21, -1),
        #[cfg(windows)]
        Io::SendFile { fd, .. } => (22, fd_num(fd)),
        #[cfg(target_os = "linux")]
        Io::Probe { .. } => (23, -1),
    }
}

/// Appends a completion: its result, flags and what the kernel wrote into
/// the program's memory for it.
fn put_done(buf: &mut Vec<u8>, io: &Io, res: i32, flags: u32) {
    buf.push(1);
    put_int(buf, i64::from(res));
    put_var(buf, u64::from(flags));
    if res < 0 {
        put_bytes(buf, &[]);
        return;
    }
    // SAFETY: the operation is complete and its memory is still owned by
    // its future, which collects the result after this.
    unsafe {
        match *io {
            Io::Recv { buf: p, len, .. }
            | Io::ReadReady { buf: p, len, .. }
            | Io::Read { buf: p, len, .. } => {
                let n = (res as usize).min(len as usize);
                put_bytes(buf, std::slice::from_raw_parts(p, n));
            }
            #[cfg(unix)]
            Io::RecvMsg { msg, .. } => {
                let mut out = Vec::new();
                recvmsg_capture(&*msg, res as usize, &mut out);
                put_bytes(buf, &out);
            }
            #[cfg(unix)]
            Io::Statx { out, .. } => {
                put_bytes(
                    buf,
                    std::slice::from_raw_parts(
                        out.cast::<u8>(),
                        std::mem::size_of::<crate::sys::StatBuf>(),
                    ),
                );
            }
            _ => put_bytes(buf, &[]),
        }
    }
}

/// A `recvmsg` result as bytes: the sender's address, the control data,
/// the message flags, then the data, each with its length.
///
/// # Safety
///
/// `msg` is a header the kernel filled for a receive of `n` bytes.
// The header's lengths are `usize` on Linux and narrower on macOS.
#[allow(clippy::unnecessary_cast)]
#[cfg(unix)]
unsafe fn recvmsg_capture(msg: &crate::sys::MsgHdr, n: usize, out: &mut Vec<u8>) {
    let name_len = (msg.msg_namelen as usize).min(std::mem::size_of::<libc::sockaddr_storage>());
    let name: &[u8] = if msg.msg_name.is_null() {
        &[]
    } else {
        // SAFETY: the kernel wrote `name_len` bytes of the address there.
        unsafe { std::slice::from_raw_parts(msg.msg_name.cast::<u8>(), name_len) }
    };
    put_bytes(out, name);
    let control: &[u8] = if msg.msg_control.is_null() {
        &[]
    } else {
        // SAFETY: the kernel wrote `msg_controllen` bytes of control data.
        unsafe {
            std::slice::from_raw_parts(msg.msg_control.cast::<u8>(), msg.msg_controllen as usize)
        }
    };
    put_bytes(out, control);
    put_int(out, i64::from(msg.msg_flags));
    let mut data = Vec::with_capacity(n);
    let mut left = n;
    for i in 0..msg.msg_iovlen as usize {
        if left == 0 {
            break;
        }
        // SAFETY: the header's vectors point at the receive's buffers.
        let iov = unsafe { &*msg.msg_iov.add(i) };
        let take = left.min(iov.iov_len);
        // SAFETY: the kernel filled the first `take` bytes of this vector.
        data.extend_from_slice(unsafe {
            std::slice::from_raw_parts(iov.iov_base.cast::<u8>(), take)
        });
        left -= take;
    }
    put_bytes(out, &data);
}

// ------------------------------------------------------------- replayer

struct Replayer {
    rec: Arc<Recording>,
    /// Where the next event starts.
    pos: usize,
    /// The index of the next event.
    index: usize,
    base: Instant,
    /// By replay key: the operation's number and what it is.
    ops: Vec<Option<(u64, Io)>>,
    multis: Vec<Option<(u64, MultiKind)>>,
    next_op: u64,
    next_multi: u64,
    /// Recorded descriptor → this process's, and back.
    fds: HashMap<i64, i64>,
    back: HashMap<i64, i64>,
    /// Where the last events consumed start, for messages.
    recent: VecDeque<(usize, usize)>,
    /// Why replay stopped, once it did.
    failed: Option<String>,
}

/// Starts replaying this worker from `rec`. Call before any task runs.
pub(crate) fn begin_replay(rec: Arc<Recording>) {
    let pos = rec.start;
    SESSION.with(|s| {
        *s.borrow_mut() = Some(Session::Replay(Replayer {
            rec,
            pos,
            index: 0,
            base: Instant::now(),
            ops: Vec::new(),
            multis: Vec::new(),
            next_op: 0,
            next_multi: 0,
            fds: HashMap::new(),
            back: HashMap::new(),
            recent: VecDeque::with_capacity(8),
            failed: None,
        }))
    });
    ANY.store(true, Ordering::Relaxed);
    MODE.with(|m| m.set(REPLAYING));
}

/// What the replay's event loop does next (see `Worker::drive`).
pub(crate) enum Step {
    /// Poll this task (`executor::MAIN_TASK` for the main future).
    Poll(usize),
    /// A turn of the loop: the clock of the last turn is stale.
    Turn,
    /// The loop read the clock: this is the time of the turn.
    Clock(Instant),
    /// The loop trimmed its tables here (see `Worker::trim_tables`), which
    /// decides the keys of the tasks spawned next.
    Trim,
    /// The loop ended here.
    DriveEnd,
}

impl Replayer {
    /// Moves past the event at `pos`, which `next_pos` follows.
    fn advance(&mut self, next_pos: usize) {
        if self.recent.len() == 8 {
            self.recent.pop_front();
        }
        self.recent.push_back((self.index, self.pos));
        self.pos = next_pos;
        self.index += 1;
    }

    /// The next event, which the program's request `wanted` must match
    /// (`accept` decides); `Err` with the message if it does not.
    fn take<T>(
        &mut self,
        wanted: impl fmt::Display,
        accept: impl FnOnce(&mut Self, Ev<'_>) -> Option<T>,
    ) -> T {
        if self.failed.is_some() {
            stop_now(self.failed.clone().unwrap_or_default());
        }
        let rec = self.rec.clone();
        let mut cursor = Cursor::new(&rec.data, self.pos);
        let ev = cursor.next().ok().flatten();
        match ev {
            None | Some(Ev::End) | Some(Ev::Truncated) => self.ended(&wanted, ev),
            Some(ev) => {
                let next = cursor.pos;
                match accept(self, ev) {
                    Some(value) => {
                        self.advance(next);
                        value
                    }
                    None => self.diverged(&wanted, ev),
                }
            }
        }
    }

    fn context(&self) -> String {
        let mut lines = String::new();
        for &(index, pos) in &self.recent {
            if let Ok(Some(ev)) = Cursor::new(&self.rec.data, pos).next() {
                lines.push_str(&format!("\n  #{index} {ev}"));
            }
        }
        lines
    }

    #[cold]
    fn diverged(&mut self, wanted: &dyn fmt::Display, ev: Ev<'_>) -> ! {
        let err = Error::new(
            Code::ReplayDiverged,
            format!(
                "replay diverged at event #{}: the program {wanted}, but the recording has \
                 \"{ev}\". The events before it:{}",
                self.index,
                self.context()
            ),
            "replay the recording with the same binary, build and inputs (files, environment, \
             arguments) that recorded it. Code that reads the time or randomness outside giong \
             (std::time::Instant::now, thread_rng), shares memory with other threads, or makes \
             system calls of its own makes a run differ; read the time with giong::time.",
        );
        self.fail(err.to_string())
    }

    #[cold]
    fn ended(&mut self, wanted: &dyn fmt::Display, ev: Option<Ev<'_>>) -> ! {
        let why = match ev {
            Some(Ev::Truncated) => {
                "recording stopped there because the disk could not keep up with it"
            }
            Some(Ev::End) => "the recorded worker had torn down by then",
            _ => "the recorded process stopped there (it crashed, was killed, or is still running)",
        };
        let err = Error::new(
            Code::ReplayEnded,
            format!(
                "replay reached the end of the recording at event #{}, where the program {wanted}: \
                 everything before it was replayed as recorded; the {why}. The last events:{}",
                self.index,
                self.context()
            ),
            "this is where the recording stops: the state of the program here is the state the \
             recorded one was in. Debug from here (a breakpoint, or a panic hook that prints what \
             you need). To replay further, record for longer.",
        );
        self.fail(err.to_string())
    }

    #[cold]
    fn unsupported(&mut self, what: &str) -> ! {
        let err = Error::new(
            Code::ReplayUnsupported,
            format!(
                "the recording holds {what} at event #{}, which replay cannot recreate yet",
                self.index
            ),
            "replay supports what one worker does on its own: its tasks, I/O, timers and the \
             blocking lane. Record a runtime whose workers do not send work to each other \
             (Handle::spawn_on, spawn_balanced), or reproduce that part another way.",
        );
        self.fail(err.to_string())
    }

    fn fail(&mut self, message: String) -> ! {
        self.failed = Some(message.clone());
        MODE.with(|m| m.set(INERT));
        stop_now(message)
    }

    fn check_fd(&mut self, recorded: i64, actual: i64) -> bool {
        if recorded < 0 || actual < 0 {
            return recorded == actual || (recorded < -1 && actual < -1);
        }
        match (self.fds.get(&recorded), self.back.get(&actual)) {
            (Some(&a), _) => a == actual,
            (None, Some(_)) => false,
            (None, None) => {
                self.fds.insert(recorded, actual);
                self.back.insert(actual, recorded);
                true
            }
        }
    }

    fn unmap(&mut self, actual: i64) {
        if let Some(recorded) = self.back.remove(&actual) {
            self.fds.remove(&recorded);
        }
    }

    /// A descriptor of this process for the one the recording got.
    #[cfg(unix)]
    fn placeholder(&mut self, recorded: i32, socket: bool) -> i32 {
        use std::os::fd::IntoRawFd;
        let fd = if socket {
            crate::sys::socket::Socket::new(
                crate::sys::socket::Domain::IPV4,
                crate::sys::socket::Type::STREAM,
                None,
            )
            .map(IntoRawFd::into_raw_fd)
        } else {
            File::open("/dev/null").map(IntoRawFd::into_raw_fd)
        };
        let fd = fd.unwrap_or_else(|e| {
            stop_now(format!(
                "giong replay: cannot make a descriptor to stand for recorded fd {recorded}: {e}"
            ))
        });
        // A recorded descriptor number can come back after a close.
        if let Some(old) = self.fds.remove(&i64::from(recorded)) {
            self.back.remove(&old);
        }
        self.fds.insert(i64::from(recorded), i64::from(fd));
        self.back.insert(i64::from(fd), i64::from(recorded));
        fd
    }

    #[cfg(not(unix))]
    fn placeholder(&mut self, _recorded: i32, _socket: bool) -> i32 {
        unreachable!("replay is refused on this platform")
    }

    /// Descriptors passed in a received message (`SCM_RIGHTS`) are the
    /// recorded process's numbers: each becomes a stand-in of this
    /// process's, which the program then owns and closes.
    ///
    /// # Safety
    ///
    /// `msg` is a receive's header whose control data was just restored.
    #[cfg(unix)]
    unsafe fn passed_fds(&mut self, msg: *mut crate::sys::MsgHdr) {
        // SAFETY: the header and its control buffer are live; the walk
        // stays within `msg_controllen`, as the macros promise.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(cmsg).cast::<i32>();
                    let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..len / std::mem::size_of::<i32>() {
                        let fd = data.add(i).read_unaligned();
                        data.add(i).write_unaligned(self.placeholder(fd, false));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(msg, cmsg);
            }
        }
    }

    /// Writes a completion's recorded bytes into the program's memory and
    /// returns the result as this process sees it.
    fn complete(&mut self, io: &Io, done: Done<'_>) -> Option<i32> {
        let res = done.res;
        if res < 0 {
            return Some(res);
        }
        // SAFETY: the operation's memory is owned by its future, which is
        // being polled, and stays put until it collects the result.
        unsafe {
            match *io {
                Io::Recv { buf, len, .. }
                | Io::ReadReady { buf, len, .. }
                | Io::Read { buf, len, .. } => {
                    if done.data.len() > len as usize {
                        return None;
                    }
                    std::ptr::copy_nonoverlapping(done.data.as_ptr(), buf, done.data.len());
                }
                #[cfg(unix)]
                Io::RecvMsg { msg, .. } => {
                    if !recvmsg_restore(msg, done.data) {
                        return None;
                    }
                    self.passed_fds(msg);
                }
                #[cfg(unix)]
                Io::Statx { out, .. } => {
                    let size = std::mem::size_of::<crate::sys::StatBuf>();
                    if done.data.len() != size {
                        return None;
                    }
                    std::ptr::copy_nonoverlapping(done.data.as_ptr(), out.cast::<u8>(), size);
                }
                _ => {}
            }
        }
        if io.result_is_fd() {
            return Some(self.placeholder(res, false));
        }
        #[cfg(unix)]
        if let Io::Close { fd } = *io {
            // The program gave this descriptor up: so does this process.
            self.unmap(fd_num(fd));
            // SAFETY: the program closed it; nothing else uses the number.
            unsafe { libc::close(fd) };
        }
        Some(res)
    }

    fn start(&mut self, io: &Io) -> Start {
        let (kind, fd) = io_kind(io);
        let op = self.next_op;
        let start = self.take(
            format_args!(
                "started op {op} {}{}",
                kind_name(kind),
                if fd >= 0 {
                    format!(" on fd {fd}")
                } else {
                    String::new()
                }
            ),
            |r, ev| match ev {
                Ev::Start {
                    op: o,
                    kind: k,
                    fd: f,
                    done,
                    left,
                } if o == op && k == kind && r.check_fd(f, fd) => {
                    crate::driver::set_budget_left(left);
                    match done {
                        None => Some(Start::Submitted(usize::MAX)),
                        Some(d) => r.complete(io, d).map(|res| Start::Done(res, d.flags)),
                    }
                }
                _ => None,
            },
        );
        self.next_op += 1;
        match start {
            Start::Submitted(_) => Start::Submitted(alloc(&mut self.ops, (op, *io))),
            done => done,
        }
    }

    fn poll_op(&mut self, key: usize) -> Poll<(i32, u32)> {
        let Some(&Some((op, io))) = self.ops.get(key) else {
            stop_now(format!("giong replay: no operation under key {key}"))
        };
        let poll = self.take(format_args!("polled op {op}"), |r, ev| match ev {
            Ev::OpPoll { op: o, done, left } if o == op => {
                crate::driver::set_budget_left(left);
                match done {
                    None => Some(Poll::Pending),
                    Some(d) => r.complete(&io, d).map(|res| Poll::Ready((res, d.flags))),
                }
            }
            _ => None,
        });
        if poll.is_ready() {
            self.ops[key] = None;
        }
        poll
    }

    fn cancel(&mut self, key: usize) {
        if let Some(slot) = self.ops.get_mut(key) {
            *slot = None;
        }
    }

    fn new_multi(&mut self, kind: MultiKind) -> usize {
        let multi = self.next_multi;
        let code = multi_code(kind);
        if mode() != REPLAYING {
            // Tearing down, or failed: nothing more is read.
            self.next_multi += 1;
            return alloc(&mut self.multis, (multi, kind));
        }
        self.take(format_args!("created multishot {multi}"), |_, ev| {
            (ev == Ev::NewMulti { multi, kind: code }).then_some(())
        });
        self.next_multi += 1;
        alloc(&mut self.multis, (multi, kind))
    }

    fn arm(&mut self, key: usize, io: &MultiIo) {
        if mode() != REPLAYING {
            return;
        }
        let Some(&Some((multi, _))) = self.multis.get(key) else {
            return;
        };
        let fd = multi_fd(io);
        self.take(
            format_args!("armed multishot {multi} on fd {fd}"),
            |r, ev| match ev {
                Ev::Arm { multi: m, fd: f } if m == multi && r.check_fd(f, fd) => Some(()),
                _ => None,
            },
        );
    }

    fn poll_multi(&mut self, key: usize) -> MultiPoll {
        let Some(&Some((multi, kind))) = self.multis.get(key) else {
            stop_now(format!("giong replay: no multishot under key {key}"))
        };
        self.take(format_args!("polled multishot {multi}"), |r, ev| match ev {
            Ev::Multi {
                multi: m,
                out,
                left,
            } if m == multi => {
                crate::driver::set_budget_left(left);
                Some(match out {
                    MultiOut::Pending => MultiPoll::Pending,
                    MultiOut::NeedArm => MultiPoll::NeedArm,
                    MultiOut::Item(fd) if fd >= 0 && kind == MultiKind::Accept => {
                        MultiPoll::Item(r.placeholder(fd, true))
                    }
                    MultiOut::Item(res) => MultiPoll::Item(res),
                    MultiOut::Data(d) => MultiPoll::Data(RecvBuf::heap(d.to_vec())),
                    MultiOut::Eof => MultiPoll::Data(RecvBuf::eof()),
                })
            }
            _ => None,
        })
    }

    fn drop_multi(&mut self, key: usize) {
        if let Some(slot) = self.multis.get_mut(key) {
            *slot = None;
        }
    }
}

fn alloc<T>(table: &mut Vec<Option<T>>, value: T) -> usize {
    match table.iter().position(Option::is_none) {
        Some(key) => {
            table[key] = Some(value);
            key
        }
        None => {
            table.push(Some(value));
            table.len() - 1
        }
    }
}

/// Writes a recorded `recvmsg` result (see [`recvmsg_capture`]) into the
/// program's header and buffers; `false` if it does not fit them.
///
/// # Safety
///
/// `msg` is the receive's header, pointing at its live buffers.
// The header's lengths are `usize` on Linux and narrower on macOS.
#[allow(clippy::unnecessary_cast)]
#[cfg(unix)]
unsafe fn recvmsg_restore(msg: *mut crate::sys::MsgHdr, bytes: &[u8]) -> bool {
    let mut c = Cursor::new(bytes, 0);
    let (Ok(name), Ok(control), Ok(flags), Ok(data)) = (c.bytes(), c.bytes(), c.int(), c.bytes())
    else {
        return false;
    };
    // SAFETY: the caller's header is live and exclusively ours here.
    let msg = unsafe { &mut *msg };
    if !msg.msg_name.is_null() {
        let room = msg.msg_namelen as usize;
        // SAFETY: the name buffer holds `room` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                msg.msg_name.cast::<u8>(),
                name.len().min(room),
            )
        };
        msg.msg_namelen = name.len() as _;
    }
    if !msg.msg_control.is_null() {
        let room = msg.msg_controllen as usize;
        if control.len() > room {
            return false;
        }
        // SAFETY: the control buffer holds `room` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                control.as_ptr(),
                msg.msg_control.cast::<u8>(),
                control.len(),
            )
        };
        msg.msg_controllen = control.len() as _;
    } else if !control.is_empty() {
        return false;
    }
    msg.msg_flags = flags as _;
    let mut rest = data;
    for i in 0..msg.msg_iovlen as usize {
        if rest.is_empty() {
            break;
        }
        // SAFETY: the header's vectors point at the receive's buffers.
        let iov = unsafe { &*msg.msg_iov.add(i) };
        let take = rest.len().min(iov.iov_len);
        // SAFETY: the vector holds `iov_len` bytes.
        unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), iov.iov_base.cast::<u8>(), take) };
        rest = &rest[take..];
    }
    rest.is_empty()
}

/// Ends replay here: a panic with the message, which the replay's event
/// loop raises again outside any task (see [`step`]).
#[cold]
fn stop_now(message: String) -> ! {
    std::panic::panic_any(message)
}

// ---------------------------------------------------------------- hooks

/// Stops recording (the worker tears down) or makes replay inert.
#[inline(always)]
pub(crate) fn finish() {
    if !any() {
        return;
    }
    finish_slow()
}

#[cold]
#[inline(never)]
fn finish_slow() {
    match mode() {
        RECORDING => {
            MODE.with(|m| m.set(OFF));
            let session = SESSION.with(|s| s.borrow_mut().take());
            if let Some(Session::Record(mut r)) = session {
                r.finish();
            }
        }
        REPLAYING => MODE.with(|m| m.set(INERT)),
        _ => {}
    }
}

/// The worker is gone: forgets the replay.
#[inline(always)]
pub(crate) fn close() {
    if !any() {
        return;
    }
    close_slow()
}

#[cold]
#[inline(never)]
fn close_slow() {
    if replaying() {
        MODE.with(|m| m.set(OFF));
        drop(SESSION.with(|s| s.borrow_mut().take()));
    }
}

/// The replay's next step for the event loop. Raises the replay's failure,
/// if a task's poll hit one, outside the task.
pub(crate) fn step() -> Step {
    with_rep(|r| {
        if let Some(message) = r.failed.clone() {
            stop_now(message);
        }
        let rec = r.rec.clone();
        let mut cursor = Cursor::new(&rec.data, r.pos);
        let ev = cursor.next().ok().flatten();
        let next = cursor.pos;
        match ev {
            // Consumed by the executor's `poll_task`.
            Some(Ev::Poll(task)) => Step::Poll(if task == MAIN {
                crate::executor::MAIN_TASK
            } else {
                task as usize - 1
            }),
            Some(Ev::Turn) => {
                r.advance(next);
                Step::Turn
            }
            Some(Ev::Clock(ns)) => {
                r.advance(next);
                Step::Clock(r.base + Duration::from_nanos(ns))
            }
            Some(Ev::DriveEnd) => {
                r.advance(next);
                Step::DriveEnd
            }
            Some(Ev::Trim) => {
                r.advance(next);
                Step::Trim
            }
            Some(Ev::Foreign(FOREIGN_RUN)) => r.unsupported("work sent from another thread"),
            Some(Ev::Foreign(_)) => r.unsupported("a job balanced from another worker"),
            Some(ev @ (Ev::End | Ev::Truncated)) => r.ended(&"waited for its next task", Some(ev)),
            None => r.ended(&"waited for its next task", None),
            Some(ev) => r.diverged(&"waited for its next task", ev),
        }
    })
}

/// The index of the replay's next event.
pub(crate) fn position() -> usize {
    with_rep(|r| r.index)
}

/// The event loop was to poll `task` for a replay step and did not: the
/// program has no such task, which is a divergence.
pub(crate) fn poll_missed(task: usize) {
    with_rep(|r| {
        if r.failed.is_none() {
            let ev = Ev::Poll(task_code(task));
            r.diverged(&format_args!("has no task {task} to poll"), ev);
        }
    })
}

fn task_code(task: usize) -> u64 {
    if task == crate::executor::MAIN_TASK {
        MAIN
    } else {
        task as u64 + 1
    }
}

/// The executor is about to poll `task`.
#[inline(always)]
pub(crate) fn poll_task(task: usize) {
    if !any() {
        return;
    }
    poll_task_slow(task)
}

#[cold]
#[inline(never)]
fn poll_task_slow(task: usize) {
    match mode() {
        RECORDING => {
            with_rec(|r| {
                r.simple(|b| {
                    b.push(T_POLL);
                    put_var(b, task_code(task));
                })
            });
        }
        REPLAYING => with_rep(|r| {
            let code = task_code(task);
            r.take(format_args!("polled task {task}"), |_, ev| {
                (ev == Ev::Poll(code)).then_some(())
            })
        }),
        _ => {}
    }
}

/// The event loop starts a new turn: the clock it read is stale.
#[inline(always)]
pub(crate) fn turn() {
    if !any() {
        return;
    }
    turn_slow()
}

#[cold]
#[inline(never)]
fn turn_slow() {
    if mode() == RECORDING {
        with_rec(|r| r.simple(|b| b.push(T_TURN)));
    }
}

/// The event loop trims its tables.
#[inline(always)]
pub(crate) fn trim() {
    if !any() {
        return;
    }
    trim_slow()
}

#[cold]
#[inline(never)]
fn trim_slow() {
    if mode() == RECORDING {
        with_rec(|r| r.simple(|b| b.push(T_TRIM)));
    }
}

/// The event loop ends.
#[inline(always)]
pub(crate) fn drive_end() {
    if !any() {
        return;
    }
    drive_end_slow()
}

#[cold]
#[inline(never)]
fn drive_end_slow() {
    if mode() == RECORDING {
        with_rec(|r| r.simple(|b| b.push(T_DRIVE_END)));
    }
}

/// The time, for code whose behaviour depends on it.
#[inline(always)]
pub(crate) fn now() -> Instant {
    if !any() {
        return Instant::now();
    }
    now_slow()
}

#[cold]
#[inline(never)]
fn now_slow() -> Instant {
    match mode() {
        OFF => Instant::now(),
        RECORDING => {
            let now = Instant::now();
            with_rec(|r| {
                let ns = now.saturating_duration_since(r.base).as_nanos() as u64;
                r.simple(|b| {
                    b.push(T_CLOCK);
                    put_var(b, ns);
                })
            });
            now
        }
        REPLAYING => with_rep(|r| {
            r.take("read the clock", |r, ev| match ev {
                Ev::Clock(ns) => Some(r.base + Duration::from_nanos(ns)),
                _ => None,
            })
        }),
        _ => with_rep(|r| r.base),
    }
}

/// A time the program is handed that the runtime made from a reading of
/// its own (the turn's clock on nanoseconds): recorded as a clock read, so
/// that replay hands back the same `Instant` from [`now`].
#[inline(always)]
pub(crate) fn clock_seen(now: Instant) {
    if any() {
        clock_seen_slow(now);
    }
}

#[cold]
#[inline(never)]
fn clock_seen_slow(now: Instant) {
    if mode() == RECORDING {
        with_rec(|r| {
            let ns = now.saturating_duration_since(r.base).as_nanos() as u64;
            r.simple(|b| {
                b.push(T_CLOCK);
                put_var(b, ns);
            })
        });
    }
}

/// A flag the program reads that replay cannot compute: shared state, the
/// schedule's, or the kernel's. `what` is one of the `FLAG_` numbers.
#[inline(always)]
pub(crate) fn flag(what: u8, value: bool) -> bool {
    if !any() {
        return value;
    }
    flag_slow(what, value)
}

#[cold]
#[inline(never)]
fn flag_slow(what: u8, value: bool) -> bool {
    match mode() {
        RECORDING => {
            with_rec(|r| r.simple(|b| b.extend_from_slice(&[T_FLAG, what, value as u8])));
            value
        }
        REPLAYING => with_rep(|r| {
            r.take(format_args!("read {}", flag_name(what)), |_, ev| match ev {
                Ev::Flag(w, v) if w == what => Some(v),
                _ => None,
            })
        }),
        _ => value,
    }
}

/// A number the program got from a system call of its own (`what` is one
/// of the `VALUE_` numbers): replay answers the recorded one.
#[inline(always)]
pub(crate) fn value(what: u8, get: impl FnOnce() -> io::Result<u64>) -> io::Result<u64> {
    if !any() {
        return get();
    }
    value_slow(what, get)
}

#[cold]
#[inline(never)]
fn value_slow(what: u8, get: impl FnOnce() -> io::Result<u64>) -> io::Result<u64> {
    let encode = |v: &io::Result<u64>| match v {
        Ok(n) => (*n).min(i64::MAX as u64) as i64,
        Err(e) => -i64::from(e.raw_os_error().unwrap_or(libc_eio())),
    };
    match mode() {
        RECORDING => {
            let v = get();
            let code = encode(&v);
            with_rec(|r| {
                r.simple(|b| {
                    b.push(T_VALUE);
                    b.push(what);
                    put_int(b, code);
                })
            });
            v
        }
        REPLAYING => {
            let code = with_rep(|r| {
                r.take(
                    format_args!("read {}", value_name(what)),
                    |_, ev| match ev {
                        Ev::Value(w, v) if w == what => Some(v),
                        _ => None,
                    },
                )
            });
            if code < 0 {
                Err(io::Error::from_raw_os_error((-code) as i32))
            } else {
                Ok(code as u64)
            }
        }
        _ => get(),
    }
}

/// A decision the runtime made that a replay must make again, such as a
/// grant allowing or refusing an effect: `kind` is one of the `NOTE_`
/// numbers and `write` puts the decision's own encoding in a buffer.
/// Nothing is built unless a recording or replay runs. Recording keeps the
/// bytes; replay builds them again and stops with `GIONG-E0042` where they
/// differ from the recorded ones.
#[allow(dead_code)] // Used by the grants of task scopes, which come later.
#[inline(always)]
pub(crate) fn note(kind: u8, write: impl FnOnce(&mut Vec<u8>)) {
    if !any() {
        return;
    }
    note_slow(kind, write)
}

#[cold]
#[inline(never)]
fn note_slow(kind: u8, write: impl FnOnce(&mut Vec<u8>)) {
    match mode() {
        RECORDING => {
            let mut data = Vec::new();
            write(&mut data);
            with_rec(|r| {
                r.simple(|b| {
                    b.push(T_NOTE);
                    b.push(kind);
                    put_bytes(b, &data);
                })
            });
        }
        REPLAYING => {
            let mut data = Vec::new();
            write(&mut data);
            with_rep(|r| {
                r.take(Ev::Note(kind, &data), |_, ev| match ev {
                    Ev::Note(k, d) if k == kind && d == data.as_slice() => Some(()),
                    _ => None,
                })
            });
        }
        _ => {}
    }
}

fn libc_eio() -> i32 {
    crate::sys::errno::EIO
}

/// A blocking lane's job, as its handle is polled: `ready` says whether
/// its result is there. Replay answers what the recording saw; the caller
/// then waits for the result if it said ready.
#[inline(always)]
pub(crate) fn blocking(ready: bool) -> bool {
    if !any() {
        return ready;
    }
    blocking_slow(ready)
}

#[cold]
#[inline(never)]
fn blocking_slow(ready: bool) -> bool {
    match mode() {
        RECORDING => {
            with_rec(|r| r.simple(|b| b.extend_from_slice(&[T_BLOCKING, ready as u8])));
            ready
        }
        REPLAYING => with_rep(|r| {
            r.take("polled a blocking job", |_, ev| match ev {
                Ev::Blocking(v) => Some(v),
                _ => None,
            })
        }),
        _ => ready,
    }
}

/// A blocking job the recording saw finished has not finished in the
/// replay after a minute.
pub(crate) fn blocking_lost() -> ! {
    with_rep(|r| r.diverged(&"waited a minute for a blocking job", Ev::Blocking(true)))
}

/// Work from another thread runs on this worker.
#[inline(always)]
pub(crate) fn foreign(what: u8) {
    if !any() {
        return;
    }
    foreign_slow(what)
}

#[cold]
#[inline(never)]
fn foreign_slow(what: u8) {
    if mode() == RECORDING {
        with_rec(|r| r.simple(|b| b.extend_from_slice(&[T_FOREIGN, what])));
    }
}

// --------------------------------------------------------- driver hooks

#[cold]
#[inline(never)]
pub(crate) fn start(d: &mut Driver, io: &Io, waker: &Waker) -> Start {
    start_by(d, io, |d| d.start_now(io, waker))
}

/// [`start`] for [`Driver::start_room`], which a recording takes for the wait
/// that it goes on with.
#[cfg(target_os = "linux")]
pub(crate) fn start_room(d: &mut Driver, fd: RawSock, for_send: bool, waker: &Waker) -> Start {
    start_by(d, &Io::Writable { fd }, |d| {
        d.start_room_now(fd, for_send, waker)
    })
}

fn start_by(d: &mut Driver, io: &Io, now: impl FnOnce(&mut Driver) -> Start) -> Start {
    match mode() {
        RECORDING => {
            quiet(1);
            let start = now(d);
            quiet(-1);
            with_rec(|r| r.started(io, &start));
            start
        }
        REPLAYING => with_rep(|r| r.start(io)),
        _ => with_rep(|r| {
            let op = r.next_op;
            r.next_op += 1;
            Start::Submitted(alloc(&mut r.ops, (op, *io)))
        }),
    }
}

#[cold]
#[inline(never)]
pub(crate) fn poll_op(
    d: &mut Driver,
    key: usize,
    waker: &Waker,
    hold: &mut Option<Box<ZeroCopyHold>>,
) -> Poll<(i32, u32)> {
    match mode() {
        RECORDING => {
            quiet(1);
            let poll = d.poll_op_now(key, waker, hold);
            quiet(-1);
            with_rec(|r| r.polled(key, &poll));
            poll
        }
        REPLAYING => {
            let poll = with_rep(|r| r.poll_op(key));
            if poll.is_ready() {
                // Nothing reads what a zero-copy send held: no kernel.
                drop(hold.take());
            }
            poll
        }
        _ => Poll::Pending,
    }
}

/// `data` comes back for the caller to drop when replay owns it.
#[cold]
#[inline(never)]
pub(crate) fn cancel_op(
    d: &mut Driver,
    key: usize,
    data: Option<Box<dyn std::any::Any>>,
    result_is_fd: bool,
    finish: bool,
) -> Option<Box<dyn std::any::Any>> {
    if mode() == RECORDING {
        with_rec(|r| r.cancelled(key));
        d.cancel_op_now(key, data, result_is_fd, finish);
        None
    } else {
        with_rep(|r| r.cancel(key));
        data
    }
}

#[cold]
#[inline(never)]
pub(crate) fn new_multi(d: &mut Driver, kind: MultiKind) -> usize {
    if mode() == RECORDING {
        let key = d.new_multi_now(kind);
        with_rec(|r| r.new_multi(key, kind));
        key
    } else {
        with_rep(|r| r.new_multi(kind))
    }
}

/// `true` if the real driver should arm it too.
#[cold]
#[inline(never)]
pub(crate) fn arm_multi(key: usize, io: &MultiIo) -> bool {
    if mode() == RECORDING {
        with_rec(|r| r.armed(key, io));
        true
    } else {
        if mode() == REPLAYING {
            with_rep(|r| r.arm(key, io));
        }
        false
    }
}

#[cold]
#[inline(never)]
pub(crate) fn poll_multi(d: &mut Driver, key: usize, waker: &Waker) -> MultiPoll {
    match mode() {
        RECORDING => {
            quiet(1);
            let poll = d.poll_multi_now(key, waker);
            quiet(-1);
            with_rec(|r| r.multi_polled(key, &poll));
            poll
        }
        REPLAYING => with_rep(|r| r.poll_multi(key)),
        _ => MultiPoll::Pending,
    }
}

/// `true` if the real driver should drop it too.
#[cold]
#[inline(never)]
pub(crate) fn drop_multi(key: usize) -> bool {
    if mode() == RECORDING {
        with_rec(|r| r.multi_dropped(key));
        true
    } else {
        with_rep(|r| r.drop_multi(key));
        false
    }
}

/// An immediate send (`try_send`, `try_send_to`, `try_sendmsg`) on `fd`.
#[cold]
#[inline(never)]
pub(crate) fn try_send(fd: i64, send: impl FnOnce() -> Option<i32>) -> Option<i32> {
    match mode() {
        RECORDING => {
            quiet(1);
            let res = send();
            quiet(-1);
            let left = crate::driver::budget_left();
            with_rec(|r| {
                r.simple(|b| {
                    b.push(T_TRY_SEND);
                    put_int(b, fd);
                    put_opt(b, res);
                    put_var(b, u64::from(left));
                })
            });
            res
        }
        REPLAYING => with_rep(|r| {
            r.take(format_args!("sent at once on fd {fd}"), |r, ev| match ev {
                Ev::TrySend { fd: f, res, left } if r.check_fd(f, fd) => {
                    crate::driver::set_budget_left(left);
                    Some(res)
                }
                _ => None,
            })
        }),
        _ => None,
    }
}

/// Whether a receive could get a pool buffer.
#[cold]
#[inline(never)]
pub(crate) fn ensure_buf(check: impl FnOnce() -> bool) -> bool {
    match mode() {
        RECORDING => {
            let ok = check();
            with_rec(|r| r.simple(|b| b.extend_from_slice(&[T_ENSURE_BUF, ok as u8])));
            ok
        }
        REPLAYING => with_rep(|r| {
            r.take("asked for a receive buffer", |_, ev| match ev {
                Ev::EnsureBuf(ok) => Some(ok),
                _ => None,
            })
        }),
        _ => false,
    }
}

/// A read from the page cache (`driver::read_cached`) into `buf`.
#[cold]
#[inline(never)]
pub(crate) fn read_cached(
    fd: i64,
    buf: *mut u8,
    len: u32,
    read: impl FnOnce() -> Option<i32>,
) -> Option<i32> {
    match mode() {
        RECORDING => {
            let res = read();
            let left = crate::driver::budget_left();
            with_rec(|r| {
                r.simple(|b| {
                    b.push(T_READ_CACHED);
                    put_int(b, fd);
                    put_opt(b, res);
                    let n = res.map_or(0, |n| n.max(0) as usize).min(len as usize);
                    // SAFETY: the read filled `n` bytes of `buf`.
                    put_bytes(b, unsafe { std::slice::from_raw_parts(buf, n) });
                    put_var(b, u64::from(left));
                })
            });
            res
        }
        REPLAYING => with_rep(|r| {
            r.take(
                format_args!("read from the page cache of fd {fd}"),
                |r, ev| match ev {
                    Ev::ReadCached {
                        fd: f,
                        res,
                        data,
                        left,
                    } if r.check_fd(f, fd) && data.len() <= len as usize => {
                        crate::driver::set_budget_left(left);
                        // SAFETY: `buf` holds `len` bytes, owned by the caller.
                        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };
                        Some(res)
                    }
                    _ => None,
                },
            )
        }),
        _ => None,
    }
}

/// The program closes `fd`: its recorded number is free again.
#[inline(always)]
pub(crate) fn closing(fd: i64) {
    if !any() {
        return;
    }
    closing_slow(fd)
}

#[cold]
#[inline(never)]
fn closing_slow(fd: i64) {
    if replaying() {
        with_rep(|r| r.unmap(fd));
    }
}

/// What the recorded driver said about itself, which a replay answers.
#[derive(Clone, Copy)]
pub(crate) struct Recorded {
    pub(crate) driver: crate::driver::DriverKind,
    pub(crate) sends_to: bool,
    pub(crate) zero_copy_min: Option<usize>,
}

/// The recorded driver's answers while replaying, `None` otherwise.
#[inline(always)]
pub(crate) fn recorded_header() -> Option<Recorded> {
    if !any() {
        return None;
    }
    recorded_header_slow()
}

#[cold]
#[inline(never)]
fn recorded_header_slow() -> Option<Recorded> {
    if replaying() {
        Some(with_rep(|r| Recorded {
            driver: r.rec.header.driver,
            sends_to: r.rec.header.sends_to,
            zero_copy_min: r.rec.header.zero_copy_min,
        }))
    } else {
        None
    }
}

fn quiet(delta: i32) {
    with_rec(|r| r.quiet = r.quiet.wrapping_add_signed(delta));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run(builder: crate::Builder, decision: u8) -> String {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            builder
                .block_on(async move {
                    note(NOTE_GRANT, |b| b.extend_from_slice(&[decision, 7]));
                    crate::executor::yield_now().await;
                })
                .unwrap();
        }));
        match result {
            Ok(()) => String::new(),
            Err(e) => e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default(),
        }
    }

    #[test]
    fn a_decision_made_differently_in_replay_diverges() {
        let dir = std::env::temp_dir().join(format!("giong-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(run(crate::Builder::new().record(&dir), 1), "");
        let file = dir.join("worker-0.giongrec");
        let rec = Recording::open(&file).unwrap();
        let mut text = Vec::new();
        rec.dump(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("a capability grant's decision (2 bytes: 01 07)"),
            "{text}"
        );
        // The same decision replays; another one stops where it was made.
        assert_eq!(run(crate::Builder::new().replay(&file), 1), "");
        let message = run(crate::Builder::new().replay(&file), 0);
        assert!(message.starts_with("GIONG-E0042"), "{message}");
        assert!(message.contains("00 07"), "{message}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
