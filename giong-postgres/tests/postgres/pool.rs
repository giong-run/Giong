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
use giong_postgres::{Client, ErrorKind, Pool, PooledClient};

use crate::server::SCRAM_USER;
use crate::transaction::proxy;
use crate::{run, start};

#[test]
fn shared_statements_spread_over_connections_up_to_the_maximum() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 3);
        assert_eq!(pool.stats().connections, 0, "connections open on demand");
        let tasks: Vec<_> = (0..100i32)
            .map(|i| {
                let pool = pool.clone();
                giong::spawn(async move {
                    let row = pool.query_one("SELECT $1::int4 + 1", &[&i]).await.unwrap();
                    row.get::<i32>(0).unwrap()
                })
            })
            .collect();
        for (i, t) in tasks.into_iter().enumerate() {
            assert_eq!(t.await.unwrap(), i as i32 + 1);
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

/// Waits until `happened`.
async fn until(mut happened: impl FnMut() -> bool) {
    let looks = async {
        while !happened() {
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(Duration::from_secs(20), looks).await.unwrap();
}

#[test]
fn a_taken_connection_is_exclusive_and_comes_back_clean() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1).wait_timeout(Duration::from_millis(300));
        pool.batch_execute("DROP TABLE IF EXISTS pool_tx; CREATE TABLE pool_tx (id int)")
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
            .query_one("SELECT count(*) FROM pool_tx", &[])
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
        let e = pool.batch_execute("SAVEPOINT s").await.unwrap_err();
        assert_eq!(
            e.server_code(),
            Some("25P01"),
            "the shared connection is not in a transaction: {e}"
        );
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

/// A connection whose oldest request has waited longer is passed over, one
/// that is being reset too. A busy machine can take that long between two
/// lines of a test, which then says nothing.
const STALLED: Duration = Duration::from_millis(5);

/// One task needs one connection, however many are open: the one that came
/// back last is lent next, though its session is still being reset, and
/// shared statements use it too. The pool's own requests take no statement's
/// room there, also when they roll a transaction back first.
#[test]
fn a_connection_that_came_back_is_the_next_to_be_used() {
    run(|s| async move {
        const PID: &str = "SELECT pg_backend_pid()";
        for limit in [1, 2, 1024] {
            let pool = Pool::new(s.local(), 3).max_pipeline(limit);
            let mut open = Vec::new();
            for _ in 0..3 {
                open.push(pool.get().await.unwrap());
            }
            let mut last = 0;
            // Since when it is being reset.
            let mut reset = None;
            for conn in open {
                last = conn.query_one(PID, &[]).await.unwrap().get(0).unwrap();
                reset = Some(Instant::now());
            }
            for turn in 0..20 {
                let in_time =
                    |reset: Option<Instant>| reset.map_or(true, |t| t.elapsed() < STALLED);
                let told;
                let pid: i32 = if turn % 3 == 2 {
                    let row = pool.query_one(PID, &[]).await.unwrap();
                    told = in_time(reset.take());
                    row.get(0).unwrap()
                } else {
                    let mut conn = pool.get().await.unwrap();
                    told = in_time(reset);
                    let tx = conn.transaction().await.unwrap();
                    let pid = tx.query_one(PID, &[]).await.unwrap().get(0).unwrap();
                    tx.commit().await.unwrap();
                    if turn % 2 == 0 {
                        conn.batch_execute("BEGIN").await.unwrap();
                    }
                    reset = Some(Instant::now());
                    pid
                };
                assert!(pid == last || !told, "limit {limit}, turn {turn}");
                last = pid;
            }
            assert_eq!(pool.stats().opened, 3, "limit {limit}");
        }
    });
}

/// Nor does a pool open another connection because the only one it has is
/// being reset, or keep a statement waiting for that: as many as the limit
/// allows go behind the reset, however the task before left it.
#[test]
fn a_session_being_reset_is_not_a_full_connection() {
    // What the task does, and how many requests of nobody's are on their way
    // when the connection comes back.
    let tasks = [
        ("leaves a transaction open", 2),
        ("drops a transaction", 2),
        ("does nothing, right after another", 1),
    ];
    run(|s| async move {
        // The pool's size, its limit, and how many statements come at once.
        for (size, limit, statements) in [(3, 1, 1), (1, 1, 1), (1, 2, 2)] {
            let pool = Pool::new(s.local(), size).max_pipeline(limit);
            for (what, resets) in tasks.repeat(5) {
                let why = format!("limit {limit}, the task {what}");
                let mut conn = pool.get().await.unwrap();
                let (opened, reset) = (pool.stats().opened, Instant::now());
                match resets {
                    1 => {
                        conn.batch_execute("SELECT 1").await.unwrap();
                        drop(conn);
                        conn = pool.get().await.unwrap();
                    }
                    _ if what.starts_with("drops") => {
                        let tx = conn.transaction().await.unwrap();
                        tx.batch_execute("SELECT 1").await.unwrap();
                    }
                    _ => conn.batch_execute("BEGIN").await.unwrap(),
                }
                drop(conn);
                assert_eq!(pool.stats().in_flight, resets, "{why}");
                let mut now: Vec<_> = (0..statements)
                    .map(|_| Box::pin(pool.batch_execute("SELECT 1")))
                    .collect();
                poll_fn(|cx| {
                    for query in &mut now {
                        assert!(query.as_mut().poll(cx).is_pending());
                    }
                    Poll::Ready(())
                })
                .await;
                let stats = pool.stats();
                let told = reset.elapsed() < STALLED;
                for query in now {
                    query.await.unwrap();
                }
                if told {
                    assert_eq!((stats.waiting, stats.connecting), (0, 0), "{why}");
                    assert_eq!(stats.in_flight, resets + statements, "{why}");
                    assert_eq!(pool.stats().opened, opened, "{why}");
                }
                until(|| pool.stats().in_flight == 0).await;
            }
        }
    });
}

/// Unless a statement still runs on it that its task gave up: a shared
/// statement would wait for the end of that one, with others idle.
#[test]
fn a_shared_statement_does_not_wait_behind_one_that_was_given_up() {
    run(|s| async move {
        const PID: &str = "SELECT pg_backend_pid()";
        let pool = Pool::new(s.local(), 2);
        let (idle, conn) = (pool.get().await.unwrap(), pool.get().await.unwrap());
        let idle_pid: i32 = idle.query_one(PID, &[]).await.unwrap().get(0).unwrap();
        drop(idle);
        until(|| pool.stats().in_flight == 0).await;
        {
            let mut slow = std::pin::pin!(conn.batch_execute("SELECT pg_sleep(5)"));
            std::future::poll_fn(|cx| {
                assert!(slow.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        assert_eq!(conn.in_flight(), 1);
        drop(conn);
        let pid: i32 = pool.query_one(PID, &[]).await.unwrap().get(0).unwrap();
        assert_eq!(pid, idle_pid);
    });
}

#[test]
fn broken_connections_are_replaced() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        let pid: i32 = pool
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        s.psql(&format!("SELECT pg_terminate_backend({pid})"));
        for _ in 0..100 {
            if pool.stats().connections == 0 {
                break;
            }
            // Looking at the pool drops connections that have closed.
            let _ = pool.get().await.map(drop);
            giong::time::sleep(Duration::from_millis(10)).await;
        }
        let other: i32 = pool
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_ne!(other, pid);
    });
}

#[test]
fn connect_errors_are_reported_and_counted() {
    run(|s| async move {
        let pool = Pool::new(s.local().database("missing_db"), 2);
        let e = pool.query("SELECT 1", &[]).await.unwrap_err();
        assert_eq!(e.server_code(), Some("3D000"), "{e}");
        assert_eq!(pool.stats().connect_errors, 1);
        assert_eq!(pool.stats().connections, 0);
    });
}

#[test]
fn a_slow_statement_does_not_hold_up_the_ones_behind_it() {
    run(|s| async move {
        // The server ends the slow statement after 2 s.
        let pool = Pool::new(s.local().statement_timeout(Duration::from_secs(2)), 2);
        // Open both connections.
        let warm: Vec<_> = (0..2)
            .map(|_| {
                let pool = pool.clone();
                giong::spawn(async move { pool.execute("SELECT pg_sleep(0.05)", &[]).await })
            })
            .collect();
        for t in warm {
            t.await.unwrap().unwrap();
        }
        assert_eq!(pool.stats().connections, 2);

        let slow = giong::spawn({
            let pool = pool.clone();
            async move { pool.execute("SELECT pg_sleep(10)", &[]).await }
        });
        giong::time::sleep(Duration::from_millis(50)).await;
        // Many at once, so the connection with the slow statement is the
        // least busy by count.
        let started = giong::time::Instant::now();
        let quick: Vec<_> = (0..20i32)
            .map(|i| {
                let pool = pool.clone();
                giong::spawn(async move {
                    let row = pool.query_one("SELECT $1::int4", &[&i]).await.unwrap();
                    assert_eq!(row.get::<i32>(0).unwrap(), i);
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
        let e = slow.await.unwrap().unwrap_err();
        assert_eq!(e.server_code(), Some("57014"), "{e}");
    });
}

#[test]
fn transactions_never_run_on_shared_connections() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_leak; CREATE TABLE pool_leak (id int)")
            .await
            .unwrap();
        // Refused before anything is sent.
        for sql in [
            "BEGIN",
            "  /* a /* nested */ comment */ begin isolation level serializable",
            "-- note\nSTART TRANSACTION",
            "commit",
            "END",
            "ROLLBACK",
            "abort",
            "SAVEPOINT s",
            "RELEASE SAVEPOINT s",
            "PREPARE TRANSACTION 'x'",
        ] {
            let e = pool.execute(sql, &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql:?}: {e}");
            assert!(e.to_string().contains("pool.get()"), "{e}");
            let e = pool.query(sql, &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql:?}: {e}");
        }
        // Not transaction statements, though they look a little like them.
        let e = pool
            .execute("COMMIT PREPARED 'nothing'", &[])
            .await
            .unwrap_err();
        assert_ne!(e.kind(), ErrorKind::Statement, "{e}");
        pool.execute("SELECT 1 AS begin", &[]).await.unwrap();

        // A whole transaction in one batch is fine.
        pool.batch_execute("BEGIN; INSERT INTO pool_leak VALUES (1); COMMIT")
            .await
            .unwrap();

        // A batch that leaves one open closes its connection: the other
        // task's insert, pipelined behind it on the only connection, would
        // otherwise have run inside it and never been committed.
        let leak = giong::spawn({
            let pool = pool.clone();
            async move {
                pool.batch_execute("BEGIN; INSERT INTO pool_leak VALUES (2)")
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

        // Both rolled back; the pool goes on with a new connection.
        let n: i64 = pool
            .query_one("SELECT count(*) FROM pool_leak", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(pool.stats().opened, 2);
    });
}

#[test]
fn a_connection_given_back_with_begin_in_flight_is_rolled_back() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_late; CREATE TABLE pool_late (id int)")
            .await
            .unwrap();
        {
            let conn = pool.get().await.unwrap();
            // The caller gives up before BEGIN is answered: the last answer
            // the connection has says no transaction is open.
            let late = timeout(
                Duration::from_millis(20),
                conn.batch_execute("SELECT pg_sleep(0.2); BEGIN"),
            )
            .await;
            assert!(late.is_err());
        }
        pool.execute("INSERT INTO pool_late VALUES (1)", &[])
            .await
            .unwrap();
        // Committed: another session sees it.
        let other = Client::connect(&s.local()).await.unwrap();
        let n: i64 = other
            .query_one("SELECT count(*) FROM pool_late", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 1);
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
            pool.execute("SELECT pg_sleep(0.3)", &[]),
        )
        .await;
        assert!(dropped.is_err());
        // `get` takes a connection whose statement was sent less than 5 ms
        // ago, as it may be on a machine that was busy until now.
        sleep(Duration::from_millis(10)).await;
        // A task of its own, polled only when woken.
        let waiter = giong::spawn({
            let pool = pool.clone();
            async move {
                let started = Instant::now();
                let conn = pool.get().await?;
                Ok::<_, giong_postgres::Error>((started.elapsed(), conn.in_flight()))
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
fn a_connection_comes_back_from_get_with_a_clean_session() {
    run(|s| async move {
        s.psql(
            "DROP ROLE IF EXISTS pool_tenant; CREATE ROLE pool_tenant; \
             DROP SCHEMA IF EXISTS pool_tenant_b CASCADE; CREATE SCHEMA pool_tenant_b; \
             CREATE FUNCTION pool_tenant_b.pg_advisory_unlock_all() RETURNS void \
             LANGUAGE sql AS ''",
        );
        let pool = Pool::new(s.local().param("search_path", "public"), 1);
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute(
                "SET ROLE pool_tenant; SET search_path = pool_tenant_b, pg_catalog; \
                 SET statement_timeout = 0; SET work_mem = '77MB'; \
                 CREATE TEMP TABLE pool_scratch (a int); LISTEN pool_jobs; \
                 PREPARE pool_mine AS SELECT 1; \
                 BEGIN; DECLARE pool_cursor CURSOR WITH HOLD FOR SELECT 1; COMMIT",
            )
            .await
            .unwrap();
            conn.query_one("SELECT pg_advisory_lock(42)", &[])
                .await
                .unwrap();
        }
        // The next shared statement runs after the reset, on the same and
        // only connection.
        let row = pool
            .query_one(
                "SELECT current_user::text, current_setting('search_path'), \
                 current_setting('statement_timeout'), current_setting('work_mem'), \
                 (SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
                  AND pid = pg_backend_pid()), \
                 (SELECT count(*) FROM pg_listening_channels()), \
                 (SELECT count(*) FROM pg_cursors WHERE name = 'pool_cursor'), \
                 (SELECT count(*) FROM pg_prepared_statements WHERE name = 'pool_mine'), \
                 (SELECT count(*) FROM pg_class WHERE relname = 'pool_scratch'), \
                 current_setting('exit_on_error')",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "postgres");
        // Back to the value Config::param gave, not the server's default.
        assert_eq!(row.get::<&str>(1).unwrap(), "public");
        // The configured statement timeout survives RESET ALL.
        assert_eq!(row.get::<&str>(2).unwrap(), "30s");
        assert_eq!(row.get::<&str>(3).unwrap(), "4MB");
        for (i, what) in [
            (4, "advisory locks"),
            (5, "channels listened to"),
            (6, "cursors"),
            (7, "SQL-level prepared statements"),
            (8, "temporary tables"),
        ] {
            assert_eq!(row.get::<i64>(i).unwrap(), 0, "{what} left behind");
        }
        // Only an error of the reset ends the session.
        assert_eq!(row.get::<&str>(9).unwrap(), "off");
        // The statement cache survived, apart from after DEALLOCATE ALL: the
        // pool's statements still run.
        for _ in 0..3 {
            pool.query_one("SELECT 1", &[]).await.unwrap();
        }
        // The next get() finds the same clean session, and may PREPARE the
        // same name again.
        let conn = pool.get().await.unwrap();
        conn.batch_execute("PREPARE pool_mine AS SELECT 2")
            .await
            .unwrap();
        assert_eq!(pool.stats().opened, 1, "one connection all along");
    });
}

/// Makes `table`, whose rows keep the tenant that the session belongs to.
async fn table_of_tenants(other: &Client, table: &str) {
    let columns = "n int, tenant text DEFAULT current_setting('app.tenant', true)";
    let sql = format!("DROP TABLE IF EXISTS {table}; CREATE TABLE {table} ({columns})");
    other.batch_execute(&sql).await.unwrap();
}

/// Leaves the only connection of `pool` in the session of a tenant, with a
/// temporary table that `other` holds locked: the reset waits for it. Returns
/// its server process, which is waiting then. `insert` is prepared there, so
/// that it can go right behind the reset. The task that leaves the connection
/// there runs `more` too.
async fn held_up_reset(pool: &Pool, other: &Client, insert: &str, more: &str) -> i32 {
    let conn = pool.get().await.unwrap();
    conn.execute(insert, &[&0i32]).await.unwrap();
    let sql = "SET app.tenant = 'another'; CREATE TEMP TABLE pool_held (a int)";
    conn.batch_execute(sql).await.unwrap();
    conn.batch_execute(more).await.unwrap();
    let sql = "SELECT pg_backend_pid(), pg_my_temp_schema()::regnamespace::text";
    let row = conn.query_one(sql, &[]).await.unwrap();
    let (pid, schema): (i32, &str) = (row.get(0).unwrap(), row.get(1).unwrap());
    let lock = format!("BEGIN; LOCK TABLE {schema}.pool_held IN ACCESS SHARE MODE");
    other.batch_execute(&lock).await.unwrap();
    drop(conn);
    let sql = "SELECT count(*) = 1 FROM pg_locks WHERE pid = $1 AND NOT granted";
    until_so(other, sql, pid).await;
    pid
}

/// Waits until `sql` says yes about the server process `pid`.
async fn until_so(other: &Client, sql: &str, pid: i32) {
    let looks = async {
        while !other
            .query_one(sql, &[&pid])
            .await
            .unwrap()
            .get::<bool>(0)
            .unwrap()
        {
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(Duration::from_secs(20), looks).await.unwrap();
}

/// What is sent behind the reset of a session goes before its answer is
/// there. If the reset fails, all of it is undone, and what came after it
/// must not run in the session of the task before.
#[test]
fn nothing_runs_behind_a_reset_that_failed() {
    run(|s| async move {
        let other = Client::connect(&s.local()).await.unwrap();
        table_of_tenants(&other, "pool_failed").await;
        let insert = "INSERT INTO pool_failed (n) VALUES ($1)";
        let pool = Pool::new(s.local(), 1);
        // With an SQL-level PREPARE more is reset, the statement cache too:
        // then only what is sent as a simple query could run.
        for prepare in ["", "PREPARE pool_mine AS SELECT 1"] {
            let pid = held_up_reset(&pool, &other, insert, prepare).await;
            let mut one = Box::pin(pool.execute(insert, &[&1i32]));
            let mut two = Box::pin(pool.batch_execute("INSERT INTO pool_failed VALUES (2)"));
            start(&mut one).await;
            start(&mut two).await;
            let sql = "SELECT pg_cancel_backend($1)";
            other.query_one(sql, &[&pid]).await.unwrap();
            let errors = [one.await.unwrap_err(), two.await.unwrap_err()];
            other.batch_execute("COMMIT").await.unwrap();
            // Until the server has ended the session, with all it was sent.
            let sql = "SELECT count(*) = 0 FROM pg_stat_activity WHERE pid = $1";
            until_so(&other, sql, pid).await;
            let sql = "SELECT count(*) FROM pool_failed WHERE n > 0";
            let ran: i64 = other.query_one(sql, &[]).await.unwrap().get(0).unwrap();
            assert_eq!(ran, 0, "in the other tenant's session");
            for e in errors {
                assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
                assert!(e.to_string().contains("nothing sent on it"), "{e}");
                assert!(e.to_string().contains("user request"), "{e}");
            }
            // The next one gets a new connection.
            assert_eq!(pool.execute(insert, &[&0i32]).await.unwrap(), 1);
        }
    });
}

/// A statement waits for the preparation of the same one that is on its way.
/// Where the task before gave that up, its error is about the session of that
/// task.
#[test]
fn a_preparation_that_the_task_before_gave_up_fails_nothing() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let sql = "DROP TABLE IF EXISTS pool_prepared; CREATE TABLE pool_prepared (tx bool)";
        pool.batch_execute(sql).await.unwrap();
        for in_transaction in [false, true] {
            let insert = &format!("INSERT INTO pool_prepared VALUES ({in_transaction})");
            let conn = pool.get().await.unwrap();
            let elsewhere = "SET search_path = pg_catalog";
            conn.batch_execute(elsewhere).await.unwrap();
            start(&mut Box::pin(conn.execute(insert, &[]))).await;
            drop(conn);
            if in_transaction {
                let mut conn = pool.get().await.unwrap();
                let tx = conn.transaction().await.unwrap();
                assert_eq!(tx.execute(insert, &[]).await.unwrap(), 1);
                tx.commit().await.unwrap();
            } else {
                assert_eq!(pool.execute(insert, &[]).await.unwrap(), 1);
            }
        }
        let sql = "SELECT count(*) FROM pool_prepared";
        let n: i64 = pool.query_one(sql, &[]).await.unwrap().get(0).unwrap();
        assert_eq!(n, 2);
        assert_eq!(pool.stats().opened, 1);
    });
}

/// A cancel request can also come just before the reset has told the server to
/// end the session at an error. Where a task has changed a setting, or may
/// have, nothing runs under it even then: the reset runs all the same.
#[test]
fn a_reset_that_fails_at_its_start_runs_all_the_same() {
    run(|s| async move {
        let other = Client::connect(&s.local()).await.unwrap();
        table_of_tenants(&other, "pool_guard").await;
        let procedure = "CREATE OR REPLACE PROCEDURE pool_sets() LANGUAGE plpgsql AS
                         $$ BEGIN SET app.tenant = 'another'; END $$";
        other.batch_execute(procedure).await.unwrap();
        let insert = "INSERT INTO pool_guard (n) VALUES ($1)";
        let call = "SELECT set_config('app.tenant', $1, false)";
        let changes = [
            "SET",
            "DO",
            "CALL",
            "set_config",
            "prepared before",
            "given up",
            #[cfg(feature = "copy")]
            "COPY",
        ];
        for (n, how) in (1i32..).zip(changes) {
            let (config, wire) = proxy(s);
            let pool = Pool::new(config, 1);
            pool.execute(insert, &[&0i32]).await.unwrap();
            if how == "prepared before" {
                let conn = pool.get().await.unwrap();
                conn.execute(call, &[&"another"]).await.unwrap();
            }
            let conn = pool.get().await.unwrap();
            match how {
                "SET" => conn
                    .batch_execute("SET app.tenant = 'another'")
                    .await
                    .unwrap(),
                "DO" => {
                    let block = "DO $$ BEGIN SET app.tenant = 'another'; END $$";
                    conn.batch_execute(block).await.unwrap()
                }
                "CALL" => conn.batch_execute("CALL pool_sets()").await.unwrap(),
                "set_config" => {
                    let call = call.replace("$1", "'another'");
                    conn.batch_execute(&call).await.unwrap()
                }
                "given up" => {
                    start(&mut Box::pin(
                        conn.batch_execute("SET app.tenant = 'another'"),
                    ))
                    .await
                }
                #[cfg(feature = "copy")]
                "COPY" => {
                    let call = call.replace("$1", "'another'");
                    let sql = format!("COPY ({call}) TO STDOUT");
                    let mut copy = conn.copy_out(&sql).await.unwrap();
                    while copy.chunk().await.unwrap().is_some() {}
                }
                _ => drop(conn.execute(call, &[&"another"]).await.unwrap()),
            }
            wire.break_reset.set(true);
            drop(conn);
            let inserted = pool.execute(insert, &[&n]).await;
            assert!(!wire.break_reset.get(), "{how}: nothing failed");
            let sql = "SELECT tenant FROM pool_guard WHERE n = $1";
            let row = other.query_opt(sql, &[&n]).await.unwrap().expect(how);
            assert_eq!(row.get::<Option<&str>>(0).unwrap(), Some(""), "{how}");
            assert_eq!(inserted.expect(how), 1);
            assert_eq!(pool.stats().opened, 1, "{how}");
        }
        // Where nothing says that a setting was changed, the error does not
        // deny what may have happened.
        let (config, wire) = proxy(s);
        let pool = Pool::new(config, 1);
        let conn = pool.get().await.unwrap();
        conn.batch_execute("SELECT 1").await.unwrap();
        wire.break_reset.set(true);
        drop(conn);
        let e = pool.execute(insert, &[&-1i32]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert!(e.to_string().contains("may have run"), "{e}");
    });
}

/// Where that first request is what somebody stops, with the session, the
/// reset failed as well: the statements behind it did not run, and it was not
/// them that the server's error is about.
#[test]
fn a_reset_that_is_stopped_early_is_not_the_next_statements_error() {
    run(|s| async move {
        let other = Client::connect(&s.local()).await.unwrap();
        table_of_tenants(&other, "pool_early").await;
        let insert = "INSERT INTO pool_early (n) VALUES ($1)";
        let (config, wire) = proxy(s);
        let pool = Pool::new(config, 1);
        let conn = pool.get().await.unwrap();
        conn.batch_execute("SET app.tenant = 'another'")
            .await
            .unwrap();
        wire.break_guard.set(true);
        drop(conn);
        let e = pool.execute(insert, &[&1i32]).await.unwrap_err();
        assert!(!wire.break_guard.get(), "nothing failed");
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert_eq!(e.server_code(), None, "{e}");
        assert!(e.to_string().contains("nothing sent on it"), "{e}");
        assert!(e.to_string().contains("division by zero"), "{e}");
        assert_eq!(pool.execute(insert, &[&2i32]).await.unwrap(), 1);
        let sql = "SELECT string_agg(n || coalesce(tenant, ''), ' ') FROM pool_early";
        let row = other.query_one(sql, &[]).await.unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "2");
    });
}

/// The statement timeout of the application is for its statements: what a
/// task left behind may take longer to clean up.
#[test]
fn the_reset_of_a_session_has_a_timeout_of_its_own() {
    run(|s| async move {
        let other = Client::connect(&s.local()).await.unwrap();
        table_of_tenants(&other, "pool_slow").await;
        let insert = "INSERT INTO pool_slow (n) VALUES ($1)";
        let limit = Duration::from_secs(1);
        let pool = Pool::new(s.local().statement_timeout(Some(limit)), 1);
        held_up_reset(&pool, &other, insert, "").await;
        let mut behind = Box::pin(pool.execute(insert, &[&1i32]));
        start(&mut behind).await;
        sleep(limit + limit / 2).await;
        other.batch_execute("COMMIT").await.unwrap();
        assert_eq!(behind.await.unwrap(), 1);
        let sql = "SELECT tenant FROM pool_slow WHERE n = 1";
        let row = other.query_one(sql, &[]).await.unwrap();
        // A setting that a session has had is empty after its reset.
        assert_eq!(row.get::<Option<&str>>(0).unwrap(), Some(""));
        let sql = "SELECT current_setting('statement_timeout')";
        let row = pool.query_one(sql, &[]).await.unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "1s");
        assert_eq!(pool.stats().opened, 1);
    });
}

#[test]
fn an_unused_connection_from_get_is_not_reset() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.query_one("SELECT 1", &[]).await.unwrap();
        drop(pool.get().await.unwrap());
        // Nothing queued for it.
        assert_eq!(pool.stats().in_flight, 0);
    });
}

#[test]
fn shared_methods_refuse_statements_that_change_the_session() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.batch_execute("DROP TABLE IF EXISTS pool_copy; CREATE TABLE pool_copy (a int)")
            .await
            .unwrap();
        for sql in [
            "SET search_path = x",
            "SET ROLE nobody",
            "set session authorization nobody",
            "RESET ALL",
            "DISCARD ALL",
            "LISTEN x",
            "PREPARE p AS SELECT 1",
            "DEALLOCATE ALL",
            "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
            "CREATE TEMP TABLE t (a int)",
            "COPY pool_copy FROM STDIN",
        ] {
            let e = pool.execute(sql, &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql:?}: {e}");
            assert!(e.to_string().contains("nothing was sent"), "{e}");
            let batch = format!("SELECT 1; {sql}");
            let e = pool.batch_execute(&batch).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{batch:?}: {e}");
        }
        // Transaction-scoped settings are fine, in a batch with its
        // transaction or on their own.
        pool.batch_execute(
            "BEGIN; SET LOCAL work_mem = '8MB'; INSERT INTO pool_copy VALUES (1); COMMIT",
        )
        .await
        .unwrap();
        pool.execute("SET LOCAL work_mem = '8MB'", &[])
            .await
            .unwrap();
        // A COPY in one task never fails another's statement: it is refused
        // before anything is sent.
        let other = giong::spawn({
            let pool = pool.clone();
            async move { pool.query_one("SELECT 1", &[]).await.map(|_| ()) }
        });
        assert!(pool
            .batch_execute("COPY pool_copy FROM STDIN")
            .await
            .is_err());
        other.await.unwrap().unwrap();
        assert_eq!(pool.stats().opened, 1);
    });
}

/// Tasks running shared statements back to back until `stop`, counting them.
fn hammer(pool: &Pool, tasks: usize) -> (Rc<Cell<bool>>, Rc<Cell<u64>>) {
    let stop = Rc::new(Cell::new(false));
    let done = Rc::new(Cell::new(0u64));
    for _ in 0..tasks {
        let (pool, stop, done) = (pool.clone(), stop.clone(), done.clone());
        giong::spawn(async move {
            while !stop.get() {
                pool.query_one("SELECT 1", &[]).await.unwrap();
                done.set(done.get() + 1);
            }
        });
    }
    (stop, done)
}

#[test]
fn get_is_served_while_shared_statements_keep_every_connection_busy() {
    run(|s| async move {
        for size in [1, 2] {
            let pool = Pool::new(s.local(), size).wait_timeout(Duration::from_secs(5));
            let (stop, done) = hammer(&pool, 32);
            sleep(Duration::from_millis(100)).await;
            for _ in 0..5 {
                let started = Instant::now();
                let before = done.get();
                let conn = pool.get().await.unwrap();
                let waited = started.elapsed();
                conn.query_one("SELECT 1", &[]).await.unwrap();
                drop(conn);
                // Before the fix every get() here timed out, while hundreds
                // of thousands of shared statements ran.
                assert!(
                    waited < Duration::from_secs(1),
                    "pool of {size}: waited {waited:?}"
                );
                assert!(
                    done.get() > before || size == 1,
                    "shared statements went on"
                );
                sleep(Duration::from_millis(20)).await;
            }
            stop.set(true);
            assert_eq!(pool.stats().timeouts, 0);
        }
    });
}

#[test]
fn shared_statements_keep_a_connection_while_gets_queue_up() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2).wait_timeout(Duration::from_secs(10));
        let (stop, done) = hammer(&pool, 8);
        sleep(Duration::from_millis(50)).await;
        // More tasks want a connection of their own than the pool has, each
        // holding it a while.
        let order = Rc::new(std::cell::RefCell::new(Vec::new()));
        let gets: Vec<_> = (0..4)
            .map(|i| {
                let (pool, order) = (pool.clone(), order.clone());
                giong::spawn(async move {
                    let conn = pool.get().await.unwrap();
                    order.borrow_mut().push(i);
                    conn.query_one("SELECT pg_sleep(0.1)", &[]).await.unwrap();
                })
            })
            .collect();
        sleep(Duration::from_millis(150)).await;
        let before = done.get();
        sleep(Duration::from_millis(100)).await;
        assert!(
            done.get() > before,
            "shared statements stopped while get() calls waited"
        );
        for g in gets {
            g.await.unwrap();
        }
        // Served in the order they came.
        assert_eq!(*order.borrow(), [0, 1, 2, 3]);
        stop.set(true);
    });
}

