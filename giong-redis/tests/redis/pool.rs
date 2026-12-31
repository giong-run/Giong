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
use giong_redis::{cmd, Client, ErrorKind, Pipeline, Pool, Value};

use crate::{key, run};

#[test]
fn many_tasks_share_a_few_connections() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 2);
        let prefix = key("pool");
        let mut tasks = Vec::new();
        for t in 0..100i64 {
            let pool = pool.clone();
            let k = format!("{prefix}:{t}");
            tasks.push(giong::spawn(async move {
                for i in 1..=20 {
                    assert_eq!(pool.incr(&k, t).await.unwrap(), i * t);
                }
                let (a, b): (i64, i64) = pool
                    .pipeline(
                        &Pipeline::new()
                            .add(cmd("GET").arg(&k))
                            .add(cmd("STRLEN").arg(&k)),
                    )
                    .await
                    .unwrap();
                assert_eq!(a, 20 * t);
                assert_eq!(b, (20 * t).to_string().len() as i64);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let stats = pool.stats();
        assert!(stats.connections <= 2, "{stats:?}");
        assert_eq!(stats.opened as usize, stats.connections);
        assert_eq!(stats.in_flight, 0);
        // Refused before any connection is used.
        let e = pool
            .query::<Value>(&cmd("BLPOP").arg("q").arg(1))
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Command);
    });
}

#[test]
fn a_taken_connection_is_the_task_s_alone_and_comes_back() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1).wait_timeout(Duration::from_millis(200));
        let k = key("taken");
        {
            let mut conn = pool.take().await.unwrap();
            assert_eq!(pool.stats().taken, 1);
            // While it is out, nothing else can be had.
            let e = pool.ping().await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PoolTimeout);
            assert!(e.to_string().contains("all 1 are taken"), "{e}");
            assert_eq!(pool.stats().timeouts, 1);

            let watch = conn.watch(&[&k]).await.unwrap();
            let ran: Option<((),)> = watch
                .exec(&Pipeline::new().add(cmd("SET").arg(&k).arg(1)))
                .await
                .unwrap();
            assert!(ran.is_some());
            let none: Option<Value> = conn
                .query_blocking(&cmd("BLPOP").arg(key("q")).arg(0.05))
                .await
                .unwrap();
            assert_eq!(none, None);
        }
        // Back in the pool, and reused.
        assert_eq!(pool.stats().taken, 0);
        assert_eq!(pool.get::<i64>(&k).await.unwrap(), 1);
        assert_eq!(pool.stats().opened, 1);
    });
}

/// A task that takes a connection again as soon as it gave one back has not
/// waited: a command that has goes first, and so does another such task.
#[test]
fn who_takes_connections_again_and_again_holds_up_nobody() {
    run(|server| async move {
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
            let pool = Pool::new(server.tcp(), max);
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
                        let conn = pool.take().await.unwrap();
                        conn.ping().await.unwrap();
                        taken[i].set(taken[i].get() + 1);
                    }
                }
            };
            let commands = async {
                let looks = async {
                    while !all_took() {
                        giong::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                let looks = giong::time::timeout(Duration::from_secs(20), looks);
                looks.await.unwrap();
                for _ in 0..200 {
                    let before = total();
                    pool.ping().await.unwrap();
                    let takes = total() - before;
                    // The only connection goes to and fro. Of two, one is
                    // always left to the commands, and how often the other
                    // is taken in that time is up to the server.
                    if max == 1 {
                        assert!((1..=2).contains(&takes), "{takes} of {takers} went first");
                    }
                }
            };
            let mut all: Vec<_> = (0..takers).map(|i| Box::pin(take(i))).collect();
            let mut commands = pin!(commands);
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
                commands.as_mut().poll(cx)
            })
            .await;
            for t in tasks {
                t.abort();
            }
        }
    });
}

#[test]
fn a_connection_left_in_a_cancelled_blocking_command_is_closed_not_shared() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1);
        let q = key("cancelled");
        {
            let mut conn = pool.take().await.unwrap();
            let cut = giong::time::timeout(
                Duration::from_millis(50),
                conn.query_blocking::<Value>(&cmd("BLPOP").arg(&q).arg(30)),
            )
            .await;
            assert!(cut.is_err());
        }
        // A new connection answers at once instead of waiting 30 s behind
        // the BLPOP.
        let start = std::time::Instant::now();
        pool.ping().await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(pool.stats().opened, 2);
    });
}

