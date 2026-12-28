//! What the engine does besides running workflows (it renews, looks for,
//! forgets and says things), and how long it waits before each: a wrong
//! wait, or one line too many, breaks no workflow, so nothing else would
//! notice.

use super::answers::*;
use super::*;
use crate::engine::SAID;
use crate::store::{name_hash, new_run, Kind};

/// How often something with `text` in it was said on this thread.
fn said(text: &str) -> usize {
    SAID.with_borrow(|all| all.iter().filter(|line| line.contains(text)).count())
}

/// While a call on the journal fails, or gets no answer, workflows wait, or
/// are not taken over or forgotten: that is said on standard error, since
/// nobody else is told, but not over and over.
#[test]
fn a_journal_that_fails_is_said_to_fail() {
    for call in ["append", "claim", "renew", "news", "forget", "no answer"] {
        SAID.take();
        giong::block_on(async {
            let down = Switch::default();
            let journal = faulty(&MemoryJournal::new(), down.fails(call));
            let held = journal.held.clone();
            let d = quick(journal)
                .forget_after(Duration::from_secs(1))
                .workflow("w", async |run: &mut FaultyRun, _: ()| {
                    run.step("a", async |_| Ok(())).await?;
                    Ok(run.recv::<()>("t", Duration::from_secs(3600)).await?)
                })
                .open()
                .await
                .unwrap();
            if call != "append" {
                d.start("w", 1, &()).await.unwrap();
                giong::time::sleep(20 * MS).await;
                assert_eq!(said(""), 0);
            }
            down.on();
            let let_go = (call == "no answer").then(|| hold(&held, "before renew"));
            if call == "append" {
                d.start("w", 1, &()).await.unwrap();
            }
            let line = "the journal fails (1 workflows run here): GIONG-E0700";
            until(call, async || said(line) > 0).await;
            giong::time::sleep(500 * MS).await;
            assert_eq!(said(""), 1, "{call}");
            down.off();
            if let Some(let_go) = let_go {
                let_go();
            }
        });
    }
}

/// So is a step that keeps failing, while it is tried again, and why a
/// workflow is stuck.
#[test]
fn what_a_workflow_waits_for_is_said() {
    SAID.take();
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("w", async |run: &mut FaultyRun, fails: u32| {
                let mut tries = 0;
                let quick = Retry::new().first_wait(MS);
                let step = run.step_with("ask", quick, async |_| {
                    tries += 1;
                    match tries > fails {
                        true => Ok(()),
                        false => Err(Failure::new("not yet")),
                    }
                });
                step.await?;
                assert!(giong::try_worker_id().is_none(), "a bug");
                Ok(())
            })
            .open()
            .await
            .unwrap();
        for fails in [2u32, 3, 4] {
            d.start("w", fails, &fails).await.unwrap();
            until("stuck", async || d.stuck().len() == fails as usize - 1).await;
            assert_eq!(said("a bug"), fails as usize - 1);
        }
        let again = "step 1 \"ask\" of workflow w/3 failed 3 times and is tried again: not yet";
        assert_eq!((said(again), said(" times and is tried again")), (1, 1));
    });
}

/// How often each call was made on the journal.
#[derive(Clone, Default)]
struct Calls(Rc<RefCell<BTreeMap<String, usize>>>);

