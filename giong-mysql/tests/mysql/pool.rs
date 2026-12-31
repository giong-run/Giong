//! The per-worker pool.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Wake};
use std::time::Duration;

use giong::budget::{Budget, Limits};
use giong::net::UnixStream;
use giong::time::{sleep, timeout, Instant};
use giong_mysql::{ErrorKind, Pool};

use crate::run;
use crate::server::SHA2_USER;

#[test]
fn shared_statements_spread_over_connections_up_to_the_maximum() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 3);
        assert_eq!(pool.stats().connections, 0, "connections open on demand");
        let tasks: Vec<_> = (0..100i64)
            .map(|i| {
                let pool = pool.clone();
                giong::spawn(async move {
                    let row = pool.query_one("SELECT ? + 1", &[&i]).await.unwrap();
                    row.get::<i64>(0).unwrap()
                })
            })
            .collect();
        for (i, t) in tasks.into_iter().enumerate() {
            assert_eq!(t.await.unwrap(), i as i64 + 1);
        }
        let stats = pool.stats();
        assert!(
            stats.connections <= 3 && stats.connections >= 1,
            "{stats:?}"
        );
        assert_eq!(stats.opened, stats.connections as u64);
        assert_eq!(stats.in_flight, 0);
        assert_eq!(stats.taken, 0);
    });
}

#[test]
fn a_taken_connection_is_exclusive_and_comes_back_clean() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1).wait_timeout(Duration::from_millis(300));
        pool.batch_execute("DROP TABLE IF EXISTS pool_tx; CREATE TABLE pool_tx (id INT)")
            .await
            .unwrap();
        {
            let mut conn = pool.get().await.unwrap();
            assert_eq!(pool.stats().taken, 1);
            // The only connection is taken: shared statements wait, then time
            // out.
            let e = pool.query("SELECT 1", &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PoolTimeout);
            assert!(e.to_string().contains("max_size"), "{e}");
            let tx = conn.transaction().await.unwrap();
            tx.execute("INSERT INTO pool_tx VALUES (1)", &[])
                .await
                .unwrap();
            // Dropped without commit, and the connection goes back.
        }
        assert_eq!(pool.stats().taken, 0);
        let n: i64 = pool
            .query_one("SELECT COUNT(*) FROM pool_tx", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 0, "rolled back");

        // A transaction left open by hand is rolled back on return too.
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("BEGIN; INSERT INTO pool_tx VALUES (2)")
                .await
                .unwrap();
        }
        let id = pool
            .insert("INSERT INTO pool_tx VALUES (LAST_INSERT_ID(5))", &[])
            .await
            .unwrap();
        assert_eq!(id, Some(5));
        // Another session sees that row, and not the one rolled back: the
        // shared connection is not in a transaction.
        assert_eq!(s.sql("SELECT id FROM giong.pool_tx").trim(), "5");
        assert_eq!(pool.stats().timeouts, 1);
    });
}

#[test]
fn a_waiting_task_gets_the_connection_when_it_is_returned() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let conn = pool.get().await.unwrap();
        let waiter = giong::spawn({
            let pool = pool.clone();
            async move { pool.get().await.map(|c| c.in_flight()) }
        });
        giong::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pool.stats().waiting, 1);
        drop(conn);
        assert_eq!(waiter.await.unwrap().unwrap(), 0);
    });
}

/// A task that takes a connection again as soon as it gave one back has not
/// waited: a statement that has goes first, and so does another such task.
#[test]
fn who_takes_connections_again_and_again_holds_up_nobody() {
    run(|s| async move {
        // How often one turn polls those that take, as a set of futures in a
        // task polls one that woke itself again at once; or 0 for futures of
        // the task that sends.
        for (max, takers, polls) in [
            (1, 1, 1),
            (1, 3, 1),
            (2, 2, 1),
            (2, 5, 1),
            (1, 3, 2),
            (2, 2, 2),
            (1, 1, 0),
            (2, 3, 0),
        ] {
            let pool = Pool::new(s.local(), max);
            let taken: Rc<Vec<_>> = Rc::new((0..takers).map(|_| Cell::new(0)).collect());
            let total = {
                let taken = taken.clone();
                move || taken.iter().map(Cell::get).sum::<u64>()
            };
            // Of those that take, too, each has its turn.
            let all_took = || total() > 10 && taken.iter().all(|n| n.get() > 0);
            let take = |i: usize| {
                let (pool, taken) = (pool.clone(), taken.clone());
                async move {
                    loop {
                        let conn = pool.get().await.unwrap();
                        conn.batch_execute("SELECT 1").await.unwrap();
                        taken[i].set(taken[i].get() + 1);
                    }
                }
            };
            let statements = async {
                let looks = async {
                    while !all_took() {
                        sleep(Duration::from_millis(1)).await;
                    }
                };
                timeout(Duration::from_secs(20), looks).await.unwrap();
                for _ in 0..200 {
                    let before = total();
                    pool.batch_execute("SELECT 1").await.unwrap();
                    let takes = total() - before;
                    // The only connection goes to and fro. Of two, one is
                    // always left to the statements, and how often the other
                    // is taken in that time is up to the server.
                    if max == 1 {
                        assert!((1..=2).contains(&takes), "{takes} of {takers} went first");
                    }
                }
            };
            let mut all: Vec<_> = (0..takers).map(|i| Box::pin(take(i))).collect();
            let mut statements = pin!(statements);
            let mut tasks = Vec::new();
            if polls > 0 {
                for mut t in all.drain(..) {
                    tasks.push(giong::spawn(poll_fn(move |cx| {
                        for _ in 0..polls {
                            assert!(t.as_mut().poll(cx).is_pending());
                        }
                        Poll::<()>::Pending
                    })));
                }
            }
            poll_fn(|cx| {
                for t in &mut all {
                    assert!(t.as_mut().poll(cx).is_pending());
                }
                statements.as_mut().poll(cx)
            })
            .await;
            for t in tasks {
                t.abort();
            }
        }
    });
}

#[test]
fn broken_connections_are_replaced() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        let id: u64 = pool
            .query_one("SELECT CONNECTION_ID()", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        s.sql(&format!("KILL {id}"));
        for _ in 0..100 {
            if pool.stats().connections == 0 {
                break;
            }
            // Looking at the pool drops connections that have closed.
            let _ = pool.get().await.map(drop);
            giong::time::sleep(Duration::from_millis(10)).await;
        }
        let other: u64 = pool
            .query_one("SELECT CONNECTION_ID()", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_ne!(other, id);
    });
}