#[test]
fn a_watch_cancelled_before_its_reply_does_not_outlive_it() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1);
        let other = Client::connect(&server.tcp()).await.unwrap();
        let k = key("cancelled-watch");
        other.set(&k, 1).await.unwrap();
        {
            let mut conn = pool.take().await.unwrap();
            let keys = [&k];
            let mut watch = pin!(conn.watch(&keys));
            // WATCH is queued, then the future is dropped before its reply.
            let pending = poll_fn(|cx| Poll::Ready(watch.as_mut().poll(cx).is_pending())).await;
            assert!(pending);
        }
        // Answered after WATCH, on the same connection, now shared.
        pool.ping().await.unwrap();
        other.set(&k, 10).await.unwrap();
        // Another task's transaction on that connection runs.
        let (v,): (i64,) = pool
            .pipeline(&Pipeline::new().add(cmd("INCR").arg(&k)).atomic())
            .await
            .unwrap();
        assert_eq!(v, 11);
        assert_eq!(pool.stats().opened, 1);
    });
}

#[test]
fn a_task_waiting_to_take_hears_when_a_dropped_command_frees_the_connection() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1).wait_timeout(Duration::from_secs(3));
        pool.ping().await.unwrap();
        let waiter = {
            let mut ping = pin!(pool.ping());
            // Sent on the only connection, which is now in use.
            let pending = poll_fn(|cx| Poll::Ready(ping.as_mut().poll(cx).is_pending())).await;
            assert!(pending);
            let waiter = giong::spawn({
                let pool = pool.clone();
                async move {
                    let start = std::time::Instant::now();
                    pool.take().await.map(|_| start.elapsed())
                }
            });
            giong::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(pool.stats().waiting, 1);
            waiter
            // The PING is dropped here, as by a timeout around it: the
            // waiting task looks again.
        };
        let waited = waiter.await.unwrap().unwrap();
        assert!(waited < Duration::from_secs(1), "{waited:?}");
    });
}

#[test]
fn connections_the_server_closed_are_replaced() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1);
        pool.ping().await.unwrap();
        let id: i64 = pool.query(&cmd("CLIENT").arg("ID")).await.unwrap();
        let admin = Client::connect(&server.tcp()).await.unwrap();
        let _: i64 = admin
            .query(&cmd("CLIENT").arg("KILL").arg("ID").arg(id))
            .await
            .unwrap();
        // Noticed as it happens, so the next command gets a new connection.
        giong::time::sleep(Duration::from_millis(50)).await;
        pool.ping().await.unwrap();
        let new_id: i64 = pool.query(&cmd("CLIENT").arg("ID")).await.unwrap();
        assert_ne!(new_id, id);
        assert_eq!(pool.stats().opened, 2);
        let shared = Rc::new(pool);
        assert_eq!(shared.stats().connections, 1);
    });
}

#[test]
fn a_pool_that_cannot_connect_says_why() {
    run(|_server| async move {
        let (_held, port) = crate::server::closed_port();
        let pool = Pool::new(giong_redis::Config::new().host("127.0.0.1").port(port), 2);
        let e = pool.ping().await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Connect);
        assert_eq!(pool.stats().connect_errors, 1);
        assert_eq!(pool.stats().connections, 0);
    });
}