impl Calls {
    /// `fate`, counted.
    fn count(&self, fate: impl Fn(&str) -> Fate + 'static) -> impl Fn(&str) -> Fate + 'static {
        let calls = self.0.clone();
        move |call| {
            *calls.borrow_mut().entry(call.to_owned()).or_default() += 1;
            fate(call)
        }
    }
    fn of(&self, call: &str) -> usize {
        self.0.borrow().get(call).copied().unwrap_or(0)
    }
}

/// Between two looks at the journal there is always some time.
#[test]
fn the_journal_is_not_asked_without_a_pause() {
    giong::block_on(async {
        let calls = Calls::default();
        let d = quick(faulty(&MemoryJournal::new(), calls.count(works)))
            .poll(Duration::ZERO)
            .workflow("w", async |run: &mut FaultyRun, _: ()| {
                Ok(run.recv::<()>("t", 300 * MS).await?)
            })
            .open()
            .await
            .unwrap();
        let start = Instant::now();
        d.call::<_, Option<()>>("w", 1, &()).await.unwrap();
        let most = start.elapsed().as_millis() as usize + 1;
        let looks = calls.of("news");
        assert!((1..=most).contains(&looks), "{looks} looks");
    });
}

/// More workflows than one statement deletes are all forgotten in one go, by
/// hand and in time.
#[test]
fn thousands_of_workflows_are_forgotten() {
    giong::block_on(async {
        for by_hand in [true, false] {
            let memory = MemoryJournal::new();
            memory.register(Duration::from_secs(3600)).await.unwrap();
            for id in 0..2500 {
                let start = Start {
                    key: format!("double/{id}").into(),
                    run: new_run(),
                    input: Rc::default(),
                };
                let finish = Record {
                    seq: 1,
                    kind: Kind::Finish,
                    name: "".into(),
                    data: vec![0],
                    takes: None,
                };
                memory.start(start.clone()).await.unwrap();
                memory.append(&start, finish).await.unwrap();
            }
            let calls = Calls::default();
            let d = quick(faulty(&memory, calls.count(works)));
            let d = d.forget_after(Duration::from_secs(1)).open().await.unwrap();
            if by_hand {
                assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 2500);
                continue;
            }
            until("it forgets", async || calls.of("forget") > 0).await;
            let start = Instant::now();
            until("all are gone", async || calls.of("forget") == 3).await;
            assert!(start.elapsed() < Duration::from_secs(1));
            assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 0);
        }
    });
}

/// What a caller sends once is no message of a workflow's, whatever the
/// caller names it.
#[test]
fn a_senders_key_is_no_steps_key() {
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("sum", async |run: &mut FaultyRun, _: ()| {
                let mut sum = 0;
                for _ in 0..2 {
                    let n = run.recv::<u32>("t", Duration::from_secs(3)).await?;
                    sum += n.unwrap_or(1000);
                }
                Ok(sum)
            })
            .workflow("sends", async |run: &mut FaultyRun, _: ()| {
                run.send("sum", 1, "t", &1u32).await?;
                let step = name_hash("send sum/1 t");
                Ok(format!("step {:032x}-{step:08x}-1", run.start.run))
            })
            .open()
            .await
            .unwrap();
        d.start("sum", 1, &()).await.unwrap();
        let key: String = d.call("sends", 1, &()).await.unwrap();
        for _ in 0..2 {
            d.send_once("sum", 1, "t", &key, &2u32).await.unwrap();
        }
        assert_eq!(d.call::<_, u32>("sum", 1, &()).await.unwrap(), 3);
    });
}

/// What a workflow sends has a key of its run, so it is sent by one that is
/// in the journal: another run of a call that crashed would send it again.
#[test]
fn nothing_is_sent_before_the_start_is_recorded() {
    giong::block_on(async {
        let (calls, down) = (Calls::default(), Switch::default());
        let fate = calls.count(down.fails("start"));
        let d = quick(faulty(&MemoryJournal::new(), fate))
            .workflow("gets", async |run: &mut FaultyRun, _: ()| {
                Ok(run.recv::<u32>("t", Duration::from_secs(3600)).await?)
            })
            .workflow("sends", async |run: &mut FaultyRun, _: ()| {
                Ok(run.send("gets", 1, "t", &1u32).await?)
            })
            .open()
            .await
            .unwrap();
        d.start("gets", 1, &()).await.unwrap();
        down.on();
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, ()>("sends", 1, &()).await })
        };
        until("two tries", async || calls.of("start") >= 3).await;
        assert_eq!(calls.of("send"), 0);
        down.off();
        call.await.unwrap().unwrap();
        let got: Option<u32> = d.call("gets", 1, &()).await.unwrap();
        assert_eq!((got, calls.of("send")), (Some(1), 1));
    });
}