#[test]
fn connect_errors_are_reported_and_counted() {
    run(|s| async move {
        let pool = Pool::new(s.local().database("missing_db"), 2);
        let e = pool.query("SELECT 1", &[]).await.unwrap_err();
        assert_eq!(e.server_code(), Some(1049), "{e}");
        assert_eq!(pool.stats().connect_errors, 1);
        assert_eq!(pool.stats().connections, 0);
    });
}

#[test]
fn a_slow_statement_does_not_hold_up_the_ones_behind_it() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        // Open both connections.
        let warm: Vec<_> = (0..2)
            .map(|_| {
                let pool = pool.clone();
                giong::spawn(async move { pool.execute("SELECT SLEEP(0.05)", &[]).await })
            })
            .collect();
        for t in warm {
            t.await.unwrap().unwrap();
        }
        assert_eq!(pool.stats().connections, 2);

        let slow = giong::spawn({
            let pool = pool.clone();
            async move { pool.execute("SELECT SLEEP(2)", &[]).await }
        });
        giong::time::sleep(Duration::from_millis(50)).await;
        // Many at once, so the connection with the slow statement is the
        // least busy by count.
        let started = giong::time::Instant::now();
        let quick: Vec<_> = (0..20i64)
            .map(|i| {
                let pool = pool.clone();
                giong::spawn(async move {
                    let row = pool.query_one("SELECT ?", &[&i]).await.unwrap();
                    assert_eq!(row.get::<i64>(0).unwrap(), i);
                })
            })
            .collect();
        for t in quick {
            t.await.unwrap();
        }
        let took = started.elapsed();
        // Generous, for slow runs under valgrind or ThreadSanitizer; behind
        // the slow statement they would take 2 s.
        assert!(
            took < Duration::from_secs(1),
            "the quick statements waited behind the slow one: {took:?}"
        );
        slow.await.unwrap().unwrap();
    });
}

#[test]
fn transactions_never_run_on_shared_connections() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_leak; CREATE TABLE pool_leak (id INT)")
            .await
            .unwrap();
        // Refused before anything is sent.
        for sql in [
            "BEGIN",
            "  /* note */ start transaction read only",
            "# note\nSTART TRANSACTION",
            "-- note\ncommit",
            "ROLLBACK",
            "SAVEPOINT s",
            "RELEASE SAVEPOINT s",
            "XA START 'x'",
            "LOCK TABLES pool_leak WRITE",
            "unlock tables",
        ] {
            let e = pool.execute(sql, &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql:?}: {e}");
            assert!(e.to_string().contains("pool.get()"), "{e}");
            let e = pool.query(sql, &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql:?}: {e}");
        }
        pool.execute("SELECT 1 AS `begin`", &[]).await.unwrap();

        // A whole transaction in one batch is fine.
        pool.batch_execute("START TRANSACTION; INSERT INTO pool_leak VALUES (1); COMMIT")
            .await
            .unwrap();

        // A batch that leaves one open closes its connection: the other
        // task's insert, pipelined behind it on the only connection, would
        // otherwise have run inside it and never been committed.
        let leak = giong::spawn({
            let pool = pool.clone();
            async move {
                pool.batch_execute("START TRANSACTION; INSERT INTO pool_leak VALUES (2)")
                    .await
            }
        });
        let other = giong::spawn({
            let pool = pool.clone();
            async move { pool.execute("INSERT INTO pool_leak VALUES (3)", &[]).await }
        });
        let e = leak.await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert!(e.to_string().contains("left a transaction open"), "{e}");
        let e = other.await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");

        // So does turning autocommit off.
        let e = pool.batch_execute("SET autocommit = 0").await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");

        // Only the committed row is there; the pool goes on with new
        // connections.
        let n: i64 = pool
            .query_one("SELECT COUNT(*) FROM pool_leak", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(pool.stats().opened, 3);
    });
}

#[test]
fn a_connection_given_back_with_begin_in_flight_is_rolled_back() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_late; CREATE TABLE pool_late (id INT)")
            .await
            .unwrap();
        {
            let conn = pool.get().await.unwrap();
            // The caller gives up before BEGIN is answered: the last answer
            // the connection has says no transaction is open.
            let late = timeout(
                Duration::from_millis(20),
                conn.batch_execute("DO SLEEP(0.2); BEGIN"),
            )
            .await;
            assert!(late.is_err());
        }
        pool.execute("INSERT INTO pool_late VALUES (1)", &[])
            .await
            .unwrap();
        // Committed: another session sees it.
        assert_eq!(s.sql("SELECT id FROM giong.pool_late").trim(), "1");
    });
}

#[test]
fn a_connection_given_back_with_autocommit_off_is_reset() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_ac; CREATE TABLE pool_ac (id INT)")
            .await
            .unwrap();
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("SET autocommit = 0").await.unwrap();
        }
        pool.execute("INSERT INTO pool_ac VALUES (1)", &[])
            .await
            .unwrap();
        // Committed: autocommit is on again, on the same connection.
        assert_eq!(s.sql("SELECT id FROM giong.pool_ac").trim(), "1");
        assert_eq!(pool.stats().opened, 1);
        assert_eq!(pool.stats().resets, 1);
    });
}

#[test]
fn a_waiting_task_hears_when_a_dropped_statement_frees_the_connection() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1).wait_timeout(Duration::from_secs(3));
        pool.execute("SELECT 1", &[]).await.unwrap();
        // Dropped while the server still runs it.
        let dropped = timeout(
            Duration::from_millis(20),
            pool.execute("DO SLEEP(0.3)", &[]),
        )
        .await;
        assert!(dropped.is_err());
        // A task of its own, polled only when woken.
        let waiter = giong::spawn({
            let pool = pool.clone();
            async move {
                let started = Instant::now();
                let conn = pool.get().await?;
                Ok::<_, giong_mysql::Error>((started.elapsed(), conn.in_flight()))
            }
        });
        let (waited, in_flight) = waiter.await.unwrap().unwrap();
        assert_eq!(in_flight, 0);
        // Free after about 0.3 s; nothing announced it, so the wait ran
        // into the timeout.
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
        sleep(Duration::from_millis(1)).await;
    });
}

