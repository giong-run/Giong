//! Power loss at any moment: real batches go through a real journal, whose
//! calls (writes, syncs, renames) are written down in their order. From that
//! list the test builds what a crash after any of them may leave: everything
//! synced, and of the writes since any set of sectors; a file whose length
//! did not make it to the disk; either of two files after a rename. The
//! journal must open every such image with every acknowledged record in it,
//! byte for byte, and of the batch in flight all or nothing.
//!
//! A failure names its seed. `GIONG_DURABLE_POWER_LOSS=<first>,<count>` runs
//! other ones than the default.

use std::collections::{BTreeMap, HashMap};

use super::super::disk::Event;
use super::*;

/// What a disk writes whole or not at all.
const SECTOR: usize = 512;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 8
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    /// True `percent` times of a hundred.
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        // Now and then zeros, which look like what was never written.
        let n = self.below(max + 1);
        let zeros = self.chance(20);
        (0..n)
            .map(|_| if zeros { 0 } else { self.next() as u8 })
            .collect()
    }
}

/// A run of a workflow, as the journal must hold it.
#[derive(Clone, Debug, PartialEq)]
struct Kept {
    key: Key,
    input: Vec<u8>,
    records: Vec<Record>,
}

impl Kept {
    fn is_finished(&self) -> bool {
        self.records.last().is_some_and(|r| r.kind == Kind::Finish)
    }
}

/// What the journal must hold, kept by the test from what it asked for.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Model {
    /// By run.
    workflows: BTreeMap<u128, Kept>,
    /// By number, with the run it is for and whether it was consumed.
    messages: BTreeMap<u64, (u128, Message, bool)>,
}

impl Model {
    fn start(&mut self, s: &Start) {
        let kept = Kept {
            key: s.key.clone(),
            input: s.input.to_vec(),
            records: Vec::new(),
        };
        assert!(self.workflows.insert(s.run, kept).is_none());
    }

    fn record(&mut self, run: u128, r: Record) {
        let finish = r.kind == Kind::Finish;
        if finish {
            // Nothing asks for the steps any more, and for a message only
            // whoever sends its key again.
            records_of(&mut self.workflows, run).clear();
            let gone = |to: u128, m: &Message| to == run && m.key.is_none();
            self.messages.retain(|_, (to, m, _)| !gone(*to, m));
        }
        records_of(&mut self.workflows, run).push(r);
    }

    fn consume(&mut self, id: u64) {
        let (_, m, consumed) = self.messages.get_mut(&id).unwrap();
        *consumed = true;
        if m.key.is_none() {
            self.messages.remove(&id);
        }
    }

    fn forget(&mut self) {
        self.workflows.retain(|_, w| !w.is_finished());
        let kept = &self.workflows;
        self.messages.retain(|_, (to, ..)| kept.contains_key(to));
    }
}

fn records_of(workflows: &mut BTreeMap<u128, Kept>, run: u128) -> &mut Vec<Record> {
    &mut workflows.get_mut(&run).unwrap().records
}

/// All that `j` holds, every value read from its file.
pub(super) async fn held(j: &FileJournal) -> Result<Model, Error> {
    let mut model = Model::default();
    let (file, (workflows, messages)) = j.gc.backend().look(|index| {
        let workflows: Vec<_> = index
            .workflows
            .iter()
            .map(|(run, w)| (*run, w.key.clone(), w.steps().to_vec()))
            .collect();
        let messages: Vec<_> = index
            .messages
            .iter()
            .map(|(id, m)| (*id, m.clone(), index.is_consumed(*id)))
            .collect();
        assert_eq!(index.runs.len(), index.workflows.len());
        (workflows, messages)
    });
    let mut pace = j.pace();
    for (run, key, steps) in workflows {
        let mut records = Vec::new();
        for step in &steps[1..] {
            records.push(read_entry(&file, run, *step, &mut pace).await?);
        }
        let input = read_input(&file, &key, steps[0], &mut pace).await?;
        let kept = Kept {
            key,
            input,
            records,
        };
        model.workflows.insert(run, kept);
    }
    for (id, m, consumed) in messages {
        let head = message_head(m.topic.len(), m.key.as_deref().map_or(0, str::len));
        let (_, data) = read_record(&file, m.off, head, m.len as usize, &mut pace).await?;
        let message = Message {
            to: model.workflows[&m.run].key.clone(),
            topic: m.topic.to_string(),
            key: m.key.as_deref().map(Into::into),
            data,
            from: None,
        };
        model.messages.insert(id, (m.run, message, consumed));
    }
    Ok(model)
}

