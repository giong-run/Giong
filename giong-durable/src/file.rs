//! The file journal: giong's own, one append-only log file per worker,
//! written through giong's file I/O (io_uring on Linux), with no database
//! and no blocking threads.
//!
//! # Format
//!
//! The file starts with the 8 bytes `GIONGJL1`. Records follow, each framed
//! as
//!
//! ```text
//! len: u32 LE   bytes of kind + body
//! crc: u32 LE   CRC-32C of kind + body
//! kind: u8      1 entry, 2 message, 3 consumed, 4 delete, 5 meta, 6 commit
//! body
//! ```
//!
//! The appends of one worker turn are encoded into one buffer that ends
//! with a commit record (the offset where the batch starts), written at the
//! end of the file in one write and made durable with one `fdatasync`
//! before any of them is acknowledged; the next batch is written only after
//! that. A crash can therefore only leave the last batch torn. On open the
//! log is read batch by batch up to the first record that is cut short or
//! fails its CRC; a batch counts only once its commit record is read.
//!
//! - If no whole batch follows the damage, the damage is the last batch,
//!   torn by a crash before it was acknowledged: it is zeroed, and what
//!   remains is every batch that was acknowledged.
//! - If a commit record of a later batch follows it, the damage is in a
//!   batch that was acknowledged (a flipped bit on the disk, say). The
//!   journal then refuses to open with `GIONG-E0700` and leaves the file as
//!   it is: cutting there would lose acknowledged records.
//!
//! A damaged last batch cannot be told from a torn one, so damage there is
//! cut like a tear. The file is grown with zeros a few MiB ahead of the
//! log, so that each `fdatasync` flushes the batch's blocks and no file
//! size or extent change.
//!
//! The journal keeps an index of its live records in memory (about 40
//! bytes per entry and per message, plus each message's topic and key); the
//! values themselves stay in the file and are read when asked for.
//! [`compact`](crate::Journal::compact) and [`forget`](crate::Journal::forget)
//! append delete records, and once the dead bytes outweigh the live ones
//! (and pass 1 MiB) the log is rewritten with only its live records into
//! `<path>.new`, which then replaces the log atomically.
//!
//! One process at a time: opening takes an exclusive lock on `<path>.lock`
//! (on Unix), and a second open fails.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use giong::fs::File;

use crate::group::{Backend, GroupCommit, GroupStats};
use crate::{Entry, Error, Journal, Kind, Message, WorkflowId};

const MAGIC: &[u8; 8] = b"GIONGJL1";
/// `len` and `crc`.
const FRAME: usize = 8;
/// How far ahead of the log the file is grown with zeros.
const GROW: u64 = 4 << 20;
/// The largest record read back; a longer length is a torn or damaged
/// frame.
const MAX_RECORD: usize = 1 << 30;
/// The log is rewritten once its dead bytes pass both its live bytes and
/// this.
const REWRITE_AFTER: u64 = 1 << 20;

const ENTRY: u8 = 1;
const MESSAGE: u8 = 2;
const CONSUMED: u8 = 3;
const DELETE: u8 = 4;
const META: u8 = 5;
/// Ends a batch; its body is the offset where the batch starts.
const COMMIT: u8 = 6;
/// The bytes of a commit record.
const COMMIT_SIZE: usize = FRAME + 1 + 8;

/// A journal in one append-only file. Open one per worker, each on its own
/// file.
pub struct FileJournal {
    gc: Rc<GroupCommit<Log>>,
}

/// What a batch carries: a record, or a request to rewrite the log.
pub(crate) enum Op {
    Entry(Entry),
    Message(Message),
    Consumed(u64),
    /// Delete the records of these workflows: their steps only, or all.
    Delete(Vec<WorkflowId>, bool),
    Rewrite,
}

/// A step to read back: its seq, kind, name and where its value lies.
type StepAt = (u32, Kind, u32, Loc);

/// Where a value lies in the file.
#[derive(Clone, Copy, Debug)]
struct Loc {
    off: u64,
    len: u32,
}

struct Step {
    kind: Kind,
    name: u32,
    data: Loc,
    /// The whole record's size, for the live byte count.
    size: u32,
}

