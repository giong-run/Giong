//! Answers of the journal that are lost, late, or come at a bad moment, and
//! callers who ask for the wrong thing: each of these went wrong once.

use super::*;
use crate::engine::CLOCK_READ_EVERY;
use crate::store::new_run;
use crate::{Builder, Status};

type FaultyRun = Run<Faulty>;

/// An engine whose lease and poll are short.
fn quick<const S: bool>(journal: Faulty<S>) -> Builder<Faulty<S>> {
    let builder = Durable::builder(journal).poll(10 * MS);
    // An engine alone renews no lease, but the memory journal in it has one.
    if S {
        builder.lease(100 * MS)
    } else {
        builder
    }
}

async fn doubles(journal: Faulty) -> Durable<Faulty> {
    let builder = quick(journal).workflow("double", double);
    builder.open().await.unwrap()
}

/// An engine whose workflows, named and typed as [`double`], never end.
async fn hangs(memory: &MemoryJournal, name: &str) -> Durable<Faulty> {
    quick(faulty(memory, |_| Fate::Works))
        .workflow(name, async |_: &mut FaultyRun, _: u64| {
            std::future::pending::<Result<u64, Failure>>().await
        })
        .open()
        .await
        .unwrap()
}

fn works(_: &str) -> Fate {
    Fate::Works
}

/// Something a test turns on and a journal or a workflow looks at.
#[derive(Clone, Default)]
struct Switch(Rc<Cell<bool>>);

impl Switch {
    fn on(&self) {
        self.0.set(true);
    }
    fn off(&self) {
        self.0.set(false);
    }
    fn is_on(&self) -> bool {
        self.0.get()
    }
    /// Fails calls named `what` while it is on.
    fn fails(&self, what: &'static str) -> impl Fn(&str) -> Fate + 'static {
        let on = self.clone();
        move |call| match on.is_on() && call == what {
            true => Fate::Fails,
            false => Fate::Works,
        }
    }
    /// Does `fate` to the next call named `what` once it is on.
    fn next(&self, what: &'static str, fate: Fate) -> impl Fn(&str) -> Fate + 'static {
        let on = self.clone();
        move |call| match call == what && on.0.replace(on.is_on() && call != what) {
            true => fate,
            false => Fate::Works,
        }
    }
}

type Held = Rc<RefCell<HashMap<&'static str, Rc<Notify>>>>;

/// Holds the answers to `what`, until the result is called.
fn hold(held: &Held, what: &'static str) -> impl Fn() {
    let let_go = Rc::new(Notify::new());
    held.borrow_mut().insert(what, let_go.clone());
    let held = held.clone();
    move || {
        held.borrow_mut().remove(what);
        let_go.notify_waiters();
    }
}

async fn until(what: &str, mut ready: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !ready().await {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        giong::time::sleep(2 * MS).await;
    }
}

async fn is_done<J: crate::Journal>(d: &Durable<J>, name: &str, id: u32) {
    until("it is done", async || {
        d.status(name, id).await.unwrap() == Some(Status::Done)
    })
    .await;
}

/// What a claim took is run although nobody heard that it did.
#[test]
fn a_claim_whose_answer_was_lost_is_found() {
    async fn case<const S: bool>() {
        let memory = MemoryJournal::new();
        let first = hangs(&memory, "double").await;
        for id in 0..70u32 {
            first.start("double", id, &20u64).await.unwrap();
        }
        let lie = Switch::default();
        // Alone, it claims when it opens and never again.
        first.shutdown(Duration::ZERO).await.unwrap();
        let claims = Cell::new(0);
        let armed = lie.clone();
        let second = quick(alone::<S>(&memory, move |call| {
            claims.set(claims.get() + u32::from(call == "claim"));
            match call == "claim" && claims.get() == 2 {
                true => {
                    armed.on();
                    Fate::Lies
                }
                false => Fate::Works,
            }
        }))
        .workflow("double", async |run: &mut Run<Faulty<S>>, n: u64| {
            Ok(run.step("double", async |_| Ok(n * 2)).await?)
        })
        .open()
        .await
        .unwrap();
        for id in 0..70 {
            is_done(&second, "double", id).await;
        }
        assert!(lie.is_on());
    }
    giong::block_on(async {
        case::<true>().await;
        case::<false>().await;
    });
}

/// A claim that took a workflow for the lease after the one it was made
/// under.
#[test]
fn a_claim_that_outlives_its_lease_is_found() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let down = Switch::default();
        let journal = faulty(&memory, down.fails("renew"));
        let held = journal.held.clone();
        let a = doubles(journal).await;
        let let_go = hold(&held, "before claim");
        giong::time::sleep(30 * MS).await;
        down.on();
        let x = hangs(&memory, "double").await;
        // Another worker acts on the lease that ran out.
        until("the lease is lost", async || memory.leases() == 1).await;
        x.start("double", 1, &20u64).await.unwrap();
        down.off();
        until("a new lease", async || memory.owners() == 3).await;
        x.shutdown(Duration::ZERO).await.unwrap();
        let_go();
        is_done(&a, "double", 1).await;
    });
}