fn trace(j: &FileJournal) -> Vec<Event> {
    j.gc.backend().disk.trace.borrow().clone()
}

fn mark(j: &FileJournal, group: usize) {
    let disk = &j.gc.backend().disk;
    disk.trace.borrow_mut().push(Event::Acked(group));
}

/// Runs `groups` groups of appends, each one batch, and now and then a
/// `forget` or a rewrite that nothing asked for; gives what was done to the
/// files, and what the journal held before the first group and after each.
async fn run(
    path: &Path,
    limits: Limits,
    rng: &mut Rng,
    groups: usize,
) -> (Vec<Event>, Vec<Model>) {
    let j = Rc::new(FileJournal::open_with(path, limits).unwrap());
    mark(&j, 0);
    let mut model = Model::default();
    let mut models = vec![model.clone()];
    let (mut next_workflow, mut next_message) = (1u64, 1u64);
    // Now and then a value longer than the file is grown at a time.
    let value = |rng: &mut Rng| {
        let max = [30, 600, 3000, 20_000][[0, 0, 0, 1, 1, 1, 2, 2, 2, 3][rng.below(10)]];
        rng.bytes(max)
    };
    for group in 1..=groups {
        if group % 5 == 0 {
            if rng.chance(60) {
                a_later_millisecond().await;
                j.forget(Duration::ZERO, usize::MAX).await.unwrap();
                model.forget();
            } else {
                j.gc.backend().rewrite().await.unwrap();
            }
        } else {
            let (mut ops, mut whole) = (Vec::new(), Vec::new());
            let mut touched = Vec::new();
            // A message is consumed in a later batch than it was stored in.
            let stored = next_message;
            for _ in 0..1 + rng.below(5) {
                let open: Vec<u128> = model
                    .workflows
                    .iter()
                    .filter(|(run, w)| !w.is_finished() && !touched.contains(*run))
                    .map(|(run, _)| *run)
                    .collect();
                let one = (!open.is_empty()).then(|| open[rng.below(open.len())]);
                let mut waiting = model.messages.range(..stored);
                let waiting = waiting.find(|(_, m)| !m.2 && Some(m.0) == one);
                let waiting = waiting.map(|(id, _)| *id);
                match (rng.below(10), one) {
                    (0..=4, Some(run)) => {
                        touched.push(run);
                        let w = &model.workflows[&run];
                        let seq = w.records.len() as u32 + 1;
                        let data = value(rng);
                        let r = if rng.chance(40) {
                            finish(seq, &data)
                        } else {
                            step(seq, &data)
                        };
                        let key = w.key.clone();
                        let mut asked = r.clone();
                        if let (Some(id), Kind::Step) = (waiting, r.kind) {
                            model.consume(id);
                            asked.takes = Some(id);
                        }
                        ops.push(Op::Entry(key, run, asked));
                        model.record(run, r);
                    }
                    (5..=7, Some(run)) => {
                        let m = Message {
                            to: model.workflows[&run].key.clone(),
                            topic: "topic".into(),
                            key: rng.chance(50).then(|| format!("key {next_message}")),
                            data: value(rng),
                            from: None,
                        };
                        model.messages.insert(next_message, (run, m.clone(), false));
                        next_message += 1;
                        ops.push(Op::Message(m));
                    }
                    _ => {
                        // The ids of workflows that were forgotten come
                        // back.
                        let s = start(next_workflow, &value(rng));
                        let s = Start {
                            key: format!("w/{}", next_workflow % 7).into(),
                            ..s
                        };
                        if model.workflows.values().any(|w| w.key == s.key) {
                            next_workflow += 1;
                            continue;
                        }
                        touched.push(s.run);
                        model.start(&s);
                        next_workflow += 1;
                        if rng.chance(50) {
                            // It took no step: its end goes with its start.
                            let r = finish(1, &value(rng));
                            model.record(s.run, r.clone());
                            let j = j.clone();
                            whole.push(giong::spawn(async move {
                                j.start_and_finish(s, r).await.unwrap();
                            }));
                        } else {
                            ops.push(Op::Start(s));
                        }
                    }
                }
            }
            let n = ops.len() + whole.len();
            let syncs = |j: &FileJournal| {
                let syncs = |e: &&Event| matches!(e, Event::Sync(_));
                trace(j).iter().filter(syncs).count()
            };
            let before = syncs(&j);
            for answer in batch(&j, ops).await {
                answer.unwrap();
            }
            for one in whole {
                one.await.unwrap();
            }
            assert!(n == 0 || syncs(&j) > before);
        }
        mark(&j, group);
        // What is dead is cleared away after the group is acknowledged.
        j.gc.idle().await;
        models.push(model.clone());
    }
    assert_eq!(held(&j).await.unwrap(), model, "the test's own model");
    (trace(&j), models)
}