#[derive(Default)]
struct Workflow {
    steps: BTreeMap<u32, Step>,
    /// When its `Finish` entry was written, in milliseconds since the epoch.
    finished_at: Option<u64>,
    /// When it has messages: their ids.
    messages: Vec<u64>,
}

struct Msg {
    workflow: WorkflowId,
    topic: Box<str>,
    key: Option<Box<str>>,
    data: Loc,
    consumed: bool,
    size: u32,
}

#[derive(Default)]
struct Index {
    workflows: HashMap<WorkflowId, Workflow>,
    messages: BTreeMap<u64, Msg>,
    keys: HashSet<Box<str>>,
    next_message: u64,
    /// Bytes of the records the index points at, header included.
    live: u64,
}

struct Log {
    path: PathBuf,
    file: RefCell<Rc<File>>,
    /// Where the next record goes: the end of the valid log.
    end: Cell<u64>,
    index: RefCell<Index>,
    /// Set by a failed write or sync: the file's end is then unknown, so
    /// nothing more is written until the journal is opened again.
    broken: Cell<bool>,
    /// The file's length: the log is followed by zeros up to here.
    allocated: Cell<u64>,
    /// Bytes of a torn batch zeroed when the file was opened.
    cut: u64,
    #[cfg(unix)]
    _lock: std::fs::File,
}

impl FileJournal {
    /// Opens (or creates) the journal at `path`, reading its index and
    /// cutting a torn last batch off the end.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        #[cfg(unix)]
        let lock = lock(&path)?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(Error::journal)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(Error::journal)?;
        let fresh = bytes.is_empty();
        if fresh {
            use std::io::Write;
            file.write_all(MAGIC).map_err(Error::journal)?;
            file.sync_all().map_err(Error::journal)?;
            sync_dir(&path).map_err(Error::journal)?;
            bytes.extend_from_slice(MAGIC);
        }
        let (index, end) = read_log(&bytes, &path)?;
        // Past the log: the zeros it was grown with, and perhaps the start
        // of a batch a crash tore, which is zeroed so that later batches
        // follow the valid records.
        let tail = &bytes[end as usize..];
        let cut = tail
            .iter()
            .rposition(|&b| b != 0)
            .map_or(0, |i| i as u64 + 1);
        if cut > 0 {
            use std::io::{Seek, SeekFrom, Write};
            file.seek(SeekFrom::Start(end)).map_err(Error::journal)?;
            file.write_all(&vec![0; cut as usize])
                .map_err(Error::journal)?;
            file.sync_all().map_err(Error::journal)?;
        }
        let allocated = bytes.len() as u64;
        Ok(FileJournal {
            gc: GroupCommit::new(Log {
                path,
                file: RefCell::new(Rc::new(File::from_std(file))),
                end: Cell::new(end),
                index: RefCell::new(index),
                broken: Cell::new(false),
                allocated: Cell::new(allocated),
                cut,
                #[cfg(unix)]
                _lock: lock,
            }),
        })
    }

    /// How the group commit batched so far.
    pub fn stats(&self) -> GroupStats {
        self.gc.stats()
    }

    /// The bytes of a batch a crash left half written, found past the end
    /// of the log when the file was opened and zeroed. 0 after a clean
    /// shutdown.
    pub fn cut_on_open(&self) -> u64 {
        self.gc.backend().cut
    }

    /// The log's length (the file is longer: it is grown with zeros ahead
    /// of the log) and the bytes of it that live records take, header
    /// included.
    pub fn size(&self) -> (u64, u64) {
        let log = self.gc.backend();
        (log.end.get(), log.index.borrow().live)
    }

    /// Deletes `steps_only` or all records of the workflows finished more
    /// than `older_than` ago, and their messages; rewrites the log when
    /// most of it is dead.
    async fn delete(&self, older_than: Duration, steps_only: bool) -> Result<u64, Error> {
        let log = self.gc.backend();
        let (ids, count) = {
            let index = log.index.borrow();
            let before = now_ms().saturating_sub(older_than.as_millis() as u64);
            let mut ids: Vec<WorkflowId> = index
                .workflows
                .iter()
                .filter(|(_, w)| w.finished_at.is_some_and(|at| at < before))
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            let count: usize = ids
                .iter()
                .map(|id| {
                    let w = &index.workflows[id];
                    let steps = if steps_only {
                        w.steps.values().filter(|s| s.kind == Kind::Step).count()
                    } else {
                        w.steps.len()
                    };
                    steps + w.messages.len()
                })
                .sum();
            (ids, count)
        };
        if count > 0 {
            self.gc.append(Op::Delete(ids, steps_only)).await?;
        }
        let (size, live) = self.size();
        if size - live > live.max(REWRITE_AFTER) {
            self.gc.append(Op::Rewrite).await?;
        }
        Ok(count as u64)
    }

    async fn read(&self, at: Loc) -> Result<Vec<u8>, Error> {
        let file = self.gc.backend().file.borrow().clone();
        read_exact_at(&file, at).await.map_err(Error::journal)
    }
}