#[test]
fn a_taken_connection_comes_back_with_a_clean_session() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_clean; CREATE TABLE pool_clean (x INT)")
            .await
            .unwrap();
        let session = "SELECT @@sql_mode, @@time_zone, @@foreign_key_checks, DATABASE(), \
                       @secret, @selected";
        let before = pool.query_one(session, &[]).await.unwrap();
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute(
                "SET SESSION sql_mode = ''; SET time_zone = '+07:00'; \
                 SET foreign_key_checks = 0; SET @secret = 'user-a-token'; \
                 CREATE TEMPORARY TABLE pool_clean (y INT); USE mysql",
            )
            .await
            .unwrap();
            conn.query("SELECT 1 INTO @selected", &[]).await.unwrap();
        }
        let after = pool.query_one(session, &[]).await.unwrap();
        assert_eq!(
            after.get::<String>(0).unwrap(),
            before.get::<String>(0).unwrap()
        );
        assert_eq!(after.get::<&str>(1).unwrap(), "+00:00");
        assert_eq!(after.get::<i64>(2).unwrap(), 1);
        assert_eq!(after.get::<&str>(3).unwrap(), "giong");
        assert_eq!(
            after.get::<Option<String>>(4).unwrap(),
            None,
            "no user variable"
        );
        assert_eq!(after.get::<Option<i64>>(5).unwrap(), None);
        // The real table, not the temporary one that shadowed it.
        pool.execute("INSERT INTO pool_clean (x) VALUES (1)", &[])
            .await
            .unwrap();
        // Timestamps read right: the time zone is UTC again. (Not the epoch
        // itself, which MariaDB 11.8 has no value for: it answers NULL.)
        let day_two: std::time::SystemTime = pool
            .query_one("SELECT FROM_UNIXTIME(86400)", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(
            day_two,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400)
        );
        let stats = pool.stats();
        assert_eq!((stats.opened, stats.resets), (1, 1), "{stats:?}");
    });
}

#[test]
fn locks_taken_on_a_taken_connection_are_released_when_it_comes_back() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute(
            "DROP TABLE IF EXISTS pool_lt1, pool_lt2; CREATE TABLE pool_lt1 (x INT); \
             CREATE TABLE pool_lt2 (x INT)",
        )
        .await
        .unwrap();
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("LOCK TABLES pool_lt1 WRITE")
                .await
                .unwrap();
            let got: i64 = conn
                .query_one("SELECT GET_LOCK('giong-pool-test', 0)", &[])
                .await
                .unwrap()
                .get(0)
                .unwrap();
            assert_eq!(got, 1);
        }
        // Not "Table 'pool_lt2' was not locked with LOCK TABLES" (1100).
        pool.query("SELECT * FROM pool_lt2", &[]).await.unwrap();
        // Another session gets the named lock and the table at once.
        assert_eq!(
            s.sql("SELECT GET_LOCK('giong-pool-test', 0)").trim(),
            "1",
            "the named lock was released"
        );
        s.sql("SET SESSION lock_wait_timeout = 5; INSERT INTO giong.pool_lt1 VALUES (1)");
    });
}

#[test]
fn a_connection_that_only_ran_plain_statements_keeps_its_prepared_statements() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_keep; CREATE TABLE pool_keep (x INT)")
            .await
            .unwrap();
        let resets = pool.stats().resets;
        for i in 0..3i64 {
            let mut conn = pool.get().await.unwrap();
            conn.query("SELECT x FROM pool_keep WHERE x = ?", &[&i])
                .await
                .unwrap();
            let tx = conn.transaction().await.unwrap();
            tx.execute("INSERT INTO pool_keep VALUES (?)", &[&i])
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        assert_eq!(pool.stats().resets, resets, "no reset was needed");
        // So the statements were prepared once each.
        let prepares: i64 = pool
            .query_one(
                "SELECT COUNT(*) FROM performance_schema.prepared_statements_instances \
                 WHERE SQL_TEXT LIKE '%pool_keep%' AND SQL_TEXT NOT LIKE '%performance_schema%'",
                &[],
            )
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(prepares, 2);
    });
}

#[test]
fn statements_that_change_the_session_are_refused_on_shared_connections() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        for sql in [
            "SET sql_mode = ''",
            "set @@session.time_zone = '+07:00'",
            "SET @token = 'a'",
            "SET NAMES latin1",
            "USE mysql",
            "CREATE TEMPORARY TABLE pool_tmp (x INT)",
            "SELECT GET_LOCK('x', 0)",
            "SELECT 1 INTO @v",
            "SELECT @v := 1",
            "PREPARE p FROM 'SELECT 1'",
            "HANDLER pool_tmp OPEN",
            // A procedure may do any of the above, out of sight.
            "CALL pool_p()",
            "  /* c */ call pool_p(1, @out)",
            // Versioned comments, as dump tools write them, run as SQL.
            "/*!40103 SET time_zone = '+00:00' */",
            "/*!40101 SET NAMES latin1 */",
        ] {
            let e = pool.execute(sql, &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql:?}: {e}");
            assert!(e.to_string().contains("pool.get()"), "{e}");
            assert!(e.to_string().contains("session_variable"), "{e}");
        }
        let e = pool
            .execute("/*!40000 LOCK TABLES t WRITE */", &[])
            .await
            .unwrap_err();
        assert!(e.to_string().contains("LOCK controls a transaction"), "{e}");
        // Reading is fine, and so is changing the server for everyone.
        pool.query("SELECT @@sql_mode, @v, @@global.max_connections", &[])
            .await
            .unwrap();
        pool.execute("SET GLOBAL max_connections = 300", &[])
            .await
            .unwrap();
        assert_eq!(pool.stats().opened, 1);
    });
}

#[test]
fn a_shared_batch_that_changes_the_session_is_followed_by_a_reset() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("SET @batch = 1; SET time_zone = '+07:00'; DO 1")
            .await
            .unwrap();
        let row = pool
            .query_one("SELECT @batch, @@time_zone", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<Option<i64>>(0).unwrap(), None);
        assert_eq!(row.get::<&str>(1).unwrap(), "+00:00");
        // A batch of plain statements needs no reset.
        pool.batch_execute("DO 1; SELECT 1").await.unwrap();
        let stats = pool.stats();
        assert_eq!((stats.opened, stats.resets), (1, 1), "{stats:?}");
    });
}

