//! The file format of a recording, and reading it back.
//!
//! A recording is one file per worker: a header, then events, each a tag
//! byte followed by its fields as LEB128 integers (signed ones zigzag
//! encoded) and byte strings as a length and the bytes. The format carries
//! a version; a reader refuses any other.

use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::driver::DriverKind;
use crate::error::{Code, Error};

pub(crate) const MAGIC: &[u8; 8] = b"GIONGREC";
pub(crate) const VERSION: u8 = 1;

// Event tags.
pub(crate) const T_POLL: u8 = 1;
pub(crate) const T_TURN: u8 = 2;
pub(crate) const T_CLOCK: u8 = 3;
pub(crate) const T_START: u8 = 4;
pub(crate) const T_OP_POLL: u8 = 5;
pub(crate) const T_NEW_MULTI: u8 = 7;
pub(crate) const T_ARM: u8 = 8;
pub(crate) const T_MULTI: u8 = 9;
pub(crate) const T_TRY_SEND: u8 = 11;
pub(crate) const T_ENSURE_BUF: u8 = 12;
pub(crate) const T_READ_CACHED: u8 = 13;
pub(crate) const T_FLAG: u8 = 14;
pub(crate) const T_BLOCKING: u8 = 15;
pub(crate) const T_FOREIGN: u8 = 16;
pub(crate) const T_DRIVE_END: u8 = 17;
pub(crate) const T_TRUNCATED: u8 = 18;
pub(crate) const T_END: u8 = 19;
pub(crate) const T_TRIM: u8 = 20;
pub(crate) const T_VALUE: u8 = 21;
pub(crate) const T_NOTE: u8 = 22;

// `MultiPoll` outcomes.
pub(crate) const M_PENDING: u8 = 0;
pub(crate) const M_NEED_ARM: u8 = 1;
pub(crate) const M_ITEM: u8 = 2;
pub(crate) const M_DATA: u8 = 3;
pub(crate) const M_EOF: u8 = 4;

/// What came from another thread: work replay cannot recreate.
pub(crate) const FOREIGN_RUN: u8 = 0;
pub(crate) const FOREIGN_JOB: u8 = 1;

/// What a flag event says.
pub(crate) const FLAG_SHUTDOWN: u8 = 0;
pub(crate) const FLAG_OTHERS_RUNNABLE: u8 = 1;
pub(crate) const FLAG_END_MISSED: u8 = 2;
pub(crate) const FLAG_RECV_ONCE: u8 = 3;
pub(crate) const FLAG_UNREAD: u8 = 4;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const FLAG_ROOM: u8 = 5;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const FLAG_LOOKOUT: u8 = 6;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const FLAG_UDP: u8 = 7;

/// What a value event is.
pub(crate) const VALUE_FILE_LEN: u8 = 0;

// What a `Note` is about.
/// A capability grant's decision on an effect.
#[allow(dead_code)] // Used by the grants of task scopes, which come later.
pub(crate) const NOTE_GRANT: u8 = 1;

pub(crate) fn note_name(kind: u8) -> &'static str {
    match kind {
        NOTE_GRANT => "a capability grant's decision",
        _ => "a decision",
    }
}

pub(crate) fn value_name(what: u8) -> &'static str {
    match what {
        VALUE_FILE_LEN => "the length of a file",
        _ => "a value",
    }
}

pub(crate) fn flag_name(what: u8) -> &'static str {
    match what {
        FLAG_SHUTDOWN => "whether the runtime shuts down",
        FLAG_OTHERS_RUNNABLE => "whether other tasks are runnable",
        FLAG_END_MISSED => "whether a stream's end was missed",
        FLAG_RECV_ONCE => "whether a stream receives single-shot",
        FLAG_UNREAD => "whether unread data is left in the pool",
        FLAG_ROOM => "whether a Unix datagram has room",
        FLAG_LOOKOUT => "whether a full Unix datagram socket can be watched",
        FLAG_UDP => "whether a socket is one of UDP",
        _ => "a flag",
    }
}

/// The task id the executor gives the main future.
pub(crate) const MAIN: u64 = 0;

