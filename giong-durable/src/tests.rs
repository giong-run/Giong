//! The engine over a journal that fails on demand, loses its lease, or
//! writes and then says it did not.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::sync::Notify;

mod answers;
mod upkeep;

use crate::engine::CLOCK_SET_BY;
use crate::store::{Answer, Key, Lease, Loaded, Message, Record, Start, Store, Tally, Wait};
use crate::value::encoded;
use crate::{Code, Durable, Error, Failure, MemoryJournal, Retry, Run, Started, Status};

/// What happens to a call on the journal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    Works,
    /// Fails, and did nothing.
    Fails,
    /// Did it, and reports a failure: the answer was lost.
    Lies,
}

/// A journal in memory whose calls fare as `fate` says; one that no other
/// process shares unless `SHARED`.
struct Faulty<const SHARED: bool = true> {
    inner: MemoryJournal,
    fate: Rc<dyn Fn(&str) -> Fate>,
    /// The answers to these calls come when they are let go; those named
    /// `before <call>` are not made until then.
    held: Rc<RefCell<HashMap<&'static str, Rc<Notify>>>>,
}

fn faulty(inner: &MemoryJournal, fate: impl Fn(&str) -> Fate + 'static) -> Faulty {
    alone(inner, fate)
}

fn alone<const SHARED: bool>(
    inner: &MemoryJournal,
    fate: impl Fn(&str) -> Fate + 'static,
) -> Faulty<SHARED> {
    Faulty {
        inner: inner.clone(),
        fate: Rc::new(fate),
        held: Rc::default(),
    }
}

impl<const SHARED: bool> Faulty<SHARED> {
    async fn wait_for(&self, what: &str) {
        let held = self.held.borrow().get(what).cloned();
        if let Some(let_go) = held {
            let_go.notified().await;
        }
    }

    async fn go<T>(
        &self,
        what: &str,
        call: impl std::future::Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        // As a real journal, it takes a while.
        giong::yield_now().await;
        let down = || Error::journal(format_args!("{what} was made to fail"));
        self.wait_for(&format!("before {what}")).await;
        match (self.fate)(what) {
            Fate::Works => {
                let answer = call.await;
                self.wait_for(what).await;
                answer
            }
            Fate::Fails => Err(down()),
            Fate::Lies => {
                call.await?;
                Err(down())
            }
        }
    }
}

impl<const S: bool> Store for Faulty<S> {
    const SHARED: bool = S;
    async fn register(&self, length: Duration) -> Result<(), Error> {
        self.go("register", self.inner.register(length)).await
    }
    async fn renew(&self, length: Duration) -> Result<Lease, Error> {
        self.go("renew", self.inner.renew(length)).await
    }
    async fn release(&self) -> Result<(), Error> {
        self.go("release", self.inner.release()).await
    }
    async fn claim(&self, names: &[String], max: usize) -> Result<Vec<Loaded>, Error> {
        self.go("claim", self.inner.claim(names, max)).await
    }
    async fn held(&self) -> Result<Vec<Key>, Error> {
        self.go("held", self.inner.held()).await
    }
    async fn stuck(&self, key: &Key, run: u128, error: &str) -> Result<(), Error> {
        self.go("stuck", self.inner.stuck(key, run, error)).await
    }
    async fn answer(&self, key: &Key) -> Result<Option<Answer>, Error> {
        self.go("answer", self.inner.answer(key)).await
    }
    async fn load(&self, key: &Key) -> Result<Option<Loaded>, Error> {
        self.go("load", self.inner.load(key)).await
    }
    async fn start(&self, start: Start) -> Result<(), Error> {
        self.go("start", self.inner.start(start)).await
    }
    async fn append(&self, start: &Start, record: Record) -> Result<(), Error> {
        self.go("append", self.inner.append(start, record)).await
    }
    async fn start_and_finish(&self, start: Start, finish: Record) -> Result<(), Error> {
        let both = self.inner.start_and_finish(start, finish);
        self.go("start_and_finish", both).await
    }
    async fn input(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        self.go("input", self.inner.input(key)).await
    }
    async fn outcome(&self, key: &Key) -> Result<Option<Vec<u8>>, Error> {
        self.go("outcome", self.inner.outcome(key)).await
    }
    async fn send(&self, message: Message) -> Result<bool, Error> {
        self.go("send", self.inner.send(message)).await
    }
    async fn receive(&self, key: &Key, topic: &str) -> Result<Option<(u64, Vec<u8>)>, Error> {
        self.go("receive", self.inner.receive(key, topic)).await
    }
    async fn news(&self, waits: &[Wait]) -> Result<Vec<Key>, Error> {
        self.go("news", self.inner.news(waits)).await
    }
    async fn forget(&self, older_than: Duration, max: usize) -> Result<u64, Error> {
        self.go("forget", self.inner.forget(older_than, max)).await
    }
    async fn tally(&self, workflow: &str, name: &str) -> Result<Tally, Error> {
        self.go("tally", self.inner.tally(workflow, name)).await
    }
}

const MS: Duration = Duration::from_millis(1);

/// Fails the first call named `what`, as `fate` says.
fn once(what: &'static str, fate: Fate) -> impl Fn(&str) -> Fate {
    let done = Cell::new(false);
    move |call| {
        if call == what && !done.replace(true) {
            fate
        } else {
            Fate::Works
        }
    }
}

async fn double(run: &mut Run<Faulty>, n: u64) -> Result<u64, Failure> {
    let twice = run.step("double", async |_| Ok(n * 2)).await?;
    let more = run.step("add", async |_| Ok(twice + 1)).await?;
    Ok(more)
}