/// A start that failed, and is in the journal after the engine looked for
/// it: another worker says that it runs, so it does.
#[test]
fn a_start_that_lands_late_runs() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let a = doubles(faulty(&memory, once("start", Fate::Fails))).await;
        let b = doubles(faulty(&memory, works)).await;
        a.start("double", 1, &20u64).await.unwrap_err();
        until("it gave up", async || a.running() == 0).await;
        let start = Start {
            key: "double/1".into(),
            run: new_run(),
            input: encoded(&20u64).unwrap().into(),
        };
        a.journal().inner.start(start).await.unwrap();
        let again = b.start("double", 1, &20u64).await.unwrap();
        assert_eq!(again, Started::Before);
        is_done(&b, "double", 1).await;
    });
}

/// Nobody can say when a call lands whose answer was lost: what was not there
/// when the engine looked is looked for again, when the lease it was sent
/// under has run out.
#[test]
fn what_lands_after_the_engine_looked_for_it_runs() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let looks = Rc::new(Cell::new(0));
        let (seen, fails) = (looks.clone(), once("start", Fate::Fails));
        let journal = faulty(&memory, move |call| {
            seen.set(seen.get() + u32::from(call == "held"));
            fails(call)
        });
        let a = quick(journal).lease(500 * MS).workflow("double", double);
        let a = a.open().await.unwrap();
        a.start("double", 1, &20u64).await.unwrap_err();
        until("it looked", async || looks.get() == 1).await;
        giong::time::sleep(5 * MS).await;
        let start = Start {
            key: "double/1".into(),
            run: new_run(),
            input: encoded(&20u64).unwrap().into(),
        };
        a.journal().inner.start(start).await.unwrap();
        is_done(&a, "double", 1).await;
        // Then nothing is in doubt.
        let looked = looks.get();
        giong::time::sleep(50 * MS).await;
        assert_eq!(looks.get(), looked);
    });
}

/// A claim leaves alone what a start of this worker is looking for; if that
/// start turns out to have failed, the workflow is run all the same.
#[test]
fn what_is_claimed_while_its_start_fails_is_run() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let x = hangs(&memory, "double").await;
        let journal = faulty(&memory, once("start", Fate::Fails));
        let held = journal.held.clone();
        let a = quick(journal).lease(10_000 * MS);
        let a = a.workflow("double", double).open().await.unwrap();
        x.start("double", 1, &20u64).await.unwrap();
        let let_go = hold(&held, "outcome");
        a.start("double", 1, &20u64).await.unwrap_err();
        giong::time::sleep(5 * MS).await;
        x.shutdown(Duration::ZERO).await.unwrap();
        until("claimed", async || memory.owner_of("double/1") == Some(2)).await;
        giong::time::sleep(5 * MS).await;
        let_go();
        // Found by that start itself, not when the doubt is settled.
        let start = Instant::now();
        is_done(&a, "double", 1).await;
        assert!(start.elapsed() < 5000 * MS);
    });
}

/// The end of a workflow whose record was written, and nobody heard so: the
/// ones who wait for it are told, also where no poll would find it.
#[test]
fn a_finish_whose_answer_was_lost_is_told() {
    // Of their own, because all workers of a process tell each other by the
    // key.
    type Alone = Run<Faulty<false>>;
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let lie = Switch::default();
        let on = lie.clone();
        let d = quick(alone::<false>(&memory, lie.next("append", Fate::Lies)))
            .workflow("lost-child", async move |_: &mut Alone, _: ()| {
                giong::time::sleep(30 * MS).await;
                on.on();
                Ok(7u32)
            })
            .workflow("lost-parent", async move |run: &mut Alone, _: ()| {
                run.start("lost-child", 1, &()).await?;
                let wait = Duration::from_secs(3600);
                Ok(run.join::<u32>("lost-child", 1, wait).await?)
            })
            .open()
            .await
            .unwrap();
        let joined = d.call::<_, Option<u32>>("lost-parent", 1, &());
        let joined = giong::time::timeout(5000 * MS, joined).await;
        assert_eq!(joined.expect("nobody told it").unwrap(), Some(7));
        assert!(!lie.is_on());
    });
}