impl Journal for FileJournal {
    async fn append(&self, entry: Entry) -> Result<(), Error> {
        self.gc.append(Op::Entry(entry)).await
    }

    async fn unfinished(&self) -> Result<Vec<Vec<Entry>>, Error> {
        let wanted: Vec<(WorkflowId, Vec<StepAt>)> = {
            let index = self.gc.backend().index.borrow();
            let mut ids: Vec<&WorkflowId> = index
                .workflows
                .iter()
                .filter(|(_, w)| w.finished_at.is_none() && !w.steps.is_empty())
                .map(|(id, _)| id)
                .collect();
            ids.sort_unstable();
            ids.into_iter()
                .map(|id| {
                    let steps = index.workflows[id]
                        .steps
                        .iter()
                        .map(|(seq, s)| (*seq, s.kind, s.name, s.data))
                        .collect();
                    (*id, steps)
                })
                .collect()
        };
        let mut out = Vec::with_capacity(wanted.len());
        for (workflow, steps) in wanted {
            let mut entries = Vec::with_capacity(steps.len());
            for (seq, kind, name, at) in steps {
                let data = self.read(at).await?;
                entries.push(Entry {
                    workflow,
                    seq,
                    kind,
                    name,
                    data,
                });
            }
            out.push(entries);
        }
        Ok(out)
    }

    async fn output(&self, workflow: WorkflowId) -> Result<Option<Vec<u8>>, Error> {
        let at = {
            let index = self.gc.backend().index.borrow();
            index.workflows.get(&workflow).and_then(|w| {
                w.finished_at?;
                w.steps
                    .values()
                    .find(|s| s.kind == Kind::Finish)
                    .map(|s| s.data)
            })
        };
        match at {
            Some(at) => self.read(at).await.map(Some),
            None => Ok(None),
        }
    }

    async fn compact(&self, older_than: Duration) -> Result<u64, Error> {
        self.delete(older_than, true).await
    }

    async fn forget(&self, older_than: Duration) -> Result<u64, Error> {
        self.delete(older_than, false).await
    }

    async fn send(&self, message: Message) -> Result<(), Error> {
        self.gc.append(Op::Message(message)).await
    }

    async fn receive(
        &self,
        workflow: WorkflowId,
        topic: &str,
        skip: &[u64],
    ) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let found = {
            let index = self.gc.backend().index.borrow();
            index.workflows.get(&workflow).and_then(|w| {
                // A workflow's message ids are kept in the order they grew.
                w.messages.iter().find_map(|id| {
                    let m = &index.messages[id];
                    (!m.consumed && &*m.topic == topic && !skip.contains(id))
                        .then_some((*id, m.data))
                })
            })
        };
        match found {
            Some((id, at)) => Ok(Some((id, self.read(at).await?))),
            None => Ok(None),
        }
    }

    async fn consumed(&self, id: u64) -> Result<(), Error> {
        self.gc.append(Op::Consumed(id)).await
    }
}

impl Backend for Log {
    type Item = Op;

    fn refused(op: &Op) -> Error {
        match op {
            Op::Entry(e) => Error::duplicate(e),
            _ => Error::journal("a record was refused"),
        }
    }