/// A file as the disk has it, and the writes since its last sync.
#[derive(Clone, Default)]
struct OnDisk {
    durable: Vec<u8>,
    pending: Vec<(u64, Vec<u8>)>,
}

impl OnDisk {
    fn sync(&mut self) {
        for (off, bytes) in self.pending.drain(..) {
            put(&mut self.durable, off, &bytes);
        }
    }

    fn len_written(&self) -> usize {
        let ends = self.pending.iter().map(|(off, b)| *off as usize + b.len());
        ends.chain([self.durable.len()]).max().unwrap()
    }

    /// What a crash leaves of it. A sector holds what it held at the last
    /// sync, or after any of the writes to it since.
    fn crash(&self, rng: &mut Rng, stale: &[u8]) -> Vec<u8> {
        let full = self.len_written();
        let mut image = self.durable.clone();
        image.resize(full, 0);
        // Where nothing was written yet the disk may have what another,
        // deleted file left there, on a filesystem that lets it be seen.
        if !stale.is_empty() && rng.chance(25) {
            for (at, b) in image.iter_mut().enumerate().skip(self.durable.len()) {
                *b = stale[at % stale.len()];
            }
        }
        let landed = [0, 10, 50, 90, 100][rng.below(5)];
        // The writes to each sector, in order.
        let mut writes = vec![Vec::new(); full.div_ceil(SECTOR)];
        for (off, bytes) in &self.pending {
            let (from, to) = (*off as usize, *off as usize + bytes.len());
            for sector in &mut writes[from / SECTOR..to.div_ceil(SECTOR)] {
                sector.push((from, bytes));
            }
        }
        for (sector, writes) in writes.iter().enumerate() {
            let from = sector * SECTOR;
            let to = (from + SECTOR).min(full);
            let n = if rng.chance(landed) {
                writes.len()
            } else {
                rng.below(writes.len().max(1))
            };
            if n == 0 {
                continue;
            }
            // Written from memory, where the file had zeros past its end.
            for b in &mut image[from.max(self.durable.len()).min(to)..to] {
                *b = 0;
            }
            for (off, bytes) in &writes[..n] {
                let start = from.max(*off);
                let end = to.min(off + bytes.len());
                let skip = start - off;
                image[start..end].copy_from_slice(&bytes[skip..skip + end - start]);
            }
        }
        if rng.chance(40) {
            image.truncate(self.durable.len() + rng.below(full - self.durable.len() + 1));
        }
        image
    }
}

fn put(to: &mut Vec<u8>, off: u64, bytes: &[u8]) {
    let off = off as usize;
    if to.len() < off {
        to.resize(off, 0);
    }
    let (over, past) = bytes.split_at(bytes.len().min(to.len() - off));
    to[off..off + over.len()].copy_from_slice(over);
    to.extend_from_slice(past);
}