/// The same of a message.
#[test]
fn a_message_whose_answer_was_lost_is_told() {
    type Alone = Run<Faulty<false>>;
    giong::block_on(async {
        let journal = alone::<false>(&MemoryJournal::new(), once("send", Fate::Lies));
        let d = quick(journal)
            .workflow("lost-message", async |run: &mut Alone, _: ()| {
                let wait = Duration::from_secs(3600);
                Ok(run.recv::<u32>("t", wait).await?)
            })
            .open()
            .await
            .unwrap();
        d.start("lost-message", 1, &()).await.unwrap();
        giong::time::sleep(20 * MS).await;
        let sent = d.send("lost-message", 1, "t", &5u32).await;
        assert_eq!(sent.unwrap_err().code(), Code::DurableJournal);
        let got = d.call::<_, Option<u32>>("lost-message", 1, &());
        let got = giong::time::timeout(5000 * MS, got).await;
        assert_eq!(got.expect("nobody told it").unwrap(), Some(5));
    });
}

/// Whoever asks with another input is refused, also when the journal cannot
/// be written: the output it finds there is not the answer to that.
#[test]
fn another_input_never_gets_the_first_ones_output() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let down = Switch::default();
        let d = doubles(faulty(&memory, down.next("start", Fate::Fails))).await;
        assert_eq!(d.call::<_, u64>("double", 1, &20u64).await.unwrap(), 41);
        down.on();
        let out = d.call::<_, u64>("double", 1, &30u64).await;
        assert_eq!(out.unwrap_err().code(), Code::DurableAlreadyStarted);
        assert!(!down.is_on());
        down.on();
        assert_eq!(d.call::<_, u64>("double", 1, &20u64).await.unwrap(), 41);
        assert!(!down.is_on());

        // And one that is running, on this worker.
        let x = hangs(&memory, "double").await;
        x.start("double", 2, &20u64).await.unwrap();
        x.shutdown(Duration::ZERO).await.unwrap();
        until("claimed", async || memory.owner_of("double/2") == Some(1)).await;
        down.on();
        let out = d.call::<_, u64>("double", 2, &30u64).await;
        assert_eq!(out.unwrap_err().code(), Code::DurableAlreadyStarted);
        assert_eq!(d.call::<_, u64>("double", 2, &20u64).await.unwrap(), 41);
    });
}

/// A start that failed, and finds an earlier one of the id in the journal
/// that nobody runs yet: that one goes on, with its own input.
#[test]
fn a_start_that_failed_does_not_lend_its_input_to_another() {
    giong::block_on(async {
        let failing = Switch::default();
        let journal = faulty(&MemoryJournal::new(), failing.next("start", Fate::Fails));
        let d = quick(journal)
            .workflow("wait", async |run: &mut FaultyRun, n: u64| {
                let more = run.recv::<u64>("more", Duration::from_secs(3600)).await?;
                Ok(n + more.unwrap())
            })
            .open()
            .await
            .unwrap();
        let earlier = Start {
            key: "wait/1".into(),
            run: new_run(),
            input: encoded(&20u64).unwrap().into(),
        };
        d.journal().inner.start(earlier).await.unwrap();
        failing.on();
        let failed = d.start("wait", 1, &30u64).await.unwrap_err();
        assert_eq!(failed.code(), Code::DurableJournal);
        until("it runs", async || d.running() == 1).await;
        for _ in 0..20 {
            let other = d.start("wait", 1, &30u64).await.unwrap_err();
            assert_eq!(other.code(), Code::DurableAlreadyStarted);
            let same = d.start("wait", 1, &20u64).await.unwrap();
            assert_eq!(same, Started::Before);
            giong::time::sleep(MS).await;
        }
        d.send("wait", 1, "more", &1u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("wait", 1, &20u64).await.unwrap(), 21);
    });
}

/// A question with the wrong input that is on its way does not refuse the
/// right one, nor does a workflow record that it was refused.
#[test]
fn a_wrong_input_on_its_way_refuses_nobody() {
    giong::block_on(async {
        let journal = faulty(&MemoryJournal::new(), works);
        let held = journal.held.clone();
        let go = Rc::new(Notify::new());
        let gone = go.clone();
        let d = quick(journal)
            .workflow("double", double)
            .workflow("parent", async move |run: &mut FaultyRun, _: ()| {
                run.step("first", async |_| Ok(())).await?;
                gone.notified().await;
                run.start("double", 1, &20u64).await?;
                Ok(())
            })
            .open()
            .await
            .unwrap();
        d.start("double", 1, &20u64).await.unwrap();
        d.start("parent", 1, &()).await.unwrap();
        is_done(&d, "double", 1).await;
        let let_go = hold(&held, "start");
        let ask = |n: u64| {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, u64>("double", 1, &n).await })
        };
        let wrong = ask(30);
        giong::time::sleep(5 * MS).await;
        let right = ask(20);
        go.notify_one();
        giong::time::sleep(5 * MS).await;
        assert!(!wrong.is_finished() && !right.is_finished());
        let_go();
        let wrong = wrong.await.unwrap().unwrap_err();
        assert_eq!(wrong.code(), Code::DurableAlreadyStarted);
        assert_eq!(right.await.unwrap().unwrap(), 41);
        d.call::<_, ()>("parent", 1, &()).await.unwrap();
    });
}