    async fn commit(&self, batch: &[Op]) -> Result<Vec<bool>, Error> {
        if self.broken.get() {
            return Err(Error::journal(
                "an earlier write to the journal failed; open the journal again to go on",
            ));
        }
        let at = now_ms();
        let base = self.end.get();
        let mut buf = Vec::new();
        let mut written = Vec::with_capacity(batch.len());
        // What this batch adds, applied to the index once it is durable.
        let mut apply: Vec<Applied> = Vec::new();
        let mut rewrite = false;
        {
            let index = self.index.borrow();
            let mut places: HashSet<(WorkflowId, u32)> = HashSet::new();
            let mut keys: HashSet<&str> = HashSet::new();
            let mut next_message = index.next_message;
            for op in batch {
                match op {
                    Op::Entry(e) => {
                        let taken = index
                            .workflows
                            .get(&e.workflow)
                            .is_some_and(|w| w.steps.contains_key(&e.seq))
                            || !places.insert((e.workflow, e.seq));
                        if taken {
                            written.push(false);
                            continue;
                        }
                        let start = base + buf.len() as u64;
                        let data = encode_entry(&mut buf, e, at, start);
                        apply.push(Applied::Entry {
                            workflow: e.workflow,
                            seq: e.seq,
                            step: Step {
                                kind: e.kind,
                                name: e.name,
                                data,
                                size: (base + buf.len() as u64 - start) as u32,
                            },
                            at,
                        });
                    }
                    Op::Message(m) => {
                        if let Some(k) = &m.key {
                            if index.keys.contains(k.as_str()) || !keys.insert(k) {
                                // Already stored: not stored again.
                                written.push(true);
                                continue;
                            }
                        }
                        let id = next_message;
                        next_message += 1;
                        let start = base + buf.len() as u64;
                        let data = encode_message(&mut buf, id, m, false, start);
                        apply.push(Applied::Message(
                            id,
                            Msg {
                                workflow: m.workflow,
                                topic: m.topic.as_str().into(),
                                key: m.key.as_deref().map(Into::into),
                                data,
                                consumed: false,
                                size: (base + buf.len() as u64 - start) as u32,
                            },
                        ));
                    }
                    Op::Consumed(id) => {
                        if index.messages.get(id).is_some_and(|m| !m.consumed) {
                            encode(&mut buf, CONSUMED, |b| {
                                b.extend_from_slice(&id.to_le_bytes())
                            });
                            apply.push(Applied::Consumed(*id));
                        }
                    }
                    Op::Delete(ids, steps_only) => {
                        for id in ids {
                            encode(&mut buf, DELETE, |b| {
                                b.extend_from_slice(&id.to_le_bytes());
                                b.push(*steps_only as u8);
                            });
                            apply.push(Applied::Delete(*id, *steps_only));
                        }
                    }
                    Op::Rewrite => rewrite = true,
                }
                written.push(true);
            }
        }
        if !buf.is_empty() {
            encode_commit(&mut buf, base);
            let file = self.file.borrow().clone();
            let len = buf.len() as u64;
            let (mut res, _) = file.write_all_at(buf, base).await;
            // Grow the file with zeros ahead of the log, a few MiB at a
            // time: writes then land in blocks the file already has, and
            // `fdatasync` has the data to flush but no file size or extent
            // to journal.
            let end = base + len;
            if res.is_ok() && end > self.allocated.get() {
                let to = end.div_ceil(GROW) * GROW + GROW;
                let (r, _) = file.write_all_at(vec![0u8; (to - end) as usize], end).await;
                res = r;
                if res.is_ok() {
                    self.allocated.set(to);
                }
            }
            if let Err(e) = res.and(file.sync_data().await) {
                self.broken.set(true);
                return Err(Error::journal(e));
            }
            self.end.set(base + len);
            let mut index = self.index.borrow_mut();
            for a in apply {
                index.apply(a);
            }
        }
        if rewrite {
            self.rewrite().await?;
        }
        Ok(written)
    }
}

/// A record's effect on the index.
enum Applied {
    Entry {
        workflow: WorkflowId,
        seq: u32,
        step: Step,
        at: u64,
    },
    Message(u64, Msg),
    Consumed(u64),
    Delete(WorkflowId, bool),
}