#[test]
fn a_start_whose_answer_was_lost_runs_and_can_be_asked_for_again() {
    giong::block_on(async {
        let journal = faulty(&MemoryJournal::new(), once("start", Fate::Lies));
        let d = Durable::builder(journal)
            .workflow("double", double)
            .open()
            .await
            .unwrap();
        let e = d.start("double", 1, &20u64).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableJournal);
        assert_eq!(d.start("double", 1, &20u64).await.unwrap(), Started::Before);
        assert_eq!(d.call::<_, u64>("double", 1, &20u64).await.unwrap(), 41);
    });
}

#[test]
fn a_start_that_failed_did_not_start_and_can_be_made_again() {
    giong::block_on(async {
        let journal = faulty(&MemoryJournal::new(), once("start", Fate::Fails));
        let d = Durable::builder(journal)
            .workflow("double", double)
            .open()
            .await
            .unwrap();
        d.start("double", 1, &20u64).await.unwrap_err();
        assert_eq!(d.start("double", 1, &20u64).await.unwrap(), Started::Now);
        assert_eq!(d.call::<_, u64>("double", 1, &20u64).await.unwrap(), 41);
    });
}

/// A call of a workflow that records nothing is one write, whatever becomes
/// of the answer, and an id that is there already keeps its output.
#[test]
fn a_call_without_a_step_is_one_write() {
    for (fate, writes) in [(Fate::Works, 1), (Fate::Fails, 2), (Fate::Lies, 1)] {
        giong::block_on(async {
            let calls = Rc::new(RefCell::new(Vec::new()));
            let (seen, fate) = (calls.clone(), once("start_and_finish", fate));
            let journal = faulty(&MemoryJournal::new(), move |call| {
                if ["start", "append", "start_and_finish"].contains(&call) {
                    seen.borrow_mut().push(call.to_owned());
                }
                fate(call)
            });
            let ran = Rc::new(Cell::new(0));
            let count = ran.clone();
            let d = Durable::builder(journal)
                .workflow("w", async move |_: &mut Run<Faulty>, n: u64| {
                    count.set(count.get() + 1);
                    Ok(n + count.get())
                })
                .open()
                .await
                .unwrap();
            let first = d.call::<_, u64>("w", 1, &10u64).await.unwrap();
            assert_eq!(*calls.borrow(), vec!["start_and_finish"; writes]);
            assert_eq!(d.output::<u64>("w", 1).await.unwrap(), Some(first));
            // Called again, its code runs and is refused: the first stands.
            assert_eq!(d.call::<_, u64>("w", 1, &10u64).await.unwrap(), first);
            let e = d.call::<_, u64>("w", 1, &11u64).await.unwrap_err();
            assert_eq!(e.code(), Code::DurableAlreadyStarted);
            assert_eq!(d.running(), 0);
        });
    }
}

/// A record that was written although the journal said it failed is found
/// again, and one that could not be written is written later: the step does
/// not run a second time.
#[test]
fn a_step_does_not_run_again_because_of_its_record() {
    for fate in [Fate::Lies, Fate::Fails] {
        giong::block_on(async {
            let ran = Rc::new(Cell::new(0));
            let count = ran.clone();
            let journal = faulty(&MemoryJournal::new(), once("append", fate));
            let d = Durable::builder(journal)
                .workflow("w", async move |run: &mut Run<Faulty>, n: u64| {
                    let v = run
                        .step("s", async |_| {
                            count.set(count.get() + 1);
                            Ok(n + 1)
                        })
                        .await;
                    // Whatever the workflow makes of the error, nothing
                    // happens after it.
                    let v = v.unwrap_or(1000);
                    run.step("t", async |_| Ok(v + 1))
                        .await
                        .map_err(Failure::from)
                })
                .open()
                .await
                .unwrap();
            assert_eq!(d.call::<_, u64>("w", 1, &1u64).await.unwrap(), 3);
            assert_eq!(ran.get(), 1, "{fate:?}");
        });
    }
}

/// While the lease is in doubt no step begins, nor an attempt at one; when it
/// is confirmed, the same execution goes on.
#[test]
fn steps_wait_while_the_lease_is_in_doubt() {
    giong::block_on(async {
        let down = Rc::new(Cell::new(false));
        let is_down = down.clone();
        let journal = faulty(&MemoryJournal::new(), move |call| {
            if call == "renew" && is_down.get() {
                Fate::Fails
            } else {
                Fate::Works
            }
        });
        let began = Rc::new(Cell::new(0));
        let tried = Rc::new(Cell::new(0));
        let (count, attempts) = (began.clone(), tried.clone());
        let d = Durable::builder(journal)
            .workflow("w", async move |run: &mut Run<Faulty>, _: ()| {
                for i in 0..1000 {
                    run.step(&format!("s{i}"), async |_| {
                        count.set(count.get() + 1);
                        Ok(())
                    })
                    .await?;
                    giong::time::sleep(5 * MS).await;
                }
                Ok(())
            })
            .workflow("tries", async move |run: &mut Run<Faulty>, _: ()| {
                let often = Retry::new().attempts(u32::MAX).longest_wait(5 * MS);
                let fails = async |_: &str| {
                    attempts.set(attempts.get() + 1);
                    Err::<(), _>(Failure::new("no"))
                };
                Ok(run.step_with("fails", often, fails).await?)
            })
            .lease(150 * MS)
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        d.start("tries", 1, &()).await.unwrap();
        let both = || (began.get(), tried.get());
        giong::time::sleep(100 * MS).await;
        down.set(true);
        giong::time::sleep(300 * MS).await;
        let stopped = both();
        giong::time::sleep(100 * MS).await;
        assert_eq!(both(), stopped, "none begins without a lease");
        assert!(stopped.0 > 0 && stopped.1 > 0);
        // Nobody took it over: the lease is renewed, and the run goes on
        // where it was.
        down.set(false);
        let go_on = async || began.get() > stopped.0 && tried.get() > stopped.1;
        answers::until("they go on", go_on).await;
        assert_eq!(d.running(), 2);
    });
}