/// A call that panics before its first step leaves nothing: not a stuck
/// workflow, nor an answer for the next one who uses the id.
#[test]
fn a_call_that_recorded_nothing_leaves_nothing() {
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("w", async |run: &mut FaultyRun, n: u64| {
                assert!(n > 0, "n is 0");
                Ok(run.step("a", async |_| Ok(n * 2)).await?)
            })
            .open()
            .await
            .unwrap();
        for _ in 0..3 {
            let e = d.call::<_, u64>("w", 1, &0u64).await.unwrap_err();
            assert_eq!(e.code(), Code::DurablePanicked);
        }
        assert_eq!(d.status("w", 1).await.unwrap(), None);
        assert!(d.stuck().is_empty());
        assert_eq!(d.call::<_, u64>("w", 1, &5u64).await.unwrap(), 10);
    });
}

/// A start whose lease ends while the journal is asked is found or made
/// again: nobody shut the engine down.
#[test]
fn a_start_outlives_a_lost_lease() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let down = Switch::default();
        let journal = faulty(&memory, down.fails("renew"));
        let held = journal.held.clone();
        let first = doubles(journal).await;
        let second = doubles(faulty(&memory, works)).await;
        // One that a claim can take over.
        first.start("double", 0, &1u64).await.unwrap();
        let let_go = hold(&held, "start");
        let start = {
            let d = first.clone();
            giong::spawn(async move { d.start("double", 1, &20u64).await })
        };
        giong::time::sleep(5 * MS).await;
        down.on();
        until("the lease is lost", async || memory.leases() == 1).await;
        down.off();
        let started = giong::time::timeout(5000 * MS, start).await.unwrap();
        started.unwrap().unwrap();
        let_go();
        is_done(&second, "double", 1).await;
    });
}

/// An answer that was read under a lease that is lost by now is not run
/// from beside the new owner.
#[test]
fn what_was_loaded_under_a_lost_lease_is_not_run() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let ran: Rc<RefCell<Vec<char>>> = Rc::default();
        let open = async |journal: Faulty, who: char| {
            let ran = ran.clone();
            // Not lost where the machine only stands still for a moment.
            quick(journal)
                .lease(1000 * MS)
                .workflow("w", async move |run: &mut FaultyRun, _: ()| {
                    let hang = async |_: &str| {
                        ran.borrow_mut().push(who);
                        std::future::pending::<Result<(), Failure>>().await
                    };
                    Ok(run.step("hang", hang).await?)
                })
                .open()
                .await
                .unwrap()
        };
        let x = open(faulty(&memory, works), 'x').await;
        x.start("w", 1, &()).await.unwrap();
        let down = Switch::default();
        let journal = faulty(&memory, down.fails("renew"));
        let held = journal.held.clone();
        let a = open(journal, 'a').await;
        let (claim, load) = (hold(&held, "claim"), hold(&held, "load"));
        x.shutdown(Duration::ZERO).await.unwrap();
        until("claimed", async || memory.owner_of("w/1") == Some(2)).await;
        // Asked for while the claim's answer is on its way.
        let call = {
            let a = a.clone();
            giong::spawn(async move { a.call::<_, ()>("w", 1, &()).await })
        };
        giong::time::sleep(5 * MS).await;
        down.on();
        let b = open(faulty(&memory, works), 'b').await;
        until("another has it", async || b.running() == 1).await;
        down.off();
        until("a new lease", async || memory.owners() == 4).await;
        giong::time::sleep(5 * MS).await;
        load();
        claim();
        giong::time::sleep(50 * MS).await;
        assert_eq!(*ran.borrow(), ['x', 'b']);
        assert_eq!((a.running(), b.running()), (0, 1));
        call.abort();
    });
}

/// Two who start one workflow at once both hear that it started, whatever
/// becomes of it; so a parent is not stuck by a bug of its child.
#[test]
fn a_start_is_not_told_how_the_workflow_went_wrong() {
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("w", async |_: &mut FaultyRun, _: ()| {
                assert!(giong::try_worker_id().is_none(), "a bug");
                Ok(())
            })
            .open()
            .await
            .unwrap();
        let start = || {
            let d = d.clone();
            giong::spawn(async move { d.start("w", 1, &()).await })
        };
        let (one, two) = (start(), start());
        assert_eq!(one.await.unwrap().unwrap(), Started::Now);
        assert_eq!(two.await.unwrap().unwrap(), Started::Before);
        until("stuck", async || d.stuck().len() == 1).await;
    });
}