impl Index {
    fn apply(&mut self, a: Applied) {
        match a {
            Applied::Entry {
                workflow,
                seq,
                step,
                at,
            } => {
                let w = self.workflows.entry(workflow).or_default();
                if w.steps.contains_key(&seq) {
                    return;
                }
                if step.kind == Kind::Finish {
                    w.finished_at = Some(at);
                }
                self.live += u64::from(step.size);
                w.steps.insert(seq, step);
            }
            Applied::Message(id, m) => {
                if m.key.as_ref().is_some_and(|k| self.keys.contains(k)) {
                    return;
                }
                if let Some(k) = &m.key {
                    self.keys.insert(k.clone());
                }
                self.next_message = self.next_message.max(id + 1);
                self.live += u64::from(m.size);
                self.workflows
                    .entry(m.workflow)
                    .or_default()
                    .messages
                    .push(id);
                self.messages.insert(id, m);
            }
            Applied::Consumed(id) => {
                if let Some(m) = self.messages.get_mut(&id) {
                    m.consumed = true;
                }
            }
            Applied::Delete(workflow, steps_only) => {
                let Some(w) = self.workflows.get_mut(&workflow) else {
                    return;
                };
                for id in std::mem::take(&mut w.messages) {
                    if let Some(m) = self.messages.remove(&id) {
                        self.live -= u64::from(m.size);
                        if let Some(k) = &m.key {
                            self.keys.remove(k);
                        }
                    }
                }
                let live = &mut self.live;
                w.steps.retain(|_, s| {
                    let keep = steps_only && s.kind != Kind::Step;
                    if !keep {
                        *live -= u64::from(s.size);
                    }
                    keep
                });
                if w.steps.is_empty() {
                    self.workflows.remove(&workflow);
                }
            }
        }
    }
}

impl Log {
    /// Writes the live records to `<path>.new`, makes it durable and renames
    /// it over the log, so a crash leaves either the old log or the new one.
    async fn rewrite(&self) -> Result<(), Error> {
        let old = self.file.borrow().clone();
        let end = self.end.get();
        let mut bytes = Vec::with_capacity(end as usize);
        let (res, b) = old.read_at(bytes, 0).await;
        bytes = b;
        let mut n = res.map_err(Error::journal)?;
        while (n as u64) < end {
            let mut more = Vec::with_capacity((end - n as u64) as usize);
            let (res, b) = old.read_at(more, n as u64).await;
            more = b;
            let got = res.map_err(Error::journal)?;
            if got == 0 {
                return Err(Error::journal("the journal file is shorter than its index"));
            }
            bytes.extend_from_slice(&more);
            n += got;
        }
        let (buf, index) = {
            let index = self.index.borrow();
            let mut buf = Vec::with_capacity(index.live as usize + 64);
            buf.extend_from_slice(MAGIC);
            let mut new = Index {
                next_message: index.next_message,
                ..Index::default()
            };
            encode(&mut buf, META, |b| {
                b.extend_from_slice(&index.next_message.to_le_bytes())
            });
            new.live = buf.len() as u64;
            let mut ids: Vec<&WorkflowId> = index.workflows.keys().collect();
            ids.sort_unstable();
            for id in ids {
                let w = &index.workflows[id];
                for (seq, s) in &w.steps {
                    let start = buf.len() as u64;
                    let data = slice(&bytes, s.data);
                    let e = Entry {
                        workflow: *id,
                        seq: *seq,
                        kind: s.kind,
                        name: s.name,
                        data: data.to_vec(),
                    };
                    // A finished workflow's entries keep its finish time.
                    let at = w.finished_at.unwrap_or(0);
                    let loc = encode_entry(&mut buf, &e, at, start);
                    new.apply(Applied::Entry {
                        workflow: *id,
                        seq: *seq,
                        step: Step {
                            kind: s.kind,
                            name: s.name,
                            data: loc,
                            size: (buf.len() as u64 - start) as u32,
                        },
                        at,
                    });
                }
            }
            for (id, m) in &index.messages {
                let start = buf.len() as u64;
                let message = Message {
                    workflow: m.workflow,
                    topic: m.topic.to_string(),
                    key: m.key.as_deref().map(str::to_owned),
                    data: slice(&bytes, m.data).to_vec(),
                };
                let loc = encode_message(&mut buf, *id, &message, m.consumed, start);
                new.apply(Applied::Message(
                    *id,
                    Msg {
                        workflow: m.workflow,
                        topic: m.topic.clone(),
                        key: m.key.clone(),
                        data: loc,
                        consumed: m.consumed,
                        size: (buf.len() as u64 - start) as u32,
                    },
                ));
            }
            // The rewrite is one batch, starting after the header.
            encode_commit(&mut buf, MAGIC.len() as u64);
            new.live += COMMIT_SIZE as u64;
            (buf, new)
        };
        // `<path>.new`, whole name kept: journals named `j.0` and `j.1`
        // must not share a temporary file.
        let mut tmp = self.path.as_os_str().to_owned();
        tmp.push(".new");
        let tmp = PathBuf::from(tmp);
        let len = buf.len() as u64;
        let fresh = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .await
            .map_err(Error::journal)?;
        let (res, _) = fresh.write_all_at(buf, 0).await;
        res.map_err(Error::journal)?;
        fresh.sync_all().await.map_err(Error::journal)?;
        if let Err(e) = giong::fs::rename(&tmp, &self.path).await {
            // The rename may or may not have happened: which file the path
            // names is unknown, so nothing more is written.
            self.broken.set(true);
            return Err(Error::journal(e));
        }
        // The path names the new file now: write there from here on, even
        // if making the rename durable fails below.
        *self.file.borrow_mut() = Rc::new(fresh);
        self.end.set(len);
        self.allocated.set(len);
        *self.index.borrow_mut() = index;
        if let Err(e) = sync_dir(&self.path) {
            self.broken.set(true);
            return Err(Error::journal(e));
        }
        Ok(())
    }
}

