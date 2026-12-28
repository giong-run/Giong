//! The file journal: giong's own, one append-only log file per worker,
//! written through giong's file I/O, with no database. On io_uring a commit
//! needs no blocking thread.
//!
//! # Format
//!
//! Numbers are little-endian. The file starts with a header of 40 bytes:
//!
//! ```text
//! magic: 8 bytes  GIONGJL2
//! key: 16 bytes   random, made with the file
//! whole: u64      where the log ended when the file got its name
//! check: u64      SipHash-1-3 of the 32 bytes before it, under the key
//! ```
//!
//! Records follow, each framed as
//!
//! ```text
//! len: u32        bytes of kind + body, 1 to 2^30
//! kind: u8        1 entry, 2 message, 3 consumed, 4 delete, 5 meta, 6 commit,
//!                 7 start
//! body
//! check: u64      SipHash-1-3 of len + kind + body, under the file's key
//! ```
//!
//! with these bodies:
//!
//! ```text
//! start     run: 16 bytes, key's length: u32, key (`<workflow>/<id>`), input
//! entry     run: 16 bytes, seq: u32, kind: u8 (1 step, 2 finish),
//!           name's length: u32, at: u64 (ms since 1970), name, data
//! message   number: u64, run: 16 bytes, consumed: u8, topic's length: u32,
//!           topic, key's length: u32 (2^32 - 1: no key), key, data
//! consumed  number of the message: u64
//! delete    run: 16 bytes
//! meta      number of the next message: u64
//! commit    where the batch it ends starts: u64
//! ```
//!
//! A run is a UUID (version 7) drawn when a workflow starts, so that records
//! of an id that was forgotten and started again are not taken for each
//! other.
//!
//! # Batches, and what a crash leaves
//!
//! The appends of one worker turn are one batch: their records and a commit
//! record, written at the end of the log and made durable with one
//! `fdatasync` before any of them is acknowledged. The next batch is written
//! only after that, so a crash can only leave the last batch torn. On open
//! the log is read batch by batch up to the first record that is cut short
//! or fails its check; a batch counts only once its commit record is read.
//!
//! - If nothing shows that the batch there was acknowledged, it is the last
//!   one, torn by a crash: it is zeroed, and what remains is every batch
//!   that was acknowledged.
//! - If the commit record of a later batch follows, or the damage lies
//!   before the header's `whole`, the batch was acknowledged (a flipped bit
//!   on the disk, say). The journal then refuses to open with `GIONG-E0700`
//!   and leaves the file as it is: cutting there would lose acknowledged
//!   records.
//!
//! A damaged last batch cannot be told from a torn one, so damage there is
//! cut like a tear.
//!
//! The check has a key, and the key is in the file alone, because a step's
//! value may come from anyone: no value can hold bytes that pass for a
//! record of the file, and none can be made whose check stays right when a
//! crash loses part of it. What a file that was deleted left on the disk
//! does not pass either. Values are checked again when they are read back.
//!
//! A crash while the file is created leaves it shorter than its header, or
//! as long and full of zeros. Such a file never held a record and opens as a
//! new one; any other file that does not start with a header is refused.
//!
//! # When the disk is full, or fails
//!
//! The file is grown with zeros a few MiB ahead of the log, so that each
//! `fdatasync` flushes the batch's blocks and no file size or extent change.
//! It grows before a batch is written: one that does not fit fails, with
//! nothing written to the log, and the journal goes on with what fits, and
//! with everything once there is space again. (A filesystem that writes
//! changed blocks to a new place, such as btrfs or ZFS, can run out later
//! than that; it is then a failed write.)
//!
//! After a failed write or a failed `fdatasync` nothing more is written to
//! the file as it is open. Trying the sync again would not do: the kernel
//! reports the pages it could not write once and may then count them as
//! written, so the second sync can succeed without them. The next append
//! opens the file again instead, as a process that starts after a crash
//! does: that writes the last batch once more and syncs it, so that whatever
//! is found there is on the disk before anything is built on it. Until that
//! works, appends fail, and the engine's workflows wait.
//!
//! # Memory, and writing the log anew
//!
//! The journal keeps an index of its live records in memory, and the values
//! stay in the file until they are asked for.
//!
//! The steps of a workflow that finished, messages that were received and
//! workflows that were forgotten are dead. Once their bytes outweigh the
//! live ones and pass 32 MiB, the live records are copied into `<path>.new`,
//! which then replaces the log atomically. Appends wait for that, and it
//! takes a second index while it runs; other tasks of the worker go on,
//! since all long work is done in pieces of 256 KiB. If it fails, the log
//! stays as it is, appends go on, it is tried again when the log has grown
//! by another 32 MiB, and the next [`forget`](crate::Durable::forget) reports
//! it.
//!
//! The file that replaces the log has its owner, group and mode, where the
//! process may set them. A symbolic link to the journal stays one. Do not
//! give the file a second name with a hard link: that name would keep the
//! old log.
//!
//! One process at a time: opening takes an exclusive lock on `<path>.lock`,
//! and a second open fails.