/// The disk after some of the events of a trace.
#[derive(Clone, Default)]
struct Machine {
    files: HashMap<FileKey, OnDisk>,
    /// The files the journal's path may name after a crash: the last one is
    /// the one it names now.
    named: Vec<FileKey>,
    /// What the last file that a rewrite replaced held.
    deleted: Vec<u8>,
    acked: usize,
    /// Whether the last write grew the file.
    grew: bool,
}

impl Machine {
    fn apply(&mut self, e: &Event) {
        match e {
            Event::Write(key, off, bytes) => {
                if self.files.is_empty() {
                    self.named.push(*key);
                }
                let f = self.files.entry(*key).or_default();
                self.grew = *off > 0 && *off == f.len_written() as u64;
                f.pending.push((*off, bytes.clone()));
            }
            Event::Sync(key) => self.files.get_mut(key).unwrap().sync(),
            Event::Rename(key) => self.named.push(*key),
            Event::SyncDir => {
                for key in self.named.drain(..self.named.len() - 1) {
                    self.deleted = self.files.remove(&key).unwrap().durable;
                }
            }
            Event::Acked(n) => self.acked = *n,
        }
    }

    /// What another process finds at the journal's path now, if this one is
    /// killed: all that was written, synced or not.
    fn killed(&self) -> Vec<u8> {
        let mut file = self.files[self.named.last().unwrap()].clone();
        file.sync();
        file.durable
    }

    /// The last process's sync failed: the kernel counts what it wrote as
    /// written, and another sync does not write it.
    fn sync_failed(&mut self, rng: &mut Rng) {
        let file = self.files.get_mut(self.named.last().unwrap()).unwrap();
        file.durable = file.crash(rng, &self.deleted);
        file.pending.clear();
    }

    /// What is at the journal's path after a crash now, and in the
    /// temporary file if there is one.
    fn crash(&self, rng: &mut Rng) -> (Vec<u8>, Option<Vec<u8>>) {
        let named = self.named[rng.below(self.named.len())];
        let image = self.files[&named].crash(rng, &self.deleted);
        // One being written, not named yet.
        let new = self.files.iter().find(|(key, _)| !self.named.contains(key));
        (image, new.map(|(_, f)| f.crash(rng, &self.deleted)))
    }
}

/// How often each kind of moment was hit, so that the test cannot pass
/// without having tried them.
#[derive(Debug, Default)]
struct Hits {
    images: usize,
    /// The batch in flight was gone, or there whole.
    gone: usize,
    there: usize,
    cut: usize,
    shorter: usize,
    while_growing: usize,
    while_rewriting: usize,
    renamed: usize,
    not_made: usize,
    killed_first: usize,
    crashed_again: usize,
}

/// What opening an image gave.
struct Opened {
    held: Model,
    key: FileKey,
    cut: u64,
    /// What it did to the file, and then what the append after it did.
    events: Vec<Event>,
    appended: Vec<Event>,
}

/// Opens `image`, and appends `then` to the journal.
async fn open(
    path: &Path,
    image: &[u8],
    limits: Limits,
    then: Option<Start>,
    seed: &str,
) -> Opened {
    std::fs::write(path, image).unwrap();
    let j = FileJournal::open_with(path, limits);
    let j = j.unwrap_or_else(|e| panic!("{seed}: does not open: {e}"));
    let held = held(&j).await;
    let held = held.unwrap_or_else(|e| panic!("{seed}: cannot be read: {e}"));
    let events = trace(&j);
    if let Some(e) = then {
        j.start(e).await.unwrap();
    }
    let opened = Opened {
        held,
        key: key(&j),
        cut: j.cut_on_open(),
        appended: trace(&j).split_off(events.len()),
        events,
    };
    close(j).await;
    opened
}

/// Drops `j` and waits until the task that writes its batches let go of it
/// too: only then can the file be opened again.
async fn close(j: FileJournal) {
    let log = Rc::downgrade(&j.gc);
    drop(j);
    while log.strong_count() > 0 {
        giong::yield_now().await;
    }
}

