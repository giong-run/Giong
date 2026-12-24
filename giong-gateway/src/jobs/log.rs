//! A run's folder: `jobs.jsonl`, one JSON object a line, each line a change
//! ([`Event`]), and `lock`, held while a [`Jobs`](super::Jobs) has the
//! folder open.
//!
//! The log is the run: what is in memory ([`State`]) is made from its lines
//! by [`State::apply`], whether a line was just written or is read again
//! when the folder is opened. Bodies and answers stay in the file; memory
//! has where they are.

use std::collections::HashMap;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use giong_json::Value;
use giong_tls::sibling::Sha256;

use super::{Api, Job, Lane, Tokens};
use crate::error::{Error, ErrorKind};

const LOG_FILE: &str = "jobs.jsonl";
const LOCK_FILE: &str = "lock";
/// The log's first line: what the file is, and the version of its lines.
const HEADER: &str = "{\"giong_jobs\":1}\n";
/// How long a lock found taken is tried again: a process this one is just
/// starting holds a copy of the lock's descriptor until its program runs,
/// so a folder closed a moment ago can seem open.
const LOCK_SETTLES: Duration = Duration::from_millis(200);

/// Where a line is in the log, without its newline.
#[derive(Debug, Clone, Copy)]
pub(super) struct Span {
    at: u64,
    pub(super) len: usize,
}

/// What a job says of the lanes it may take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Terms {
    /// When it was first added with a time to finish within, in seconds
    /// since 1970; 0 when it has none.
    at: u64,
    within_s: u64,
    pub(super) may_store: bool,
}

impl Terms {
    /// When the job must be done, in seconds since 1970; `None` for at once.
    pub(super) fn deadline(&self) -> Option<u64> {
        (self.within_s > 0).then(|| self.at.saturating_add(self.within_s))
    }
}

/// The time in seconds since 1970.
pub(super) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One line of the log.
#[derive(Debug)]
enum Event {
    Added {
        id: String,
        model: String,
        api: Api,
        max_attempts: u32,
        terms: Terms,
        content: [u8; 32],
    },
    /// A job added again with another number of attempts.
    MaxAttempts {
        id: String,
        max_attempts: u32,
    },
    /// A job added again with other terms.
    Terms {
        id: String,
        terms: Terms,
    },
    /// An engine answered; whether the answer is accepted comes next.
    Answered {
        id: String,
        attempt: u32,
        lane: Lane,
        /// `None` when the answer had no usage.
        tokens: Option<Tokens>,
    },
    Accepted {
        id: String,
    },
    Rejected {
        id: String,
        why: String,
    },
    /// An engine failed the request.
    Failed {
        id: String,
        attempt: u32,
        why: String,
    },
    /// An engine will never take the request.
    Refused {
        id: String,
        attempt: u32,
        why: String,
    },
    /// A batch of these jobs is about to be sent to the provider at `url`,
    /// each under the tag and its place in the list.
    Submitting {
        tag: String,
        model: String,
        url: String,
        at: u64,
        jobs: Vec<String>,
    },
    /// The provider has the batch, under this ID of its own.
    Submitted {
        tag: String,
        batch: String,
    },
    /// Nothing more comes from the batch: its jobs without an answer are
    /// to be sent again.
    Ended {
        tag: String,
    },
    /// The provider keeps nothing of the batch.
    Deleted {
        tag: String,
    },
}

/// Where a job stands.
#[derive(Debug, Clone, Copy)]
enum Stage {
    /// To be sent, unless its attempts are used up.
    Waiting,
    /// In this batch, by its place in [`State::batches`].
    Batched(usize),
    /// Its answer is at this line, and not judged.
    Answered(Span, Lane),
    Accepted,
    Refused,
}

#[derive(Debug)]
struct Entry {
    id: Arc<str>,
    model: Arc<str>,
    api: Api,
    content: [u8; 32],
    max_attempts: u32,
    terms: Terms,
    attempts: u32,
    added: Span,
    stage: Stage,
    /// Why the last attempt came to nothing.
    why: Option<Box<str>>,
}

#[derive(Debug)]
struct Batch {
    tag: Arc<str>,
    model: Arc<str>,
    url: Arc<str>,
    at: u64,
    jobs: Arc<[usize]>,
    /// The provider's ID for it, once that is known.
    id: Option<Arc<str>>,
    ended: bool,
    deleted: bool,
    /// How many jobs it was made with.
    size: usize,
}

