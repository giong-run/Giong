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

#[cfg(all(unix, feature = "postgres"))]
use crate::postgres::PgJournal;
use crate::store::{self, Key, Kind, Loaded, Message, Record, Start, Store, Wait, BY_A_STEP};
use crate::tests::{random, seeds};
use crate::{Error, MemoryJournal};

#[cfg(all(unix, feature = "postgres"))]
#[path = "../tests/common/pg.rs"]
#[allow(dead_code)]
pub(crate) mod pg;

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
    /// A start with its finish.
    Whole(Start, Record),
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
                Write::Whole(s, r) => j.start_and_finish(s, r).await.map(|()| true),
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
        // Messages go by themselves; all else may share a batch.
        let sends = rng(4) == 1;
        let mut batch = Vec::new();
        for _ in 0..n {
            let key = keys[rng(keys.len() as u64) as usize].clone();
            let data = vec![rng(3) as u8; rng(4) as usize];
            match if sends { 1 } else { [0, 2, 3][rng(3) as usize] } {
                0 => {
                    self.runs += 1;
                    let start = Start {
                        key,
                        run: self.runs << 64 | rng(u64::MAX) as u128,
                        input: data.clone().into(),
                    };
                    if rng(3) > 0 {
                        batch.push(Write::Start(start));
                        continue;
                    }
                    let finish = Record {
                        seq: 1,
                        kind: Kind::Finish,
                        name: "".into(),
                        data: [&[0][..], &data].concat(),
                        takes: None,
                    };
                    batch.push(Write::Whole(start, finish));
                }
                1 => {
                    let topic = TOPICS[rng(2) as usize].into();
                    let once = (rng(2) == 0).then(|| ["", BY_A_STEP][rng(2) as usize]);
                    batch.push(Write::Send(Message {
                        to: key,
                        topic,
                        key: once.map(|by| format!("{by}k{}", rng(3))),
                        data,
                        from: (once == Some(BY_A_STEP)).then(|| (keys[0].clone(), 1)),
                    }));
                }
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
            let (start, next, ended) = match (w, a) {
                (Write::Start(s), Ok(true)) => (s, 1, false),
                (Write::Whole(s, _), Ok(true)) => (s, 2, true),
                _ => continue,
            };
            let live = (start.clone(), next, ended);
            self.live.insert(start.key.clone(), live);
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
                let now = Duration::ZERO;
                for (age, max) in [(HOUR, 100), (now, 1), (now, 2), (now, 100)] {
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
                        Write::Whole(s, r) => {
                            one_by_one.start_and_finish(s, r).await.map(|()| true)
                        }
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
            finishes_at_a_free_place_only(&j).await;
        });
    }
}

#[cfg(all(unix, feature = "postgres"))]
#[test]
fn postgres_answers_as_memory_does() {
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
        finishes_at_a_free_place_only(&j).await;
    });
}

/// A standby may be behind: what it answers is no word on anything, so each
/// question fails there, as it does when the database is away.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn postgres_asks_no_standby() {
    use giong_postgres::{Config, Pool};
    async fn refused<T: std::fmt::Debug>(ask: impl AsyncFn() -> Result<T, Error>) {
        for _ in 0..1000 {
            let e = ask().await.expect_err("the standby is believed");
            assert_eq!(e.code(), crate::Code::DurableJournal, "{e}");
            if e.to_string().contains("in a read-only transaction") {
                return;
            }
            // On a connection to the server that ran before.
            giong::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the standby does not answer");
    }
    let Some(mut at) = pg::Pair::new() else {
        return;
    };
    giong::block_on(async {
        let j = PgJournal::new(Pool::new(Config::from_url(&at.url("postgres")).unwrap(), 2));
        PgJournal::migrate(j.pool()).await.unwrap();
        j.register(HOUR).await.unwrap();
        at.copy().await;
        at.lead_to("standby").await;
        let (key, names) = (Key::from("a/1"), NAMES.map(String::from));
        refused(async || j.claim(&names, 9).await).await;
        refused(async || j.held().await).await;
        refused(async || j.load(&key).await).await;
        refused(async || j.input(&key).await).await;
        refused(async || j.outcome(&key).await).await;
        refused(async || j.answer(&key).await).await;
        refused(async || j.receive(&key, "t").await).await;
        refused(async || j.news(&[Wait::Answer(key.clone())]).await).await;
        refused(async || j.tally("a", "s").await.map(|t| t.none)).await;
    });
}