/// A worker that lost its lease stops its workflows; the one that took them
/// over finishes them, and the callers of the first get the output.
#[test]
fn a_worker_that_lost_its_lease_leaves_its_workflows_to_the_other() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let down = Rc::new(Cell::new(false));
        let is_down = down.clone();
        let a = faulty(&memory, move |call| {
            if call == "renew" && is_down.get() {
                Fate::Fails
            } else {
                Fate::Works
            }
        });
        let log: Rc<RefCell<Vec<(char, u32)>>> = Rc::default();
        let open = async |journal: Faulty, who: char| {
            let log = log.clone();
            Durable::builder(journal)
                .workflow("w", async move |run: &mut Run<Faulty>, _: ()| {
                    for i in 0..100u32 {
                        let log = log.clone();
                        run.step(&format!("s{i}"), async |_| {
                            log.borrow_mut().push((who, i));
                            Ok(())
                        })
                        .await?;
                        giong::time::sleep(20 * MS).await;
                    }
                    Ok(7u32)
                })
                // Not lost where the machine only stands still for a moment.
                .lease(1000 * MS)
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let first = open(a, 'a').await;
        let caller = {
            let first = first.clone();
            giong::spawn(async move { first.call::<_, u32>("w", 1, &()).await })
        };
        giong::time::sleep(50 * MS).await;
        let second = open(faulty(&memory, |_| Fate::Works), 'b').await;
        down.set(true);
        let start = Instant::now();
        while second.running() == 0 {
            assert!(start.elapsed() < Duration::from_secs(20), "left behind");
            giong::time::sleep(5 * MS).await;
        }
        down.set(false);
        let out = giong::time::timeout(20_000 * MS, caller).await.unwrap();
        assert_eq!(out.unwrap().unwrap(), 7);
        let log = log.borrow();
        let by_a = log.iter().take_while(|(who, _)| *who == 'a').count() as u32;
        let from = 100 - (log.len() as u32 - by_a);
        // The machine may stand still between a step and its record: that
        // step alone runs again.
        assert!(by_a > 0 && (from == by_a || from + 1 == by_a), "{log:?}");
        let ran = (0..by_a).map(|i| ('a', i));
        let all: Vec<_> = ran.chain((from..100).map(|i| ('b', i))).collect();
        assert_eq!(*log, all);
        assert_eq!(second.running() + first.running(), 0);
    });
}

/// A message is received by the worker that has the workflow. One that lost
/// it and does not know yet may hear of the message first: if it took it, the
/// one that waits for it now would wait until its time is over.
#[test]
fn a_worker_that_lost_a_workflow_takes_none_of_its_messages() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let open = async |journal: Faulty| {
            Durable::builder(journal)
                .workflow("w", async |run: &mut Run<Faulty>, _: ()| {
                    let got: Option<u32> = run.recv("t", Duration::from_secs(3600)).await?;
                    Ok(got)
                })
                .lease(300 * MS)
                .poll(5 * MS)
                .open()
                .await
                .unwrap()
        };
        let down = Rc::new(Cell::new(false));
        let is_down = down.clone();
        let taken = Rc::new(Cell::new(0));
        let takes = taken.clone();
        let first = open(faulty(&memory, move |call| match call {
            "renew" if is_down.get() => Fate::Fails,
            "append" => {
                takes.set(takes.get() + 1);
                Fate::Works
            }
            _ => Fate::Works,
        }))
        .await;
        first.start("w", 1, &()).await.unwrap();
        answers::until("it waits", async || taken.get() == 1).await;

        let journal = faulty(&memory, |_| Fate::Works);
        let held = journal.held.clone();
        let second = open(journal).await;
        down.set(true);
        answers::until("the other has it", async || second.running() == 1).await;
        // The one that has it now looks only after the first did.
        let look = answers::hold(&held, "before receive");
        let message = Message {
            to: "w/1".into(),
            topic: "t".into(),
            key: None,
            data: encoded(&7u32).unwrap(),
            from: None,
        };
        assert!(memory.send(message).await.unwrap());
        answers::until("the first tries", async || taken.get() == 2).await;
        look();
        let call = second.call::<_, Option<u32>>("w", 1, &());
        let got = giong::time::timeout(5000 * MS, call).await;
        let got = got.expect("it waits for a message that is gone");
        assert_eq!(got.unwrap(), Some(7));
        down.set(false);
        answers::until("the first lets go", async || first.running() == 0).await;
    });
}

/// A worker with the workflow `from`, which sends `to` a message and returns
/// whether that was there to get it.
async fn sender(journal: Faulty) -> Durable<Faulty> {
    Durable::builder(journal)
        .workflow("from", async |run: &mut Run<Faulty>, _: ()| {
            match run.send("to", 1, "t", &7u32).await {
                Err(e) if e.code() == Code::DurableNotRunning => Ok(false),
                sent => Ok(sent.map(|()| true)?),
            }
        })
        .workflow("to", async |run: &mut Run<Faulty>, _: ()| {
            let got: Option<u32> = run.recv("t", Duration::from_secs(3600)).await?;
            Ok(got)
        })
        .lease(300 * MS)
        .poll(5 * MS)
        .open()
        .await
        .unwrap()
}