/// The bytes of `at` in a whole log read into memory.
fn slice(bytes: &[u8], at: Loc) -> &[u8] {
    &bytes[at.off as usize..at.off as usize + at.len as usize]
}

/// Appends one framed record whose kind and body `body` writes.
fn encode(buf: &mut Vec<u8>, kind: u8, body: impl FnOnce(&mut Vec<u8>)) {
    let head = buf.len();
    buf.extend_from_slice(&[0; FRAME]);
    buf.push(kind);
    body(buf);
    let len = (buf.len() - head - FRAME) as u32;
    let crc = crc32c(&buf[head + FRAME..]);
    buf[head..head + 4].copy_from_slice(&len.to_le_bytes());
    buf[head + 4..head + 8].copy_from_slice(&crc.to_le_bytes());
}

/// Appends the commit record of a batch that starts at file offset `start`.
fn encode_commit(buf: &mut Vec<u8>, start: u64) {
    encode(buf, COMMIT, |b| b.extend_from_slice(&start.to_le_bytes()));
}

/// The bytes before an entry's data: frame, kind, workflow, seq, kind,
/// name and time.
const ENTRY_HEAD: u64 = FRAME as u64 + 1 + 8 + 4 + 1 + 4 + 8;

/// Appends an entry record that starts at file offset `start`, and gives
/// where its data lies.
fn encode_entry(buf: &mut Vec<u8>, e: &Entry, at: u64, start: u64) -> Loc {
    encode(buf, ENTRY, |b| {
        b.extend_from_slice(&e.workflow.to_le_bytes());
        b.extend_from_slice(&e.seq.to_le_bytes());
        b.push(e.kind as u8);
        b.extend_from_slice(&e.name.to_le_bytes());
        b.extend_from_slice(&at.to_le_bytes());
        b.extend_from_slice(&e.data);
    });
    Loc {
        off: start + ENTRY_HEAD,
        len: e.data.len() as u32,
    }
}

/// A message without a key stores this as its key's length.
const NO_KEY: u32 = u32::MAX;

