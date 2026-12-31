//! The log: opening it, committing a batch to it, and writing it anew
//! without its dead records.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::companion::{Create, EntryAt, Opening};
use giong::fs::File;
use giong::yield_now;

use super::disk::{Disk, Lock, LogFile};
use super::format::{
    self, entry_size, message_size, record_head, record_size, start_size, Fields, Header, CHECK,
    COMMIT_SIZE, CONSUMED, CONSUMED_AT, DELETE, ENTRY, HEAD, HEADER, LEN, MAGIC, MESSAGE, META,
    RUN, START,
};
use super::hash::Key;
use super::index::{Applied, Index};
use super::read::{damaged, Contents, Pace, Reader, Refused, Source};
use super::write::Out;
use crate::engine::now_ms;
use crate::group::Backend;
use crate::store::{Key as Name, Kind, Message, Record, Start};
use crate::{Code, Error};

/// The sizes the journal works with; tests make them small.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    /// How much is read, written or hashed before other tasks run.
    pub(super) chunk: usize,
    /// How far ahead of the log the file is grown with zeros.
    pub(super) grow: u64,
    /// The log is written anew once its dead bytes pass both its live bytes
    /// and this.
    pub(super) rewrite_after: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            chunk: 256 << 10,
            grow: 4 << 20,
            rewrite_after: 32 << 20,
        }
    }
}

/// How many workflows are looked at, or records applied, before other tasks
/// run.
const AT_ONCE: usize = 1024;

/// How long after opening the log anew failed it is not tried again.
const REOPEN: Duration = Duration::from_secs(1);

/// What a batch carries.
pub(crate) enum Op {
    Start(Start),
    /// A step or the finish of a run of a workflow.
    Entry(Name, u128, Record),
    Message(Message),
    /// Delete the workflows that finished before a time.
    Delete(Delete),
}

/// Which workflows to delete. They are looked up when the batch is written,
/// not when it is queued: by then an earlier batch may have deleted one of
/// them.
pub(crate) struct Delete {
    /// In milliseconds since the epoch.
    pub(super) finished_by: u64,
    /// How many at most.
    pub(super) max: usize,
    /// Where the number of workflows deleted goes.
    pub(super) deleted: Rc<Cell<u64>>,
}