// ------------------------------------------------------------- writing

pub(crate) fn put_var(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

pub(crate) fn put_int(buf: &mut Vec<u8>, v: i64) {
    put_var(buf, ((v << 1) ^ (v >> 63)) as u64);
}

pub(crate) fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    put_var(buf, bytes.len() as u64);
    buf.extend_from_slice(bytes);
}

pub(crate) fn driver_code(kind: DriverKind) -> u8 {
    match kind {
        DriverKind::IoUring => 0,
        DriverKind::Epoll => 1,
        DriverKind::Kqueue => 2,
        DriverKind::Iocp => 3,
    }
}

fn driver_from(code: u8) -> Option<DriverKind> {
    Some(match code {
        0 => DriverKind::IoUring,
        1 => DriverKind::Epoll,
        2 => DriverKind::Kqueue,
        3 => DriverKind::Iocp,
        _ => return None,
    })
}

/// What a worker's recording starts with.
#[derive(Clone, Debug)]
pub(crate) struct Header {
    pub(crate) worker: usize,
    pub(crate) workers: usize,
    pub(crate) driver: DriverKind,
    pub(crate) sends_to: bool,
    pub(crate) zero_copy_min: Option<usize>,
    pub(crate) version: String,
}

impl Header {
    pub(crate) fn encode(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(MAGIC);
        buf.push(VERSION);
        put_var(buf, self.worker as u64);
        put_var(buf, self.workers as u64);
        buf.push(driver_code(self.driver));
        buf.push(self.sends_to as u8);
        put_var(buf, self.zero_copy_min.map_or(0, |n| n as u64 + 1));
        put_bytes(buf, self.version.as_bytes());
    }
}

// ------------------------------------------------------------- reading

/// One completed operation: its result, flags and the bytes the kernel
/// wrote for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Done<'a> {
    pub(crate) res: i32,
    pub(crate) flags: u32,
    pub(crate) data: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MultiOut<'a> {
    Pending,
    NeedArm,
    Item(i32),
    Data(&'a [u8]),
    Eof,
}

/// A decoded event, borrowing its bytes from the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ev<'a> {
    Poll(u64),
    Turn,
    Clock(u64),
    Start {
        op: u64,
        kind: u8,
        fd: i64,
        done: Option<Done<'a>>,
        left: u32,
    },
    OpPoll {
        op: u64,
        done: Option<Done<'a>>,
        left: u32,
    },
    NewMulti {
        multi: u64,
        kind: u8,
    },
    Arm {
        multi: u64,
        fd: i64,
    },
    Multi {
        multi: u64,
        out: MultiOut<'a>,
        left: u32,
    },
    TrySend {
        fd: i64,
        res: Option<i32>,
        left: u32,
    },
    EnsureBuf(bool),
    ReadCached {
        fd: i64,
        res: Option<i32>,
        data: &'a [u8],
        left: u32,
    },
    Flag(u8, bool),
    Blocking(bool),
    Foreign(u8),
    Trim,
    /// A number from a system call of the program's own: the value, or a
    /// negated error code.
    Value(u8, i64),
    /// A decision the runtime made, in its own encoding (`NOTE_`).
    Note(u8, &'a [u8]),
    DriveEnd,
    Truncated,
    End,
}

/// Reads events one after another.
#[derive(Clone)]
pub(crate) struct Cursor<'a> {
    data: &'a [u8],
    pub(crate) pos: usize,
}

/// The decoder found bytes that are no event.
#[derive(Debug)]
pub(crate) struct Corrupt(pub(crate) usize);

impl<'a> Cursor<'a> {
    pub(crate) fn new(data: &'a [u8], pos: usize) -> Self {
        Cursor { data, pos }
    }

