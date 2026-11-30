//! Needs a PostgreSQL server; see `common/pg.rs` for how one is found or
//! started.
#![cfg(all(unix, feature = "postgres"))]

mod common;

use std::cell::Cell;

use giong_durable::postgres::{PgJournal, TABLE};
use giong_durable::{Code, Durable, Journal};
use giong_postgres::{Config, Pool};

fn pool() -> Option<Pool> {
    let url = common::pg::url("postgres")?;
    Some(Pool::new(Config::from_url(&url).unwrap(), 8))
}

/// A fresh database per test, so tests run side by side.
async fn fresh(pool: &Pool, name: &str) -> Pool {
    let _ = pool
        .batch_execute(&format!("DROP DATABASE IF EXISTS {name}"))
        .await;
    pool.batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let url = common::pg::url(name).unwrap();
    let p = Pool::new(Config::from_url(&url).unwrap(), 8);
    PgJournal::migrate(&p).await.unwrap();
    p.batch_execute("CREATE TABLE stock (sku INT PRIMARY KEY, n INT NOT NULL); INSERT INTO stock VALUES (1, 10)")
        .await
        .unwrap();
    p
}

#[test]
fn a_tx_step_and_its_record_commit_together() {
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_tx").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut run = d.start(1, &1i32).await.unwrap();
        let left = run
            .tx_step("reserve", |tx| {
                Box::pin(async move {
                    let row = tx
                        .query_one("UPDATE stock SET n = n - 1 WHERE sku = 1 RETURNING n", &[])
                        .await?;
                    row.get::<i32>(0).map(|n| n as u64)
                })
            })
            .await
            .unwrap();
        assert_eq!(left, 9);
        // A failing step rolls back its own write and records nothing.
        let err = run
            .tx_step("fail", |tx| {
                Box::pin(async move {
                    tx.execute("UPDATE stock SET n = n - 1 WHERE sku = 1", &[])
                        .await?;
                    tx.execute("SELECT 1/0", &[]).await?;
                    Ok(0u64)
                })
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::DurableStep);
        drop(run); // crash

        let n = p
            .query_one("SELECT n FROM stock WHERE sku = 1", &[])
            .await
            .unwrap();
        assert_eq!(
            n.get::<i32>(0).unwrap(),
            9,
            "the failed step's write was rolled back"
        );

        // Recovery: "reserve" replays without touching stock again.
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let again: u64 = run
            .tx_step("reserve", |_tx| {
                Box::pin(async move { panic!("must replay") })
            })
            .await
            .unwrap();
        assert_eq!(again, 9);
        let ran = Cell::new(false);
        run.step("notify", || async { ran.set(true) })
            .await
            .unwrap();
        assert!(ran.get());
        run.finish(()).await.unwrap();
        assert!(d.recover().await.unwrap().is_empty());
        let n = p
            .query_one("SELECT n FROM stock WHERE sku = 1", &[])
            .await
            .unwrap();
        assert_eq!(n.get::<i32>(0).unwrap(), 9, "reserve ran once in all");
    });
}

#[test]
fn plain_steps_are_group_committed() {
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_group").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut hs = Vec::new();
        for id in 0..64u64 {
            let d = d.clone();
            hs.push(giong::spawn(async move {
                let mut run = d.start(id, &id).await.unwrap();
                let mut v = id;
                for s in ["a", "b", "c", "d", "e"] {
                    v = run.step(s, || async move { v + 1 }).await.unwrap();
                }
                run.finish(v).await.unwrap()
            }));
        }
        for h in hs {
            h.await.unwrap();
        }
        let s = d.journal().stats();
        assert_eq!(s.entries, 64 * 7);
        assert!(s.max_batch >= 32, "{s:?}");
        let n = p
            .query_one(&format!("SELECT count(*) FROM {TABLE}"), &[])
            .await
            .unwrap();
        assert_eq!(n.get::<i64>(0).unwrap(), 64 * 7);
        assert!(d.journal().unfinished().await.unwrap().is_empty());
    });
}

