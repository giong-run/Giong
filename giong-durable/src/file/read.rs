//! Reading the file in pieces: a window that moves over it, for `open`, for
//! a rewrite, and for a single record. No record is ever held whole for
//! being checked, so memory does not grow with the log or with a record.

use std::io::{self, Read, Seek, SeekFrom};

use giong::yield_now;

use super::disk::LogFile;
use super::format::{
    decode, head_size, record_head, Fields, CHECK, COMMIT, COMMIT_SIZE, HEAD, HEADER, LEN, META,
    META_SIZE,
};
use super::hash::Key;
use super::index::{Applied, Index};
use crate::Error;

/// Lets the other tasks run between pieces of a long piece of work.
pub(super) struct Pace {
    left: usize,
    every: usize,
}

/// What a record costs besides its bytes, in bytes that take as long: its
/// lookups and its calls.
const PER_RECORD: usize = 256;

impl Pace {
    /// Yields after work on about `every` bytes.
    pub(super) fn new(every: usize) -> Pace {
        Pace { left: every, every }
    }

    /// How much is worked on at a time.
    pub(super) fn every(&self) -> usize {
        self.every
    }

    /// Counts `bytes` of one record.
    pub(super) async fn spend(&mut self, bytes: usize) {
        match self.left.checked_sub(bytes + PER_RECORD) {
            Some(left) => self.left = left,
            None => {
                self.left = self.every;
                yield_now().await;
            }
        }
    }
}

/// Bytes of the file from `at` on.
struct Window {
    buf: Vec<u8>,
    at: u64,
    /// How much is read at once.
    chunk: usize,
}

impl Window {
    fn new(chunk: usize) -> Window {
        Window {
            buf: Vec::new(),
            at: 0,
            chunk,
        }
    }

    /// The bytes from `off` on that are here.
    fn from(&self, off: u64) -> &[u8] {
        let skip = off.checked_sub(self.at).map(usize::try_from);
        match skip {
            Some(Ok(skip)) => self.buf.get(skip..).unwrap_or(&[]),
            _ => &[],
        }
    }

    /// Moves to `off` to hold `n` bytes from there, keeping what is here of
    /// them. Gives where to read on and how much, or `None` when they are
    /// here, or the file (`len` bytes long) has no more.
    fn slide(&mut self, off: u64, n: usize, len: u64) -> Option<(u64, usize)> {
        let have = self.from(off).len();
        let next = off + have as u64;
        if have >= n || next >= len {
            return None;
        }
        let gone = self.buf.len() - have;
        self.buf.drain(..gone);
        self.at = off;
        let want = n.max(self.chunk) - have;
        Some((next, want.min((len - next) as usize)))
    }
}

/// What a file held when it was opened.
pub(super) struct Contents {
    pub(super) index: Index,
    /// The end of the last whole batch, and its start.
    pub(super) end: u64,
    pub(super) last_batch: u64,
    /// Bytes below `whole` that are neither an entry nor a message: the
    /// header, and what a rewrite adds.
    pub(super) overhead: u64,
    /// How far something other than zeros follows the end.
    pub(super) torn_to: u64,
    /// Set for a file that was cut by hand to end below its header's
    /// `whole`, at a batch's end.
    pub(super) shortened: bool,
}

/// Why a file cannot be opened.
pub(super) enum Refused {
    Io(io::Error),
    /// Acknowledged records are damaged: the byte the first of them lies
    /// at, and the end of the batches before it.
    Damaged {
        at: u64,
        end: u64,
    },
    /// The record there passes its check but cannot be read.
    Unreadable(u64),
}

impl From<io::Error> for Refused {
    fn from(e: io::Error) -> Self {
        Refused::Io(e)
    }
}

/// Reads a file from `open`, which is not async.
pub(super) struct Reader<'a> {
    file: &'a std::fs::File,
    len: u64,
    key: Key,
    window: Window,
}

impl<'a> Reader<'a> {
    pub(super) fn new(file: &'a std::fs::File, len: u64, key: Key, chunk: usize) -> Self {
        Reader {
            file,
            len,
            key,
            window: Window::new(chunk),
        }
    }

    /// The bytes from `off` on: `n` at least, unless the file ends before.
    pub(super) fn at(&mut self, off: u64, n: usize) -> io::Result<&[u8]> {
        if let Some((from, want)) = self.window.slide(off, n, self.len) {
            let mut file = self.file;
            file.seek(SeekFrom::Start(from))?;
            file.take(want as u64).read_to_end(&mut self.window.buf)?;
        }
        Ok(self.window.from(off))
    }