/// A record a batch is about to write.
enum Planned<'a> {
    Start(&'a Start),
    Entry(u128, &'a Record),
    Message(u64, u128, &'a Message),
    Consumed(u64),
    Delete(u128),
}

/// What a batch does so far to the workflows, before it is written.
#[derive(Default)]
struct Pending<'a> {
    started: HashMap<&'a str, u128>,
    entries: HashSet<(u128, u32)>,
    finished: HashSet<u128>,
    keys: HashSet<(u128, &'a str)>,
    consumed: HashSet<u64>,
    deleted: HashSet<u128>,
}

pub(crate) struct Log {
    pub(super) path: PathBuf,
    /// The path once more: under capability grants, in the directory they
    /// allowed when the journal was opened, whatever is there since.
    place: EntryAt,
    /// The file the path names. It is replaced together with the index: who
    /// takes a place from the index takes the file in the same turn.
    file: RefCell<Rc<LogFile>>,
    index: RefCell<Index>,
    /// Where the next record goes: the end of the valid log.
    end: Cell<u64>,
    /// The file's length: the log is followed by zeros up to here.
    pub(super) allocated: Cell<u64>,
    /// The bytes of the log that are not records of the index and stay when
    /// it is written anew.
    overhead: Cell<u64>,
    /// Set when it is not known what is on the disk: nothing more is written
    /// until the file was opened and read again.
    broken: Cell<bool>,
    /// When that failed last.
    reopened: Cell<Option<Instant>>,
    /// Why the log could not be written anew, for the next `forget` to say.
    pub(super) rewrite_failed: RefCell<Option<Error>>,
    /// The log is not written anew before it is this long, after that
    /// failed.
    rewrite_from: Cell<u64>,
    /// Bytes of a torn batch zeroed when the file was opened.
    pub(super) cut: u64,
    pub(super) limits: Limits,
    pub(super) disk: Disk,
}

/// `<path><extension>`, whole name kept: journals named `j.0` and `j.1` must
/// not share a temporary file or a lock.
fn beside(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(extension);
    PathBuf::from(name)
}

/// The file the log at `path` is written to anew before it takes its place.
fn temporary(path: &Path) -> PathBuf {
    beside(path, ".new")
}

/// The file `path` names, by the one name everybody finds it under: with
/// another working directory, or through a link, the same path would name
/// another lock, and a log that is written anew would not take the place of
/// this one. The file need not exist.
fn resolved(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_owned();
    // As many links as Linux follows.
    for _ in 0..40 {
        match std::fs::canonicalize(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            found => return found,
        }
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let parent = parent.unwrap_or(Path::new(".")).to_owned();
        // A link to a file that does not exist yet, or no file at all.
        match std::fs::read_link(&path) {
            Ok(to) => path = parent.join(to),
            Err(_) => {
                let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
                return Ok(std::fs::canonicalize(parent)?.join(name));
            }
        }
    }
    Err(io::Error::other("too many links lead to the journal"))
}

fn lock_of(path: &Path) -> PathBuf {
    beside(path, ".lock")
}

/// The error for a journal of its own (it has a lock file) that has the name
/// of this one's temporary file: it must not be overwritten.
fn taken(path: &Path) -> Error {
    Error::journal(format!(
        "{} is a journal of its own (it has a lock file), and it is where {} is written anew when \
         it is compacted: give one of the two another name, or remove the lock file if that journal \
         is gone",
        temporary(path).display(),
        path.display()
    ))
}

impl Log {
    /// Opens (or creates) the log at `path`.
    pub(super) fn open(path: &Path, limits: Limits) -> Result<Log, Error> {
        let entry = |path: &Path| EntryAt::new(path, "open the journal").map_err(Error::opening);
        // Asked before anything is looked at there, and again for where a
        // link led.
        entry(path)?;
        let path = resolved(path).map_err(Error::journal)?;
        let place = entry(&path)?;
        let lock = lock(&place)?;
        let tmp = place.beside(&temporary(&path));
        let other = tmp.beside(&lock_of(tmp.path()));
        if other.exists().unwrap_or(true) {
            return Err(taken(&path));
        }
        // A rewrite a crash interrupted before its rename: the log is whole
        // without it. One that cannot be removed only fails the next rewrite.
        let _ = tmp.remove();
        let disk = Disk::new(lock);
        let opened = read_in(&disk, &place, limits.chunk, true)?;
        Ok(Log {
            path,
            place,
            file: RefCell::new(Rc::new(opened.file)),
            index: RefCell::new(opened.found.index),
            end: Cell::new(opened.found.end),
            allocated: Cell::new(opened.len),
            overhead: Cell::new(opened.found.overhead),
            broken: Cell::new(false),
            reopened: Cell::new(None),
            rewrite_failed: RefCell::default(),
            rewrite_from: Cell::new(0),
            cut: opened.found.torn_to - opened.found.end,
            limits,
            disk,
        })
    }

    /// Opens the file again after a write to it failed, as a process that
    /// starts after a crash does: what the last batch left is read, or
    /// zeroed, and made durable before anything follows it.
    ///
    /// Not async: the log and the index must not be apart while other tasks
    /// run, and a disk that failed has held them up already.
    pub(super) fn reopen(&self) -> Result<(), Error> {
        let failed = |e: &dyn std::fmt::Display| {
            Error::journal(format!(
                "an earlier write to it failed, and opening it again did too: {e}"
            ))
        };
        if self.reopened.get().is_some_and(|t| t.elapsed() < REOPEN) {
            return Err(failed(&"it is tried again in a moment"));
        }
        // From a runtime that ended: it would land on what follows here.
        if self.disk.is_writing() {
            return Err(failed(&"a write to it has not ended yet"));
        }
        let opened = read_in(&self.disk, &self.place, self.limits.chunk, false);
        let opened = opened.and_then(|opened| {
            let same = opened.file.key == self.file.borrow().key;
            if same && opened.found.end < self.end.get() {
                return Err(refused(
                    &self.path,
                    "it ends before the last batch that was acknowledged",
                ));
            }
            Ok(opened)
        });
        let opened = match opened {
            Ok(opened) => opened,
            Err(e) => {
                self.reopened.set(Some(Instant::now()));
                return Err(failed(&e.message()));
            }
        };
        self.reopened.set(None);
        self.rewrite_from.set(0);
        self.end.set(opened.found.end);
        self.allocated.set(opened.len);
        self.overhead.set(opened.found.overhead);
        *self.file.borrow_mut() = Rc::new(opened.file);
        *self.index.borrow_mut() = opened.found.index;
        self.broken.set(false);
        Ok(())
    }

    /// The log's length and the bytes of it that stay when it is written
    /// anew.
    pub(super) fn size(&self) -> (u64, u64) {
        let live = self.overhead.get() + self.index.borrow().live;
        (self.end.get(), live)
    }

    /// Whether the log is worth writing anew: its dead bytes outweigh its
    /// live ones and [`Limits::rewrite_after`].
    fn mostly_dead(&self) -> bool {
        let (size, live) = self.size();
        size.saturating_sub(live) > live.max(self.limits.rewrite_after)
    }

    /// The file, and what `find` takes from the index that belongs to it.
    pub(super) fn look<T>(&self, find: impl FnOnce(&Index) -> T) -> (Rc<LogFile>, T) {
        let found = find(&self.index.borrow());
        (self.file.borrow().clone(), found)
    }

    /// What `batch` writes: for each item whether it is accepted, the
    /// records, and their size.
    async fn plan<'a>(&self, batch: &'a [Op]) -> (Vec<bool>, Vec<Planned<'a>>, u64) {
        let mut accepted = Vec::with_capacity(batch.len());
        let mut plan = Vec::with_capacity(batch.len());
        let mut size = 0;
        let mut pending = Pending::default();
        let mut next_message = self.index.borrow().next_message;
        for op in batch {
            let mut accept = true;
            match op {
                Op::Start(s) => {
                    accept = self.index.borrow().find(&s.key).is_none()
                        && !pending.started.contains_key(&*s.key);
                    if accept {
                        pending.started.insert(&s.key, s.run);
                        size += start_size(s.key.len(), s.input.len());
                        plan.push(Planned::Start(s));
                    }
                }
                Op::Entry(key, run, r) => {
                    let free = match self.index.borrow().workflows.get(run) {
                        Some(w) => w.finished_at().is_none() && w.step(r.seq).is_none(),
                        None => pending.started.get(&**key) == Some(run),
                    };
                    accept = free
                        && !pending.finished.contains(run)
                        && pending.entries.insert((*run, r.seq));
                    if accept {
                        if r.kind == Kind::Finish {
                            pending.finished.insert(*run);
                        }
                        size += entry_size(r.name.len() + r.data.len());
                        plan.push(Planned::Entry(*run, r));
                        let index = self.index.borrow();
                        let waits =
                            |id: &u64| index.messages.contains_key(id) && !index.is_consumed(*id);
                        if let Some(id) = r.takes.filter(waits) {
                            if pending.consumed.insert(id) {
                                size += record_size(8);
                                plan.push(Planned::Consumed(id));
                            }
                        }
                    }
                }
                Op::Message(m) => {
                    let index = self.index.borrow();
                    let found = index.find(&m.to);
                    let run = found.map(|(run, _)| run);
                    let run = run.or_else(|| pending.started.get(&*m.to).copied());
                    let Some(run) = run else {
                        accepted.push(false);
                        continue;
                    };
                    let known = m
                        .key
                        .as_deref()
                        .is_some_and(|k| index.has_key(run, k) || pending.keys.contains(&(run, k)));
                    let ended = found.is_some_and(|(_, w)| w.finished_at().is_some());
                    accept = known || !ended && !pending.finished.contains(&run);
                    if accept && !known {
                        pending.keys.extend(m.key.as_deref().map(|k| (run, k)));
                        size += size_of(m);
                        plan.push(Planned::Message(next_message, run, m));
                        next_message += 1;
                    }
                }
                Op::Delete(d) => size += self.plan_delete(d, &mut pending, &mut plan).await,
            }
            accepted.push(accept);
        }
        (accepted, plan, size)
    }

    /// Adds the delete records `d` asks for to `plan`; gives their size.
    async fn plan_delete(
        &self,
        d: &Delete,
        pending: &mut Pending<'_>,
        plan: &mut Vec<Planned<'_>>,
    ) -> u64 {
        let mut deleted = 0;
        let mut from = Bound::Unbounded;
        'all: loop {
            {
                let index = self.index.borrow();
                let mut looked_at = 0;
                for (&run, w) in index.workflows.range((from, Bound::Unbounded)) {
                    // A run begins with the time it was drawn at: this one
                    // and all that follow finished later than asked for.
                    if deleted == d.max || (run >> 80) as u64 > d.finished_by {
                        break 'all;
                    }
                    if looked_at == AT_ONCE {
                        break;
                    }
                    looked_at += 1;
                    from = Bound::Excluded(run);
                    if w.finished_at().is_some_and(|at| at <= d.finished_by)
                        && pending.deleted.insert(run)
                    {
                        plan.push(Planned::Delete(run));
                        deleted += 1;
                    }
                }
                if looked_at < AT_ONCE {
                    break;
                }
            }
            yield_now().await;
        }
        d.deleted.set(deleted as u64);
        deleted as u64 * record_size(RUN)
    }

    /// Writes a batch of `size` bytes, makes it durable and applies it to
    /// the index.
    async fn write(&self, plan: Vec<Planned<'_>>, size: u64) -> Result<(), Error> {
        let file = self.file.borrow().clone();
        let base = self.end.get();
        let end = base + size + COMMIT_SIZE;
        // Out of space is found here, before the log is touched: only this
        // batch fails.
        if end > self.allocated.get() {
            self.grow(&file, end).await.map_err(Error::journal)?;
        }
        let applied = match self.write_records(&file, base, plan).await {
            Ok((applied, wrote)) if wrote == end => applied,
            // What is past the end of the log is not known: another batch
            // written there could be followed by what is left of this one.
            // After a failed sync it is worse: the kernel may have dropped
            // the pages it could not write and count them as written, so
            // another sync could succeed without them.
            res => {
                self.broken.set(true);
                return Err(match res {
                    Err(e) => Error::journal(e),
                    Ok(_) => Error::journal("a batch did not have the size it was planned with"),
                });
            }
        };
        self.end.set(end);
        let mut applied = applied.into_iter();
        loop {
            {
                let mut index = self.index.borrow_mut();
                for a in applied.by_ref().take(AT_ONCE) {
                    index.apply(a);
                }
            }
            if applied.len() == 0 {
                return Ok(());
            }
            yield_now().await;
        }
    }

    /// Writes the records and their commit record from `base` on and syncs
    /// the file; gives what they do to the index, and where they end.
    async fn write_records(
        &self,
        file: &LogFile,
        base: u64,
        plan: Vec<Planned<'_>>,
    ) -> io::Result<(Vec<Applied>, u64)> {
        let at = now_ms();
        let mut applied = Vec::with_capacity(plan.len());
        let mut out = Out::new(&self.disk, file, base, self.limits.chunk);
        for p in plan {
            applied.push(match p {
                Planned::Start(s) => Applied::Start {
                    run: s.run,
                    key: s.key.clone(),
                    step: out.start(s).await?,
                },
                Planned::Entry(run, r) => Applied::Entry {
                    run,
                    step: out.entry(run, r, at).await?,
                    at,
                },
                Planned::Message(id, run, m) => {
                    Applied::Message(Box::new((id, out.message(id, run, m).await?, false)))
                }
                Planned::Consumed(id) => {
                    out.short(CONSUMED, &id.to_le_bytes()).await?;
                    Applied::Consumed(id)
                }
                Planned::Delete(run) => {
                    out.short(DELETE, &run.to_le_bytes()).await?;
                    Applied::Delete(run)
                }
            });
        }
        out.commit(base).await?;
        out.flush().await?;
        self.disk.sync_data(file).await?;
        Ok((applied, out.pos()))
    }

    /// Grows the file with zeros until the log may end at `end`, and a few
    /// MiB further: writes then land in blocks the file already has, and
    /// `fdatasync` has the data to flush but no file size or extent to
    /// journal.
    async fn grow(&self, file: &LogFile, end: u64) -> io::Result<()> {
        let from = self.allocated.get();
        let step = self.limits.grow;
        let to = end.div_ceil(step) * step + step;
        let chunk = self.limits.chunk as u64;
        let mut zeros = vec![0u8; (to - from).min(chunk) as usize];
        let mut at = from;
        while at < to {
            zeros.truncate((to - at).min(chunk) as usize);
            let (res, z) = self.disk.write(file, zeros, at).await;
            zeros = z;
            if let Err(e) = res {
                let len = file.file.len()?;
                if len >= end {
                    // The batch fits all the same.
                    self.allocated.set(len);
                    return Ok(());
                }
                // Others need the space that is left: this journal's next
                // batches, and whatever else writes to the disk. Not async:
                // the log must not grow again meanwhile.
                let cut = self.place.open(Opening::WRITE);
                let cut = cut.and_then(|f| f.set_len(from));
                self.allocated
                    .set(if cut.is_ok() { from } else { from.max(len) });
                return Err(e);
            }
            at += zeros.len() as u64;
        }
        self.allocated.set(to);
        Ok(())
    }

    /// Writes the live records to `<path>.new`, makes it durable and renames
    /// it over the log, so a crash leaves either the old log or the new one.
    /// Appends wait for it; other tasks run between its pieces.
    pub(super) async fn rewrite(&self) -> Result<(), Error> {
        let old = self.file.borrow().clone();
        let tmp = temporary(&self.path);
        if giong::fs::metadata(lock_of(&tmp)).await.is_ok() {
            return Err(taken(&self.path));
        }
        // The last handle of the old file: closing that one frees all its
        // blocks, which takes long for a long log.
        let last = self.place.open(Opening::READ);
        let last = last.map_err(Error::journal)?;
        let new = successor(&last, &self.place.beside(&tmp)).map_err(Error::journal)?;
        let new = LogFile {
            file: File::from_std(new),
            key: Key::random(),
        };
        let mut res = self.copy_live(&old, &new).await;
        if res.is_ok() {
            if let Err(e) = self.disk.rename(&new, &tmp, &self.path).await {
                // Which file does the path name now? Each has its own key.
                match key_of(&self.path).await {
                    Some(key) if key == new.key => {}
                    Some(key) if key == old.key => res = Err(Error::journal(e)),
                    _ => {
                        self.broken.set(true);
                        return Err(Error::journal(e));
                    }
                }
            }
        }
        let (index, end) = match res {
            Ok(done) => done,
            Err(e) => {
                // The log is as it was.
                let _ = new.file.close().await;
                let _ = giong::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        // The path names the new file: write there from here on, even if
        // making the rename durable fails below.
        self.end.set(end);
        self.allocated.set(end);
        self.overhead.set(end - index.live);
        *self.file.borrow_mut() = Rc::new(new);
        let mut dead = self.index.replace(index);
        let synced = self.disk.sync_dir(&self.path).await;
        // Unless a reader still has it.
        if let Some(old) = Rc::into_inner(old) {
            let _ = old.file.close().await;
        }
        drop(giong::spawn_blocking(move || drop(last)));
        while dead.shed(AT_ONCE) {
            yield_now().await;
        }
        synced.map_err(|e| {
            // After a crash the path may name the old file again.
            self.broken.set(true);
            Error::journal(e)
        })
    }

    /// Copies the live records of `old` to `new`, in the order they are in,
    /// and makes it durable; gives its index and its end.
    async fn copy_live(&self, old: &LogFile, new: &LogFile) -> Result<(Index, u64), Error> {
        let end = self.end.get();
        let chunk = self.limits.chunk;
        let io = Error::journal;
        let mut source = Source::new(old, end, chunk);
        let mut pace = Pace::new(chunk);
        let mut out = Out::new(&self.disk, new, HEADER as u64, chunk);
        let mut index = Index::new();
        index.next_message = self.index.borrow().next_message;
        let mut batch = out.pos();
        out.short(META, &index.next_message.to_le_bytes())
            .await
            .map_err(io)?;
        let mut at = HEADER as u64;
        while at < end {
            let head = source.at(at, HEAD).await.map_err(io)?;
            let (len, _) = record_head(head).ok_or_else(|| damaged(at))?;
            if let Some(mut live) = self.live(head, at) {
                let off = out.begin(len);
                live.moved_to(off);
                copy_record(&mut source, old, at, len, &live, &mut out, &mut pace).await?;
                index.apply(live);
                // Batches, so that opening the file has few records at a
                // time that are not committed yet.
                if out.pos() - batch >= chunk as u64 {
                    out.commit(batch).await.map_err(io)?;
                    batch = out.pos();
                }
            }
            pace.spend(0).await;
            at += (LEN + len + CHECK) as u64;
        }
        if index.live != self.index.borrow().live {
            return Err(Error::journal(
                "the log does not hold every record its index has; it was left as it is",
            ));
        }
        if out.pos() > batch {
            out.commit(batch).await.map_err(io)?;
        }
        out.flush().await.map_err(io)?;
        let end = out.pos();
        let header = Header {
            key: new.key,
            whole: end,
        };
        let (res, _) = self.disk.write(new, header.encode().to_vec(), 0).await;
        res.map_err(io)?;
        self.disk.sync_all(new).await.map_err(io)?;
        Ok((index, end))
    }

    /// The effect of the record at `at`, which starts with `head`, if the
    /// index points at it.
    fn live(&self, head: &[u8], at: u64) -> Option<Applied> {
        let index = self.index.borrow();
        let mut f = Fields(head.get(LEN + 1..)?);
        match head[LEN] {
            START => {
                let run = f.run()?;
                let w = index.workflows.get(&run)?;
                let step = *w.step(0).filter(|s| s.off == at)?;
                let key = w.key.clone();
                Some(Applied::Start { run, key, step })
            }
            ENTRY => {
                let (run, seq) = (f.run()?, f.u32()?);
                let step = *index.step(run, seq).filter(|s| s.off == at)?;
                let _ = (f.u8()?, f.u32()?);
                let at = f.u64()?;
                Some(Applied::Entry { run, step, at })
            }
            MESSAGE => {
                let id = f.u64()?;
                let m = index.messages.get(&id).filter(|m| m.off == at)?;
                let consumed = index.is_consumed(id);
                Some(Applied::Message(Box::new((id, m.clone(), consumed))))
            }
            _ => None,
        }
    }
}

impl Applied {
    /// The same start, entry or message, copied to `off`.
    fn moved_to(&mut self, off: u64) {
        match self {
            Applied::Start { step, .. } | Applied::Entry { step, .. } => step.off = off,
            Applied::Message(m) => m.1.off = off,
            Applied::Consumed(_) | Applied::Delete(_) => {}
        }
    }
}

/// Copies the record at `at` to `out`, which has begun it, checking it on
/// the way: a damaged one must not get a check that says otherwise.
async fn copy_record(
    source: &mut Source<'_>,
    old: &LogFile,
    at: u64,
    len: usize,
    live: &Applied,
    out: &mut Out<'_>,
    pace: &mut Pace,
) -> Result<(), Error> {
    let io = Error::journal;
    let mut hasher = old.key.hasher();
    let end = LEN + len;
    let mut done = 0;
    while done < end {
        let want = (end - done).min(pace.every());
        let bytes = source.at(at + done as u64, want).await.map_err(io)?;
        let mut bytes = &bytes[..bytes.len().min(end - done)];
        if bytes.is_empty() {
            return Err(damaged(at));
        }
        hasher.write(bytes);
        let n = bytes.len();
        if done == 0 {
            // The length is written already.
            let mut from = LEN;
            if let Applied::Message(m) = live {
                out.put(&bytes[LEN..CONSUMED_AT]).await.map_err(io)?;
                out.put(&[u8::from(m.2)]).await.map_err(io)?;
                from = CONSUMED_AT + 1;
            }
            bytes = &bytes[from..];
        }
        out.put(bytes).await.map_err(io)?;
        done += n;
        pace.spend(n).await;
    }
    let check = source.at(at + end as u64, CHECK).await.map_err(io)?;
    if Fields(check).u64() != Some(hasher.finish()) {
        return Err(damaged(at));
    }
    out.finish().await.map_err(io)
}

impl Backend for Log {
    type Item = Op;

    fn refused(op: &Op) -> Error {
        match op {
            Op::Start(s) => Error::already_started(&s.key),
            Op::Entry(key, _, r) => Error::conflict(key, r.seq),
            Op::Message(m) => Error::not_running(&m.to),
            Op::Delete(_) => Error::journal("a record was refused"),
        }
    }

    async fn commit(&self, batch: &[Op]) -> Result<Vec<bool>, Error> {
        if self.broken.get() {
            self.reopen()?;
        }
        let (accepted, plan, size) = self.plan(batch).await;
        if !plan.is_empty() {
            let unfinished = Unfinished(&self.broken);
            let written = self.write(plan, size).await;
            unfinished.done();
            written?;
        }
        Ok(accepted)
    }

    async fn tidy(&self) {
        if self.broken.get() || !self.mostly_dead() || self.end.get() < self.rewrite_from.get() {
            return;
        }
        let unfinished = Unfinished(&self.broken);
        let rewritten = self.rewrite().await;
        unfinished.done();
        if let Err(e) = rewritten {
            // The log is as it was, and takes appends. Every attempt reads
            // all of it: not one for each batch.
            self.rewrite_from
                .set(self.end.get() + self.limits.rewrite_after);
            *self.rewrite_failed.borrow_mut() = Some(e);
        } else {
            self.rewrite_from.set(0);
        }
    }
}

/// Held while the log is written to. If that work is dropped halfway (its
/// runtime ended), nobody knows what of it is on the disk: a shorter batch
/// written over it would be followed by what is left of it.
struct Unfinished<'a>(&'a Cell<bool>);

impl Unfinished<'_> {
    fn done(self) {
        std::mem::forget(self);
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

/// A log's file, opened and read.
struct Opened {
    file: LogFile,
    /// The file's length.
    len: u64,
    found: Contents,
}

/// Opens the log at `place`, or `create`s it, reads it, and makes durable
/// what it holds. Not async.
fn read_in(disk: &Disk, place: &EntryAt, chunk: usize, create: bool) -> Result<Opened, Error> {
    let path = place.path();
    let how = Opening {
        read: true,
        create: if create {
            Create::IfMissing
        } else {
            Create::Never
        },
        mode: 0o666,
        ..Opening::WRITE
    };
    let mut file = place.open(how).map_err(Error::journal)?;
    let mut start = Vec::new();
    (&mut file)
        .take(HEADER as u64)
        .read_to_end(&mut start)
        .map_err(Error::journal)?;
    let len = file.seek(SeekFrom::End(0)).map_err(Error::journal)?;
    let header = match Header::decode(&start, len) {
        format::Start::Journal(header) => header,
        format::Start::Fresh => {
            let key = Key::random();
            // The start of a header that a crash cut short. If the next
            // crash left it with the length of the new one and zeros up to
            // there, it would look like a damaged header.
            if start.iter().any(|&b| b != 0) {
                disk.write_now(&file, key, &vec![0; start.len()], 0)
                    .map_err(Error::journal)?;
                disk.sync_now(&file, key, place).map_err(Error::journal)?;
            }
            Header {
                key,
                whole: HEADER as u64,
            }
        }
        format::Start::Damaged => {
            return Err(refused(
                path,
                "its header fails its check, so none of its records can be checked",
            ))
        }
        format::Start::Foreign => {
            return Err(Error::journal(format!(
                "{} is not a giong-durable journal (it does not start with {})",
                path.display(),
                String::from_utf8_lossy(MAGIC)
            )))
        }
    };
    let len = len.max(HEADER as u64);
    let key = header.key;
    let mut reader = Reader::new(&file, len, key, chunk);
    let found = reader.contents(header.whole).map_err(|e| match e {
        Refused::Io(e) => Error::journal(e),
        Refused::Damaged { at, end } => refused(
            path,
            &format!(
                "the record at byte {at} fails its check, and what follows it shows that its \
                 batch, which starts at byte {end}, was acknowledged"
            ),
        ),
        // Written by something else: stop rather than guess.
        Refused::Unreadable(at) => refused(
            path,
            &format!("the record at byte {at} passes its check but cannot be read"),
        ),
    })?;
    settle(disk, &file, header, &found, &mut reader, chunk).map_err(Error::journal)?;
    disk.sync_now(&file, key, place).map_err(Error::journal)?;
    Ok(Opened {
        file: LogFile {
            file: File::from_std(file),
            key,
        },
        len,
        found,
    })
}

/// Writes what `open` must have on the disk before anything is built on it;
/// the caller syncs the file after.
fn settle(
    disk: &Disk,
    file: &std::fs::File,
    header: Header,
    found: &Contents,
    reader: &mut Reader<'_>,
    chunk: usize,
) -> io::Result<()> {
    // What was read may not be on the disk: the last process may have ended
    // before its sync, or after one that failed, and then the kernel counts
    // pages as written that are not. Only the last batch can be in that
    // state, and the header of a file that was never written anew. Writing
    // their bytes again makes the sync cover them.
    if found.end > header.whole {
        let mut at = found.last_batch;
        while at < found.end {
            let left = usize::try_from(found.end - at).unwrap_or(usize::MAX);
            let bytes = reader.at(at, left.min(chunk))?;
            let bytes = bytes[..bytes.len().min(left)].to_vec();
            if bytes.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            disk.write_now(file, header.key, &bytes, at)?;
            at += bytes.len() as u64;
        }
    }
    if found.shortened || header.whole == HEADER as u64 {
        let whole = header.whole.min(found.end);
        let bytes = Header { whole, ..header }.encode();
        disk.write_now(file, header.key, &bytes, 0)?;
    }
    // The start of a batch that a crash tore: zeroed, so that later batches
    // follow the valid records and nothing else is past the end.
    let zeros = vec![0; chunk];
    let mut at = found.end;
    while at < found.torn_to {
        let n = (found.torn_to - at).min(chunk as u64);
        disk.write_now(file, header.key, &zeros[..n as usize], at)?;
        at += n;
    }
    Ok(())
}

/// Creates `tmp`, which will take the place of `old`: nobody may read it who
/// may not read that one. Not async.
fn successor(old: &std::fs::File, tmp: &EntryAt) -> io::Result<std::fs::File> {
    let file = of_nobody_else(tmp)?;
    #[cfg(unix)]
    like(&old.metadata()?, &file)?;
    #[cfg(not(unix))]
    let _ = old;
    Ok(file)
}

/// Creates `tmp` anew, for its owner alone.
pub(super) fn of_nobody_else(tmp: &EntryAt) -> io::Result<std::fs::File> {
    match tmp.remove() {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    tmp.open(Opening {
        read: true,
        create: Create::New,
        mode: 0o600,
        ..Opening::WRITE
    })
}

/// Gives `file` the owner, group and mode in `old`.
#[cfg(unix)]
pub(super) fn like(old: &std::fs::Metadata, file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};
    let new = file.metadata()?;
    let mut mode = old.mode() & 0o7777;
    if old.gid() != new.gid() && fchown(file, None, Some(old.gid())).is_err() {
        // What the group could do is not for another group.
        mode &= !0o070;
    }
    if old.uid() != new.uid() {
        // For root alone. Without it this process owns the file, which it
        // may write to all the same.
        let _ = fchown(file, Some(old.uid()), None);
    }
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// The bytes of a message's record.
pub(super) fn size_of(m: &Message) -> u64 {
    let key = m.key.as_deref().map_or(0, str::len);
    message_size(m.topic.len(), key, m.data.len())
}

/// The key in the header of the file `path` names.
async fn key_of(path: &Path) -> Option<Key> {
    let file = File::open(path).await.ok()?;
    let (res, bytes) = file.read_at(Vec::with_capacity(HEADER), 0).await;
    res.ok()?;
    match Header::decode(&bytes, u64::MAX) {
        format::Start::Journal(h) => Some(h.key),
        _ => None,
    }
}

/// The error for a file whose acknowledged records cannot all be read.
fn refused(path: &Path, why: &str) -> Error {
    Error::new(
        Code::DurableJournal,
        format!(
            "the journal {} is damaged: {why}; the file was left as it is",
            path.display()
        ),
        "restore the journal file from a backup or a replica; opening it would have to drop \
         acknowledged records, which the journal never does on its own. To keep what comes \
         before the damage, copy the file, cut the copy to exactly as many bytes as the byte \
         where the damaged batch starts, and open the copy, knowing what followed is lost.",
    )
}

/// Takes an exclusive lock on `<place>.lock`, held as long as what is
/// returned: a second process (or a second journal in this one) opening the
/// same journal fails instead of interleaving its writes.
fn lock(place: &EntryAt) -> Result<Lock, Error> {
    let name = place.beside(&lock_of(place.path()));
    let locked = Lock::take(&name).map_err(Error::journal)?;
    locked.ok_or_else(|| {
        Error::journal(format!(
            "{} is open in another journal: one process and one journal per file",
            place.path().display()
        ))
    })
}