#[test]
fn take_gets_a_connection_while_shared_commands_keep_the_pool_full() {
    // Before connections were set aside for waiting takers, take() waited
    // for a moment with no shared command in flight, which never came
    // under load: PoolTimeout after the whole wait with max_size 1 and 2,
    // while about a million shared GETs ran.
    run(|server| async move {
        for max in [1usize, 2, 3] {
            let pool = Pool::new(server.tcp(), max).wait_timeout(Duration::from_secs(10));
            let k = key("busy");
            pool.set(&k, "x").await.unwrap();
            let stop = Rc::new(std::cell::Cell::new(false));
            let done = Rc::new(std::cell::Cell::new(0u64));
            let mut load = Vec::new();
            for _ in 0..32 {
                let (pool, stop, done, k) = (pool.clone(), stop.clone(), done.clone(), k.clone());
                load.push(giong::spawn(async move {
                    while !stop.get() {
                        let v: String = pool.get(&k).await.unwrap();
                        assert_eq!(v, "x");
                        done.set(done.get() + 1);
                    }
                }));
            }
            giong::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(pool.stats().connections, max);
            // Three takers at once, served in the order they came.
            let order = Rc::new(std::cell::RefCell::new(Vec::new()));
            let mut takers = Vec::new();
            for t in 0..3 {
                let (pool, order) = (pool.clone(), order.clone());
                takers.push(giong::spawn(async move {
                    let start = std::time::Instant::now();
                    let mut conn = pool.take().await.unwrap();
                    let waited = start.elapsed();
                    order.borrow_mut().push(t);
                    let none: Option<Value> = conn
                        .query_blocking(&cmd("BLPOP").arg(key("never")).arg(0.02))
                        .await
                        .unwrap();
                    assert_eq!(none, None);
                    waited
                }));
                // Each waits in take() before the next comes.
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            let before = done.get();
            for t in takers {
                let waited = t.await.unwrap();
                assert!(
                    waited < Duration::from_secs(5),
                    "max_size {max}: {waited:?}"
                );
            }
            assert_eq!(*order.borrow(), [0, 1, 2], "max_size {max}");
            if max > 1 {
                // Shared commands kept a connection meanwhile.
                assert!(
                    done.get() > before,
                    "max_size {max}: shared commands stalled"
                );
            }
            stop.set(true);
            for t in load {
                t.await.unwrap();
            }
            let stats = pool.stats();
            assert_eq!(stats.taken, 0, "{stats:?}");
            assert_eq!(stats.connections, max, "{stats:?}");
            assert_eq!(stats.timeouts, 0, "{stats:?}");
            // Nothing is left set aside: every connection carries shared
            // commands again.
            let mut ids = std::collections::HashSet::new();
            for _ in 0..200 {
                let tasks: Vec<_> = (0..8)
                    .map(|_| {
                        let pool = pool.clone();
                        giong::spawn(async move {
                            pool.query::<i64>(&cmd("CLIENT").arg("ID")).await.unwrap()
                        })
                    })
                    .collect();
                for t in tasks {
                    ids.insert(t.await.unwrap());
                }
            }
            assert_eq!(ids.len(), max, "max_size {max}");
        }
    });
}

#[test]
fn a_taker_that_gives_up_leaves_no_connection_set_aside() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1).wait_timeout(Duration::from_secs(5));
        pool.ping().await.unwrap();
        // A shared command holds the only connection while a task waits to
        // take it, then the waiting task gives up.
        let blocker = giong::spawn({
            let pool = pool.clone();
            async move {
                let _: Value = pool
                    .query(&cmd("DEBUG").arg("SLEEP").arg(0.3))
                    .await
                    .unwrap();
            }
        });
        giong::time::sleep(Duration::from_millis(20)).await;
        let gave_up = giong::time::timeout(Duration::from_millis(50), pool.take()).await;
        assert!(gave_up.is_err());
        // Shared commands are not held up behind a connection set aside for
        // nobody.
        let start = std::time::Instant::now();
        pool.ping().await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
        blocker.await.unwrap();
        assert_eq!(pool.stats().waiting, 0);
        assert_eq!(pool.stats().opened, 1);
    });
}

#[test]
fn a_wait_timeout_too_long_for_the_clock_means_no_limit() {
    // `Instant::now() + Duration::MAX` panicked on every command.
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1).wait_timeout(Duration::MAX);
        pool.ping().await.unwrap();
        let conn = pool.take().await.unwrap();
        let waiter = giong::spawn({
            let pool = pool.clone();
            async move { pool.ping().await }
        });
        giong::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pool.stats().waiting, 1);
        drop(conn);
        waiter.await.unwrap().unwrap();
    });
}

