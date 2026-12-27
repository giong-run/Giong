//! What every journal must do, as one suite: `suite!(Place)` makes a test of
//! each case over the journals that `Place` opens.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong_durable::{
    Builder, Code, Durable, Error, Failure, Journal, Retry, Run, Started, Status, Versions,
};

pub const MS: Duration = Duration::from_millis(1);
pub const LONG: Duration = Duration::from_secs(20);

/// Somewhere a journal is kept, from before a crash until after it.
pub trait Place: Sized {
    type J: Journal + std::fmt::Debug;
    /// Whether workers can share it.
    const SHARED: bool;
    /// An empty one, or `None` where there is nothing to test with.
    fn new(test: &str) -> Option<Self>;
    /// The journal, for one engine.
    fn journal(&self) -> impl Future<Output = Self::J>;
}

/// An engine to register workflows with, whose lease is short, so that what
/// a crashed one left is taken over soon.
pub async fn builder<P: Place>(at: &P) -> Builder<P::J> {
    Durable::builder(at.journal().await)
        .lease(300 * MS)
        .poll(20 * MS)
}

/// Runs `body` on a runtime of its own, whose end is a crash: every task of
/// the engine is dropped where it is.
pub fn life(body: impl Future<Output = ()>) {
    // Only for a test that hangs: the longest takes half a minute if others
    // want the machine too. ThreadSanitizer makes it several times slower.
    let limit = if cfg!(giong_tsan) { 300 } else { 180 };
    giong::block_on(async {
        giong::time::timeout(Duration::from_secs(limit), body)
            .await
            .expect("the test hangs");
    });
}

/// Counts what steps did, across crashes.
#[derive(Clone, Default)]
pub struct Log(Rc<RefCell<Vec<String>>>);

impl Log {
    pub fn add(&self, what: impl std::fmt::Display) {
        self.0.borrow_mut().push(what.to_string());
    }
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut())
    }
    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }
}

/// Waits for what must come, on a slow machine a little before [`life`] gives
/// up, to say where.
pub async fn until(mut ready: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !ready().await {
        assert!(start.elapsed() < Duration::from_secs(50), "waited in vain");
        giong::time::sleep(5 * MS).await;
    }
}

fn code<T: std::fmt::Debug>(r: Result<T, Error>) -> Code {
    r.unwrap_err().code()
}

/// Ends the caller here and now, as a crash does: the step never returns.
pub async fn never<T>() -> T {
    std::future::pending().await
}

async fn sum<J: Journal>(run: &mut Run<J>, n: u64) -> Result<u64, Failure> {
    let a = run.step("a", async |_| Ok(n + 1)).await?;
    let b = run.step("b", async |_| Ok(a * 2)).await?;
    Ok(b)
}

pub fn an_id_runs_once_and_keeps_its_output<P: Place>(at: P) {
    let log = Log::default();
    for later in [false, true] {
        life(async {
            let log = log.clone();
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, n: u64| {
                    let v = run
                        .step("s", async |_| {
                            log.add(n);
                            Ok(n * 2)
                        })
                        .await?;
                    Ok(format!("{v}!"))
                })
                .open()
                .await
                .unwrap();
            if !later {
                assert_eq!(d.status("w", "a").await.unwrap(), None);
                assert_eq!(d.output::<String>("w", "a").await.unwrap(), None);
                assert_eq!(d.start("w", "a", &4u64).await.unwrap(), Started::Now);
            }
            assert_eq!(d.start("w", "a", &4u64).await.unwrap(), Started::Before);
            assert_eq!(d.call::<_, String>("w", "a", &4u64).await.unwrap(), "8!");
            assert_eq!(d.start("w", "a", &4u64).await.unwrap(), Started::Before);
            assert_eq!(d.output("w", "a").await.unwrap(), Some("8!".to_owned()));
            assert_eq!(d.status("w", "a").await.unwrap(), Some(Status::Done));
            // Another input is another job under a taken id.
            assert_eq!(
                code(d.start("w", "a", &5u64).await),
                Code::DurableAlreadyStarted
            );
            assert_eq!(
                code(d.call::<_, String>("w", "a", &5u64).await),
                Code::DurableAlreadyStarted
            );
            // Another id is another job.
            let other = if later { "c" } else { "b" };
            assert_eq!(d.call::<_, String>("w", other, &1u64).await.unwrap(), "2!");
            assert_eq!(
                code(d.start("nobody", "a", &4u64).await),
                Code::DurableUnknownWorkflow
            );
        });
    }
    assert_eq!(log.take(), ["4", "1", "1"]);
}

pub fn a_crash_loses_no_step_and_repeats_none<P: Place>(at: P) {
    let log = Log::default();
    let keys = Log::default();
    // Each life crashes in the step after the last one that is recorded.
    for crash in 0..4 {
        life(async {
            let (l, k) = (log.clone(), keys.clone());
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                    let mut all = Vec::new();
                    for s in 0..3 {
                        let v = run
                            .step(&format!("s{s}"), async |key| {
                                l.add(s);
                                k.add(format!("{s} {key}"));
                                if s == crash {
                                    return never().await;
                                }
                                Ok(s * 10)
                            })
                            .await?;
                        all.push(v.to_string());
                    }
                    Ok(all.join(","))
                })
                .open()
                .await
                .unwrap();
            if crash == 0 {
                d.start("w", 1, &()).await.unwrap();
            }
            if crash < 3 {
                until(async || log.len() > crash as usize * 2).await;
                // A shared journal's workflows are free when the lease ends.
            } else {
                assert_eq!(d.call::<_, String>("w", 1, &()).await.unwrap(), "0,10,20");
            }
        });
    }
    // Every step ran to its end once, and began once more for its crash.
    assert_eq!(log.take(), ["0", "0", "1", "1", "2", "2"]);
    // The second time with the same idempotency key.
    let keys = keys.take();
    for pair in keys.chunks(2) {
        assert_eq!(pair[0], pair[1]);
    }
    assert!(keys[0] != keys[2] && keys[2] != keys[4]);
}

