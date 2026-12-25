//! The engine over PostgreSQL.
#![cfg(all(unix, feature = "postgres"))]

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use common::suite::{builder, life, never, until, Log, Place, LONG, MS};
use giong_durable::postgres::{PgJournal, INBOX, STEPS, WORKERS, WORKFLOWS};
use giong_durable::{Code, Durable, Failure, Retry, Run, Status};
use giong_postgres::{Config, Pool};

type PgRun = Run<PgJournal>;

/// A database of its own for each test.
struct Pg {
    url: String,
}

impl Place for Pg {
    type J = PgJournal;
    const SHARED: bool = true;

    fn new(test: &str) -> Option<Self> {
        let admin = common::pg::url("postgres")?;
        // PostgreSQL cuts a name at 63 bytes.
        let name: String = format!("d_{}_{test}", std::process::id())
            .chars()
            .take(63)
            .collect();
        giong::block_on(async {
            let c = pool(&admin);
            c.batch_execute(&format!("DROP DATABASE IF EXISTS {name}"))
                .await
                .unwrap();
            c.batch_execute(&format!("CREATE DATABASE {name}"))
                .await
                .unwrap();
        });
        let url = common::pg::url(&name)?;
        giong::block_on(async {
            PgJournal::migrate(&pool(&url)).await.unwrap();
        });
        Some(Pg { url })
    }

    async fn journal(&self) -> PgJournal {
        PgJournal::new(pool(&self.url))
    }
}

fn pool(url: &str) -> Pool {
    Pool::new(Config::from_url(url).unwrap(), 8)
}

suite!(Pg);

impl Pg {
    fn sql(&self, sql: &str) {
        let (url, sql) = (self.url.clone(), sql.to_owned());
        giong::block_on(async move { pool(&url).batch_execute(&sql).await.unwrap() });
    }
}

async fn number(p: &Pool, sql: &str) -> i64 {
    p.query_one(sql, &[]).await.unwrap().get(0).unwrap()
}

/// What a step writes in its transaction and its record are one: a crash in
/// the step undoes the write, and the write is there once in the end.
#[test]
fn a_transactional_step_writes_once() {
    let Some(at) = Pg::new("tx_step") else { return };
    at.sql("CREATE TABLE stock (n BIGINT); INSERT INTO stock VALUES (10)");
    let log = Log::default();
    for life_no in 0..3 {
        life(async {
            let l = log.clone();
            let d = builder(&at)
                .await
                .workflow("w", async move |run: &mut PgRun, by: i64| {
                    let mut left = 0i64;
                    for s in ["first", "second"] {
                        left = run
                            .tx_step(s, async |tx| {
                                l.add(s);
                                let row = tx
                                    .query_one("UPDATE stock SET n = n - $1 RETURNING n", &[&by])
                                    .await?;
                                if l.len() == life_no + 1 && life_no < 2 {
                                    return never().await;
                                }
                                Ok(row.get(0)?)
                            })
                            .await?;
                    }
                    Ok(left)
                })
                .open()
                .await
                .unwrap();
            let p = d.journal().pool().clone();
            if life_no < 2 {
                if life_no == 0 {
                    // Recorded with the first step, which does not commit:
                    // nobody knows of it.
                    let call = d.call::<_, i64>("w", 1, &3i64);
                    assert!(giong::time::timeout(100 * MS, call).await.is_err());
                    assert_eq!(d.status("w", 1).await.unwrap(), None);
                    assert_eq!(number(&p, "SELECT n FROM stock").await, 10);
                    // Another workflow is durable before its step.
                    d.start("w", 2, &3i64).await.unwrap();
                    log.take();
                } else {
                    until(async || log.len() == 2).await;
                    giong::time::sleep(50 * MS).await;
                    assert_eq!(number(&p, "SELECT n FROM stock").await, 7);
                }
            } else {
                assert_eq!(d.call::<_, i64>("w", 2, &3i64).await.unwrap(), 4);
                assert_eq!(number(&p, "SELECT n FROM stock").await, 4);
            }
        });
    }
}

/// A step's transaction is rolled back when the step fails, for whatever
/// reason, and tried again.
#[test]
fn a_failed_transactional_step_leaves_nothing() {
    let Some(at) = Pg::new("tx_step_fails") else {
        return;
    };
    at.sql(
        "CREATE TABLE t (step TEXT, n BIGINT);
         CREATE TABLE parent (id BIGINT PRIMARY KEY);
         CREATE TABLE child (id BIGINT REFERENCES parent DEFERRABLE INITIALLY DEFERRED)",
    );
    life(async {
        let quick = Retry::new().first_wait(MS);
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                let write = async |tx: &giong_postgres::Transaction<'_>, step: &str, n: i64| {
                    tx.execute("INSERT INTO t VALUES ($1, $2)", &[&step, &n])
                        .await
                };
                let mut n = 0i64;
                let tries = run
                    .tx_step_with("the body fails", quick, async |tx| {
                        n += 1;
                        write(tx, "body", n).await?;
                        if n < 3 {
                            return Err(Failure::new("not yet"));
                        }
                        Ok(n)
                    })
                    .await?;
                assert_eq!(tries, 3);
                let mut n = 0i64;
                run.tx_step_with("a statement fails", quick, async |tx| {
                    n += 1;
                    write(tx, "statement", n).await?;
                    if n < 2 {
                        tx.execute("SELECT 1 / 0", &[]).await?;
                    }
                    Ok(())
                })
                .await?;
                let mut n = 0i64;
                run.tx_step_with("the commit fails", quick, async |tx| {
                    n += 1;
                    write(tx, "commit", n).await?;
                    tx.execute("INSERT INTO child VALUES ($1)", &[&n]).await?;
                    if n == 2 {
                        tx.execute("INSERT INTO parent VALUES ($1)", &[&n]).await?;
                    }
                    Ok(())
                })
                .await?;
                // An error the step hides leaves a transaction that cannot
                // commit.
                let e = run
                    .tx_step_with("hidden", quick.attempts(2), async |tx| {
                        write(tx, "hidden", 1).await?;
                        let _ = tx.execute("SELECT 1 / 0", &[]).await;
                        Ok(())
                    })
                    .await
                    .unwrap_err();
                assert_eq!(e.code(), Code::DurableStep, "{e}");
                let e = run
                    .tx_step("for good", async |tx| {
                        write(tx, "for good", 1).await?;
                        Err::<(), _>(Failure::permanent("no"))
                    })
                    .await
                    .unwrap_err();
                assert_eq!(e.code(), Code::DurableStep, "{e}");
                Ok(())
            })
            .open()
            .await
            .unwrap();
        d.call::<_, ()>("w", 1, &()).await.unwrap();
        let p = d.journal().pool();
        let rows = p
            .query("SELECT step || n FROM t ORDER BY 1", &[])
            .await
            .unwrap();
        let rows: Vec<String> = rows.iter().map(|r| r.get(0).unwrap()).collect();
        assert_eq!(rows, ["body3", "commit2", "statement2"]);
    });
}

/// The database goes away again and again, in the middle of anything: no
/// attempt is counted, nothing is lost and nothing written twice.
#[test]
fn a_database_that_drops_connections_costs_time_only() {
    let Some(at) = Pg::new("terminated") else {
        return;
    };
    at.sql("CREATE TABLE effect (id BIGINT, step TEXT)");
    const N: i64 = 40;
    life(async {
        let p = pool(&at.url);
        let d = Durable::builder(PgJournal::new(p.clone()))
            .workflow("w", async |run: &mut PgRun, id: i64| {
                for s in ["one", "two", "three", "four"] {
                    // The only attempt there is.
                    run.tx_step_with(s, Retry::never(), async |tx| {
                        tx.execute("INSERT INTO effect VALUES ($1, $2)", &[&id, &s])
                            .await?;
                        giong::time::sleep(5 * MS).await;
                        Ok(())
                    })
                    .await?;
                    run.step("plain", async |_| Ok(())).await?;
                }
                Ok(id)
            })
            .open()
            .await
            .unwrap();
        let admin = common::pg::url("postgres").unwrap();
        let name = at
            .url
            .split(['?'])
            .next()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let kill = format!(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
             WHERE datname = '{name}'"
        );
        let stop = Rc::new(Cell::new(false));
        let stopped = stop.clone();
        let killer = giong::spawn(async move {
            let admin = pool(&admin);
            let mut kills = 0;
            // Less and less often: on a busy machine a transaction may take
            // longer than any fixed interval.
            let mut every = 20 * MS;
            while !stopped.get() {
                kills += number(&admin, &kill).await;
                giong::time::sleep(every).await;
                every += MS;
            }
            kills
        });
        let calls: Vec<_> = (0..N)
            .map(|id| {
                let d = d.clone();
                giong::spawn(async move {
                    // Until the journal answers.
                    loop {
                        match d.call::<_, i64>("w", id, &id).await {
                            Ok(v) => return v,
                            Err(e) => assert_eq!(e.code(), Code::DurableJournal, "{e}"),
                        }
                        giong::time::sleep(5 * MS).await;
                    }
                })
            })
            .collect();
        for (id, call) in (0..N).zip(calls) {
            assert_eq!(call.await.unwrap(), id);
        }
        stop.set(true);
        assert!(killer.await.unwrap() > 20);
        assert!(d.stuck().is_empty(), "{:?}", d.stuck());
        let mut each = 0;
        for _ in 0..50 {
            // The last connections may still be dead ones.
            if let Ok(r) = p
                .query_one(
                    "SELECT count(*), count(DISTINCT (id, step)) FROM effect",
                    &[],
                )
                .await
            {
                let (all, distinct): (i64, i64) = (r.get(0).unwrap(), r.get(1).unwrap());
                assert_eq!(all, distinct);
                each = all;
                break;
            }
        }
        assert_eq!(each, N * 4);
    });
}