#[test]
fn a_shared_statement_the_server_says_changed_the_session_is_followed_by_a_reset() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        // A trigger changes the session behind a plain INSERT; the server
        // says so, and the pool resets the connection.
        pool.batch_execute(
            "DROP TABLE IF EXISTS pool_trig; CREATE TABLE pool_trig (x INT); \
             CREATE TRIGGER pool_trig_set BEFORE INSERT ON pool_trig \
             FOR EACH ROW SET @from_trigger = NEW.x",
        )
        .await
        .unwrap();
        let resets = pool.stats().resets;
        pool.execute("INSERT INTO pool_trig VALUES (7)", &[])
            .await
            .unwrap();
        let row = pool.query_one("SELECT @from_trigger", &[]).await.unwrap();
        assert_eq!(row.get::<Option<i64>>(0).unwrap(), None);
        assert_eq!(pool.stats().resets, resets + 1);
    });
}

#[test]
fn a_connection_whose_reset_fails_is_closed_rather_than_shared() {
    run(|s| async move {
        s.sql(
            "DROP TABLE IF EXISTS giong.pool_conf; CREATE TABLE giong.pool_conf (n INT); \
             INSERT INTO giong.pool_conf VALUES (4096)",
        );
        // The session SQL reads a table, so setting the session up again
        // fails once the table is gone.
        let pool = Pool::new(
            s.local()
                .session_variable("group_concat_max_len", "(SELECT n FROM pool_conf)"),
            1,
        );
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("SET @dirty = 1").await.unwrap();
            s.sql("DROP TABLE giong.pool_conf");
        }
        let e = pool.query("SELECT 1", &[]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert!(e.to_string().contains("resetting the session"), "{e}");
        s.sql("CREATE TABLE giong.pool_conf (n INT); INSERT INTO giong.pool_conf VALUES (4096)");
        let row = pool
            .query_one("SELECT @dirty, @@group_concat_max_len", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<Option<i64>>(0).unwrap(), None);
        assert_eq!(row.get::<u64>(1).unwrap(), 4096);
        assert_eq!(pool.stats().opened, 2);
        s.sql("DROP TABLE giong.pool_conf");
    });
}

#[test]
fn get_is_not_starved_by_shared_statements() {
    run(|s| async move {
        for max_size in [1, 2] {
            let pool = Pool::new(s.local(), max_size).wait_timeout(Duration::from_secs(5));
            let stop = std::rc::Rc::new(std::cell::Cell::new(false));
            let load: Vec<_> = (0..32)
                .map(|_| {
                    let (pool, stop) = (pool.clone(), stop.clone());
                    giong::spawn(async move {
                        let mut done = 0u64;
                        while !stop.get() {
                            pool.execute("DO SLEEP(0.002)", &[]).await.unwrap();
                            done += 1;
                        }
                        done
                    })
                })
                .collect();
            sleep(Duration::from_millis(100)).await;
            for _ in 0..3 {
                let started = Instant::now();
                let conn = pool.get().await.unwrap();
                let waited = started.elapsed();
                assert!(
                    waited < Duration::from_secs(2),
                    "pool of {max_size}: get() waited {waited:?}"
                );
                conn.query_one("SELECT 1", &[]).await.unwrap();
                drop(conn);
                sleep(Duration::from_millis(20)).await;
            }
            stop.set(true);
            let mut done = 0;
            for t in load {
                done += t.await.unwrap();
            }
            assert!(done > 32, "the shared statements went on too: {done}");
            let stats = pool.stats();
            assert_eq!(
                (stats.draining, stats.waiting, stats.taken),
                (0, 0, 0),
                "{stats:?}"
            );
            assert_eq!(stats.timeouts, 0);
        }
    });
}

#[test]
fn tasks_waiting_in_get_are_served_in_order() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let held = pool.get().await.unwrap();
        let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let waiters: Vec<_> = (0..4)
            .map(|i| {
                let (pool, order) = (pool.clone(), order.clone());
                let task = giong::spawn(async move {
                    let conn = pool.get().await.unwrap();
                    order.borrow_mut().push(i);
                    sleep(Duration::from_millis(5)).await;
                    drop(conn);
                });
                (i, task)
            })
            .collect();
        // Each in line before the next arrives.
        for _ in 0..4 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(pool.stats().waiting, 4);
        drop(held);
        for (_, task) in waiters {
            task.await.unwrap();
        }
        assert_eq!(*order.borrow(), [0, 1, 2, 3]);
    });
}

#[test]
fn a_connection_set_aside_for_a_task_that_gave_up_goes_back_to_the_shared_ones() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2).wait_timeout(Duration::from_millis(200));
        let busy: Vec<_> = (0..2)
            .map(|_| {
                let pool = pool.clone();
                giong::spawn(async move { pool.execute("DO SLEEP(1)", &[]).await })
            })
            .collect();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(pool.stats().connections, 2);
        let waiter = giong::spawn({
            let pool = pool.clone();
            async move { pool.get().await.map(drop) }
        });
        sleep(Duration::from_millis(50)).await;
        assert_eq!(pool.stats().draining, 1);
        let e = waiter.await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PoolTimeout, "{e}");
        assert_eq!(pool.stats().draining, 0);
        for t in busy {
            t.await.unwrap().unwrap();
        }
        // Both connections take shared statements again.
        let stats = pool.stats();
        assert_eq!((stats.connections, stats.draining), (2, 0), "{stats:?}");
    });
}

#[test]
fn without_a_database_a_connection_that_changed_it_is_closed() {
    run(|s| async move {
        let config = s.local_host().user("root");
        let pool = Pool::new(config, 1);
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("USE mysql").await.unwrap();
        }
        // A reset keeps the database, and there is none to go back to.
        let row = pool.query_one("SELECT DATABASE()", &[]).await.unwrap();
        assert_eq!(row.get::<Option<String>>(0).unwrap(), None);
        assert_eq!(pool.stats().opened, 2);
    });
}

#[test]
fn idle_connections_are_closed() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 3).idle_timeout(Duration::from_millis(200));
        // A burst opens all three.
        let held: Vec<_> = (0..3).map(|_| pool.get()).collect();
        let mut conns = Vec::new();
        for get in held {
            conns.push(get.await.unwrap());
        }
        for conn in &conns {
            conn.query_one("SELECT 1", &[]).await.unwrap();
        }
        drop(conns);
        assert_eq!(pool.stats().connections, 3);
        let started = Instant::now();
        while pool.stats().connections > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                pool.stats()
            );
            sleep(Duration::from_millis(20)).await;
        }
        let stats = pool.stats();
        assert_eq!(stats.recycled, stats.opened);
        // And opened again when needed.
        pool.query_one("SELECT 1", &[]).await.unwrap();
        assert_eq!(pool.stats().connections, 1);
    });
}