    pub(crate) fn at_end(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn byte(&mut self) -> Result<u8, Corrupt> {
        let b = *self.data.get(self.pos).ok_or(Corrupt(self.pos))?;
        self.pos += 1;
        Ok(b)
    }

    fn var(&mut self) -> Result<u64, Corrupt> {
        let start = self.pos;
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(Corrupt(start))
    }

    pub(crate) fn int(&mut self) -> Result<i64, Corrupt> {
        let v = self.var()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    fn i32(&mut self) -> Result<i32, Corrupt> {
        let at = self.pos;
        i32::try_from(self.int()?).map_err(|_| Corrupt(at))
    }

    fn u32(&mut self) -> Result<u32, Corrupt> {
        let at = self.pos;
        u32::try_from(self.var()?).map_err(|_| Corrupt(at))
    }

    pub(crate) fn bytes(&mut self) -> Result<&'a [u8], Corrupt> {
        let at = self.pos;
        let len = usize::try_from(self.var()?).map_err(|_| Corrupt(at))?;
        let end = self.pos.checked_add(len).ok_or(Corrupt(at))?;
        let bytes = self.data.get(self.pos..end).ok_or(Corrupt(at))?;
        self.pos = end;
        Ok(bytes)
    }

    fn done(&mut self) -> Result<Option<Done<'a>>, Corrupt> {
        let at = self.pos;
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(Done {
                res: self.i32()?,
                flags: self.u32()?,
                data: self.bytes()?,
            })),
            _ => Err(Corrupt(at)),
        }
    }

    fn opt_res(&mut self) -> Result<Option<i32>, Corrupt> {
        let at = self.pos;
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(self.i32()?)),
            _ => Err(Corrupt(at)),
        }
    }

    fn flag(&mut self) -> Result<bool, Corrupt> {
        let at = self.pos;
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Corrupt(at)),
        }
    }

    /// The next event, or `None` at the end of the data.
    pub(crate) fn next(&mut self) -> Result<Option<Ev<'a>>, Corrupt> {
        if self.at_end() {
            return Ok(None);
        }
        let at = self.pos;
        let ev = match self.byte()? {
            T_POLL => Ev::Poll(self.var()?),
            T_TURN => Ev::Turn,
            T_CLOCK => Ev::Clock(self.var()?),
            T_START => Ev::Start {
                op: self.var()?,
                kind: self.byte()?,
                fd: self.int()?,
                done: self.done()?,
                left: self.u32()?,
            },
            T_OP_POLL => Ev::OpPoll {
                op: self.var()?,
                done: self.done()?,
                left: self.u32()?,
            },
            T_NEW_MULTI => Ev::NewMulti {
                multi: self.var()?,
                kind: self.byte()?,
            },
            T_ARM => Ev::Arm {
                multi: self.var()?,
                fd: self.int()?,
            },
            T_MULTI => {
                let multi = self.var()?;
                let tag = self.pos;
                let out = match self.byte()? {
                    M_PENDING => MultiOut::Pending,
                    M_NEED_ARM => MultiOut::NeedArm,
                    M_ITEM => MultiOut::Item(self.i32()?),
                    M_DATA => MultiOut::Data(self.bytes()?),
                    M_EOF => MultiOut::Eof,
                    _ => return Err(Corrupt(tag)),
                };
                Ev::Multi {
                    multi,
                    out,
                    left: self.u32()?,
                }
            }
            T_TRY_SEND => Ev::TrySend {
                fd: self.int()?,
                res: self.opt_res()?,
                left: self.u32()?,
            },
            T_ENSURE_BUF => Ev::EnsureBuf(self.flag()?),
            T_READ_CACHED => Ev::ReadCached {
                fd: self.int()?,
                res: self.opt_res()?,
                data: self.bytes()?,
                left: self.u32()?,
            },
            T_FLAG => Ev::Flag(self.byte()?, self.flag()?),
            T_BLOCKING => Ev::Blocking(self.flag()?),
            T_FOREIGN => Ev::Foreign(self.byte()?),
            T_TRIM => Ev::Trim,
            T_VALUE => Ev::Value(self.byte()?, self.int()?),
            T_NOTE => Ev::Note(self.byte()?, self.bytes()?),
            T_DRIVE_END => Ev::DriveEnd,
            T_TRUNCATED => Ev::Truncated,
            T_END => Ev::End,
            _ => return Err(Corrupt(at)),
        };
        Ok(Some(ev))
    }

    fn header(&mut self) -> Result<Header, Corrupt> {
        if self.data.len() < MAGIC.len() || &self.data[..MAGIC.len()] != MAGIC {
            return Err(Corrupt(0));
        }
        self.pos = MAGIC.len();
        let at = self.pos;
        if self.byte()? != VERSION {
            return Err(Corrupt(at));
        }
        let worker = self.var()? as usize;
        let workers = self.var()? as usize;
        let at = self.pos;
        let driver = driver_from(self.byte()?).ok_or(Corrupt(at))?;
        let sends_to = self.flag()?;
        let zero_copy_min = match self.var()? {
            0 => None,
            n => Some(n as usize - 1),
        };
        let at = self.pos;
        let version = std::str::from_utf8(self.bytes()?)
            .map_err(|_| Corrupt(at))?
            .to_owned();
        if workers == 0 || worker >= workers {
            return Err(Corrupt(at));
        }
        Ok(Header {
            worker,
            workers,
            driver,
            sends_to,
            zero_copy_min,
            version,
        })
    }
}