/// Two workers have a workflow for a while, and each sends its message. The
/// message comes if the workflow recorded that it was sent, and only then:
/// here the first one's is late, when the second one recorded that nobody was
/// there to get it.
#[test]
fn a_message_that_was_recorded_as_not_sent_does_not_come() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let (down, sent) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
        let (is_down, sends) = (down.clone(), sent.clone());
        let journal = faulty(&memory, move |call| {
            sends.set(sends.get() + u32::from(call == "send"));
            match call {
                "renew" if is_down.get() => Fate::Fails,
                _ => Fate::Works,
            }
        });
        let held = journal.held.clone();
        let late = answers::hold(&held, "before send");
        let first = sender(journal).await;
        first.start("from", 1, &()).await.unwrap();
        answers::is_held(&held, "before send").await;
        let second = sender(faulty(&memory, |_| Fate::Works)).await;
        down.set(true);
        let call = second.call::<_, bool>("from", 1, &());
        assert!(!call.await.unwrap());

        // Now somebody is there.
        second.start("to", 1, &()).await.unwrap();
        assert_eq!(sent.get(), 0);
        late();
        answers::until("the first sends", async || sent.get() == 1).await;
        giong::time::sleep(20 * MS).await;
        assert_eq!(memory.receive(&"to/1".into(), "t").await.unwrap(), None);
        let status = second.status("to", 1).await.unwrap();
        assert_eq!(status, Some(Status::Running));
        down.set(false);
    });
}

/// And here the first one learned that nobody was there, and comes to record
/// it when the second one has sent the message.
#[test]
fn a_message_that_comes_is_recorded_as_sent() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let (down, recorded) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
        let (is_down, records) = (down.clone(), recorded.clone());
        let journal = faulty(&memory, move |call| {
            records.set(records.get() + u32::from(call == "append"));
            match call {
                "renew" if is_down.get() => Fate::Fails,
                _ => Fate::Works,
            }
        });
        let held = journal.held.clone();
        let answer = answers::hold(&held, "send");
        let first = sender(journal).await;
        first.start("from", 1, &()).await.unwrap();
        answers::is_held(&held, "send").await;

        let journal = faulty(&memory, |_| Fate::Works);
        let held = journal.held.clone();
        let second = sender(journal).await;
        second.start("to", 1, &()).await.unwrap();
        answers::until("it waits", async || second.running() == 1).await;
        giong::time::sleep(20 * MS).await;
        // That of the message, and the one that `to` received it.
        let record = answers::hold(&held, "before append");
        down.set(true);
        answers::is_held(&held, "before append").await;
        let there = async || memory.receive(&"to/1".into(), "t").await.unwrap().is_some();
        answers::until("the second sends", there).await;
        answer();
        answers::until("the first records", async || recorded.get() == 1).await;
        giong::time::sleep(20 * MS).await;
        record();
        let call = second.call::<_, bool>("from", 1, &());
        assert!(call.await.unwrap());
        let call = second.call::<_, Option<u32>>("to", 1, &());
        assert_eq!(call.await.unwrap(), Some(7));
        down.set(false);
    });
}

/// A workflow that is asked for while it is being claimed runs once: what
/// the claim (or the question) read of it before it ran is not where it
/// stands when the answer comes.
#[test]
fn what_was_read_before_a_workflow_ran_is_not_run_from() {
    for late in ["claim", "load"] {
        giong::block_on(async {
            let memory = MemoryJournal::new();
            let ran = Rc::new(Cell::new(0));
            let open = async |journal: Faulty, crash: bool| {
                let ran = ran.clone();
                Durable::builder(journal)
                    .workflow("w", async move |run: &mut Run<Faulty>, _: ()| {
                        run.step("a", async |_| Ok(())).await?;
                        run.step("b", async |_| {
                            if crash {
                                std::future::pending::<()>().await;
                            }
                            ran.set(ran.get() + 1);
                            Ok(())
                        })
                        .await?;
                        Ok(())
                    })
                    .lease(answers::LONG_LEASE)
                    .poll(10 * MS)
                    .open()
                    .await
                    .unwrap()
            };
            let first = open(faulty(&memory, |_| Fate::Works), true).await;
            first.start("w", 1, &()).await.unwrap();
            giong::time::sleep(10 * MS).await;

            let journal = faulty(&memory, |_| Fate::Works);
            let held = journal.held.clone();
            let (claim, load) = (Rc::new(Notify::new()), Rc::new(Notify::new()));
            let second = open(journal, false).await;
            held.borrow_mut().insert("claim", claim.clone());
            held.borrow_mut().insert("load", load.clone());
            // The next claim takes it over, and its answer is held.
            first.shutdown(Duration::ZERO).await.unwrap();
            giong::time::sleep(100 * MS).await;
            assert_eq!((ran.get(), second.running()), (0, 0));
            // So the call finds it started, and this worker's.
            let call = {
                let second = second.clone();
                giong::spawn(async move { second.call::<_, ()>("w", 1, &()).await })
            };
            giong::time::sleep(30 * MS).await;
            assert_eq!(ran.get(), 0);
            held.borrow_mut().clear();
            let (soon, later) = match late {
                "claim" => (&load, &claim),
                _ => (&claim, &load),
            };
            soon.notify_waiters();
            call.await.unwrap().unwrap();
            assert_eq!(ran.get(), 1);
            later.notify_waiters();
            giong::time::sleep(50 * MS).await;
            assert_eq!(ran.get(), 1, "run again from what the {late} read");
            assert_eq!(second.running(), 0);
        });
    }
}