/// Where in `events` those are that `which` asks for.
fn places(events: &[Event], which: impl Fn(&Event) -> bool) -> Vec<usize> {
    (0..events.len()).filter(|&i| which(&events[i])).collect()
}

/// A moment in a trace, as the number of events before it. Half of them are
/// around a rewrite, which is a small part of the calls.
fn moment(events: &[Event], rng: &mut Rng) -> usize {
    let renames = places(events, |e| matches!(e, Event::Rename(_)));
    if renames.is_empty() || rng.chance(50) {
        return rng.below(events.len()) + 1;
    }
    let rename = renames[rng.below(renames.len())];
    rename + 2 - rng.below(rename.min(12))
}

/// Crashes one run of the journal in `images` ways.
async fn crash(seed: u64, images: usize, hits: &mut Hits) {
    let mut rng = Rng::new(seed);
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        chunk: [512, 1000, 4096, 10_000][rng.below(4)],
        grow: [1024, 4096, 8192][rng.below(3)],
        rewrite_after: 3000,
    };
    let (events, models) = run(&dir.path().join("live"), limits, &mut rng, 25).await;
    let path = dir.path().join("image");
    let tmp = dir.path().join("image.new");
    for n in 0..images {
        let seed = format!("seed {seed}, image {n}");
        let at = moment(&events, &mut rng);
        let mut machine = Machine::default();
        for e in &events[..at] {
            machine.apply(e);
        }
        let (image, new) = machine.crash(&mut rng);
        if let Some(new) = &new {
            std::fs::write(&tmp, new).unwrap();
        }
        let named = &machine.files[machine.named.last().unwrap()];
        hits.images += 1;
        hits.shorter += usize::from(image.len() < named.len_written());
        hits.while_growing += usize::from(machine.grew && !named.pending.is_empty());
        hits.while_rewriting += usize::from(new.is_some());
        hits.renamed += usize::from(machine.named.len() > 1);
        hits.not_made += usize::from(image.len() < HEADER || image.iter().all(|&b| b == 0));

        let Opened {
            held,
            key,
            cut,
            events: opened,
            ..
        } = open(&path, &image, limits, None, &seed).await;
        assert!(!tmp.exists(), "{seed}: the temporary file is still there");
        hits.cut += usize::from(cut > 0);
        // What was acknowledged, and perhaps the group that was not yet.
        let acked = &models[machine.acked];
        let next = models.get(machine.acked + 1);
        if held == *acked {
            hits.gone += 1;
        } else if Some(&held) == next {
            hits.there += 1;
        } else {
            panic!(
                "{seed}: after group {} the journal holds\n{held:?}\nnot\n{acked:?}\nnor\n{next:?}",
                machine.acked
            );
        }

        // The power goes again while the journal is being opened.
        let at = rng.below(opened.len() + 1);
        let mut again = Machine::default();
        let file = OnDisk {
            durable: image,
            ..OnDisk::default()
        };
        again.files.insert(key, file);
        again.named.push(key);
        for e in &opened[..at] {
            again.apply(e);
        }
        let (image, _) = again.crash(&mut rng);
        hits.crashed_again += 1;
        let seed = format!("{seed}, opened up to call {at}");
        let second = open(&path, &image, limits, None, &seed).await.held;
        assert!(second == held, "{seed}: now {second:?}\nnot {held:?}");
    }

    let syncs = places(&events, |e| matches!(e, Event::Sync(_)));
    let renames = places(&events, |e| matches!(e, Event::Rename(_)));
    for n in 0..images / 2 {
        let at = match rng.below(4) {
            // With a whole batch written and not synced.
            0 | 1 => syncs[rng.below(syncs.len())].max(1),
            // Or a new file that has the name, but not for sure.
            2 if !renames.is_empty() => renames[rng.below(renames.len())] + 1,
            _ => moment(&events, &mut rng),
        };
        let mut machine = Machine::default();
        for e in &events[..at] {
            machine.apply(e);
        }
        killed(
            &path,
            limits,
            machine,
            &models,
            &mut rng,
            &format!("seed {seed}, kill {n}"),
        )
        .await;
        hits.killed_first += 1;
    }

    // The last one goes on as a journal.
    let j = FileJournal::open_with(&path, limits).unwrap();
    let mut want = held(&j).await.unwrap();
    for (id, n) in [(1000, 5), (1001, 30_000), (1002, 5)] {
        let s = start(id, &vec![1; n]);
        j.start(s.clone()).await.unwrap();
        want.start(&s);
    }
    close(j).await;
    let j = FileJournal::open_with(&path, limits).unwrap();
    assert_eq!(held(&j).await.unwrap(), want, "seed {seed}");
}