/// Nor does it start another before.
#[test]
fn a_workflow_is_in_the_journal_before_one_that_it_starts() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let there = Rc::new(RefCell::new(Vec::new()));
        let (seen, world) = (there.clone(), memory.clone());
        let d = quick(faulty(&memory, move |call| {
            if call == "start" {
                seen.borrow_mut().push(world.owner_of("starts/1").is_some());
            }
            Fate::Works
        }))
        .workflow("w", async |_: &mut FaultyRun, _: ()| Ok(()))
        .workflow("starts", async |run: &mut FaultyRun, _: ()| {
            Ok(run.start("w", 1, &()).await?)
        })
        .open()
        .await
        .unwrap();
        d.call::<_, ()>("starts", 1, &()).await.unwrap();
        assert_eq!(*there.borrow(), [false, true]);
    });
}

/// A call that panics before it recorded anything has nothing to do with
/// somebody who starts the id with another input at the same moment.
#[test]
fn a_start_does_not_hear_of_another_inputs_failure() {
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("w", async |_: &mut FaultyRun, n: u64| {
                giong::time::sleep(20 * MS).await;
                assert!(n > 0, "n is 0");
                Ok(n)
            })
            .open()
            .await
            .unwrap();
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, u64>("w", 1, &0u64).await })
        };
        giong::time::sleep(5 * MS).await;
        assert_eq!(d.start("w", 1, &5u64).await.unwrap(), Started::Now);
        let e = call.await.unwrap().unwrap_err();
        assert_eq!(e.code(), Code::DurablePanicked);
        assert_eq!(d.call::<_, u64>("w", 1, &5u64).await.unwrap(), 5);
    });
}

/// A start that finds the lease in doubt waits a moment for its renewal,
/// rather than fail, or start what nobody may run.
#[test]
fn a_start_waits_for_a_late_renewal() {
    giong::block_on(async {
        let journal = faulty(&MemoryJournal::new(), works);
        let held = journal.held.clone();
        let d = doubles(journal).await;
        let let_go = hold(&held, "before renew");
        giong::time::sleep(150 * MS).await;
        let start = {
            let d = d.clone();
            giong::spawn(async move { d.start("double", 1, &20u64).await })
        };
        giong::time::sleep(100 * MS).await;
        assert!(!start.is_finished());
        let_go();
        assert_eq!(start.await.unwrap().unwrap(), Started::Now);
    });
}

/// What a worker was stuck with is not its own any more once it lost its
/// lease: another one may know how to go on.
#[test]
fn a_lost_lease_takes_what_is_stuck_with_it() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let down = Switch::default();
        let a = quick(faulty(&memory, down.fails("renew")))
            .workflow("double", async |_: &mut FaultyRun, _: u64| {
                assert!(giong::try_worker_id().is_none(), "a bug");
                Ok(0u64)
            })
            .open()
            .await
            .unwrap();
        a.start("double", 1, &20u64).await.unwrap();
        until("it is stuck", async || a.stuck().len() == 1).await;
        down.on();
        let b = doubles(faulty(&memory, works)).await;
        is_done(&b, "double", 1).await;
        down.off();
        until("a new lease", async || memory.owners() == 3).await;
        giong::time::sleep(5 * MS).await;
        assert_eq!(a.stuck().len(), 0);
    });
}

/// So it does with a workflow whose task has not begun yet: it would run
/// beside the next execution, unknown to the engine.
#[test]
fn a_lost_lease_takes_what_has_not_begun_with_it() {
    giong::block_on(async {
        let calls = Calls::default();
        let journal = faulty(&MemoryJournal::new(), calls.count(works));
        let held = journal.held.clone();
        let d = quick(journal)
            .lease(1500 * MS)
            .workflow("w", async |_: &mut FaultyRun, _: ()| {
                std::future::pending::<()>().await;
                Ok(())
            })
            .open()
            .await
            .unwrap();
        let let_go = hold(&held, "renew");
        d.journal().inner.release().await.unwrap();
        until("it asks", async || calls.of("renew") > 0).await;
        // It hears that the lease is lost in the turn after this one, and
        // comes to the new workflow then.
        let_go();
        let started = d.start("w", 1, &()).await.unwrap();
        assert_eq!((started, d.running()), (Started::Now, 1));
    });
}

