//! The engine over PostgreSQL.
#![cfg(all(unix, feature = "postgres"))]

mod common;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::{Duration, Instant};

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
        // The tests run beside each other: two with one name would drop the
        // database under each other, now and then.
        static NAMES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let new = NAMES.lock().unwrap().insert(test.to_owned());
        assert!(new, "two tests have a database named {test:?}");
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

    /// What the transactions of the database are if they do not say it.
    fn isolation(&self, is: &str) {
        self.sql(&format!(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation = %L',
             current_database(), '{is}'); END $$"
        ));
    }
}

const ISOLATIONS: [&str; 3] = ["read committed", "repeatable read", "serializable"];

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
        let (stop, kills) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
        let (stopped, count) = (stop.clone(), kills.clone());
        let killer = giong::spawn(async move {
            let admin = pool(&admin);
            // Less and less often: on a busy machine a transaction may take
            // longer than any fixed interval.
            let mut every = 20 * MS;
            while !stopped.get() {
                count.set(count.get() + number(&admin, &kill).await);
                giong::time::sleep(every).await;
                every += every / 10;
            }
        });
        let mut n = 0;
        // More of them where they are done before many connections were ended.
        while kills.get() <= 20 {
            let calls: Vec<_> = (n..n + N)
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
            for (id, call) in (n..n + N).zip(calls) {
                assert_eq!(call.await.unwrap(), id);
            }
            n += N;
        }
        stop.set(true);
        killer.await.unwrap();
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
        assert_eq!(each, n * 4);
    });
}

