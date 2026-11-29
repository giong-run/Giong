//! Needs a PostgreSQL server: `GIONG_DURABLE_PG` names it as a URL
//! (bench/durable/pg.sh starts one at postgres://postgres@127.0.0.1:5433/postgres).
//! Skipped with a message when it is not set.
#![cfg(feature = "postgres")]

use std::cell::Cell;

use giong_durable::postgres::{PgJournal, TABLE};
use giong_durable::{Code, Durable, Journal};
use giong_postgres::{Config, Pool};

fn pool() -> Option<Pool> {
    let Ok(url) = std::env::var("GIONG_DURABLE_PG") else {
        eprintln!("skipping: GIONG_DURABLE_PG is not set");
        return None;
    };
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
    let url = std::env::var("GIONG_DURABLE_PG").unwrap();
    let base = url.rsplit_once('/').unwrap().0;
    let p = Pool::new(Config::from_url(&format!("{base}/{name}")).unwrap(), 8);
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
        assert_eq!(err.code(), Code::Step);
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
