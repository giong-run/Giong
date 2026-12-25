//! All journals answer alike: random calls on a file and on PostgreSQL,
//! compared with the same calls on the journal in memory, whose code is
//! short enough to be read.
//!
//! This is where the statements and the index are tested below what the
//! engine happens to ask of them: two writes to one place in one batch, a
//! message that was consumed, a workflow whose id was free again.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use crate::store::{Key, Kind, Loaded, Message, Record, Start, Store, Wait};
use crate::tests::{random, seeds};
use crate::{Error, MemoryJournal};

#[cfg(all(unix, feature = "postgres"))]
#[path = "../tests/common/pg.rs"]
#[allow(dead_code)]
mod pg;

const HOUR: Duration = Duration::from_secs(3600);
const NAMES: [&str; 2] = ["a", "ab"];
const TOPICS: [&str; 2] = ["t", "u"];
/// Names of steps, by their hashes; the last one takes the sign bit of a
/// database's integer.
const STEPS: [&str; 3] = ["a", "\u{e9}", ""];

fn keys() -> Vec<Key> {
    let of = |name| (0..3).map(move |id| Key::from(format!("{name}/{id}")));
    NAMES.into_iter().flat_map(of).collect()
}

#[derive(Clone, Debug)]
enum Write {
    Start(Start),
    /// With the topic whose first message it takes.
    Append(Start, Record, Option<&'static str>),
    Send(Message),
}

/// What came of a write, as every journal says it.
type Answer = Result<bool, crate::Code>;

fn answer(result: Result<bool, Error>) -> Answer {
    result.map_err(|e| e.code())
}

/// All of `futures` in one turn of the worker, so that they are one batch.
async fn together<T>(futures: Vec<impl Future<Output = T>>) -> Vec<T> {
    let mut left: Vec<_> = futures.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut out: Vec<Option<T>> = left.iter().map(|_| None).collect();
    std::future::poll_fn(move |cx| {
        for (slot, out) in left.iter_mut().zip(&mut out) {
            if let Some(Poll::Ready(v)) = slot.as_mut().map(|f| Pin::new(f).poll(cx)) {
                (*slot, *out) = (None, Some(v));
            }
        }
        if out.iter().any(Option::is_none) {
            return Poll::Pending;
        }
        Poll::Ready(out.iter_mut().filter_map(Option::take).collect())
    })
    .await
}

async fn write<J: Store>(j: &J, writes: &[Write]) -> Vec<Answer> {
    // The numbers of messages are each journal's own.
    let mut calls = Vec::new();
    for w in writes {
        let mut w = w.clone();
        if let Write::Append(start, record, Some(topic)) = &mut w {
            let first = j.receive(&start.key, topic).await.unwrap();
            record.takes = first.map(|(id, _)| id);
        }
        calls.push(async move {
            answer(match w {
                Write::Start(s) => j.start(s).await.map(|()| true),
                Write::Append(s, r, _) => j.append(&s, r).await.map(|()| true),
                Write::Send(m) => j.send(m).await,
            })
        });
    }
    together(calls).await
}

/// All that a journal says about `keys`.
async fn look<J: Store>(j: &J) -> Vec<String> {
    let mut out = Vec::new();
    let mut waits = Vec::new();
    for key in &keys() {
        let loaded = j.load(key).await.unwrap().map(shown);
        let input = j.input(key).await.unwrap();
        let outcome = j.outcome(key).await.unwrap();
        out.push(format!("{key}: {loaded:?} {input:?} {outcome:?}"));
        out.push(format!("{key}: {:?}", j.answer(key).await.unwrap()));
        if outcome.is_some() {
            // Nobody asks for its messages, and a journal may drop them.
            continue;
        }
        waits.extend(TOPICS.map(|t| Wait::Message(key.clone(), t.into())));
        for topic in TOPICS {
            let first = j.receive(key, topic).await.unwrap().map(|(_, data)| data);
            out.push(format!("{key} on {topic}: {first:?}"));
        }
    }
    let ends = keys().into_iter().map(Wait::End);
    let answers = keys().into_iter().map(Wait::Answer);
    for waits in [ends.collect(), answers.collect(), waits] {
        // One by one: the answer to many does not say which of a
        // workflow's waits is over.
        for wait in &waits {
            let news = j.news(std::slice::from_ref(wait)).await.unwrap();
            out.push(format!("news of {wait:?}: {}", news.len()));
        }
        let mut news = j.news(&waits).await.unwrap();
        news.sort();
        out.push(format!("news: {news:?}"));
    }
    if J::SHARED {
        let mut held = j.held().await.unwrap();
        held.sort();
        out.push(format!("held: {held:?}"));
    }
    for name in NAMES {
        for step in STEPS {
            let tally = j.tally(name, step).await.unwrap();
            let values: BTreeMap<_, _> = tally.values.into_iter().collect();
            out.push(format!("{name} {step}: {values:?} {}", tally.none));
        }
    }
    out
}

async fn same<J: Store>(j: &J, model: &MemoryJournal, at: &str) {
    let mut model = look(model).await;
    if !J::SHARED {
        model.retain(|line| !line.starts_with("held"));
    }
    for (one, other) in look(j).await.iter().zip(model) {
        assert_eq!(*one, other, "{at}");
    }
}

fn shown(mut l: Loaded) -> String {
    l.records.sort_by_key(|r| r.seq);
    format!("{:x} {:?} {:?}", l.start.run, l.start.input, l.records)
}

/// Claims all there is, a few at a time.
async fn claim<J: Store>(j: &J) -> Vec<String> {
    let names = NAMES.map(String::from);
    let mut all = Vec::new();
    loop {
        let some = j.claim(&names, 2).await.unwrap();
        if some.is_empty() {
            all.sort();
            return all;
        }
        assert!(some.len() <= 2);
        all.extend(
            some.into_iter()
                .map(|l| format!("{} {}", l.start.key.clone(), shown(l))),
        );
    }
}

/// What the writes are drawn from.
#[derive(Default)]
struct Drawn {
    runs: u128,
    /// The run of each workflow, and its next place; after its finish too.
    live: BTreeMap<Key, (Start, u32, bool)>,
    /// Those that were forgotten.
    gone: Vec<Start>,
}

impl Drawn {
    fn batch(&mut self, rng: &mut impl FnMut(u64) -> u64) -> Vec<Write> {
        let keys = keys();
        // One alone is written by statements of its own.
        let n = if rng(3) == 0 { 1 } else { 1 + rng(8) };
        let kind = rng(4);
        let mut batch = Vec::new();
        for _ in 0..n {
            let key = keys[rng(keys.len() as u64) as usize].clone();
            let data = vec![rng(3) as u8; rng(4) as usize];
            match kind {
                0 => {
                    self.runs += 1;
                    let start = Start {
                        key,
                        run: self.runs << 64 | rng(u64::MAX) as u128,
                        input: data.into(),
                    };
                    batch.push(Write::Start(start));
                }
                1 => batch.push(Write::Send(Message {
                    to: key,
                    topic: TOPICS[rng(2) as usize].into(),
                    key: (rng(2) == 0).then(|| format!("k{}", rng(3))),
                    data,
                })),
                // The finish of a worker that was away while others finished
                // the workflow, forgot it and perhaps started it again.
                2 if rng(8) == 0 && !self.gone.is_empty() => {
                    let start = self.gone[rng(self.gone.len() as u64) as usize].clone();
                    let record = Record {
                        seq: 1 + rng(3) as u32,
                        kind: Kind::Finish,
                        name: "".into(),
                        data: [&[0][..], &data].concat(),
                        takes: None,
                    };
                    batch.push(Write::Append(start, record, None));
                }
                _ => {
                    let Some((start, next, ended)) = self.live.get_mut(&key) else {
                        continue;
                    };
                    let finish = rng(6) == 0;
                    if *ended && !finish {
                        // A worker that was replaced may still write a step
                        // of a finished workflow; nobody reads it.
                        continue;
                    }
                    // Now and then a place that is taken.
                    let again = *ended || *next > 1 && rng(4) == 0;
                    let seq = *next - u32::from(again);
                    (*next, *ended) = (seq + 1, *ended || finish && !again);
                    let record = Record {
                        seq,
                        kind: if finish { Kind::Finish } else { Kind::Step },
                        name: if finish { "" } else { STEPS[rng(3) as usize] }.into(),
                        data: [&[0][..], &data].concat(),
                        takes: None,
                    };
                    let topic = (!finish && rng(2) == 0).then(|| TOPICS[rng(2) as usize]);
                    batch.push(Write::Append(start.clone(), record, topic));
                }
            }
        }
        batch
    }