#[test]
fn a_deferred_start_and_tx_finish_need_no_writes_of_their_own() {
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_deferred").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut run = d.start_deferred(5, &5u64);
        // Nothing is written before the first step.
        let n = p
            .query_one(&format!("SELECT count(*) FROM {TABLE}"), &[])
            .await
            .unwrap();
        assert_eq!(n.get::<i64>(0).unwrap(), 0);
        let a: u64 = run
            .tx_step("a", |tx| {
                Box::pin(async move {
                    tx.execute("UPDATE stock SET n = n - 1 WHERE sku = 1", &[])
                        .await?;
                    Ok(1u64)
                })
            })
            .await
            .unwrap();
        assert_eq!(a, 1);
        let out: u64 = run
            .tx_finish("b", |tx| {
                Box::pin(async move {
                    tx.execute("UPDATE stock SET n = n - 1 WHERE sku = 1", &[])
                        .await?;
                    Ok(2u64)
                })
            })
            .await
            .unwrap();
        assert_eq!(out, 2);
        let s = d.journal().stats();
        assert_eq!(
            s.commits, 0,
            "start, steps and finish all rode in step transactions"
        );
        let rows = p
            .query(
                &format!("SELECT seq, kind FROM {TABLE} WHERE workflow = 5 ORDER BY seq"),
                &[],
            )
            .await
            .unwrap();
        let got: Vec<(i32, i16)> = rows
            .iter()
            .map(|r| (r.get(0).unwrap(), r.get(1).unwrap()))
            .collect();
        assert_eq!(got, vec![(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert!(d.recover().await.unwrap().is_empty());
        let n = p
            .query_one("SELECT n FROM stock WHERE sku = 1", &[])
            .await
            .unwrap();
        assert_eq!(n.get::<i32>(0).unwrap(), 8);

        // A deferred start that never reached a step leaves nothing behind.
        let run = d.start_deferred(6, &6u64);
        drop(run);
        assert!(d.recover().await.unwrap().is_empty());

        // A failing first step leaves no start behind either.
        let mut run = d.start_deferred(7, &7u64);
        let err = run
            .tx_step("x", |tx| {
                Box::pin(async move {
                    tx.execute("SELECT 1/0", &[]).await?;
                    Ok(0u64)
                })
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::DurableStep);
        assert!(d.recover().await.unwrap().is_empty());
    });
}

#[test]
fn tx_finish_after_a_crash_records_the_finish_on_replay() {
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_finish_replay").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut run = d.start(9, &9u64).await.unwrap();
        // The last step committed, then the process stopped before finishing.
        run.tx_step("last", |_tx| Box::pin(async move { Ok(3u64) }))
            .await
            .unwrap();
        drop(run);
        let mut runs = d.recover().await.unwrap();
        let run = runs.pop().unwrap();
        let out: u64 = run
            .tx_finish("last", |_tx| Box::pin(async move { panic!("must replay") }))
            .await
            .unwrap();
        assert_eq!(out, 3);
        assert!(d.recover().await.unwrap().is_empty());
    });
}

#[test]
fn duplicates_and_concurrent_executions_are_refused() {
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_dup").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut a = d.start(1, &1u64).await.unwrap();
        assert_eq!(
            d.start(1, &1u64).await.err().unwrap().code(),
            Code::DurableAlreadyStarted
        );
        // A deferred duplicate start fails in its first step's transaction,
        // and the step's write is rolled back with it.
        let mut dup = d.start_deferred(1, &1u64);
        let e = dup
            .tx_step("a", |tx| {
                Box::pin(async move {
                    tx.execute("UPDATE stock SET n = n - 1 WHERE sku = 1", &[])
                        .await?;
                    Ok(0u64)
                })
            })
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::DurableAlreadyStarted);
        let n = p
            .query_one("SELECT n FROM stock WHERE sku = 1", &[])
            .await
            .unwrap();
        assert_eq!(n.get::<i32>(0).unwrap(), 10);

        // Two executions of workflow 1: plain and transactional steps.
        let mut b = d.recover().await.unwrap().pop().unwrap();
        a.step("x", || async { 1u64 }).await.unwrap();
        assert_eq!(
            b.step("x", || async { 2u64 }).await.unwrap_err().code(),
            Code::DurableConflict
        );
        let mut c = d.recover().await.unwrap().pop().unwrap();
        let _: u64 = c.step("x", || async { panic!("replays") }).await.unwrap();
        a.tx_step("y", |_tx| Box::pin(async move { Ok(5u64) }))
            .await
            .unwrap();
        let e = c
            .tx_step("y", |tx| {
                Box::pin(async move {
                    tx.execute("UPDATE stock SET n = n - 1 WHERE sku = 1", &[])
                        .await?;
                    Ok(6u64)
                })
            })
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::DurableConflict);
        let n = p
            .query_one("SELECT n FROM stock WHERE sku = 1", &[])
            .await
            .unwrap();
        assert_eq!(
            n.get::<i32>(0).unwrap(),
            10,
            "the losing step's write rolled back"
        );
    });
}