#[test]
fn old_connections_are_replaced_even_under_load() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2).max_lifetime(Duration::from_millis(200));
        let stop = Rc::new(Cell::new(false));
        let done = Rc::new(Cell::new(0u64));
        for _ in 0..16 {
            let (pool, stop, done) = (pool.clone(), stop.clone(), done.clone());
            giong::spawn(async move {
                while !stop.get() {
                    pool.query_one("SELECT 1", &[]).await.unwrap();
                    done.set(done.get() + 1);
                }
            });
        }
        let id = |pool: Pool| async move {
            let row = pool.query_one("SELECT CONNECTION_ID()", &[]).await.unwrap();
            row.get::<u64>(0).unwrap()
        };
        let first = id(pool.clone()).await;
        sleep(Duration::from_millis(600)).await;
        let stats = pool.stats();
        assert!(stats.recycled >= 2, "{stats:?}");
        assert!(stats.connections <= 2, "{stats:?}");
        let before = done.get();
        sleep(Duration::from_millis(50)).await;
        assert!(done.get() > before, "statements go on");
        let mut later = Vec::new();
        for _ in 0..10 {
            later.push(id(pool.clone()).await);
        }
        assert!(!later.contains(&first), "{first} still in use: {later:?}");
        stop.set(true);
        assert_eq!(pool.stats().timeouts, 0);
    });
}

#[test]
fn a_taken_connection_past_its_lifetime_is_closed_when_it_comes_back() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1).max_lifetime(Duration::from_millis(100));
        let conn = pool.get().await.unwrap();
        let first = conn.query_one("SELECT CONNECTION_ID()", &[]).await.unwrap();
        let first: u64 = first.get(0).unwrap();
        sleep(Duration::from_millis(150)).await;
        // Still usable while taken: the lifetime never cuts a task off.
        conn.query_one("SELECT 1", &[]).await.unwrap();
        drop(conn);
        let stats = pool.stats();
        assert_eq!((stats.connections, stats.recycled), (0, 1), "{stats:?}");
        let row = pool.query_one("SELECT CONNECTION_ID()", &[]).await.unwrap();
        assert_ne!(row.get::<u64>(0).unwrap(), first);
    });
}

#[test]
fn timeouts_too_long_for_the_clock_mean_no_limit() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1)
            .idle_timeout(Duration::MAX)
            .max_lifetime(Duration::MAX);
        pool.query_one("SELECT 1", &[]).await.unwrap();
        drop(pool.get().await.unwrap());
        pool.query_one("SELECT 1", &[]).await.unwrap();
        assert_eq!(pool.stats().opened, 1);
    });
}