    /// Keeps the runs that `writes` started, by what came of them.
    fn keep(&mut self, writes: &[Write], answers: &[Answer]) {
        for (w, a) in writes.iter().zip(answers) {
            if let (Write::Start(s), Ok(true)) = (w, a) {
                self.live.insert(s.key.clone(), (s.clone(), 1, false));
            }
        }
    }
}

/// `open` makes the journal anew, as after a restart, from the last one.
async fn compare<J: Store>(seed: u64, open: impl AsyncFn(Option<J>) -> J) {
    let mut rng = random(seed + 1);
    let mut drawn = Drawn::default();
    let mut model = MemoryJournal::new();
    let mut j = open(None).await;
    model.register(HOUR).await.unwrap();
    j.register(HOUR).await.unwrap();
    for turn in 0..60 {
        let at = format!("seed {seed}, turn {turn}");
        match rng(13) {
            2 if J::SHARED => {
                // Told by whoever ran it last, also when it has finished or
                // its key is another run's by now.
                for (start, _, _) in drawn.live.values() {
                    if rng(3) == 0 {
                        let run = start.run ^ u128::from(rng(4) == 0);
                        let why = ["a", "b"][rng(2) as usize];
                        model.stuck(&start.key, run, why).await.unwrap();
                        j.stuck(&start.key, run, why).await.unwrap();
                    }
                }
            }
            0 => {
                for (age, max) in [(HOUR, 100), (Duration::ZERO, 100)] {
                    let expected = model.forget(age, max).await.unwrap();
                    assert_eq!(j.forget(age, max).await.unwrap(), expected, "{at}");
                }
                let Drawn { live, gone, .. } = &mut drawn;
                live.retain(|_, (start, _, ended)| {
                    if *ended {
                        gone.push(start.clone());
                    }
                    !*ended
                });
            }
            1 => {
                model.release().await.unwrap();
                model = model.clone();
                j.release().await.unwrap();
                j = open(Some(j)).await;
                model.register(HOUR).await.unwrap();
                j.register(HOUR).await.unwrap();
                if J::SHARED {
                    // What nobody holds, and is stuck no more.
                    same(&j, &model, &at).await;
                }
                assert_eq!(claim(&j).await, claim(&model).await, "{at}");
                same(&j, &model, &at).await;
            }
            _ => {
                let writes = drawn.batch(&mut rng);
                let (one_by_one, at) = (&model, format!("{at}: {writes:?}"));
                let mut expected = Vec::new();
                // What a record takes is read before any of the batch.
                let mut taken = Vec::new();
                for w in &writes {
                    taken.push(match w {
                        Write::Append(s, _, Some(topic)) => {
                            one_by_one.receive(&s.key, topic).await.unwrap()
                        }
                        _ => None,
                    });
                }
                for (w, taken) in writes.iter().zip(taken) {
                    expected.push(answer(match w.clone() {
                        Write::Start(s) => one_by_one.start(s).await.map(|()| true),
                        Write::Append(s, r, _) => {
                            let takes = taken.map(|(id, _)| id);
                            let r = Record { takes, ..r };
                            one_by_one.append(&s, r).await.map(|()| true)
                        }
                        Write::Send(m) => one_by_one.send(m).await,
                    }));
                }
                let got = write(&j, &writes).await;
                assert_eq!(got, expected, "{at}");
                drawn.keep(&writes, &got);
                if rng(3) > 0 {
                    continue;
                }
                same(&j, &model, &at).await;
            }
        }
    }
}

#[test]
fn a_file_answers_as_memory_does() {
    for seed in seeds(12) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        giong::block_on(compare(seed, async |before| {
            drop(before);
            crate::file::FileJournal::open(&path).unwrap()
        }));
        let j = crate::file::FileJournal::open(dir.path().join("another")).unwrap();
        giong::block_on(async {
            j.register(HOUR).await.unwrap();
            takes_with_its_record_only(&j).await;
        });
    }
}