    /// The length of kind and body, and the kind, of the record at `off`, if
    /// a whole one is there that passes its check.
    fn record(&mut self, off: u64) -> io::Result<Option<(usize, u8)>> {
        let Some((len, kind)) = record_head(self.at(off, LEN + 1)?) else {
            return Ok(None);
        };
        let check_at = off + (LEN + len) as u64;
        if check_at + CHECK as u64 > self.len {
            return Ok(None);
        }
        let chunk = self.window.chunk;
        let mut hasher = self.key.hasher();
        let mut at = off;
        while at < check_at {
            let left = usize::try_from(check_at - at).unwrap_or(usize::MAX);
            let bytes = self.at(at, left.min(chunk))?;
            let n = bytes.len().min(left);
            if n == 0 {
                return Ok(None);
            }
            hasher.write(&bytes[..n]);
            at += n as u64;
        }
        let check = Fields(self.at(check_at, CHECK)?).u64();
        Ok((check == Some(hasher.finish())).then_some((len, kind)))
    }

    /// The number that a commit or meta record at `off` holds.
    fn number(&mut self, off: u64, len: usize) -> io::Result<Option<u64>> {
        if len != 1 + 8 {
            return Ok(None);
        }
        let bytes = self.at(off, LEN + len)?;
        Ok(bytes.get(LEN + 1..).and_then(|b| Fields(b).u64()))
    }

    /// The effect of the record at `off`, which passed its check.
    fn applied(&mut self, off: u64, len: usize) -> io::Result<Option<Applied>> {
        let mut n = HEAD.min(LEN + len);
        loop {
            let bytes = self.at(off, n)?;
            match head_size(bytes, len) {
                Some(size) if size > bytes.len() && size > n => n = size,
                Some(size) => return Ok(bytes.get(..size).and_then(|h| decode(h, len, off))),
                None => return Ok(None),
            }
        }
    }

    /// Reads the log: its index and the end of its last whole batch, before
    /// the first record that is cut short or fails its check.
    ///
    /// Refuses a log where that damage is in a batch that was acknowledged:
    /// it lies below `whole`, or a later batch follows it.
    pub(super) fn contents(&mut self, whole: u64) -> Result<Contents, Refused> {
        let mut index = Index::new();
        let mut at = HEADER as u64;
        let (mut end, mut last_batch) = (at, at);
        let mut overhead = at;
        // The effects of the records since `end`.
        let mut batch: Vec<Applied> = Vec::new();
        while let Some((len, kind)) = self.record(at)? {
            let next = at + (LEN + len + CHECK) as u64;
            match kind {
                COMMIT => {
                    if self.number(at, len)? != Some(end) {
                        return Err(Refused::Unreadable(at));
                    }
                    for a in batch.drain(..) {
                        index.apply(a);
                    }
                    if next <= whole {
                        overhead += COMMIT_SIZE;
                    }
                    last_batch = end;
                    end = next;
                }
                META => {
                    let id = self.number(at, len)?.ok_or(Refused::Unreadable(at))?;
                    index.next_message = index.next_message.max(id);
                    overhead += META_SIZE;
                }
                _ => {
                    let a = self.applied(at, len)?;
                    batch.push(a.ok_or(Refused::Unreadable(at))?);
                }
            }
            at = next;
        }
        // Cut there by hand, to keep what comes before damage.
        let shortened = end < whole && end == self.len;
        let torn_to = self.last_byte(end)?;
        if end < whole && !shortened || self.later_batch(end, torn_to)? {
            return Err(Refused::Damaged { at, end });
        }
        Ok(Contents {
            index,
            end,
            last_batch,
            overhead,
            torn_to,
            shortened,
        })
    }