#[test]
fn a_cancel_token_stops_working_when_its_connection_goes_back() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let token = {
            let conn = pool.get().await.unwrap();
            let token = conn.cancel_token();
            // While the connection is out, the token works.
            let cancel = giong::spawn({
                let token = token.clone();
                async move {
                    sleep(Duration::from_millis(100)).await;
                    token.cancel().await
                }
            });
            let slow = conn.query("SELECT pg_sleep(5)", &[]).await;
            cancel.await.unwrap().unwrap();
            assert_eq!(slow.unwrap_err().server_code(), Some("57014"));
            token
        };
        // Back in the pool, where another task runs a statement on it.
        let other = giong::spawn({
            let pool = pool.clone();
            async move { pool.query("SELECT pg_sleep(0.3)", &[]).await.map(|_| ()) }
        });
        sleep(Duration::from_millis(100)).await;
        let e = token.cancel().await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert!(e.to_string().contains("gone back to its pool"), "{e}");
        other.await.unwrap().unwrap();
    });
}

#[test]
fn a_connection_goes_back_closed_while_a_cancel_from_its_lease_is_on_its_way() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let pid = |row: giong_postgres::Row| row.get::<i32>(0).unwrap();
        // The cancel must still be on its way when the connection goes back.
        // Its first poll connects, sends the request and reads until the
        // server closes; on a readiness driver a loopback connect and send
        // can finish at once, and the server can read and close before this
        // process looks (#389, under tsan). Then the cancel is over before the
        // lease ends, the connection may rightly be lent again, and the try
        // proves nothing: it runs again, the connection back in the pool.
        for attempt in 1.. {
            let conn = pool.get().await.unwrap();
            let first = pid(conn
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap());
            let token = conn.cancel_token();
            // The cancel passes the check and starts connecting...
            let mut cancel = std::pin::pin!(token.cancel());
            let polled = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(cancel.as_mut(), cx))
            })
            .await;
            if let std::task::Poll::Ready(sent) = polled {
                sent.unwrap();
                drop(conn);
                assert!(
                    attempt < 50,
                    "every cancel finished in its first poll, so none was on its way"
                );
                continue;
            }
            // ...and the connection goes back before the request arrives: the
            // next task must not get that connection.
            drop(conn);
            let next = pool.get().await.unwrap();
            let second = pid(next
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap());
            assert_ne!(
                second, first,
                "a connection a cancel request is on its way to"
            );
            cancel.await.unwrap();
            next.query("SELECT pg_sleep(0.2)", &[]).await.unwrap();
            break;
        }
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
        let (stop, done) = hammer(&pool, 16);
        let pid = |pool: Pool| async move {
            let row = pool
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap();
            row.get::<i32>(0).unwrap()
        };
        let first = pid(pool.clone()).await;
        sleep(Duration::from_millis(600)).await;
        let stats = pool.stats();
        assert!(stats.recycled >= 2, "{stats:?}");
        assert!(stats.connections <= 2, "{stats:?}");
        let before = done.get();
        sleep(Duration::from_millis(50)).await;
        assert!(done.get() > before, "statements go on");
        let mut later = Vec::new();
        for _ in 0..10 {
            later.push(pid(pool.clone()).await);
        }
        assert!(!later.contains(&first), "{first} still in use: {later:?}");
        stop.set(true);
        assert_eq!(pool.stats().timeouts, 0);
    });
}