#[cfg(all(unix, feature = "postgres"))]
#[test]
fn postgres_answers_as_memory_does() {
    use crate::postgres::PgJournal;
    use giong_postgres::{Config, Pool};
    let Some(url) = pg::url("postgres") else {
        return;
    };
    giong::block_on(async {
        let pool = Pool::new(Config::from_url(&url).unwrap(), 4);
        PgJournal::migrate(&pool).await.unwrap();
        for seed in seeds(8) {
            // One database for all: the last seed's workflows go first.
            for table in ["workflows", "steps", "inbox", "workers"] {
                let table = format!("TRUNCATE giong_durable_{table}");
                pool.batch_execute(&table).await.unwrap();
            }
            // With the journal's own rows, which no answer may tell of.
            PgJournal::migrate(&pool).await.unwrap();
            compare(seed, async |_| PgJournal::new(pool.clone())).await;
        }
        let j = PgJournal::new(pool.clone());
        j.register(HOUR).await.unwrap();
        takes_with_its_record_only(&j).await;
    });
}

/// Nothing else holds the message numbers of [`MemoryJournal`] to the rule
/// that a record takes a message or fails.
#[test]
fn memory_takes_a_message_with_its_record_only() {
    giong::block_on(async {
        let j = MemoryJournal::new();
        j.register(HOUR).await.unwrap();
        takes_with_its_record_only(&j).await;
    });
}