/// The answers under one name of a model: how many came realtime, and the
/// tokens of the last two, each with its place among all realtime answers;
/// how many in batches, and the tokens of all.
#[derive(Debug)]
struct Seen {
    model: Arc<str>,
    answers: u32,
    last: [(u64, Tokens); 2],
    batched: u32,
    batch: Tokens,
}

/// The run as its log has it.
#[derive(Debug, Default)]
pub(super) struct State {
    jobs: Vec<Entry>,
    by_id: HashMap<Arc<str>, usize>,
    /// Tokens by the name of their model and the lane.
    spent: Vec<(Arc<str>, Lane, Tokens)>,
    /// Answers without a usage.
    unmetered: u64,
    seen: Vec<Seen>,
    /// How many realtime answers all of them had.
    realtime: u64,
    batches: Vec<Batch>,
}

/// What a request for a job needs.
pub(super) struct Order {
    pub(super) id: Arc<str>,
    pub(super) model: Arc<str>,
    pub(super) api: Api,
    pub(super) attempt: u32,
    pub(super) added: Span,
}

/// An answer that no one judged yet.
pub(super) struct Unjudged {
    pub(super) id: Arc<str>,
    pub(super) attempt: u32,
    pub(super) lane: Lane,
    pub(super) at: Span,
}

/// A batch the run is not done with.
#[derive(Debug, Clone)]
pub(super) struct OpenBatch {
    /// Its place in the state.
    pub(super) index: usize,
    pub(super) tag: Arc<str>,
    pub(super) model: Arc<str>,
    pub(super) url: Arc<str>,
    /// When it was about to be sent, in seconds since 1970.
    pub(super) at: u64,
    pub(super) jobs: Arc<[usize]>,
    pub(super) id: Option<Arc<str>>,
    /// Whether only its deletion is left.
    pub(super) ended: bool,
}

impl State {
    fn entry(&mut self, id: &str) -> Result<&mut Entry, String> {
        match self.by_id.get(id) {
            Some(&i) => Ok(&mut self.jobs[i]),
            None => Err(format!("job \"{id}\" was never added")),
        }
    }

    fn batch(&mut self, tag: &str) -> Result<&mut Batch, String> {
        // The last ones are those spoken of.
        let found = self.batches.iter_mut().rev().find(|b| *b.tag == *tag);
        found.ok_or_else(|| format!("batch \"{tag}\" was never submitted"))
    }

    fn apply(&mut self, event: Event, at: Span) -> Result<(), String> {
        match event {
            Event::Added {
                id,
                model,
                api,
                max_attempts,
                terms,
                content,
            } => {
                let id: Arc<str> = id.into();
                if self.by_id.insert(id.clone(), self.jobs.len()).is_some() {
                    return Err(format!("job \"{id}\" is added twice"));
                }
                self.jobs.push(Entry {
                    id,
                    model: self.shared_name(model),
                    api,
                    content,
                    max_attempts,
                    terms,
                    attempts: 0,
                    added: at,
                    stage: Stage::Waiting,
                    why: None,
                });
            }
            Event::MaxAttempts { id, max_attempts } => {
                self.entry(&id)?.max_attempts = max_attempts;
            }
            Event::Terms { id, terms } => self.entry(&id)?.terms = terms,
            Event::Answered {
                id,
                attempt,
                lane,
                tokens,
            } => {
                let e = self.entry(&id)?;
                e.attempts = attempt;
                e.stage = Stage::Answered(at, lane);
                let model = e.model.clone();
                match tokens {
                    Some(t) => {
                        self.see(&model, lane, t);
                        self.spend(model, lane, t);
                    }
                    None => self.unmetered += 1,
                }
            }
            Event::Accepted { id } => {
                let e = self.entry(&id)?;
                e.stage = Stage::Accepted;
                e.why = None;
            }
            Event::Rejected { id, why } => {
                let e = self.entry(&id)?;
                e.stage = Stage::Waiting;
                e.why = Some(why.into());
            }
            Event::Failed { id, attempt, why } => {
                let e = self.entry(&id)?;
                e.attempts = attempt;
                e.stage = Stage::Waiting;
                e.why = Some(why.into());
            }
            Event::Refused { id, attempt, why } => {
                let e = self.entry(&id)?;
                e.attempts = attempt;
                e.stage = Stage::Refused;
                e.why = Some(why.into());
            }
            Event::Submitting {
                tag,
                model,
                url,
                at,
                jobs,
            } => {
                let index = self.batches.len();
                let mut places = Vec::with_capacity(jobs.len());
                for id in &jobs {
                    self.entry(id)?.stage = Stage::Batched(index);
                    places.push(self.by_id[id.as_str()]);
                }
                self.batches.push(Batch {
                    size: places.len(),
                    tag: tag.into(),
                    model: model.into(),
                    url: url.into(),
                    at,
                    jobs: places.into(),
                    id: None,
                    ended: false,
                    deleted: false,
                });
            }
            Event::Submitted { tag, batch } => self.batch(&tag)?.id = Some(batch.into()),
            Event::Ended { tag } => {
                let b = self.batch(&tag)?;
                b.ended = true;
                // One that never was has nothing to delete.
                b.deleted = b.id.is_none();
                let jobs = std::mem::take(&mut b.jobs);
                let index = self.batches.iter().rposition(|b| *b.tag == *tag);
                for &i in jobs.iter() {
                    let stage = &mut self.jobs[i].stage;
                    if matches!(*stage, Stage::Batched(b) if Some(b) == index) {
                        *stage = Stage::Waiting;
                    }
                }
            }
            Event::Deleted { tag } => self.batch(&tag)?.deleted = true,
        }
        Ok(())
    }