#[test]
fn a_connection_carries_at_most_1024_statements_at_a_time() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2).wait_timeout(Duration::from_secs(20));
        // One connection holds a lock; the statements of 1500 tasks wait for
        // it on the other.
        let holder = pool.get().await.unwrap();
        holder
            .query_one("SELECT pg_advisory_lock(7)", &[])
            .await
            .unwrap();
        let tasks: Vec<_> = (0..1500)
            .map(|_| {
                let pool = pool.clone();
                giong::spawn(async move {
                    pool.query_one("SELECT pg_advisory_xact_lock_shared(7)", &[])
                        .await
                        .map(|_| ())
                })
            })
            .collect();
        let started = Instant::now();
        while pool.stats().waiting < 1500 - 1024 {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                pool.stats()
            );
            sleep(Duration::from_millis(10)).await;
        }
        let stats = pool.stats();
        assert!(stats.in_flight <= 1024, "{stats:?}");
        // Back to the pool: its reset releases the lock, and everything runs.
        drop(holder);
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(pool.stats().timeouts, 0);
    });
}

/// Tasks waiting for room on a full connection are served in the order they
/// came, also when one between them gives up: it takes no other task's place.
#[test]
fn tasks_waiting_for_room_keep_their_place_when_another_gives_up() {
    run(|s| async move {
        // The lock that the statement on the full connection waits for.
        let other = Client::connect(&s.local()).await.unwrap();
        let lock = "SELECT pg_advisory_lock(1201)";
        other.query_one(lock, &[]).await.unwrap();
        // Room for one, so that no two are sent at the same moment.
        let pool = Pool::new(s.local(), 1)
            .max_pipeline(1)
            .wait_timeout(Duration::from_secs(20));
        let full = giong::spawn({
            let pool = pool.clone();
            async move {
                let sql = "SELECT pg_advisory_xact_lock(1201)";
                pool.query_one(sql, &[]).await.map(drop)
            }
        });
        while pool.stats().in_flight < 1 {
            sleep(Duration::from_millis(1)).await;
        }
        let served = Rc::new(RefCell::new(Vec::new()));
        let (give_up, _) = giong::sync::broadcast::channel::<()>(1);
        let waiting: Vec<_> = (0..12)
            .map(|n| {
                let (pool, served) = (pool.clone(), served.clone());
                let mut gives_up = give_up.subscribe();
                giong::spawn(async move {
                    let query = pool.query_one("SELECT 1", &[]);
                    if n % 3 != 1 {
                        query.await.unwrap();
                        served.borrow_mut().push(n);
                        return;
                    }
                    // Dropped while it waits.
                    let mut query = pin!(query);
                    let mut told = pin!(gives_up.recv());
                    poll_fn(|cx| {
                        assert!(query.as_mut().poll(cx).is_pending(), "{n} was served");
                        told.as_mut().poll(cx).map(drop)
                    })
                    .await;
                })
            })
            .collect();
        while pool.stats().waiting < 12 {
            sleep(Duration::from_millis(1)).await;
        }
        give_up.send(()).unwrap();
        while pool.stats().waiting > 8 {
            sleep(Duration::from_millis(1)).await;
        }
        let unlock = "SELECT pg_advisory_unlock(1201)";
        other.query_one(unlock, &[]).await.unwrap();
        for t in waiting {
            t.await.unwrap();
        }
        assert_eq!(*served.borrow(), [0, 2, 3, 5, 6, 8, 9, 11]);
        assert_eq!(pool.stats().waiting, 0);
        full.await.unwrap().unwrap();
    });
}