mod disk;
mod format;
mod hash;
mod index;
mod log;
mod read;
#[cfg(test)]
mod tests;
mod write;

use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use disk::LogFile;
use format::{message_head, start_head, ENTRY_HEAD};
use index::Step;
use log::{Delete, Limits, Log, Op};
use read::{read_record, Pace};

use crate::engine::now_ms;
use crate::group::GroupCommit;
use crate::store::{split, Key, Kind, Lease, Loaded, Message, Record, Start, Store, Tally, Wait};
use crate::Error;

/// A journal in one append-only file. Open one per worker, each on its own
/// file: no other process or worker goes on with its workflows.
///
/// The [module's documentation](self) says how it is written and what
/// happens when a disk is full or fails.
pub struct FileJournal {
    gc: Rc<GroupCommit<Log>>,
    /// The workflows that were unfinished when the file was opened and were
    /// not claimed yet, the oldest last.
    unclaimed: RefCell<Vec<u128>>,
}

impl fmt::Debug for FileJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (len, live) = self.size();
        f.debug_struct("FileJournal")
            .field("path", &self.gc.backend().path)
            .field("len", &len)
            .field("live", &live)
            .finish_non_exhaustive()
    }
}

impl FileJournal {
    /// Opens (or creates) the journal at `path`, reading its index and
    /// cutting a torn last batch off the end.
    ///
    /// Not async: it reads the whole log, in pieces, and holds the worker
    /// until it is done, so call it before the worker has other tasks.
    ///
    /// Under a capability grant (giong's `unstable-grants`), whoever uses the
    /// journal later: it writes for all of them under the grants it was
    /// opened under, which need a rule to write in the file's directory.
    /// Without one this fails with [`Code::GrantDenied`](crate::Code).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path.as_ref(), Limits::default())
    }

    fn open_with(path: &Path, limits: Limits) -> Result<Self, Error> {
        let log = Log::open(path, limits)?;
        let (_, unclaimed) = log.look(|index| {
            let all = index.workflows.iter().rev();
            all.filter(|(_, w)| w.finished_at().is_none())
                .map(|(run, _)| *run)
                .collect()
        });
        Ok(FileJournal {
            gc: GroupCommit::new(log),
            unclaimed: RefCell::new(unclaimed),
        })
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
        self.gc.backend().size()
    }

    fn pace(&self) -> Pace {
        Pace::new(self.gc.backend().limits.chunk)
    }

    /// Workflow `run` as the log has it now, if it is unfinished.
    async fn unfinished(&self, run: u128, pace: &mut Pace) -> Result<Option<Loaded>, Error> {
        // The places and the file they are in, taken together: a rewrite may
        // replace both while the values are read, and the old file keeps its
        // records for as long as it is open.
        let (file, found) = self.gc.backend().look(|index| {
            let w = index.workflows.get(&run)?;
            let unfinished = w.finished_at().is_none();
            unfinished.then(|| (w.key.clone(), w.steps().to_vec()))
        });
        let Some((key, steps)) = found else {
            return Ok(None);
        };
        let mut steps = steps.into_iter();
        let Some(start) = steps.next() else {
            return Ok(None);
        };
        let input = read_input(&file, &key, start, pace).await?.into();
        let mut records = Vec::with_capacity(steps.len());
        for step in steps {
            records.push(read_entry(&file, run, step, pace).await?);
        }
        Ok(Some(Loaded {
            start: Start { key, run, input },
            records,
        }))
    }
}

