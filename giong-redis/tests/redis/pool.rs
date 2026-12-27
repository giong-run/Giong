use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use giong::budget::{Budget, Limits};
use giong::net::UnixStream;
use giong::time::{sleep, timeout};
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
        // Fewer calls fit on Windows, where each attempt takes 2 s.
        let min_calls = if cfg!(windows) { 20 } else { 100 };
        let attempts = pool.stats().connect_errors;
        assert!(
            (2..=8).contains(&attempts) && calls >= min_calls,
            "{attempts} connect attempts for {calls} calls"
        );
        // A pause ends: the next call tries again (and only one does).
        giong::time::sleep(Duration::from_millis(1050)).await;
        pool.query::<Value>(&cmd("PING")).await.unwrap_err();
        pool.query::<Value>(&cmd("PING")).await.unwrap_err();
        assert_eq!(pool.stats().connect_errors, attempts + 1);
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