/// A worker takes over from those whose lease has run out, and only while it
/// has one itself. Another dead worker is there each time, so that it is the
/// statement that takes over which decides, not the look before it.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn only_a_live_worker_takes_over_and_only_from_a_dead_one() {
    use giong_postgres::{Config, Pool};
    use std::cell::RefCell;
    let name = format!("alike_{}_leases", std::process::id());
    let (Some(admin), Some(url)) = (pg::url("postgres"), pg::url(&name)) else {
        return;
    };
    giong::block_on(async {
        let pool = |url: &str| Pool::new(Config::from_url(url).unwrap(), 4);
        for sql in ["DROP DATABASE IF EXISTS", "CREATE DATABASE"] {
            let sql = format!("{sql} {name}");
            pool(&admin).batch_execute(&sql).await.unwrap();
        }
        // Whatever the transactions of the database are otherwise.
        let isolation = "SET default_transaction_isolation = 'repeatable read'";
        let isolation = format!("ALTER DATABASE {name} {isolation}");
        pool(&admin).batch_execute(&isolation).await.unwrap();
        let pool = pool(&url);
        PgJournal::migrate(&pool).await.unwrap();
        let start = |run: u128| Start {
            key: format!("a/{run}").into(),
            run,
            input: Rc::default(),
        };
        // A worker with a workflow of its own, `a/<run>`.
        let worker = async |run: u128, lease: Duration| {
            let j = PgJournal::new(pool.clone());
            j.register(lease).await.unwrap();
            j.start(start(run)).await.unwrap();
            j
        };
        // Its lease ends soon, and has not ended.
        let live = worker(1, Duration::from_secs(15)).await;
        // The first dead one left nothing: the next is looked at at once.
        let idle = PgJournal::new(pool.clone());
        idle.register(HOUR).await.unwrap();
        idle.release().await.unwrap();
        worker(2, HOUR).await.release().await.unwrap();
        let taker = worker(3, HOUR).await;
        let taken = claim(&taker).await;
        assert!(
            matches!(&taken[..], [w] if w.starts_with("a/2 ")),
            "{taken:?}"
        );

        // As if the taker had been suspended until its own lease was over.
        live.release().await.unwrap();
        let suspend = "UPDATE giong_durable_workers SET until = 1 WHERE until > 0";
        assert_eq!(pool.execute(suspend, &[]).await.unwrap(), 1);
        // Once: if it took what it has itself, it would never be done.
        let taken = taker.claim(&NAMES.map(String::from), 9).await.unwrap();
        assert_eq!(taken.len(), 0);
        let renewed = taker.renew(HOUR).await.unwrap();
        assert_eq!(renewed, store::Lease::Held);
        let taken = claim(&taker).await;
        assert!(
            matches!(&taken[..], [w] if w.starts_with("a/1 ")),
            "{taken:?}"
        );

        // Nobody takes over from a worker while it takes over itself, also
        // when its lease ends just then: nobody would look for what it gets.
        worker(4, HOUR).await.release().await.unwrap();
        let slow = Rc::new(worker(5, HOUR).await);
        let mut other = pool.get().await.unwrap();
        let tx = other.transaction().await.unwrap();
        let hold = "LOCK TABLE giong_durable_workflows IN EXCLUSIVE MODE";
        tx.batch_execute(hold).await.unwrap();
        let lease = Duration::from_secs(1);
        let (began, taking) = loop {
            // Anew if this machine stood still for longer than the lease.
            let began = std::time::Instant::now();
            slow.renew(lease).await.unwrap();
            let slow = slow.clone();
            let names = NAMES.map(String::from);
            let taking = giong::spawn(async move { slow.claim(&names, 9).await });
            let waits = "SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'";
            while pool.query(waits, &[]).await.unwrap().is_empty() && !taking.is_finished() {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            if !taking.is_finished() {
                break (began, taking);
            }
        };
        giong::time::sleep((2 * lease).saturating_sub(began.elapsed())).await;
        assert_eq!(claim(&taker).await.len(), 0);
        tx.commit().await.unwrap();
        assert_eq!(taking.await.unwrap().unwrap().len(), 1);
        assert_eq!(claim(&taker).await.len(), 2);

        // What a dead worker had of others' names is left to them. Until
        // then it is known by it, and learns that its lease was lost.
        let both = worker(6, HOUR).await;
        let theirs = Start {
            key: "other/6".into(),
            ..start(7)
        };
        both.start(theirs).await.unwrap();
        pool.execute(suspend, &[]).await.unwrap();
        taker.renew(HOUR).await.unwrap();
        assert_eq!(claim(&taker).await.len(), 1);
        assert_eq!(both.renew(HOUR).await.unwrap(), store::Lease::Lost);
        let theirs = ["other".to_owned()];
        assert_eq!(taker.claim(&theirs, 9).await.unwrap().len(), 1);
        let workers = "SELECT id FROM giong_durable_workers";
        assert_eq!(pool.query(workers, &[]).await.unwrap().len(), 1);

        // A worker that begins again waits for the starts it has on their
        // way: they are there before others look for what its old lease left.
        let tx = other.transaction().await.unwrap();
        tx.batch_execute(hold).await.unwrap();
        let both = Rc::new(both);
        let done = Rc::new(RefCell::new(Vec::new()));
        let (starting, first) = (both.clone(), done.clone());
        let last = start(8);
        let starting = giong::spawn(async move {
            starting.start(last).await.unwrap();
            first.borrow_mut().push("started");
        });
        giong::yield_now().await;
        let (begins, second) = (both.clone(), done.clone());
        let begins = giong::spawn(async move {
            begins.register(HOUR).await.unwrap();
            second.borrow_mut().push("registered");
        });
        giong::time::sleep(Duration::from_millis(100)).await;
        tx.commit().await.unwrap();
        starting.await.unwrap();
        begins.await.unwrap();
        assert_eq!(*done.borrow(), ["started", "registered"]);
        // And it ends that lease, also one that others still believe in.
        both.start(start(9)).await.unwrap();
        both.register(HOUR).await.unwrap();
        assert_eq!(claim(&taker).await.len(), 2);
    });
}