/// A lease counts from when it was asked for, not from when the answer came:
/// others count from there too, and take over when it is over.
#[test]
fn a_lease_counts_from_when_it_was_asked_for() {
    const LEASE: Duration = Duration::from_millis(600);
    for late in ["register", "renew"] {
        giong::block_on(async {
            let asked = Rc::new(Cell::new(None));
            let first = asked.clone();
            // The answer to the first of these is late, and there is no
            // other lease after it.
            let journal = faulty(&MemoryJournal::new(), move |call| {
                if call == late && first.get().is_none() {
                    first.set(Some(Instant::now()));
                } else if call == "renew" {
                    return Fate::Fails;
                }
                Fate::Works
            });
            let let_go = hold(&journal.held, late);
            let ran = Switch::default();
            let runs = ran.clone();
            let opening = quick(journal)
                .lease(LEASE)
                .workflow("w", async move |run: &mut FaultyRun, _: ()| {
                    let step = run.step("a", async |_| {
                        runs.on();
                        Ok(())
                    });
                    Ok(step.await?)
                })
                .open();
            let opening = giong::spawn(opening);
            until("asked", async || asked.get().is_some()).await;
            giong::time::sleep(LEASE / 4).await;
            let_go();
            let d = opening.await.unwrap().unwrap();
            let over = asked.get().unwrap() + LEASE + MS;
            giong::time::sleep(over.saturating_duration_since(Instant::now())).await;
            let start = giong::spawn(async move { d.start("w", 1, &()).await });
            giong::time::sleep(30 * MS).await;
            assert!(!ran.is_on(), "{late}");
            drop(start);
        });
    }
}

/// A shutdown waits for a record that could not be written yet, also where
/// the lease is in doubt; and for no more than that.
#[test]
fn a_shutdown_waits_for_a_record_and_no_longer() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let (no_lease, no_disk) = (Switch::default(), Switch::default());
        let renew = no_lease.fails("renew");
        let append = no_disk.next("append", Fate::Fails);
        let gone = no_disk.clone();
        let d = quick(faulty(&memory, move |call| match append(call) {
            Fate::Works => renew(call),
            fails => fails,
        }))
        .workflow("w", async move |run: &mut FaultyRun, _: ()| {
            let step = run.step("long", async |_| {
                until("the disk is gone", async || gone.is_on()).await;
                giong::time::sleep(200 * MS).await;
                Ok(())
            });
            Ok(step.await?)
        })
        .workflow("waits", async |run: &mut FaultyRun, _: ()| {
            Ok(run.recv::<()>("t", Duration::from_secs(3600)).await?)
        })
        .workflow("tries again", async |run: &mut FaultyRun, _: ()| {
            let rarely = Retry::new().first_wait(Duration::from_secs(60));
            let fails = async |_: &str| Err::<(), _>(Failure::new("no"));
            Ok(run.step_with("fails", rarely, fails).await?)
        })
        .open()
        .await
        .unwrap();
        for name in ["w", "waits", "tries again"] {
            d.start(name, 1, &()).await.unwrap();
        }
        giong::time::sleep(50 * MS).await;
        no_lease.on();
        no_disk.on();
        // The record fails, and is to be written once the lease is certain.
        until("it fails", async || !no_disk.is_on()).await;
        giong::time::sleep(200 * MS).await;
        assert_eq!(memory.steps("w", "1"), 0);
        let start = Instant::now();
        d.shutdown(Duration::from_secs(20)).await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(memory.steps("w", "1"), 1);
    });
}