/// With a small limit, statements wait in the pool instead of on a slow
/// connection: one that runs into the wait timeout was never sent.
#[test]
fn a_statement_past_the_pipeline_limit_is_not_sent() {
    run(|s| async move {
        const TASKS: usize = 12;
        let mut admin = Client::connect(&s.local()).await.unwrap();
        admin
            .batch_execute(
                "DROP TABLE IF EXISTS pipeline_limit; CREATE TABLE pipeline_limit (id int)",
            )
            .await
            .unwrap();
        for limit in [1, 2, 1024] {
            let pool = Pool::new(s.local(), 2)
                .max_pipeline(limit)
                .wait_timeout(Duration::from_millis(100));
            // Both connections are open before the tasks come, so that a
            // task there is room for has it at once: opening one can take
            // longer than the others wait.
            drop((pool.get().await.unwrap(), pool.get().await.unwrap()));
            assert_eq!(pool.stats().opened, 2);
            // No statement ends before the lock does.
            let lock = admin.transaction().await.unwrap();
            lock.batch_execute("LOCK TABLE pipeline_limit IN SHARE MODE")
                .await
                .unwrap();
            let given_up = Rc::new(Cell::new(0));
            let tasks: Vec<_> = (0..TASKS)
                .map(|_| {
                    let (pool, given_up) = (pool.clone(), given_up.clone());
                    giong::spawn(async move {
                        let sql = "INSERT INTO pipeline_limit VALUES (1)";
                        match pool.execute(sql, &[]).await {
                            Ok(n) => n as usize,
                            Err(e) => {
                                assert_eq!(e.kind(), ErrorKind::PoolTimeout, "{e}");
                                given_up.set(given_up.get() + 1);
                                0
                            }
                        }
                    })
                })
                .collect();
            let sent = TASKS.min(2 * limit);
            let others = async {
                while given_up.get() < TASKS - sent {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            };
            timeout(Duration::from_secs(20), others)
                .await
                .unwrap_or_else(|_| panic!("limit {limit}: {} gave up", given_up.get()));
            lock.commit().await.unwrap();
            let mut done = 0;
            for t in tasks {
                done += t.await.unwrap();
            }
            assert_eq!(done, sent, "limit {limit}");
            let rows: i64 = admin
                .query_one("SELECT count(*) FROM pipeline_limit", &[])
                .await
                .unwrap()
                .get(0)
                .unwrap();
            assert_eq!(rows, done as i64, "limit {limit}");
            admin
                .batch_execute("TRUNCATE pipeline_limit")
                .await
                .unwrap();
        }
    });
}

/// Statements that were sent and given up take room until the server has
/// answered them: what comes then uses another connection, though it was
/// used longer ago, and waits in the pool when there is none.
#[test]
fn a_statement_that_was_given_up_takes_room_until_it_is_answered() {
    run(|s| async move {
        const PID: &str = "SELECT pg_backend_pid()";
        for limit in [1, 2] {
            let pool = Pool::new(s.local(), 2)
                .max_pipeline(limit)
                .wait_timeout(Duration::from_secs(60));
            let (first, last) = (pool.get().await.unwrap(), pool.get().await.unwrap());
            let other: i32 = first.query_one(PID, &[]).await.unwrap().get(0).unwrap();
            last.query_one(PID, &[]).await.unwrap();
            drop(first);
            sleep(Duration::from_millis(2)).await;
            drop(last);

            // Runs for as long as another session holds the lock.
            let lock = format!("SELECT pg_advisory_xact_lock({})", 7100 + limit);
            let locker = Client::connect(&s.local()).await.unwrap();
            locker
                .batch_execute(&format!("BEGIN; {lock}"))
                .await
                .unwrap();
            for given_up in 0..2 * limit {
                let mut query = std::pin::pin!(pool.batch_execute(&lock));
                poll_fn(|cx| {
                    assert!(query.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                if (limit, given_up) == (1, 0) {
                    // On the connection used last, which is full now.
                    for _ in 0..3 {
                        let row = pool.query_one(PID, &[]).await.unwrap();
                        assert_eq!(row.get::<i32>(0).unwrap(), other);
                    }
                }
            }
            until(|| pool.stats().in_flight == 2 * limit).await;
            // `get` takes a connection that may be free in a moment.
            sleep(Duration::from_millis(10)).await;

            // Nothing more is sent, neither for those who wait nor for one
            // that gives up waiting.
            let waiting: Vec<_> = (0..3)
                .map(|_| {
                    let pool = pool.clone();
                    giong::spawn(async move { pool.query_one(PID, &[]).await.map(drop) })
                })
                .collect();
            let take = giong::spawn({
                let pool = pool.clone();
                async move { pool.get().await.map(drop) }
            });
            until(|| pool.stats().waiting == 4).await;
            let query = pool.query_one(PID, &[]);
            assert!(timeout(Duration::from_millis(50), query).await.is_err());
            let stats = pool.stats();
            assert_eq!((stats.in_flight, stats.waiting), (2 * limit, 4));

            // The answers free the connections. Nobody holds them, and the
            // tasks that wait hear of it all the same.
            drop(locker);
            for t in waiting {
                t.await.unwrap().unwrap();
            }
            take.await.unwrap().unwrap();
            assert_eq!(pool.stats().timeouts, 0);
        }
    });
}

/// A task that was called for room and gives up before it takes it passes
/// the call on: nothing else would, with no statement left to end.
#[test]
fn a_task_that_gives_up_when_called_calls_the_next() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1)
            .max_pipeline(1)
            .wait_timeout(Duration::from_secs(60));
        let mut first = Box::pin(pool.execute("SELECT pg_sleep(0.2)", &[]));
        let mut second = Box::pin(pool.execute("SELECT 1", &[]));
        poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let third = giong::spawn({
            let pool = pool.clone();
            async move { pool.execute("SELECT 1", &[]).await }
        });
        first.await.unwrap();
        // Called just now.
        drop(second);
        let third = timeout(Duration::from_secs(20), third).await;
        assert_eq!(third.expect("it was called").unwrap().unwrap(), 1);
    });
}