/// A port on 127.0.0.1 that refuses connections for as long as the
/// returned socket lives: it is bound there and not listening, so nothing
/// else (a test of this run that binds port 0) can take the port and
/// answer in the meantime.
fn closed_port() -> (socket2::Socket, u16) {
    use socket2::{Domain, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    sock.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .expect("bind");
    let port = sock
        .local_addr()
        .expect("getsockname")
        .as_socket()
        .expect("an IPv4 address")
        .port();
    (sock, port)
}

#[test]
fn tasks_waiting_while_the_server_is_down_share_one_connect_attempt() {
    run(|s| async move {
        let (_held, port) = closed_port();
        let pool = Pool::new(s.local().host("127.0.0.1").port(port), 4);
        let calls = Rc::new(Cell::new(0u64));
        let end = Instant::now() + Duration::from_millis(300);
        let tasks: Vec<_> = (0..64)
            .map(|_| {
                let (pool, calls) = (pool.clone(), calls.clone());
                giong::spawn(async move {
                    while Instant::now() < end {
                        let e = pool.query("SELECT 1", &[]).await.unwrap_err();
                        // The server's own refusal, never a pool timeout.
                        assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
                        calls.set(calls.get() + 1);
                        sleep(Duration::from_millis(1)).await;
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        let attempts = pool.stats().connect_errors;
        let calls = calls.get();
        // Each task used to make an attempt of its own, on every call.
        assert!(
            attempts * 8 <= calls,
            "{attempts} connect attempts for {calls} calls"
        );
        // And it comes back at once with the server.
        let pool = Pool::new(s.local(), 4);
        pool.query("SELECT 1", &[]).await.unwrap();
    });
}

#[test]
fn a_pool_whose_server_stays_down_spaces_its_connect_attempts() {
    run(|s| async move {
        let (_held, port) = closed_port();
        let pool = Pool::new(s.local().host("127.0.0.1").port(port), 4);
        let mut calls = 0u64;
        // Windows tries a refused connect twice more, half a second apart:
        // each attempt there takes about 2 s, so the window is longer.
        let window = Duration::from_millis(if cfg!(windows) { 7_000 } else { 400 });
        let end = giong::time::Instant::now() + window;
        // One task calling over and over, as a request handler does.
        while giong::time::Instant::now() < end {
            let e = pool.query("SELECT 1", &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
            calls += 1;
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        // Each call used to make an attempt of its own. Pauses of 10 ms
        // doubling (less up to half) allow at most 8 in 400 ms (and fewer
        // still on Windows, where each attempt also takes 2 s).
        // How many calls fit is up to the machine: a busy one had time for 78.
        let attempts = pool.stats().connect_errors;
        assert!(
            (2..=8).contains(&attempts) && calls >= 3 * attempts,
            "{attempts} connect attempts for {calls} calls"
        );
        // A pause ends: the next call tries again (and only one does).
        giong::time::sleep(Duration::from_millis(1050)).await;
        pool.query("SELECT 1", &[]).await.unwrap_err();
        pool.query("SELECT 1", &[]).await.unwrap_err();
        assert_eq!(pool.stats().connect_errors, attempts + 1);
    });
}

#[test]
fn a_cancel_token_stops_working_once_its_connection_goes_back() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let conn = pool.get().await.unwrap();
        let id = conn.connection_id();
        let token = conn.cancel_token();
        drop(conn);
        // The next task to take the connection runs a statement that a
        // stale token must not stop.
        let conn = pool.get().await.unwrap();
        assert_eq!(conn.connection_id(), id, "the same connection");
        let slow = conn.query_one("SELECT SLEEP(0.5)", &[]);
        let cancel = async {
            sleep(Duration::from_millis(100)).await;
            token.cancel().await
        };
        let (row, cancelled) = futures_join(slow, cancel).await;
        // SLEEP returns 0 when it runs to its end (MySQL returns 1, and
        // MariaDB fails with 1317, when it is interrupted).
        assert_eq!(
            row.unwrap().get::<i64>(0).unwrap(),
            0,
            "the statement ran to its end"
        );
        let e = cancelled.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert!(e.to_string().contains("gone back to its pool"), "{e}");
        // A token taken now works.
        let token = conn.cancel_token();
        let slow = conn.query_one("SELECT SLEEP(5)", &[]);
        let cancel = async {
            sleep(Duration::from_millis(100)).await;
            token.cancel().await
        };
        let (row, cancelled) = futures_join(slow, cancel).await;
        cancelled.unwrap();
        // Interrupted: MySQL's SLEEP returns 1, MariaDB's fails with 1317.
        match row {
            Ok(row) => assert_eq!(row.get::<i64>(0).unwrap(), 1, "interrupted"),
            Err(e) => assert_eq!(e.server_code(), Some(1317), "{e}"),
        }
    });
}

#[test]
fn a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way() {
    run(|s| async move {
        // Through a proxy that holds the cancel's own connection (its second)
        // until told, so the cancel is surely on its way when the connection
        // goes back: over the Unix socket, a slow client (TSan) could find
        // every answer already there and finish it in one poll (#355).
        let (port, release) = holding_proxy(s.port, 1);
        let pool = Pool::new(s.tcp(SHA2_USER).port(port), 1);
        let conn = pool.get().await.unwrap();
        let id = conn.connection_id();
        let token = conn.cancel_token();
        // The cancel passes the check and starts connecting...
        let mut cancel = std::pin::pin!(token.cancel());
        std::future::poll_fn(|cx| {
            let first = std::future::Future::poll(cancel.as_mut(), cx);
            assert!(first.is_pending(), "{first:?}");
            std::task::Poll::Ready(())
        })
        .await;
        // ...and the connection goes back before its KILL QUERY arrives:
        // the next task must not get that connection.
        drop(conn);
        let next = pool.get().await.unwrap();
        assert_ne!(
            next.connection_id(),
            id,
            "a connection a KILL is on its way to"
        );
        release.send(()).unwrap();
        cancel.await.unwrap();
        let row = next.query_one("SELECT SLEEP(0.2)", &[]).await.unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 0);
    });
}

#[test]
fn a_cancel_that_reaches_an_idle_connection_stops_nothing_after() {
    run(|s| async move {
        // A cancel answered before its connection goes back has done its
        // work: the connection is lent again. That is safe only if a KILL
        // QUERY that finds the connection idle is forgotten, rather than
        // stopping the next statement, on every server.
        let pool = Pool::new(s.local(), 1);
        let conn = pool.get().await.unwrap();
        let id = conn.connection_id();
        conn.cancel_token().cancel().await.unwrap();
        drop(conn);
        let next = pool.get().await.unwrap();
        assert_eq!(next.connection_id(), id, "the same connection");
        let row = next.query_one("SELECT SLEEP(0.2)", &[]).await.unwrap();
        assert_eq!(
            row.get::<i64>(0).unwrap(),
            0,
            "the statement ran to its end"
        );
    });
}

/// A TCP proxy on 127.0.0.1 to the server's `port`. Its connection number
/// `hold` (from 0) is accepted but forwarded only once the returned sender
/// is used; the others are forwarded at once.
fn holding_proxy(port: u16, hold: usize) -> (u16, std::sync::mpsc::Sender<()>) {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let local = listener.local_addr().unwrap().port();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let mut released = Some(released);
    std::thread::spawn(move || {
        for (n, client) in listener.incoming().enumerate() {
            let Ok(client) = client else { return };
            let gate = if n == hold { released.take() } else { None };
            std::thread::spawn(move || {
                if let Some(gate) = gate {
                    let _ = gate.recv();
                }
                let Ok(server) = TcpStream::connect(("127.0.0.1", port)) else {
                    return;
                };
                let pipe = |mut from: TcpStream, mut to: TcpStream| {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Write);
                    })
                };
                pipe(client.try_clone().unwrap(), server.try_clone().unwrap());
                pipe(server, client);
            });
        }
    });
    (local, release)
}

/// Both futures, polled together on this task.
async fn futures_join<A: std::future::Future, B: std::future::Future>(
    a: A,
    b: B,
) -> (A::Output, B::Output) {
    let mut a = std::pin::pin!(a);
    let mut b = std::pin::pin!(b);
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(|cx| {
        if ra.is_none() {
            if let std::task::Poll::Ready(v) = a.as_mut().poll(cx) {
                ra = Some(v);
            }
        }
        if rb.is_none() {
            if let std::task::Poll::Ready(v) = b.as_mut().poll(cx) {
                rb = Some(v);
            }
        }
        if ra.is_some() && rb.is_some() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    (ra.unwrap(), rb.unwrap())
}

/// A port on which nobody answers yet, and what puts the server on it, for the
/// first so many connections. It takes others too, and is silent.
fn down(server: u16) -> (u16, impl FnOnce(usize)) {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let (socket, port) = closed_port();
    let come_up = move |serves: usize| {
        socket.listen(128).unwrap();
        let listener = TcpListener::from(socket);
        std::thread::spawn(move || {
            let mut silent = Vec::new();
            for (n, client) in listener.incoming().enumerate() {
                let client = client.unwrap();
                if n >= serves {
                    silent.push(client);
                    continue;
                }
                let server = TcpStream::connect(("127.0.0.1", server)).unwrap();
                for (from, to) in [(&client, &server), (&server, &client)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Write);
                    });
                }
            }
        });
    };
    (port, come_up)
}

type Call<'a> = Pin<Box<dyn Future<Output = Result<(), giong_mysql::Error>> + 'a>>;

/// A statement, or a connection taken and given back.
fn call(pool: &Pool, get: bool) -> Call<'_> {
    Box::pin(async move {
        if get {
            pool.get().await.map(drop)
        } else {
            pool.query("SELECT 1", &[]).await.map(drop)
        }
    })
}