/// It waits for a workflow's start and for its end, too, when they are on
/// their way, and for a record that the engine makes itself.
#[test]
fn a_shutdown_waits_for_a_start_and_a_finish() {
    for what in ["before start", "before start_and_finish", "before append"] {
        giong::block_on(async {
            let memory = MemoryJournal::new();
            let journal = faulty(&memory, works);
            let held = journal.held.clone();
            let d = quick(journal)
                .lease(LONG_LEASE)
                .workflow("w", async |_: &mut FaultyRun, _: ()| Ok(7u64))
                .workflow("asks", async |run: &mut FaultyRun, _: ()| {
                    Ok(run.version("change", 1).await?)
                })
                .open()
                .await
                .unwrap();
            let let_go = hold(&held, what);
            let (asks, ends) = (d.clone(), d.clone());
            let ask = giong::spawn(async move {
                match what {
                    "before start" => asks.start("w", 1, &()).await.map(|_| ()),
                    "before append" => asks.start("asks", 1, &()).await.map(|_| ()),
                    _ => asks.call::<_, u64>("w", 1, &()).await.map(|_| ()),
                }
            });
            is_held(&held, what).await;
            let end = giong::spawn(async move { ends.shutdown(Duration::from_secs(20)).await });
            giong::time::sleep(5 * MS).await;
            assert!(!end.is_finished(), "{what}");
            let_go();
            end.await.unwrap().unwrap();
            ask.await.unwrap().unwrap();
            let recorded = memory.steps("asks", "1");
            assert_eq!(recorded, usize::from(what == "before append"), "{what}");
            assert!(what == "before append" || memory.owner_of("w/1").is_some());
        });
    }
}

/// After its runtime ended there is nothing to shut down: the lease runs out.
#[test]
fn a_shutdown_after_the_runtime_ended_asks_nothing() {
    let calls = Calls::default();
    let journal = faulty(&MemoryJournal::new(), calls.count(works));
    let d = giong::block_on(doubles(journal));
    giong::block_on(d.shutdown(Duration::ZERO)).unwrap();
    assert_eq!(calls.of("release"), 0);
}

/// A shutdown that was dropped can be made again, and one that is done has
/// nothing left to do.
#[test]
fn a_shutdown_is_made_once() {
    giong::block_on(async {
        let calls = Calls::default();
        let journal = faulty(&MemoryJournal::new(), calls.count(works));
        let held = journal.held.clone();
        let d = doubles(journal).await;
        let let_go = hold(&held, "before release");
        let dropped = giong::time::timeout(20 * MS, d.shutdown(Duration::ZERO)).await;
        assert!(dropped.is_err());
        // By two at once: the other waits for the first.
        let again = [(); 2].map(|()| {
            let d = d.clone();
            giong::spawn(async move { d.shutdown(Duration::ZERO).await })
        });
        giong::time::sleep(5 * MS).await;
        let_go();
        for one in again {
            let one = giong::time::timeout(5000 * MS, one).await;
            one.expect("it waits for the dropped one").unwrap().unwrap();
        }
        d.shutdown(Duration::ZERO).await.unwrap();
        assert_eq!(calls.of("release"), 1);
    });
}

/// It ends the workflows that run here, and whoever called one hears of it.
#[test]
fn a_shutdown_ends_what_waits() {
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("waits", async |run: &mut FaultyRun, _: ()| {
                Ok(run.recv::<()>("t", Duration::from_secs(3600)).await?)
            })
            .open()
            .await
            .unwrap();
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, Option<()>>("waits", 1, &()).await })
        };
        giong::time::sleep(50 * MS).await;
        d.shutdown(Duration::ZERO).await.unwrap();
        let answer = giong::time::timeout(Duration::from_secs(20), call).await;
        let e = answer.expect("it waits on").unwrap().unwrap_err();
        assert_eq!(e.code(), Code::DurableClosed, "{e}");
    });
}

/// A call for a workflow of another process hears from the journal that it is
/// stuck there: nobody else can tell it.
#[test]
fn a_call_hears_from_the_journal_that_its_workflow_is_stuck() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        memory.register(Duration::from_secs(3600)).await.unwrap();
        let start = Start {
            key: "double/1".into(),
            run: new_run(),
            input: encoded(&20u64).unwrap().into(),
        };
        memory.start(start.clone()).await.unwrap();
        let d = doubles(faulty(&memory, works)).await;
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, u64>("double", 1, &20u64).await })
        };
        giong::time::sleep(50 * MS).await;
        assert!(!call.is_finished());
        memory.stuck(&start.key, start.run, "a bug").await.unwrap();
        let answer = giong::time::timeout(Duration::from_secs(10), call).await;
        let e = answer.expect("it waits on").unwrap().unwrap_err();
        assert!(e.to_string().contains("a bug"), "{e}");
    });
}