/// Reads the input of `key` from its start at `step`.
async fn read_input(
    file: &LogFile,
    key: &str,
    step: Step,
    pace: &mut Pace,
) -> Result<Vec<u8>, Error> {
    let head = start_head(key.len());
    let (_, input) = read_record(file, step.off, head, step.len() as usize, pace).await?;
    Ok(input)
}

/// Reads the entry `step` of `run`.
async fn read_entry(
    file: &LogFile,
    run: u128,
    step: Step,
    pace: &mut Pace,
) -> Result<Record, Error> {
    let len = step.len() as usize;
    let (head, mut data) = read_record(file, step.off, ENTRY_HEAD, len, pace).await?;
    let name = format::entry_name(&head, &data, run, step.seq);
    let name: Rc<str> = name.ok_or_else(|| read::damaged(step.off))?.into();
    data.drain(..name.len());
    Ok(Record {
        seq: step.seq,
        kind: step.kind(),
        name,
        data,
        takes: None,
    })
}

impl Store for FileJournal {
    const SHARED: bool = false;

    async fn register(&self, _: Duration) -> Result<(), Error> {
        Ok(())
    }

    async fn renew(&self, _: Duration) -> Result<Lease, Error> {
        Ok(Lease::Held)
    }

    async fn release(&self) -> Result<(), Error> {
        self.gc.close().await;
        Ok(())
    }

    async fn claim(&self, names: &[String], max: usize) -> Result<Vec<Loaded>, Error> {
        let mut pace = self.pace();
        let mut claimed = Vec::new();
        while claimed.len() < max {
            let Some(run) = self.unclaimed.borrow_mut().pop() else {
                break;
            };
            let (_, mine) = self.gc.backend().look(|index| {
                let w = index.workflows.get(&run);
                w.is_some_and(|w| names.iter().any(|n| n == split(&w.key).0))
            });
            if !mine {
                pace.spend(0).await;
                continue;
            }
            match self.unfinished(run, &mut pace).await {
                Ok(loaded) => claimed.extend(loaded),
                Err(e) => {
                    // Claimed again after all others: one record that
                    // cannot be read holds up no other workflow.
                    self.unclaimed.borrow_mut().insert(0, run);
                    if claimed.is_empty() {
                        return Err(e);
                    }
                    break;
                }
            }
        }
        Ok(claimed)
    }

    async fn load(&self, key: &Key) -> Result<Option<Loaded>, Error> {
        let (_, run) = self
            .gc
            .backend()
            .look(|index| index.find(key).map(|(run, _)| run));
        match run {
            Some(run) => self.unfinished(run, &mut self.pace()).await,
            None => Ok(None),
        }
    }

    async fn start(&self, start: Start) -> Result<(), Error> {
        self.gc.append(Op::Start(start)).await
    }

    fn append(&self, start: &Start, record: Record) -> impl Future<Output = Result<(), Error>> {
        let op = Op::Entry(start.key.clone(), start.run, record);
        self.gc.append(op)
    }

    async fn start_and_finish(&self, start: Start, finish: Record) -> Result<(), Error> {
        // Appended together, they are in one batch, which is whole or cut.
        let entry = Op::Entry(start.key.clone(), start.run, finish);
        let started = self.gc.append(Op::Start(start));
        let finished = self.gc.append(entry);
        started.await?;
        finished.await
    }