/// Appends a message record that starts at file offset `start`, and gives
/// where its data lies.
fn encode_message(buf: &mut Vec<u8>, id: u64, m: &Message, consumed: bool, start: u64) -> Loc {
    let key = m.key.as_deref();
    encode(buf, MESSAGE, |b| {
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&m.workflow.to_le_bytes());
        b.push(consumed as u8);
        b.extend_from_slice(&(m.topic.len() as u32).to_le_bytes());
        b.extend_from_slice(m.topic.as_bytes());
        b.extend_from_slice(&key.map_or(NO_KEY, |k| k.len() as u32).to_le_bytes());
        b.extend_from_slice(key.unwrap_or("").as_bytes());
        b.extend_from_slice(&m.data);
    });
    let head = FRAME + 1 + 8 + 8 + 1 + 4 + m.topic.len() + 4 + key.map_or(0, str::len);
    Loc {
        off: start + head as u64,
        len: m.data.len() as u32,
    }
}

/// Reads fields from a record's body.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
    }
    fn str(&mut self, len: u32) -> Option<&'a str> {
        std::str::from_utf8(self.take(len as usize)?).ok()
    }
}

/// The length of the record framed at `at`, if a whole record with a valid
/// CRC is there.
fn record_at(bytes: &[u8], at: usize) -> Option<usize> {
    let frame = bytes.get(at..at + FRAME)?;
    let len = u32::from_le_bytes(frame[..4].try_into().expect("4 bytes")) as usize;
    let crc = u32::from_le_bytes(frame[4..].try_into().expect("4 bytes"));
    if len == 0 || len > MAX_RECORD {
        return None;
    }
    let record = bytes.get(at + FRAME..at + FRAME + len)?;
    (crc32c(record) == crc).then_some(len)
}

/// The start offset a commit record at `at` names, if a valid commit
/// record is there.
fn commit_at(bytes: &[u8], at: usize) -> Option<u64> {
    let len = record_at(bytes, at)?;
    let record = &bytes[at + FRAME..at + FRAME + len];
    if len != COMMIT_SIZE - FRAME || record[0] != COMMIT {
        return None;
    }
    Some(u64::from_le_bytes(record[1..].try_into().expect("8 bytes")))
}

/// Reads the log: its index and the end of its last whole batch, before
/// the first record that is cut short or fails its CRC. Refuses a log
/// where a later batch follows that damage: the damage is then in a batch
/// that was acknowledged.
fn read_log(bytes: &[u8], path: &Path) -> Result<(Index, u64), Error> {
    if bytes.get(..MAGIC.len()) != Some(MAGIC) {
        return Err(Error::journal(
            "the file is not a giong-durable journal (it does not start with GIONGJL1)",
        ));
    }
    let mut index = Index {
        next_message: 1,
        live: MAGIC.len() as u64,
        ..Index::default()
    };
    let unreadable = |at: usize| {
        // A record that passes its CRC but cannot be read was written by
        // something else: stop rather than guess.
        Error::journal(format!(
            "the journal record at byte {at} has a valid checksum but cannot be read"
        ))
    };
    let mut at = MAGIC.len();
    // The end of the last whole batch, and the records read since.
    let mut end = at;
    let mut batch: Vec<(usize, usize)> = Vec::new();
    while let Some(len) = record_at(bytes, at) {
        let record = &bytes[at + FRAME..at + FRAME + len];
        if record[0] == COMMIT {
            if commit_at(bytes, at) != Some(end as u64) {
                return Err(unreadable(at));
            }
            for (start, len) in batch.drain(..) {
                let record = &bytes[start + FRAME..start + FRAME + len];
                decode(&mut index, record, start as u64, (FRAME + len) as u32)
                    .ok_or_else(|| unreadable(start))?;
            }
            at += FRAME + len;
            end = at;
        } else {
            batch.push((at, len));
            at += FRAME + len;
        }
    }
    // A commit record past the damage, of a batch that starts after the
    // batch at `end`: that batch was written after the damaged one was
    // durable and acknowledged. (The batch at `end` naming itself is the
    // one a crash may have torn, its commit written before its start.)
    // The scan stops at the zeros the file was grown with; a commit record
    // can end in zeros of its own (the high bytes of its offset).
    let last = bytes
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| (i + COMMIT_SIZE).min(bytes.len()));
    let later = (end + 1..(last + 1).saturating_sub(COMMIT_SIZE)).find(|&p| {
        bytes[p..p + 4] == ((COMMIT_SIZE - FRAME) as u32).to_le_bytes()
            && bytes[p + FRAME] == COMMIT
            && commit_at(bytes, p).is_some_and(|start| start > end as u64 && start < p as u64)
    });
    if let Some(p) = later {
        return Err(Error::new(
            giong::error::Code::DurableJournal,
            format!(
                "the journal {} is damaged at byte {end}: a record there fails its checksum, \
                 and the batch committed at byte {p} was written after it, so the damaged \
                 records were acknowledged; the file was left as it is",
                path.display()
            ),
            "restore the journal file from a backup or a replica; opening it would have to drop \
             acknowledged records, which the journal never does on its own. To keep what can \
             be read, copy the file and cut the copy at the damaged byte, knowing the records \
             after it are lost.",
        ));
    }
    Ok((index, end as u64))
}