/// Between two attempts to write a workflow's start there is a rest, the
/// longer the more of them failed.
#[test]
fn a_journal_that_fails_is_not_asked_over_and_over() {
    giong::block_on(async {
        let (calls, down) = (Calls::default(), Switch::default());
        let d = doubles(faulty(
            &MemoryJournal::new(),
            calls.count(down.fails("start")),
        ))
        .await;
        down.on();
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, u64>("double", 1, &20u64).await })
        };
        giong::time::sleep(500 * MS).await;
        until("it asks again", async || calls.of("start") >= 2).await;
        assert!(calls.of("start") < 8, "{}", calls.of("start"));
        down.off();
        assert_eq!(call.await.unwrap().unwrap(), 41);
    });
}

/// A workflow that got further since the journal failed last does not rest
/// the longer for it.
#[test]
fn a_workflow_that_gets_on_does_not_rest_longer_and_longer() {
    giong::block_on(async {
        // Each record is written, and said not to be.
        let journal = faulty(&MemoryJournal::new(), |call| match call {
            "append" => Fate::Lies,
            _ => Fate::Works,
        });
        let d = quick(journal)
            .workflow("w", async |run: &mut FaultyRun, _: ()| {
                for i in 0..8 {
                    run.step(&format!("s{i}"), async |_| Ok(())).await?;
                }
                Ok(())
            })
            .open()
            .await
            .unwrap();
        let start = Instant::now();
        d.start("w", 1, &()).await.unwrap();
        is_done(&d, "w", 1).await;
        // 100 ms for each step; more than 10 seconds if the rests added up.
        let took = start.elapsed();
        assert!(took < Duration::from_secs(6), "{took:?}");
    });
}

/// How often a lease is renewed, and when nobody is taken over from: not
/// after a renewal that took long, which the others may still be waiting
/// for.
#[test]
fn a_renewal_that_fails_or_is_slow_is_acted_on() {
    giong::block_on(async {
        let (calls, down) = (Calls::default(), Switch::default());
        let journal = faulty(&MemoryJournal::new(), calls.count(down.fails("renew")));
        let held = journal.held.clone();
        let d = quick(journal).lease(Duration::from_secs(9));
        let _d = d.workflow("double", double).open().await.unwrap();
        // In 3 seconds.
        let let_go = hold(&held, "renew");
        until("it is renewed", async || calls.of("renew") == 1).await;
        assert!(calls.of("claim") > 10);
        giong::time::sleep(1200 * MS).await;
        let_go();
        giong::time::sleep(50 * MS).await;
        let claims = calls.of("claim");
        down.on();
        until("it is renewed again", async || calls.of("renew") == 2).await;
        assert_eq!(calls.of("claim"), claims);
        // That one failed: the next one does not take as long.
        let start = Instant::now();
        until("it is tried again", async || calls.of("renew") == 3).await;
        assert!(start.elapsed() < 2500 * MS);
    });
}

/// A worker that died is taken over from when its lease is over, also by one
/// that seldom looks for news.
#[test]
fn a_takeover_does_not_wait_for_a_poll() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let down = Switch::default();
        let a = doubles(faulty(&memory, down.fails("renew"))).await;
        let hour = Duration::from_secs(3600);
        let b = quick(faulty(&memory, works)).poll(hour);
        let b = b.workflow("double", double).open().await.unwrap();
        down.on();
        giong::time::sleep(5 * MS).await;
        let start = Start {
            key: "double/1".into(),
            run: new_run(),
            input: encoded(&20u64).unwrap().into(),
        };
        a.journal().inner.start(start).await.unwrap();
        is_done(&b, "double", 1).await;
    });
}