/// A workflow that tries a step until it works, on a journal that failed
/// once: the code is dropped where it was and runs again. It does not spin,
/// and holds up no other task.
#[test]
fn a_loop_over_a_steps_errors_goes_on() {
    for pause in [false, true] {
        giong::block_on(async {
            let journal = faulty(&MemoryJournal::new(), once("append", Fate::Fails));
            let d = quick(journal)
                .workflow("w", async move |run: &mut FaultyRun, _: ()| loop {
                    if let Ok(v) = run.step("ask", async |_| Ok(7u32)).await {
                        break Ok(v);
                    }
                    if pause {
                        giong::time::sleep(MS).await;
                    }
                })
                .open()
                .await
                .unwrap();
            let out = giong::time::timeout(5000 * MS, d.call::<_, u32>("w", 1, &())).await;
            assert_eq!(out.expect("held up").unwrap(), 7);
        });
    }
}

/// A shutdown leaves no task of the engine, also not one that asks a
/// journal that fails.
#[test]
fn a_shutdown_leaves_no_task() {
    giong::block_on(async {
        let tasks = || giong::observe::worker_stats().tasks;
        let before = tasks();
        let down = Switch::default();
        let d = doubles(faulty(&MemoryJournal::new(), down.fails("load"))).await;
        for _ in 0..5 {
            // The same call again, answered from the journal; each leaves a
            // task that looks whether to go on with the workflow.
            assert_eq!(d.call::<_, u64>("double", 1, &20u64).await.unwrap(), 41);
            down.on();
        }
        assert!(tasks() > before);
        d.shutdown(Duration::from_secs(1)).await.unwrap();
        until("they end", async || tasks() == before).await;
    });
}

/// A call that waits for another worker's workflow ends with the engine it
/// was made on, not when that looks next.
#[test]
fn a_shutdown_ends_the_calls_that_wait_for_other_workers() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let other = hangs(&memory, "double").await;
        other.start("double", 1, &20u64).await.unwrap();
        let d = Durable::builder(faulty(&memory, works))
            .poll(Duration::from_secs(3600))
            .workflow("double", double)
            .open()
            .await
            .unwrap();
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, u64>("double", 1, &20u64).await })
        };
        giong::time::sleep(20 * MS).await;
        assert!(!call.is_finished());
        d.shutdown(Duration::ZERO).await.unwrap();
        let ended = giong::time::timeout(5000 * MS, call).await;
        let ended = ended.expect("nobody told it").unwrap();
        assert_eq!(ended.unwrap_err().code(), Code::DurableClosed);
    });
}

/// A workflow that cannot go on is told to those who wait for it on another
/// worker of the process, also long before they look.
#[test]
fn a_stuck_workflow_is_told_at_once() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        // The journal hears of it a while after the workflow ended.
        let open = async || {
            Durable::builder(faulty(&memory, once("stuck", Fate::Fails)))
                .poll(Duration::from_secs(3600))
                .workflow("told", async |run: &mut FaultyRun, _: ()| {
                    // Here the call finds that another worker has it.
                    run.step("a", async |_| Ok(())).await?;
                    giong::time::sleep(30 * MS).await;
                    match std::hint::black_box(true) {
                        true => panic!("oh no"),
                        false => Ok(()),
                    }
                })
                .open()
                .await
                .unwrap()
        };
        let (a, b) = (open().await, open().await);
        a.start("told", 1, &()).await.unwrap();
        let call = giong::time::timeout(5000 * MS, b.call::<_, ()>("told", 1, &())).await;
        let told = call.expect("nobody told it").unwrap_err();
        assert_eq!(told.code(), Code::DurablePanicked);
    });
}

/// An engine that lost its lease begins no step before it has the next one,
/// however long the one it lost would have been good for.
#[test]
fn nothing_begins_between_two_leases() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let (asked, down) = (Rc::new(Cell::new(0)), Switch::default());
        let (count, is_down) = (asked.clone(), down.clone());
        let journal = faulty(&memory, move |call| {
            count.set(count.get() + u32::from(call == "register"));
            match call == "register" && is_down.is_on() {
                true => Fate::Fails,
                false => Fate::Works,
            }
        });
        let ran = Rc::new(Cell::new(0));
        let r = ran.clone();
        let d = quick(journal)
            .lease(900 * MS)
            .workflow("w", async move |run: &mut FaultyRun, _: ()| {
                let count = async |_: &str| {
                    r.set(r.get() + 1);
                    Ok(())
                };
                Ok(run.step("count", count).await?)
            })
            .open()
            .await
            .unwrap();
        down.on();
        d.journal().inner.release().await.unwrap();
        until("it noticed", async || asked.get() > 1).await;
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, ()>("w", 1, &()).await })
        };
        giong::time::sleep(100 * MS).await;
        assert_eq!(ran.get(), 0);
        down.off();
        call.await.unwrap().unwrap();
        assert_eq!(ran.get(), 1);
    });
}