/// Takes over from a worker whose record is under way, or was suspended in
/// the middle of it: it waits for no lock with its own row locked, or it
/// could not renew its lease. What is locked it takes over later.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn a_take_over_waits_for_no_record() {
    let start = |key: &str, run| Start {
        key: key.into(),
        run,
        input: Rc::default(),
    };
    on_postgres("busy", async |pool| {
        let [first, second, taker] = [(); 3].map(|()| PgJournal::new(pool.clone()));
        for (j, keys) in [(&first, &["a/1", "a/2", "a/3"][..]), (&second, &["a/4"])] {
            j.register(HOUR).await.unwrap();
            for (key, run) in keys.iter().zip(1..) {
                j.start(start(key, run)).await.unwrap();
            }
            j.release().await.unwrap();
        }
        taker.register(HOUR).await.unwrap();
        let mut other = pool.get().await.unwrap();
        let tx = other.transaction().await.unwrap();
        let lock = "SELECT 1 FROM giong_durable_workflows WHERE key = 'a/2' FOR SHARE";
        tx.query(lock, &[]).await.unwrap();
        let soon = async || {
            let taken = giong::time::timeout(Duration::from_secs(10), claim(&taker)).await;
            let taken = taken.expect("it waits for the lock");
            taken.iter().map(|w| w[..3].to_owned()).collect::<Vec<_>>()
        };
        // Those of the same worker and of the next one.
        assert_eq!(soon().await, ["a/1", "a/3", "a/4"]);
        tx.commit().await.unwrap();
        assert_eq!(soon().await, ["a/2"]);
        let workers = "SELECT id FROM giong_durable_workers";
        assert_eq!(pool.query(workers, &[]).await.unwrap().len(), 1);
    });
}

/// A worker that was replaced, and does not know it yet, may start another
/// workflow: it is found by those who are there when that one is shut down,
/// and within a lease when it dies.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn what_a_replaced_worker_started_is_found() {
    let start = |key: &str, run| Start {
        key: key.into(),
        run,
        input: Rc::default(),
    };
    on_postgres("started_late", async |pool| {
        let taker = PgJournal::new(pool.clone());
        let lease = Duration::from_millis(50);
        let expire = "UPDATE giong_durable_workers SET until = 1 WHERE until > 0";
        let mut run = 0;
        // Its row is deleted, or stays for what is left of `other`.
        for first in ["a/first", "other/first"] {
            for dies in [false, true] {
                let at = format!("{first}, dies: {dies}");
                let was = PgJournal::new(pool.clone());
                was.register(HOUR).await.unwrap();
                run += 2;
                let known = start(&format!("{first}{run}"), run);
                was.start(known).await.unwrap();
                pool.execute(expire, &[]).await.unwrap();
                taker.register(lease).await.unwrap();
                taker.renew(HOUR).await.unwrap();
                claim(&taker).await;

                let late = format!("a/late{run}");
                was.start(start(&late, run + 1)).await.unwrap();
                match dies {
                    true => giong::time::sleep(2 * lease).await,
                    false => was.release().await.unwrap(),
                }
                let taken = claim(&taker).await;
                assert!(
                    taken.iter().any(|w| w.starts_with(&late)),
                    "{at}: {taken:?}"
                );
            }
        }
    });
}