/// Polls each future once, in order; none may be ready.
async fn wait_in_turn(waiting: &mut [&mut Pending<'_>]) {
    poll_fn(|cx| {
        for f in waiting.iter_mut() {
            assert!(f.as_mut().poll(cx).is_pending());
        }
        Poll::Ready(())
    })
    .await;
}

type Pending<'a> = Pin<Box<dyn Future<Output = Result<u64, giong_postgres::Error>> + 'a>>;

fn select(pool: &Pool) -> Pending<'_> {
    Box::pin(pool.execute("SELECT 1", &[]))
}

fn pause(pool: &Pool) -> Pending<'_> {
    Box::pin(pool.execute("SELECT pg_sleep(0.3)", &[]))
}

/// Between a call for room and the look of the task that was called, the
/// room is free, and another may look first: one that has not waited, or one
/// woken for something else. It is not theirs.
#[test]
fn room_goes_to_the_task_that_was_called_for_it() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1).max_pipeline(1);
        pool.execute("SELECT 1", &[]).await.unwrap();
        let (mut first, mut second, mut third) = (pause(&pool), select(&pool), select(&pool));
        wait_in_turn(&mut [&mut first, &mut second, &mut third]).await;
        first.await.unwrap();
        let mut newcomer = select(&pool);
        wait_in_turn(&mut [&mut newcomer, &mut third]).await;
        assert_eq!(pool.stats().in_flight, 0);
        wait_in_turn(&mut [&mut second]).await;
        assert_eq!((pool.stats().in_flight, pool.stats().waiting), (1, 2));
        for f in [second, third, newcomer] {
            assert_eq!(f.await.unwrap(), 1);
        }
    });
}

/// Statements whose tasks gave up still run on the server, so they count.
/// When they are all answered there is room for several at once: as many are
/// called, not one after the other.
#[test]
fn statements_given_up_take_room_until_they_are_answered() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1).max_pipeline(4);
        pool.execute("SELECT 1", &[]).await.unwrap();
        pause(&pool).await.unwrap();
        let mut given_up = [pause(&pool), pause(&pool), pause(&pool), pause(&pool)];
        for f in &mut given_up {
            wait_in_turn(&mut [f]).await;
        }
        drop(given_up);
        let (mut a, mut b) = (select(&pool), select(&pool));
        let (mut c, mut d) = (select(&pool), select(&pool));
        wait_in_turn(&mut [&mut a, &mut b, &mut c, &mut d]).await;
        assert_eq!((pool.stats().in_flight, pool.stats().waiting), (4, 4));
        while pool.stats().in_flight > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        wait_in_turn(&mut [&mut a]).await;
        // The last one looks before the two ahead of it.
        wait_in_turn(&mut [&mut d]).await;
        assert_eq!((pool.stats().in_flight, pool.stats().waiting), (2, 2));
        for f in [a, b, c, d] {
            assert_eq!(f.await.unwrap(), 1);
        }
    });
}

/// The answers to statements that were given up are announced to the task
/// that has waited longest. When it gives up too, the next one takes over.
#[test]
fn the_next_task_waits_for_the_answers_nobody_wants() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1)
            .max_pipeline(1)
            .wait_timeout(Duration::from_secs(60));
        // Prepared, so that the one given up has been sent.
        pause(&pool).await.unwrap();
        let (mut given_up, mut first) = (pause(&pool), select(&pool));
        wait_in_turn(&mut [&mut given_up]).await;
        drop(given_up);
        wait_in_turn(&mut [&mut first]).await;
        let next = giong::spawn({
            let pool = pool.clone();
            async move { pool.execute("SELECT 1", &[]).await }
        });
        while pool.stats().waiting < 2 {
            giong::yield_now().await;
        }
        drop(first);
        let next = timeout(Duration::from_secs(20), next).await;
        assert_eq!(next.expect("it was called").unwrap().unwrap(), 1);
    });
}

/// Room for a connection is room as well: while one task opens a connection
/// the next opens another, if the pool may have two more.
#[test]
fn waiting_tasks_open_connections_side_by_side() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 3).max_pipeline(1);
        pool.execute("SELECT 1", &[]).await.unwrap();
        let mut busy = pause(&pool);
        wait_in_turn(&mut [&mut busy]).await;
        let leases = [pool.get().await.unwrap(), pool.get().await.unwrap()];
        for lease in &leases {
            // A broken connection does not come back.
            let end = "SELECT pg_terminate_backend(pg_backend_pid())";
            lease.execute(end, &[]).await.unwrap_err();
        }
        let (mut first, mut second) = (select(&pool), select(&pool));
        wait_in_turn(&mut [&mut first]).await;
        drop(leases);
        wait_in_turn(&mut [&mut second]).await;
        assert_eq!(pool.stats().connecting, 0);
        wait_in_turn(&mut [&mut first, &mut second]).await;
        assert_eq!(pool.stats().connecting, 2);
        for f in [first, second, busy] {
            assert_eq!(f.await.unwrap(), 1);
        }
    });
}