/// How `call` ends, soon as nothing holds it up.
async fn soon(call: Call<'_>) -> Result<(), giong_mysql::Error> {
    let limit = Duration::from_secs(20);
    let began = Instant::now();
    let done = timeout(limit, call).await;
    // At the end of the time it is polled once more, though nobody woke it.
    assert!(began.elapsed() < limit, "held up");
    done.unwrap()
}

/// A pool whose calls would wait for longer than [`soon`].
fn patient(config: giong_mysql::Config, max: usize) -> Pool {
    Pool::new(config, max).wait_timeout(Duration::from_secs(600))
}

/// The waker of a task that is not polled when woken. (`Waker::noop` needs a
/// newer Rust than this crate.)
struct Nobody;

impl Wake for Nobody {
    fn wake(self: Arc<Self>) {}
}

/// Polls `call` once for [`Nobody`]. Returns whether it waits.
fn waits(call: &mut Call<'_>) -> bool {
    let nobody = Arc::new(Nobody).into();
    let mut cx = Context::from_waker(&nobody);
    call.as_mut().poll(&mut cx).is_pending()
}

/// A call that opens a connection in a pool that failed to, polled once: no
/// longer the pause between two attempts.
async fn attempt(pool: &Pool, get: bool) -> Call<'_> {
    loop {
        let mut opens = call(pool, get);
        if waits(&mut opens) && pool.stats().connecting == 1 {
            return opens;
        }
        sleep(Duration::from_millis(1)).await;
    }
}

/// While a pool cannot connect it makes one attempt at a time, for all. That
/// was run by the future of the task that asked first: kept without being
/// polled again, it held up the pool for good, with the server back.
#[test]
fn an_attempt_whose_task_is_no_longer_polled_holds_up_nobody() {
    run(|server| async move {
        for (max, get) in [(1, false), (1, true), (4, false), (4, true)] {
            let (port, come_up) = down(server.port);
            let pool = patient(server.tcp(SHA2_USER).port(port), max);
            pool.query("SELECT 1", &[]).await.unwrap_err();
            come_up(usize::MAX);
            let kept = attempt(&pool, get).await;
            for get in [true, false, true] {
                let other = soon(call(&pool, get)).await;
                other.unwrap_or_else(|e| panic!("{max}, {get}: {e}"));
            }
            // Polled again, it goes on.
            kept.await.unwrap();
            let stats = pool.stats();
            let left = (stats.taken, stats.connecting, stats.waiting);
            assert_eq!(left, (0, 0, 0), "{stats:?}");
        }
    });
}

/// Nor does one that waited for such an attempt, and was not polled again when
/// that failed.
#[test]
fn a_wait_for_an_attempt_that_is_no_longer_polled_holds_up_nobody() {
    run(|server| async move {
        for (max, get) in [(1, false), (1, true), (4, false), (4, true)] {
            let (port, come_up) = down(server.port);
            let pool = patient(server.tcp(SHA2_USER).port(port), max);
            pool.query("SELECT 1", &[]).await.unwrap_err();
            let fails = attempt(&pool, get).await;
            let mut kept = call(&pool, get);
            assert!(waits(&mut kept));
            fails.await.unwrap_err();
            come_up(usize::MAX);
            let other = loop {
                match soon(call(&pool, get)).await {
                    // The pause before the next attempt.
                    Err(e) if e.kind() == ErrorKind::Connect => {
                        sleep(Duration::from_millis(1)).await
                    }
                    other => break other,
                }
            };
            other.unwrap_or_else(|e| panic!("{max}, {get}: {e}"));
            // It gets a connection, or the error of the attempt it waited for.
            if let Err(e) = kept.await {
                assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
            }
        }
    });
}

/// A task that gives up while its connection is being opened ends that. When
/// it is there already, the next one has it.
#[test]
fn a_task_that_gives_up_leaves_no_attempt_behind() {
    run(|server| async move {
        for get in [false, true] {
            // Takes connections, and answers none.
            let (socket, port) = closed_port();
            socket.listen(8).unwrap();
            let pool = patient(server.tcp(SHA2_USER).port(port), 1);
            drop(attempt(&pool, get).await);
            let stats = pool.stats();
            assert_eq!((stats.connecting, stats.waiting), (0, 0), "{stats:?}");
            // One that waits for it makes an attempt of its own.
            let gives_up = attempt(&pool, get).await;
            let waits = giong::spawn({
                let pool = pool.clone();
                async move { call(&pool, true).await }
            });
            while pool.stats().waiting == 0 {
                giong::yield_now().await;
            }
            drop(gives_up);
            assert_eq!(pool.stats().connecting, 0);
            let own = async {
                while pool.stats().connecting == 0 {
                    giong::yield_now().await;
                }
            };
            timeout(Duration::from_secs(20), own)
                .await
                .expect("held up");
            waits.abort();

            let pool = Pool::new(server.tcp(SHA2_USER), 1);
            let gives_up = attempt(&pool, get).await;
            let opened = async {
                while pool.stats().opened == 0 {
                    giong::yield_now().await;
                }
            };
            let opened = timeout(Duration::from_secs(20), opened).await;
            opened.expect("only the task that asked for it opens it");
            drop(gives_up);
            let stats = pool.stats();
            assert_eq!((stats.connecting, stats.connections), (0, 1), "{stats:?}");
            call(&pool, get).await.unwrap();
            assert_eq!(pool.stats().opened, 1);
        }
    });
}

/// Who had a connection opened is the first to have it, also when others wait.
#[test]
fn a_connection_is_first_for_the_task_it_was_opened_for() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(SHA2_USER), 1);
        let order = Rc::new(RefCell::new(Vec::new()));
        // Both look before the connection is there.
        let takes = giong::spawn({
            let (pool, order) = (pool.clone(), order.clone());
            async move {
                let _taken = pool.get().await.unwrap();
                order.borrow_mut().push("taken");
            }
        });
        let statement = giong::spawn({
            let (pool, order) = (pool.clone(), order.clone());
            async move {
                pool.query("SELECT 1", &[]).await.unwrap();
                order.borrow_mut().push("statement");
            }
        });
        takes.await.unwrap();
        statement.await.unwrap();
        assert_eq!(*order.borrow(), ["taken", "statement"]);
    });
}