/// Applies one record (kind and body) that starts at `start` to `index`.
fn decode(index: &mut Index, record: &[u8], start: u64, size: u32) -> Option<()> {
    let mut f = Fields(&record[1..]);
    match record[0] {
        ENTRY => {
            let workflow = f.u64()?;
            let seq = f.u32()?;
            let kind = Kind::from_i64(i64::from(f.u8()?))?;
            let name = f.u32()?;
            let at = f.u64()?;
            let len = f.0.len() as u32;
            index.apply(Applied::Entry {
                workflow,
                seq,
                step: Step {
                    kind,
                    name,
                    data: Loc {
                        off: start + ENTRY_HEAD,
                        len,
                    },
                    size,
                },
                at,
            });
        }
        MESSAGE => {
            let id = f.u64()?;
            let workflow = f.u64()?;
            let consumed = f.u8()? != 0;
            let topic_len = f.u32()?;
            let topic = f.str(topic_len)?.into();
            let key = match f.u32()? {
                NO_KEY => None,
                n => Some(f.str(n)?.into()),
            };
            let len = f.0.len() as u32;
            let off = start + (FRAME + record.len()) as u64 - u64::from(len);
            index.apply(Applied::Message(
                id,
                Msg {
                    workflow,
                    topic,
                    key,
                    data: Loc { off, len },
                    consumed,
                    size,
                },
            ));
        }
        CONSUMED => index.apply(Applied::Consumed(f.u64()?)),
        DELETE => {
            let workflow = f.u64()?;
            let steps_only = f.u8()? != 0;
            index.apply(Applied::Delete(workflow, steps_only));
        }
        META => {
            let next = f.u64()?;
            index.next_message = index.next_message.max(next);
            index.live += u64::from(size);
        }
        _ => return None,
    }
    Some(())
}

/// Reads the bytes of `at`.
async fn read_exact_at(file: &File, at: Loc) -> io::Result<Vec<u8>> {
    let len = at.len as usize;
    let mut out = Vec::with_capacity(len);
    let (res, b) = file.read_at(out, at.off).await;
    out = b;
    let mut got = res?;
    while got < len {
        let (res, more) = file
            .read_at(Vec::with_capacity(len - got), at.off + got as u64)
            .await;
        match res? {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the journal file ends inside a record",
                ))
            }
            n => {
                out.extend_from_slice(&more);
                got += n;
            }
        }
    }
    Ok(out)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Makes the directory entry of `path` durable (after creating or renaming
/// it).
fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Takes an exclusive lock on `<path>.lock`, held while the returned file
/// is open: a second process (or a second journal in this one) opening the
/// same journal fails instead of interleaving its writes.
#[cfg(unix)]
fn lock(path: &Path) -> Result<std::fs::File, Error> {
    use std::os::fd::AsRawFd;
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&name)
        .map_err(Error::journal)?;
    // SAFETY: `flock` on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = io::Error::last_os_error();
        return Err(if e.kind() == io::ErrorKind::WouldBlock {
            Error::journal(format!(
                "{} is open in another journal: one process and one journal per file",
                path.display()
            ))
        } else {
            Error::journal(e)
        });
    }
    Ok(file)
}

/// CRC-32C (Castagnoli), as the record checksum: by bytes, from a table.
fn crc32c(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0x82f6_3b78
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    !data.iter().fold(!0u32, |c, &b| {
        TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_matches_the_standard_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(b""), 0);
    }
}