/// The process is killed, or its last sync failed; another one opens the
/// journal and builds on what it holds; then the power goes. What the second
/// one saw must still be there.
async fn killed(
    path: &Path,
    limits: Limits,
    mut machine: Machine,
    models: &[Model],
    rng: &mut Rng,
    seed: &str,
) {
    let found = machine.killed();
    let new = start(5000, b"after the kill");
    let opened = open(path, &found, limits, Some(new.clone()), seed).await;
    let mut want = opened.held;
    assert!(
        want == models[machine.acked] || Some(&want) == models.get(machine.acked + 1),
        "{seed}: after group {} the journal holds {want:?}",
        machine.acked
    );
    if rng.chance(50) {
        machine.sync_failed(rng);
    }
    // Its header was written before anything else.
    assert!(machine.files.contains_key(&opened.key), "{seed}");
    for e in &opened.events {
        machine.apply(e);
    }
    // The power goes before the second one appends, or after that.
    if rng.chance(50) {
        for e in &opened.appended {
            machine.apply(e);
        }
        want.start(&new);
    }
    let (image, _) = machine.crash(rng);
    let after = open(path, &image, limits, None, seed).await.held;
    assert!(after == want, "{seed}: held {want:?}\nthen {after:?}");
}

/// A file that ends inside its header gets a new one. If the power goes then
/// and only the new length reaches the disk, what is left must still be a file
/// that never held a record, not a header with zeros at its end.
#[test]
fn a_header_is_written_over_zeros_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let whole = HEADER as u64;
    let key = FileKey::random();
    let header = Header { key, whole }.encode();
    for n in 0..HEADER {
        std::fs::write(&path, &header[..n]).unwrap();
        let events = giong::block_on(async {
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            trace(&j)
        });
        let mut disk = OnDisk {
            durable: header[..n].to_vec(),
            ..OnDisk::default()
        };
        let mut written = false;
        for e in events {
            match e {
                Event::Write(_, _, bytes) if bytes.starts_with(MAGIC) => {
                    written = true;
                    break;
                }
                Event::Write(_, off, bytes) => disk.pending.push((off, bytes)),
                Event::Sync(_) => disk.sync(),
                _ => {}
            }
        }
        assert!(written, "{n} bytes: no header was written");
        assert!(disk.pending.is_empty(), "{n} bytes: not synced");
        assert_eq!(disk.durable, vec![0; n]);
    }
}

#[test]
fn a_crash_at_any_moment_loses_nothing_acknowledged() {
    let (first, count) = match std::env::var("GIONG_DURABLE_POWER_LOSS") {
        Ok(s) => {
            let (first, count) = s.split_once(',').expect("<first seed>,<count>");
            (first.parse().unwrap(), count.parse().unwrap())
        }
        Err(_) => (1, 8),
    };
    let mut hits = Hits::default();
    for seed in first..first + count {
        giong::block_on(crash(seed, 16, &mut hits));
    }
    println!("{hits:?}");
    // A run of one seed looks into a failure.
    if count >= 8 {
        for n in [
            hits.gone,
            hits.there,
            hits.cut,
            hits.shorter,
            hits.while_growing,
            hits.while_rewriting,
            hits.renamed,
        ] {
            assert!(n >= 3, "too few to prove anything: {hits:?}");
        }
    }
}