/// With no connection open, the server is what a task waits for in vain. The
/// error said that all were taken, and to raise the maximum.
#[test]
fn a_wait_for_a_server_that_does_not_answer_says_so() {
    run(|server| async move {
        let (socket, port) = closed_port();
        let config = server.tcp(SHA2_USER).port(port);
        let config = config.connect_timeout(Duration::from_secs(60));
        let pool = |max| Pool::new(config.clone(), max).wait_timeout(Duration::from_millis(50));
        let refused = pool(2);
        refused.query("SELECT 1", &[]).await.unwrap_err();
        // From here on it takes connections, and answers none.
        socket.listen(8).unwrap();
        let _opens = attempt(&refused, false).await;
        for get in [false, true] {
            let e = call(&refused, get).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PoolTimeout);
            let e = e.to_string();
            let why = "none is open, one is being opened, and the last attempt to open one \
                       failed (GIONG-E3102: cannot connect to 127.0.0.1:";
            assert!(e.contains(why) && !e.contains("taken"), "{e}");
        }

        let silent = pool(2);
        let mut opens = [call(&silent, false), call(&silent, true)];
        for call in &mut opens {
            assert!(waits(call));
        }
        let e = silent.query("SELECT 1", &[]).await.unwrap_err().to_string();
        let why = "none is open, 2 are being opened. Check that the server is up";
        assert!(e.contains(why) && !e.contains("taken"), "{e}");

        // Those that are open are taken, where there are any.
        let pool = Pool::new(server.tcp(SHA2_USER), 1).wait_timeout(Duration::from_millis(50));
        let _taken = pool.get().await.unwrap();
        let e = pool.query("SELECT 1", &[]).await.unwrap_err().to_string();
        assert!(
            e.contains("all 1 are taken or busy. Raise the pool's max_size"),
            "{e}"
        );
        // With one that is being opened, the pool has as many as it may.
        let (port, come_up) = down(server.port);
        come_up(1);
        let pool = Pool::new(config.port(port), 2).wait_timeout(Duration::from_millis(50));
        let _taken = pool.get().await.unwrap();
        let mut opens = call(&pool, false);
        assert!(waits(&mut opens));
        let e = pool.query("SELECT 1", &[]).await.unwrap_err().to_string();
        let why = "all that are open (1 of 2) are taken or busy, one is being opened. Raise";
        assert!(e.contains(why), "{e}");
    });
}

/// Who waits for a connection has a place in line, and one is set aside for
/// it. Kept without being polled again it held up whoever came later, with
/// every connection free.
#[test]
fn a_place_in_line_that_is_no_longer_polled_holds_up_nobody() {
    run(|server| async move {
        for max in [1, 2] {
            let pool = patient(server.tcp(SHA2_USER), max);
            let mut taken = Vec::new();
            for _ in 0..max {
                taken.push(pool.get().await.unwrap());
            }
            let mut kept = [call(&pool, true), call(&pool, true), call(&pool, false)];
            for call in &mut kept {
                assert!(waits(call));
            }
            // One that is polled is behind them.
            let last = giong::spawn({
                let pool = pool.clone();
                async move { soon(call(&pool, true)).await }
            });
            while pool.stats().waiting < 4 {
                giong::yield_now().await;
            }
            drop(taken);
            let last = last.await.unwrap();
            last.unwrap_or_else(|e| panic!("{max}: {e}"));
            for get in [false, true, false, true] {
                let other = soon(call(&pool, get)).await;
                other.unwrap_or_else(|e| panic!("{max}, {get}: {e}"));
            }
            for call in kept {
                call.await.unwrap();
            }
            let stats = pool.stats();
            let left = (stats.taken, stats.connecting, stats.waiting);
            assert_eq!(left, (0, 0, 0), "{stats:?}");
        }

        // Nor does it hold up one whose time is up when the connection comes back.
        let pool = Pool::new(server.tcp(SHA2_USER), 1).wait_timeout(Duration::from_millis(20));
        let taken = pool.get().await.unwrap();
        let [mut kept, mut late] = [call(&pool, true), call(&pool, true)];
        assert!(waits(&mut kept) && waits(&mut late));
        sleep(Duration::from_millis(30)).await;
        drop(taken);
        late.await.unwrap();
        kept.await.unwrap();
    });
}

/// Whoever was passed over, as nobody polled it, is polled again: it has its
/// old place in line, before those that came later.
#[test]
fn a_place_in_line_is_the_same_after_a_pause() {
    run(|server| async move {
        let pool = patient(server.tcp(SHA2_USER), 1);
        let taken = pool.get().await.unwrap();
        let (order, go) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(false)));
        let mut takes = [1, 2, 3].map(|n| -> Call<'static> {
            let (pool, order, go) = (pool.clone(), order.clone(), go.clone());
            Box::pin(async move {
                let _client = pool.get().await?;
                order.borrow_mut().push(n);
                while !go.get() {
                    giong::yield_now().await;
                }
                Ok(())
            })
        });
        for take in &mut takes {
            assert!(waits(take));
        }
        let [mut first, second, third] = takes;
        let later = [second, third].map(|take| giong::spawn(soon(take)));
        drop(taken);
        while order.borrow().is_empty() {
            giong::yield_now().await;
        }
        assert_eq!(*order.borrow(), [2], "the first one is passed over");
        assert!(waits(&mut first), "the second one has the connection");
        go.set(true);
        soon(first).await.unwrap();
        for take in later {
            take.await.unwrap().unwrap();
        }
        assert_eq!(*order.borrow(), [2, 1, 3]);
    });
}

/// The connection that one task's statement opened is the pool's: the budget
/// of that task pays for none of it, and holds up nobody when it is used up.
#[test]
fn a_connection_is_outside_the_budget_of_the_task_that_opened_it() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let tenant = Budget::new("tenant", Limits::new().tasks(1).io(1));
        let opens = pool.clone();
        let first = tenant.spawn(async move { opens.query("SELECT 1", &[]).await });
        timeout(Duration::from_secs(20), first.await)
            .await
            .expect("reading holds the only I/O slot, and writing waits for it")
            .unwrap()
            .unwrap();
        assert_eq!(tenant.stats().tasks.used, 0, "{:?}", tenant.stats());

        // The tenant's only I/O slot goes to a write that nobody reads.
        let (stream, _unread) = UnixStream::pair().unwrap();
        let stuck = tenant.spawn(async move { stream.write_all(vec![0; 64 << 20]).await.0 });
        let stuck = stuck.await;
        while tenant.stats().io.used == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        let other = pool.query("SELECT 1", &[]);
        timeout(Duration::from_secs(20), other)
            .await
            .expect("the connection waits for the tenant's I/O slot")
            .unwrap();
        stuck.abort();
    });
}