/// A connection past its lifetime takes no more statements. When its last
/// one ends it is closed there and then for a task that waits, which opens
/// a new one: the next round of the pool's own clean-up may be far away.
#[test]
fn a_connection_too_old_makes_way_for_a_waiting_task() {
    run(|s| async move {
        loop {
            let pool = Pool::new(s.local(), 1)
                .max_pipeline(1)
                .max_lifetime(Duration::from_millis(400));
            pool.execute("SELECT 1", &[]).await.unwrap();
            let mut last = Box::pin(pool.execute("SELECT pg_sleep(0.5)", &[]));
            let mut next = Box::pin(pool.execute("SELECT 1", &[]));
            poll_fn(|cx| {
                assert!(last.as_mut().poll(cx).is_pending());
                assert!(next.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            if pool.stats().connecting > 0 {
                // A slow machine: the connection was too old already.
                continue;
            }
            last.await.unwrap();
            let stats = pool.stats();
            assert_eq!((stats.connections, stats.recycled), (0, 1), "{stats:?}");
            assert_eq!(next.await.unwrap(), 1);
            break;
        }
    });
}

/// A connection that comes back calls as many of the waiting statements as it
/// has room for. With a small limit thousands may wait, and if all of them
/// looked each time, they would do little else.
#[test]
fn a_connection_that_comes_back_does_not_wake_all_who_wait() {
    const N: usize = 1000;
    run(|s| async move {
        let pool = Pool::new(s.local(), 2)
            .max_pipeline(1)
            .wait_timeout(Duration::from_secs(60));
        let held = [pool.get().await.unwrap(), pool.get().await.unwrap()];
        let polls = Rc::new(Cell::new(0));
        let waiting: Vec<_> = (0..N)
            .map(|_| {
                let (pool, polls) = (pool.clone(), polls.clone());
                giong::spawn(async move {
                    let mut query = std::pin::pin!(pool.batch_execute("SELECT 1"));
                    poll_fn(|cx| {
                        polls.set(polls.get() + 1);
                        query.as_mut().poll(cx)
                    })
                    .await
                })
            })
            .collect();
        until(|| pool.stats().waiting == N).await;
        drop(held);
        let mut returned = 0;
        while pool.stats().waiting > 0 {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("SELECT 1").await.unwrap();
            returned += 1;
        }
        for t in waiting {
            t.await.unwrap().unwrap();
        }
        // It looks, is called, and gets its answer; now and then somebody
        // else was faster.
        let polls = polls.get();
        assert!(polls < 10 * N, "{polls} polls, {returned} returned");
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
            let pool = Pool::new(s.local(), max).max_pipeline(1);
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
                until(all_took).await;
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

/// Tasks that give up at any moment, beside others and `get`, never leave
/// one waiting for room that is there: whatever a connection from `get` comes
/// back with, and when connections get too old.
#[test]
fn no_task_waits_for_room_that_is_there() {
    // How a task uses the connection that it took.
    async fn use_it(conn: &mut PooledClient, how: u64, busy: Duration) {
        match how {
            0 => sleep(busy).await,
            1 => conn.batch_execute("BEGIN").await.unwrap(),
            2 => {
                let tx = conn.transaction().await.unwrap();
                tx.execute("SELECT 1", &[]).await.unwrap();
            }
            3 => {
                let slow = conn.batch_execute("SELECT pg_sleep(0.004)");
                let _ = timeout(Duration::from_millis(1), slow).await;
            }
            _ => conn.batch_execute("SELECT 1").await.unwrap(),
        }
    }
    run(|s| async move {
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for round in 0..60 {
            let life = Duration::from_millis([30 * 60 * 1000, 40][round / 6 % 2]);
            let pool = Pool::new(s.local(), 1 + round % 3)
                .max_pipeline(1 + round % 2)
                .max_lifetime(life)
                .wait_timeout(Duration::from_secs(20));
            let started = Instant::now();
            let tasks: Vec<_> = (0..40)
                .map(|_| {
                    let (pool, start) = (pool.clone(), Duration::from_millis(below(6)));
                    let (kind, busy, limit) = (below(10), below(4), below(12));
                    let how = below(5);
                    giong::spawn(async move {
                        sleep(start).await;
                        let work = async {
                            if kind % 3 == 0 {
                                let mut conn = pool.get().await?;
                                use_it(&mut conn, how, Duration::from_millis(busy)).await;
                            } else {
                                let secs = busy as f64 / 1000.0;
                                pool.query_one("SELECT pg_sleep($1)", &[&secs]).await?;
                            }
                            Ok::<_, giong_postgres::Error>(())
                        };
                        if kind < 6 {
                            let _ = timeout(Duration::from_millis(limit), work).await;
                        } else {
                            work.await.unwrap();
                        }
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
            assert!(started.elapsed() < Duration::from_secs(15), "round {round}");
            assert_eq!(pool.stats().waiting, 0);
            assert_eq!(pool.stats().timeouts, 0);
        }
    });
}

#[test]
#[should_panic(expected = "room for at least one statement")]
fn a_pipeline_limit_of_none_is_refused() {
    let _ = Pool::new(giong_postgres::Config::new(), 1).max_pipeline(0);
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

/// Runs `n` copies of `SELECT $1::int4 + 1` at once on `pool`, after one
/// that prepares the statement (only prepared statements join a batch).
async fn add_one_at_once(pool: &Pool, n: i32) {
    pool.query_one("SELECT $1::int4 + 1", &[&0i32])
        .await
        .unwrap();
    let tasks: Vec<_> = (0..n)
        .map(|i| {
            let pool = pool.clone();
            giong::spawn(async move {
                let row = pool.query_one("SELECT $1::int4 + 1", &[&i]).await.unwrap();
                row.get::<i32>(0).unwrap()
            })
        })
        .collect();
    for (i, t) in tasks.into_iter().enumerate() {
        assert_eq!(t.await.unwrap(), i as i32 + 1);
    }
}

#[test]
fn batched_reads_return_each_statement_its_own_rows() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 2);
        add_one_at_once(&pool, 500).await;
        // Several rows, and none.
        pool.query("SELECT generate_series(1, 3)", &[])
            .await
            .unwrap();
        let tasks: Vec<_> = (0..50i32)
            .map(|i| {
                let pool = pool.clone();
                giong::spawn(async move {
                    let rows = pool
                        .query("SELECT generate_series(1, $1::int4)", &[&(i % 4)])
                        .await
                        .unwrap();
                    (i, rows.len())
                })
            })
            .collect();
        for t in tasks {
            let (i, n) = t.await.unwrap();
            assert_eq!(n, (i % 4) as usize);
        }
        // Statements of one batch share one transaction, so one `now()`.
        pool.query_one("SELECT now()::text", &[]).await.unwrap();
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let pool = pool.clone();
                giong::spawn(async move {
                    let row = pool.query_one("SELECT now()::text", &[]).await.unwrap();
                    row.get::<String>(0).unwrap()
                })
            })
            .collect();
        let mut times = Vec::new();
        for t in tasks {
            times.push(t.await.unwrap());
        }
        times.sort();
        times.dedup();
        assert!(
            times.len() < 16,
            "no two statements shared a batch: {times:?}"
        );
        let stats = pool.stats();
        assert_eq!(stats.in_flight, 0, "{stats:?}");
    });
}

#[test]
fn an_error_in_a_batch_fails_only_its_own_statement() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 1);
        pool.query_one("SELECT 1 / $1::int4", &[&1i32])
            .await
            .unwrap();
        for round in 0..20 {
            let tasks: Vec<_> = (0..40i32)
                .map(|i| {
                    let pool = pool.clone();
                    giong::spawn(async move {
                        // Every seventh divides by zero.
                        let d = if (i + round) % 7 == 0 { 0 } else { i + 1 };
                        (d, pool.query_one("SELECT 1 / $1::int4", &[&d]).await)
                    })
                })
                .collect();
            for t in tasks {
                match t.await.unwrap() {
                    (0, r) => {
                        let e = r.unwrap_err();
                        assert_eq!(e.server_code(), Some("22012"), "{e}");
                    }
                    (d, r) => assert_eq!(r.unwrap().get::<i32>(0).unwrap(), 1 / d),
                }
            }
        }
    });
}

#[test]
fn a_select_that_writes_runs_alone_and_its_write_stays() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 1);
        pool.batch_execute(
            "DROP TABLE IF EXISTS batch_writes; CREATE TABLE batch_writes (id int);
             CREATE OR REPLACE FUNCTION batch_write(i int) RETURNS int
             LANGUAGE sql AS 'INSERT INTO batch_writes VALUES (i) RETURNING id'",
        )
        .await
        .unwrap();
        pool.query_one("SELECT $1::int4 + 1", &[&0i32])
            .await
            .unwrap();
        pool.query_one("SELECT batch_write($1)", &[&0i32])
            .await
            .unwrap();
        for round in 1..=5i32 {
            let tasks: Vec<_> = (0..30i32)
                .map(|i| {
                    let pool = pool.clone();
                    giong::spawn(async move {
                        let id = round * 100 + i;
                        if i % 5 == 0 {
                            let row = pool.query_one("SELECT batch_write($1)", &[&id]).await;
                            assert_eq!(row.unwrap().get::<i32>(0).unwrap(), id);
                        } else {
                            let row = pool.query_one("SELECT $1::int4 + 1", &[&id]).await;
                            assert_eq!(row.unwrap().get::<i32>(0).unwrap(), id + 1);
                        }
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
        }
        let row = pool
            .query_one("SELECT count(*)::int4 FROM batch_writes", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<i32>(0).unwrap(), 1 + 5 * 6);
        // A locking read is a write too.
        pool.batch_execute("INSERT INTO batch_writes VALUES (-1)")
            .await
            .unwrap();
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let pool = pool.clone();
                giong::spawn(async move {
                    pool.query_one("SELECT id FROM batch_writes WHERE id = -1 FOR UPDATE", &[])
                        .await
                        .unwrap()
                        .get::<i32>(0)
                        .unwrap()
                })
            })
            .collect();
        for t in tasks {
            assert_eq!(t.await.unwrap(), -1);
        }
        // A batch's 25006 is not a standby's: the connection stays.
        assert_eq!(pool.stats().opened, 1, "{:?}", pool.stats());
    });
}

#[test]
fn batched_reads_see_writes_made_before_them() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 2);
        pool.batch_execute("DROP TABLE IF EXISTS batch_seen; CREATE TABLE batch_seen (id int)")
            .await
            .unwrap();
        pool.query_one("SELECT count(*)::int4 FROM batch_seen", &[])
            .await
            .unwrap();
        for i in 1..=20i32 {
            pool.execute("INSERT INTO batch_seen VALUES ($1)", &[&i])
                .await
                .unwrap();
            let tasks: Vec<_> = (0..10)
                .map(|_| {
                    let pool = pool.clone();
                    giong::spawn(async move {
                        pool.query_one("SELECT count(*)::int4 FROM batch_seen", &[])
                            .await
                            .unwrap()
                            .get::<i32>(0)
                            .unwrap()
                    })
                })
                .collect();
            for t in tasks {
                assert_eq!(t.await.unwrap(), i);
            }
        }
    });
}