#[test]
fn a_connection_to_a_server_that_became_a_replica_is_replaced() {
    // After a failover the old primary keeps its connections open and
    // answers every write with READONLY; before, the pool kept using them
    // until they dropped for some other reason.
    run(|_server| async move {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let fake = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = fake.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        {
            let (accepted, closed) = (accepted.clone(), closed.clone());
            std::thread::spawn(move || {
                for s in fake.incoming() {
                    let mut s = s.unwrap();
                    let n = accepted.fetch_add(1, Ordering::SeqCst);
                    let closed = closed.clone();
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 4096];
                        let mut seen = Vec::new();
                        let mut answered = 0;
                        loop {
                            let got = s.read(&mut buf).unwrap_or(0);
                            if got == 0 {
                                closed.fetch_add(1, Ordering::SeqCst);
                                return;
                            }
                            seen.extend_from_slice(&buf[..got]);
                            // One command per `*`, as the client sends them.
                            let cmds: Vec<&[u8]> = seen.split(|&b| b == b'*').skip(1).collect();
                            for c in &cmds[answered..] {
                                if !c.ends_with(b"\r\n") || c.split(|&b| b == b'\n').count() < 3 {
                                    break;
                                }
                                let reply: &[u8] = if c.windows(5).any(|w| w == b"HELLO") {
                                    b"%1\r\n$7\r\nversion\r\n$5\r\n7.0.0\r\n"
                                } else if c.windows(3).any(|w| w == b"SET") && n == 0 {
                                    b"-READONLY You can't write against a read only replica.\r\n"
                                } else if c.windows(3).any(|w| w == b"SET") {
                                    b"+OK\r\n"
                                } else {
                                    b"+PONG\r\n"
                                };
                                s.write_all(reply).unwrap();
                                answered += 1;
                            }
                        }
                    });
                }
            });
        }
        let pool = Pool::new(giong_redis::Config::new().host("127.0.0.1").port(port), 1);
        pool.ping().await.unwrap();
        let e = pool.set("k", "v").await.unwrap_err();
        assert_eq!(e.server_code(), Some("READONLY"));
        assert!(e.is_transient());
        assert!(e.to_string().contains("failover"), "{e}");
        // The next command goes to a new connection, which accepts writes.
        pool.set("k", "v").await.unwrap();
        assert_eq!(pool.stats().opened, 2);
        assert_eq!(pool.stats().connections, 1);
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        // The old one is closed.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while closed.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the old connection stayed open"
            );
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    });
}

#[test]
fn idle_connections_are_closed() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 3).idle_timeout(Duration::from_millis(200));
        // A burst opens all three.
        let mut conns = Vec::new();
        for _ in 0..3 {
            conns.push(pool.take().await.unwrap());
        }
        for conn in &conns {
            let _: Value = conn.query(&cmd("PING")).await.unwrap();
        }
        drop(conns);
        assert_eq!(pool.stats().connections, 3);
        let started = giong::time::Instant::now();
        while pool.stats().connections > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                pool.stats()
            );
            giong::time::sleep(Duration::from_millis(20)).await;
        }
        let stats = pool.stats();
        assert_eq!(stats.recycled, stats.opened);
        // And opened again when needed.
        let _: Value = pool.query(&cmd("PING")).await.unwrap();
        assert_eq!(pool.stats().connections, 1);
    });
}

#[test]
fn a_shared_connection_in_use_is_not_idle() {
    run(|server| async move {
        // Commands every 20 ms against an idle timeout of a second: wide
        // enough for ThreadSanitizer on a busy CI runner, where 300 ms
        // without a command happened.
        let pool = Pool::new(server.tcp(), 1).idle_timeout(Duration::from_secs(1));
        let started = giong::time::Instant::now();
        while started.elapsed() < Duration::from_millis(2500) {
            let _: Value = pool.query(&cmd("PING")).await.unwrap();
            giong::time::sleep(Duration::from_millis(20)).await;
        }
        let stats = pool.stats();
        assert_eq!((stats.opened, stats.recycled), (1, 0), "{stats:?}");
    });
}