pub fn a_failing_step_is_tried_again_and_its_failure_kept<P: Place>(at: P) {
    let log = Log::default();
    life(async {
        let l = log.clone();
        let quick = Retry::new().first_wait(MS);
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                let mut tries = 0;
                let third = run
                    .step_with("third time", quick, async |_| {
                        tries += 1;
                        if tries < 3 {
                            return Err(Failure::new("not yet"));
                        }
                        Ok(tries)
                    })
                    .await?;
                assert_eq!(third, 3);
                let e = run
                    .step_with("in vain", quick.attempts(4), async |_| {
                        l.add("in vain");
                        Err::<(), _>(Failure::new("no luck"))
                    })
                    .await
                    .unwrap_err();
                assert_eq!(e.code(), Code::DurableStep);
                let text = e.to_string();
                assert!(text.contains("no luck (after 4 attempts)"), "{text}");
                let e = run
                    .step("for good", async |_| {
                        l.add("for good");
                        Err::<(), _>(Failure::permanent("card refused"))
                    })
                    .await
                    .unwrap_err();
                assert!(e.to_string().contains("card refused"), "{e}");
                // On to a crash: the replay sees the same failures.
                l.add("reached");
                if run.is_replaying() || l.len() < 7 {
                    run.step("crash", async |_| never::<Result<(), Failure>>().await)
                        .await?;
                }
                Err::<(), _>(e.into())
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        until(async || log.len() == 6).await;
    });
    assert_eq!(
        log.take(),
        ["in vain", "in vain", "in vain", "in vain", "for good", "reached"]
    );
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                let quick = Retry::never();
                let bad = async |_: &str| Err::<(), _>(Failure::new("ran again"));
                run.step_with("third time", quick, async |_| Ok(0)).await?;
                let a = run.step_with("in vain", quick, bad).await.unwrap_err();
                assert!(a.to_string().contains("after 4 attempts"), "{a}");
                let b = run.step_with("for good", quick, bad).await.unwrap_err();
                assert!(b.to_string().contains("card refused"), "{b}");
                Err::<(), _>(b.into())
            })
            .open()
            .await
            .unwrap();
        let e = d.call::<_, ()>("w", 1, &()).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableWorkflowFailed);
        assert!(e.to_string().contains("card refused"), "{e}");
        assert_eq!(d.status("w", 1).await.unwrap(), Some(Status::Failed));
        assert_eq!(
            code(d.output::<()>("w", 1).await),
            Code::DurableWorkflowFailed
        );
        // Asked for again, it is not run again.
        assert_eq!(d.start("w", 1, &()).await.unwrap(), Started::Before);
        assert!(d.stuck().is_empty());
    });
}

pub fn messages_come_in_order_and_once<P: Place>(at: P) {
    let log = Log::default();
    for crash in [true, false] {
        life(async {
            let l = log.clone();
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                    let a: Option<u64> = run.recv("n", LONG).await?;
                    let b: Option<u64> = run.recv("n", LONG).await?;
                    let text: Option<String> = run.recv("text", LONG).await?;
                    l.add(format!("{a:?} {b:?} {text:?}"));
                    if crash {
                        run.step("crash", async |_| never::<Result<(), Failure>>().await)
                            .await?;
                    }
                    let c: Option<u64> = run.recv("n", LONG).await?;
                    let none: Option<u64> = run.recv("n", 30 * MS).await?;
                    assert_eq!(none, None);
                    Ok(c.unwrap())
                })
                .open()
                .await
                .unwrap();
            assert_eq!(
                code(d.send("w", "nobody", "n", &1u64).await),
                Code::DurableNotRunning
            );
            if crash {
                d.start("w", 1, &()).await.unwrap();
                d.send("w", 1, "text", &"hello".to_owned()).await.unwrap();
                d.send_once("w", 1, "n", "first", &1u64).await.unwrap();
                d.send_once("w", 1, "n", "first", &100u64).await.unwrap();
                d.send("w", 1, "n", &2u64).await.unwrap();
                until(async || log.len() == 1).await;
            } else {
                // The key still counts after the message was taken.
                d.send_once("w", 1, "n", "first", &100u64).await.unwrap();
                d.send("w", 1, "n", &3u64).await.unwrap();
                assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 3);
                assert_eq!(
                    code(d.send("w", 1, "n", &4u64).await),
                    Code::DurableNotRunning
                );
                // Stored before: whoever sends it again learns that it is.
                d.send_once("w", 1, "n", "first", &4u64).await.unwrap();
                assert_eq!(
                    code(d.send_once("w", 1, "n", "second", &4u64).await),
                    Code::DurableNotRunning
                );
            }
        });
    }
    let line = "Some(1) Some(2) Some(\"hello\")";
    assert_eq!(log.take(), [line, line]);
}