/// The name of an operation kind, as [`super::session::io_kind`] numbers
/// them.
pub(crate) fn kind_name(kind: u8) -> &'static str {
    const NAMES: &[&str] = &[
        "connect",
        "recv",
        "send",
        "writable",
        "sendmsg",
        "sendto",
        "recvmsg",
        "readable",
        "read-ready",
        "read",
        "write",
        "openat",
        "open-beneath",
        "close",
        "close-file",
        "statx",
        "fsync",
        "fallocate",
        "unlinkat",
        "mkdirat",
        "renameat",
        "blocking",
        "sendfile",
        "sandbox-probe",
    ];
    NAMES.get(kind as usize).copied().unwrap_or("unknown")
}

fn multi_name(kind: u8) -> &'static str {
    match kind {
        0 => "accept",
        1 => "recv",
        _ => "unknown",
    }
}

fn result(f: &mut fmt::Formatter<'_>, res: i32) -> fmt::Result {
    if res < 0 {
        write!(f, "{}", io::Error::from_raw_os_error(-res))
    } else {
        write!(f, "{res}")
    }
}

impl fmt::Display for Ev<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |f: &mut fmt::Formatter<'_>, d: &Option<Done<'_>>| match d {
            None => f.write_str("pending"),
            Some(d) => {
                f.write_str("done: ")?;
                result(f, d.res)?;
                if d.flags != 0 {
                    write!(f, " (flags {:#x})", d.flags)?;
                }
                if !d.data.is_empty() {
                    write!(f, ", {} bytes", d.data.len())?;
                }
                Ok(())
            }
        };
        match *self {
            Ev::Poll(MAIN) => f.write_str("poll main task"),
            Ev::Poll(task) => write!(f, "poll task {}", task - 1),
            Ev::Turn => f.write_str("next turn of the event loop"),
            Ev::Clock(ns) => write!(f, "clock read: {:?} after start", Duration::from_nanos(ns)),
            Ev::Start {
                op,
                kind,
                fd,
                ref done,
                ..
            } => {
                write!(f, "op {op} {} ", kind_name(kind))?;
                if fd >= 0 {
                    write!(f, "on fd {fd} ")?;
                }
                f.write_str("started, ")?;
                show(f, done)
            }
            Ev::OpPoll { op, ref done, .. } => {
                write!(f, "op {op} polled, ")?;
                show(f, done)
            }
            Ev::NewMulti { multi, kind } => {
                write!(f, "multishot {multi} ({}) created", multi_name(kind))
            }
            Ev::Arm { multi, fd } => write!(f, "multishot {multi} armed on fd {fd}"),
            Ev::Multi { multi, out, .. } => {
                write!(f, "multishot {multi} polled, ")?;
                match out {
                    MultiOut::Pending => f.write_str("pending"),
                    MultiOut::NeedArm => f.write_str("needs arming"),
                    MultiOut::Item(res) => {
                        f.write_str("item ")?;
                        result(f, res)
                    }
                    MultiOut::Data(d) => write!(f, "{} bytes", d.len()),
                    MultiOut::Eof => f.write_str("end of stream"),
                }
            }
            Ev::TrySend { fd, res, .. } => {
                write!(f, "immediate send on fd {fd}: ")?;
                match res {
                    None => f.write_str("not now"),
                    Some(res) => result(f, res),
                }
            }
            Ev::EnsureBuf(ok) => write!(f, "receive buffer available: {ok}"),
            Ev::ReadCached { fd, res, .. } => {
                write!(f, "cached read on fd {fd}: ")?;
                match res {
                    None => f.write_str("not cached"),
                    Some(res) => result(f, res),
                }
            }
            Ev::Flag(what, value) => write!(f, "{}: {value}", flag_name(what)),
            Ev::Blocking(ready) => write!(f, "blocking job finished: {ready}"),
            Ev::Foreign(FOREIGN_RUN) => f.write_str("work sent from another thread ran"),
            Ev::Foreign(_) => f.write_str("a balanced job from another thread ran"),
            Ev::Trim => f.write_str("event loop trimmed its tables"),
            Ev::Value(what, v) if v < 0 => {
                write!(f, "{}: ", value_name(what))?;
                result(f, v.max(i64::from(i32::MIN)) as i32)
            }
            Ev::Value(what, v) => write!(f, "{}: {v}", value_name(what)),
            Ev::Note(kind, data) => {
                write!(f, "{} ({} bytes:", note_name(kind), data.len())?;
                for b in data.iter().take(32) {
                    write!(f, " {b:02x}")?;
                }
                f.write_str(if data.len() > 32 { " ...)" } else { ")" })
            }
            Ev::DriveEnd => f.write_str("event loop finished"),
            Ev::Truncated => f.write_str("recording cut short: the disk fell behind"),
            Ev::End => f.write_str("end of recording"),
        }
    }
}