    fn see(&mut self, model: &Arc<str>, lane: Lane, t: Tokens) {
        let i = match self.seen.iter().position(|s| s.model == *model) {
            Some(i) => i,
            None => {
                self.seen.push(Seen {
                    model: model.clone(),
                    answers: 0,
                    last: Default::default(),
                    batched: 0,
                    batch: Tokens::default(),
                });
                self.seen.len() - 1
            }
        };
        let s = &mut self.seen[i];
        match lane {
            Lane::Realtime => {
                self.realtime += 1;
                s.answers = s.answers.saturating_add(1);
                s.last = [s.last[1], (self.realtime, t)];
            }
            Lane::Batch => {
                s.batched = s.batched.saturating_add(1);
                s.batch.add(t);
            }
        }
    }

    /// How many realtime answers the model `named` gave, and the tokens of
    /// the last two of them together.
    pub(super) fn realtime_answers(&self, named: impl Fn(&str) -> bool) -> (u32, Tokens) {
        let (mut n, mut last) = (0u32, [(0, Tokens::default()); 2]);
        for s in self.seen.iter().filter(|s| named(&s.model)) {
            n = n.saturating_add(s.answers);
            let mut all = [last[0], last[1], s.last[0], s.last[1]];
            all.sort_by_key(|&(at, _)| at);
            last = [all[2], all[3]];
        }
        let mut t = last[0].1;
        t.add(last[1].1);
        (n, t)
    }

    /// Whether the provider is done with a batch of `size` jobs or more of
    /// the model `model`.
    pub(super) fn had_batch(&self, model: &str, size: usize) -> bool {
        let had = |b: &Batch| b.ended && b.id.is_some() && b.size >= size && *b.model == *model;
        self.batches.iter().any(had)
    }

    /// Whether the last batch of the model `model` never came to be.
    pub(super) fn last_batch_was_lost(&self, model: &str) -> bool {
        let last = self.batches.iter().rfind(|b| *b.model == *model);
        last.is_some_and(|b| b.ended && b.id.is_none())
    }

    /// How many answers of the model `named` came in batches, and their
    /// tokens.
    pub(super) fn batch_answers(&self, named: impl Fn(&str) -> bool) -> (u32, Tokens) {
        let (mut n, mut t) = (0u32, Tokens::default());
        for s in self.seen.iter().filter(|s| named(&s.model)) {
            n = n.saturating_add(s.batched);
            t.add(s.batch);
        }
        (n, t)
    }

    /// The batches the run is not done with.
    pub(super) fn open_batches(&self) -> Vec<OpenBatch> {
        let one = |(index, b): (usize, &Batch)| OpenBatch {
            index,
            tag: b.tag.clone(),
            model: b.model.clone(),
            url: b.url.clone(),
            at: b.at,
            jobs: b.jobs.clone(),
            id: b.id.clone(),
            ended: b.ended,
        };
        let all = self.batches.iter().enumerate();
        all.filter(|(_, b)| !b.deleted).map(one).collect()
    }