/// Nobody else goes on with the workflows of a journal that is not shared:
/// they are claimed until it works.
#[test]
fn a_claim_that_fails_is_made_again() {
    const N: usize = 200;
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let open = async |journal: Faulty<false>| {
            Durable::builder(journal)
                .workflow("w", async |run: &mut Run<Faulty<false>>, _: ()| {
                    let _: Option<u32> = run.recv("never", Duration::from_secs(3600)).await?;
                    Ok(())
                })
                .open()
                .await
                .unwrap()
        };
        let first = open(alone(&memory, |_| Fate::Works)).await;
        for id in 0..N {
            first.start("w", id, &()).await.unwrap();
        }
        first.shutdown(Duration::ZERO).await.unwrap();
        // The first claim is made by `open`, which would say so.
        let claims = Cell::new(0);
        let second = open(alone(&memory, move |call| {
            claims.set(claims.get() + u32::from(call == "claim"));
            if call == "claim" && [2, 3, 5].contains(&claims.get()) {
                Fate::Fails
            } else {
                Fate::Works
            }
        }))
        .await;
        let start = Instant::now();
        while second.running() < N {
            assert!(start.elapsed() < Duration::from_secs(20), "left behind");
            giong::time::sleep(5 * MS).await;
        }
    });
}

/// What a claim took under a lease that is lost by the time its answer comes
/// is another worker's, and is not run here.
#[test]
fn what_was_claimed_under_a_lost_lease_is_not_run() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let ran = Rc::new(RefCell::new(Vec::new()));
        let open = async |journal: Faulty, who: char| {
            let ran = ran.clone();
            Durable::builder(journal)
                .workflow("w", async move |_: &mut Run<Faulty>, _: ()| {
                    ran.borrow_mut().push(who);
                    std::future::pending::<Result<(), Failure>>().await
                })
                .lease(match who {
                    'b' => 1000 * MS,
                    _ => answers::LONG_LEASE,
                })
                .poll(10 * MS)
                .open()
                .await
                .unwrap()
        };
        let first = open(faulty(&memory, |_| Fate::Works), 'a').await;
        first.start("w", 1, &()).await.unwrap();

        let down = Rc::new(Cell::new(false));
        let is_down = down.clone();
        let journal = faulty(&memory, move |call| match call {
            "renew" if is_down.get() => Fate::Fails,
            _ => Fate::Works,
        });
        let held = journal.held.clone();
        let claim = Rc::new(Notify::new());
        let second = open(journal, 'b').await;
        held.borrow_mut().insert("claim", claim.clone());
        // The second claims it, and does not hear so before its lease ends
        // and the third has it.
        first.shutdown(Duration::ZERO).await.unwrap();
        while memory.owner_of("w/1") != Some(2) {
            giong::time::sleep(5 * MS).await;
        }
        down.set(true);
        let third = open(faulty(&memory, |_| Fate::Works), 'c').await;
        while third.running() == 0 {
            giong::time::sleep(5 * MS).await;
        }
        down.set(false);
        while memory.owners() < 4 {
            giong::time::sleep(5 * MS).await;
        }
        held.borrow_mut().clear();
        claim.notify_waiters();
        giong::time::sleep(50 * MS).await;
        assert_eq!(*ran.borrow(), ['a', 'c']);
        assert_eq!((second.running(), third.running()), (0, 1));
    });
}

/// A workflow that waits does not ask its journal over and over: not while
/// others finish, nor because of a message it does not wait for.
#[test]
fn a_wait_looks_when_there_is_news_of_it() {
    giong::block_on(async {
        let looks = Rc::new(Cell::new(0));
        let count = looks.clone();
        let journal = faulty(&MemoryJournal::new(), move |call| {
            count.set(count.get() + u32::from(call == "receive"));
            Fate::Works
        });
        let d = Durable::builder(journal)
            .workflow("wait", async |run: &mut Run<Faulty>, _: ()| {
                let got: Option<u64> = run.recv("this", Duration::MAX).await?;
                Ok(got.unwrap())
            })
            .workflow("quick", async |_: &mut Run<Faulty>, _: ()| Ok(()))
            .poll(MS)
            .open()
            .await
            .unwrap();
        d.start("wait", 1, &()).await.unwrap();
        d.send("wait", 1, "another", &1u64).await.unwrap();
        for id in 0..200 {
            d.call::<_, ()>("quick", id, &()).await.unwrap();
        }
        // As it began, when the message came, and when another engine of
        // this process shut down, as in the tests that run beside this one.
        assert!((1..100).contains(&looks.get()), "{} times", looks.get());
        d.send("wait", 1, "this", &2u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("wait", 1, &()).await.unwrap(), 2);
    });
}

/// The wall clock is right again when this is dropped.
struct SetBack;

impl Drop for SetBack {
    fn drop(&mut self) {
        CLOCK_SET_BY.set(0);
    }
}

/// A sleep that a workflow went on from is over, also when the clock was set
/// back since.
#[test]
fn a_sleep_that_was_over_is_not_slept_again() {
    let _back = SetBack;
    let memory = MemoryJournal::new();
    for again in [false, true] {
        giong::block_on(async {
            let d = answers::quick(faulty(&memory, answers::works))
                .workflow("w", async move |run: &mut Run<Faulty>, _: ()| {
                    run.sleep("nap", MS).await?;
                    run.step("after it", async |_| Ok(())).await?;
                    if !again {
                        std::future::pending::<()>().await;
                    }
                    Ok(())
                })
                .open()
                .await
                .unwrap();
            if again {
                CLOCK_SET_BY.set(-3_600_000);
                let done = d.call::<_, ()>("w", 1, &());
                let done = giong::time::timeout(10_000 * MS, done).await;
                return done.expect("it sleeps on").unwrap();
            }
            d.start("w", 1, &()).await.unwrap();
            answers::until("it goes on", async || memory.steps("w", "1") == 2).await;
            d.shutdown(Duration::ZERO).await.unwrap();
        });
    }
}