/// Runs `body` with a database of its own that has the journal's tables.
#[cfg(all(unix, feature = "postgres"))]
fn on_postgres(name: &str, body: impl AsyncFnOnce(giong_postgres::Pool)) {
    use giong_postgres::{Config, Pool};
    let name = format!("alike_{}_{name}", std::process::id());
    let (Some(admin), Some(url)) = (pg::url("postgres"), pg::url(&name)) else {
        return;
    };
    giong::block_on(async {
        let pool = |url: &str| Pool::new(Config::from_url(url).unwrap(), 4);
        for sql in ["DROP DATABASE IF EXISTS", "CREATE DATABASE"] {
            let sql = format!("{sql} {name}");
            pool(&admin).batch_execute(&sql).await.unwrap();
        }
        let pool = pool(&url);
        PgJournal::migrate(&pool).await.unwrap();
        body(pool).await;
    });
}

/// The same of the journal in memory, for which no time has to pass: a lease
/// of no length is over at once.
#[test]
fn memory_is_taken_over_by_a_live_worker_from_a_dead_one() {
    giong::block_on(async {
        let dead = MemoryJournal::new();
        dead.register(Duration::ZERO).await.unwrap();
        let start = Start {
            key: "a/1".into(),
            run: 1,
            input: Rc::default(),
        };
        dead.start(start.clone()).await.unwrap();
        // What it said of its workflow went with it.
        dead.stuck(&"a/1".into(), 1, "a bug").await.unwrap();
        let answer = dead.answer(&"a/1".into()).await.unwrap();
        assert_eq!(answer, Some(store::Answer::Running));

        let taker = dead.clone();
        taker.register(Duration::ZERO).await.unwrap();
        // Once: if it took what it has itself, it would never be done.
        let taken = taker.claim(&NAMES.map(String::from), 9).await.unwrap();
        assert_eq!(taken.len(), 0);
        let renewed = taker.renew(HOUR).await.unwrap();
        assert_eq!(renewed, store::Lease::Held);
        assert_eq!(claim(&taker).await.len(), 1);
        // Nor has the one that had it a say in it any more.
        dead.stuck(&"a/1".into(), 1, "a bug").await.unwrap();
        let finish = Record {
            seq: 1,
            kind: Kind::Finish,
            name: "".into(),
            data: Vec::new(),
            takes: None,
        };
        dead.append(&start, finish).await.unwrap_err();
        let answer = taker.answer(&"a/1".into()).await.unwrap();
        assert_eq!(answer, Some(store::Answer::Running));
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
        finishes_at_a_free_place_only(&j).await;
        let next = j.clone();
        next.register(HOUR).await.unwrap();
        takes_what_was_sent_to_its_own(&j, &next).await;
        j.register(HOUR).await.unwrap();
        sends_for_its_own(&j, &next).await;
    });
}