/// A worker whose workflows were taken over while it was in the middle of a
/// step commits nothing any more.
#[test]
fn a_worker_that_was_replaced_commits_nothing() {
    let Some(at) = Pg::new("replaced") else {
        return;
    };
    at.sql("CREATE TABLE effect (who TEXT)");
    life(async {
        let gate = Rc::new(giong::sync::Notify::new());
        let open = async |who: &'static str, waits: bool| {
            let gate = gate.clone();
            Durable::builder(at.journal().await)
                .workflow("w", async move |run: &mut PgRun, _: ()| {
                    let gate = gate.clone();
                    run.tx_step("s", async |tx| {
                        if waits {
                            gate.notified().await;
                        }
                        tx.execute("INSERT INTO effect VALUES ($1)", &[&who])
                            .await?;
                        Ok(who.to_owned())
                    })
                    .await
                    .map_err(Failure::from)
                })
                // Nobody notices by itself during the test.
                .lease(Duration::from_secs(60))
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let slow = open("slow", true).await;
        slow.start("w", 1, &()).await.unwrap();
        let caller = {
            let slow = slow.clone();
            giong::spawn(async move { slow.call::<_, String>("w", 1, &()).await })
        };
        giong::time::sleep(50 * MS).await;
        // As if its lease had run out.
        let p = slow.journal().pool().clone();
        p.batch_execute(&format!("UPDATE {WORKERS} SET until = 1"))
            .await
            .unwrap();
        let quick = open("quick", false).await;
        until(async || quick.status("w", 1).await.unwrap() == Some(Status::Done)).await;
        gate.notify_one();
        // The caller on the slow worker gets the other's output.
        assert_eq!(caller.await.unwrap().unwrap(), "quick");
        assert_eq!(
            number(&p, "SELECT count(*) FROM effect WHERE who = 'quick'").await,
            1
        );
        assert_eq!(number(&p, "SELECT count(*) FROM effect").await, 1);
        assert_eq!(number(&p, &rows(STEPS)).await, 1);
    });
}

/// A worker that was suspended in a transactional step for so long that
/// another one took the workflow over, finished it and forgot it does not
/// commit the step either: no record of it is left to tell.
#[test]
fn a_step_of_a_forgotten_workflow_commits_nothing() {
    let Some(at) = Pg::new("replaced_gone") else {
        return;
    };
    at.sql("CREATE TABLE effect (who TEXT)");
    life(async {
        let gate = Rc::new(giong::sync::Notify::new());
        let open = async |who: &'static str, waits: bool| {
            let gate = gate.clone();
            Durable::builder(at.journal().await)
                .workflow("w", async move |run: &mut PgRun, _: ()| {
                    run.tx_step("s", async |tx| {
                        if waits {
                            gate.notified().await;
                        }
                        tx.execute("INSERT INTO effect VALUES ($1)", &[&who])
                            .await?;
                        Ok(())
                    })
                    .await?;
                    Ok(())
                })
                .lease(Duration::from_secs(60))
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let slow = open("slow", true).await;
        slow.start("w", 1, &()).await.unwrap();
        giong::time::sleep(50 * MS).await;
        let p = slow.journal().pool().clone();
        p.batch_execute(&format!("UPDATE {WORKERS} SET until = 1"))
            .await
            .unwrap();
        let quick = open("quick", false).await;
        until(async || quick.status("w", 1).await.unwrap() == Some(Status::Done)).await;
        until(async || quick.forget(Duration::ZERO).await.unwrap() == 1).await;
        gate.notify_one();
        until(async || slow.running() == 0).await;
        assert!(slow.stuck().is_empty());
        let of = |who| format!("SELECT count(*) FROM effect WHERE who = '{who}'");
        assert_eq!(number(&p, &of("quick")).await, 1);
        assert_eq!(number(&p, &of("slow")).await, 0);
        assert_eq!(number(&p, &rows(STEPS)).await, 0);
    });
}

/// Nor does it commit a step that its successor is still in: the successor
/// may run other code, and would find a step there that is not its own.
#[test]
fn a_worker_that_was_replaced_records_no_step_for_its_successor() {
    let Some(at) = Pg::new("replaced_step") else {
        return;
    };
    at.sql("CREATE TABLE effect (step TEXT)");
    life(async {
        let log = Log::default();
        let open = async |step: &'static str, gate: &Rc<giong::sync::Notify>| {
            let (gate, log) = (gate.clone(), log.clone());
            Durable::builder(at.journal().await)
                .workflow("w", async move |run: &mut PgRun, _: ()| {
                    run.tx_step(step, async |tx| {
                        log.add(step);
                        gate.notified().await;
                        tx.execute("INSERT INTO effect VALUES ($1)", &[&step])
                            .await?;
                        Ok(())
                    })
                    .await?;
                    Ok(())
                })
                .lease(Duration::from_secs(60))
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let gates = [(); 2].map(|()| Rc::new(giong::sync::Notify::new()));
        let old = open("old", &gates[0]).await;
        old.start("w", 1, &()).await.unwrap();
        until(async || log.len() == 1).await;
        let p = old.journal().pool().clone();
        p.batch_execute(&format!("UPDATE {WORKERS} SET until = 1"))
            .await
            .unwrap();
        let new = open("new", &gates[1]).await;
        until(async || log.len() == 2).await;
        gates[0].notify_one();
        until(async || old.running() == 0).await;
        gates[1].notify_one();
        until(async || new.running() == 0).await;
        assert!(new.stuck().is_empty(), "{:?}", new.stuck());
        assert_eq!(new.status("w", 1).await.unwrap(), Some(Status::Done));
        let of = |step| format!("SELECT count(*) FROM effect WHERE step = '{step}'");
        assert_eq!(number(&p, &of("new")).await, 1);
        assert_eq!(number(&p, &of("old")).await, 0);
    });
}

/// A worker that was replaced ends no workflow under its successor: not one
/// alone, and not one of many that it finishes together.
#[test]
fn a_worker_that_was_replaced_finishes_nothing() {
    let Some(at) = Pg::new("replaced_end") else {
        return;
    };
    life(async {
        let open = async |who: &'static str, gate: &Rc<giong::sync::Notify>| {
            let gate = gate.clone();
            builder(&at)
                .await
                .workflow("w", async move |_: &mut PgRun, _: ()| {
                    gate.notified().await;
                    Ok(who.to_owned())
                })
                // Nobody notices by itself during the test.
                .lease(Duration::from_secs(60))
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let (slow_gate, quick_gate) = (
            Rc::new(giong::sync::Notify::new()),
            Rc::new(giong::sync::Notify::new()),
        );
        let slow = open("slow", &slow_gate).await;
        const N: usize = 20;
        for id in 0..N as u64 {
            slow.start("w", id, &()).await.unwrap();
        }
        let calls: Vec<_> = (0..N as u64)
            .map(|id| {
                let slow = slow.clone();
                giong::spawn(async move { slow.call::<_, String>("w", id, &()).await })
            })
            .collect();
        until(async || slow.running() == N).await;
        let p = slow.journal().pool().clone();
        p.batch_execute(&format!("UPDATE {WORKERS} SET until = 1"))
            .await
            .unwrap();
        let quick = open("quick", &quick_gate).await;
        until(async || quick.running() == N).await;
        let finished = format!("SELECT count(*) FROM {WORKFLOWS} WHERE outcome IS NOT NULL");
        slow_gate.notify_one();
        giong::time::sleep(100 * MS).await;
        assert_eq!(number(&p, &finished).await, 0);
        slow_gate.notify_waiters();
        giong::time::sleep(100 * MS).await;
        assert_eq!(number(&p, &finished).await, 0);
        quick_gate.notify_waiters();
        // The callers on the slow worker get the other's outputs.
        for one in calls {
            assert_eq!(one.await.unwrap().unwrap(), "quick");
        }
    });
}