/// The wall clock says when a wait ends, and it may be set while one lasts.
#[test]
fn a_wait_follows_a_clock_that_is_set() {
    let _back = SetBack;
    giong::block_on(async {
        for what in ["sleep", "recv"] {
            CLOCK_SET_BY.set(0);
            let d = Durable::builder(MemoryJournal::new())
                .workflow("w", async move |run: &mut Run<MemoryJournal>, _: ()| {
                    if what == "sleep" {
                        run.sleep("nap", 1000 * MS).await?;
                    } else {
                        let none: Option<u32> = run.recv("never", 1000 * MS).await?;
                        assert_eq!(none, None);
                    }
                    Ok(())
                })
                .open()
                .await
                .unwrap();
            let start = Instant::now();
            d.start("w", 1, &()).await.unwrap();
            giong::time::sleep(30 * MS).await;
            CLOCK_SET_BY.set(-300);
            d.call::<_, ()>("w", 1, &()).await.unwrap();
            let took = start.elapsed();
            assert!(took >= 1299 * MS, "{what} ended after {took:?}");
        }
    });
    // A clock set forward is noticed within a minute.
    let far = crate::engine::time_after(Duration::from_secs(86_400));
    assert_eq!(
        crate::engine::left_until(far),
        Some(Duration::from_secs(60))
    );
    CLOCK_SET_BY.set(86_400_001);
    assert_eq!(crate::engine::left_until(far), None);
    // No wait is shorter than asked for.
    for nanos in [1, 999_999, 1_000_000, 1_000_001] {
        let asked = Duration::from_nanos(nanos);
        let before = std::time::SystemTime::now();
        CLOCK_SET_BY.set(0);
        let until = Duration::from_millis(crate::engine::time_after(asked));
        let since = before.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert!(until >= since + asked, "{asked:?}");
    }
    assert_eq!(crate::engine::time_after(Duration::MAX), u64::MAX);
    // And one for no time at all is over.
    for _ in 0..20 {
        let now = crate::engine::time_after(Duration::ZERO);
        assert_eq!(crate::engine::left_until(now), None);
    }
}

/// A message that is stored while its receiver is being told that there is
/// none is looked for again.
#[test]
fn news_that_comes_during_a_look_is_not_missed() {
    // Its own, because all workers of a process tell each other by the key.
    const NAME: &str = "looks-again";
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let journal = alone::<false>(&memory, |_| Fate::Works);
        let held = journal.held.clone();
        let look = Rc::new(Notify::new());
        held.borrow_mut().insert("receive", look.clone());
        let d = Durable::builder(journal)
            .workflow(NAME, async |run: &mut Run<Faulty<false>>, _: ()| {
                Ok(run.recv::<u32>("t", Duration::from_secs(3600)).await?)
            })
            .open()
            .await
            .unwrap();
        d.start(NAME, 1, &()).await.unwrap();
        // It has looked, there was none, and it does not know so yet.
        giong::time::sleep(30 * MS).await;
        d.send(NAME, 1, "t", &5u32).await.unwrap();
        held.borrow_mut().clear();
        look.notify_waiters();
        let got = d.call::<_, Option<u32>>(NAME, 1, &());
        let got = giong::time::timeout(5000 * MS, got).await;
        assert_eq!(got.expect("waits on").unwrap(), Some(5));
    });
}

/// A call that waits for another worker's workflow does not wait for ever
/// once this worker is shut down.
#[test]
fn a_call_for_another_workers_workflow_ends_with_this_worker() {
    // Its own, because all workers of a process tell each other by the key.
    const NAME: &str = "another-workers";
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let open = async || {
            Durable::builder(faulty(&memory, |_| Fate::Works))
                .workflow(NAME, async |_: &mut Run<Faulty>, _: ()| {
                    std::future::pending::<()>().await;
                    Ok(())
                })
                .open()
                .await
                .unwrap()
        };
        let (first, second) = (open().await, open().await);
        first.start(NAME, 1, &()).await.unwrap();
        let call = {
            let second = second.clone();
            giong::spawn(async move { second.call::<_, ()>(NAME, 1, &()).await })
        };
        giong::time::sleep(30 * MS).await;
        second.shutdown(Duration::ZERO).await.unwrap();
        let ended = giong::time::timeout(5000 * MS, call).await.unwrap();
        assert_eq!(ended.unwrap().unwrap_err().code(), Code::DurableClosed);
    });
}

/// A handle that outlives its runtime is answered, and does not wait for
/// tasks that are gone.
#[test]
fn an_engine_whose_runtime_ended_says_so() {
    let d = giong::block_on(async {
        let d = Durable::builder(MemoryJournal::new())
            .workflow("double", async |_: &mut Run<MemoryJournal>, n: u64| {
                if n == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(n * 2)
            })
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, u64>("double", 1, &1u64).await.unwrap(), 2);
        d.start("double", 2, &0u64).await.unwrap();
        d
    });
    giong::block_on(async {
        let closed = |e: Error| assert_eq!(e.code(), Code::DurableClosed, "{e}");
        giong::time::timeout(5000 * MS, async {
            closed(d.start("double", 3, &3u64).await.unwrap_err());
            closed(d.call::<_, u64>("double", 2, &0u64).await.unwrap_err());
            closed(d.send("double", 2, "t", &1u64).await.unwrap_err());
            closed(d.forget(Duration::ZERO).await.unwrap_err());
            assert_eq!(d.output::<u64>("double", 1).await.unwrap(), Some(2));
        })
        .await
        .expect("it waits for tasks that are gone");
        assert_eq!(d.running(), 0);
    });
}