pub fn messages_of_many_at_once_all_come_once<P: Place>(at: P) {
    const WORKFLOWS: u64 = 40;
    const SENDERS: u64 = 5;
    const EACH: u64 = 6;
    life(async {
        let d = builder(&at)
            .await
            .lease(LONG)
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                let mut got = Vec::new();
                for _ in 0..SENDERS * EACH {
                    let v: Option<u64> = run.recv("n", LONG).await?;
                    got.push(v.unwrap().to_string());
                }
                let more: Option<u64> = run.recv("n", MS).await?;
                assert_eq!(more, None);
                Ok(got.join(" "))
            })
            .open()
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for id in 0..WORKFLOWS {
            d.start("w", id, &()).await.unwrap();
        }
        for sender in 0..SENDERS {
            for id in 0..WORKFLOWS {
                let d = d.clone();
                tasks.push(giong::spawn(async move {
                    for n in 0..EACH {
                        let v = sender * 100 + n;
                        if n % 2 == 0 {
                            d.send("w", id, "n", &v).await.unwrap();
                        } else {
                            // Twice at once, and it is there once.
                            let key = v.to_string();
                            let (a, b) = (d.clone(), key.clone());
                            let again = giong::spawn(async move {
                                a.send_once("w", id, "n", &b, &v).await.unwrap();
                            });
                            d.send_once("w", id, "n", &key, &v).await.unwrap();
                            again.await.unwrap();
                        }
                        let nobody = d.send("w", id + WORKFLOWS, "n", &v).await;
                        assert_eq!(code(nobody), Code::DurableNotRunning);
                    }
                }));
            }
        }
        for t in tasks {
            t.await.unwrap();
        }
        // Sent one after the other, and stored together.
        let together = "together";
        d.start("w", together, &()).await.unwrap();
        let sends: Vec<_> = (0..SENDERS * EACH)
            .map(|v| {
                let d = d.clone();
                giong::spawn(async move { d.send("w", together, "n", &v).await })
            })
            .collect();
        for s in sends {
            s.await.unwrap().unwrap();
        }
        let got: String = d.call("w", together, &()).await.unwrap();
        let sent: Vec<String> = (0..SENDERS * EACH).map(|v| v.to_string()).collect();
        assert_eq!(got, sent.join(" "));
        for id in 0..WORKFLOWS {
            let got: String = d.call("w", id, &()).await.unwrap();
            let got: Vec<u64> = got.split(' ').map(|v| v.parse().unwrap()).collect();
            for sender in 0..SENDERS {
                let of: Vec<u64> = got.iter().copied().filter(|v| v / 100 == sender).collect();
                let sent: Vec<u64> = (0..EACH).map(|n| sender * 100 + n).collect();
                assert_eq!(of, sent, "{id}: {got:?}");
            }
        }
    });
}

/// A workflow that waits holds the memory of its future for as long as it
/// waits: 100,000 of them hold it 100,000 times.
pub fn a_wait_takes_little_memory<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                use std::mem::size_of_val;
                let mut sizes = vec![size_of_val(&run.recv::<u64>("t", LONG))];
                sizes.push(size_of_val(&run.join::<u64>("w", 1, LONG)));
                sizes.push(size_of_val(&run.sleep("s", LONG)));
                sizes.push(size_of_val(&run.step("s", async |_| Ok(1u64))));
                assert!(sizes.iter().all(|&n| n <= 1024), "{sizes:?}");
                Ok(())
            })
            .open()
            .await
            .unwrap();
        d.call::<_, ()>("w", 1, &()).await.unwrap();
    });
}

pub fn a_wait_ends_when_it_first_should<P: Place>(at: P) {
    let start = Instant::now();
    let nap = 3000 * MS;
    let log = Log::default();
    for crash in [true, false] {
        life(async {
            let log = log.clone();
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                    run.sleep("nap", nap).await?;
                    let none: Option<u64> = run.recv("n", 50 * MS).await?;
                    log.add(run.id());
                    Ok(none.is_none())
                })
                .workflow("after", async |run: &mut Run<P::J>, _: ()| {
                    Ok(run.step("s", async |_| Ok(())).await?)
                })
                .open()
                .await
                .unwrap();
            if crash {
                d.start("w", 1, &()).await.unwrap();
                // Its record is stored after the one of when the nap ends.
                d.call::<_, ()>("after", 1, &()).await.unwrap();
                giong::time::sleep(nap / 2).await;
            } else {
                d.start("w", 2, &()).await.unwrap();
                for id in 1..3 {
                    assert!(d.call::<_, bool>("w", id, &()).await.unwrap());
                }
            }
        });
    }
    let took = start.elapsed();
    assert!(took >= nap * 3 / 2 + 50 * MS, "{took:?}");
    // The nap that began in the life before was not begun again.
    assert_eq!(log.take(), ["1", "2"]);
}

pub fn workflows_start_join_and_send_to_others<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("parent", async move |run: &mut Run<P::J>, n: u64| {
                for i in 0..n {
                    run.start("child", format!("{}-{i}", run.id()), &i).await?;
                }
                let mut all = 0;
                for i in 0..n {
                    let id = format!("{}-{i}", run.id());
                    run.send("child", &id, "go", &(i * 100)).await?;
                    all += run.join::<u64>("child", &id, LONG).await?.unwrap();
                }
                // It starts, joins and sends to those that are done, too.
                run.start("child", format!("{}-0", run.id()), &0u64).await?;
                let e = run
                    .start("child", format!("{}-0", run.id()), &9u64)
                    .await
                    .unwrap_err();
                assert_eq!(e.code(), Code::DurableAlreadyStarted);
                let gone = run.send("child", format!("{}-0", run.id()), "go", &1u64);
                assert_eq!(gone.await.unwrap_err().code(), Code::DurableNotRunning);
                run.start("bad", "x", &()).await?;
                let e = run.join::<()>("bad", "x", LONG).await.unwrap_err();
                assert_eq!(e.code(), Code::DurableWorkflowFailed);
                assert!(e.to_string().contains("it was bad"), "{e}");
                let none = run.join::<()>("bad", "never started", 20 * MS).await?;
                assert_eq!(none, None);
                Ok(all)
            })
            .workflow("child", async move |run: &mut Run<P::J>, n: u64| {
                let more: u64 = run.recv("go", LONG).await?.unwrap();
                run.step("work", async |_| Ok(n + more))
                    .await
                    .map_err(Failure::from)
            })
            .workflow("bad", async move |_: &mut Run<P::J>, _: ()| {
                Err::<(), _>(Failure::new("it was bad"))
            })
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, u64>("parent", "p", &5u64).await.unwrap(), 1010);
    });
}