    /// Whether the provider's batch `id` is one this run knows of.
    pub(super) fn knows_batch(&self, id: &str) -> bool {
        self.batches.iter().any(|b| b.id.as_deref() == Some(id))
    }

    /// Whether job `i` still waits for its answer from batch `index`.
    pub(super) fn is_in_batch(&self, i: usize, index: usize) -> bool {
        matches!(self.jobs[i].stage, Stage::Batched(b) if b == index)
    }

    pub(super) fn terms(&self, i: usize) -> Terms {
        self.jobs[i].terms
    }

    /// `name`, shared with the jobs before that have it.
    fn shared_name(&self, name: String) -> Arc<str> {
        match self.jobs.last() {
            Some(last) if *last.model == *name => last.model.clone(),
            _ => name.into(),
        }
    }

    fn spend(&mut self, model: Arc<str>, lane: Lane, tokens: Tokens) {
        match self
            .spent
            .iter_mut()
            .find(|(m, l, _)| *m == model && *l == lane)
        {
            Some((_, _, t)) => t.add(tokens),
            None => self.spent.push((model, lane, tokens)),
        }
    }

    /// The jobs to send, with their models' names: neither accepted nor
    /// refused, not waiting to be judged, and with attempts left.
    pub(super) fn to_send(&self) -> impl Iterator<Item = (usize, &str)> {
        self.jobs.iter().enumerate().filter_map(|(i, e)| {
            (matches!(e.stage, Stage::Waiting) && e.attempts < e.max_attempts)
                .then_some((i, &*e.model))
        })
    }

    /// Whether job `i` is one of [`to_send`](Self::to_send).
    pub(super) fn is_to_send(&self, i: usize) -> bool {
        let e = &self.jobs[i];
        matches!(e.stage, Stage::Waiting) && e.attempts < e.max_attempts
    }

    pub(super) fn unjudged(&self) -> Vec<Unjudged> {
        let one = |e: &Entry| match e.stage {
            Stage::Answered(at, lane) => Some(Unjudged {
                id: e.id.clone(),
                attempt: e.attempts,
                lane,
                at,
            }),
            _ => None,
        };
        self.jobs.iter().filter_map(one).collect()
    }

    pub(super) fn order(&self, i: usize) -> Order {
        let e = &self.jobs[i];
        Order {
            id: e.id.clone(),
            model: e.model.clone(),
            api: e.api,
            attempt: e.attempts + 1,
            added: e.added,
        }
    }

    /// Jobs accepted, jobs still to be sent or judged, and the others with
    /// the reason each has.
    pub(super) fn tally(&self) -> (usize, usize, Vec<(String, String)>) {
        let (mut accepted, mut waiting, mut gave_up) = (0, 0, Vec::new());
        for (i, e) in self.jobs.iter().enumerate() {
            match e.stage {
                Stage::Accepted => accepted += 1,
                Stage::Answered(..) | Stage::Batched(_) => waiting += 1,
                _ if self.is_to_send(i) => waiting += 1,
                _ => gave_up.push((
                    e.id.to_string(),
                    e.why.as_deref().unwrap_or_default().to_owned(),
                )),
            }
        }
        (accepted, waiting, gave_up)
    }

    pub(super) fn spent(&self) -> &[(Arc<str>, Lane, Tokens)] {
        &self.spent
    }

    pub(super) fn unmetered(&self) -> u64 {
        self.unmetered
    }
}