    async fn input(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        let (file, start) = self
            .gc
            .backend()
            .look(|index| index.find(key)?.1.step(0).copied());
        match start {
            Some(step) => read_input(&file, key, step, &mut self.pace())
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    async fn outcome(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        let (file, finish) = self.gc.backend().look(|index| {
            let (run, w) = index.find(key)?;
            let last = w.steps().last().filter(|s| s.kind() == Kind::Finish);
            last.map(|step| (run, *step))
        });
        match finish {
            Some((run, step)) => {
                let mut pace = self.pace();
                let entry = Box::pin(read_entry(&file, run, step, &mut pace)).await?;
                Ok(Some(entry.data))
            }
            None => Ok(None),
        }
    }

    async fn send(&self, message: Message) -> Result<bool, Error> {
        match self.gc.append(Op::Message(message)).await {
            Ok(()) => Ok(true),
            Err(e) if e.code() == crate::Code::DurableNotRunning => Ok(false),
            Err(e) => Err(e),
        }
    }

    // The reads here are boxed: a workflow that waits would keep the memory
    // for one as long as it waits, and there is one only when the wait ends.
    async fn receive(&self, key: &Key, topic: &str) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let (file, found) = self.gc.backend().look(|index| {
            let (run, _) = index.find(key)?;
            let mut waiting = index.waiting(run);
            waiting.find_map(|id| {
                let m = index.messages.get(&id)?;
                (&*m.topic == topic).then(|| {
                    let head = message_head(m.topic.len(), m.key.as_deref().map_or(0, str::len));
                    (id, m.off, head, m.len as usize)
                })
            })
        });
        match found {
            Some((id, off, head, len)) => {
                let mut pace = self.pace();
                let read = Box::pin(read_record(&file, off, head, len, &mut pace));
                let (_, data) = read.await?;
                Ok(Some((id, data)))
            }
            None => Ok(None),
        }
    }

    async fn news(&self, waits: &[Wait]) -> Result<Vec<Key>, Error> {
        let (_, over) = self.gc.backend().look(|index| {
            let on =
                |id: u64, topic: &str| index.messages.get(&id).is_some_and(|m| &*m.topic == topic);
            let over = |wait: &&Wait| {
                let Some((run, w)) = index.find(wait.key()) else {
                    return matches!(wait, Wait::Answer(_));
                };
                match wait {
                    Wait::End(_) | Wait::Answer(_) => w.finished_at().is_some(),
                    Wait::Message(_, topic) => index.waiting(run).any(|id| on(id, topic)),
                }
            };
            let over = waits.iter().filter(over);
            over.map(|wait| wait.key().clone()).collect()
        });
        Ok(over)
    }

    async fn forget(&self, older_than: Duration, max: usize) -> Result<u64, Error> {
        let age = u64::try_from(older_than.as_millis()).unwrap_or(u64::MAX);
        let Some(finished_by) = now_ms().checked_sub(age) else {
            return Ok(0);
        };
        let deleted = Rc::new(Cell::new(0));
        let delete = Delete {
            finished_by,
            max,
            deleted: deleted.clone(),
        };
        self.gc.append(Op::Delete(delete)).await?;
        match self.gc.backend().rewrite_failed.take() {
            Some(e) => Err(e),
            None => Ok(deleted.get()),
        }
    }

    async fn tally(&self, workflow: &str, name: &str) -> Result<Tally, Error> {
        let from: Key = format!("{workflow}/").into();
        let (_, runs) = self.gc.backend().look(|index| {
            let named = index.runs.range(from.clone()..);
            named
                .take_while(|(key, _)| key.starts_with(&*from))
                .map(|(_, run)| *run)
                .collect::<Vec<_>>()
        });
        let mut pace = self.pace();
        let mut tally = Tally::default();
        for run in runs {
            if let Some(w) = self.unfinished(run, &mut pace).await? {
                // All of them steps: it has not finished.
                let found = w.records.iter().find(|r| *r.name == *name);
                tally.count(found.map(|r| r.data.as_slice()));
            }
            pace.spend(0).await;
        }
        Ok(tally)
    }
}