pub fn versions_keep_workflows_on_their_path<P: Place>(at: P) {
    // Started by the first code, which has no `version`.
    let log = Log::default();
    life(async {
        let past = log.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                run.step("old", async |_| Ok(1u32)).await?;
                run.step("next", async |_| Ok(())).await?;
                past.add("the change");
                let go: Option<()> = run.recv("go", LONG).await?;
                assert!(go.is_some());
                Ok(0u32)
            })
            .open()
            .await
            .unwrap();
        d.start("w", "old", &()).await.unwrap();
        until(async || log.len() == 1).await;
        assert_eq!(d.versions("w", "x").await.unwrap().unrecorded, 1);
    });
    let code = |latest: u32| {
        async move |run: &mut Run<P::J>, _: ()| {
            run.step("old", async |_| Ok(1u32)).await?;
            let v = run.version("tax", latest).await?;
            if v >= 1 {
                run.step("tax", async |_| Ok(())).await?;
            }
            run.step("next", async |_| Ok(())).await?;
            let go: Option<()> = run.recv("go", LONG).await?;
            assert!(go.is_some());
            Ok(v)
        }
    };
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", code(1))
            .open()
            .await
            .unwrap();
        d.start("w", "one", &()).await.unwrap();
        until(async || {
            let v = d.versions("w", "tax").await.unwrap();
            v.recorded == [(1, 1)] && v.unrecorded == 1
        })
        .await;
    });
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", code(2))
            // A name that begins as the other does is not counted with it.
            .workflow("w2", code(2))
            .open()
            .await
            .unwrap();
        d.start("w", "two", &()).await.unwrap();
        d.start("w2", "other", &()).await.unwrap();
        until(async || {
            let v = d.versions("w", "tax").await.unwrap();
            v.recorded == [(1, 1), (2, 1)] && v.unrecorded == 1
        })
        .await;
        for (id, version) in [("old", 0u32), ("one", 1), ("two", 2)] {
            d.send("w", id, "go", &()).await.unwrap();
            assert_eq!(d.call::<_, u32>("w", id, &()).await.unwrap(), version);
        }
        assert_eq!(
            d.versions("w", "tax").await.unwrap(),
            Versions::default(),
            "finished ones are not counted"
        );
    });
}

pub fn a_forgotten_id_is_a_new_workflow<P: Place>(at: P) {
    let log = Log::default();
    life(async {
        let l = log.clone();
        let d = builder(&at)
            .await
            .lease(LONG)
            .workflow("w", async move |run: &mut Run<P::J>, n: u64| {
                run.step("key", async |key| {
                    l.add(key);
                    Ok(())
                })
                .await?;
                // Only this one is sent none.
                let wait = if n == 11 { 20 * MS } else { LONG };
                let got: Option<u64> = run.recv("n", wait).await?;
                Ok(got.unwrap_or(n))
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &10u64).await.unwrap();
        d.send_once("w", 1, "n", "k", &77u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &10u64).await.unwrap(), 77);
        assert_eq!(d.forget(Duration::MAX).await.unwrap(), 0);
        assert_eq!(d.forget(Duration::from_secs(3600)).await.unwrap(), 0);
        d.start("w", 2, &20u64).await.unwrap();
        giong::time::sleep(2 * MS).await;
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 1);
        assert_eq!(d.status("w", 1).await.unwrap(), None);
        assert_eq!(d.output::<u64>("w", 1).await.unwrap(), None);
        // The running one is still there.
        d.send("w", 2, "n", &20u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 2, &20u64).await.unwrap(), 20);
        // Nothing of the first run is left: not its message, nor the
        // message's key, nor its idempotency keys.
        assert_eq!(d.start("w", 1, &11u64).await.unwrap(), Started::Now);
        assert_eq!(d.call::<_, u64>("w", 1, &11u64).await.unwrap(), 11);
        d.forget(Duration::ZERO).await.unwrap();
        d.start("w", 1, &12u64).await.unwrap();
        d.send_once("w", 1, "n", "k", &78u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &12u64).await.unwrap(), 78);
    });
    let mut keys = log.take();
    assert_eq!(keys.len(), 4);
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 4);
}

pub fn finished_workflows_are_forgotten_in_time<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", sum)
            .forget_after(200 * MS)
            .open()
            .await
            .unwrap();
        let start = Instant::now();
        d.call::<_, u64>("w", 1, &1u64).await.unwrap();
        let status = d.status("w", 1).await.unwrap();
        // Forgotten by now only if the machine stood still for that long.
        let early = start.elapsed() < 200 * MS;
        assert!(status == Some(Status::Done) || status.is_none() && !early);
        until(async || d.status("w", 1).await.unwrap().is_none()).await;
    });
}