/// A message is received by the record that was written, not by one whose
/// place was taken: one that was sent with a key, and one without.
async fn takes_with_its_record_only<J: Store>(j: &J) {
    for (run, once) in [(1, None), (2, Some("k"))] {
        let start = Start {
            key: format!("takes/{run}").into(),
            run,
            input: Rc::default(),
        };
        j.start(start.clone()).await.unwrap();
        let message = |data: u8| Message {
            to: start.key.clone(),
            topic: "t".into(),
            key: once.map(|k| format!("{k}{data}")),
            data: vec![data],
        };
        assert!(j.send(message(1)).await.unwrap());
        assert!(j.send(message(2)).await.unwrap());
        let take = async || {
            let (id, data) = j.receive(&start.key, "t").await.unwrap().unwrap();
            let record = Record {
                seq: 1,
                kind: Kind::Step,
                name: "s".into(),
                data: vec![0],
                takes: Some(id),
            };
            (data[0], j.append(&start, record).await.is_ok())
        };
        assert_eq!(take().await, (1, true));
        assert_eq!(take().await, (2, false));
        assert_eq!(take().await, (2, false));
        // What was received with a key does not come again under it.
        assert!(j.send(message(1)).await.unwrap());
        let (id, _) = j.receive(&start.key, "t").await.unwrap().unwrap();
        let second = Record {
            seq: 2,
            kind: Kind::Step,
            name: "s".into(),
            data: vec![0],
            takes: Some(id),
        };
        j.append(&start, second).await.unwrap();
        let left = j.receive(&start.key, "t").await.unwrap();
        assert_eq!(left.map(|(_, data)| data[0]), once.is_none().then_some(1));
    }
}