/// A worker takes the messages of the workflows that it has. Another may
/// have taken one of them over without its knowledge: that one waits for the
/// message, and would not hear that it was received.
async fn takes_what_was_sent_to_its_own<J: Store>(was: &J, is: &J) {
    let start = |run: u128| Start {
        key: format!("a/m{run}").into(),
        run: 100 + run,
        input: Rc::default(),
    };
    let record = |seq, takes| Record {
        seq,
        kind: Kind::Step,
        name: "s".into(),
        data: vec![0],
        takes,
    };
    let ids = async |run| {
        let first = is.receive(&start(run).key, "t").await.unwrap();
        first.map(|(id, _)| id)
    };
    // Three that it loses, and one of its successor's.
    for run in 0..4 {
        let by = if run == 3 { is } else { was };
        by.start(start(run)).await.unwrap();
        let message = Message {
            to: start(run).key,
            topic: "t".into(),
            key: (run == 1).then(|| "k".into()),
            data: vec![0],
            from: None,
        };
        assert!(is.send(message).await.unwrap());
    }
    was.release().await.unwrap();
    assert_eq!(claim(is).await.len(), 3);

    // Alone, and among others: what takes nothing may be written still.
    let code = |r: Result<(), Error>| r.map_err(|e| e.code());
    let refused = Err(crate::Code::DurableConflict);
    let (one, two, three) = (start(0), start(1), start(2));
    let alone = was.append(&one, record(1, ids(0).await)).await;
    assert_eq!(code(alone), refused);
    let alone = was.append(&two, record(1, ids(1).await)).await;
    assert_eq!(code(alone), refused);
    let all = vec![
        was.append(&one, record(1, ids(0).await)),
        was.append(&two, record(1, ids(1).await)),
        was.append(&two, record(7, None)),
    ];
    let all: Vec<_> = together(all).await.into_iter().map(code).collect();
    assert_eq!(all, [refused, refused, Ok(())]);
    let alone = was.append(&start(3), record(1, ids(3).await)).await;
    assert_eq!(code(alone), refused);

    // They are there for the one that waits.
    let (one_id, two_id) = (ids(0).await, ids(1).await);
    assert!(one_id.is_some() && two_id.is_some());
    is.append(&one, record(1, one_id)).await.unwrap();
    let all = vec![
        is.append(&two, record(1, two_id)),
        is.append(&three, record(1, ids(2).await)),
        is.append(&one, record(2, None)),
    ];
    assert!(together(all).await.iter().all(Result::is_ok));
    // With the end of the workflow beside it: that comes after it.
    let (last, id) = (start(3), ids(3).await);
    let end = Record {
        kind: Kind::Finish,
        ..record(2, None)
    };
    let all = vec![is.append(&last, record(1, id)), is.append(&last, end)];
    assert!(together(all).await.iter().all(Result::is_ok));
    let ended = is.answer(&last.key).await.unwrap();
    assert_eq!(ended, Some(store::Answer::Ended(vec![0])));
    for run in 0..4 {
        assert_eq!(ids(run).await, None, "{run}");
    }
}

/// A worker that was replaced sends nothing for its workflows any more: where
/// they run now, nobody may have been there to send to, and they went on with
/// that. The message must not come after it.
async fn sends_for_its_own<J: Store>(was: &J, is: &J) {
    let start = |id: &str, run: u128| Start {
        key: format!("a/{id}").into(),
        run: 300 + run,
        input: Rc::default(),
    };
    let (to, from) = (start("to", 0), start("from", 1));
    let message = |to: &str, key: &str, from: Option<&str>| Message {
        to: to.into(),
        topic: "t".into(),
        key: Some(format!("{}{key}", from.map_or("", |_| BY_A_STEP))),
        data: vec![0],
        from: from.map(|key| (key.into(), 7)),
    };
    let by = Some("a/from");
    let code = |r: Result<bool, Error>| r.map_err(|e| e.code());
    was.start(from).await.unwrap();
    // Nobody is there to get it, whoever sends it.
    assert_eq!(code(was.send(message("a/to", "1", by)).await), Ok(false));
    is.start(to.clone()).await.unwrap();
    assert_eq!(code(was.send(message("a/to", "2", by)).await), Ok(true));
    // Its lease is over, which nobody has acted on yet: they are its own.
    was.renew(Duration::ZERO).await.unwrap();
    giong::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(code(was.send(message("a/to", "3", by)).await), Ok(true));
    assert_eq!(claim(is).await.len(), 1);

    // Alone, and among others: from outside, it sends as before.
    let refused = was.send(message("a/to", "4", by)).await.unwrap_err();
    assert_eq!(refused.code(), crate::Code::DurableConflict);
    assert!(refused.to_string().contains("a/from recorded its step 7"));
    let all = vec![
        was.send(message("a/to", "4", by)),
        was.send(message("a/to", "5", None)),
        was.send(message("a/nobody", "4", None)),
        // Also one that is there already: the answer is for the one that
        // has the workflow.
        was.send(message("a/to", "3", by)),
    ];
    let all: Vec<_> = together(all).await.into_iter().map(code).collect();
    let refused = Err(crate::Code::DurableConflict);
    assert_eq!(all, [refused, Ok(true), Ok(false), refused]);
    assert_eq!(code(is.send(message("a/to", "3", by)).await), Ok(true));
    // And for those that it has when it is back.
    was.register(HOUR).await.unwrap();
    assert_eq!(code(was.send(message("a/to", "6", by)).await), Ok(true));

    // Those that were sent are there, once each: 2, 3, 5 and 6.
    for seq in 1..=4 {
        let (id, _) = is.receive(&to.key, "t").await.unwrap().expect("a message");
        let takes = Record {
            seq,
            kind: Kind::Step,
            name: "s".into(),
            data: vec![0],
            takes: Some(id),
        };
        is.append(&to, takes).await.unwrap();
    }
    assert!(is.receive(&to.key, "t").await.unwrap().is_none());
}