/// While the journal is away nobody can renew a lease. When it is back, the
/// leases that ran out meanwhile are not those of workers that died: each
/// keeps its workflows, and no step runs twice.
#[test]
fn an_outage_moves_no_workflow() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let away = Switch::default();
        let ran = Rc::new(Cell::new(0));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let ran = ran.clone();
            let away = away.clone();
            let journal = faulty(&memory, move |_| match away.is_on() {
                true => Fate::Fails,
                false => Fate::Works,
            });
            let worker = quick(journal)
                .lease(300 * MS)
                .workflow("w", async move |run: &mut FaultyRun, _: u32| {
                    let step = run.step("long", async |_| {
                        ran.set(ran.get() + 1);
                        giong::time::sleep(1500 * MS).await;
                        Ok(())
                    });
                    Ok(step.await?)
                })
                .open();
            workers.push(worker.await.unwrap());
        }
        for (id, d) in (0..40u32).zip(workers.iter().cycle()) {
            d.start("w", id, &id).await.unwrap();
        }
        away.on();
        giong::time::sleep(700 * MS).await;
        away.off();
        for id in 0..40u32 {
            is_done(&workers[0], "w", id).await;
        }
        assert_eq!(ran.get(), 40);
    });
}

/// A shutdown that could not give the lease up does so when it is called
/// again, and two at once wait for each other.
#[test]
fn a_shutdown_can_be_made_again() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let journal = faulty(&memory, once("release", Fate::Fails));
        let held = journal.held.clone();
        let d = doubles(journal).await;
        let failed = d.shutdown(Duration::ZERO).await.unwrap_err();
        assert_eq!(failed.code(), Code::DurableJournal);
        assert_eq!(memory.leases(), 1);
        let let_go = hold(&held, "before release");
        let shutdown = || {
            let d = d.clone();
            giong::spawn(async move { d.shutdown(Duration::ZERO).await })
        };
        let (one, two) = (shutdown(), shutdown());
        giong::time::sleep(5 * MS).await;
        assert!(!one.is_finished() && !two.is_finished());
        let_go();
        one.await.unwrap().unwrap();
        two.await.unwrap().unwrap();
        assert_eq!(memory.leases(), 0);
    });
}

/// A workflow that sends, or starts another, while the engine shuts down is
/// not at fault.
#[test]
fn a_shutdown_makes_no_workflow_stuck() {
    giong::block_on(async {
        for what in ["send", "start"] {
            let journal = faulty(&MemoryJournal::new(), works);
            let held = journal.held.clone();
            let d = quick(journal)
                .workflow("slow", async |run: &mut FaultyRun, _: ()| {
                    let long = giong::time::sleep;
                    run.step("long", async |_| {
                        long(60 * MS).await;
                        Ok(())
                    })
                    .await?;
                    Ok(())
                })
                .workflow("w", async move |run: &mut FaultyRun, _: ()| {
                    match what {
                        "send" => run.send("slow", 1, "t", &1u32).await?,
                        _ => run.start("slow", 2, &()).await?,
                    }
                    Ok(())
                })
                .open()
                .await
                .unwrap();
            d.start("slow", 1, &()).await.unwrap();
            let let_go = hold(&held, "start");
            let call = {
                let d = d.clone();
                giong::spawn(async move { d.call::<_, ()>("w", 1, &()).await })
            };
            giong::time::sleep(5 * MS).await;
            let down = {
                let d = d.clone();
                giong::spawn(async move { d.shutdown(Duration::from_secs(5)).await })
            };
            giong::time::sleep(5 * MS).await;
            let_go();
            if let Err(e) = call.await.unwrap() {
                assert_eq!(e.code(), Code::DurableClosed, "{what}: {e}");
            }
            down.await.unwrap().unwrap();
            assert!(d.stuck().is_empty(), "{what}: {:?}", d.stuck());
        }
    });
}