/// A shutdown leaves no task of the engine and its journal behind: a runtime
/// that waits for its tasks would never end.
#[test]
fn a_shutdown_ends_the_journals_tasks() {
    let Some(at) = Pg::new("tasks") else { return };
    life(async {
        // One connection, which is open and stays so, with tasks of its own.
        let p = Pool::new(Config::from_url(&at.url).unwrap(), 1);
        number(&p, "SELECT 1::bigint").await;
        let tasks = || giong::observe::worker_stats().tasks;
        let before = tasks();
        let d = Durable::builder(PgJournal::new(p.clone()))
            .workflow("w", async |run: &mut PgRun, _: ()| {
                let v: Option<u64> = run.recv("v", LONG).await?;
                Ok(v.unwrap())
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        d.send("w", 1, "v", &5u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 5);
        assert!(tasks() > before);
        d.shutdown(LONG).await.unwrap();
        until(async || tasks() == before).await;
    });
}

/// A worker whose workflows others began to take over does not renew that
/// lease, late as it is: they would be two workers' then. It begins again
/// under another number, with what nobody has taken.
#[test]
fn a_lease_that_others_ended_is_not_renewed() {
    let Some(at) = Pg::new("ended") else { return };
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async |run: &mut PgRun, _: ()| {
                let v: Option<u64> = run.recv("v", LONG).await?;
                Ok(v.unwrap())
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        let p = d.journal().pool().clone();
        let first = number(&p, &format!("SELECT id FROM {WORKERS}")).await;
        p.batch_execute(&format!("UPDATE {WORKERS} SET until = 0"))
            .await
            .unwrap();
        let another = format!(
            "SELECT count(*) FROM {WORKFLOWS} JOIN {WORKERS} ON id = owner
             WHERE until > 0 AND owner <> {first}"
        );
        until(async || number(&p, &another).await == 1).await;
        let renewed = format!("SELECT count(*) FROM {WORKERS} WHERE id = {first} AND until > 0");
        assert_eq!(number(&p, &renewed).await, 0);
        d.send("w", 1, "v", &5u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 5);
    });
}

/// Steps that hold every connection of the pool for longer than the lease do
/// not cost the worker its workflows.
#[test]
fn a_busy_pool_does_not_end_the_lease() {
    let Some(at) = Pg::new("busy_pool") else {
        return;
    };
    life(async {
        let runs = Rc::new(Cell::new(0));
        let open = async |size: usize| {
            let runs = runs.clone();
            let p = Pool::new(Config::from_url(&at.url).unwrap(), size);
            Durable::builder(PgJournal::new(p))
                .workflow("w", async move |run: &mut PgRun, _: ()| {
                    run.tx_step("slow", async |tx| {
                        runs.set(runs.get() + 1);
                        tx.execute("SELECT 1", &[]).await?;
                        giong::time::sleep(7000 * MS).await;
                        Ok(())
                    })
                    .await
                    .map_err(Failure::from)
                })
                .lease(3000 * MS)
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let first = open(2).await;
        let second = open(2).await;
        for id in 0..2 {
            first.start("w", id, &()).await.unwrap();
        }
        // Both at once: a call that is made later may find its workflow done,
        // and begin the step again to learn that.
        let calls = [0, 1].map(|id| {
            let first = first.clone();
            giong::spawn(async move { first.call::<_, ()>("w", id, &()).await })
        });
        for call in calls {
            call.await.unwrap().unwrap();
        }
        assert_eq!(runs.get(), 2, "each step ran once");
        assert_eq!(second.running(), 0);
    });
}

/// Workers on threads of their own, as processes: they are asked for the
/// same workflows, which run once, and answer each other's callers.
#[test]
fn workers_share_the_work() {
    let Some(at) = Pg::new("workers") else { return };
    at.sql("CREATE TABLE effect (id BIGINT)");
    const N: i64 = 150;
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let url = at.url.clone();
            std::thread::spawn(move || {
                life(async {
                    let d = builder(&Pg { url })
                        .await
                        .workflow("w", async |run: &mut PgRun, id: i64| {
                            run.tx_step("s", async |tx| {
                                tx.execute("INSERT INTO effect VALUES ($1)", &[&id]).await?;
                                Ok(())
                            })
                            .await?;
                            run.step("t", async |_| Ok(())).await?;
                            Ok(id * 2)
                        })
                        .open()
                        .await
                        .unwrap();
                    let calls: Vec<_> = (0..N)
                        .map(|id| {
                            let d = d.clone();
                            giong::spawn(async move { d.call::<_, i64>("w", id, &id).await })
                        })
                        .collect();
                    for (id, call) in (0..N).zip(calls) {
                        assert_eq!(call.await.unwrap().unwrap(), id * 2);
                    }
                    d.shutdown(LONG).await.unwrap();
                });
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    life(async {
        let p = pool(&at.url);
        assert_eq!(number(&p, "SELECT count(*) FROM effect").await, N);
    });
}

/// Workflows of an owner that has no row, which a crash at a bad moment
/// leaves, are found by the next worker that comes.
#[test]
fn workflows_of_an_unknown_owner_are_found() {
    let Some(at) = Pg::new("orphans") else { return };
    life(async {
        let wait = async |run: &mut PgRun, _: ()| {
            let v: Option<u32> = run.recv("v", LONG).await?;
            Ok(v.unwrap())
        };
        let first = Durable::builder(at.journal().await)
            .workflow("w", wait)
            .open()
            .await
            .unwrap();
        first.start("w", 1, &()).await.unwrap();
        let p = pool(&at.url);
        p.batch_execute(&format!("DELETE FROM {WORKERS}"))
            .await
            .unwrap();
        let second = builder(&at).await.workflow("w", wait).open().await.unwrap();
        assert_eq!(second.running(), 1);
        second.send("w", 1, "v", &5u32).await.unwrap();
        assert_eq!(second.call::<_, u32>("w", 1, &()).await.unwrap(), 5);
    });
}

/// Workflows whose records are together more than a result may be, and
/// those of which one alone is, are taken over whole.
#[test]
fn what_is_larger_than_a_result_is_read_in_parts() {
    let Some(at) = Pg::new("parts") else { return };
    // The first life ends long before the second sends, on a busy machine.
    let hour = Duration::from_secs(3600);
    // By workflow: its steps, and the bytes of each one's value.
    let shapes = [
        (0u32, 0usize),
        (1, 9),
        (1200, 9),
        (3, 50_000),
        (40, 900),
        (1001, 1),
    ];
    let value = |step: u32, len: usize| -> Vec<u8> {
        (0..len as u32).map(|i| (i * 31 + step) as u8).collect()
    };
    let work = async move |run: &mut PgRun, (n, len): (u32, u32)| {
        for i in 0..n {
            let v = run.step("s", async |_| Ok(value(i, len as usize))).await?;
            assert!(v == value(i, len as usize), "step {i}");
        }
        let go: Option<u32> = run.recv("go", hour).await?;
        Ok(go.unwrap())
    };
    let ids = 0..shapes.len() * 2;
    let shape = |id: usize| {
        (
            shapes[id % shapes.len()].0,
            shapes[id % shapes.len()].1 as u32,
        )
    };
    life(async {
        let d = builder(&at).await.workflow("w", work).open().await.unwrap();
        for id in ids.clone() {
            d.start("w", id as u64, &shape(id)).await.unwrap();
        }
        // The deadline of its `recv` is the last thing each of them records.
        let all: i64 = ids.clone().map(|id| i64::from(shape(id).0) + 1).sum();
        let p = pool(&at.url);
        let count = rows(STEPS);
        until(async || number(&p, &count).await == all).await;
    });
    life(async {
        let small = Config::from_url(&at.url).unwrap().max_result_size(32 << 10);
        let ran = Rc::new(Cell::new(0));
        let r = ran.clone();
        let d = Durable::builder(PgJournal::new(Pool::new(small, 8)))
            .lease(300 * MS)
            .poll(20 * MS)
            .workflow("w", async move |run: &mut PgRun, (n, len): (u32, u32)| {
                for i in 0..n {
                    let again = async |_: &str| {
                        r.set(r.get() + 1);
                        Ok(Vec::new())
                    };
                    let v: Vec<u8> = run.step("s", again).await?;
                    assert!(v == value(i, len as usize), "step {i}: {} bytes", v.len());
                }
                let go: Option<u32> = run.recv("go", hour).await?;
                Ok(go.unwrap())
            })
            .open()
            .await
            .unwrap();
        for id in ids {
            d.send("w", id as u64, "go", &7u32).await.unwrap();
            let done = d.call::<_, u32>("w", id as u64, &shape(id)).await;
            assert_eq!(done.unwrap(), 7);
        }
        assert_eq!(ran.get(), 0);
    });
}

/// Two workers store messages with the same keys at the same moment, each in
/// another order: PostgreSQL ends one of the two transactions, which is made
/// again.
#[test]
fn messages_stored_in_two_orders_are_all_stored() {
    let Some(at) = Pg::new("two_orders") else {
        return;
    };
    const KEYS: u64 = 300;
    life(async {
        let mut engines = Vec::new();
        for _ in 0..2 {
            let wait = async |run: &mut PgRun, _: ()| {
                let _: Option<u64> = run.recv("never", LONG * 9).await?;
                Ok(())
            };
            let d = builder(&at).await.workflow("w", wait);
            engines.push(d.open().await.unwrap());
        }
        engines[0].start("w", 1, &()).await.unwrap();
        let p = pool(&at.url);
        let deadlocks = "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()";
        for round in 0..8 {
            let mut sends = Vec::new();
            for (turned, d) in engines.iter().enumerate() {
                for n in 0..KEYS {
                    let (d, n) = (d.clone(), if turned == 1 { KEYS - 1 - n } else { n });
                    sends.push(giong::spawn(async move {
                        let key = format!("{round} {n}");
                        d.send_once("w", 1, "n", &key, &n).await
                    }));
                }
            }
            for s in sends {
                s.await.unwrap().unwrap();
            }
            let stored = rows(INBOX);
            assert_eq!(number(&p, &stored).await, (round + 1) * KEYS as i64);
            if number(&p, deadlocks).await > 0 {
                break;
            }
        }
    });
}

/// A message is received by the execution whose record stands: one that
/// finds another record in its place leaves the message to whoever goes on.
#[test]
fn a_message_that_was_not_recorded_is_still_there() {
    let Some(at) = Pg::new("still_there") else {
        return;
    };
    life(async {
        let d = Durable::builder(at.journal().await)
            .poll(Duration::from_secs(3600))
            .workflow("w", async |run: &mut PgRun, wait: u64| {
                let first: Option<u64> = run.recv("t", wait as u32 * MS).await?;
                let second: Option<u64> = run.recv("t", wait as u32 * MS).await?;
                Ok((first, second))
            })
            .open()
            .await
            .unwrap();
        type Got = (Option<u64>, Option<u64>);
        // What a wait records that ends without a message.
        assert_eq!(
            d.call::<_, Got>("w", "short", &1u64).await.unwrap(),
            (None, None)
        );
        d.start("w", "long", &10_000u64).await.unwrap();
        let p = pool(&at.url);
        let waits = format!(
            "SELECT count(*) FROM {STEPS} JOIN {WORKFLOWS} USING (run) WHERE key = 'w/long'"
        );
        until(async || number(&p, &waits).await == 1).await;
        // Another execution of it, in which the first wait ended so.
        let recorded = format!(
            "INSERT INTO {STEPS} SELECT (SELECT run FROM {WORKFLOWS} WHERE key = 'w/long'), seq,
                 name, data FROM {STEPS} JOIN {WORKFLOWS} USING (run) WHERE key = 'w/short' AND seq = 2"
        );
        assert_eq!(p.execute(&recorded, &[]).await.unwrap(), 1);
        d.send("w", "long", "t", &5u64).await.unwrap();
        let got = d.call::<_, Got>("w", "long", &10_000u64).await.unwrap();
        assert_eq!(got, (None, Some(5)));
    });
}

/// Ids that are started again as soon as they are forgotten, by several
/// workers at once: nothing fails, no run mixes with another, and neither a
/// workflow nor a step is left of those that are gone. A message may be,
/// that was under way as its workflow was forgotten.
#[test]
fn forgetting_and_starting_again_at_once_mixes_nothing() {
    let Some(at) = Pg::new("churn") else { return };
    let threads: Vec<_> = (0..4u32)
        .map(|worker| {
            let url = at.url.clone();
            std::thread::spawn(move || {
                life(async {
                    let d = Durable::builder(PgJournal::new(pool(&url)))
                        .poll(5 * MS)
                        .workflow("w", async |run: &mut PgRun, n: u32| {
                            let a = run.step("a", async |_| Ok(n)).await?;
                            let b = run.step("b", async |_| Ok(n)).await?;
                            let v: Option<u32> = run.recv("v", 2 * MS).await?;
                            assert!(a == n && b == n, "{a} {b} {n}");
                            Ok((n, v.is_some()))
                        })
                        .open()
                        .await
                        .unwrap();
                    let clients: Vec<_> = (0..4u32)
                        .map(|client| {
                            let d = d.clone();
                            giong::spawn(async move {
                                for round in 0..40u32 {
                                    let id = u64::from((round + client) % 6);
                                    let n = worker * 1000 + round;
                                    match d.start("w", id, &n).await {
                                        Ok(_) => {}
                                        // Another worker's input.
                                        Err(e) => {
                                            assert_eq!(e.code(), Code::DurableAlreadyStarted, "{e}")
                                        }
                                    }
                                    if let Err(e) = d.send("w", id, "v", &n).await {
                                        assert_eq!(e.code(), Code::DurableNotRunning, "{e}");
                                    }
                                    d.forget(Duration::ZERO).await.unwrap();
                                }
                            })
                        })
                        .collect();
                    for c in clients {
                        c.await.unwrap();
                    }
                    assert!(d.stuck().is_empty(), "{:?}", d.stuck());
                    until(async || d.running() == 0).await;
                    d.shutdown(LONG).await.unwrap();
                });
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    life(async {
        let d = builder(&at).await.open().await.unwrap();
        giong::time::sleep(2 * MS).await;
        d.forget(Duration::ZERO).await.unwrap();
        let p = pool(&at.url);
        for table in [WORKFLOWS, STEPS] {
            assert_eq!(number(&p, &rows(table)).await, 0);
        }
    });
}

/// Workers of one process tell each other: a workflow waiting on one hears
/// of what another stores without asking the database again and again.
#[test]
fn another_worker_of_the_process_wakes_a_waiting_workflow() {
    let Some(at) = Pg::new("workers_tell") else {
        return;
    };
    const N: u64 = 300;
    let open = async |url: &str| {
        Durable::builder(PgJournal::new(pool(url)))
            .workflow("w", async |run: &mut PgRun, _: ()| {
                let v: Option<u64> = run.recv("v", LONG).await?;
                Ok(v.unwrap())
            })
            // Not in this test's time.
            .poll(Duration::from_secs(3600))
            .open()
            .await
            .unwrap()
    };
    let (ready, started) = std::sync::mpsc::channel();
    let url = at.url.clone();
    let runs = std::thread::spawn(move || {
        life(async {
            let d = open(&url).await;
            for id in 0..N {
                d.start("w", id, &()).await.unwrap();
                ready.send(id).unwrap();
            }
            for id in 0..N {
                assert_eq!(d.call::<_, u64>("w", id, &()).await.unwrap(), id + 1);
            }
            drop(ready);
            d.shutdown(LONG).await.unwrap();
        });
    });
    life(async {
        let d = open(&at.url).await;
        // Each at another moment of the other worker's work with it: before
        // it runs, while it looks, and once it sleeps.
        while let Ok(id) = started.recv() {
            if id % 3 == 0 {
                giong::time::sleep(MS).await;
            }
            d.send("w", id, "v", &(id + 1)).await.unwrap();
            // The outcome too: this one runs on the other worker.
            assert_eq!(d.call::<_, u64>("w", id, &()).await.unwrap(), id + 1);
        }
    });
    runs.join().unwrap();
}

/// Every process migrates when it starts: they all succeed, and none waits
/// for a transaction that uses the tables.
#[test]
fn many_migrate_at_once() {
    let Some(at) = Pg::new("migrate") else { return };
    let run = |n: usize| {
        let threads: Vec<_> = (0..n)
            .map(|_| {
                let url = at.url.clone();
                std::thread::spawn(move || {
                    life(async {
                        PgJournal::migrate(&pool(&url)).await.unwrap();
                    })
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
    };
    for isolation in ["read committed", "serializable"] {
        at.sql(&format!(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation = %L',
             current_database(), '{isolation}'); END $$"
        ));
        for _ in 0..5 {
            at.sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public");
            run(8);
        }
        at.sql(&format!("TRUNCATE {WORKFLOWS}, {STEPS}, {INBOX}"));
        run(8);
    }
    life(async {
        let mut c = giong_postgres::Client::connect(&Config::from_url(&at.url).unwrap())
            .await
            .unwrap();
        let tx = c.transaction().await.unwrap();
        tx.batch_execute(&format!("LOCK TABLE {WORKFLOWS} IN EXCLUSIVE MODE"))
            .await
            .unwrap();
        giong::time::timeout(LONG / 4, PgJournal::migrate(&pool(&at.url)))
            .await
            .expect("waits for the lock")
            .unwrap();
    });
}

/// What another process stores wakes a waiting workflow at once, and so does
/// what finishes there. A process of its own: within one, workers tell each
/// other without PostgreSQL.
#[cfg(feature = "listen")]
#[test]
fn notifications_wake_other_processes() {
    const URL: &str = "GIONG_DURABLE_TEST_SENDER";
    let open = async |url: &str| {
        Durable::builder(PgJournal::new(pool(url)).with_notifications())
            .workflow("echo", async |run: &mut PgRun, n: u32| {
                let mut sum = 0u32;
                for _ in 0..n {
                    let v: Option<u32> = run.recv("v", LONG).await?;
                    sum += v.unwrap();
                }
                Ok(sum)
            })
            // Not in this test's time.
            .poll(Duration::from_secs(3600))
            .open()
            .await
            .unwrap()
    };
    // An engine looks for all there is when it begins to listen, which is
    // not what is to find the end of the workflow here.
    let listening = async |url: &str, n: i64| {
        let p = pool(url);
        let sql = "SELECT count(*) FROM pg_stat_activity
                   WHERE datname = current_database() AND query LIKE 'LISTEN %'";
        until(async || number(&p, sql).await == n).await;
        giong::time::sleep(50 * MS).await;
    };
    if let Ok(url) = std::env::var(URL) {
        return life(async {
            let d = open(&url).await;
            listening(&url, 2).await;
            // Known in the journal already, and not run here.
            let call = {
                let d = d.clone();
                giong::spawn(async move { d.call::<_, u32>("echo", 1, &20u32).await })
            };
            // One after the other: the first may be found when the other
            // process begins to listen, the next ones are not.
            let left = rows(INBOX);
            for v in 0..20u32 {
                d.send("echo", 1, "v", &v).await.unwrap();
                until(async || number(d.journal().pool(), &left).await == 0).await;
            }
            assert_eq!(call.await.unwrap().unwrap(), 190);
        });
    }
    // An engine of another test that stops has every wait in the process look
    // again.
    if !alone("notifications_wake_other_processes") {
        return;
    }
    let Some(at) = Pg::new("notifications") else {
        return;
    };
    life(async {
        let d = open(&at.url).await;
        d.start("echo", 1, &20u32).await.unwrap();
        listening(&at.url, 1).await;
        let mut sender = std::process::Command::new(std::env::current_exe().unwrap());
        sender.args(["--exact", "notifications_wake_other_processes"]);
        let sender = sender.env(URL, &at.url).spawn().unwrap();
        let ended = giong::spawn_blocking(move || { sender }.wait().unwrap());
        assert_eq!(d.call::<_, u32>("echo", 1, &20u32).await.unwrap(), 190);
        assert!(ended.await.unwrap().success());
    });
}

/// A pool whose statements do not wait for ever.
fn impatient(url: &str) -> Pool {
    let config = Config::from_url(url).unwrap();
    Pool::new(config.statement_timeout(400 * MS), 8)
}

/// Workflows that were taken over, but could not be read then, are run: the
/// worker that has them is the only one that could.
#[test]
fn what_was_taken_over_and_not_read_is_found() {
    let Some(at) = Pg::new("not_read") else {
        return;
    };
    life(async {
        let open = async |journal: PgJournal, hang: bool| {
            Durable::builder(journal)
                .workflow("w", async move |run: &mut PgRun, n: u64| {
                    run.step("a", async |_| Ok(())).await?;
                    if hang {
                        never::<()>().await;
                    }
                    Ok(n * 2)
                })
                .lease(Duration::from_secs(10))
                .poll(20 * MS)
                .open()
                .await
                .unwrap()
        };
        let first = open(at.journal().await, true).await;
        let second = open(PgJournal::new(impatient(&at.url)), false).await;
        for id in 0..20u64 {
            first.start("w", id, &id).await.unwrap();
        }
        let other = pool(&at.url);
        let mut c = other.get().await.unwrap();
        let tx = c.transaction().await.unwrap();
        tx.batch_execute(&format!("LOCK TABLE {STEPS} IN ACCESS EXCLUSIVE MODE"))
            .await
            .unwrap();
        first.shutdown(Duration::ZERO).await.unwrap();
        let taken = format!("SELECT count(*) FROM {WORKFLOWS} WHERE owner = 2");
        until(async || number(&other, &taken).await == 20).await;
        // Until its statement timed out.
        giong::time::sleep(500 * MS).await;
        assert_eq!(second.running(), 0);
        tx.commit().await.unwrap();
        for id in 0..20u64 {
            until(async || second.status("w", id).await.unwrap() == Some(Status::Done)).await;
        }
    });
}

/// A database that can be read and not written, as one with a full disk or
/// under a `CREATE INDEX`, does not answer a call with the output of another
/// input.
#[test]
fn a_call_is_not_answered_with_another_inputs_output() {
    let Some(at) = Pg::new("read_only") else {
        return;
    };
    life(async {
        let d = Durable::builder(PgJournal::new(impatient(&at.url)))
            .workflow("w", async |run: &mut PgRun, n: u64| {
                Ok(run.step("a", async |_| Ok(n * 2)).await?)
            })
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &20u64).await.unwrap(), 40);
        let other = pool(&at.url);
        let mut c = other.get().await.unwrap();
        let tx = c.transaction().await.unwrap();
        tx.batch_execute(&format!("LOCK TABLE {WORKFLOWS} IN SHARE MODE"))
            .await
            .unwrap();
        let wrong = d.call::<_, u64>("w", 1, &30u64).await;
        assert_eq!(wrong.unwrap_err().code(), Code::DurableAlreadyStarted);
        assert_eq!(d.call::<_, u64>("w", 1, &20u64).await.unwrap(), 40);
        tx.commit().await.unwrap();
    });
}

/// What the README says to do about a workflow that no code can finish.
#[test]
fn a_workflow_is_removed_by_hand() {
    let Some(at) = Pg::new("hand") else { return };
    let readme = include_str!("../README.md");
    let sql = readme.split("```sql").nth(1).unwrap();
    let sql = sql.split("```").next().unwrap();
    life(async {
        let open = async |steps: u64| {
            let code = async move |run: &mut PgRun, _: ()| {
                for n in 0..steps {
                    run.step(&format!("{steps}/{n}"), async |_| Ok(n)).await?;
                }
                Ok(run.recv::<u64>("m", LONG).await?)
            };
            builder(&at).await.workflow("checkout", code).open().await
        };
        let old = open(2).await.unwrap();
        for id in ["DH-1042", "DH-1043"] {
            old.start("checkout", id, &()).await.unwrap();
            old.send("checkout", id, "other", &1u64).await.unwrap();
        }
        let p = pool(&at.url);
        let steps = rows(STEPS);
        // The two steps of each, and how long it waits.
        until(async || number(&p, &steps).await == 6).await;
        old.shutdown(LONG).await.unwrap();
        // Other code now, which stops at the first step.
        let new = open(1).await.unwrap();
        until(async || new.stuck().len() == 2).await;
        new.shutdown(LONG).await.unwrap();
        p.batch_execute(sql).await.unwrap();
        for (table, left) in [(WORKFLOWS, 1), (STEPS, 3), (INBOX, 1)] {
            let left_there = number(&p, &rows(table)).await;
            assert_eq!(left_there, left, "{table}");
        }
        let new = open(1).await.unwrap();
        new.start("checkout", "DH-1042", &()).await.unwrap();
        new.send("checkout", "DH-1042", "m", &5u64).await.unwrap();
        let got = new.call::<_, Option<u64>>("checkout", "DH-1042", &()).await;
        assert_eq!(got.unwrap(), Some(5));
        until(async || new.stuck().len() == 1).await;
    });
}

/// A version that finds tables of a newer format says so, and touches
/// nothing.
#[test]
fn tables_of_a_newer_format_are_refused() {
    let Some(at) = Pg::new("newer") else { return };
    at.sql(&format!(
        "COMMENT ON TABLE {WORKFLOWS} IS 'giong-durable, format 2'"
    ));
    life(async {
        let e = PgJournal::migrate(&pool(&at.url)).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableJournal);
        assert!(e.message().contains("format 2"), "{e}");
        let opened = builder(&at).await.open().await;
        assert!(opened.unwrap_err().message().contains("format 2"));
        let workers = format!("SELECT count(*) FROM {WORKERS}");
        assert_eq!(number(&pool(&at.url), &workers).await, 0);
    });
}

async fn at_once(at: &Pg, sql: &str) {
    pool(&at.url).batch_execute(sql).await.unwrap();
}

/// What a step did is not done again because the database cannot store its
/// record at the moment: the record is stored later.
#[test]
fn a_step_does_not_run_again_while_the_disk_is_full() {
    let Some(at) = Pg::new("full") else { return };
    at.sql(&format!(
        "CREATE FUNCTION full_disk() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'no space left on device' USING ERRCODE = 'disk_full'; END $$;
         CREATE TRIGGER full_disk BEFORE INSERT ON {STEPS} EXECUTE FUNCTION full_disk()"
    ));
    life(async {
        let log = Log::default();
        let l = log.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, n: u64| {
                run.step_with("mail", Retry::never(), async |_| {
                    l.add("mail");
                    Ok(n + 1)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &1u64).await.unwrap();
        until(async || log.len() == 1).await;
        giong::time::sleep(1000 * MS).await;
        at_once(&at, &format!("DROP TRIGGER full_disk ON {STEPS}")).await;
        assert_eq!(d.call::<_, u64>("w", 1, &1u64).await.unwrap(), 2);
        assert_eq!(log.len(), 1);
    });
}

/// A finished workflow is answered from the journal at once: also if its
/// first step takes long, or writes what cannot be written twice.
#[test]
fn a_call_made_again_does_not_try_the_step_again_and_again() {
    let Some(at) = Pg::new("again") else { return };
    at.sql("CREATE TABLE orders (id BIGINT PRIMARY KEY)");
    life(async {
        let runs = Rc::new(Cell::new(0));
        let r = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, id: i64| {
                run.tx_step("insert", async |tx| {
                    tx.execute("INSERT INTO orders VALUES ($1)", &[&id]).await?;
                    r.set(r.get() + 1);
                    giong::time::sleep(500 * MS).await;
                    Ok(id * 2)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        for _ in 0..3 {
            assert_eq!(d.call::<_, i64>("w", 1, &7i64).await.unwrap(), 14);
        }
        assert_eq!(runs.get(), 1);
        let orders = number(d.journal().pool(), "SELECT count(*) FROM orders");
        assert_eq!(orders.await, 1);
    });
}

/// A workflow whose first step is a transaction that failed is in the journal
/// before the step is tried again: whatever becomes of this worker, it goes
/// on.
#[test]
fn a_workflow_whose_first_transaction_failed_is_kept() {
    let Some(at) = Pg::new("firstfailed") else {
        return;
    };
    life(async {
        let tries = Rc::new(Cell::new(0));
        let t = tries.clone();
        let kept = "SELECT count(*) FROM giong_durable_workflows WHERE finished IS NULL";
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                let retry = Retry::new().first_wait(MS);
                run.tx_step_with("count", retry, async |tx| {
                    t.set(t.get() + 1);
                    if t.get() == 1 {
                        return Err(Failure::new("the first try"));
                    }
                    Ok(tx.query_one(kept, &[]).await?.get::<i64>(0)?)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, i64>("w", 1, &()).await.unwrap(), 1);
        assert_eq!(tries.get(), 2);
    });
}

/// On a database whose transactions are serializable unless they say
/// otherwise, what PostgreSQL refuses is tried again: nobody hears of it, and
/// no step runs twice.
#[test]
fn a_serializable_database_is_as_good() {
    let Some(at) = Pg::new("serializable") else {
        return;
    };
    at.sql(
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation = %L',
         current_database(), 'serializable'); END $$",
    );
    const N: u64 = 100;
    let work = |worker: u64, url: String| async move {
        let ran = Rc::new(Cell::new(0));
        let r = ran.clone();
        let d = builder(&Pg { url })
            .await
            .lease(Duration::from_secs(30))
            .workflow("w", async move |run: &mut PgRun, n: u64| {
                let mut sum = n;
                for _ in 0..3 {
                    let v: Option<u64> = run.recv("v", LONG).await?;
                    sum += v.unwrap();
                    run.step("plain", async |_| {
                        r.set(r.get() + 1);
                        Ok(())
                    })
                    .await?;
                }
                Ok(sum)
            })
            .open()
            .await
            .unwrap();
        let all: Vec<_> = (0..N)
            .map(|n| {
                let d = d.clone();
                giong::spawn(async move {
                    let id = worker * 1000 + n;
                    giong::time::sleep(MS * (n / 2) as u32).await;
                    d.start("w", id, &n).await.unwrap();
                    for v in 0..3u64 {
                        d.send_once("w", id, "v", &v.to_string(), &v).await.unwrap();
                    }
                    assert_eq!(d.call::<_, u64>("w", id, &n).await.unwrap(), n + 3);
                })
            })
            .collect();
        for one in all {
            one.await.unwrap();
        }
        assert_eq!(ran.get(), 3 * N);
        d.shutdown(LONG).await.unwrap();
    };
    let threads: Vec<_> = (0..3)
        .map(|worker| {
            let url = at.url.clone();
            std::thread::spawn(move || life(work(worker, url)))
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

/// How often PostgreSQL read each of the journal's large tables from one end
/// to the other. A connection's counts are in when it is closed.
async fn whole_reads(at: &Pg) -> [i64; 2] {
    let p = pool(&at.url);
    giong::time::sleep(300 * MS).await;
    let mut counts = [0; 2];
    for (count, table) in counts.iter_mut().zip([STEPS, INBOX]) {
        let sql = format!("SELECT seq_scan FROM pg_stat_user_tables WHERE relname = '{table}'");
        *count = number(&p, &sql).await;
    }
    counts
}

/// Where one workflow has nearly all the messages and steps, the planner
/// takes any other to have as many. No table is read as a whole all the
/// same: not for each workflow that waits, nor to receive or to forget.
#[test]
fn a_long_backlog_of_one_workflow_slows_nobody() {
    let Some(at) = Pg::new("backlog") else { return };
    const N: u64 = 200;
    let open = async || {
        builder(&at)
            .await
            .lease(Duration::from_secs(30))
            .workflow("w", async |run: &mut PgRun, n: u64| {
                let v: Option<u64> = run.recv("v", LONG).await?;
                Ok(n + v.unwrap())
            })
            .open()
            .await
            .unwrap()
    };
    life(async {
        let d = open().await;
        for id in 0..N {
            d.start("w", id, &id).await.unwrap();
        }
        // Another process has the workflow that is behind with its messages.
        let backlog = format!(
            r"INSERT INTO {WORKERS} (until) VALUES (9999999999999);
              INSERT INTO {WORKFLOWS} (key, run, owner, input)
                  SELECT 'busy/1', gen_random_uuid(), max(id), '\x00' FROM {WORKERS};
              INSERT INTO {INBOX} (run, topic, data)
                  SELECT run, 'v', '\x00' FROM {WORKFLOWS}, generate_series(1, 50000)
                  WHERE key = 'busy/1';
              INSERT INTO {STEPS} (run, seq, name, data)
                  SELECT run, n, 0, '\x00' FROM {WORKFLOWS}, generate_series(1, 50000) n
                  WHERE key = 'busy/1';
              ANALYZE"
        );
        at_once(&at, &backlog).await;
        d.shutdown(LONG).await.unwrap();
    });
    life(async {
        let before = whole_reads(&at).await;
        let d = open().await;
        until(async || d.running() as u64 == N).await;
        // As other processes store them: found when it looks for news.
        let send = format!(
            "BEGIN; SET LOCAL enable_seqscan = off;
             INSERT INTO {INBOX} (run, topic, data)
                 SELECT run, 'v', input FROM {WORKFLOWS} WHERE key LIKE 'w/%'; COMMIT"
        );
        at_once(&at, &send).await;
        for id in 0..N {
            assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), 2 * id);
        }
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), N);
        d.shutdown(LONG).await.unwrap();
        drop(d);
        assert_eq!(whole_reads(&at).await, before);
    });
}

/// All connections of `p`, at once.
async fn held(p: &Pool) -> Vec<giong_postgres::PooledClient> {
    let mut all = vec![];
    for _ in 0..8 {
        all.push(p.get().await.unwrap());
    }
    all
}

/// Has the connections of `p` report their counts now, not once a second.
async fn report(p: &Pool) {
    for c in &held(p).await {
        c.batch_execute("SELECT pg_stat_force_next_flush()")
            .await
            .unwrap();
    }
}

/// A finish finds its workflow by the key. The index of the unfinished ones,
/// which fits as well, still has an entry for each that finished since the
/// last vacuum, and a plan that the planner made for a few of them would read
/// them all, more with every finish.
#[test]
fn a_finish_reads_no_other_workflow() {
    let Some(at) = Pg::new("finish") else { return };
    const N: u64 = 2000;
    life(async {
        // Large enough that the engine leaves the statistics alone, which
        // know of no unfinished workflow.
        let old = format!(
            r"INSERT INTO {WORKFLOWS} (key, run, finished, input, outcome)
                  SELECT 'old/' || n, gen_random_uuid(), 9999999999999, '\x00', '\x00'
                  FROM generate_series(1, 20000) n;
              INSERT INTO {STEPS} (run, seq, name, data)
                  SELECT run, 1, 0, '\x00' FROM {WORKFLOWS};
              INSERT INTO {INBOX} (run, topic, data, consumed)
                  SELECT run, 'm', '\x00', true FROM {WORKFLOWS};
              ALTER TABLE {WORKFLOWS} SET (autovacuum_enabled = off);
              ANALYZE"
        );
        at_once(&at, &old).await;
        let d = builder(&at)
            .await
            .lease(Duration::from_secs(60))
            .poll(LONG)
            .workflow("w", async |run: &mut PgRun, n: u64| {
                let m: Option<u64> = run.recv("m", LONG).await?;
                Ok(n + m.unwrap())
            })
            .open()
            .await
            .unwrap();
        let p = d.journal().pool().clone();
        let read = async || {
            report(&p).await;
            let sql = "SELECT sum(idx_tup_read)::bigint FROM pg_stat_user_indexes
                       WHERE indexrelname LIKE '%unfinished'";
            number(&p, sql).await
        };
        let before = read().await;
        let next = Rc::new(Cell::new(0));
        let all: Vec<_> = (0..3)
            .map(|_| {
                let (d, next) = (d.clone(), next.clone());
                giong::spawn(async move {
                    while next.get() < N {
                        let id = next.replace(next.get() + 1);
                        d.start("w", id, &id).await.unwrap();
                        d.send("w", id, "m", &1u64).await.unwrap();
                        assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), id + 1);
                    }
                })
            })
            .collect();
        for one in all {
            one.await.unwrap();
        }
        let read = read().await - before;
        assert!(read < N as i64, "{read} entries for {N} finishes");
        // And each statement has one plan for all its executions, after five
        // that PostgreSQL makes to compare: planning takes longer than most
        // of them do.
        for c in &held(&p).await {
            let sql = "SELECT custom_plans, statement FROM pg_prepared_statements";
            for r in c.query(sql, &[]).await.unwrap() {
                let (plans, statement): (i64, &str) = (r.get(0).unwrap(), r.get(1).unwrap());
                assert!(plans < 20, "{plans} plans for {statement}");
            }
        }
    });
}

/// A workflow that is behind with its messages gets through them without
/// reading the others for each: neither those that wait nor those it had.
///
/// It has a server of its own. What a workflow had is cleared once no
/// transaction could see it, and another test's long one, in any database of
/// the server, would keep it.
#[test]
fn a_backlog_is_read_once() {
    if !alone("a_backlog_is_read_once") {
        return;
    }
    let Some(at) = Pg::new("behind") else { return };
    const N: u64 = 400;
    // An ANALYZE keeps what is deleted meanwhile from being cleared, however
    // long it takes; the test makes one itself.
    at.sql(&format!(
        "ALTER TABLE {INBOX} SET (autovacuum_enabled = false)"
    ));
    life(async {
        let gate = Rc::new(giong::sync::Notify::new());
        let g = gate.clone();
        let d = builder(&at)
            .await
            .lease(Duration::from_secs(60))
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                g.notified().await;
                for _ in 0..N {
                    run.recv::<u64>("m", LONG).await?;
                }
                Ok(())
            })
            .open()
            .await
            .unwrap();
        for id in 0..3 {
            d.start("w", id, &()).await.unwrap();
            let sends: Vec<_> = (0..N)
                .map(|n| {
                    let d = d.clone();
                    giong::spawn(async move {
                        // Those of one of them with keys.
                        if id == 2 {
                            return d.send_once("w", id, "m", &n.to_string(), &n).await;
                        }
                        d.send("w", id, "m", &n).await
                    })
                })
                .collect();
            for one in sends {
                one.await.unwrap().unwrap();
            }
        }
        // A service's usual workflow has a message or none: what the planner
        // knows, and makes its plans by.
        at_once(
            &at,
            &format!(
                r"INSERT INTO {INBOX} (run, topic, once, data)
                      SELECT gen_random_uuid(), 'm', CASE WHEN n % 2 = 0 THEN 'k' END, '\x00'
                      FROM generate_series(1, 20000) n;
                  ANALYZE"
            ),
        )
        .await;
        let p = d.journal().pool().clone();
        let read = async || {
            report(&p).await;
            let sql = format!(
                "SELECT (seq_tup_read + (SELECT sum(idx_tup_read) FROM pg_stat_user_indexes i
                                         WHERE i.relid = t.relid))::bigint
                 FROM pg_stat_user_tables t WHERE relname = '{INBOX}'"
            );
            number(&p, &sql).await
        };
        // One alone, and then two whose records are written together.
        let mut before = read().await;
        for (left, messages) in [(2, N), (0, 2 * N)] {
            match left {
                0 => gate.notify_waiters(),
                _ => gate.notify_one(),
            }
            until(async || d.running() == left).await;
            let now = read().await;
            let each = (now - before) / messages as i64;
            // Those that wait would be 200 on average, and so would those it had.
            assert!(each < 100, "{each} rows read for each message");
            before = now;
        }
    });
}

/// Whether this test runs in a process of its own, which starts a server of
/// its own. If not, it is run in one now.
fn alone(test: &str) -> bool {
    const ALONE: &str = "GIONG_DURABLE_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let mut run = std::process::Command::new(std::env::current_exe().unwrap());
    let ended = run.args(["--exact", test]).env(ALONE, "1").status();
    assert!(ended.unwrap().success());
    false
}

/// Counts the rows of a table that are not the journal's own.
fn rows(table: &str) -> String {
    format!("SELECT count(*) FROM {table} t WHERE t::text NOT LIKE '%filler%'")
}

/// How many rows of a table and entries of its indexes were read.
async fn rows_read(p: &Pool, table: &str) -> i64 {
    report(p).await;
    let sql = format!(
        "SELECT (seq_tup_read + (SELECT sum(idx_tup_read) FROM pg_stat_user_indexes i
                                 WHERE i.relid = t.relid))::bigint
         FROM pg_stat_user_tables t WHERE relname = '{table}'"
    );
    number(p, &sql).await
}

/// Whatever the tables were like when PostgreSQL last looked at them, it finds
/// each row by an index: in a new database, where it knows nothing of them; and
/// after many workflows were forgotten, when autovacuum finds next to nothing
/// in tables of many pages. For it takes such a table for a small one, and a
/// connection keeps the plan that reads it as a whole while it fills up.
#[test]
fn rows_are_found_by_an_index_whatever_the_tables_were_like() {
    let Some(at) = Pg::new("burst") else { return };
    life(async {
        let d = builder(&at)
            .await
            .lease(Duration::from_secs(60))
            .poll(200 * MS)
            .workflow("w", async |run: &mut PgRun, _: ()| {
                let mut sum = run.step("none", async |_| Ok(0)).await?;
                for _ in 0..4 {
                    sum += run.recv::<u64>("m", LONG).await?.unwrap();
                }
                Ok(sum)
            })
            .open()
            .await
            .unwrap();
        let p = d.journal().pool().clone();
        let next = Cell::new(0);
        let run = async |workflows: u64, together: u64| {
            for _ in 0..workflows / together {
                let all: Vec<_> = (0..together)
                    .map(|_| {
                        let (d, id) = (d.clone(), next.replace(next.get() + 1));
                        giong::spawn(async move {
                            d.start("w", id, &()).await.unwrap();
                            for n in 0..4u64 {
                                // One with a key is kept, the other goes.
                                match n % 2 {
                                    0 => d.send("w", id, "m", &n).await.unwrap(),
                                    _ => {
                                        let key = n.to_string();
                                        d.send_once("w", id, "m", &key, &n).await.unwrap();
                                    }
                                }
                            }
                            assert_eq!(d.call::<_, u64>("w", id, &()).await.unwrap(), 6);
                            // Told again after the end: that it was stored is
                            // looked up.
                            d.send_once("w", id, "m", "1", &1u64).await.unwrap();
                        })
                    })
                    .collect();
                for one in all {
                    one.await.unwrap();
                }
            }
        };
        // A sanitizer changes nothing in what the server does.
        let loads: &[_] = match cfg!(giong_tsan) {
            true => &[(99, 3)],
            false => &[(99, 3), (1500, 750), (300, 1), (300, 3)],
        };
        for state in ["new", "emptied", "truncated"] {
            if state == "emptied" {
                // As a quiet night leaves them after a busy day: the indexes
                // are as large as they were.
                d.forget(Duration::ZERO).await.unwrap();
                for table in [WORKFLOWS, STEPS, INBOX] {
                    assert_eq!(number(&p, &rows(table)).await, 0, "{table}");
                }
                // In short transactions: a long one would keep what other
                // tests delete at that time from being cleared.
                let n = "generate_series(m * 5000 + 1, m * 5000 + 5000) AS n";
                let fill = format!(
                    "DO $$ BEGIN FOR m IN 0..19 LOOP
                         INSERT INTO {WORKFLOWS} (key, run, input, started)
                         SELECT 'x/' || n, gen_random_uuid(), '', -1 FROM {n};
                         COMMIT;
                         INSERT INTO {STEPS} SELECT gen_random_uuid(), -1, 'x', '' FROM {n};
                         COMMIT;
                         INSERT INTO {INBOX} (run, topic, once, data)
                         SELECT gen_random_uuid(), 'x', n, '' FROM {n};
                         COMMIT;
                     END LOOP; END $$"
                );
                at_once(&at, &fill).await;
                for some in [
                    format!("{WORKFLOWS} WHERE started = -1"),
                    format!("{STEPS} WHERE seq = -1"),
                    // All but two: of none, the planner takes the way
                    // through the index for short.
                    format!("{INBOX} WHERE topic = 'x' AND once::int > 2"),
                ] {
                    at_once(&at, &format!("DELETE FROM {some}")).await;
                }
                let all = format!("{WORKFLOWS}, {STEPS}, {INBOX}");
                let sizes = format!(
                    "SELECT sum(pg_relation_size(name::regclass))::bigint
                     FROM unnest(string_to_array('{all}', ', ')) AS name"
                );
                let before = number(&p, &sizes).await;
                at_once(&at, &format!("VACUUM ANALYZE {all}")).await;
                // An index does not get smaller. If its table did, it would
                // look like the longer way once there were millions of rows.
                assert_eq!(number(&p, &sizes).await, before);
            } else if state == "truncated" {
                at_once(&at, &format!("TRUNCATE {WORKFLOWS}, {STEPS}, {INBOX}")).await;
                PgJournal::migrate(&p).await.unwrap();
            }
            for &(workflows, together) in loads {
                let read = async || {
                    let mut read = [0; 3];
                    for (n, table) in read.iter_mut().zip([WORKFLOWS, STEPS, INBOX]) {
                        *n = rows_read(&p, table).await;
                    }
                    read
                };
                let before = read().await;
                run(workflows, together).await;
                let each = read()
                    .await
                    .iter()
                    .zip(before)
                    .map(|(now, before)| (now - before) / workflows as i64)
                    .collect::<Vec<_>>();
                // Read whole for each message, the inbox costs 20,000.
                assert!(
                    each.iter().all(|n| *n < 50),
                    "{state}, {together} together: {each:?} rows for each workflow"
                );
            }
        }
    });
}

/// A service whose role has the four rights on the tables and does not own
/// them cannot have them analyzed, and works all the same.
#[test]
fn the_tables_may_be_of_another_role() {
    let Some(at) = Pg::new("role") else { return };
    let role = format!("giong_guest_{}", std::process::id());
    at.sql(&format!(
        "CREATE ROLE {role}; GRANT USAGE ON SCHEMA public TO {role};
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {role};
         DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET role = %L',
         current_database(), '{role}'); END $$"
    ));
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async |_: &mut PgRun, n: u64| Ok(n))
            .open()
            .await
            .unwrap();
        assert_eq!(
            d.journal()
                .pool()
                .query_one("SELECT current_user::text", &[])
                .await
                .unwrap()
                .get::<&str>(0)
                .unwrap(),
            role
        );
        let all: Vec<_> = (0..2000u64)
            .map(|id| {
                let d = d.clone();
                giong::spawn(async move { d.call::<_, u64>("w", id, &id).await })
            })
            .collect();
        for one in all {
            one.await.unwrap().unwrap();
        }
        d.shutdown(LONG).await.unwrap();
    });
    let admin = common::pg::url("postgres").unwrap();
    let name = format!("d_{}_role", std::process::id());
    giong::block_on(async {
        let c = pool(&admin);
        for sql in [
            format!("DROP DATABASE {name} WITH (FORCE)"),
            format!("DROP ROLE {role}"),
        ] {
            c.batch_execute(&sql).await.unwrap();
        }
    });
}