#[test]
fn compaction_and_forgetting_in_postgres() {
    use std::time::Duration;
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_retention").await;
        // An existing table without the `at` column gains it.
        PgJournal::migrate(&p).await.unwrap();
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut run = d.start(1, &1u64).await.unwrap();
        for s in ["a", "b", "c"] {
            run.step(s, || async { 1u64 }).await.unwrap();
        }
        run.finish(9u64).await.unwrap();
        let mut open = d.start(2, &2u64).await.unwrap();
        open.step("a", || async { 1u64 }).await.unwrap();
        assert_eq!(
            d.journal().compact(Duration::from_secs(60)).await.unwrap(),
            0
        );
        giong::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(
            d.journal().compact(Duration::from_millis(1)).await.unwrap(),
            3
        );
        assert_eq!(d.output::<u64>(1).await.unwrap(), Some(9));
        assert_eq!(
            d.start(1, &1u64).await.err().unwrap().code(),
            Code::DurableAlreadyStarted
        );
        assert_eq!(
            d.journal().forget(Duration::from_millis(1)).await.unwrap(),
            2
        );
        assert_eq!(d.output::<u64>(1).await.unwrap(), None);
        assert_eq!(
            d.recover().await.unwrap().len(),
            1,
            "workflow 2 is untouched"
        );
    });
}

#[test]
fn messages_in_postgres_are_received_once_and_forgotten_with_their_workflow() {
    use giong_durable::postgres::MESSAGES;
    use std::time::Duration;
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_messages").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        d.send(1, "approve", &1u64, Some("hook-1")).await.unwrap();
        d.send(1, "approve", &1u64, Some("hook-1")).await.unwrap();
        d.send(1, "approve", &2u64, None).await.unwrap();
        let mut run = d.start(1, &()).await.unwrap();
        let got: Option<u64> = run.recv("approve", Duration::from_secs(60)).await.unwrap();
        assert_eq!(got, Some(1));
        drop(run);

        // Recovered: the first receive replays, the second takes message 2,
        // the third finds nothing.
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let a: Option<u64> = run.recv("approve", Duration::from_secs(60)).await.unwrap();
        let b: Option<u64> = run.recv("approve", Duration::from_secs(60)).await.unwrap();
        let c: Option<u64> = run
            .recv("approve", Duration::from_millis(20))
            .await
            .unwrap();
        assert_eq!((a, b, c), (Some(1), Some(2), None));
        let row = p
            .query_one(
                &format!("SELECT count(*), count(*) FILTER (WHERE consumed) FROM {MESSAGES}"),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            (row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()),
            (2, 2)
        );

        d.send(2, "approve", &3u64, None).await.unwrap();
        run.finish(()).await.unwrap();
        // The journal's clock counts milliseconds: let the finish be older
        // than the one asked for.
        giong::time::sleep(Duration::from_millis(20)).await;
        let deleted = d.journal().forget(Duration::from_millis(1)).await.unwrap();
        // Workflow 1's two messages, its start, six steps (a deadline and a
        // receive for each of three receives) and its finish.
        let left = p
            .query_one(&format!("SELECT count(*) FROM {MESSAGES}"), &[])
            .await
            .unwrap();
        assert_eq!(left.get::<i64>(0).unwrap(), 1, "workflow 2's message stays");
        assert_eq!(deleted, 10);
    });
}