pub fn a_workflow_whose_code_is_wrong_is_stuck_until_it_is_right<P: Place>(at: P) {
    // What each of these does the first time; then the code is put right.
    let ids = ["other step", "ends early", "panics", "drops a step", "fine"];
    let log = Log::default();
    let right = || {
        let log = log.clone();
        async move |run: &mut Run<P::J>, _: String| {
            run.step("a", async |_| Ok(1u32)).await?;
            run.step("b", async |_| Ok(2u32)).await?;
            log.add("both");
            let go: Option<u32> = run.recv("go", LONG).await?;
            Ok(go.unwrap())
        }
    };
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", right())
            .open()
            .await
            .unwrap();
        for id in ids {
            d.start("w", id, &id.to_owned()).await.unwrap();
        }
        until(async || log.len() >= ids.len()).await;
    });
    life(async {
        let d = builder(&at)
            .await
            .lease(LONG)
            .workflow("w", async |run: &mut Run<P::J>, id: String| {
                run.step("a", async |_| Ok(0u32)).await?;
                match &*id {
                    "other step" => run.step("c", async |_| Ok(2u32)).await?,
                    "ends early" => return Ok(0u32),
                    "panics" => panic!("oh no"),
                    _ => run.step("b", async |_| Ok(2u32)).await?,
                };
                let go: Option<u32> = run.recv("go", LONG).await?;
                if id == "drops a step" {
                    let slow = run.step("slow", async |_| never::<Result<(), Failure>>().await);
                    let _ = giong::time::timeout(5 * MS, slow).await;
                    run.step("after", async |_| Ok(())).await?;
                }
                Ok(go.unwrap())
            })
            .open()
            .await
            .unwrap();
        // Taken over once the lease of the first life ran out.
        until(async || d.stuck().len() == 3).await;
        for id in ids {
            d.send("w", id, "go", &7u32).await.unwrap();
        }
        assert_eq!(
            d.call::<_, u32>("w", "fine", &"fine".to_owned())
                .await
                .unwrap(),
            7
        );
        until(async || d.stuck().len() == 4).await;
        for stuck in d.stuck() {
            assert_eq!(stuck.workflow, "w");
            let (code, what) = match &*stuck.id {
                "other step" => (
                    Code::DurableDivergence,
                    "asked for step 2 \"c\", but its journal has step 2 \"b\" there",
                ),
                "ends early" => (Code::DurableDivergence, "returned before step 2 \"b\""),
                "panics" => (Code::DurablePanicked, "oh no"),
                "drops a step" => (Code::DurableDivergence, "dropped its step"),
                other => panic!("{other} is not stuck"),
            };
            assert_eq!(stuck.error.code(), code, "{}", stuck.error);
            assert!(stuck.error.to_string().contains(what), "{}", stuck.error);
            // Whoever asks for it hears why.
            let e = d.call::<_, u32>("w", &stuck.id, &stuck.id).await;
            assert_eq!(e.unwrap_err().code(), code);
            assert_eq!(d.status("w", &stuck.id).await.unwrap(), Some(Status::Stuck));
        }
        assert_eq!(d.running(), 0);
        d.shutdown(Duration::ZERO).await.unwrap();
    });
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", right())
            .open()
            .await
            .unwrap();
        for id in ids {
            assert_eq!(d.call::<_, u32>("w", id, &id.to_owned()).await.unwrap(), 7);
        }
        assert!(d.stuck().is_empty());
    });
}

/// Whichever worker is asked says why a workflow cannot go on.
pub fn a_call_on_another_worker_hears_what_is_wrong<P: Place>(at: P) {
    if !P::SHARED {
        return;
    }
    life(async {
        let open = async || {
            builder(&at)
                .await
                .lease(LONG)
                .workflow("w", async |run: &mut Run<P::J>, late: bool| {
                    run.step("a", async |_| Ok(())).await?;
                    if late {
                        run.sleep("a while", 60 * MS).await?;
                    }
                    if giong::try_worker_id().is_some() {
                        panic!("oh no\0");
                    }
                    Ok(())
                })
                .open()
                .await
                .unwrap()
        };
        let (a, b) = (open().await, open().await);
        for late in [false, true] {
            a.start("w", u32::from(late), &late).await.unwrap();
            // At once, or while the call waits.
            until(async || late || a.stuck().len() == 1).await;
            for d in [&b, &a] {
                let e = d.call::<_, ()>("w", u32::from(late), &late).await;
                let e = e.unwrap_err();
                assert_eq!(e.code(), Code::DurablePanicked);
                assert!(e.message().contains("panicked: oh no"), "{e}");
                // Who asks for something else hears that instead.
                let other = d.call::<_, ()>("w", u32::from(late), &!late).await;
                assert_eq!(code(other), Code::DurableAlreadyStarted);
                let status = d.status("w", u32::from(late)).await.unwrap();
                assert_eq!(status, Some(Status::Stuck));
                assert_eq!(d.output::<()>("w", u32::from(late)).await.unwrap(), None);
            }
        }
        // It is still another's: only that one lists it.
        assert_eq!((a.stuck().len(), b.stuck().len()), (2, 0));
        // Once that one is gone, this one tries.
        a.shutdown(Duration::ZERO).await.unwrap();
        until(async || b.stuck().len() == 2).await;
    });
}

/// A message of another type than the workflow asks for is the workflow's to
/// deal with, now and on every replay.
pub fn a_message_of_another_type_is_told<P: Place>(at: P) {
    for later in [false, true] {
        life(async {
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                    let e = run.recv::<u32>("t", LONG).await.unwrap_err();
                    let next: Option<u32> = run.recv("t", LONG).await?;
                    run.step("got both", async |_| Ok(())).await?;
                    if !later {
                        never::<()>().await;
                    }
                    Ok((format!("{:?} {}", e.code(), e.message()), next))
                })
                .open()
                .await
                .unwrap();
            if !later {
                d.start("w", 1, &()).await.unwrap();
                d.send("w", 1, "t", &"seven".to_owned()).await.unwrap();
                d.send("w", 1, "t", &7u32).await.unwrap();
                until(async || d.versions("w", "none").await.is_ok()).await;
                giong::time::sleep(100 * MS).await;
                return;
            }
            let (e, next) = d
                .call::<_, (String, Option<u32>)>("w", 1, &())
                .await
                .unwrap();
            assert!(e.contains("a String") && e.contains("u32"), "{e}");
            assert!(e.contains("workflow w/1 received on \"t\""), "{e}");
            assert_eq!(next, Some(7));
        });
    }
}

/// A workflow is not started with what its code cannot read: it would be
/// stuck from its first moment, and its id taken.
pub fn an_input_of_another_type_starts_nothing<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("child", async |_: &mut Run<P::J>, n: i64| Ok(n))
            .workflow("parent", async |run: &mut Run<P::J>, _: ()| {
                run.start("child", "c", &7u8).await?;
                Ok(())
            })
            .open()
            .await
            .unwrap();
        let told = |e: Error| {
            assert_eq!(e.code(), Code::DurableDecode, "{e}");
            let what = "input given for workflow child/c is an i32 of 4 bytes";
            assert!(e.message().contains(what), "{e}");
            assert!(e.message().contains("asks for i64"), "{e}");
        };
        told(d.start("child", "c", &7).await.unwrap_err());
        told(d.call::<_, i64>("child", "c", &7).await.unwrap_err());
        assert_eq!(d.status("child", "c").await.unwrap(), None);
        // In a workflow it is this code's mistake: the next deploy goes on.
        let e = d.call::<_, ()>("parent", 1, &()).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableDecode, "{e}");
        assert_eq!(d.status("child", "c").await.unwrap(), None);
        assert_eq!(d.call::<_, i64>("child", "c", &7i64).await.unwrap(), 7);
        let e = d.output::<String>("child", "c").await.unwrap_err();
        assert!(e.message().contains("output of workflow child/c"), "{e}");
    });
}