/// Code of the application's that panics where a value is dropped, or where
/// an error is put into words, ends its workflow and no task of the engine.
#[test]
fn a_panic_outside_a_workflows_steps_is_told() {
    #[derive(Debug)]
    struct Bad;
    impl std::fmt::Display for Bad {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            panic!("no text")
        }
    }
    impl std::error::Error for Bad {}
    #[derive(Debug)]
    struct Outer(Bad);
    impl std::fmt::Display for Outer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("outer")
        }
    }
    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            assert!(std::thread::panicking(), "in a destructor");
        }
    }
    giong::block_on(async {
        let journal = faulty(&MemoryJournal::new(), once("append", Fate::Fails));
        let d = quick(journal)
            .workflow("says", async |_: &mut FaultyRun, _: ()| {
                Err::<(), _>(Failure::from(Outer(Bad)))
            })
            .workflow("drops", async |run: &mut FaultyRun, _: ()| {
                // Dropped with the code, whose first record fails.
                let bomb = Bomb;
                let v = run.step("a", async |_| Ok(1u32)).await?;
                std::mem::forget(bomb);
                Ok(v)
            })
            .workflow("hangs", async |_: &mut FaultyRun, _: ()| {
                let _bomb = Bomb;
                std::future::pending::<Result<(), Failure>>().await
            })
            .open()
            .await
            .unwrap();
        let soon = 5000 * MS;
        let out = giong::time::timeout(soon, d.call::<_, u32>("drops", 1, &())).await;
        assert_eq!(out.expect("its task is gone").unwrap(), 1);
        d.start("says", 1, &()).await.unwrap();
        let out = giong::time::timeout(soon, d.call::<_, ()>("says", 1, &())).await;
        let e = out.expect("its task is gone").unwrap_err();
        assert_eq!(e.code(), Code::DurablePanicked, "{e}");
        d.start("hangs", 1, &()).await.unwrap();
        d.shutdown(Duration::ZERO).await.unwrap();
        assert_eq!(d.running(), 0);
    });
}

/// Waiting costs nothing but reading the clock.
#[test]
fn a_long_wait_does_not_ask_the_journal() {
    struct AsBefore;
    impl Drop for AsBefore {
        fn drop(&mut self) {
            CLOCK_READ_EVERY.set(Duration::from_secs(60));
        }
    }
    let _as_before = AsBefore;
    CLOCK_READ_EVERY.set(MS);
    giong::block_on(async {
        let looks = Rc::new(Cell::new(0));
        let count = looks.clone();
        let d = quick(faulty(&MemoryJournal::new(), move |call| {
            count.set(count.get() + u32::from(call == "receive"));
            Fate::Works
        }))
        .workflow("w", async |run: &mut FaultyRun, _: ()| {
            Ok(run.recv::<u32>("t", 400 * MS).await?)
        })
        .open()
        .await
        .unwrap();
        let none = d.call::<_, Option<u32>>("w", 1, &()).await;
        assert_eq!(none.unwrap(), None);
        // Once, and when another engine of this process shuts down, which
        // the tests that run beside this one do.
        assert!(looks.get() < 100, "{} times", looks.get());
    });
}

#[test]
fn a_lease_can_be_as_long_as_can_be_said() {
    giong::block_on(async {
        let d = Durable::builder(MemoryJournal::new())
            .workflow("w", async |_: &mut Run<MemoryJournal>, _: ()| Ok(()))
            .lease(Duration::MAX)
            .open()
            .await
            .unwrap();
        d.call::<_, ()>("w", 1, &()).await.unwrap();
    });
}

/// After a shutdown the others look within a poll, not once per lease.
#[test]
fn a_shutdown_hands_over_within_a_poll() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let open = async || {
            Durable::builder(faulty(&memory, works))
                .workflow("w", async |_: &mut FaultyRun, _: ()| {
                    std::future::pending::<Result<(), Failure>>().await
                })
                .lease(Duration::from_secs(60))
                .poll(10 * MS)
                .open()
                .await
                .unwrap()
        };
        let (a, b) = (open().await, open().await);
        a.start("w", 1, &()).await.unwrap();
        a.shutdown(Duration::ZERO).await.unwrap();
        let start = Instant::now();
        until("taken over", async || b.running() == 1).await;
        assert!(start.elapsed() < Duration::from_secs(5));
    });
}