/// A connection to a server that is a standby since a failover is not the
/// step's fault.
#[test]
fn a_standby_is_a_database_that_is_away() {
    let Some(at) = Pg::new("standby") else { return };
    at.sql("CREATE TABLE effect (n BIGINT)");
    life(async {
        let runs = Rc::new(Cell::new(0));
        let r = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                run.tx_step_with("s", Retry::never(), async |tx| {
                    r.set(r.get() + 1i64);
                    if r.get() == 1 {
                        tx.batch_execute("SET LOCAL transaction_read_only = on")
                            .await?;
                    }
                    tx.execute("INSERT INTO effect VALUES (1)", &[]).await?;
                    Ok(r.get())
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, i64>("w", 1, &()).await.unwrap(), 2);
    });
}

/// The journal stays the same whatever a connection's `search_path` says:
/// one that a step sets, and one where a schema appears before the
/// journal's.
#[test]
fn the_journal_is_found_whatever_the_search_path_is() {
    let Some(at) = Pg::new("search_path") else {
        return;
    };
    at.sql(&format!(
        "CREATE SCHEMA tenant; CREATE TABLE tenant.t (n BIGINT);
         CREATE TABLE tenant.{STEPS} (LIKE public.{STEPS} INCLUDING ALL)"
    ));
    let open = async || {
        PgJournal::migrate(&pool(&at.url)).await.unwrap();
        builder(&at)
            .await
            .workflow("w", async |run: &mut PgRun, _: ()| {
                run.tx_step_with("s", Retry::never(), async |tx| {
                    tx.batch_execute("SET LOCAL search_path = tenant").await?;
                    tx.execute("INSERT INTO t VALUES (1)", &[]).await?;
                    Ok(())
                })
                .await?;
                let v: Option<u64> = run.recv("v", LONG).await?;
                Ok(v.unwrap())
            })
            .open()
            .await
            .unwrap()
    };
    life(async {
        let d = open().await;
        d.start("w", 1, &()).await.unwrap();
        let steps = format!("SELECT count(*) FROM public.{STEPS}");
        until(async || number(d.journal().pool(), &steps).await > 0).await;
        d.shutdown(LONG).await.unwrap();
        // The default search_path is "$user", public.
        let mine = "DO $$ BEGIN EXECUTE format('CREATE SCHEMA %I', current_user); END $$";
        at_once(&at, mine).await;
        let d = open().await;
        until(async || d.running() == 1).await;
        d.send("w", 1, "v", &5u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 5);
        let p = d.journal().pool();
        assert_eq!(number(p, "SELECT count(*) FROM tenant.t").await, 1);
        let strays = format!("SELECT count(*) FROM tenant.{STEPS}");
        assert_eq!(number(p, &strays).await, 0);
        let journals = format!("SELECT count(*) FROM pg_class WHERE relname = '{WORKFLOWS}'");
        assert_eq!(number(p, &journals).await, 1);
    });
}

/// What is wrong with the database is said when the journal is made or
/// opened, not by every workflow.
#[test]
fn a_database_that_cannot_be_used_is_refused() {
    let Some(at) = Pg::new("refused") else { return };
    at.sql(&format!("DROP TABLE {WORKFLOWS}"));
    let name = format!("d_{}_latin1", std::process::id());
    at.sql(&format!("DROP DATABASE IF EXISTS {name}"));
    at.sql(&format!(
        "CREATE DATABASE {name} ENCODING 'LATIN1' LOCALE 'C' TEMPLATE template0"
    ));
    life(async {
        let e = builder(&at).await.open().await.unwrap_err();
        assert!(e.to_string().contains("PgJournal::migrate"), "{e}");
        let url = common::pg::url(&name).unwrap();
        let e = PgJournal::migrate(&pool(&url)).await.unwrap_err();
        assert!(e.message().contains("LATIN1"), "{e}");
    });
}