/// A deploy that changes the type of a step says which one it is.
pub fn a_step_of_another_type_is_named<P: Place>(at: P) {
    life(async {
        let log = Log::default();
        let done = log.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                run.step("a", async |_| Ok(1u8)).await?;
                run.step("b\0", async |_| Ok(2i64)).await?;
                done.add("both recorded");
                never::<()>().await;
                Ok(())
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        until(async || log.len() == 1).await;
    });
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async |run: &mut Run<P::J>, _: ()| {
                run.step("a", async |_| Ok(1u8)).await?;
                run.step("b\0", async |_| Ok(2i32)).await?;
                Ok(())
            })
            .open()
            .await
            .unwrap();
        until(async || d.stuck().len() == 1).await;
        let e = &d.stuck()[0].error;
        assert_eq!(e.code(), Code::DurableDecode);
        let what = r#"step 2 "b\0" of workflow w/1 recorded an i64 of 8 bytes"#;
        assert!(e.message().contains(what), "{e}");
    });
}

/// The first answer about a change is the answer for the whole workflow: in
/// each turn of a loop, and wherever else it is asked for.
pub fn a_change_has_one_version_in_a_workflow<P: Place>(at: P) {
    let log = Log::default();
    let past = log.clone();
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                for turn in 0..2u32 {
                    run.step("bill", async |_| Ok(turn)).await?;
                }
                past.add("two turns");
                never::<()>().await;
                Ok(Vec::new())
            })
            .open()
            .await
            .unwrap();
        d.start("w", "old", &()).await.unwrap();
        until(async || log.len() == 1).await;
    });
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut Run<P::J>, _: ()| {
                let mut seen = Vec::new();
                for turn in 0..4u32 {
                    let v = run.version("tax", 2).await?;
                    if v >= 1 {
                        run.step("tax", async |_| Ok(())).await?;
                    }
                    seen.push(v as u8);
                    run.step("bill", async |_| Ok(turn)).await?;
                    if turn == 2 {
                        run.recv::<()>("go", LONG).await?;
                    }
                }
                seen.push(run.version("tax", 1).await? as u8);
                Ok(seen)
            })
            .open()
            .await
            .unwrap();
        d.start("w", "new", &()).await.unwrap();
        until(async || {
            let v = d.versions("w", "tax").await.unwrap();
            v.recorded == [(2, 1)] && v.unrecorded == 1
        })
        .await;
        for (id, version) in [("old", 0), ("new", 2)] {
            d.send("w", id, "go", &()).await.unwrap();
            let seen: Vec<u8> = d.call("w", id, &()).await.unwrap();
            assert_eq!(seen, [version; 5], "{id}");
        }
    });
}

pub fn unregistered_workflows_are_left_alone<P: Place>(at: P) {
    let wait = async |run: &mut Run<P::J>, _: ()| {
        let go: Option<u32> = run.recv("go", LONG).await?;
        Ok(go.unwrap())
    };
    life(async {
        let d = builder(&at)
            .await
            .workflow("a", wait)
            .workflow("b", wait)
            .open()
            .await
            .unwrap();
        for i in 0..3 {
            d.start("a", i, &()).await.unwrap();
            d.start("b", i, &()).await.unwrap();
        }
    });
    for (mine, other) in [("a", "b"), ("b", "a")] {
        life(async {
            let d = builder(&at)
                .await
                .workflow(mine, wait)
                .open()
                .await
                .unwrap();
            until(async || d.running() == 3).await;
            // Those of the other name can be asked about, not run.
            let expected = if mine == "a" {
                Status::Running
            } else {
                Status::Done
            };
            assert_eq!(d.status(other, 0).await.unwrap(), Some(expected));
            assert_eq!(
                code(d.call::<_, u32>(other, 0, &()).await),
                Code::DurableUnknownWorkflow
            );
            for i in 0..3u32 {
                d.send(mine, i, "go", &i).await.unwrap();
                assert_eq!(d.call::<_, u32>(mine, i, &()).await.unwrap(), i);
            }
        });
    }
}

pub fn starts_of_one_id_at_once_start_it_once<P: Place>(at: P) {
    let log = Log::default();
    life(async {
        let l = log.clone();
        let d = builder(&at)
            .await
            .lease(LONG)
            .workflow("w", async move |run: &mut Run<P::J>, n: u64| {
                let l = l.clone();
                run.step("s", async |_| {
                    l.add(n);
                    Ok(n)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        let mut starts = Vec::new();
        for id in 0..20u64 {
            for call in 0..4 {
                let d = d.clone();
                starts.push(giong::spawn(async move {
                    if call % 2 == 0 {
                        let s = d.start("w", id, &id).await.unwrap();
                        u32::from(s == Started::Now)
                    } else {
                        assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), id);
                        0
                    }
                }));
            }
        }
        let mut now = 0;
        for s in starts {
            now += s.await.unwrap();
        }
        assert_eq!(now, 20);
        for id in 0..20u64 {
            assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), id);
        }
        // With two inputs only one of them can be it.
        let starts = [1u64, 2].map(|n| {
            let d = d.clone();
            giong::spawn(async move { d.start("w", "two inputs", &n).await })
        });
        let [one, two] = starts;
        assert_eq!(one.await.unwrap().unwrap(), Started::Now);
        assert_eq!(code(two.await.unwrap()), Code::DurableAlreadyStarted);
        let out: u64 = d.call("w", "two inputs", &1u64).await.unwrap();
        assert_eq!(out, 1);
    });
    assert_eq!(log.take().len(), 21);
}