#[test]
fn old_connections_are_replaced_even_under_load() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 2).max_lifetime(Duration::from_millis(200));
        let stop = Rc::new(std::cell::Cell::new(false));
        let done = Rc::new(std::cell::Cell::new(0u64));
        for _ in 0..16 {
            let (pool, stop, done) = (pool.clone(), stop.clone(), done.clone());
            giong::spawn(async move {
                while !stop.get() {
                    let _: Value = pool.query(&cmd("PING")).await.unwrap();
                    done.set(done.get() + 1);
                }
            });
        }
        let id =
            |pool: Pool| async move { pool.query::<i64>(&cmd("CLIENT").arg("ID")).await.unwrap() };
        let first = id(pool.clone()).await;
        giong::time::sleep(Duration::from_millis(1000)).await;
        let stats = pool.stats();
        assert!(stats.recycled >= 2, "{stats:?}");
        assert!(stats.connections <= 2, "{stats:?}");
        let before = done.get();
        giong::time::sleep(Duration::from_millis(50)).await;
        assert!(done.get() > before, "commands go on");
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
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1).max_lifetime(Duration::from_millis(100));
        let conn = pool.take().await.unwrap();
        let first: i64 = conn.query(&cmd("CLIENT").arg("ID")).await.unwrap();
        giong::time::sleep(Duration::from_millis(150)).await;
        // Still usable while taken: the lifetime never cuts a task off.
        let _: Value = conn.query(&cmd("PING")).await.unwrap();
        drop(conn);
        let stats = pool.stats();
        assert_eq!((stats.connections, stats.recycled), (0, 1), "{stats:?}");
        let id: i64 = pool.query(&cmd("CLIENT").arg("ID")).await.unwrap();
        assert_ne!(id, first);
    });
}

#[test]
fn timeouts_too_long_for_the_clock_mean_no_limit() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1)
            .idle_timeout(Duration::MAX)
            .max_lifetime(Duration::MAX);
        let _: Value = pool.query(&cmd("PING")).await.unwrap();
        drop(pool.take().await.unwrap());
        let _: Value = pool.query(&cmd("PING")).await.unwrap();
        assert_eq!(pool.stats().opened, 1);
    });
}