/// The same of PostgreSQL, also when the workflow is taken over in the very
/// moment, and whatever the isolation of its transactions is.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn postgres_gives_a_message_to_the_worker_that_has_the_workflow() {
    use giong_postgres::{Config, Pool};
    let name = format!("alike_{}_messages", std::process::id());
    let (Some(admin), Some(url)) = (pg::url("postgres"), pg::url(&name)) else {
        return;
    };
    let run = async |isolation: &str| {
        let pool = |url: &str| Pool::new(Config::from_url(url).unwrap(), 4);
        for sql in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
            format!("ALTER DATABASE {name} SET default_transaction_isolation = '{isolation}'"),
        ] {
            pool(&admin).batch_execute(&sql).await.unwrap();
        }
        let pool = pool(&url);
        PgJournal::migrate(&pool).await.unwrap();
        let (was, is) = (PgJournal::new(pool.clone()), PgJournal::new(pool.clone()));
        was.register(HOUR).await.unwrap();
        is.register(HOUR).await.unwrap();
        takes_what_was_sent_to_its_own(&was, &is).await;
        was.register(HOUR).await.unwrap();
        sends_for_its_own(&was, &is).await;

        // The record comes while another transaction gives the workflow away:
        // it waits for that one, and is refused.
        was.register(HOUR).await.unwrap();
        let was = Rc::new(was);
        let mut other = pool.get().await.unwrap();
        for among in [false, true] {
            let start = move |n: u128| Start {
                key: format!("a/{among}{n}").into(),
                run: 200 + n + u128::from(among) * 10,
                input: Rc::default(),
            };
            let mut writes = Vec::new();
            for n in 0..1 + u128::from(among) {
                was.start(start(n)).await.unwrap();
                let message = Message {
                    to: start(n).key,
                    topic: "t".into(),
                    key: None,
                    data: vec![0],
                    from: None,
                };
                assert!(was.send(message).await.unwrap());
                let (id, _) = was.receive(&start(n).key, "t").await.unwrap().unwrap();
                let record = Record {
                    seq: 1,
                    kind: Kind::Step,
                    name: "s".into(),
                    data: vec![0],
                    takes: Some(id),
                };
                let was = was.clone();
                writes.push(async move { was.append(&start(n), record).await });
            }
            let tx = other.transaction().await.unwrap();
            let gives = "UPDATE giong_durable_workflows SET owner = 1000 WHERE key = $1";
            assert_eq!(tx.execute(gives, &[&&*start(0).key]).await.unwrap(), 1);
            let writes = giong::spawn(together(writes));
            let waits = "SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'";
            while pool.query(waits, &[]).await.unwrap().is_empty() && !writes.is_finished() {
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(!writes.is_finished(), "{isolation}: it does not wait");
            tx.commit().await.unwrap();
            let written = writes.await.unwrap();
            let written: Vec<bool> = written.iter().map(Result::is_ok).collect();
            assert_eq!(written, &[false, true][..written.len()], "{isolation}");
            let left = was.receive(&start(0).key, "t").await.unwrap();
            assert!(left.is_some(), "{isolation}: it took what is another's");
        }

        // One statement has what it sent before it had to register again, and
        // what it sent after that. The old ones are not stored, and the new
        // ones not without them: their workflows send them again.
        let send = |key: &str, by: Option<&str>| {
            let message = Message {
                to: "a/to".into(),
                topic: "t".into(),
                key: Some(format!("{}{key}", by.map_or("", |_| BY_A_STEP))),
                data: vec![0],
                from: by.map(|by| (by.into(), 1)),
            };
            let was = was.clone();
            giong::spawn(async move { was.send(message).await.map_err(|e| e.code()) })
        };
        let tx = other.transaction().await.unwrap();
        let hold = "LOCK TABLE giong_durable_inbox IN EXCLUSIVE MODE";
        tx.batch_execute(hold).await.unwrap();
        let first = send("7", None);
        giong::time::sleep(Duration::from_millis(20)).await;
        let old = send("8", Some("a/from"));
        giong::yield_now().await;
        was.register(HOUR).await.unwrap();
        let new = send("9", Some("a/from"));
        giong::yield_now().await;
        tx.commit().await.unwrap();
        let sent = [first, old, new].map(|t| async { t.await.unwrap() });
        let refused = Err(crate::Code::DurableConflict);
        assert_eq!(
            together(sent.into()).await,
            [Ok(true), refused, refused],
            "{isolation}"
        );
        let new = send("9", Some("a/from")).await.unwrap();
        assert_eq!(new, Ok(true), "{isolation}");
    };
    giong::block_on(async {
        for isolation in ["read committed", "repeatable read", "serializable"] {
            run(isolation).await;
        }
    });
}