/// What an id sent before it was forgotten is not taken for what it sends
/// when it is used again.
pub fn a_forgotten_id_sends_again<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("from", async |run: &mut Run<P::J>, n: u64| {
                run.send("to", 1, "n", &n).await?;
                Ok(())
            })
            .workflow("to", async |run: &mut Run<P::J>, _: ()| {
                let a: Option<u64> = run.recv("n", LONG).await?;
                let b: Option<u64> = run.recv("n", LONG).await?;
                Ok((a, b))
            })
            .open()
            .await
            .unwrap();
        d.start("to", 1, &()).await.unwrap();
        for n in 1..3u64 {
            d.call::<_, ()>("from", 1, &n).await.unwrap();
            if n == 1 {
                giong::time::sleep(2 * MS).await;
                assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 1);
            }
        }
        let got: (Option<u64>, Option<u64>) = d.call("to", 1, &()).await.unwrap();
        assert_eq!(got, (Some(1), Some(2)));
    });
}

/// The longest time there is means no end, not one that has passed.
pub fn a_wait_can_be_for_ever<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("sleep", async |run: &mut Run<P::J>, _: ()| {
                run.sleep("on", Duration::MAX).await?;
                Ok(())
            })
            .workflow("recv", async |run: &mut Run<P::J>, _: ()| {
                let got: Option<u64> = run.recv("n", Duration::MAX).await?;
                Ok(got)
            })
            .workflow("join", async |run: &mut Run<P::J>, _: ()| {
                let got: Option<Option<u64>> = run.join("recv", 1, Duration::MAX).await?;
                Ok(got.flatten())
            })
            .open()
            .await
            .unwrap();
        for name in ["sleep", "recv", "join"] {
            d.start(name, 1, &()).await.unwrap();
        }
        giong::time::sleep(100 * MS).await;
        assert_eq!(d.running(), 3);
        d.send("recv", 1, "n", &5u64).await.unwrap();
        for name in ["recv", "join"] {
            let got: Option<u64> = d.call(name, 1, &()).await.unwrap();
            assert_eq!(got, Some(5));
        }
        assert_eq!(d.status("sleep", 1).await.unwrap(), Some(Status::Running));
        assert!(d.stuck().is_empty());
    });
}

pub fn ids_and_values_of_any_kind_come_back<P: Place>(at: P) {
    let long = "x".repeat(510);
    let ids = ["a/b", "é中🦀", " ", "'; DROP TABLE x; --", "%_\\", &long];
    // The first life ends long before the second sends, on a busy machine.
    let hour = Duration::from_secs(3600);
    let big = vec![0xa5u8; if cfg!(giong_tsan) { 2 << 20 } else { 70 << 20 }];
    type All = (Option<String>, (i64, bool), Vec<u8>, f64);
    let value: All = (
        Some("\0 NUL and é".to_owned()),
        (i64::MIN, true),
        vec![0, 255, 1],
        -0.5,
    );
    for later in [false, true] {
        let (value, big) = (value.clone(), big.clone());
        life(async {
            let sent = big.clone();
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, v: All| {
                    let v = run.step("echo", async |_| Ok(v.clone())).await?;
                    let go: Option<()> = run.recv("go", hour).await?;
                    assert!(go.is_some());
                    Ok(v)
                })
                .workflow("big", async move |run: &mut Run<P::J>, v: Vec<u8>| {
                    let sum = |v: &[u8]| v.iter().map(|&b| u64::from(b)).sum::<u64>();
                    let echo = run.step("echo", async |_| Ok(v.clone())).await?;
                    let got: Option<Vec<u8>> = run.recv("big", hour).await?;
                    let ok = echo == sent && got.is_some_and(|g| g == sent);
                    assert!(ok, "{} is not it", sum(&echo));
                    Ok(echo)
                })
                .open()
                .await
                .unwrap();
            if later {
                for id in ids {
                    d.send("w", id, "go", &()).await.unwrap();
                    let out: All = d.call("w", id, &value).await.unwrap();
                    assert_eq!(out, value);
                }
                d.send("big", 1, "big", &big).await.unwrap();
                assert!(d.call::<_, Vec<u8>>("big", 1, &big).await.unwrap() == big);
                assert!(d.output("big", 1).await.unwrap() == Some(big));
            } else {
                for id in ids {
                    d.start("w", id, &value).await.unwrap();
                }
                d.start("big", 1, &big).await.unwrap();
                until(async || d.versions("big", "x").await.unwrap().unrecorded == 1).await;
                // Its step is written by then, or runs again.
                giong::time::sleep(500 * MS).await;
                assert_eq!(code(d.start("w", "", &value).await), Code::DurableConfig);
                assert_eq!(
                    code(d.start("w", "x".repeat(511), &value).await),
                    Code::DurableConfig
                );
                for bad in ["a\0b".to_owned(), "x".repeat(513)] {
                    assert_eq!(code(d.send("big", 1, &bad, &()).await), Code::DurableConfig);
                    let sent = d.send_once("big", 1, "t", &bad, &()).await;
                    assert_eq!(code(sent), Code::DurableConfig);
                }
            }
        });
    }
}

/// What a log line may hold says where things stand, and no secret.
pub fn everything_can_be_printed<P: Place>(at: P) {
    life(async {
        let b = builder(&at)
            .await
            .workflow("w", async |run: &mut Run<P::J>, _: String| {
                Ok(format!("{run:?}"))
            });
        assert!(format!("{b:?}").contains("lease: 300ms"));
        let d = b.open().await.unwrap();
        let input = "a secret".to_owned();
        let run: String = d.call("w", "id 7", &input).await.unwrap();
        assert!(run.contains("\"id 7\"") && !run.contains("secret"), "{run}");
        let d = format!("{d:?} {:?}", d.journal());
        assert!(d.contains("Journal") && !d.contains("secret"), "{d}");
        assert!(!d.contains("postgres"), "a URL may have a password: {d}");
    });
}