// ------------------------------------------------------- public reader

/// A recording of one worker, read back from its file.
///
/// Open one with [`Recording::open`] to look at what a worker saw, in the
/// order it saw it: each event's [`Display`](fmt::Display) is one line of
/// plain text, which is what [`Recording::dump`] writes.
#[derive(Clone)]
pub struct Recording {
    pub(crate) header: Header,
    pub(crate) data: Vec<u8>,
    /// Where the first event starts.
    pub(crate) start: usize,
    events: usize,
    complete: bool,
}

impl fmt::Debug for Recording {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recording")
            .field("worker", &self.header.worker)
            .field("workers", &self.header.workers)
            .field("driver", &self.header.driver)
            .field("events", &self.events)
            .field("complete", &self.complete)
            .finish()
    }
}

pub(crate) fn invalid(what: impl fmt::Display) -> io::Error {
    Error::new(
        Code::RecordingInvalid,
        format!(
            "this is not a recording giong {} can read: {what}",
            env!("CARGO_PKG_VERSION")
        ),
        "pass a file that Builder::record or GIONG_RECORD wrote (worker-N.giongrec), read it \
         with the giong version that wrote it, and do not edit it.",
    )
    .into()
}

impl Recording {
    /// Reads the recording at `path`.
    ///
    /// # Errors
    ///
    /// `GIONG-E0041` ([`Code::RecordingInvalid`]) if the file is not a
    /// recording or was written by another version of the format; the
    /// error of the read otherwise.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Recording> {
        let path = path.as_ref();
        let data = crate::companion::read_granted(path)?;
        Self::from_bytes(data).map_err(|e| {
            if crate::error::code(&e) == Some(Code::RecordingInvalid) {
                invalid(format_args!("{}: {e}", path.display()))
            } else {
                e
            }
        })
    }

    /// Reads a recording from its bytes.
    ///
    /// # Errors
    ///
    /// `GIONG-E0041` ([`Code::RecordingInvalid`]) as for [`open`](Self::open).
    pub fn from_bytes(data: Vec<u8>) -> io::Result<Recording> {
        let mut cursor = Cursor::new(&data, 0);
        let header = cursor
            .header()
            .map_err(|c| invalid(format_args!("bad header at byte {}", c.0)))?;
        let start = cursor.pos;
        let mut events = 0;
        let mut complete = false;
        loop {
            match cursor.next() {
                Ok(None) => break,
                Ok(Some(ev)) => {
                    events += 1;
                    match ev {
                        Ev::End => {
                            complete = true;
                            break;
                        }
                        Ev::Truncated => break,
                        _ => {}
                    }
                }
                // A process that died mid-write leaves a torn last event:
                // what comes before it is still a recording.
                Err(_) if cursor.data.len() - cursor.pos < 64 * 1024 => break,
                Err(c) => return Err(invalid(format_args!("bad event at byte {}", c.0))),
            }
        }
        let end = cursor.pos;
        let mut data = data;
        data.truncate(end);
        Ok(Recording {
            header,
            data,
            start,
            events,
            complete,
        })
    }

    /// The index of the worker this recording is of.
    pub fn worker(&self) -> usize {
        self.header.worker
    }

    /// How many workers the recorded runtime had.
    pub fn workers(&self) -> usize {
        self.header.workers
    }

    /// The driver the recorded worker used.
    pub fn driver(&self) -> DriverKind {
        self.header.driver
    }

    /// The version of giong that wrote it.
    pub fn giong_version(&self) -> &str {
        &self.header.version
    }

    /// How many events it holds, the closing one included.
    pub fn len(&self) -> usize {
        self.events
    }

    /// `true` if it holds no events.
    pub fn is_empty(&self) -> bool {
        self.events == 0
    }

    /// `true` if the worker ran to its end while recording. `false` if the
    /// process died first (the recording ends at its last whole event,
    /// which is what replay reproduces), or if the disk could not keep up
    /// and recording stopped there.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// The events, in order.
    pub fn events(&self) -> Events<'_> {
        Events {
            cursor: Cursor::new(&self.data, self.start),
            index: 0,
        }
    }

    /// The index of the first event where `self` and `other` differ, or
    /// `None` if they are the same: compares two recordings, or a recording
    /// and its replay's.
    pub fn first_difference(&self, other: &Recording) -> Option<usize> {
        let (mut a, mut b) = (self.events(), other.events());
        loop {
            match (a.next(), b.next()) {
                (None, None) => return None,
                (Some(x), Some(y)) if x.ev == y.ev => {}
                (x, y) => return Some(x.or(y).map_or(0, |e| e.index)),
            }
        }
    }

    /// Writes every event as a line of text: its index, then what happened.
    pub fn dump(&self, out: &mut impl io::Write) -> io::Result<()> {
        writeln!(
            out,
            "giong {} recording of worker {} of {} ({}), {} events{}",
            self.header.version,
            self.header.worker,
            self.header.workers,
            self.header.driver,
            self.events,
            if self.complete { "" } else { ", incomplete" }
        )?;
        for event in self.events() {
            writeln!(out, "{event}")?;
        }
        Ok(())
    }
}

/// The events of a [`Recording`], in order.
#[derive(Clone)]
pub struct Events<'a> {
    cursor: Cursor<'a>,
    index: usize,
}

impl<'a> Iterator for Events<'a> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        // Checked when the recording was read.
        let ev = self.cursor.next().ok().flatten()?;
        let index = self.index;
        self.index += 1;
        Some(Event { index, ev })
    }
}

/// One event of a [`Recording`]: something a worker saw, such as an I/O
/// result, a clock read or which task it polled next. Its
/// [`Display`](fmt::Display) says what, in one line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event<'a> {
    index: usize,
    pub(crate) ev: Ev<'a>,
}

impl<'a> Event<'a> {
    /// Its position in the recording, from 0.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The bytes it carries: what a receive or read got. Empty for events
    /// without data.
    pub fn data(&self) -> &'a [u8] {
        match self.ev {
            Ev::Start { done: Some(d), .. } | Ev::OpPoll { done: Some(d), .. } => d.data,
            Ev::Multi {
                out: MultiOut::Data(d),
                ..
            } => d,
            Ev::ReadCached { data, .. } => data,
            _ => &[],
        }
    }
}

impl fmt::Display for Event<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{} {}", self.index, self.ev)
    }
}