/// A call that waits for another worker's workflow hears that its outcome
/// is gone, rather than wait for it.
#[test]
fn a_call_hears_that_the_outcome_was_forgotten() {
    // Its own, because all workers of a process tell each other by the key.
    const NAME: &str = "gone-before-read";
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let go = Rc::new(Notify::new());
        let open = async |journal: Faulty| {
            let go = go.clone();
            quick(journal)
                .workflow(NAME, async move |run: &mut FaultyRun, _: ()| {
                    let wait = async |_: &str| {
                        go.notified().await;
                        Ok(())
                    };
                    Ok(run.step("wait", wait).await?)
                })
                .open()
                .await
                .unwrap()
        };
        let a = open(faulty(&memory, works)).await;
        let journal = faulty(&memory, works);
        let held = journal.held.clone();
        let b = open(journal).await;
        a.start(NAME, 1, &()).await.unwrap();
        let call = {
            let b = b.clone();
            giong::spawn(async move { b.call::<_, ()>(NAME, 1, &()).await })
        };
        giong::time::sleep(20 * MS).await;
        let let_go = hold(&held, "before answer");
        go.notify_one();
        is_done(&a, NAME, 1).await;
        assert_eq!(a.forget(Duration::ZERO).await.unwrap(), 1);
        let_go();
        let out = giong::time::timeout(5000 * MS, call).await;
        let e = out.expect("it waits on").unwrap().unwrap_err();
        assert_eq!(e.code(), Code::DurableNotRunning);
        assert!(e.message().contains("forgotten"), "{e}");
    });
}

/// A record of a newer version, which this one cannot read, stops its
/// workflow and says so.
#[test]
fn a_record_of_a_newer_version_is_not_guessed_at() {
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let x = hangs(&memory, "double").await;
        x.start("double", 1, &20u64).await.unwrap();
        let start = x.journal().load(&"double/1".into()).await;
        let start = start.unwrap().unwrap().start;
        let record = Record {
            seq: 1,
            kind: crate::store::Kind::Step,
            name: "double".into(),
            data: vec![9, 5, 1],
            takes: None,
        };
        x.journal().append(&start, record).await.unwrap();
        x.shutdown(Duration::ZERO).await.unwrap();
        let d = doubles(faulty(&memory, works)).await;
        let e = d.call::<_, u64>("double", 1, &20u64).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableDecode);
        assert!(e.fix().contains("newer version"), "{e}");
        assert_eq!(d.stuck().len(), 1);
    });
}

/// The failure of a workflow in a workflow in a workflow is one sentence
/// after another, with the way to fix it said once, by the last.
#[test]
fn a_failure_passed_on_keeps_its_cause_and_no_more() {
    giong::block_on(async {
        let d = quick(faulty(&MemoryJournal::new(), works))
            .workflow("w", async |run: &mut FaultyRun, depth: u32| {
                if depth == 0 {
                    run.step("pay", async |_| {
                        Err::<(), _>(Failure::permanent("declined"))
                    })
                    .await?;
                }
                run.start("w", depth - 1, &(depth - 1)).await?;
                run.join::<()>("w", depth - 1, Duration::from_secs(9))
                    .await?;
                Ok(())
            })
            .open()
            .await
            .unwrap();
        let e = d.call::<_, ()>("w", 2, &2u32).await.unwrap_err();
        assert_eq!(
            e.message(),
            "workflow w/2 failed: GIONG-E0708: workflow w/1 failed: GIONG-E0708: workflow w/0 \
             failed: GIONG-E0703: step 1 \"pay\" of workflow w/0 failed: declined"
        );
    });
}

/// A call that found its workflow in the journal, before this worker had
/// claimed it, hears that it is stuck.
#[test]
fn a_call_from_before_the_claim_hears_that_it_is_stuck() {
    // Its own, because all workers of a process tell each other by the key.
    const NAME: &str = "stuck-later";
    giong::block_on(async {
        let memory = MemoryJournal::new();
        let x = hangs(&memory, NAME).await;
        for id in 0..70 {
            x.start(NAME, id, &1u64).await.unwrap();
        }
        x.shutdown(Duration::ZERO).await.unwrap();
        // The first claim, which `open` makes, does not take them all.
        let journal = alone::<false>(&memory, works);
        let held = journal.held.clone();
        let d = quick(journal)
            .workflow(NAME, async |run: &mut Run<Faulty<false>>, _: u64| {
                run.step("a", async |_| Ok(())).await?;
                assert!(giong::try_worker_id().is_none(), "a bug");
                Ok(1u64)
            })
            .open()
            .await
            .unwrap();
        let let_go = hold(&held, "before claim");
        let last = (0..70).map(|id| format!("{NAME}/{id}"));
        let last = last.max().unwrap();
        let id = last.strip_prefix(NAME).unwrap()[1..].to_owned();
        let call = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, u64>(NAME, id, &1u64).await })
        };
        giong::time::sleep(20 * MS).await;
        assert!(!call.is_finished() && d.stuck().len() < 70);
        let_go();
        let out = giong::time::timeout(5000 * MS, call).await;
        let e = out.expect("nobody told it").unwrap().unwrap_err();
        assert_eq!(e.code(), Code::DurablePanicked);
    });
}