pub fn many_at_once_all_finish<P: Place>(at: P) {
    const N: u64 = 2_000;
    for crash in [true, false] {
        life(async {
            let left = Rc::new(Cell::new(0));
            let count = left.clone();
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut Run<P::J>, n: u64| {
                    let mut v = n;
                    for s in ["a", "b", "c"] {
                        v = run.step(s, async |_| Ok(v + 1)).await?;
                        count.set(count.get() + 1);
                    }
                    Ok(v)
                })
                .open()
                .await
                .unwrap();
            let mut calls = Vec::new();
            for n in 0..N {
                let d = d.clone();
                calls.push(giong::spawn(async move {
                    d.call::<_, u64>("w", n, &n).await.unwrap()
                }));
            }
            if crash {
                until(async || left.get() > N / 2).await;
                return;
            }
            for (n, call) in (0..N).zip(calls) {
                assert_eq!(call.await.unwrap(), n + 3);
            }
            // A call may read in the journal how a workflow ended before the
            // worker that ran it hears that this is written.
            until(async || d.running() == 0).await;
        });
    }
}

pub fn a_shutdown_ends_steps_and_begins_none<P: Place>(at: P) {
    let log = Log::default();
    let work = |log: &Log| {
        let log = log.clone();
        async move |run: &mut Run<P::J>, slow: bool| {
            for s in ["one", "two"] {
                let log = log.clone();
                run.step(s, async |_| {
                    log.add(format!("{s} began"));
                    giong::time::sleep(if slow { LONG } else { 80 * MS }).await;
                    log.add(format!("{s} ended"));
                    Ok(())
                })
                .await?;
            }
            Ok(())
        }
    };
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", work(&log))
            // Far longer than the test: what comes next does not wait for
            // it to run out.
            .lease(Duration::from_secs(600))
            .open()
            .await
            .unwrap();
        d.start("w", 1, &false).await.unwrap();
        let caller = {
            let d = d.clone();
            giong::spawn(async move { d.call::<_, ()>("w", 1, &false).await })
        };
        until(async || log.len() > 0).await;
        d.shutdown(LONG).await.unwrap();
        assert_eq!(log.take(), ["one began", "one ended"]);
        assert_eq!(code(caller.await.unwrap()), Code::DurableClosed);
        assert_eq!(code(d.start("w", 2, &false).await), Code::DurableClosed);
        assert_eq!(
            code(d.call::<_, ()>("w", 2, &false).await),
            Code::DurableClosed
        );
        d.shutdown(LONG).await.unwrap();
        giong::time::sleep(100 * MS).await;
        assert_eq!(log.len(), 0);
    });
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", work(&log))
            .open()
            .await
            .unwrap();
        d.call::<_, ()>("w", 1, &false).await.unwrap();
        assert_eq!(log.take(), ["two began", "two ended"]);
        assert_eq!(d.status("w", 2).await.unwrap(), None);
        // A step longer than the grace is dropped.
        d.start("w", 3, &true).await.unwrap();
        until(async || log.len() > 0).await;
        let asked = Instant::now();
        d.shutdown(5 * MS).await.unwrap();
        assert!(asked.elapsed() < LONG / 2, "{:?}", asked.elapsed());
        giong::time::sleep(100 * MS).await;
        assert_eq!(log.take(), ["one began"]);
    });
}

/// Workflows run under none of what the caller has: not its deadline, nor
/// the end of its task.
pub fn a_workflow_does_not_depend_on_its_caller<P: Place>(at: P) {
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async |run: &mut Run<P::J>, n: u64| {
                run.step("slow", async |_| {
                    giong::time::sleep(80 * MS).await;
                    Ok(n + 1)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        let call = d.call::<_, u64>("w", 1, &1u64);
        assert!(giong::time::timeout(20 * MS, call).await.is_err());
        assert_eq!(d.running(), 1);
        assert_eq!(d.call::<_, u64>("w", 1, &1u64).await.unwrap(), 2);
    });
}

#[macro_export]
macro_rules! suite {
    ($place:ty) => {
        $crate::suite!(@cases $place,
            an_id_runs_once_and_keeps_its_output
            a_crash_loses_no_step_and_repeats_none
            a_failing_step_is_tried_again_and_its_failure_kept
            messages_come_in_order_and_once
            messages_of_many_at_once_all_come_once
            a_wait_ends_when_it_first_should
            a_wait_takes_little_memory
            workflows_start_join_and_send_to_others
            versions_keep_workflows_on_their_path
            a_forgotten_id_is_a_new_workflow
            finished_workflows_are_forgotten_in_time
            a_workflow_whose_code_is_wrong_is_stuck_until_it_is_right
            a_call_on_another_worker_hears_what_is_wrong
            a_message_of_another_type_is_told
            an_input_of_another_type_starts_nothing
            a_step_of_another_type_is_named
            a_change_has_one_version_in_a_workflow
            unregistered_workflows_are_left_alone
            starts_of_one_id_at_once_start_it_once
            a_forgotten_id_sends_again
            a_wait_can_be_for_ever
            ids_and_values_of_any_kind_come_back
            everything_can_be_printed
            many_at_once_all_finish
            a_shutdown_ends_steps_and_begins_none
            a_workflow_does_not_depend_on_its_caller
        );
    };
    (@cases $place:ty, $($case:ident)*) => {$(
        #[test]
        fn $case() {
            use $crate::common::suite::Place as _;
            if let Some(at) = <$place>::new(stringify!($case)) {
                $crate::common::suite::$case(at);
            }
        }
    )*};
}