#[test]
fn tasks_waiting_while_the_server_is_down_share_one_connect_attempt() {
    use std::cell::Cell;
    run(|s| async move {
        let (_held, port) = crate::server::closed_port();
        let pool = Pool::new(s.tcp().port(port), 4);
        let calls = Rc::new(Cell::new(0u64));
        let end = giong::time::Instant::now() + Duration::from_millis(300);
        let tasks: Vec<_> = (0..64)
            .map(|_| {
                let (pool, calls) = (pool.clone(), calls.clone());
                giong::spawn(async move {
                    while giong::time::Instant::now() < end {
                        let e = pool.query::<Value>(&cmd("PING")).await.unwrap_err();
                        // The server's own refusal, never a pool timeout.
                        assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
                        calls.set(calls.get() + 1);
                        giong::time::sleep(Duration::from_millis(1)).await;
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
        let pool = Pool::new(s.tcp(), 4);
        let _: Value = pool.query(&cmd("PING")).await.unwrap();
    });
}

#[test]
fn a_pool_whose_server_stays_down_spaces_its_connect_attempts() {
    run(|s| async move {
        let (_held, port) = crate::server::closed_port();
        let pool = Pool::new(s.tcp().port(port), 4);
        let mut calls = 0u64;
        // Windows tries a refused connect twice more, half a second apart:
        // each attempt there takes about 2 s, so the window is longer.
        let window = Duration::from_millis(if cfg!(windows) { 7_000 } else { 400 });
        let end = giong::time::Instant::now() + window;
        // One task calling over and over, as a request handler does.
        while giong::time::Instant::now() < end {
            let e = pool.query::<Value>(&cmd("PING")).await.unwrap_err();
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
        pool.query::<Value>(&cmd("PING")).await.unwrap_err();
        pool.query::<Value>(&cmd("PING")).await.unwrap_err();
        assert_eq!(pool.stats().connect_errors, attempts + 1);
    });
}

/// A port on which nobody answers yet, and what puts the server on it, for the
/// first so many connections. It takes others too, and is silent.
fn down(server: u16) -> (u16, impl FnOnce(usize)) {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let (socket, port) = crate::server::closed_port();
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

type Call<'a> = Pin<Box<dyn Future<Output = Result<(), giong_redis::Error>> + 'a>>;

/// A command, or a connection taken and given back.
fn call(pool: &Pool, take: bool) -> Call<'_> {
    Box::pin(async move {
        if take {
            pool.take().await.map(drop)
        } else {
            pool.ping().await
        }
    })
}

/// How `call` ends, soon as nothing holds it up.
async fn soon(call: Call<'_>) -> Result<(), giong_redis::Error> {
    let limit = Duration::from_secs(20);
    let began = Instant::now();
    let done = timeout(limit, call).await;
    // At the end of the time it is polled once more, though nobody woke it.
    assert!(began.elapsed() < limit, "held up");
    done.unwrap()
}

/// A pool whose calls would wait for longer than [`soon`].
fn patient(config: giong_redis::Config, max: usize) -> Pool {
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
async fn attempt(pool: &Pool, take: bool) -> Call<'_> {
    loop {
        let mut opens = call(pool, take);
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
        for (max, take) in [(1, false), (1, true), (4, false), (4, true)] {
            let (port, come_up) = down(server.port);
            let pool = patient(server.tcp().port(port), max);
            pool.ping().await.unwrap_err();
            come_up(usize::MAX);
            let kept = attempt(&pool, take).await;
            for take in [true, false, true] {
                let other = soon(call(&pool, take)).await;
                other.unwrap_or_else(|e| panic!("{max}, {take}: {e}"));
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
        for (max, take) in [(1, false), (1, true), (4, false), (4, true)] {
            let (port, come_up) = down(server.port);
            let pool = patient(server.tcp().port(port), max);
            pool.ping().await.unwrap_err();
            let fails = attempt(&pool, take).await;
            let mut kept = call(&pool, take);
            assert!(waits(&mut kept));
            fails.await.unwrap_err();
            come_up(usize::MAX);
            let other = loop {
                match soon(call(&pool, take)).await {
                    // The pause before the next attempt.
                    Err(e) if e.kind() == ErrorKind::Connect => {
                        sleep(Duration::from_millis(1)).await
                    }
                    other => break other,
                }
            };
            other.unwrap_or_else(|e| panic!("{max}, {take}: {e}"));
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
        for take in [false, true] {
            // Takes connections, and answers none.
            let (socket, port) = crate::server::closed_port();
            socket.listen(8).unwrap();
            let pool = patient(server.tcp().port(port), 1);
            drop(attempt(&pool, take).await);
            let stats = pool.stats();
            assert_eq!((stats.connecting, stats.waiting), (0, 0), "{stats:?}");
            // One that waits for it makes an attempt of its own.
            let gives_up = attempt(&pool, take).await;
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

            let pool = Pool::new(server.tcp(), 1);
            let gives_up = attempt(&pool, take).await;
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
            call(&pool, take).await.unwrap();
            assert_eq!(pool.stats().opened, 1);
        }
    });
}

/// Who had a connection opened is the first to have it, also when others wait.
#[test]
fn a_connection_is_first_for_the_task_it_was_opened_for() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1);
        let order = Rc::new(RefCell::new(Vec::new()));
        // Both look before the connection is there.
        let takes = giong::spawn({
            let (pool, order) = (pool.clone(), order.clone());
            async move {
                let _taken = pool.take().await.unwrap();
                order.borrow_mut().push("taken");
            }
        });
        let command = giong::spawn({
            let (pool, order) = (pool.clone(), order.clone());
            async move {
                pool.ping().await.unwrap();
                order.borrow_mut().push("command");
            }
        });
        takes.await.unwrap();
        command.await.unwrap();
        assert_eq!(*order.borrow(), ["taken", "command"]);
    });
}

/// With no connection open, the server is what a task waits for in vain. The
/// error said that all were taken, and to raise the maximum.
#[test]
fn a_wait_for_a_server_that_does_not_answer_says_so() {
    run(|server| async move {
        let (socket, port) = crate::server::closed_port();
        let config = server.tcp().port(port);
        let config = config.connect_timeout(Duration::from_secs(60));
        let pool = |max| Pool::new(config.clone(), max).wait_timeout(Duration::from_millis(50));
        let refused = pool(2);
        refused.ping().await.unwrap_err();
        // From here on it takes connections, and answers none.
        socket.listen(8).unwrap();
        let _opens = attempt(&refused, false).await;
        for take in [false, true] {
            let e = call(&refused, take).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PoolTimeout);
            let e = e.to_string();
            let why = "none is open, one is being opened, and the last attempt to open one \
                       failed (GIONG-E3202: cannot connect to 127.0.0.1:";
            assert!(e.contains(why) && !e.contains("taken"), "{e}");
        }

        let silent = pool(2);
        let mut opens = [call(&silent, false), call(&silent, true)];
        for call in &mut opens {
            assert!(waits(call));
        }
        let e = silent.ping().await.unwrap_err().to_string();
        let why = "none is open, 2 are being opened. Check that the server is up";
        assert!(e.contains(why) && !e.contains("taken"), "{e}");

        // Those that are open are taken, where there are any.
        let pool = Pool::new(server.tcp(), 1).wait_timeout(Duration::from_millis(50));
        let _taken = pool.take().await.unwrap();
        let e = pool.ping().await.unwrap_err().to_string();
        assert!(
            e.contains("all 1 are taken. Raise the pool's max_size"),
            "{e}"
        );
        // With one that is being opened, the pool has as many as it may.
        let (port, come_up) = down(server.port);
        come_up(1);
        let pool = Pool::new(config.port(port), 2).wait_timeout(Duration::from_millis(50));
        let _taken = pool.take().await.unwrap();
        let mut opens = call(&pool, false);
        assert!(waits(&mut opens));
        let e = pool.ping().await.unwrap_err().to_string();
        let why = "all that are open (1 of 2) are taken, one is being opened. Raise";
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
            let pool = patient(server.tcp(), max);
            let mut taken = Vec::new();
            for _ in 0..max {
                taken.push(pool.take().await.unwrap());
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
            for take in [false, true, false, true] {
                let other = soon(call(&pool, take)).await;
                other.unwrap_or_else(|e| panic!("{max}, {take}: {e}"));
            }
            for call in kept {
                call.await.unwrap();
            }
            let stats = pool.stats();
            let left = (stats.taken, stats.connecting, stats.waiting);
            assert_eq!(left, (0, 0, 0), "{stats:?}");
        }

        // Nor does it hold up one whose time is up when the connection comes back.
        let pool = Pool::new(server.tcp(), 1).wait_timeout(Duration::from_millis(20));
        let taken = pool.take().await.unwrap();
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
        let pool = patient(server.tcp(), 1);
        let taken = pool.take().await.unwrap();
        let (order, go) = (Rc::new(RefCell::new(Vec::new())), Rc::new(Cell::new(false)));
        let mut takes = [1, 2, 3].map(|n| -> Call<'static> {
            let (pool, order, go) = (pool.clone(), order.clone(), go.clone());
            Box::pin(async move {
                let _client = pool.take().await?;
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

/// The connection that one task's command opened is the pool's: the budget
/// of that task pays for none of it, and holds up nobody when it is used up.
#[test]
fn a_connection_is_outside_the_budget_of_the_task_that_opened_it() {
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1);
        let tenant = Budget::new("tenant", Limits::new().tasks(1).io(1));
        let opens = pool.clone();
        let first = tenant.spawn(async move { opens.ping().await });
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
        timeout(Duration::from_secs(20), pool.ping())
            .await
            .expect("the connection waits for the tenant's I/O slot")
            .unwrap();
        stuck.abort();
    });
}

/// Every command's task waits on the connection that all of them share, and
/// one that has the pool's place gives it on. A waker that an application
/// wrote may panic: that ended the task that reads the connection, and every
/// other command on it waited for good.
#[test]
fn a_waker_that_panics_holds_up_nobody_else() {
    struct Panics;
    impl std::task::Wake for Panics {
        fn wake(self: std::sync::Arc<Self>) {
            panic!("this waker panics");
        }
    }
    let limit = Duration::from_secs(20);
    run(|server| async move {
        let pool = Pool::new(server.tcp(), 1);
        let k = key("panics");
        pool.set(&k, 1).await.unwrap();
        let waker = std::task::Waker::from(std::sync::Arc::new(Panics));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut broken = Box::pin(pool.get::<Option<i64>>(&k));
        assert!(broken.as_mut().poll(&mut cx).is_pending());
        timeout(limit, pool.get::<Option<i64>>(&k))
            .await
            .expect("nobody reads the connection")
            .unwrap();
        // What it was to tell of is there.
        broken.await.unwrap();

        // The task that gives a connection back does not get the panic.
        let taken = pool.take().await.unwrap();
        let mut broken = Box::pin(pool.take());
        assert!(broken.as_mut().poll(&mut cx).is_pending());
        drop(taken);
        drop(timeout(limit, broken).await.unwrap().unwrap());
        assert_eq!(pool.stats().opened, 1);
    });
}