/// Code that was rolled back does not go on with a workflow that follows a
/// version it does not know.
#[test]
fn a_workflow_waits_for_code_that_knows_its_version() {
    let memory = MemoryJournal::new();
    for (latest, crash) in [(2, true), (1, false), (2, false)] {
        giong::block_on(async {
            let d = Durable::builder(memory.clone())
                .workflow("w", async move |run: &mut Run<MemoryJournal>, _: ()| {
                    let v = run.version("tax", latest).await?;
                    if crash {
                        std::future::pending::<()>().await;
                    }
                    Ok(v)
                })
                .lease(30 * MS)
                .open()
                .await
                .unwrap();
            if crash {
                d.start("w", 1, &()).await.unwrap();
                giong::time::sleep(20 * MS).await;
                return;
            }
            // The last one's lease has to run out first.
            giong::time::sleep(80 * MS).await;
            let out = d.call::<_, u32>("w", 1, &()).await;
            if latest == 2 {
                assert_eq!(out.unwrap(), 2);
            } else {
                let e = out.unwrap_err();
                assert_eq!(e.code(), Code::DurableDivergence);
                assert!(e.message().contains("version 2 of \"tax\""), "{e}");
                assert_eq!(d.stuck().len(), 1);
            }
            d.shutdown(Duration::ZERO).await.unwrap();
        });
    }
}

/// A step that was under way when new code came, with steps before it that
/// the old code did not have, has the key it had; so has a message.
#[test]
fn a_step_under_way_keeps_its_key_through_a_deploy() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let keys = Rc::new(RefCell::new(Vec::new()));
        for deployed in [false, true] {
            // Nothing is recorded any more once the old code is in the step
            // that the new code finishes.
            let cut = Rc::new(Cell::new(false));
            let is_cut = cut.clone();
            let journal = faulty(&memory, move |call| match call {
                "append" if is_cut.get() => Fate::Fails,
                _ => Fate::Works,
            });
            let keys = keys.clone();
            let d = Durable::builder(journal)
                .workflow("to", async |run: &mut Run<Faulty>, _: ()| {
                    let wait = Duration::from_secs(3600);
                    let first: Option<u32> = run.recv("paid", wait).await?;
                    let second: Option<u32> = run.recv("paid", 300 * MS).await?;
                    Ok((first, second))
                })
                .workflow("w", async move |run: &mut Run<Faulty>, message: bool| {
                    run.step("reserve", async |_| Ok(())).await?;
                    if deployed && run.version("fraud", 1).await? >= 1 {
                        run.step("fraud check", async |_| Ok(())).await?;
                    }
                    cut.set(!deployed);
                    if message {
                        run.send("to", 1, "paid", &7u32).await?;
                    }
                    for n in 0..2 {
                        let charge = run.step("charge", async |key| {
                            keys.borrow_mut().push((n, key.to_owned()));
                            Ok(())
                        });
                        charge.await?;
                    }
                    Ok(())
                })
                .lease(100 * MS)
                .poll(5 * MS)
                .open()
                .await
                .unwrap();
            if deployed {
                for (id, message) in [(1, false), (2, true)] {
                    d.call::<_, ()>("w", id, &message).await.unwrap();
                }
                let got = d.call::<_, (Option<u32>, Option<u32>)>("to", 1, &()).await;
                assert_eq!(got.unwrap(), (Some(7), None));
            } else {
                d.start("to", 1, &()).await.unwrap();
                giong::time::sleep(20 * MS).await;
                for (id, message) in [(1, false), (2, true)] {
                    d.start("w", id, &message).await.unwrap();
                }
                giong::time::sleep(50 * MS).await;
                d.shutdown(Duration::ZERO).await.unwrap();
            }
        }
        let keys = keys.borrow();
        let first: Vec<&String> = keys.iter().filter(|k| k.0 == 0).map(|k| &k.1).collect();
        assert!(first.len() > 2, "{keys:?}");
        let mut all: Vec<&String> = keys.iter().map(|k| &k.1).collect();
        all.sort();
        all.dedup();
        assert_eq!(
            all.len(),
            4,
            "two charges in each of two workflows: {keys:?}"
        );
    });
}

/// A small generator, so that a failure is found again by its seed.
pub(crate) fn random(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    move |n| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    }
}

/// The seeds of a test of many: `few` of them, or those that
/// `GIONG_DURABLE_SEEDS=<first>,<count>` names.
pub(crate) fn seeds(few: u64) -> std::ops::Range<u64> {
    let (first, count) = match std::env::var("GIONG_DURABLE_SEEDS") {
        Ok(s) => {
            let (first, count) = s.split_once(',').expect("<first seed>,<count>");
            (first.parse().unwrap(), count.parse().unwrap())
        }
        Err(_) => (0, few),
    };
    first..first + count
}

/// Every call on the journal fails now and then, before or after it took
/// effect, on three workers of which some lose their lease or are shut down:
/// still every workflow finishes, with the output its steps make, the
/// messages between them arrive once, and no recorded step runs again.
#[test]
fn random_faults_lose_nothing_and_repeat_nothing_recorded() {
    for seed in seeds(20) {
        giong::block_on(async move {
            let run = one_random_history(seed);
            giong::time::timeout(Duration::from_secs(30), run)
                .await
                .unwrap_or_else(|_| panic!("seed {seed} did not finish"));
        });
    }
}