    /// Whether the commit record of a batch that starts after `end` is
    /// anywhere past it, before the zeros from `zeros` on: that batch was written after the one at `end` was
    /// durable and acknowledged. (The batch at `end` naming itself is the
    /// one a crash may have torn, its commit written before its start.)
    fn later_batch(&mut self, end: u64, zeros: u64) -> io::Result<bool> {
        let size = COMMIT_SIZE as usize;
        let mut head = [0; LEN + 1];
        head[..LEN].copy_from_slice(&(1 + 8u32).to_le_bytes());
        head[LEN] = COMMIT;
        let mut at = end + 1;
        // Its check may end in zeros; it does not begin with one.
        while at < zeros {
            // Whatever is at hand, so that a file full of what looks like
            // commit records does not move the window for each.
            let bytes = self.at(at, size)?;
            if bytes.len() < size {
                return Ok(false);
            }
            let starts = bytes.len() - size + 1;
            let found = (0..starts).find(|&i| bytes[i..].starts_with(&head));
            let Some(found) = found else {
                at += starts as u64;
                continue;
            };
            at += found as u64;
            if let Some((len, _)) = self.record(at)? {
                let start = self.number(at, len)?;
                if start.is_some_and(|start| start > end && start < at) {
                    return Ok(true);
                }
            }
            at += 1;
        }
        Ok(false)
    }

    /// Where the last byte past `end` that is not zero ends; `end` if there
    /// is none.
    fn last_byte(&mut self, end: u64) -> io::Result<u64> {
        /// The file is grown by megabytes of them: compared many at a time,
        /// they take no time in a debug build either.
        const ZEROS: [u8; 4096] = [0; 4096];
        let (mut at, mut last) = (end, end);
        loop {
            let bytes = self.at(at, 1)?;
            if bytes.is_empty() {
                return Ok(last);
            }
            let mut pieces = bytes.chunks(ZEROS.len()).enumerate();
            if let Some((n, piece)) = pieces.rfind(|(_, p)| **p != ZEROS[..p.len()]) {
                let i = piece.iter().rposition(|&b| b != 0).unwrap_or(0);
                last = at + (n * ZEROS.len() + i) as u64 + 1;
            }
            at += bytes.len() as u64;
        }
    }
}

/// Reads a log front to back while other tasks run, for a rewrite.
pub(super) struct Source<'a> {
    log: &'a LogFile,
    /// The end of the log.
    end: u64,
    window: Window,
}

impl<'a> Source<'a> {
    pub(super) fn new(log: &'a LogFile, end: u64, chunk: usize) -> Self {
        Source {
            log,
            end,
            window: Window::new(chunk),
        }
    }

    /// The bytes from `off` on: `n` at least, unless the log ends before.
    pub(super) async fn at(&mut self, off: u64, n: usize) -> io::Result<&[u8]> {
        while let Some((from, want)) = self.window.slide(off, n, self.end) {
            let (res, piece) = self.log.file.read_at(Vec::with_capacity(want), from).await;
            if res? == 0 {
                break;
            }
            self.window.buf.extend_from_slice(&piece);
        }
        Ok(self.window.from(off))
    }
}

/// The error for a record that fails its check, found at `off` after the
/// file was opened.
pub(super) fn damaged(off: u64) -> Error {
    Error::new(
        crate::Code::DurableJournal,
        format!(
            "the journal record at byte {off} fails its check: the file was damaged after it was \
             opened"
        ),
        "look for a failing disk, or for something else that writes to the file. Restore the \
         journal file from a backup or a replica: the record's value is lost, and the journal \
         gives no other bytes for it.",
    )
}

/// Reads the record at `off`, which has `head` bytes before its `len` bytes
/// of data, checks it, and gives the two apart.
pub(super) async fn read_record(
    log: &LogFile,
    off: u64,
    head: usize,
    len: usize,
    pace: &mut Pace,
) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let size = head + len + CHECK;
    let mut hasher = log.key.hasher();
    let mut before = Vec::with_capacity(head);
    // The data, and for a moment the check after it.
    let mut data: Vec<u8> = Vec::new();
    let mut at = 0;
    while at < size {
        // The first piece holds the head: it is as long as `every` at least
        // or the whole record.
        let want = (size - at).min(pace.every.max(head));
        let (res, piece) = log
            .file
            .read_at(Vec::with_capacity(want), off + at as u64)
            .await;
        if res.map_err(Error::journal)? == 0 {
            return Err(damaged(off));
        }
        let checked = piece.len().min((size - CHECK).saturating_sub(at));
        hasher.write(&piece[..checked]);
        let to_head = piece.len().min(head - before.len());
        before.extend_from_slice(&piece[..to_head]);
        if at == 0 {
            data.reserve_exact(size - head);
        }
        data.extend_from_slice(&piece[to_head..]);
        at += piece.len();
        pace.spend(piece.len()).await;
    }
    let check = Fields(&data[len..]).u64();
    if check != Some(hasher.finish()) {
        return Err(damaged(off));
    }
    data.truncate(len);
    Ok((before, data))
}