#[test]
fn batches_survive_statements_leaving_the_cache() {
    run(|s| async move {
        let config = s.local().batch_reads(true).statement_cache_capacity(2);
        let pool = Pool::new(config, 1);
        for round in 0..10i32 {
            let tasks: Vec<_> = (0..60i32)
                .map(|i| {
                    let pool = pool.clone();
                    giong::spawn(async move {
                        // Five statements take turns in a cache of two.
                        let sql = format!("SELECT $1::int4 + {}", (i + round) % 5);
                        let row = pool.query_one(&sql, &[&i]).await.unwrap();
                        assert_eq!(row.get::<i32>(0).unwrap(), i + (i + round) % 5);
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
        }
        assert_eq!(pool.stats().in_flight, 0);
    });
}

/// Runs `a` and `b` on `pool` from two tasks started in the same tick, so
/// that both are written together: in one batch, with batches on.
async fn together(
    pool: &Pool,
    a: (&'static str, i32),
    b: (&'static str, i32),
) -> [Result<Vec<giong_postgres::Row>, giong_postgres::Error>; 2] {
    let run = |(sql, arg): (&'static str, i32)| {
        let pool = pool.clone();
        giong::spawn(async move { pool.query(sql, &[&arg]).await })
    };
    let (ta, tb) = (run(a), run(b));
    [ta.await.unwrap(), tb.await.unwrap()]
}

#[test]
fn an_error_at_a_batch_commit_fails_only_its_statement() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 1);
        pool.batch_execute(
            "CREATE OR REPLACE FUNCTION batch_commit_setup() RETURNS int LANGUAGE plpgsql AS $$
             BEGIN
               CREATE TEMP TABLE IF NOT EXISTS batch_commit
                 (x int UNIQUE DEFERRABLE INITIALLY DEFERRED);
               RETURN 0;
             END $$;
             CREATE OR REPLACE FUNCTION batch_commit_dup(i int) RETURNS int LANGUAGE plpgsql AS
               'BEGIN INSERT INTO batch_commit VALUES (i), (i); RETURN i; END'",
        )
        .await
        .unwrap();
        // Not batched (`execute`), and on the pool's one connection, whose
        // session the temporary table belongs to.
        pool.execute("SELECT batch_commit_setup()", &[])
            .await
            .unwrap();
        for round in 0..20 {
            let tasks: Vec<_> = (0..20i32)
                .map(|i| {
                    let pool = pool.clone();
                    giong::spawn(async move {
                        if i == round % 20 {
                            // Its two rows break the deferred constraint at
                            // the commit, after the statement ran.
                            let e = pool
                                .query("SELECT batch_commit_dup($1)", &[&i])
                                .await
                                .unwrap_err();
                            assert_eq!(e.server_code(), Some("23505"), "{e}");
                        } else {
                            let row = pool.query_one("SELECT $1::int4 + 1", &[&i]).await;
                            assert_eq!(row.unwrap().get::<i32>(0).unwrap(), i + 1);
                        }
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
        }
        let row = pool
            .query_one("SELECT $1::int4 + 1", &[&41i32])
            .await
            .unwrap();
        assert_eq!(row.get::<i32>(0).unwrap(), 42);
        let stats = pool.stats();
        assert_eq!((stats.in_flight, stats.opened), (0, 1), "{stats:?}");
    });
}

#[test]
fn statements_before_a_failure_in_their_batch_run_again() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 1);
        pool.batch_execute(
            "CREATE OR REPLACE FUNCTION batch_again_setup() RETURNS int LANGUAGE plpgsql AS $$
             BEGIN
               CREATE TEMP TABLE IF NOT EXISTS batch_again (x int);
               RETURN 0;
             END $$;
             CREATE OR REPLACE FUNCTION batch_again_add(i int) RETURNS int LANGUAGE plpgsql AS
               'BEGIN INSERT INTO batch_again VALUES (i); RETURN i; END'",
        )
        .await
        .unwrap();
        pool.execute("SELECT batch_again_setup()", &[])
            .await
            .unwrap();
        // Temporary tables can be written in a read-only transaction, so
        // the insert runs in the batch, which the division by zero after it
        // rolls back.
        for i in 0..10 {
            let [added, failed] = together(
                &pool,
                ("SELECT batch_again_add($1)", i),
                ("SELECT 1 / $1::int4", 0),
            )
            .await;
            assert_eq!(added.unwrap()[0].get::<i32>(0).unwrap(), i);
            assert_eq!(failed.unwrap_err().server_code(), Some("22012"));
        }
        let row = pool
            .query_one("SELECT count(*)::int4 FROM batch_again", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<i32>(0).unwrap(), 10, "each insert stayed, once");
    });
}

#[test]
fn transaction_local_settings_stay_with_their_statement_unless_hidden() {
    run(|s| async move {
        // A setting made with `set_config(.., true)` lasts until the end of
        // the transaction. A statement that calls it runs alone, so the
        // setting reaches no other statement; a call inside a function is
        // not seen and reaches the rest of its batch, as `Config::batch_reads`
        // warns.
        const SET: &str = "SELECT set_config('giong.tenant', $1::int4::text, true)";
        const HIDDEN: &str = "SELECT giong_set_tenant($1::int4)";
        const GET: &str =
            "SELECT coalesce(current_setting('giong.tenant', true), '') || $1::int4::text";
        for batch in [false, true] {
            let pool = Pool::new(s.local().batch_reads(batch), 1);
            pool.get()
                .await
                .unwrap()
                .batch_execute(
                    "CREATE OR REPLACE FUNCTION giong_set_tenant(i int4) RETURNS text \
                     LANGUAGE plpgsql AS $$ BEGIN \
                     RETURN set_config('giong.tenant', i::text, true); END $$",
                )
                .await
                .unwrap();
            // Prepared, so that each may join a batch.
            for sql in [SET, HIDDEN, GET] {
                pool.query(sql, &[&0i32]).await.unwrap();
            }
            for i in 1..=5 {
                let [_, seen] = together(&pool, (SET, i), (GET, 0)).await;
                let seen: String = seen.unwrap()[0].get::<&str>(0).unwrap().to_owned();
                assert_eq!(seen, "0", "no setting from another statement");

                let [_, seen] = together(&pool, (HIDDEN, i), (GET, 0)).await;
                let seen: String = seen.unwrap()[0].get::<&str>(0).unwrap().to_owned();
                if batch {
                    assert_eq!(seen, format!("{i}0"), "the hidden call's setting");
                } else {
                    assert_eq!(seen, "0", "no setting from another statement");
                }
            }
        }
    });
}

#[test]
fn the_read_only_guard_is_prepared_again_after_a_deallocate() {
    run(|s| async move {
        let pool = Pool::new(s.local().batch_reads(true), 1);
        const NOW: &str = "SELECT now()::text || $1::int4::text";
        pool.query(NOW, &[&0i32]).await.unwrap();
        let shared = |[a, b]: [Result<Vec<giong_postgres::Row>, giong_postgres::Error>; 2]| {
            let a: String = a.unwrap()[0].get::<&str>(0).unwrap().to_owned();
            let b: String = b.unwrap()[0].get::<&str>(0).unwrap().to_owned();
            a[..a.len() - 1] == b[..b.len() - 1]
        };
        assert!(
            shared(together(&pool, (NOW, 1), (NOW, 2)).await),
            "one batch"
        );
        {
            let conn = pool.get().await.unwrap();
            conn.batch_execute("DEALLOCATE \"__giong_read_only\"")
                .await
                .unwrap();
        }
        // The guard fails (26000): both are sent again alone.
        let [a, b] = together(&pool, (NOW, 1), (NOW, 2)).await;
        a.unwrap();
        b.unwrap();
        // Then the guard is prepared again, and batches work as before.
        assert!(
            shared(together(&pool, (NOW, 1), (NOW, 2)).await),
            "one batch again"
        );
        assert_eq!(pool.stats().opened, 1);
    });
}

/// Statements of a batch hold the locks they take until the batch ends, so
/// two batches taking two locks in opposite orders could deadlock where the
/// same statements one by one never do: a statement of a batch gives up a
/// lock wait within 50 ms and runs again alone.
#[test]
fn batches_taking_locks_in_opposite_orders_do_not_deadlock() {
    for batch in [false, true] {
        run(move |s| async move {
            let a = Pool::new(s.local().batch_reads(batch), 1);
            let b = Pool::new(s.local().batch_reads(batch), 1);
            let slow = "SELECT 1::int4 FROM pg_advisory_xact_lock($1::int8), pg_sleep(0.3)";
            let fast = "SELECT 2::int4 FROM pg_advisory_xact_lock($1::int8)";
            for pool in [&a, &b] {
                pool.query_one(slow, &[&100i64]).await.unwrap();
                pool.query_one(fast, &[&100i64]).await.unwrap();
            }
            let mut tasks = Vec::new();
            for (pool, first, second) in [(&a, 1i64, 2i64), (&b, 2, 1)] {
                let p = pool.clone();
                tasks.push(giong::spawn(
                    async move { p.query_one(slow, &[&first]).await },
                ));
                let p = pool.clone();
                tasks.push(giong::spawn(
                    async move { p.query_one(fast, &[&second]).await },
                ));
            }
            for t in tasks {
                if let Err(e) = t.await.unwrap() {
                    panic!("batch_reads({batch}): {e}");
                }
            }
        });
    }
}

/// A migration that locks two tables while a batch reads both: without the
/// cap on the batch's lock waits, the two deadlock and the server rolls the
/// migration back.
#[test]
fn a_migration_locking_two_tables_is_not_rolled_back_by_a_batch() {
    for batch in [false, true] {
        run(move |s| async move {
            let pool = Pool::new(s.local().batch_reads(batch), 2);
            pool.batch_execute(
                "DROP TABLE IF EXISTS ta, tb; CREATE TABLE ta (x int); CREATE TABLE tb (x int)",
            )
            .await
            .unwrap();
            let s1 = "SELECT count(*)::int4 FROM ta, pg_sleep(0.3)";
            let s2 = "SELECT count(*)::int4 FROM tb";
            let reads = Pool::new(s.local().batch_reads(batch), 1);
            reads.query_one(s1, &[]).await.unwrap();
            reads.query_one(s2, &[]).await.unwrap();
            let r = reads.clone();
            let t1 = giong::spawn(async move { r.query_one(s1, &[]).await.map(|_| ()) });
            let r = reads.clone();
            let t2 = giong::spawn(async move { r.query_one(s2, &[]).await.map(|_| ()) });
            let migrate = giong::spawn({
                let pool = pool.clone();
                async move {
                    giong::time::sleep(std::time::Duration::from_millis(100)).await;
                    let c = pool.get().await.unwrap();
                    c.batch_execute("BEGIN; LOCK tb; SELECT pg_sleep(0.05); LOCK ta; COMMIT")
                        .await
                }
            });
            t1.await.unwrap().unwrap();
            t2.await.unwrap().unwrap();
            if let Err(e) = migrate.await.unwrap() {
                panic!("batch_reads({batch}): the migration failed: {e}");
            }
        });
    }
}

/// A local port that refuses connections, bound to the socket returned with
/// it. A port only let go would be handed to the next test that binds one,
/// and its server would answer. On macOS it is let go all the same: there a
/// bound socket that does not listen drops the connect and refuses nothing.
pub(crate) fn closed_port() -> (Option<socket2::Socket>, u16) {
    use socket2::{Domain, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    sock.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let port = sock.local_addr().unwrap().as_socket().unwrap().port();
    ((!cfg!(target_os = "macos")).then_some(sock), port)
}

/// From here on the port of [`closed_port`] takes connections, as many as
/// `backlog` before the first is accepted.
fn open_port(closed: Option<socket2::Socket>, port: u16, backlog: i32) -> socket2::Socket {
    use socket2::{Domain, Socket, Type};
    let sock = closed.unwrap_or_else(|| {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        sock.set_reuse_address(true).unwrap();
        sock.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], port)).into())
            .unwrap();
        sock
    });
    sock.listen(backlog).unwrap();
    sock
}