/// A killed process's last write, still running on the server, commits
/// after the next process starts recovering: recovery waits for it and
/// replays the step, instead of running it again and finding its record
/// taken (#624).
#[test]
fn recovery_waits_for_a_write_still_in_flight() {
    use std::time::Duration;
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_fence").await;
        let d = Durable::new(PgJournal::new(p.clone()));
        let mut run = d.start(1, &()).await.unwrap();
        run.step("s", || async { 5u64 }).await.unwrap();
        drop(run);
        // The step's record, taken out and written again by a transaction
        // that has not committed yet: the dead process's last write.
        p.batch_execute(&format!(
            "CREATE TABLE saved AS SELECT * FROM {TABLE} WHERE workflow = 1 AND seq = 2;
             DELETE FROM {TABLE} WHERE workflow = 1 AND seq = 2"
        ))
        .await
        .unwrap();
        let mut c = p.get().await.unwrap();
        let tx = c.transaction().await.unwrap();
        tx.batch_execute(&format!("INSERT INTO {TABLE} SELECT * FROM saved"))
            .await
            .unwrap();

        let fresh_d = Durable::new(PgJournal::new(p.clone()));
        let recovering = giong::spawn(async move { fresh_d.recover().await });
        giong::time::sleep(Duration::from_millis(100)).await;
        assert!(!recovering.is_finished(), "recovery waits for the write");
        tx.commit().await.unwrap();
        let mut runs = giong::time::timeout(Duration::from_secs(60), recovering)
            .await
            .expect("recovery goes on after the commit")
            .unwrap()
            .unwrap();
        let mut run = runs.pop().unwrap();
        let v: u64 = run
            .step("s", || async {
                panic!("the step is replayed, not run again")
            })
            .await
            .unwrap();
        assert_eq!(v, 5);
    });
}

#[test]
fn a_child_finished_by_tx_finish_wakes_its_parent() {
    use std::time::Duration;
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_child").await;
        let d = Durable::new(PgJournal::new(p.clone())).with_poll(Duration::from_secs(3600));
        let mut parent = d.start(1, &()).await.unwrap();
        let child = parent.start_child(2, &1i32).await.unwrap().expect("new");
        let task = giong::spawn(async move {
            giong::time::sleep(Duration::from_millis(20)).await;
            child
                .tx_finish("reserve", |tx| {
                    Box::pin(async move {
                        let row = tx
                            .query_one("UPDATE stock SET n = n - 1 WHERE sku = 1 RETURNING n", &[])
                            .await?;
                        row.get::<i32>(0).map(|n| n as u64)
                    })
                })
                .await
                .unwrap()
        });
        let left: Option<u64> = giong::time::timeout(
            Duration::from_secs(60),
            parent.join(2, Duration::from_secs(3600)),
        )
        .await
        .expect("woken by the finish")
        .unwrap();
        assert_eq!(left, Some(9));
        assert_eq!(task.await.unwrap(), 9);
    });
}

/// Another process's journal, simulated: it stores and finishes through the
/// journal alone, so nothing in this process wakes the waiting workflows,
/// and only the listener's notifications can.
#[cfg(feature = "listen")]
#[test]
fn notifications_wake_workflows_waiting_on_another_process() {
    use giong_durable::{Entry, Kind, Message, Value};
    use std::time::Duration;
    let Some(admin) = pool() else { return };
    giong::block_on(async {
        let p = fresh(&admin, "durable_listen").await;
        let other = Durable::new(PgJournal::new(p.clone()).with_notifications());
        let d = Durable::new(PgJournal::new(p.clone())).with_poll(Duration::from_secs(3600));
        let listener = giong::spawn(d.journal().listener());
        let mut child = other.start(2, &()).await.unwrap();
        child.step("work", || async { 7u64 }).await.unwrap();
        let mut run = d.start(1, &()).await.unwrap();

        let sender = giong::spawn(async move {
            giong::time::sleep(Duration::from_millis(50)).await;
            other
                .journal()
                .send(Message {
                    workflow: 1,
                    topic: "go".into(),
                    key: None,
                    data: {
                        let mut v = Vec::new();
                        5u64.encode(&mut v);
                        v
                    },
                })
                .await
                .unwrap();
            giong::time::sleep(Duration::from_millis(50)).await;
            let mut out = Vec::new();
            9u64.encode(&mut out);
            other
                .journal()
                .append(Entry {
                    workflow: 2,
                    seq: 2,
                    kind: Kind::Finish,
                    name: 0,
                    data: out,
                })
                .await
                .unwrap();
        });
        let got: Option<u64> = giong::time::timeout(
            Duration::from_secs(60),
            run.recv("go", Duration::from_secs(3600)),
        )
        .await
        .expect("woken by the notification")
        .unwrap();
        assert_eq!(got, Some(5));
        let out: Option<u64> = giong::time::timeout(
            Duration::from_secs(60),
            run.join(2, Duration::from_secs(3600)),
        )
        .await
        .expect("woken by the notification")
        .unwrap();
        assert_eq!(out, Some(9));
        sender.await.unwrap();
        drop(listener);
    });
}