/// The open log.
pub(super) struct Log {
    /// Holds the folder until the log is dropped.
    _lock: File,
    path: PathBuf,
    file: File,
    /// Where the next line goes; `None` after a write or a sync failed,
    /// when what the file holds is not known. Held while a line is written
    /// and applied, so the state has the lines' order.
    end: Mutex<Option<u64>>,
    /// Everything before this is on the disk.
    synced: Mutex<u64>,
    state: Mutex<State>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Log {
    /// Opens the run in `dir`, or begins one there.
    pub(super) fn open(dir: &Path) -> Result<Log, Error> {
        let path = dir.join(LOG_FILE);
        let fail = |what: &str, at: &Path, e: io::Error| {
            unavailable(format!("cannot {what} {}: {e}", at.display()))
        };
        private_dir()
            .create(dir)
            .map_err(|e| fail("make the run folder", dir, e))?;
        let lock_path = dir.join(LOCK_FILE);
        let lock = private_file()
            .open(&lock_path)
            .map_err(|e| fail("open", &lock_path, e))?;
        let since = Instant::now();
        while !try_lock(&lock).map_err(|e| fail("lock", &lock_path, e))? {
            if since.elapsed() > LOCK_SETTLES {
                return Err(unavailable(format!(
                    "{} is open already, in this process or another",
                    dir.display()
                )));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let file = private_file()
            .open(&path)
            .map_err(|e| fail("open", &path, e))?;
        let (state, end) = replay(&file, &path)?;
        let begin = || {
            // What a crash left of a line goes; a new log gets its header.
            file.set_len(end)?;
            let mut end = end;
            if end == 0 {
                write_all_at(&file, HEADER.as_bytes(), 0)?;
                end = HEADER.len() as u64;
            }
            file.sync_all()?;
            sync_dir(dir)?;
            Ok(end)
        };
        let end = begin().map_err(|e| fail("write", &path, e))?;
        Ok(Log {
            _lock: lock,
            path,
            file,
            end: Mutex::new(Some(end)),
            synced: Mutex::new(end),
            state: Mutex::new(state),
        })
    }

    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// While this is held, no line is written.
    #[cfg(test)]
    pub(super) fn hold(&self) -> MutexGuard<'_, Option<u64>> {
        lock(&self.end)
    }

    /// Writes `line` (with its newline) at `end` and applies `event`.
    fn append(&self, end: &mut Option<u64>, line: &str, event: Event) -> Result<Span, Error> {
        let at = end.ok_or_else(|| {
            unavailable(format!(
                "an earlier write to {} failed; open the run again",
                self.path.display()
            ))
        })?;
        if let Err(e) = write_all_at(&self.file, line.as_bytes(), at) {
            *end = None;
            return Err(self.unwritable(e));
        }
        *end = Some(at + line.len() as u64);
        let span = Span {
            at,
            len: line.len() - 1,
        };
        self.state()
            .apply(event, span)
            .map_err(|why| unavailable(format!("{}: {why}", self.path.display())))?;
        Ok(span)
    }

    fn unwritable(&self, e: io::Error) -> Error {
        unavailable(format!("cannot write {}: {e}", self.path.display()))
    }

    /// Has every line written so far on the disk. Lines written together
    /// share one sync.
    pub(super) fn sync(&self) -> Result<(), Error> {
        let written = *lock(&self.end);
        let mut synced = lock(&self.synced);
        // Read again: others may have written while this one waited.
        let upto = match (written, *lock(&self.end)) {
            (Some(written), _) if *synced >= written => return Ok(()),
            (_, Some(upto)) => upto,
            _ => return Err(self.unwritable(io::Error::other("an earlier write failed"))),
        };
        if let Err(e) = self.file.sync_data() {
            *lock(&self.end) = None;
            return Err(self.unwritable(e));
        }
        *synced = upto;
        Ok(())
    }

    /// Writes a line, not synced: whoever has written the lines of a step
    /// calls [`sync`](Self::sync) before the next.
    fn record(&self, line: &str, event: Event) -> Result<(), Error> {
        let mut end = lock(&self.end);
        self.append(&mut end, line, event)?;
        Ok(())
    }

    /// Adds `job`, whose body has its model's name in it. Not synced: a
    /// run syncs before it sends anything.
    pub(super) fn add(&self, job: &Job) -> Result<(), Error> {
        let content = content(job);
        let mut end = lock(&self.end);
        let known = {
            let state = self.state();
            state.by_id.get(job.id.as_str()).map(|&i| {
                let e = &state.jobs[i];
                (e.content == content, e.max_attempts, e.terms)
            })
        };
        let mut terms = Terms {
            at: 0,
            within_s: job.finish_within.as_secs(),
            may_store: job.may_store,
        };
        if terms.within_s > 0 {
            // The time runs from the first time it was given.
            terms.at = match known {
                Some((_, _, t)) if t.at > 0 => t.at,
                _ => unix_now(),
            };
        }
        let id = || job.id.clone();
        let mut line = String::new();
        let Some((same, max_attempts, old)) = known else {
            line.reserve(job.body.len() + job.body.len() / 8 + 192);
            begin(&mut line, "added", &job.id);
            text(&mut line, "model", &job.model);
            text(&mut line, "api", job.api.name());
            field(&mut line, "max_attempts", job.max_attempts);
            if terms != Terms::default() {
                write_terms(&mut line, &terms);
            }
            text(&mut line, "body", &job.body);
            line.push_str("}\n");
            let event = Event::Added {
                id: id(),
                model: job.model.clone(),
                api: job.api,
                max_attempts: job.max_attempts,
                terms,
                content,
            };
            return self.append(&mut end, &line, event).map(drop);
        };
        if !same {
            return Err(Error::new(
                ErrorKind::JobChanged,
                format!(
                    "job \"{}\" is in {} with another model, API or body",
                    job.id,
                    self.path.display()
                ),
            ));
        }
        if max_attempts != job.max_attempts {
            begin(&mut line, "max_attempts", &job.id);
            field(&mut line, "max_attempts", job.max_attempts);
            line.push_str("}\n");
            let event = Event::MaxAttempts {
                id: id(),
                max_attempts: job.max_attempts,
            };
            self.append(&mut end, &line, event)?;
            line.clear();
        }
        if (old.within_s, old.may_store) != (terms.within_s, terms.may_store) {
            begin(&mut line, "terms", &job.id);
            write_terms(&mut line, &terms);
            line.push_str("}\n");
            self.append(&mut end, &line, Event::Terms { id: id(), terms })?;
        }
        Ok(())
    }

    pub(super) fn answered(
        &self,
        id: &str,
        attempt: u32,
        lane: Lane,
        tokens: Option<Tokens>,
        body: &str,
    ) -> Result<(), Error> {
        let mut line = String::with_capacity(body.len() + body.len() / 8 + 256);
        begin(&mut line, "answered", id);
        field(&mut line, "attempt", attempt);
        text(&mut line, "lane", lane.name());
        if let Some(t) = tokens {
            line.push_str(&format!(
                ",\"tokens\":{{\"input\":{},\"cache_write\":{},\"cache_read\":{},\"output\":{}}}",
                t.input, t.cache_write, t.cache_read, t.output
            ));
        }
        text(&mut line, "body", body);
        line.push_str("}\n");
        self.record(
            &line,
            Event::Answered {
                id: id.to_owned(),
                attempt,
                lane,
                tokens,
            },
        )
    }

    /// What `accept` said of a job's answer.
    pub(super) fn judged(&self, id: &str, said: Result<(), String>) -> Result<(), Error> {
        let mut line = String::new();
        let id = id.to_owned();
        let event = match said {
            Ok(()) => {
                begin(&mut line, "accepted", &id);
                Event::Accepted { id }
            }
            Err(why) => {
                begin(&mut line, "rejected", &id);
                text(&mut line, "why", &why);
                Event::Rejected { id, why }
            }
        };
        line.push_str("}\n");
        self.record(&line, event)
    }

    /// An attempt without an answer; `forever` when no other can do better.
    pub(super) fn failed(
        &self,
        id: &str,
        attempt: u32,
        why: String,
        forever: bool,
    ) -> Result<(), Error> {
        let mut line = String::new();
        begin(&mut line, if forever { "refused" } else { "failed" }, id);
        field(&mut line, "attempt", attempt);
        text(&mut line, "why", &why);
        line.push_str("}\n");
        let id = id.to_owned();
        self.record(
            &line,
            if forever {
                Event::Refused { id, attempt, why }
            } else {
                Event::Failed { id, attempt, why }
            },
        )
    }

    /// Jobs `jobs` are about to go to the provider at `url` as one batch;
    /// its place in the state.
    pub(super) fn submitting(
        &self,
        tag: &str,
        model: &str,
        url: &str,
        jobs: &[usize],
    ) -> Result<usize, Error> {
        let ids: Vec<String> = {
            let state = self.state();
            jobs.iter().map(|&i| state.jobs[i].id.to_string()).collect()
        };
        let at = unix_now();
        let mut line = String::from("{\"event\":\"submitting\"");
        text(&mut line, "tag", tag);
        text(&mut line, "model", model);
        text(&mut line, "url", url);
        field(&mut line, "at", at);
        line.push_str(",\"jobs\":[");
        for (n, id) in ids.iter().enumerate() {
            if n > 0 {
                line.push(',');
            }
            giong_json::write_str(&mut line, id);
        }
        line.push_str("]}\n");
        let mut end = lock(&self.end);
        let index = self.state().batches.len();
        let event = Event::Submitting {
            tag: tag.to_owned(),
            model: model.to_owned(),
            url: url.to_owned(),
            at,
            jobs: ids,
        };
        self.append(&mut end, &line, event)?;
        Ok(index)
    }

    /// The provider has the batch `tag`, as `batch`.
    pub(super) fn submitted(&self, tag: &str, batch: &str) -> Result<(), Error> {
        let mut line = String::from("{\"event\":\"submitted\"");
        text(&mut line, "tag", tag);
        text(&mut line, "batch", batch);
        line.push_str("}\n");
        let (tag, batch) = (tag.to_owned(), batch.to_owned());
        self.record(&line, Event::Submitted { tag, batch })
    }

    /// Nothing more comes from the batch `tag`.
    pub(super) fn ended(&self, tag: &str) -> Result<(), Error> {
        let mut line = String::from("{\"event\":\"ended\"");
        text(&mut line, "tag", tag);
        line.push_str("}\n");
        self.record(&line, Event::Ended { tag: tag.into() })
    }

    /// The provider keeps nothing of the batch `tag`.
    pub(super) fn deleted(&self, tag: &str) -> Result<(), Error> {
        let mut line = String::from("{\"event\":\"deleted\"");
        text(&mut line, "tag", tag);
        line.push_str("}\n");
        self.record(&line, Event::Deleted { tag: tag.into() })
    }

    /// The `body` of the line at `at`: a job's request, or an answer.
    pub(super) fn body(&self, at: Span) -> Result<String, Error> {
        let bad =
            |why: String| unavailable(format!("cannot read {} again: {why}", self.path.display()));
        let mut line = vec![0; at.len];
        read_exact_at(&self.file, &mut line, at.at).map_err(|e| bad(e.to_string()))?;
        let line = giong_json::parse_bytes(&line).map_err(|e| bad(e.to_string()))?;
        match line.get("body").and_then(Value::as_str) {
            Some(body) => Ok(body.to_owned()),
            None => Err(bad(format!("the line at byte {} has no body", at.at))),
        }
    }
}

fn unavailable(detail: String) -> Error {
    Error::new(ErrorKind::JobLogUnavailable, detail)
}

/// What tells a job's content from another's: its model, API and body.
fn content(job: &Job) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in [job.model.as_str(), job.api.name(), job.body.as_str()] {
        h.update(&(part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    h.finish()
}

fn begin(line: &mut String, event: &str, id: &str) {
    line.push_str("{\"event\":\"");
    line.push_str(event);
    line.push('"');
    text(line, "id", id);
}

fn text(line: &mut String, name: &str, value: &str) {
    line.push_str(",\"");
    line.push_str(name);
    line.push_str("\":");
    giong_json::write_str(line, value);
}

fn field(line: &mut String, name: &str, value: impl std::fmt::Display) {
    line.push_str(&format!(",\"{name}\":{value}"));
}

fn write_terms(line: &mut String, t: &Terms) {
    if t.within_s > 0 {
        field(line, "at", t.at);
        field(line, "finish_within_s", t.within_s);
    }
    if t.may_store {
        line.push_str(",\"provider_may_store\":true");
    }
}

/// Reads the log from its start: the run it holds, and where its last
/// whole line ends (0 for a log not begun).
fn replay(file: &File, path: &Path) -> Result<(State, u64), Error> {
    let bad = |why: String| unavailable(format!("{}: {why}", path.display()));
    let mut lines = BufReader::with_capacity(64 << 10, file);
    let mut state = State::default();
    let mut at = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = lines
            .read_until(b'\n', &mut line)
            .map_err(|e| bad(format!("cannot be read: {e}")))?;
        let whole = line.last() == Some(&b'\n');
        if at == 0 {
            // Another program's file is not touched.
            if whole && line != HEADER.as_bytes() || !HEADER.as_bytes().starts_with(&line) {
                return Err(bad(
                    "is not a log this version of giong-gateway reads".into()
                ));
            }
        } else if whole {
            line.pop();
            let span = Span {
                at,
                len: line.len(),
            };
            parse(&line)
                .and_then(|event| state.apply(event, span))
                .map_err(|why| bad(format!("the line at byte {at}: {why}")))?;
        }
        // The rest, if any, is a line a crash cut short.
        if !whole {
            return Ok((state, at));
        }
        at += n as u64;
    }
}

fn parse(line: &[u8]) -> Result<Event, String> {
    let v = giong_json::parse_bytes(line).map_err(|e| e.to_string())?;
    let string = |name: &str| {
        v.get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("no \"{name}\""))
    };
    let number = |name: &str| {
        v.get(name)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| format!("no \"{name}\""))
    };
    let long = |name: &str| v.get(name).and_then(Value::as_u64);
    let terms = || Terms {
        at: long("at").unwrap_or(0),
        within_s: long("finish_within_s").unwrap_or(0),
        may_store: v.get("provider_may_store").and_then(Value::as_bool) == Some(true),
    };
    let event = string("event")?;
    // A batch's lines are about its tag, the others about a job.
    let tag = || string("tag").map(str::to_owned);
    match event {
        "submitting" => {
            let jobs = v.get("jobs").and_then(Value::as_array);
            let ids = jobs.and_then(|jobs| {
                let ids = jobs.iter().map(|id| id.as_str().map(str::to_owned));
                ids.collect::<Option<Vec<_>>>()
            });
            return Ok(Event::Submitting {
                tag: tag()?,
                model: string("model")?.to_owned(),
                url: string("url")?.to_owned(),
                at: long("at").ok_or("no \"at\"")?,
                jobs: ids.ok_or("no \"jobs\"")?,
            });
        }
        "submitted" => {
            return Ok(Event::Submitted {
                tag: tag()?,
                batch: string("batch")?.to_owned(),
            })
        }
        "ended" => return Ok(Event::Ended { tag: tag()? }),
        "deleted" => return Ok(Event::Deleted { tag: tag()? }),
        _ => {}
    }
    let id = string("id")?.to_owned();
    Ok(match event {
        "added" => {
            let job = Job {
                id,
                model: string("model")?.to_owned(),
                api: Api::from_name(string("api")?).ok_or("an unknown \"api\"")?,
                body: string("body")?.to_owned(),
                max_attempts: number("max_attempts")?,
                finish_within: Duration::ZERO,
                may_store: false,
            };
            Event::Added {
                terms: terms(),
                content: content(&job),
                id: job.id,
                model: job.model,
                api: job.api,
                max_attempts: job.max_attempts,
            }
        }
        "max_attempts" => Event::MaxAttempts {
            id,
            max_attempts: number("max_attempts")?,
        },
        "terms" => Event::Terms { id, terms: terms() },
        "answered" => Event::Answered {
            id,
            attempt: number("attempt")?,
            lane: Lane::from_name(string("lane")?).ok_or("an unknown \"lane\"")?,
            tokens: match v.get("tokens") {
                None => None,
                Some(t) => {
                    let n = |name: &str| {
                        t.get(name)
                            .and_then(Value::as_u64)
                            .ok_or_else(|| format!("no \"tokens.{name}\""))
                    };
                    Some(Tokens {
                        input: n("input")?,
                        cache_write: n("cache_write")?,
                        cache_read: n("cache_read")?,
                        output: n("output")?,
                    })
                }
            },
        },
        "accepted" => Event::Accepted { id },
        "rejected" => Event::Rejected {
            id,
            why: string("why")?.to_owned(),
        },
        "failed" => Event::Failed {
            id,
            attempt: number("attempt")?,
            why: string("why")?.to_owned(),
        },
        "refused" => Event::Refused {
            id,
            attempt: number("attempt")?,
            why: string("why")?.to_owned(),
        },
        other => return Err(format!("an unknown event \"{other}\"")),
    })
}

/// Makes a folder only its user can look into.
fn private_dir() -> DirBuilder {
    let mut b = DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b
}

/// Opens a file to read and write, made when it is not there, for its user
/// only.
fn private_file() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

/// Takes the lock of `file` if no one else has it. The system lets go of it
/// when `file` closes, also when the process is killed.
// std has file locks from Rust 1.89, which the feature `jobs` needs; the
// crate without it builds on its `rust-version`.
#[allow(clippy::incompatible_msrv)]
fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Has the names of `dir`'s new files on the disk.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Windows has no such call for a folder.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, bytes: &[u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, at)
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, at)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut bytes: &[u8], mut at: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        match std::os::windows::fs::FileExt::seek_write(file, bytes, at)? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => {
                bytes = &bytes[n..];
                at += n as u64;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buf, at)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                at += n as u64;
            }
        }
    }
    Ok(())
}