#[test]
fn tasks_waiting_while_the_server_is_down_share_one_connect_attempt() {
    run(|s| async move {
        let (_closed, port) = closed_port();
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
        let (_closed, port) = closed_port();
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
        // still on Windows, where each attempt also takes 2 s). How many calls
        // fit is up to the machine: a busy one had time for 49.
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

/// A port on which nobody answers yet, and what puts the server on it, for the
/// first so many connections. It takes others too, and is silent.
fn down(server: u16) -> (u16, impl FnOnce(usize)) {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let (socket, port) = closed_port();
    let come_up = move |serves: usize| {
        let listener = TcpListener::from(open_port(socket, port, 128));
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

type Call<'a> = Pin<Box<dyn Future<Output = Result<(), giong_postgres::Error>> + 'a>>;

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
async fn soon(call: Call<'_>) -> Result<(), giong_postgres::Error> {
    let limit = Duration::from_secs(20);
    let began = Instant::now();
    let done = timeout(limit, call).await;
    // At the end of the time it is polled once more, though nobody woke it.
    assert!(began.elapsed() < limit, "held up");
    done.unwrap()
}

/// A pool whose calls would wait for longer than [`soon`].
fn patient(config: giong_postgres::Config, max: usize) -> Pool {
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
            let pool = patient(server.tcp(SCRAM_USER).port(port), max);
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
            let pool = patient(server.tcp(SCRAM_USER).port(port), max);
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
            let _socket = open_port(socket, port, 8);
            let pool = patient(server.tcp(SCRAM_USER).port(port), 1);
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

            let pool = Pool::new(server.tcp(SCRAM_USER), 1);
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
        let pool = Pool::new(server.tcp(SCRAM_USER), 1);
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
        let config = server.tcp(SCRAM_USER).port(port);
        let config = config.connect_timeout(Duration::from_secs(60));
        let pool = |max| Pool::new(config.clone(), max).wait_timeout(Duration::from_millis(50));
        let refused = pool(2);
        refused.query("SELECT 1", &[]).await.unwrap_err();
        // From here on it takes connections, and answers none.
        let _socket = open_port(socket, port, 8);
        let _opens = attempt(&refused, false).await;
        for get in [false, true] {
            let e = call(&refused, get).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PoolTimeout);
            let e = e.to_string();
            let why = "none is open, one is being opened, and the last attempt to open one \
                       failed (GIONG-E3002: cannot connect to 127.0.0.1:";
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
        let pool = Pool::new(server.tcp(SCRAM_USER), 1).wait_timeout(Duration::from_millis(50));
        let _taken = pool.get().await.unwrap();
        let e = pool.query("SELECT 1", &[]).await.unwrap_err().to_string();
        assert!(
            e.contains("all 1 are taken with Pool::get. Raise the pool's max_size"),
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
        let why = "all that are open (1 of 2) are taken with Pool::get, one is being opened. Raise";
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
            let pool = patient(server.tcp(SCRAM_USER), max);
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
        let pool = Pool::new(server.tcp(SCRAM_USER), 1).wait_timeout(Duration::from_millis(20));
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
        let pool = patient(server.tcp(SCRAM_USER), 1);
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

/// A connection of the test's own with the advisory lock `key`: a statement of
/// [`locked`] ends when that closes.
async fn lock(server: &crate::server::Server, key: i64) -> Client {
    let holder = Client::connect(&server.local()).await.unwrap();
    let sql = "SELECT pg_advisory_lock($1)";
    holder.query(sql, &[&key]).await.unwrap();
    holder
}

/// Starts a statement that waits for the lock `key`, and waits until it is sent.
async fn locked(pool: &Pool, key: i64) -> giong::JoinHandle<()> {
    let sent = pool.stats().in_flight + 1;
    let statement = giong::spawn({
        let pool = pool.clone();
        async move {
            let sql = "SELECT pg_advisory_xact_lock_shared($1)";
            pool.query(sql, &[&key]).await.unwrap();
        }
    });
    until(|| pool.stats().in_flight == sent).await;
    statement
}

/// Room for one more statement is the room of the task that waited longest,
/// which alone is woken. Kept without being polled again it held up those behind
/// it, and that came later. So did a task of `get` for which the connection was
/// set aside, and one that waited for the end of a statement given up.
#[test]
fn a_statement_that_is_no_longer_polled_holds_up_nobody() {
    run(|server| async move {
        let cases = [
            (8101, false, false),
            (8102, true, false),
            (8103, false, true),
        ];
        for (key, get, given_up) in cases {
            for later in [false, true] {
                let pool = Pool::new(server.local(), 1).max_pipeline(1);
                let pool = pool.wait_timeout(Duration::from_secs(600));
                let holder = lock(server, key).await;
                let busy = locked(&pool, key).await;
                if given_up {
                    busy.abort();
                }
                let mut kept = [call(&pool, get), call(&pool, false)];
                for call in &mut kept {
                    assert!(waits(call));
                }
                let other = || {
                    let pool = pool.clone();
                    giong::spawn(async move { call(&pool, false).await })
                };
                let mut others = Vec::new();
                if !later {
                    others.push(other());
                    until(|| pool.stats().waiting == 3).await;
                }
                drop(holder);
                until(|| pool.stats().in_flight == 0).await;
                if later {
                    others.push(other());
                }
                for other in others {
                    let other = timeout(Duration::from_secs(20), other).await;
                    let other = other.unwrap_or_else(|_| panic!("held up: {key}, {later}"));
                    other.unwrap().unwrap();
                }
                for call in kept {
                    call.await.unwrap();
                }
                assert_eq!(pool.stats().waiting, 0);
            }
        }
    });
}

/// Who comes behind such a statement looks a few times and then goes on without
/// it. With a task waiting in `get` too it looked until its time was up, and
/// kept the worker busy.
#[test]
fn a_task_behind_one_that_is_no_longer_polled_looks_a_few_times_only() {
    run(|server| async move {
        let pool = Pool::new(server.local(), 2).max_pipeline(2);
        let pool = pool.wait_timeout(Duration::from_secs(600));
        let (long, short) = (lock(server, 8111).await, lock(server, 8112).await);
        // Two on each connection, of which one ends first.
        let mut sent = Vec::new();
        for key in [8111, 8112, 8111, 8111] {
            sent.push(locked(&pool, key).await);
        }
        let get = giong::spawn({
            let pool = pool.clone();
            async move { call(&pool, true).await }
        });
        until(|| pool.stats().waiting == 1).await;
        let mut kept = call(&pool, false);
        assert!(waits(&mut kept));
        drop(short);
        sent.remove(1).await.unwrap();

        let looks = Rc::new(Cell::new(0));
        let other = giong::spawn({
            let (pool, looks) = (pool.clone(), looks.clone());
            async move {
                let mut call = call(&pool, false);
                poll_fn(|cx| {
                    looks.set(looks.get() + 1);
                    call.as_mut().poll(cx)
                })
                .await
            }
        });
        // It has the room, beside the two that wait.
        while looks.get() == 0 || pool.stats().waiting > 2 {
            assert!(looks.get() < 100, "{:?}", pool.stats());
            giong::yield_now().await;
        }
        drop(long);
        for statement in sent {
            statement.await.unwrap();
        }
        other.await.unwrap().unwrap();
        get.await.unwrap().unwrap();
        kept.await.unwrap();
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
        let stuck = timeout(Duration::from_secs(20), stuck)
            .await
            .expect("the connection holds the tenant's task slot");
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

/// Every statement's task waits on the connection that all of them share, and
/// one that has the pool's place gives it on. A waker that an application
/// wrote may panic: that ended the task that reads the connection, and every
/// other statement on it waited for good.
#[test]
fn a_waker_that_panics_holds_up_nobody_else() {
    struct Panics;
    impl std::task::Wake for Panics {
        fn wake(self: std::sync::Arc<Self>) {
            panic!("this waker panics");
        }
    }
    let limit = Duration::from_secs(20);
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        pool.query("SELECT 1", &[]).await.unwrap();
        let waker = std::task::Waker::from(std::sync::Arc::new(Panics));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut broken = Box::pin(pool.query("SELECT 1", &[]));
        assert!(broken.as_mut().poll(&mut cx).is_pending());
        timeout(limit, pool.query("SELECT 1", &[]))
            .await
            .expect("nobody reads the connection")
            .unwrap();
        // What it was to tell of is there.
        broken.await.unwrap();

        // The task that gives a connection back does not get the panic.
        let taken = pool.get().await.unwrap();
        let mut broken = Box::pin(pool.get());
        assert!(broken.as_mut().poll(&mut cx).is_pending());
        drop(taken);
        drop(timeout(limit, broken).await.unwrap().unwrap());
        assert_eq!(pool.stats().opened, 1);
    });
}