const WORKFLOWS: u64 = 12;
/// How long the calls of a history fail. An engine waits twice as long after
/// each failure in a row, up to 10 s, so that with bad luck alone a history
/// could last for minutes. In this time no wait begins that is longer than
/// 3.2 s, so that one which does not finish well within its limit hangs.
const FAULTS_LAST: Duration = Duration::from_secs(5);

async fn one_random_history(seed: u64) {
    let memory = MemoryJournal::new();
    let calm = Rc::new(Cell::new(false));
    let began = Instant::now();
    // What each step returned: once one of its values was used by a later
    // step, it must stay the same. And its key.
    let seen: Rc<RefCell<HashMap<(u64, u32), u64>>> = Rc::default();
    let keys: Rc<RefCell<HashMap<(u64, u32), String>>> = Rc::default();
    let mut engines = Vec::new();
    let mut rng = random(seed + 1);
    for worker in 0..3u64 {
        let calm = calm.clone();
        let open = Rc::new(Cell::new(false));
        let is_open = open.clone();
        let rng = RefCell::new(random(seed * 31 + worker + 7));
        let journal = faulty(&memory, move |call| {
            if calm.get() || began.elapsed() > FAULTS_LAST {
                return Fate::Works;
            }
            // `open` says when it cannot register, or claim.
            if !is_open.get() && ["register", "claim"].contains(&call) {
                return Fate::Works;
            }
            match rng.borrow_mut()(20) {
                0 => Fate::Fails,
                1 => Fate::Lies,
                _ => Fate::Works,
            }
        });
        let (seen, keys) = (seen.clone(), keys.clone());
        let draws = Rc::new(RefCell::new(random(seed * 77 + worker + 3)));
        let at_once = RefCell::new(random(seed * 57 + worker + 5));
        let d = Durable::builder(journal)
            .workflow("w", async move |run: &mut Run<Faulty>, n: u64| {
                let mut v = n;
                for s in 0..4u32 {
                    let given = run
                        .step_with(
                            &format!("s{s}"),
                            Retry::new().attempts(50).first_wait(MS),
                            async |key| {
                                let before = keys.borrow_mut().insert((n, s), key.to_owned());
                                assert!(before.is_none_or(|b| b == key), "another key");
                                let draw = draws.borrow_mut()(1000);
                                giong::time::sleep(MS * (draw % 4) as u32).await;
                                if draw % 7 == 0 {
                                    return Err(Failure::new("now and then"));
                                }
                                Ok(draw + 1)
                            },
                        )
                        .await?;
                    let before = seen.borrow_mut().insert((n, s), given);
                    assert!(before.is_none_or(|b| b == given), "a recorded step changed");
                    v += given;
                }
                if n % 2 == 1 {
                    // To its neighbour, which waits for it.
                    run.send("w", n - 1, "sum", &v).await?;
                } else if n + 1 < WORKFLOWS {
                    // Longer than the limit: a lost message is a hang.
                    let got: Option<u64> = run.recv("sum", Duration::from_secs(3600)).await?;
                    assert!(got.is_some(), "the neighbour's message is lost");
                    let again: Option<u64> = run.recv("sum", MS).await?;
                    assert_eq!(again, None, "received twice");
                }
                Ok(v)
            })
            // Without a step, its start and its end are one write.
            .workflow("at once", async move |_: &mut Run<Faulty>, _: u64| {
                Ok(at_once.borrow_mut()(1 << 40))
            })
            .lease(100 * MS)
            .poll(10 * MS)
            .open()
            .await
            .unwrap();
        open.set(true);
        engines.push(d);
    }
    // Even ones first: their neighbours send to them, and must find them.
    let order = (0..WORKFLOWS).step_by(2).chain((1..WORKFLOWS).step_by(2));
    for n in order {
        let d = &engines[rng(3) as usize];
        while d.start("w", n, &n).await.is_err() {
            giong::time::sleep(MS).await;
        }
    }
    let leaves = rng(3) as usize;
    giong::time::sleep(MS * rng(20) as u32).await;
    let _ = engines[leaves].shutdown(MS * rng(5) as u32).await;
    let asks = &engines[(leaves + 1) % 3];
    for n in 0..WORKFLOWS {
        // Of two workers at once: both hear what the first one recorded.
        let ask = |d: &Durable<Faulty>| {
            let d = d.clone();
            giong::spawn(async move {
                loop {
                    match d.call::<_, u64>("at once", n, &n).await {
                        Ok(v) => return v,
                        Err(e) => assert_eq!(e.code(), Code::DurableJournal, "seed {seed}: {e}"),
                    }
                }
            })
        };
        let (one, two) = (ask(asks), ask(&engines[(leaves + 2) % 3]));
        let (one, two) = (one.await.unwrap(), two.await.unwrap());
        assert_eq!(one, two, "seed {seed}: {n} ran twice");
    }
    let mut outputs = BTreeMap::new();
    for n in 0..WORKFLOWS {
        loop {
            match asks.call::<_, u64>("w", n, &n).await {
                Ok(v) => {
                    outputs.insert(n, v);
                    break;
                }
                Err(e) if e.code() == Code::DurableJournal => {}
                Err(e) => panic!("seed {seed}: {e}"),
            }
        }
    }
    calm.set(true);
    assert_eq!(outputs.len() as u64, WORKFLOWS);
    for d in &engines {
        assert!(d.stuck().is_empty(), "seed {seed}: {:?}", d.stuck());
    }
    for n in 0..WORKFLOWS {
        let steps = memory.steps("w", &n.to_string());
        let expected = if n % 2 == 1 { 5 } else { 8 };
        assert_eq!(steps, expected, "seed {seed}, workflow {n}");
    }
}