/// A message is received by the record of its workflow that was written, not
/// by one whose place was taken: one that was sent with a key, and one
/// without.
async fn takes_with_its_record_only<J: Store>(j: &J) {
    let record = |seq, takes| Record {
        seq,
        kind: Kind::Step,
        name: "s".into(),
        data: vec![0],
        takes,
    };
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
            from: None,
        };
        assert!(j.send(message(1)).await.unwrap());
        assert!(j.send(message(2)).await.unwrap());
        // The first message there is, received by a record of `of` at 1 that
        // is written with `beside`.
        let take = async |of: &Start, beside: &[(&Start, u32)]| {
            let (id, data) = j.receive(&start.key, "t").await.unwrap().unwrap();
            let mut all = vec![j.append(of, record(1, Some(id)))];
            all.extend(
                beside
                    .iter()
                    .map(|(of, seq)| j.append(of, record(*seq, None))),
            );
            (data[0], together(all).await[0].is_ok())
        };
        // Not by one of a run that was forgotten, whose id is another's by
        // now, whatever comes of it.
        let gone = |n: u128| Start {
            run: n << 64 | run,
            ..start.clone()
        };
        assert_eq!(take(&gone(1), &[]).await.0, 1);
        assert_eq!(take(&gone(2), &[(&gone(2), 2)]).await.0, 1);
        assert_eq!(take(&start, &[]).await, (1, true));
        assert_eq!(take(&start, &[]).await, (2, false));
        // Nor because others are written with it: the next of the workflow,
        // or one of another run at the same place.
        let beside = [(&start, 5), (&gone(3), 1)];
        assert_eq!(take(&start, &beside).await, (2, false));
        assert_eq!(take(&start, &[]).await, (2, false));
        // What was received with a key does not come again under it.
        assert!(j.send(message(1)).await.unwrap());
        let (id, _) = j.receive(&start.key, "t").await.unwrap().unwrap();
        j.append(&start, record(2, Some(id))).await.unwrap();
        let left = j.receive(&start.key, "t").await.unwrap();
        assert_eq!(left.map(|(_, data)| data[0]), once.is_none().then_some(1));
    }
}

/// A finish whose place is taken is refused, alone and among others: another
/// execution of the workflow goes on from what is there.
async fn finishes_at_a_free_place_only<J: Store>(j: &J) {
    let start = |run| Start {
        key: format!("ends/{run}").into(),
        run,
        input: Rc::default(),
    };
    let record = |seq, kind| Record {
        seq,
        kind,
        name: "s".into(),
        data: vec![0],
        takes: None,
    };
    let (one, other) = (start(4), start(5));
    for start in [&one, &other] {
        j.start(start.clone()).await.unwrap();
        j.append(start, record(1, Kind::Step)).await.unwrap();
    }
    j.append(&one, record(1, Kind::Finish)).await.unwrap_err();
    let two = vec![
        j.append(&one, record(1, Kind::Finish)),
        j.append(&other, record(2, Kind::Finish)),
    ];
    let two = together(two).await;
    assert!(two[0].is_err() && two[1].is_ok());
    assert_eq!(j.outcome(&one.key).await.unwrap(), None);
    j.append(&one, record(2, Kind::Finish)).await.unwrap();
    // It ends once, whatever place is free.
    j.append(&one, record(3, Kind::Finish)).await.unwrap_err();
}