/// So does a connection that is dead when the step begins, whatever the step
/// makes of the error of its first statement.
#[test]
fn a_dead_connection_is_no_attempt_of_the_step() {
    let Some(at) = Pg::new("dead") else { return };
    let admin = common::pg::url("postgres").unwrap();
    let kill = "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
                WHERE datname LIKE $1";
    let database = format!("d_{}_dead", std::process::id());
    life(async {
        let runs = Rc::new(Cell::new(0));
        let (seen, admin) = (runs.clone(), pool(&admin));
        let d = Durable::builder(at.journal().await)
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                run.tx_step_with("s", Retry::never(), async |tx| {
                    runs.set(runs.get() + 1);
                    if runs.get() == 1 {
                        admin.query(kill, &[&database]).await?;
                    }
                    match tx.query_one("SELECT 7::int8", &[]).await {
                        Ok(row) => Ok(row.get::<i64>(0)?),
                        Err(_) => Err(Failure::new("no seven")),
                    }
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        // Until the journal answers.
        let seven = loop {
            match d.call::<_, i64>("w", 1, &()).await {
                Ok(v) => break v,
                Err(e) => assert_eq!(e.code(), Code::DurableJournal, "{e}"),
            }
            giong::time::sleep(5 * MS).await;
        };
        assert_eq!((seven, seen.get()), (7, 2));
    });
}

/// The server ends the session with the error of a statement.
const END_SESSION: &str = "SET LOCAL exit_on_error = on; SELECT 1 / 0";

/// A session that the server ends for what the step did with it is not a
/// database that is away: the next attempt would end like this one, so it
/// counts, and what the step says of it is recorded.
#[test]
fn a_session_that_the_step_ended_is_an_attempt() {
    let Some(at) = Pg::new("ended") else { return };
    // What the step does last, and how many attempts that takes of two.
    let cases = [
        ("ends it", 2),
        ("returns", 2),
        ("fails", 2),
        ("gives up", 1),
    ];
    life(async {
        let runs = Rc::new(Cell::new(0));
        let seen = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, what: String| {
                let twice = Retry::new().attempts(2).first_wait(MS);
                run.tx_step_with("s", twice, async |tx| {
                    runs.set(runs.get() + 1);
                    if what == "ends it" {
                        let ended = tx.batch_execute(END_SESSION).await;
                        return ended.map_err(|_| Failure::new("of its own"));
                    }
                    let limit = "SET LOCAL idle_in_transaction_session_timeout = '20ms'";
                    tx.batch_execute(limit).await?;
                    while !tx.is_closed() {
                        giong::time::sleep(MS).await;
                    }
                    match &*what {
                        "returns" => Ok(()),
                        "fails" => Ok(tx.batch_execute("SELECT 1").await?),
                        _ => Err(Failure::permanent("of its own")),
                    }
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        for (what, attempts) in cases {
            let what = what.to_owned();
            let call = d.call::<_, ()>("w", &*what, &what);
            let called = giong::time::timeout(Duration::from_secs(20), call).await;
            let e = called.expect("it runs for ever").unwrap_err();
            assert_eq!(seen.take(), attempts, "{what}: {e}");
            let why = match &*what {
                "returns" | "fails" => "25P03",
                _ => "of its own",
            };
            assert!(e.to_string().contains(why), "{what}: {e}");
        }
    });
}

/// Some of what a step does itself looks like a database that is away: the
/// time limit of a connection pooler, which says `08P01`, a transaction that
/// takes no writes, or a session that it had ended. The journal answers all
/// the while, so it is the step's failure in the end. An error of another
/// database, which cannot be reached, is that at once.
#[test]
fn a_step_that_loses_its_database_by_itself_fails_in_the_end() {
    let Some(at) = Pg::new("by_itself") else {
        return;
    };
    // What the step does, how many attempts it has, and how often it runs.
    let cases = [
        ("another database", 1, 1, "GIONG-E3002"),
        ("pooler", 1, 8, "idle transaction timeout"),
        ("pooler", 3, 10, "after 3 attempts"),
        ("no writes", 1, 8, "read-only"),
        ("ends itself", 1, 8, "administrator command"),
    ];
    life(async {
        let runs = Rc::new(RefCell::new(HashMap::new()));
        let seen = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, how: (String, u32)| {
                let tries = Retry::new().attempts(how.1).first_wait(MS);
                run.tx_step_with("s", tries, async |tx| {
                    *runs.borrow_mut().entry(how.clone()).or_insert(0) += 1;
                    match &*how.0 {
                        "another database" => {
                            let nobody = Config::new().host("127.0.0.1").port(1);
                            Pool::new(nobody, 1).batch_execute("SELECT 1").await?;
                        }
                        "pooler" => {
                            let raise = "RAISE EXCEPTION 'idle transaction timeout'
                                         USING ERRCODE = '08P01'";
                            let raise = format!("DO $$ BEGIN {raise}; END $$");
                            tx.batch_execute(&raise).await?;
                        }
                        // The step's record is the write that is refused.
                        "no writes" => tx.batch_execute("SET TRANSACTION READ ONLY").await?,
                        _ => {
                            let end = "SELECT pg_terminate_backend(pg_backend_pid())";
                            tx.batch_execute(end).await?;
                        }
                    }
                    Ok(())
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        let calls: Vec<_> = (0..)
            .zip(cases)
            .map(|(id, (what, attempts, _, _))| {
                let (d, how) = (d.clone(), (what.to_owned(), attempts));
                giong::spawn(async move { d.call::<_, ()>("w", id, &how).await })
            })
            .collect();
        for (call, (what, attempts, times, why)) in calls.into_iter().zip(cases) {
            let called = giong::time::timeout(LONG, call).await;
            let e = called.expect("it runs for ever").unwrap().unwrap_err();
            assert_eq!(e.code(), Code::DurableWorkflowFailed, "{what}: {e}");
            assert!(e.to_string().contains(why), "{what}: {e}");
            let ran = seen.borrow()[&(what.to_owned(), attempts)];
            assert_eq!(ran, times, "{what}, {attempts} attempts");
        }
    });
}

/// Unless the journal takes no writes either, as during a failover, however
/// long that lasts: what was lost then does not count when it is over.
#[test]
fn a_database_that_takes_no_writes_for_long_is_away() {
    let Some(at) = Pg::new("no_writes") else {
        return;
    };
    let other = pool(&at.url);
    life(async {
        let runs = Rc::new(Cell::new(0));
        let over = other.clone();
        let d = Durable::builder(at.journal().await)
            // Its renewal is refused, and no step begins without it.
            .lease(LONG * 3)
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                run.tx_step_with("s", Retry::never(), async |tx| {
                    runs.set(runs.get() + 1);
                    if runs.get() == 8 {
                        // The step loses its database once more, and right
                        // after that writes are taken again.
                        let sql = format!("DROP TRIGGER refuse ON {WORKERS}");
                        over.batch_execute(&sql).await?;
                    }
                    if runs.get() < 9 {
                        tx.batch_execute("SET TRANSACTION READ ONLY").await?;
                    }
                    Ok(runs.get())
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        // Not the reads, which have a write in them: the workflow would only
        // rest until they work again.
        let refuse = format!(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'no' USING ERRCODE = '25006'; END $$;
             CREATE TRIGGER refuse BEFORE UPDATE ON {WORKERS} FOR EACH STATEMENT
             WHEN (current_query() LIKE 'UPDATE %') EXECUTE FUNCTION refuse()"
        );
        other.batch_execute(&refuse).await.unwrap();
        assert_eq!(d.call::<_, i32>("w", 1, &()).await.unwrap(), 9);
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
        let runs = Rc::new(Cell::new(0));
        let open = async |who: &'static str, waits: bool| {
            let (gate, runs) = (gate.clone(), runs.clone());
            Durable::builder(at.journal().await)
                .workflow("w", async move |run: &mut PgRun, _: ()| {
                    let (gate, runs) = (gate.clone(), runs.clone());
                    run.tx_step("s", async |tx| {
                        runs.set(runs.get() + 1);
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
        // Once on each: that it was refused is no failure of the step.
        assert_eq!(runs.get(), 2);
        assert_eq!(
            number(&p, "SELECT count(*) FROM effect WHERE who = 'quick'").await,
            1
        );
        assert_eq!(number(&p, "SELECT count(*) FROM effect").await, 1);
        assert_eq!(number(&p, &rows(STEPS)).await, 1);
    });
}

/// A transactional step whose place another execution took meanwhile did not
/// fail: it is not tried again, and what was recorded there is its value.
#[test]
fn a_transactional_step_whose_place_is_taken_did_not_fail() {
    let Some(at) = Pg::new("taken") else { return };
    life(async {
        let runs = Rc::new(Cell::new(0));
        let (r, other) = (runs.clone(), pool(&at.url));
        let d = builder(&at)
            .await
            .lease(LONG)
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                run.step("five", async |_| Ok(5u64)).await?;
                let step = run.tx_step("s", async |_| {
                    if r.replace(r.get() + 1) == 0 {
                        let take = format!(
                            "INSERT INTO {STEPS} (run, seq, name, data)
                             SELECT run, 2, 's', data FROM {STEPS} WHERE name = 'five'"
                        );
                        other.execute(&take, &[]).await?;
                    }
                    Ok(7u64)
                });
                step.await.map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 5);
        assert_eq!(runs.get(), 1);
    });
}

/// A worker that was suspended in a transactional step for so long that
/// another one took the workflow over, finished it and forgot it does not
/// commit the step either: no record of it is left to tell.
#[test]
fn a_step_of_a_forgotten_workflow_commits_nothing() {
    for (n, isolation) in ISOLATIONS.into_iter().enumerate() {
        let Some(at) = Pg::new(&format!("replaced_gone_{n}")) else {
            return;
        };
        at.isolation(isolation);
        at.sql("CREATE TABLE effect (who TEXT)");
        life(async {
            let (gate, log) = (Rc::new(giong::sync::Notify::new()), Log::default());
            let open = async |who: &'static str, waits: bool| {
                let (gate, log) = (gate.clone(), log.clone());
                Durable::builder(at.journal().await)
                    .workflow("w", async move |run: &mut PgRun, _: ()| {
                        run.tx_step("s", async |tx| {
                            tx.execute("INSERT INTO effect VALUES ($1)", &[&who])
                                .await?;
                            log.add(who);
                            if waits && log.len() == 1 {
                                gate.notified().await;
                            }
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
            until(async || log.len() == 1).await;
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
            assert_eq!(number(&p, &of("quick")).await, 1, "{isolation}");
            assert_eq!(number(&p, &of("slow")).await, 0, "{isolation}");
            assert_eq!(number(&p, &rows(STEPS)).await, 0, "{isolation}");
        });
    }
}

/// A step that a replaced worker commits while its workflow is taken over
/// was done: its successor reads the journal once the step is there, and does
/// not begin it again. The step of an application that may be done only once
/// would fail there each time, and nothing would tell why.
#[test]
fn a_step_that_commits_during_a_take_over_was_done() {
    for (n, isolation) in ISOLATIONS.into_iter().enumerate() {
        let Some(at) = Pg::new(&format!("replaced_late_{n}")) else {
            return;
        };
        at.isolation(isolation);
        // A record waits in its commit for whoever has this lock.
        at.sql(&format!(
            "CREATE TABLE payment (id INT PRIMARY KEY, who TEXT);
             CREATE FUNCTION waits() RETURNS trigger LANGUAGE plpgsql
             AS 'BEGIN PERFORM pg_advisory_xact_lock(1); RETURN NULL; END';
             CREATE CONSTRAINT TRIGGER waits AFTER INSERT ON {STEPS}
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION waits()"
        ));
        life(async {
            let log = Log::default();
            let open = async |who: &'static str| {
                let log = log.clone();
                Durable::builder(at.journal().await)
                    .workflow("w", async move |run: &mut PgRun, _: ()| {
                        let pays = run.tx_step("s", async |tx| {
                            log.add(who);
                            tx.execute("INSERT INTO payment VALUES (1, $1)", &[&who])
                                .await?;
                            Ok(who.to_owned())
                        });
                        pays.await.map_err(Failure::from)
                    })
                    .lease(Duration::from_secs(60))
                    .poll(20 * MS)
                    .open()
                    .await
                    .unwrap()
            };
            let old = open("old").await;
            let p = old.journal().pool().clone();
            let mut lock = p.get().await.unwrap();
            let lock = lock.transaction().await.unwrap();
            lock.batch_execute("SELECT pg_advisory_xact_lock(1)")
                .await
                .unwrap();
            old.start("w", 1, &()).await.unwrap();
            let commits = "SELECT count(*) FROM pg_stat_activity
                           WHERE datname = current_database() AND wait_event = 'advisory'";
            until(async || number(&p, commits).await == 1).await;
            p.batch_execute(&format!("UPDATE {WORKERS} SET until = 1"))
                .await
                .unwrap();
            // It has looked once when it is open.
            let new = open("new").await;
            assert_eq!(new.running(), 0, "{isolation}");
            lock.commit().await.unwrap();
            until(async || new.status("w", 1).await.unwrap() == Some(Status::Done)).await;
            assert_eq!(log.take(), ["old"], "{isolation}");
            let done = new.call::<_, String>("w", 1, &()).await.unwrap();
            assert_eq!(done, "old", "{isolation}");
        });
    }
}

/// Nor does it commit a step that its successor is still in: the successor
/// may run other code, and would find a step there that is not its own.
#[test]
fn a_worker_that_was_replaced_records_no_step_for_its_successor() {
    for (n, isolation) in ISOLATIONS.into_iter().enumerate() {
        let Some(at) = Pg::new(&format!("replaced_step_{n}")) else {
            return;
        };
        at.isolation(isolation);
        at.sql("CREATE TABLE effect (step TEXT)");
        life(async {
            let log = Log::default();
            let open = async |step: &'static str, gate: &Rc<giong::sync::Notify>| {
                let (gate, log) = (gate.clone(), log.clone());
                Durable::builder(at.journal().await)
                    .workflow("w", async move |run: &mut PgRun, _: ()| {
                        run.tx_step(step, async |tx| {
                            tx.execute("INSERT INTO effect VALUES ($1)", &[&step])
                                .await?;
                            log.add(step);
                            if log.len() <= 2 {
                                gate.notified().await;
                            }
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
            assert_eq!(number(&p, &of("new")).await, 1, "{isolation}");
            assert_eq!(number(&p, &of("old")).await, 0, "{isolation}");
        });
    }
}

/// Nor does it record that a step failed, which its successor is in: it may
/// have failed over just that. A conflict with what the successor wrote would
/// be the end of a workflow that has nothing wrong.
#[test]
fn a_worker_that_was_replaced_records_no_failure_for_its_successor() {
    for (n, isolation) in ISOLATIONS.into_iter().enumerate() {
        let Some(at) = Pg::new(&format!("replaced_fails_{n}")) else {
            return;
        };
        at.isolation(isolation);
        at.sql("CREATE TABLE payment (id INT, who TEXT)");
        life(async {
            let log = Log::default();
            // Those whose number is odd fail by themselves too. The new one's
            // steps are tried again: a serializable database refuses one now
            // and then over what the others do.
            let open = async |who: &'static str, gate: &Rc<giong::sync::Notify>| {
                let (gate, log) = (gate.clone(), log.clone());
                let retry = match who {
                    "old" => Retry::never(),
                    _ => Retry::new().attempts(100).first_wait(MS),
                };
                Durable::builder(at.journal().await)
                    .workflow("w", async move |run: &mut PgRun, id: i32| {
                        let paid = run.tx_step_with("pay", retry, async |tx| {
                            tx.execute("INSERT INTO payment VALUES ($1, $2)", &[&id, &who])
                                .await?;
                            log.add(who);
                            if log.len() <= 4 {
                                gate.notified().await;
                            }
                            match who == "old" && id % 2 == 1 {
                                true => Err(Failure::permanent("it lost")),
                                false => Ok(who.to_owned()),
                            }
                        });
                        Ok(paid.await?)
                    })
                    .lease(Duration::from_secs(60))
                    .poll(20 * MS)
                    .open()
                    .await
                    .unwrap()
            };
            let gates = [(); 2].map(|()| Rc::new(giong::sync::Notify::new()));
            let old = open("old", &gates[0]).await;
            for id in 0..2 {
                old.start("w", id, &id).await.unwrap();
            }
            until(async || log.len() == 2).await;
            let p = old.journal().pool().clone();
            p.batch_execute(&format!("UPDATE {WORKERS} SET until = 1"))
                .await
                .unwrap();
            let new = open("new", &gates[1]).await;
            until(async || log.len() == 4).await;
            gates[0].notify_waiters();
            until(async || old.running() == 0).await;
            gates[1].notify_waiters();
            for id in 0..2 {
                let by = new.call::<_, String>("w", id, &id).await;
                assert_eq!(by.unwrap(), "new", "{isolation}, {id}");
            }
            let paid = "SELECT count(*) FROM payment WHERE who = 'new'";
            assert_eq!(number(&p, paid).await, 2, "{isolation}");
            let paid = "SELECT count(*) FROM payment";
            assert_eq!(number(&p, paid).await, 2, "{isolation}");
        });
    }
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
    let Some(at) = Pg::new("lease_ended") else {
        return;
    };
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

/// A pool that keeps one statement on a connection at a time, or two, is
/// enough for many workflows: the engine waits for no statement while it
/// holds what that one needs.
#[test]
fn a_small_limit_of_the_pools_statements_is_enough() {
    let Some(at) = Pg::new("pipeline") else {
        return;
    };
    at.sql("CREATE TABLE done (id BIGINT)");
    for (n, (size, limit)) in [(1, 1), (2, 1), (2, 2)].into_iter().enumerate() {
        life(async {
            // The 5 s that a statement waits otherwise are few on a slow machine.
            let p = Pool::new(Config::from_url(&at.url).unwrap(), size)
                .max_pipeline(limit)
                .wait_timeout(Duration::from_secs(30));
            let d = Durable::builder(PgJournal::new(p.clone()))
                .workflow("w", async |run: &mut PgRun, id: i64| {
                    let one = run.step("one", async |_| Ok(1i64)).await?;
                    run.tx_step("two", async |tx| {
                        tx.execute("INSERT INTO done VALUES ($1)", &[&id]).await?;
                        Ok(())
                    })
                    .await?;
                    let v: Option<i64> = run.recv("v", LONG).await?;
                    Ok(id + one + v.unwrap())
                })
                .open()
                .await
                .unwrap();
            let first = n as i64 * 100;
            let calls: Vec<_> = (first..first + 60)
                .map(|id| {
                    let d = d.clone();
                    giong::spawn(async move {
                        d.start("w", id, &id).await.unwrap();
                        d.send("w", id, "v", &7i64).await.unwrap();
                        (id, d.call::<_, i64>("w", id, &id).await.unwrap())
                    })
                })
                .collect();
            for call in calls {
                let (id, output) = call.await.unwrap();
                assert_eq!(output, id + 8, "size {size}, limit {limit}");
            }
            let done = format!("SELECT count(DISTINCT id) FROM done WHERE id >= {first}");
            assert_eq!(number(&p, &done).await, 60);
            assert_eq!(number(&p, &done.replace("DISTINCT id", "*")).await, 60);
            assert_eq!(p.stats().timeouts, 0, "size {size}, limit {limit}");
        });
    }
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
                .lease(6000 * MS)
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

/// Workflows of an owner that has no row are found by the next worker that
/// comes: a crash while a lease is lost leaves them so.
#[test]
fn workflows_of_an_unknown_owner_are_found() {
    let Some(at) = Pg::new("orphans") else { return };
    life(async {
        let open = async || {
            let wait = async |run: &mut PgRun, _: ()| {
                let v: Option<u32> = run.recv("v", LONG).await?;
                Ok(v.unwrap())
            };
            let d = builder(&at).await.lease(LONG).workflow("w", wait);
            d.open().await.unwrap()
        };
        let first = open().await;
        first.start("w", 1, &()).await.unwrap();
        first.shutdown(Duration::ZERO).await.unwrap();
        let lost = format!("DELETE FROM {WORKERS}");
        pool(&at.url).batch_execute(&lost).await.unwrap();
        let second = open().await;
        until(async || second.running() == 1).await;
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

/// What is more than one statement may have is written in one transaction,
/// and is there when it is answered.
#[test]
fn a_batch_of_several_statements_is_committed() {
    let Some(at) = Pg::new("several") else {
        return;
    };
    const MANY: u64 = 1001;
    life(async {
        let wait = async |run: &mut PgRun, _: ()| {
            let _: Option<u64> = run.recv("never", LONG * 9).await?;
            Ok(())
        };
        let d = builder(&at).await.lease(LONG).poll(LONG);
        let d = d.workflow("w", wait).open().await.unwrap();
        for table in [WORKFLOWS, INBOX] {
            let all: Vec<_> = (0..MANY)
                .map(|id| {
                    let d = d.clone();
                    giong::spawn(async move {
                        match table {
                            WORKFLOWS => d.start("w", id, &()).await.map(|_| ()),
                            _ => d.send("w", id, "t", &id).await,
                        }
                    })
                })
                .collect();
            for one in all {
                one.await.unwrap().unwrap();
            }
            let count = number(d.journal().pool(), &rows(table)).await;
            assert_eq!(count, MANY as i64, "{table}");
        }
    });
}

/// A transaction of several statements ends soon if its worker is suspended
/// in the middle of it: others wait for what it has locked. But not while a
/// large statement of it is on its way over a slow line.
#[test]
fn a_transaction_of_several_statements_has_a_limit() {
    let Some(at) = Pg::new("limits") else { return };
    at.sql(&format!(
        "CREATE TABLE seconds (what TEXT, most INT);
         CREATE FUNCTION look() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             INSERT INTO seconds SELECT TG_OP || ' ' || TG_TABLE_NAME, setting::int / 1000
             FROM pg_settings WHERE name = 'idle_in_transaction_session_timeout';
             RETURN NULL;
         END $$;
         CREATE TRIGGER look AFTER INSERT ON {STEPS} EXECUTE FUNCTION look();
         CREATE TRIGGER look AFTER INSERT ON {INBOX} EXECUTE FUNCTION look();
         CREATE TRIGGER look AFTER UPDATE OF owner ON {WORKFLOWS} EXECUTE FUNCTION look();
         CREATE TRIGGER gone AFTER DELETE ON {WORKFLOWS} EXECUTE FUNCTION look()"
    ));
    life(async {
        let p = pool(&at.url);
        let seconds = async |what: &str| {
            let sql = format!(
                "WITH s AS (DELETE FROM seconds RETURNING *)
                 SELECT min(most), max(most) FROM s WHERE what = '{what}'"
            );
            let row = p.query_one(&sql, &[]).await.unwrap();
            [0, 1].map(|at| row.get::<Option<i32>>(at).unwrap().unwrap_or(-1))
        };
        const LARGE: usize = 12_000_000;
        let open = async || {
            let d = builder(&at).await.lease(LONG * 3).poll(20 * MS);
            let d = d.workflow("w", async |run: &mut PgRun, _: ()| {
                run.step("s", async |_| Ok("x".repeat(LARGE))).await?;
                run.recv::<String>("m", LONG * 9).await?;
                run.recv::<String>("m", LONG * 9).await?;
                Ok(())
            });
            d.open().await.unwrap()
        };
        let d = open().await;
        // Two at once: more than one statement has.
        for step in ["start", "send"] {
            let both = [1, 2].map(|id| {
                let d = d.clone();
                giong::spawn(async move {
                    match step {
                        "start" => d.start("w", id, &()).await.map(drop),
                        _ => d.send("w", id, "m", &"x".repeat(LARGE)).await,
                    }
                })
            });
            for one in both {
                one.await.unwrap().unwrap();
            }
            if step == "start" {
                let steps = format!("SELECT count(*) FROM {STEPS} WHERE name = 's'");
                until(async || number(&p, &steps).await == 2).await;
                // A wait may have written its end already, alone.
                let [_, most] = seconds(&format!("INSERT {STEPS}")).await;
                assert_eq!(most, 130);
            }
        }
        assert_eq!(seconds(&format!("INSERT {INBOX}")).await, [130; 2]);
        // The locks of a take-over, and of what is forgotten.
        d.shutdown(Duration::ZERO).await.unwrap();
        seconds("").await;
        let d = open().await;
        until(async || d.running() == 2).await;
        assert_eq!(seconds(&format!("UPDATE {WORKFLOWS}")).await, [10; 2]);
        for id in [1, 2] {
            d.send("w", id, "m", &String::new()).await.unwrap();
            d.call::<_, ()>("w", id, &()).await.unwrap();
        }
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 2);
        assert_eq!(seconds(&format!("DELETE {WORKFLOWS}")).await, [10; 2]);
    });
}

/// An input, a message and an output that are larger than a result are read in
/// parts, too.
#[test]
fn a_large_input_message_or_output_is_read_in_parts() {
    let Some(at) = Pg::new("large") else { return };
    let large = |n: u32| -> Vec<u8> { (0..100_000).map(|i| (i * 31 + n) as u8).collect() };
    life(async {
        let small = Config::from_url(&at.url).unwrap().max_result_size(32 << 10);
        let d = Durable::builder(PgJournal::new(Pool::new(small, 8)))
            .workflow("w", async |run: &mut PgRun, input: Vec<u8>| {
                let m: Option<Vec<u8>> = run.recv("m", LONG).await?;
                Ok([input, m.unwrap()].concat())
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &large(1)).await.unwrap();
        d.send("w", 1, "m", &large(2)).await.unwrap();
        // From the workflow, and then from the journal.
        for _ in 0..2 {
            let out: Vec<u8> = d.call("w", 1, &large(1)).await.unwrap();
            assert!(out == [large(1), large(2)].concat());
        }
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

/// What lost against another transaction is made again, as often as that
/// happens: a batch, and what a worker says of itself.
#[test]
fn a_batch_that_loses_again_and_again_is_stored() {
    let Some(at) = Pg::new("loses") else { return };
    // A sequence does not go back with the transaction. AFTER: once for an
    // insert that becomes an update.
    at.sql(&format!(
        "CREATE SEQUENCE tries;
         CREATE FUNCTION lose() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             IF nextval('tries') % 4 <> 0 THEN
                 RAISE EXCEPTION 'lost' USING ERRCODE = '40001';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER lose BEFORE INSERT ON {WORKFLOWS}
             FOR EACH ROW EXECUTE FUNCTION lose();
         CREATE TRIGGER lose BEFORE INSERT ON {INBOX}
             FOR EACH ROW EXECUTE FUNCTION lose();
         CREATE TRIGGER lose AFTER INSERT OR UPDATE ON {WORKERS}
             FOR EACH ROW EXECUTE FUNCTION lose()"
    ));
    life(async {
        let recv = async |run: &mut PgRun, _: ()| {
            let v: Option<u64> = run.recv("v", LONG).await?;
            Ok(v.unwrap())
        };
        // Not renewed while this lasts.
        let d = builder(&at).await.lease(LONG * 9).workflow("w", recv);
        let d = d.open().await.unwrap();
        let tries = async || number(d.journal().pool(), "SELECT last_value FROM tries").await;
        assert_eq!(tries().await, 4);
        d.start("w", 1, &()).await.unwrap();
        d.send("w", 1, "v", &5u64).await.unwrap();
        assert_eq!(tries().await, 12);
        // It may be told to start again, which is one more.
        assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 5);
        d.shutdown(LONG).await.unwrap();
        let sql = format!("SELECT count(*) FROM {WORKERS} WHERE until = 0");
        assert_eq!(number(d.journal().pool(), &sql).await, 1);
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

/// A call that needs no step writes its workflow's row once, with its output,
/// alone and among others: nobody can take it over, and it is forgotten as
/// any other.
#[test]
fn a_call_without_a_step_writes_one_row_once() {
    let Some(at) = Pg::new("stepless") else {
        return;
    };
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async |_: &mut PgRun, n: u64| Ok(n + 1))
            .open()
            .await
            .unwrap();
        assert_eq!(d.call::<_, u64>("w", 0, &0u64).await.unwrap(), 1);
        let all: Vec<_> = (1..20u64)
            .map(|id| {
                let d = d.clone();
                giong::spawn(async move { d.call::<_, u64>("w", id, &id).await })
            })
            .collect();
        for (one, id) in all.into_iter().zip(1..) {
            assert_eq!(one.await.unwrap().unwrap(), id + 1);
        }
        let p = d.journal().pool().clone();
        let ended = format!(
            "SELECT count(*) FROM {WORKFLOWS} WHERE key LIKE 'w/%' AND owner IS NULL
             AND outcome IS NOT NULL AND finished >= started"
        );
        assert_eq!(number(&p, &ended).await, 20);
        report(&p).await;
        let again = format!(
            "SELECT n_tup_upd::bigint FROM pg_stat_user_tables WHERE relname = '{WORKFLOWS}'"
        );
        assert_eq!(number(&p, &again).await, 0);
        assert_eq!(d.call::<_, u64>("w", 7, &7u64).await.unwrap(), 8);
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 20);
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
    // Not in this test's time. The last workflow waits for all others, so
    // the limit is on each message, below.
    const NEVER: Duration = Duration::from_secs(3600);
    let open = async |url: &str| {
        Durable::builder(PgJournal::new(pool(url)))
            .workflow("w", async |run: &mut PgRun, _: ()| {
                let v: Option<u64> = run.recv("v", NEVER).await?;
                Ok(v.unwrap())
            })
            .poll(NEVER)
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
            let told = giong::time::timeout(LONG, d.call::<_, u64>("w", id, &()));
            assert_eq!(told.await.expect("told").unwrap(), id + 1);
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
        at.isolation(isolation);
        for _ in 0..5 {
            at.sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public");
            run(8);
        }
        at.sql(&format!("TRUNCATE {WORKFLOWS}, {STEPS}, {INBOX}"));
        run(8);
    }
    life(async {
        // A table that was emptied gets the journal's own rows back, whatever
        // the others have, and whatever came into it since.
        let p = pool(&at.url);
        for table in [WORKFLOWS, STEPS, INBOX] {
            let sql = format!(
                "TRUNCATE {table};
                 INSERT INTO {WORKFLOWS} (key, run, input)
                 VALUES ('w/{table}', gen_random_uuid(), '')"
            );
            p.batch_execute(&sql).await.unwrap();
            PgJournal::migrate(&p).await.unwrap();
            let all = format!("SELECT count(*) FROM {table}");
            let own = number(&p, &all).await - number(&p, &rows(table)).await;
            assert_eq!(own, 400, "{table}");
        }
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
                    sum += v.filter(|v| *v < 100).expect("a small one");
                }
                Ok(sum)
            })
            .workflow("waits", async |run: &mut PgRun, _: ()| {
                let sum: Option<u32> = run.join("echo", 3, LONG).await?;
                Ok(sum.unwrap())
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
            d.start("waits", 1, &()).await.unwrap();
            // Known in the journal already, and not run here.
            let [stuck, calls @ ..] = [4, 1, 2].map(|id| {
                let d = d.clone();
                giong::spawn(async move { d.call::<_, u32>("echo", id, &20u32).await })
            });
            // One after the other: the first may be found when the other
            // process begins to listen, the next ones are not.
            let left = rows(INBOX);
            for v in 0..19u32 {
                // To both at once: one notification says so of the two.
                let sends = [1, 2].map(|id| {
                    let d = d.clone();
                    giong::spawn(async move { d.send("echo", id, "v", &v).await })
                });
                for send in sends {
                    send.await.unwrap().unwrap();
                }
                until(async || number(d.journal().pool(), &left).await == 0).await;
            }
            // The ends are told one by one.
            for (id, call) in (1..).zip(calls) {
                d.send("echo", id, "v", &19u32).await.unwrap();
                assert_eq!(call.await.unwrap().unwrap(), 190);
            }
            // And that one will not come to its end.
            d.send("echo", 4, "v", &100u32).await.unwrap();
            let e = stuck.await.unwrap().unwrap_err();
            assert_eq!(e.code(), Code::DurablePanicked);
            // One that wrote its start and its end at once, too.
            assert_eq!(d.call::<_, u32>("waits", 1, &()).await.unwrap(), 0);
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
        for id in [1, 2, 4] {
            d.start("echo", id, &20u32).await.unwrap();
        }
        listening(&at.url, 1).await;
        let mut sender = std::process::Command::new(std::env::current_exe().unwrap());
        sender.args(["--exact", "notifications_wake_other_processes"]);
        let sender = sender.env(URL, &at.url).spawn().unwrap();
        let ended = giong::spawn_blocking(move || { sender }.wait().unwrap());
        let joins = format!("SELECT count(*) FROM {STEPS} WHERE name LIKE 'join-until%'");
        until(async || number(d.journal().pool(), &joins).await == 1).await;
        giong::time::sleep(50 * MS).await;
        assert_eq!(d.call::<_, u32>("echo", 3, &0u32).await.unwrap(), 0);
        for id in [1, 2] {
            assert_eq!(d.call::<_, u32>("echo", id, &20u32).await.unwrap(), 190);
        }
        assert!(ended.await.unwrap().success());
    });
}

/// A pool whose statements do not wait for ever for a lock.
fn impatient(url: &str) -> Pool {
    let config = Config::from_url(url).unwrap();
    Pool::new(config.param("lock_timeout", "400ms"), 8)
}

/// A worker whose lease ends while it takes over from another does not take
/// itself for one that is gone.
#[test]
fn a_worker_does_not_take_over_from_itself() {
    let Some(at) = Pg::new("itself") else { return };
    life(async {
        let runs = Rc::new(Cell::new(0));
        let r = runs.clone();
        let d = builder(&at)
            .await
            .lease(600 * MS)
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                r.set(r.get() + 1);
                let v: Option<u64> = run.recv("v", LONG).await?;
                Ok(v.unwrap())
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        until(async || runs.get() == 1).await;
        let p = pool(&at.url);
        let mut c = p.get().await.unwrap();
        let tx = c.transaction().await.unwrap();
        // It finds its own lease to last, and waits for this lock until it is
        // over: nothing renews it meanwhile.
        let lock = format!("SELECT 1 FROM {WORKERS} FOR UPDATE");
        tx.batch_execute(&lock).await.unwrap();
        let dead = format!("INSERT INTO {WORKERS} (until) VALUES (1)");
        p.batch_execute(&dead).await.unwrap();
        giong::time::sleep(1000 * MS).await;
        tx.commit().await.unwrap();
        let gone = format!("SELECT count(*) FROM {WORKERS} WHERE until < 2");
        until(async || number(&p, &gone).await == 0).await;
        // For a renewal, which would tell it that its lease is lost.
        let now = "(extract(epoch FROM statement_timestamp()) * 1000)::bigint";
        let live = format!("SELECT count(*) FROM {WORKERS} WHERE until > {now}");
        until(async || number(&p, &live).await == 1).await;
        d.send("w", 1, "v", &7u64).await.unwrap();
        assert_eq!(d.call::<_, u64>("w", 1, &()).await.unwrap(), 7);
        assert_eq!(runs.get(), 1);
    });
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
        // Until its statement gave up.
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

/// Where the records of a thousand workflows are too many to delete in the
/// time a statement has, fewer are deleted at a time.
#[test]
fn what_is_too_much_to_forget_at_once_is_forgotten_in_parts() {
    let Some(at) = Pg::new("too_much") else {
        return;
    };
    // The time is over with the fourth.
    at.sql(&format!(
        "CREATE FUNCTION late() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             IF (SELECT count(*) FROM gone) > 3 THEN
                 RAISE EXCEPTION 'too late' USING ERRCODE = '57014';
             END IF;
             RETURN NULL;
         END $$;
         CREATE TRIGGER late AFTER DELETE ON {WORKFLOWS} REFERENCING OLD TABLE AS gone
             FOR EACH STATEMENT EXECUTE FUNCTION late()"
    ));
    life(async {
        let d = builder(&at)
            .await
            .workflow("w", async |_: &mut PgRun, _: ()| Ok(()))
            .open()
            .await
            .unwrap();
        for id in 0..10u64 {
            d.call::<_, ()>("w", id, &()).await.unwrap();
        }
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 10);
        let left = rows(WORKFLOWS);
        assert_eq!(number(d.journal().pool(), &left).await, 0);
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

/// A step may say what its transaction is, which has to come before all
/// queries of it: also as the first of a workflow that is called, for which
/// the engine asks first whether it ran before.
#[test]
fn a_first_step_sets_its_isolation_level() {
    let Some(at) = Pg::new("isolation") else {
        return;
    };
    life(async {
        let d = builder(&at).await;
        let d = d.workflow("w", async |run: &mut PgRun, _: ()| {
            let is = run.tx_step_with("s", Retry::never(), async |tx| {
                tx.batch_execute("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
                    .await?;
                let row = tx.query_one("SHOW transaction_isolation", &[]).await?;
                Ok(row.get::<String>(0)?)
            });
            Ok(is.await?)
        });
        let d = d.open().await.unwrap();
        let is = d.call::<_, String>("w", "called", &()).await;
        assert_eq!(is.unwrap(), "serializable");
        d.start("w", "started", &()).await.unwrap();
        let is = d.call::<_, String>("w", "started", &()).await;
        assert_eq!(is.unwrap(), "serializable");
    });
}

/// A finished workflow is answered from the journal at once: also if its
/// first step takes long, or writes what cannot be written twice.
#[test]
fn a_call_made_again_does_not_try_the_step_again_and_again() {
    let Some(at) = Pg::new("again") else { return };
    at.sql("CREATE TABLE orders (id BIGINT PRIMARY KEY)");
    life(async {
        let (runs, read) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (r, reads) = (runs.clone(), read.clone());
        let d = builder(&at)
            .await
            .workflow("reads", async move |run: &mut PgRun, _: ()| {
                let step = run.tx_step("read", async |tx| {
                    tx.query("SELECT 1", &[]).await?;
                    reads.set(reads.get() + 1i64);
                    Ok(reads.get())
                });
                step.await.map_err(Failure::from)
            })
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
        // One that nothing stops gets no further than its first statement.
        for _ in 0..3 {
            assert_eq!(d.call::<_, i64>("reads", 1, &()).await.unwrap(), 1);
        }
        assert_eq!(read.get(), 1);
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

/// A step may find that it has nothing to ask the database: also as the
/// first one of its workflow, where the engine asks something in the same
/// transaction, it is recorded, and does not run again.
#[test]
fn a_transaction_without_a_statement_is_a_step() {
    let Some(at) = Pg::new("nothing") else { return };
    life(async {
        let runs = Rc::new(Cell::new(0));
        let r = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                for _ in 0..2 {
                    let nothing = run.tx_step("nothing", async |_| {
                        r.set(r.get() + 1);
                        Ok(())
                    });
                    nothing.await?;
                }
                Ok(())
            })
            .open()
            .await
            .unwrap();
        for id in 0..10 {
            d.call::<_, ()>("w", id, &()).await.unwrap();
        }
        assert_eq!(runs.get(), 20);
    });
}

/// The server through a relay in `dir` that holds back what comes after the
/// answer to a `BEGIN`, as a network may. What the engine asks in the
/// transaction of a workflow's first step is prepared along with that, on a
/// connection that has not asked it before; so the first statement of the
/// step is sent ahead of it. `None`, after saying so, if the server is not
/// the tests' own.
fn slow_after_begin(at: Pg, dir: &std::path::Path) -> Option<Pg> {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    let own = at.url.split_once("?host=");
    let Some((db, (host, rest))) = own.and_then(|(db, rest)| Some((db, rest.split_once('&')?)))
    else {
        eprintln!("skipping: the relay needs the server that the tests start themselves");
        return None;
    };
    let url = format!("{db}?host={}&{rest}", dir.display());
    let server = std::path::Path::new(host).join(".s.PGSQL.5432");
    let listener = UnixListener::bind(dir.join(".s.PGSQL.5432")).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut server = UnixStream::connect(&server).unwrap();
            let mut asked = client.try_clone().unwrap();
            let mut to = server.try_clone().unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut asked, &mut to);
                let _ = to.shutdown(std::net::Shutdown::Write);
            });
            std::thread::spawn(move || {
                let mut buf = [0; 16 << 10];
                while let Ok(n @ 1..) = server.read(&mut buf) {
                    let begun = buf[..n].windows(6).position(|w| w == b"BEGIN\0");
                    let (now, later) = buf[..n].split_at(begun.map_or(n, |at| at + 6));
                    let _ = client.write_all(now);
                    if !later.is_empty() {
                        std::thread::sleep(50 * MS);
                        let _ = client.write_all(later);
                    }
                }
                // As the server does, also when nothing more is asked of it.
                let _ = client.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    Some(Pg { url })
}

/// The first statement of a step may come before what the engine asks in the
/// same transaction, on a connection that has not asked it before. That it
/// failed is the step's failure all the same, and uses up an attempt, also
/// when the session ended with it and the engine has no answer.
#[test]
fn a_step_that_fails_on_a_new_connection_used_an_attempt() {
    let Some(at) = Pg::new("newconn") else { return };
    let dir = tempfile::tempdir().unwrap();
    let Some(at) = slow_after_begin(at, dir.path()) else {
        return;
    };
    life(async {
        for sql in ["SELECT 1 / 0", END_SESSION] {
            let runs = Rc::new(Cell::new(0));
            let r = runs.clone();
            // With new connections. The one of the round before is at work
            // still, and must not take this one's workflow over.
            let d = builder(&at)
                .await
                .lease(LONG)
                .workflow("w", async move |run: &mut PgRun, _: ()| {
                    let step = run.tx_step_with("s", Retry::never(), async |tx| {
                        r.set(r.get() + 1);
                        Ok(tx.batch_execute(sql).await?)
                    });
                    step.await.map_err(Failure::from)
                })
                .open()
                .await
                .unwrap();
            let call = d.call::<_, ()>("w", sql, &());
            let called = giong::time::timeout(Duration::from_secs(20), call).await;
            let e = called.expect("it runs for ever").unwrap_err();
            assert!(e.message().contains("division by zero"), "{e}");
            assert_eq!(runs.get(), 1, "{sql}");
        }
    });
}

/// A step that does not wait for the end of a statement cannot commit: that
/// is its own failure, not a database that is away, for which it would be
/// tried without an end.
#[test]
fn a_step_that_gives_up_a_statement_failed() {
    let Some(at) = Pg::new("givenup") else { return };
    life(async {
        let runs = Rc::new(Cell::new(0));
        let r = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                let retry = Retry::new().attempts(2).first_wait(MS);
                let step = run.tx_step_with("slow", retry, async |tx| {
                    r.set(r.get() + 1);
                    let slow = tx.batch_execute("SELECT pg_sleep(5)");
                    let _ = giong::time::timeout(20 * MS, slow).await;
                    Ok(())
                });
                step.await.map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        let e = d.call::<_, ()>("w", 1, &()).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableWorkflowFailed, "{e}");
        assert!(e.message().contains("was given up"), "{e}");
        assert_eq!(runs.get(), 2);
    });
}

/// So it is when the step gives up its first statement at once, on a
/// connection that still prepares what the engine asks in the same
/// transaction.
#[test]
fn a_step_that_gives_up_at_once_on_a_new_connection_used_an_attempt() {
    let Some(at) = Pg::new("atonce") else { return };
    life(async {
        let runs = Rc::new(Cell::new(0));
        let r = runs.clone();
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, _: ()| {
                let step = run.tx_step_with("s", Retry::never(), async |tx| {
                    r.set(r.get() + 1);
                    let mut given_up = pin!(tx.batch_execute("SELECT 1"));
                    poll_fn(|cx| {
                        assert!(given_up.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    Ok(())
                });
                step.await.map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        let e = d.call::<_, ()>("w", 1, &()).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableWorkflowFailed, "{e}");
        assert!(e.message().contains("was given up"), "{e}");
        assert_eq!(runs.get(), 1);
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
    at.isolation("serializable");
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
                let v: Option<u64> = run.recv("v", LONG * 9).await?;
                Ok(n + v.unwrap())
            })
            .workflow("sends", async |run: &mut PgRun, n: u64| {
                run.send("w", n, "v", &n).await?;
                Ok(())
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
                 SELECT run, 'v', input FROM {WORKFLOWS} WHERE key LIKE 'w/1%'; COMMIT"
        );
        at_once(&at, &send).await;
        // And as its own workflows send them.
        let sent: Vec<u64> = (0..N)
            .filter(|id| !id.to_string().starts_with('1'))
            .collect();
        for id in &sent {
            d.start("sends", id, id).await.unwrap();
        }
        for id in 0..N {
            assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), 2 * id);
        }
        for id in &sent {
            d.call::<_, ()>("sends", id, id).await.unwrap();
        }
        let all = N + sent.len() as u64;
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), all);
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

/// Nor does a worker read them that takes one over, or that looks for those
/// that finished long ago.
#[test]
fn a_look_for_few_workflows_reads_no_other() {
    let Some(at) = Pg::new("few") else { return };
    life(async {
        let open = async || {
            let wait = async |run: &mut PgRun, _: ()| {
                let _: Option<u64> = run.recv("never", LONG * 9).await?;
                Ok(())
            };
            let d = builder(&at).await.lease(LONG * 3).workflow("w", wait);
            d.open().await.unwrap()
        };
        let d = open().await;
        let p = d.journal().pool().clone();
        // Those of a worker that lives, and as many that finished just now.
        let others = format!(
            r"WITH o AS (INSERT INTO {WORKERS} (until) VALUES (9999999999999) RETURNING id)
              INSERT INTO {WORKFLOWS} (key, run, owner, finished, input)
              SELECT 'w/' || n, gen_random_uuid(), CASE WHEN n % 2 = 0 THEN id END,
                     CASE WHEN n % 2 = 1 THEN 9999999999999 END, '\x00'
              FROM o, generate_series(1, 10000) n"
        );
        at_once(&at, &others).await;
        let first = open().await;
        first.start("w", "one", &()).await.unwrap();
        // What it read when it was opened does not count.
        report(first.journal().pool()).await;
        let before = rows_read(&p, WORKFLOWS).await;
        first.shutdown(LONG).await.unwrap();
        until(async || d.running() == 1).await;
        assert_eq!(d.forget(Duration::from_secs(3600)).await.unwrap(), 0);
        let read = rows_read(&p, WORKFLOWS).await - before;
        assert!(read < 1000, "{read} rows read");
    });
}

/// What dead workers left of workflows that this worker does not run costs
/// it next to nothing, however much it is and however often it looks: not
/// while it takes over what it does run, 64 at a time, and not after that.
///
/// It has a server of its own, as `a_backlog_is_read_once` has: each look
/// would read what was taken over again for as long as another test's
/// transaction keeps its old rows.
#[test]
fn what_others_left_is_not_read_again_and_again() {
    if !alone("what_others_left_is_not_read_again_and_again") {
        return;
    }
    let Some(at) = Pg::new("left") else { return };
    // An ANALYZE by the server would keep them too.
    at.sql(&format!(
        "ALTER TABLE {WORKFLOWS} SET (autovacuum_enabled = false)"
    ));
    // One with very many, and many with some, before and after the one that
    // had what is taken over.
    const TAKEN: i64 = 640;
    at.sql(&format!(
        r"INSERT INTO {WORKERS} (id, until) SELECT n, 1 FROM generate_series(1, 21) n;
          INSERT INTO {WORKFLOWS} (key, run, owner, input)
          SELECT CASE WHEN n % 2 = 0 THEN 'a/' ELSE 'x/' END || n, gen_random_uuid(),
                 CASE WHEN n > 10000 THEN 1 + n % 21 ELSE 1 END, '\x00'
          FROM generate_series(1, 12000) n;
          INSERT INTO {WORKFLOWS} (key, run, owner, input)
          SELECT 'w/' || n, gen_random_uuid(), 11, '\x00' FROM generate_series(1, {TAKEN}) n;
          SELECT setval(pg_get_serial_sequence('{WORKERS}', 'id'), 100)"
    ));
    life(async {
        let p = pool(&at.url);
        let before = rows_read(&p, WORKFLOWS).await;
        let lease = 100 * MS;
        let d = builder(&at).await.lease(lease).poll(10 * MS);
        let ran = Rc::new(Cell::new(0));
        let runs = ran.clone();
        let d = d.workflow("w", async move |_: &mut PgRun, _: ()| {
            runs.set(runs.get() + 1);
            Ok(())
        });
        let d = d.open().await.unwrap();
        until(async || ran.get() == TAKEN && d.running() == 0).await;
        report(d.journal().pool()).await;
        let taken = rows_read(&p, WORKFLOWS).await;
        let each = (taken - before) / TAKEN;
        assert!(each < 40, "{each} rows read for each that was taken over");
        // And then two for each worker that is gone, and no transaction.
        let ends = async || {
            let sql = "SELECT xact_commit + xact_rollback FROM pg_stat_database
                       WHERE datname = current_database()";
            number(&p, sql).await
        };
        let (ended, looks) = (ends().await, Instant::now());
        giong::time::sleep(10 * lease).await;
        report(d.journal().pool()).await;
        let looks = (looks.elapsed().as_millis() / 10) as i64 + 1;
        let each = (rows_read(&p, WORKFLOWS).await - taken) / looks;
        assert!(each < 100, "{each} rows read for each look");
        let each = (ends().await - ended) as f64 / looks as f64;
        assert!(each < 8.0, "{each} transactions for each look");
    });
}

/// Nor does it read the records of others to forget one, where some with very
/// many make the planner take them all to have as many.
#[test]
fn a_workflow_is_forgotten_without_reading_the_others_records() {
    let Some(at) = Pg::new("forget_one") else {
        return;
    };
    life(async {
        let one = async |run: &mut PgRun, _: ()| Ok(run.step("a", async |_| Ok(())).await?);
        let d = builder(&at).await.workflow("w", one).open().await.unwrap();
        let p = d.journal().pool().clone();
        // Recorded at the same time: those of one are all over the table.
        let large = format!(
            r"WITH w AS (INSERT INTO {WORKFLOWS} (key, run, finished, input)
                         SELECT 'large/' || n, gen_random_uuid(), 9999999999999, ''
                         FROM generate_series(1, 2) n RETURNING run)
              INSERT INTO {STEPS} (run, seq, name, data)
              SELECT run, n, 0, '' FROM w, generate_series(1, 10000) n ORDER BY n"
        );
        at_once(&at, &large).await;
        // PostgreSQL looks at some rows only: among millions it sees no others.
        let two = format!(
            "ALTER TABLE {STEPS} ALTER run SET (n_distinct = 2);
             ANALYZE {WORKFLOWS}, {STEPS}"
        );
        at_once(&at, &two).await;
        d.call::<_, ()>("w", 1, &()).await.unwrap();
        let before = rows_read(&p, STEPS).await;
        assert_eq!(d.forget(Duration::ZERO).await.unwrap(), 1);
        let read = rows_read(&p, STEPS).await - before;
        assert!(read < 1000, "{read} rows read");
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
            .poll(LONG)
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
            assert!(each < 150, "{each} rows read for each message");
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
                    // Here, where what it reads is reported before the load.
                    p.batch_execute(&format!("DELETE FROM {some}"))
                        .await
                        .unwrap();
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
                let start = Instant::now();
                run(workflows, together).await;
                // A look for news is for all that wait, however long they do.
                let looks = (start.elapsed().as_millis() / 200) as i64;
                let each = read()
                    .await
                    .iter()
                    .zip(before)
                    .map(|(now, before)| (now - before) / workflows as i64)
                    .collect::<Vec<_>>();
                // Read whole for each message, the inbox costs 20,000.
                assert!(
                    each.iter().all(|n| *n < 50 + 2 * looks),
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

/// Nor is what the standby answers: it refuses some of what a step does with
/// codes that a mistake of the step's has too, and it may not know yet of a
/// workflow, or of a step that was recorded.
#[test]
fn a_standby_is_not_asked() {
    let Some(mut at) = common::pg::Pair::new() else {
        return;
    };
    let db = pool(&at.url("postgres"));
    life(async {
        PgJournal::migrate(&db).await.unwrap();
        let gates: Rc<[Cell<bool>; 2]> = Rc::default();
        let open = async |gate: &Cell<bool>| until(async || gate.get()).await;
        // Which workflow ran what.
        let log = Rc::new(RefCell::new(BTreeMap::new()));
        let (g, seen) = (gates.clone(), log.clone());
        let d = Durable::builder(PgJournal::new(db.clone()))
            // It cannot be renewed on the standby.
            .lease(LONG * 6)
            .workflow("w", async move |run: &mut PgRun, id: i64| {
                let ran = |what| {
                    let mut log = log.borrow_mut();
                    let times = log.entry((id, what)).or_insert(0);
                    *times += 1;
                    *times
                };
                open(&g[0]).await;
                run.step("plain", async |_| Ok(ran("plain"))).await?;
                open(&g[1]).await;
                run.tx_step_with("s", Retry::never(), async |tx| {
                    ran("tx");
                    let sql = "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE";
                    Ok(tx.batch_execute(sql).await?)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        // The standby knows the first, but not its first step, and not the
        // second.
        d.start("w", 1, &1i64).await.unwrap();
        at.copy().await;
        until(async || d.start("w", 2, &2i64).await.is_ok()).await;
        gates[0].set(true);
        let both = async |rows: String| {
            let sql = format!("SELECT 1 FROM {rows} HAVING count(*) = 2");
            until(async || matches!(db.query_opt(&sql, &[]).await, Ok(Some(_)))).await;
        };
        both(format!("{STEPS} WHERE name = 'plain'")).await;
        at.lead_to("standby").await;
        let connected = db.stats().opened;
        gates[1].set(true);
        // It closes the connection for each write that it refuses.
        until(async || db.stats().opened > connected + 6).await;
        at.lead_to("data").await;
        // By themselves: a call would have the worker look for them.
        both(format!("{WORKFLOWS} WHERE key LIKE 'w/%' AND finished > 0")).await;
        for id in [1i64, 2] {
            d.call::<_, ()>("w", id, &id).await.unwrap();
            for what in ["plain", "tx"] {
                let ran = seen.borrow()[&(id, what)];
                assert_eq!(ran, 1, "{what} of {id}");
            }
        }
    });
}

/// Nor is a server that has no connection left or stops, or that a proxy
/// cannot reach, wherever the step's own errors keep that, and also when it
/// says so to the commit; what else the server refuses is.
#[test]
fn a_server_that_cannot_answer_is_a_database_that_is_away() {
    #[derive(Debug)]
    struct Own(giong_postgres::Error);
    impl std::fmt::Display for Own {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("no order")
        }
    }
    impl std::error::Error for Own {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }
    let Some(at) = Pg::new("away") else { return };
    // Refuses what is in `late` with the error it names, when it is committed.
    at.sql(
        "CREATE TABLE late (code TEXT);
         CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'no' USING ERRCODE = NEW.code; END $$;
         CREATE CONSTRAINT TRIGGER refuse AFTER INSERT ON late
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse()",
    );
    life(async {
        let tries = RefCell::new(HashMap::new());
        let d = builder(&at)
            .await
            .workflow("w", async move |run: &mut PgRun, how: (bool, String)| {
                let (late, code) = &how;
                run.tx_step_with("s", Retry::never(), async |tx| {
                    let tries: u64 = {
                        let mut all = tries.borrow_mut();
                        *all.entry(how.clone()).and_modify(|n| *n += 1).or_insert(1)
                    };
                    if tries == 1 && *late {
                        tx.execute("INSERT INTO late VALUES ($1)", &[code]).await?;
                    } else if tries == 1 {
                        let raise = format!("RAISE EXCEPTION 'no' USING ERRCODE = '{code}'");
                        let raise = format!("DO $$ BEGIN {raise}; END $$");
                        tx.batch_execute(&raise).await.map_err(Own)?;
                    }
                    Ok(tries)
                })
                .await
                .map_err(Failure::from)
            })
            .open()
            .await
            .unwrap();
        for late in [false, true] {
            for away in ["53300", "57P01", "08006"] {
                let id = format!("{away} {late}");
                let tries: u64 = d.call("w", &id, &(late, away.to_owned())).await.unwrap();
                assert_eq!(tries, 2, "{id}");
            }
            for wrong in ["23514", "57014"] {
                let id = format!("{wrong} {late}");
                let e = d.call::<_, u64>("w", &id, &(late, wrong.to_owned())).await;
                let e = e.unwrap_err();
                assert_eq!(e.code(), Code::DurableWorkflowFailed, "{id}: {e}");
            }
        }
    });
}

/// Who waits does not ask a standby either: one that is behind still has the
/// messages that were received, and does not know the workflow of another
/// worker that a call waits for.
#[test]
fn a_standby_is_not_asked_by_who_waits() {
    let Some(mut at) = common::pg::Pair::new() else {
        return;
    };
    let url = at.url("postgres");
    let dbs = [(); 2].map(|()| pool(&url));
    life(async {
        PgJournal::migrate(&dbs[0]).await.unwrap();
        let gates: Rc<[Cell<bool>; 2]> = Rc::default();
        let open = async |db: &Pool| {
            let [receives, ends] = [0, 1].map(|n| {
                let gates = gates.clone();
                async move || until(async || gates[n].get()).await
            });
            Durable::builder(PgJournal::new(db.clone()))
                // It cannot be renewed on the standby.
                .lease(LONG * 6)
                .poll(20 * MS)
                .workflow("receives", async move |run: &mut PgRun, _: ()| {
                    receives().await;
                    let first: Option<String> = run.recv("t", LONG * 3).await?;
                    let second: Option<String> = run.recv("t", LONG * 3).await?;
                    Ok((first, second))
                })
                .workflow("ends", async move |run: &mut PgRun, _: ()| {
                    // Here the other worker learns whose it is.
                    run.step("begins", async |_| Ok(())).await?;
                    ends().await;
                    Ok(7i64)
                })
                .open()
                .await
                .unwrap()
        };
        let (one, two) = (open(&dbs[0]).await, open(&dbs[1]).await);
        one.start("receives", 1, &()).await.unwrap();
        let send = async |text: &str| one.send("receives", 1, "t", &text.to_owned()).await;
        send("first").await.unwrap();
        at.copy().await;
        until(async || one.start("ends", 1, &()).await.is_ok()).await;
        let called = giong::spawn(async move {
            loop {
                match two.call::<_, i64>("ends", 1, &()).await {
                    Err(e) if e.code() == Code::DurableJournal => giong::time::sleep(MS).await,
                    end => return end,
                }
            }
        });
        gates[0].set(true);
        let waits =
            format!("SELECT 1 FROM {STEPS} WHERE name = 'recv-until t' HAVING count(*) = 2");
        until(async || matches!(dbs[0].query_opt(&waits, &[]).await, Ok(Some(_)))).await;
        at.lead_to("standby").await;
        // A connection for each question, unless they are answered.
        let opened = dbs.each_ref().map(|db| db.stats().opened);
        let asked = async || {
            let asked = |(db, before): (&Pool, _)| db.stats().opened > before + 6;
            dbs.iter().zip(opened).all(asked)
        };
        let _ = giong::time::timeout(LONG / 2, until(asked)).await;
        at.lead_to("data").await;
        until(async || send("second").await.is_ok()).await;
        let got = one.call::<_, (Option<String>, Option<String>)>("receives", 1, &());
        let got = got.await.unwrap();
        assert_eq!(got, (Some("first".into()), Some("second".into())));
        gates[1].set(true);
        assert_eq!(called.await.unwrap().unwrap(), 7);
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
        // What is missing there is made there.
        at_once(&at, &format!("DROP INDEX public.{INBOX}_waiting")).await;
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
        let index = format!("SELECT count(*) FROM pg_class WHERE relname = '{INBOX}_waiting'");
        assert_eq!(number(p, &index).await, 1);
    });
}

/// What is wrong with the database is said when the journal is made or
/// opened, not by every workflow.
#[test]
fn a_database_that_cannot_be_used_is_refused() {
    let Some(at) = Pg::new("refused") else { return };
    at.sql(&format!("DROP TABLE {WORKFLOWS}"));
    let made = |encoding: &str| {
        let name = format!("d_{}_{}", std::process::id(), encoding.to_lowercase());
        at.sql(&format!("DROP DATABASE IF EXISTS {name}"));
        at.sql(&format!(
            "CREATE DATABASE {name} ENCODING '{encoding}' LOCALE 'C' TEMPLATE template0"
        ));
        common::pg::url(&name).unwrap()
    };
    let (latin1, ascii) = (made("LATIN1"), made("SQL_ASCII"));
    life(async {
        let e = builder(&at).await.open().await.unwrap_err();
        assert!(e.to_string().contains("PgJournal::migrate"), "{e}");
        let e = PgJournal::migrate(&pool(&latin1)).await.unwrap_err();
        assert!(e.message().contains("LATIN1"), "{e}");
        // This one keeps bytes as they come.
        PgJournal::migrate(&pool(&ascii)).await.unwrap();
    });
}
