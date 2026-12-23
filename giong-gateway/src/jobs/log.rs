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
    len: usize,
}

/// One line of the log.
#[derive(Debug)]
enum Event {
    Added {
        id: String,
        model: String,
        api: Api,
        max_attempts: u32,
        content: [u8; 32],
    },
    /// A job added again with another number of attempts.
    MaxAttempts {
        id: String,
        max_attempts: u32,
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
}

/// Where a job stands.
#[derive(Debug, Clone, Copy)]
enum Stage {
    /// To be sent, unless its attempts are used up.
    Waiting,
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
    attempts: u32,
    added: Span,
    stage: Stage,
    /// Why the last attempt came to nothing.
    why: Option<Box<str>>,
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
}

/// What a request for a job needs.
pub(super) struct Order {
    pub(super) id: Arc<str>,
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

impl State {
    fn entry(&mut self, id: &str) -> Result<&mut Entry, String> {
        match self.by_id.get(id) {
            Some(&i) => Ok(&mut self.jobs[i]),
            None => Err(format!("job \"{id}\" was never added")),
        }
    }

    fn apply(&mut self, event: Event, at: Span) -> Result<(), String> {
        match event {
            Event::Added {
                id,
                model,
                api,
                max_attempts,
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
                    attempts: 0,
                    added: at,
                    stage: Stage::Waiting,
                    why: None,
                });
            }
            Event::MaxAttempts { id, max_attempts } => {
                self.entry(&id)?.max_attempts = max_attempts;
            }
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
                    Some(t) => self.spend(model, lane, t),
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
                e.why = Some(why.into());
            }
            Event::Refused { id, attempt, why } => {
                let e = self.entry(&id)?;
                e.attempts = attempt;
                e.stage = Stage::Refused;
                e.why = Some(why.into());
            }
        }
        Ok(())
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
                Stage::Answered(..) => waiting += 1,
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

    fn record(&self, line: &str, event: Event) -> Result<(), Error> {
        {
            let mut end = lock(&self.end);
            self.append(&mut end, line, event)?;
        }
        self.sync()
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
                (e.content == content, e.max_attempts)
            })
        };
        let mut line = String::new();
        let event = match known {
            Some((false, _)) => {
                return Err(Error::new(
                    ErrorKind::JobChanged,
                    format!(
                        "job \"{}\" is in {} with another model, API or body",
                        job.id,
                        self.path.display()
                    ),
                ))
            }
            Some((true, n)) if n == job.max_attempts => return Ok(()),
            Some((true, _)) => {
                begin(&mut line, "max_attempts", &job.id);
                field(&mut line, "max_attempts", job.max_attempts);
                Event::MaxAttempts {
                    id: job.id.clone(),
                    max_attempts: job.max_attempts,
                }
            }
            None => {
                line.reserve(job.body.len() + job.body.len() / 8 + 128);
                begin(&mut line, "added", &job.id);
                text(&mut line, "model", &job.model);
                text(&mut line, "api", job.api.name());
                field(&mut line, "max_attempts", job.max_attempts);
                text(&mut line, "body", &job.body);
                Event::Added {
                    id: job.id.clone(),
                    model: job.model.clone(),
                    api: job.api,
                    max_attempts: job.max_attempts,
                    content,
                }
            }
        };
        line.push_str("}\n");
        self.append(&mut end, &line, event)?;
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

fn field(line: &mut String, name: &str, value: u32) {
    line.push_str(&format!(",\"{name}\":{value}"));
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
    let id = string("id")?.to_owned();
    Ok(match string("event")? {
        "added" => {
            let job = Job {
                id,
                model: string("model")?.to_owned(),
                api: Api::from_name(string("api")?).ok_or("an unknown \"api\"")?,
                body: string("body")?.to_owned(),
                max_attempts: number("max_attempts")?,
            };
            Event::Added {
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
