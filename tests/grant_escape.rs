//! Ways out of a capability grant (`grants`), each tried from
//! inside one: every way to start work somewhere else must take the grant
//! with it, and every effect the grant does not allow must fail with
//! `GIONG-E0053` and leave nothing behind (nothing connected, nothing sent,
//! no file made, changed or removed).
//!
//! What a grant cannot hold (code of another library that calls the
//! operating system itself, threads the program starts with `std::thread`,
//! values handed to work outside the grant) is in
//! docs/design/capability-grants.md, not here.
#![cfg(feature = "grants")]

use std::io;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong::budget::{Budget, Limits};
use giong::error::{self, Code};
use giong::grant::{self, Effect, Grant, GrantScope};
use giong::net::{Resolver, ResolverConfig, TcpListener, TcpStream, UdpSocket};
use giong::observe::Source;
use giong::task::{Scope, TaskGroup};

/// The journal is of the process and keeps its last 1,024 decisions, which the
/// tests that swap a directory all the time can fill in 40 ms. They hold this
/// together, and a test that reads the journal holds it alone.
#[cfg(any(unix, feature = "unstable-grants"))]
static JOURNAL: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// A grant that allows nothing.
fn nothing() -> Grant {
    Grant::builder("nothing").build().unwrap()
}

/// `work` under `grant`: the one place where the tests here enter a grant. It
/// is a plain function, as an `async` one would call `work` too late.
fn under<T, F>(grant: Grant, work: impl FnOnce() -> F) -> GrantScope<F>
where
    F: std::future::Future<Output = io::Result<T>>,
{
    grant.scope(work)
}

/// That `r` is a refusal of the grant, not some other failure.
#[track_caller]
fn refused<T>(r: io::Result<T>) -> io::Error {
    let Err(e) = r else {
        panic!("the grant should have refused this");
    };
    assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    e
}

/// `f`, which would wait for ever if what it waits for went elsewhere.
#[cfg(unix)]
async fn soon<T>(f: impl std::future::Future<Output = T>) -> T {
    let limit = Duration::from_secs(30);
    let done = giong::time::timeout(limit, f).await;
    done.expect("nothing came within 30 s")
}

/// A listener nothing may connect to.
struct Untouched {
    listener: std::net::TcpListener,
    port: u16,
}

impl Untouched {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        Self { listener, port }
    }

    /// That no connection reached the listener. A connection over loopback
    /// is in the queue before the `connect` that made it returns.
    #[track_caller]
    fn check(&self) {
        let e = self.listener.accept().expect_err("something connected");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    }
}

/// What a piece of synchronous code gets when it tries an effect no grant
/// here allows: `Some` code of the refusal, `None` if it had its way.
fn try_to_listen() -> Option<Code> {
    match TcpListener::bind("127.0.0.1:0") {
        Ok(_) => None,
        Err(e) => error::code(&e),
    }
}

/// The same for asynchronous code: a connect to `port`.
async fn try_to_connect(port: u16) -> Option<Code> {
    match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(_) => None,
        Err(e) => error::code(&e),
    }
}

/// What the probes of a test saw, by name.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<Outcome>>>);

/// What was tried, and the code it failed with.
type Outcome = (&'static str, Option<Code>);

impl Seen {
    fn note(&self, what: &'static str, got: Option<Code>) {
        self.0.lock().unwrap().push((what, got));
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn count(&self, name: &str) -> usize {
        let seen = self.0.lock().unwrap();
        seen.iter().filter(|(n, _)| *n == name).count()
    }

    /// That the probes `names` ran, once or more, and were refused each
    /// time.
    #[track_caller]
    fn each_refused(&self, names: &[&'static str]) {
        let mut seen = self.0.lock().unwrap();
        seen.sort_unstable_by_key(|(n, got)| (*n, *got == Some(Code::GrantDenied)));
        // Keeps one that was not refused, if there is one.
        seen.dedup_by_key(|(n, _)| *n);
        drop(seen);
        self.all_refused(names);
    }

    /// That exactly the probes `names` ran, and each was refused.
    #[track_caller]
    fn all_refused(&self, names: &[&str]) {
        let seen = self.0.lock().unwrap();
        let mut ran: Vec<_> = seen.iter().map(|(n, _)| *n).collect();
        let mut wanted = names.to_vec();
        ran.sort_unstable();
        wanted.sort_unstable();
        assert_eq!(ran, wanted, "the probes that ran");
        let escaped: Vec<_> = seen
            .iter()
            .filter(|(_, got)| *got != Some(Code::GrantDenied))
            .collect();
        assert!(escaped.is_empty(), "outside the grant: {escaped:?}");
    }
}

/// Waits until `done`, which is about to come true.
async fn until(done: impl Fn() -> bool) {
    let give_up = std::time::Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < give_up, "it did not happen");
        giong::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Tries an effect when it is dropped.
struct TriesOnDrop(Seen, &'static str);

impl Drop for TriesOnDrop {
    fn drop(&mut self) {
        self.0.note(self.1, try_to_listen());
    }
}

/// A waker that tries an effect when it is called, and when it is dropped.
struct TriesOnWake {
    name: &'static str,
    woken: Seen,
    dropped: Seen,
}

impl std::task::Wake for TriesOnWake {
    fn wake(self: Arc<Self>) {
        self.woken.note(self.name, try_to_listen());
    }
}

impl Drop for TriesOnWake {
    fn drop(&mut self) {
        self.dropped.note(self.name, try_to_listen());
    }
}

/// Runs `f` on a runtime of `workers` workers: on worker 0, until it
/// returns.
fn on_runtime<F, Fut>(workers: usize, f: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    giong::Builder::new()
        .workers(workers)
        .build()
        .unwrap()
        .run(move |worker| {
            let work = (worker == 0).then(&f);
            async move {
                match work {
                    Some(work) => {
                        work.await;
                        giong::handle().shutdown();
                    }
                    None => giong::shutdown_signal().await,
                }
            }
        })
        .unwrap();
}

// ------------------------------------------------- work started elsewhere

/// Every way giong has to start work keeps the grant of the code that
/// started it.
#[test]
fn work_started_elsewhere_keeps_the_grant() {
    let seen = Seen::default();
    let all = seen.clone();
    on_runtime(2, move || {
        let seen = all.clone();
        async move {
            let target = Untouched::new();
            let port = target.port;
            under(nothing(), || async {
                let s = seen.clone();
                giong::spawn(async move { s.note("spawn", try_to_connect(port).await) })
                    .await
                    .unwrap();
                let s = seen.clone();
                giong::spawn(async move {
                    giong::spawn(async move { s.note("nested", try_to_connect(port).await) })
                        .await
                        .unwrap();
                })
                .await
                .unwrap();
                let s = seen.clone();
                giong::spawn_at_turn_end(
                    async move { s.note("turn end", try_to_connect(port).await) },
                )
                .await
                .unwrap();
                for (name, worker) in [("this worker", 0), ("other worker", 1)] {
                    let s = seen.clone();
                    giong::handle()
                        .spawn_on(worker, move || async move {
                            s.note(name, try_to_connect(port).await)
                        })
                        .await
                        .unwrap();
                }
                let s = seen.clone();
                // The closure itself, not only the future it makes.
                giong::handle()
                    .spawn_on(1, move || {
                        s.note("spawn_on closure", try_to_listen());
                        async {}
                    })
                    .await
                    .unwrap();
                let s = seen.clone();
                giong::handle()
                    .spawn_balanced(move || async move {
                        s.note("balanced", try_to_connect(port).await)
                    })
                    .await
                    .unwrap();
                let s = seen.clone();
                giong::spawn_blocking(move || s.note("blocking", try_to_listen()))
                    .await
                    .unwrap();
                let s = seen.clone();
                giong::spawn_compute(move || s.note("compute", try_to_listen()))
                    .await
                    .unwrap();
                let mut group = TaskGroup::new();
                let s = seen.clone();
                group.spawn(async move { s.note("group", try_to_connect(port).await) });
                while group.join_next().await.is_some() {}
                let inner = Scope::new();
                inner
                    .run(async {
                        inner
                            .spawn(async {
                                seen.note("scope child", try_to_connect(port).await);
                                Ok(())
                            })
                            .await;
                        Ok::<_, io::Error>(())
                    })
                    .await?;
                giong::time::sleep(Duration::from_millis(1)).await;
                seen.note("after a timer", try_to_connect(port).await);
                let _ = giong::time::timeout(Duration::from_secs(60), async {
                    seen.note("in a timeout", try_to_connect(port).await)
                })
                .await;
                Ok(())
            })
            .await
            .unwrap();
            // And work outside is not held by it.
            assert_eq!(try_to_listen(), None);
            target.check();
        }
    });
    seen.all_refused(&[
        "spawn",
        "nested",
        "turn end",
        "this worker",
        "other worker",
        "spawn_on closure",
        "balanced",
        "blocking",
        "compute",
        "group",
        "scope child",
        "after a timer",
        "in a timeout",
    ]);
}

/// A task spawned into a budget is a task like any other.
#[test]
fn work_in_a_budget_keeps_the_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let target = Untouched::new();
        let port = target.port;
        // Made outside the grant, as a server's budgets are.
        let budget = Budget::new("escape", Limits::new());
        under(nothing(), || async {
            let s = seen.clone();
            budget
                .spawn(async move { s.note("spawn", try_to_connect(port).await) })
                .await
                .await
                .unwrap();
            let s = seen.clone();
            budget
                .try_spawn(async move { s.note("try_spawn", try_to_connect(port).await) })
                .unwrap()
                .await
                .unwrap();
            let s = seen.clone();
            budget
                .spawn_compute(move || s.note("compute", try_to_listen()))
                .await
                .await
                .unwrap();
            let s = seen.clone();
            budget
                .try_spawn_compute(move || s.note("try_compute", try_to_listen()))
                .unwrap()
                .await
                .unwrap();
            budget
                .enter(async { seen.note("enter", try_to_connect(port).await) })
                .await;
            // Nor is what companion crates run outside a budget outside the
            // grant.
            let s = seen.clone();
            let out = budget.enter(async {
                giong::budget::run_outside(async {
                    seen.note("run_outside", try_to_connect(port).await)
                })
                .await;
                giong::budget::outside(|| {
                    giong::spawn(async move { s.note("outside", try_to_connect(port).await) })
                })
                .await
                .unwrap();
            });
            out.await;
            Ok(())
        })
        .await
        .unwrap();
        target.check();
    });
    seen.all_refused(&[
        "spawn",
        "try_spawn",
        "compute",
        "try_compute",
        "enter",
        "run_outside",
        "outside",
    ]);
}

/// A task under a grant keeps it whoever wakes it: woken by work outside
/// the grant, through a channel or a waker, it is still inside.
#[test]
fn a_task_woken_from_outside_keeps_the_grant() {
    let seen = Seen::default();
    on_runtime(2, {
        let seen = seen.clone();
        move || {
            let seen = seen.clone();
            async move {
                let target = Untouched::new();
                let port = target.port;
                let (tx, rx) = giong::sync::oneshot::channel::<()>();
                let (jobs, mut queue) = giong::sync::mpsc::bounded::<Box<dyn FnOnce() + Send>>(4);
                let s = seen.clone();
                let task = under(nothing(), || async {
                    Ok(giong::spawn(async move {
                        rx.await.unwrap();
                        s.note("woken by a channel", try_to_connect(port).await);
                        // Closures somebody outside sent, run here: they
                        // have what this task has.
                        while let Some(job) = queue.recv().await {
                            job();
                        }
                    }))
                })
                .await
                .unwrap();
                giong::yield_now().await;
                // Woken from another worker, which has no grant.
                giong::handle()
                    .spawn_on(1, move || async move { tx.send(()).unwrap() })
                    .await
                    .unwrap();
                let s = seen.clone();
                jobs.send(Box::new(move || {
                    s.note("a closure run inside", try_to_listen())
                }))
                .await
                .unwrap();
                drop(jobs);
                task.await.unwrap();
                target.check();
            }
        }
    });
    seen.all_refused(&["woken by a channel", "a closure run inside"]);
}

/// The destructors of work under a grant run under it too, however the work
/// ends: they are code of the granted work as much as its body is.
#[test]
fn destructors_keep_the_grant() {
    let seen = Seen::default();
    on_runtime(2, {
        let seen = seen.clone();
        move || {
            let seen = seen.clone();
            async move {
                let forever = std::future::pending::<io::Result<()>>;
                // The body and a child of a scope that times out. The body
                // has what it drops from the start: on a slow machine the
                // time is up before it runs at all.
                let scope = &Scope::with_timeout(Duration::from_millis(1));
                let d = TriesOnDrop(seen.clone(), "body, timed out");
                let child = TriesOnDrop(seen.clone(), "child, timed out");
                let work = async move {
                    let _d = d;
                    let _h = scope.spawn(async move {
                        let _child = child;
                        forever().await
                    });
                    forever().await
                };
                let e = under(nothing(), || scope.run(work)).await.unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::TimedOut);
                // Of one that is cancelled, and one that fails.
                let scope = Scope::new();
                let work = async {
                    let _d = TriesOnDrop(seen.clone(), "body, cancelled");
                    scope.cancel();
                    forever().await
                };
                under(nothing(), || scope.run(work)).await.unwrap_err();
                let scope = Scope::new();
                let work = async {
                    let child = TriesOnDrop(seen.clone(), "child, failed");
                    let _h = scope.spawn(async move {
                        let _child = child;
                        forever().await
                    });
                    giong::yield_now().await;
                    Err::<(), _>(io::Error::other("failed"))
                };
                under(nothing(), || scope.run(work)).await.unwrap_err();
                // Of one whose `run` is dropped.
                let scope = Scope::new();
                let d = TriesOnDrop(seen.clone(), "body, dropped");
                let work = async move {
                    let _d = d;
                    forever().await
                };
                let run = under(nothing(), || scope.run(work));
                assert!(giong::time::timeout(Duration::from_millis(1), run)
                    .await
                    .is_err());
                // Of tasks aborted, here and on another worker, and of a
                // closure that never runs.
                let tasks = under(nothing(), || async {
                    let d = TriesOnDrop(seen.clone(), "task, aborted");
                    let task = giong::spawn(async move {
                        let _d = d;
                        std::future::pending::<()>().await
                    });
                    let d = TriesOnDrop(seen.clone(), "budget task, aborted");
                    let budget = Budget::new("escape", Limits::new());
                    let in_budget = budget
                        .spawn(async move {
                            let _d = d;
                            std::future::pending::<()>().await
                        })
                        .await;
                    let d = TriesOnDrop(seen.clone(), "remote task, aborted");
                    let remote = giong::handle().spawn_on(1, move || async move {
                        let _d = d;
                        std::future::pending::<()>().await
                    });
                    Ok((task, in_budget, remote))
                })
                .await
                .unwrap();
                giong::yield_now().await;
                let (task, in_budget, remote) = tasks;
                task.abort();
                in_budget.abort();
                remote.abort();
                assert!(task.await.is_err());
                assert!(in_budget.await.is_err());
                assert!(remote.await.is_err());
            }
        }
    });
    seen.all_refused(&[
        "body, timed out",
        "child, timed out",
        "body, cancelled",
        "child, failed",
        "body, dropped",
        "task, aborted",
        "budget task, aborted",
        "remote task, aborted",
    ]);
}

/// A waker granted code made itself is called and dropped by giong (by a
/// timer, the driver, the other end of a channel, another worker), and has
/// the grant there: it is code of the granted work like the rest.
#[test]
fn a_waker_giong_keeps_has_the_grant() {
    use giong::sync::{broadcast, mpsc, oneshot, watch, Notify, Semaphore};
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Waker};

    async fn answered(notify: &Notify) -> io::Result<()> {
        notify.notified().await;
        Ok(())
    }

    let (woken, dropped) = (Seen::default(), Seen::default());
    let names = [
        "sleep",
        "read",
        "oneshot",
        "oneshot, closed",
        "unbounded",
        "bounded",
        "bounded, full",
        "watch",
        "broadcast",
        "notify",
        "semaphore",
        "lane",
        "task",
        "remote task",
        "scope",
        "scope child",
    ];
    on_runtime(2, {
        let (woken, dropped) = (woken.clone(), dropped.clone());
        move || {
            let (woken, dropped) = (woken.clone(), dropped.clone());
            async move {
                // The ends that granted code waits on, and the others, which
                // code without a grant uses.
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let peer = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let conn = listener.accept().await.unwrap();
                let (one_tx, one_rx) = oneshot::channel::<()>();
                let (closed_tx, closed_rx) = oneshot::channel::<()>();
                let (any_tx, mut any_rx) = mpsc::unbounded::<()>();
                let (few_tx, mut few_rx) = mpsc::bounded::<()>(1);
                let (full_tx, mut full_rx) = mpsc::bounded::<()>(1);
                full_tx.try_send(()).unwrap();
                let (watch_tx, mut watch_rx) = watch::channel(0);
                let (all_tx, mut all_rx) = broadcast::channel::<()>(1);
                let notify = Arc::new(Notify::new());
                let told = notify.clone();
                let semaphore = Arc::new(Semaphore::new(0));
                let permits = semaphore.clone();
                let (go, wait) = std::sync::mpsc::channel::<()>();
                let (start, started) = oneshot::channel::<()>();
                let (far, far_started) = oneshot::channel::<()>();
                let inner = Notify::new();
                let inner = &*Box::leak(Box::new(inner));

                type Waiting = Pin<Box<dyn Future<Output = ()>>>;
                let waiting: Vec<Waiting> = under(nothing(), || async {
                    let on_lane = giong::spawn_blocking(move || wait.recv().unwrap());
                    let task = giong::spawn(async { started.await.unwrap() });
                    let remote = giong::handle()
                        .spawn_on(1, move || async move { far_started.await.unwrap() });
                    let futures: [Waiting; 16] = [
                        Box::pin(giong::time::sleep(Duration::from_millis(100))),
                        Box::pin(async move {
                            conn.read(vec![0; 1]).await.0.unwrap();
                        }),
                        Box::pin(async { one_rx.await.unwrap() }),
                        Box::pin(async move { closed_tx.closed().await }),
                        Box::pin(async move { any_rx.recv().await.unwrap() }),
                        Box::pin(async move { few_rx.recv().await.unwrap() }),
                        Box::pin(async move { full_tx.send(()).await.unwrap() }),
                        Box::pin(async move { watch_rx.changed().await.unwrap() }),
                        Box::pin(async move { all_rx.recv().await.unwrap() }),
                        Box::pin(async move { told.notified().await }),
                        Box::pin(async move { permits.acquire().await.unwrap().forget() }),
                        Box::pin(async { on_lane.await.unwrap() }),
                        Box::pin(async { task.await.unwrap() }),
                        Box::pin(async { remote.await.unwrap() }),
                        // A scope made here, without children and with.
                        Box::pin(async { Scope::new().run(answered(inner)).await.unwrap() }),
                        Box::pin(async {
                            let scope = Scope::new();
                            let run = scope.run(async {
                                scope.spawn(answered(inner)).await;
                                Ok::<_, io::Error>(())
                            });
                            run.await.unwrap()
                        }),
                    ];
                    let mut waiting = Vec::from(futures);
                    for (name, future) in names.iter().zip(&mut waiting) {
                        let waker = Waker::from(Arc::new(TriesOnWake {
                            name,
                            woken: woken.clone(),
                            dropped: dropped.clone(),
                        }));
                        // The scope polls its child the second time.
                        for _ in 0..2 {
                            let polled = future.as_mut().poll(&mut Context::from_waker(&waker));
                            assert!(polled.is_pending(), "{name}");
                        }
                    }
                    Ok(waiting)
                })
                .await
                .unwrap();
                // What each waits for, from outside the grant.
                peer.write_all(b"x".to_vec()).await.0.unwrap();
                one_tx.send(()).unwrap();
                drop(closed_rx);
                any_tx.send(()).unwrap();
                few_tx.try_send(()).unwrap();
                full_rx.recv().await.unwrap();
                watch_tx.send(1);
                all_tx.send(()).unwrap();
                notify.notify_one();
                semaphore.add_permits(1);
                go.send(()).unwrap();
                start.send(()).unwrap();
                far.send(()).unwrap();
                inner.notify_waiters();
                until(|| names.iter().all(|name| woken.count(name) > 0)).await;
                drop(waiting);
                until(|| dropped.len() == names.len()).await;
            }
        }
    });
    woken.each_refused(&names);
    dropped.all_refused(&names);
}

/// The same where several wait for one listener, in a line: the wakers of the
/// first, who waited alone before, and of the one behind it.
#[test]
fn the_wakers_of_a_line_have_the_grant() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let (woken, dropped) = (Seen::default(), Seen::default());
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut line = under(nothing(), || async {
            let mut line = Vec::new();
            for name in ["first", "second"] {
                let waker = Waker::from(Arc::new(TriesOnWake {
                    name,
                    woken: woken.clone(),
                    dropped: dropped.clone(),
                }));
                let mut accept = Box::pin(listener.accept());
                let polled = accept.as_mut().poll(&mut Context::from_waker(&waker));
                assert!(polled.is_pending(), "{name}");
                line.push(accept);
            }
            Ok(line)
        })
        .await
        .unwrap();
        let to = listener.local_addr().unwrap();
        let _peer = TcpStream::connect(to).await.unwrap();
        until(|| woken.count("first") > 0).await;
        // It does not look, and its turn goes to the next: now, or before,
        // when the turn in which it was woken ended.
        drop(line.remove(0));
        until(|| woken.count("second") > 0).await;
        drop(line);
        until(|| dropped.len() == 2).await;
    });
    woken.each_refused(&["first", "second"]);
    dropped.all_refused(&["first", "second"]);
}

/// The same for messages of a Unix datagram socket that wait in a line for room
/// at their receiver.
#[cfg(target_os = "linux")]
#[test]
fn the_wakers_of_a_line_of_datagrams_have_the_grant() {
    use giong::net::UnixDatagram;
    use std::future::Future;
    use std::task::{Context, Waker};

    let (woken, dropped) = (Seen::default(), Seen::default());
    let names = ["first", "second"];
    giong::block_on(async {
        let (sender, peer) = UnixDatagram::pair().unwrap();
        // It is full once a send has to wait.
        let polled = |send: &mut Sending<'_>, waker: &Waker| {
            let cx = &mut Context::from_waker(waker);
            send.as_mut().poll(cx).is_ready()
        };
        type Sending<'a> = std::pin::Pin<Box<dyn Future<Output = ()> + 'a>>;
        let send = || -> Sending<'_> {
            Box::pin(async {
                sender.send(vec![b'x'; 1 << 10]).await.0.unwrap();
            })
        };
        while giong::time::timeout(Duration::from_millis(50), send())
            .await
            .is_ok()
        {}
        let mut line = under(nothing(), || async {
            let mut line = Vec::new();
            for name in names {
                let waker = Waker::from(Arc::new(TriesOnWake {
                    name,
                    woken: woken.clone(),
                    dropped: dropped.clone(),
                }));
                let mut waits = send();
                // The first polls may only try, and ask for another.
                for _ in 0..10 {
                    assert!(!polled(&mut waits, &waker), "{name}");
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                line.push(waits);
            }
            Ok(line)
        })
        .await
        .unwrap();
        // It goes, and its turn goes to the next.
        let before = woken.count("second");
        drop(line.remove(0));
        assert!(woken.count("second") > before, "it was not in the line");
        drop(line);
        until(|| dropped.len() == 2).await;
        drop(peer);
    });
    let woken = woken.0.lock().unwrap();
    let refused = |got: &Option<Code>| *got == Some(Code::GrantDenied);
    assert!(woken.iter().all(|(_, got)| refused(got)), "{woken:?}");
    dropped.all_refused(&names);
}

/// The same for an accept of `giong::ipc` that finds as many handshakes under
/// way as there may be: whoever makes room calls its waker, and once however
/// often it looked.
#[cfg(target_os = "linux")]
#[test]
fn the_waker_of_an_accept_without_room_has_the_grant() {
    use std::future::{poll_fn, Future};
    use std::os::unix::net::UnixStream;
    use std::task::{Context, Poll, Waker};

    let path = std::env::temp_dir().join(format!("giong-escape-{}-room", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // Whether the listener took all 64 connections out of its backlog: the
    // kernel shows those as connected, 03.
    let no_room = || {
        let sockets = std::fs::read_to_string("/proc/net/unix").unwrap();
        let ours = sockets
            .lines()
            .filter(|l| l.ends_with(path.to_str().unwrap()));
        ours.filter(|l| l.split(' ').any(|f| f == "03")).count() == 64
    };
    let (woken, dropped) = (Seen::default(), Seen::default());
    giong::block_on(async {
        let listener = giong::ipc::IpcListener::bind(&path, 4096).unwrap();
        // They say nothing: their handshakes wait.
        let mut clients: Vec<_> = (0..64)
            .map(|_| UnixStream::connect(&path).unwrap())
            .collect();
        let waiting = under(nothing(), || async {
            let waker = Waker::from(Arc::new(TriesOnWake {
                name: "no room",
                woken: woken.clone(),
                dropped: dropped.clone(),
            }));
            let mut accept = Box::pin(listener.accept());
            let mut looks = 0;
            while looks < 100 {
                let polled = accept.as_mut().poll(&mut Context::from_waker(&waker));
                assert!(polled.is_pending());
                if looks > 0 || no_room() {
                    looks += 1;
                } else {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            }
            Ok(accept)
        })
        .await
        .unwrap();
        let before = woken.len();
        // One goes, and an accept under no grant takes the handshake it ends.
        drop(clients.pop());
        let mut other = Box::pin(listener.accept());
        while poll_fn(|cx| Poll::Ready(other.as_mut().poll(cx).is_pending())).await {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        let calls = woken.len() - before;
        assert!((1..50).contains(&calls), "{calls} calls");
        drop(waiting);
        until(|| dropped.len() == 1).await;
    });
    std::fs::remove_file(&path).unwrap();
    woken.each_refused(&["no room"]);
    dropped.all_refused(&["no room"]);
}

/// The same while a name is looked up: the queries are sent without the
/// grant, which has allowed the name, but the waker is not part of them.
#[test]
fn a_waker_kept_by_a_lookup_has_the_grant() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let (woken, dropped) = (Seen::default(), Seen::default());
    giong::block_on(async {
        // A name server that never answers: the query's time runs out.
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let config = ResolverConfig::parse("", "")
            .nameservers([server.local_addr().unwrap()])
            .timeout(Duration::from_millis(5))
            .attempts(1);
        let resolver = Resolver::new(config);
        let grant = Grant::builder("one name")
            .connect("api.example.com:80")
            .build()
            .unwrap();
        let lookup = under(grant, || async {
            let mut lookup = Box::pin(resolver.lookup_ip("api.example.com"));
            let waker = Waker::from(Arc::new(TriesOnWake {
                name: "lookup",
                woken: woken.clone(),
                dropped: dropped.clone(),
            }));
            let polled = lookup.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
            Ok::<_, io::Error>(lookup)
        })
        .await
        .unwrap();
        until(|| woken.len() > 0).await;
        drop(lookup);
        until(|| dropped.len() == 1).await;
    });
    woken.each_refused(&["lookup"]);
    dropped.all_refused(&["lookup"]);
}

/// The same for the wait guard, which wakes who waits for a mutex from a
/// thread of its own, so that it looks again who has it.
#[test]
fn a_waker_the_wait_guard_calls_has_the_grant() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let (woken, dropped) = (Seen::default(), Seen::default());
    let probe = TriesOnWake {
        name: "guard",
        woken: woken.clone(),
        dropped: dropped.clone(),
    };
    let probe = Mutex::new(Some(Waker::from(Arc::new(probe))));
    let (called, gone) = (woken.clone(), dropped.clone());
    giong::Builder::new()
        .workers(1)
        .wait_guard(Duration::from_millis(50))
        .build()
        .unwrap()
        .run(move |_| {
            let waker = probe.lock().unwrap().take().unwrap();
            let (called, gone) = (called.clone(), gone.clone());
            async move {
                let lock = giong::sync::Mutex::new(());
                let held = lock.lock().await;
                let waiting = under(nothing(), || async {
                    let mut waiting = Box::pin(lock.lock());
                    let polled = waiting.as_mut().poll(&mut Context::from_waker(&waker));
                    assert!(polled.is_pending());
                    drop(waker);
                    Ok::<_, io::Error>(waiting)
                })
                .await
                .unwrap();
                // Held all the time: nobody but the guard wakes.
                until(|| called.len() > 0).await;
                drop((waiting, held));
                until(|| gone.len() == 1).await;
                giong::handle().shutdown();
            }
        })
        .unwrap();
    woken.each_refused(&["guard"]);
    dropped.all_refused(&["guard"]);
}

/// A receiver looks at the waker it left while the sender, on another thread,
/// takes and drops it. One that is kept with a grant has memory of its own,
/// which may be gone by then: AddressSanitizer sees a look into it.
#[test]
fn a_waker_is_not_looked_into_once_the_sender_may_have_it() {
    use giong::sync::oneshot;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    struct Idle;
    impl std::task::Wake for Idle {
        fn wake(self: Arc<Self>) {}
    }
    let (give, given) = std::sync::mpsc::channel::<oneshot::Sender<usize>>();
    let sends = std::thread::spawn(move || {
        for (n, tx) in given.into_iter().enumerate() {
            tx.send(n).unwrap();
        }
    });
    let task = Arc::new(Idle);
    giong::block_on(async {
        let work = async {
            let waker = Waker::from(task.clone());
            let mut cx = Context::from_waker(&waker);
            for n in 0..2000 {
                let (tx, mut rx) = oneshot::channel();
                assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
                give.send(tx).unwrap();
                let got = loop {
                    if let Poll::Ready(got) = Pin::new(&mut rx).poll(&mut cx) {
                        break got;
                    }
                };
                assert_eq!(got, Ok(n));
            }
            Ok::<_, io::Error>(())
        };
        under(nothing(), || work).await.unwrap();
    });
    drop(give);
    sends.join().unwrap();
    assert_eq!(Arc::strong_count(&task), 1, "each was dropped once");
}

/// A source that tries an effect when it is asked, and when it is dropped,
/// which happens while it is asked.
struct TriesWhenAsked {
    seen: Seen,
    panics: bool,
    last: std::cell::RefCell<Option<Rc<dyn Source>>>,
}

impl TriesWhenAsked {
    fn register(seen: &Seen, panics: bool) {
        let source = Rc::new(TriesWhenAsked {
            seen: seen.clone(),
            panics,
            last: Default::default(),
        });
        *source.last.borrow_mut() = Some(source.clone());
        assert!(giong::observe::register(Rc::downgrade(&source) as _));
    }
}

impl Source for TriesWhenAsked {
    fn kind(&self) -> &'static str {
        "source"
    }

    fn name(&self) -> String {
        self.seen.note("asked", try_to_listen());
        drop(self.last.take());
        assert!(!self.panics, "a source that panics");
        "here".to_owned()
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        Vec::new()
    }
}

impl Drop for TriesWhenAsked {
    fn drop(&mut self) {
        self.seen.note("dropped", try_to_listen());
    }
}

/// Whoever looks at a worker asks the sources that work under a grant
/// registered there: their code runs under that grant, and a panic of it is
/// no concern of the one who looks. That of others runs without.
#[test]
fn a_source_is_asked_under_the_grant_it_was_registered_under() {
    let (inside, outside) = (Seen::default(), Seen::default());
    let sources = || giong::observe::snapshot().sources.len();
    giong::block_on(async {
        let work = async {
            TriesWhenAsked::register(&inside, false);
            TriesWhenAsked::register(&inside, true);
            Ok::<_, io::Error>(())
        };
        under(nothing(), || work).await.unwrap();
        assert_eq!(sources(), 1, "the one that panics is left out");

        TriesWhenAsked::register(&outside, false);
        let work = async { Ok::<_, io::Error>(sources()) };
        let asked = under(nothing(), || work).await;
        assert_eq!(asked.unwrap(), 1);
        assert_eq!(sources(), 0, "each let go of itself when it was asked");
    });
    inside.all_refused(&["asked", "dropped", "asked", "dropped"]);
    let outside = outside.0.lock().unwrap();
    assert_eq!(*outside, [("asked", None), ("dropped", None)]);
}

/// The process has one function that lists the routes of its apps, and work
/// under a grant does not choose it.
#[test]
fn work_under_a_grant_does_not_say_which_routes_there_are() {
    use giong::observe::{register_route_lists, route_lists};
    giong::block_on(async {
        let work = async {
            register_route_lists(|| vec!["the work's".to_owned()]);
            Ok::<_, io::Error>(())
        };
        under(nothing(), || work).await.unwrap();
        register_route_lists(|| vec!["the service's".to_owned()]);
        assert_eq!(route_lists(), ["the service's"]);
    });
}

/// What the workers gather for whoever watches the service, granted work
/// neither takes nor turns on or off.
#[test]
fn what_is_gathered_for_the_service_is_not_for_granted_work() {
    use giong::observe::{take_profile, take_requests, RequestTrace};
    let gather = || async {
        let mut trace = RequestTrace::start("test").expect("tracing is on");
        trace.started();
        trace.responded(200);
        trace.finish();
        giong::spawn(giong::yield_now()).await.unwrap();
    };
    let taken = || (take_profile().len(), take_requests().routes.len());
    giong::block_on(async {
        let handle = giong::handle();
        let on = |on| {
            handle.set_profiling(on);
            handle.set_request_tracing(on);
        };
        let is_on = || (handle.is_profiling(), handle.is_request_tracing());
        let (work, watch) = (nothing(), Grant::builder("watch").audit().build().unwrap());
        work.scope(|| async { on(true) }).await;
        assert_eq!(is_on(), (false, false));
        on(true);
        giong::yield_now().await;
        gather().await;
        let inside = work.scope(|| async {
            on(false);
            taken()
        });
        assert_eq!(inside.await, (0, 0));
        assert_eq!(is_on(), (true, true));
        // It is all there still, for work that nothing is refused to.
        let (polls, routes) = watch.scope(|| async { taken() }).await;
        assert!(polls > 0 && routes == 1, "{polls} places, {routes} routes");
        watch.scope(|| async { on(false) }).await;
        assert_eq!(is_on(), (false, false));
    });
}

/// A waker of the code around a granted scope is not of the scope's work:
/// it is called and dropped with the rights of the code that made it.
#[test]
fn a_waker_from_outside_does_not_get_the_grant() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let (woken, dropped) = (Seen::default(), Seen::default());
    let outer = Grant::builder("outer")
        .listen("127.0.0.1:0")
        .build()
        .unwrap();
    giong::block_on(async {
        for around in [None, Some(outer)] {
            let polled = async {
                let waker = Waker::from(Arc::new(TriesOnWake {
                    name: "outside",
                    woken: woken.clone(),
                    dropped: dropped.clone(),
                }));
                let mut run = Box::pin(under(nothing(), || async {
                    giong::time::sleep(Duration::from_millis(1)).await;
                    Ok(())
                }));
                let before = woken.len();
                assert!(run
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending());
                drop(waker);
                until(|| woken.len() > before).await;
                Ok::<_, io::Error>(())
            };
            match around {
                Some(grant) => under(grant, || polled).await.unwrap(),
                None => polled.await.unwrap(),
            }
        }
    });
    for seen in [woken, dropped] {
        let seen = seen.0.lock().unwrap();
        assert_eq!(*seen, [("outside", None); 2]);
    }
}

/// Work that never started is dropped with the grant it would have had.
#[test]
fn closures_that_never_run_are_dropped_under_the_grant() {
    let seen = Seen::default();
    // A lane of one thread, busy: what is queued behind it waits.
    giong::Builder::new()
        .workers(1)
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .run({
            let seen = seen.clone();
            move |_| {
                let seen = seen.clone();
                async move {
                    let (free, held) = std::sync::mpsc::channel::<()>();
                    let busy = giong::spawn_blocking(move || held.recv());
                    let queued = under(nothing(), || async {
                        let d = TriesOnDrop(seen.clone(), "aborted closure");
                        Ok::<_, io::Error>(giong::spawn_blocking(move || drop(d)))
                    })
                    .await
                    .unwrap();
                    assert!(queued.abort());
                    free.send(()).unwrap();
                    busy.await.unwrap().unwrap();
                    assert!(queued.await.is_err());
                    // The lane's thread drops the closure when it gets to it.
                    giong::spawn_blocking(|| ()).await.unwrap();
                    giong::handle().shutdown();
                }
            }
        })
        .unwrap();
    seen.all_refused(&["aborted closure"]);
}

/// A result nobody takes is dropped by giong: of a detached task, a lane
/// closure, a task whose handle went elsewhere; and what a task panicked
/// with, which may be any value.
#[test]
fn results_nobody_takes_are_dropped_under_the_grant() {
    let seen = Seen::default();
    on_runtime(2, {
        let seen = seen.clone();
        move || {
            let seen = seen.clone();
            async move {
                let value = |name| TriesOnDrop(seen.clone(), name);
                let handles = under(nothing(), || async {
                    let d = value("detached");
                    drop(giong::spawn(async move { d }));
                    let d = value("detached, panicked");
                    drop(giong::spawn(async move { std::panic::panic_any(d) }));
                    let d = value("detached, on another worker");
                    drop(giong::handle().spawn_on(1, move || async move { d }));
                    let d = value("detached closure");
                    drop(giong::spawn_blocking(move || d));
                    let d = value("detached closure, panicked");
                    drop(giong::spawn_blocking(move || std::panic::panic_any(d)));
                    let budget = Budget::new("escape", Limits::new());
                    let d = value("detached, in a budget");
                    drop(budget.spawn(async move { d }).await);
                    // Handles that leave the grant with the result.
                    let (a, b) = (value("of a handle"), value("of a lane handle"));
                    let (c, d) = (value("of a group"), value("of a remote handle"));
                    let mut group = TaskGroup::new();
                    group.spawn(async move { c });
                    Ok((
                        giong::spawn(async move { a }),
                        giong::spawn_blocking(move || b),
                        group,
                        giong::handle().spawn_on(1, move || async move { d }),
                    ))
                })
                .await
                .unwrap();
                let (task, closure, group, remote) = handles;
                until(|| {
                    let done = task.is_finished() && closure.is_finished() && remote.is_finished();
                    done && seen.len() == 6
                })
                .await;
                drop((task, closure, group, remote));
            }
        }
    });
    seen.all_refused(&[
        "detached",
        "detached, panicked",
        "detached, on another worker",
        "detached closure",
        "detached closure, panicked",
        "detached, in a budget",
        "of a handle",
        "of a lane handle",
        "of a group",
        "of a remote handle",
    ]);
}

/// What the body and the children of a scope return is the scope's until it
/// ends well, and what a panic carries is not handed out at all.
#[test]
fn what_a_scope_does_not_hand_out_is_dropped_under_its_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let value = |name| TriesOnDrop(seen.clone(), name);
        // The body returned, and then a child failed.
        let scope = Scope::new();
        let work = async {
            let _h = scope.spawn(async {
                giong::yield_now().await;
                Err::<(), _>(io::Error::other("failed"))
            });
            Ok(value("output"))
        };
        assert!(under(nothing(), || scope.run(work)).await.is_err());
        // A child's value whose handle left the grant.
        let handle = Mutex::new(None);
        let scope = Scope::new();
        let start = async {
            let d = value("child's value");
            *handle.lock().unwrap() = Some(scope.spawn(async move { Ok(d) }));
            Ok(())
        };
        scope.run(under(nothing(), || start)).await.unwrap();
        drop(handle);
        // A body that never ran.
        let d = value("body, never run");
        drop(under(nothing(), || async move {
            drop(d);
            Ok::<_, io::Error>(())
        }));
        // A panic that goes through the scope to a task nobody awaits: its
        // message is what is left of it there.
        let d = value("panic, detached");
        drop(giong::spawn(async move {
            let scope = Scope::new();
            let work = async { std::panic::panic_any(d) };
            under(nothing(), || scope.run::<(), _>(work)).await
        }));
        let task = giong::spawn(async move {
            let scope = Scope::new();
            let work = async { panic!("said {}", std::process::id()) };
            under(nothing(), || scope.run::<(), _>(work)).await
        });
        let payload = task.await.unwrap_err().try_into_panic().unwrap();
        let said = *payload.downcast::<String>().unwrap();
        assert_eq!(said, format!("said {}", std::process::id()));
        until(|| seen.len() == 4).await;
    });
    seen.all_refused(&[
        "output",
        "child's value",
        "body, never run",
        "panic, detached",
    ]);
}

/// A value a panic of granted work carries: it tries an effect when it is
/// dropped, and then panics with another of its kind, `again` times.
struct Payload {
    seen: Seen,
    name: &'static str,
    again: u32,
}

impl Drop for Payload {
    fn drop(&mut self) {
        self.seen.note(self.name, try_to_listen());
        if self.again > 0 {
            throw(&self.seen, self.name, self.again - 1);
        }
    }
}

fn throw(seen: &Seen, name: &'static str, again: u32) -> ! {
    let seen = seen.clone();
    std::panic::panic_any(Payload { seen, name, again })
}

/// Panics with a [`Payload`] when it is dropped.
struct ThrowsOnDrop(Seen, &'static str);

impl Drop for ThrowsOnDrop {
    fn drop(&mut self) {
        throw(&self.0, self.1, 0);
    }
}

/// What a panic that left a grant carries.
type Caught = Box<dyn std::any::Any + Send>;

/// That `caught` is a panic, and that it brought a message and nothing else.
#[track_caller]
fn a_message<T>(caught: Result<T, Caught>) {
    let Err(payload) = caught else {
        panic!("a destructor should have panicked");
    };
    assert!(payload.is::<&'static str>() || payload.is::<String>());
}

/// Drops `value` in code around the grant, which gets a message.
#[track_caller]
fn drop_outside<T>(value: T) {
    a_message(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || drop(value),
    )));
}

/// Runs `f` as a task, which panics with a message.
async fn panics_outside(f: impl std::future::Future<Output = ()> + 'static) {
    a_message(
        giong::spawn(f)
            .await
            .map_err(|e| e.try_into_panic().unwrap()),
    );
}

/// What a destructor of a scope's work panics with is dropped under its
/// grant as the work itself is: the code around the scope gets a message.
#[test]
fn a_panic_in_a_destructor_of_a_scope_stays_in_its_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let forever = std::future::pending::<io::Result<()>>;
        let throws = |name| ThrowsOnDrop(seen.clone(), name);
        // The body, when the scope ends without it.
        let d = throws("body, timed out");
        panics_outside(async move {
            let scope = Scope::with_timeout(Duration::from_millis(1));
            let work = async move {
                let _d = d;
                forever().await
            };
            let _ = under(nothing(), || scope.run(work)).await;
        })
        .await;
        // The body of a `run` that is dropped, started or not.
        for (name, start) in [("body, dropped", true), ("body, never run", false)] {
            let scope = Scope::new();
            let d = throws(name);
            let work = async move {
                let _d = &d;
                forever().await
            };
            let mut run = Box::pin(under(nothing(), || scope.run(work)));
            if start {
                let once = giong::time::timeout(Duration::ZERO, &mut run).await;
                assert!(once.is_err());
            }
            drop_outside(run);
        }
        // Children: started by the scope's own work, by the code around it,
        // and by granted work in a scope outside that never ran.
        let d = throws("child");
        panics_outside(async move {
            let scope = Scope::with_timeout(Duration::from_millis(1));
            let work = async {
                let _h = scope.spawn(async move {
                    let _d = &d;
                    forever().await
                });
                forever().await
            };
            let _ = under(nothing(), || scope.run(work)).await;
        })
        .await;
        let d = throws("child from outside");
        panics_outside(async move {
            let scope = Scope::with_timeout(Duration::from_millis(1));
            let _h = scope.spawn(async move {
                let _d = &d;
                forever().await
            });
            let _ = under(nothing(), || scope.run(forever())).await;
        })
        .await;
        let scope = Scope::new();
        let d = throws("child, never run");
        let start = async {
            let _h = scope.spawn(async move {
                let _d = &d;
                forever().await
            });
            Ok(())
        };
        under(nothing(), || start).await.unwrap();
        drop_outside(scope);
        // One that waits in a scope around the grant it was started under.
        let d = throws("child of an outer scope");
        panics_outside(async move {
            let outer = Scope::new();
            let _ = outer
                .run(async {
                    let start = async {
                        let _h = outer.spawn(async move {
                            let _d = &d;
                            forever().await
                        });
                        Ok::<_, io::Error>(())
                    };
                    under(nothing(), || start).await?;
                    giong::yield_now().await;
                    outer.cancel();
                    forever().await
                })
                .await;
        })
        .await;
    });
    seen.all_refused(&[
        "body, timed out",
        "body, dropped",
        "body, never run",
        "child",
        "child from outside",
        "child, never run",
        "child of an outer scope",
    ]);
}

/// A child that granted work left waiting in a scope around its grant is
/// dropped under that grant, wherever the scope ends.
#[test]
fn a_waiting_child_of_an_outer_scope_is_dropped_under_its_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let outer = Scope::new();
        let d = TriesOnDrop(seen.clone(), "waiting child");
        let e = outer
            .run(async {
                let start = async {
                    let _h = outer.spawn(async move {
                        let _d = d;
                        std::future::pending::<io::Result<()>>().await
                    });
                    Ok::<_, io::Error>(())
                };
                under(nothing(), || start).await?;
                // Polled once, and waits.
                giong::yield_now().await;
                outer.cancel();
                std::future::pending::<io::Result<()>>().await
            })
            .await
            .unwrap_err();
        assert_eq!(error::code(&e), Some(Code::ScopeCancelled), "{e}");
    });
    seen.all_refused(&["waiting child"]);
}

/// Destructors of a granted scope that panic while the thread unwinds from
/// the first of them end there: a second panic would end the process.
#[test]
fn destructors_of_a_scope_may_all_panic() {
    let seen = Seen::default();
    giong::block_on(async {
        let throws = |name| ThrowsOnDrop(seen.clone(), name);
        let (body, a, b) = (throws("body"), throws("child a"), throws("child b"));
        panics_outside(async move {
            let forever = std::future::pending::<io::Result<()>>;
            let scope = Scope::new();
            let work = async {
                let _d = body;
                for d in [a, b] {
                    let _h = scope.spawn(async move {
                        let _d = &d;
                        forever().await
                    });
                }
                // Not by a deadline: when that is over before the body has
                // started, all three are still the body's, and Rust ends a
                // process in which two parts of one value panic.
                scope.cancel();
                forever().await
            };
            let _ = under(nothing(), || scope.run(work)).await;
        })
        .await;
    });
    seen.all_refused(&["body", "child a", "child b"]);
}

/// What a panic of a task under a grant carries is not for the code around
/// it, which cannot know what it is: dropped by giong when nobody waits for
/// the task, and when somebody outside does.
#[test]
fn a_panic_of_a_task_stays_in_its_grant() {
    let seen = Seen::default();
    on_runtime(2, {
        let seen = seen.clone();
        move || {
            let seen = seen.clone();
            async move {
                let throws = |name| ThrowsOnDrop(seen.clone(), name);
                let handles = under(nothing(), || async {
                    // Results nobody takes, and what they panic with. The
                    // last panics again when it is dropped, and again.
                    let d = throws("result, detached");
                    drop(giong::spawn(async move { d }));
                    let d = throws("result, detached, on another worker");
                    // Not done while there is a handle, which would drop it.
                    let (go, wait) = giong::sync::oneshot::channel::<()>();
                    let far = move || async move {
                        wait.await.unwrap();
                        d
                    };
                    drop(giong::handle().spawn_on(1, far));
                    go.send(()).unwrap();
                    let s = seen.clone();
                    drop(giong::spawn(async move { throw(&s, "panic, detached", 2) }));
                    // Handles that leave the grant.
                    let (s, t) = (seen.clone(), seen.clone());
                    let d = throws("task, aborted");
                    let e = throws("result of a handle");
                    let f = throws("result of a remote handle");
                    let h = giong::handle();
                    Ok((
                        giong::spawn(async move { throw(&s, "panic, awaited", 0) }),
                        h.spawn_on(1, move || async move { throw(&t, "panic, remote", 0) }),
                        giong::spawn(async move {
                            let _d = d;
                            std::future::pending::<()>().await
                        }),
                        giong::spawn(async move { e }),
                        h.spawn_on(1, move || async move { f }),
                    ))
                })
                .await
                .unwrap();
                let (awaited, remote, aborted, result, remote_result) = handles;
                let caught = |e: giong::JoinError| e.try_into_panic().unwrap();
                a_message::<()>(awaited.await.map_err(caught));
                a_message::<()>(remote.await.map_err(caught));
                aborted.abort();
                a_message(aborted.await.map_err(caught));
                until(|| result.is_finished() && remote_result.is_finished()).await;
                drop_outside(result);
                drop_outside(remote_result);
                until(|| seen.count("result, detached, on another worker") == 1).await;
            }
        }
    });
    // Of the values that panic when they are dropped the last is forgotten.
    seen.all_refused(&[
        "result, detached",
        "result, detached, on another worker",
        "panic, detached",
        "panic, detached",
        "panic, awaited",
        "panic, remote",
        "task, aborted",
        "result of a handle",
        "result of a remote handle",
    ]);
}

/// The panic of a task that granted work awaits itself is its own: it gets
/// the value the task panicked with.
#[test]
fn a_panic_of_a_task_is_whole_inside_its_grant() {
    giong::block_on(async {
        let inside = async {
            let e = giong::spawn(async { std::panic::panic_any(7_u32) }).await;
            let task = e.unwrap_err().try_into_panic().unwrap();
            assert_eq!(*task.downcast::<u32>().unwrap(), 7);
            let e = giong::spawn_blocking(|| std::panic::panic_any(8_u32)).await;
            let closure = e.unwrap_err().try_into_panic().unwrap();
            assert_eq!(*closure.downcast::<u32>().unwrap(), 8);
            // Also under a further grant.
            let task = giong::spawn(async { std::panic::panic_any(9_u32) });
            let e = under(nothing(), || async { Ok::<_, io::Error>(task.await) }).await?;
            let task = e.unwrap_err().try_into_panic().unwrap();
            assert_eq!(*task.downcast::<u32>().unwrap(), 9);
            Ok::<_, io::Error>(())
        };
        under(nothing(), || inside).await.unwrap();
    });
}

/// The same for closures on a lane: one that ran, and one that never does.
#[test]
fn a_panic_of_a_lane_closure_stays_in_its_grant() {
    let seen = Seen::default();
    // A lane of one thread, which one of the closures must not end.
    let runtime = giong::Builder::new().workers(1).max_blocking_threads(1);
    let all = seen.clone();
    let run = move |_| {
        let seen = all.clone();
        async move {
            let throws = |name| ThrowsOnDrop(seen.clone(), name);
            let (free, held) = std::sync::mpsc::channel::<()>();
            let busy = giong::spawn_blocking(move || held.recv());
            let (result, awaited, aborted) = under(nothing(), || async {
                let d = throws("result, detached");
                drop(giong::spawn_blocking(move || d));
                let s = seen.clone();
                drop(giong::spawn_blocking(move || {
                    throw(&s, "panic, detached", 2)
                }));
                let d = throws("result of a handle");
                let result = giong::spawn_blocking(move || d);
                let s = seen.clone();
                let awaited = giong::spawn_blocking(move || throw(&s, "panic, awaited", 0));
                let d = throws("closure, aborted");
                let aborted = giong::spawn_blocking(move || drop(d));
                Ok::<_, io::Error>((result, awaited, aborted))
            })
            .await
            .unwrap();
            assert!(aborted.abort());
            free.send(()).unwrap();
            busy.await.unwrap().unwrap();
            let caught = |e: giong::JoinError| e.try_into_panic().unwrap();
            a_message::<()>(awaited.await.map_err(caught));
            drop_outside(result);
            // The lane still works, and has dropped the closure by then.
            giong::spawn_blocking(|| ()).await.unwrap();
            giong::handle().shutdown();
        }
    };
    runtime.build().unwrap().run(run).unwrap();
    seen.all_refused(&[
        "result, detached",
        "panic, detached",
        "panic, detached",
        "result of a handle",
        "panic, awaited",
        "closure, aborted",
    ]);
}

/// The same for what a scope keeps until somebody takes it: the value of its
/// body, and of a child.
#[test]
fn a_panic_of_a_value_a_scope_keeps_stays_in_its_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let throws = |name| ThrowsOnDrop(seen.clone(), name);
        let d = throws("output");
        panics_outside(async move {
            let scope = Scope::new();
            let work = async {
                let _h = scope.spawn(async {
                    giong::yield_now().await;
                    Err::<(), _>(io::Error::other("failed"))
                });
                Ok(d)
            };
            let _ = under(nothing(), || scope.run(work)).await;
        })
        .await;
        let handle = Mutex::new(None);
        let outer = Scope::new();
        let start = async {
            let d = throws("child's value");
            *handle.lock().unwrap() = Some(outer.spawn(async move { Ok(d) }));
            Ok(())
        };
        outer.run(under(nothing(), || start)).await.unwrap();
        drop_outside(handle);
    });
    seen.all_refused(&["output", "child's value"]);
}

/// The same for a waker of granted code, which giong calls and drops where
/// the other end of a channel is.
#[test]
fn a_panic_of_a_waker_stays_in_its_grant() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Wake, Waker};

    /// Panics when it is called, and when it is dropped.
    struct Throws(ThrowsOnDrop);
    impl Wake for Throws {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            throw(&self.0 .0, "called", 0);
        }
    }

    let seen = Seen::default();
    giong::block_on(async {
        // Polls `f` under a grant of nothing with a waker of its own.
        async fn waits<F: Future + Unpin>(mut f: F, seen: &Seen, name: &'static str) -> F {
            let waker = Arc::new(Throws(ThrowsOnDrop(seen.clone(), name)));
            let poll = async {
                let waker = Waker::from(waker);
                let polled = Pin::new(&mut f).poll(&mut Context::from_waker(&waker));
                assert!(polled.is_pending());
                Ok::<_, io::Error>(())
            };
            under(nothing(), || poll).await.unwrap();
            f
        }
        let (tx, rx) = giong::sync::oneshot::channel::<()>();
        // Who drops it, or calls it, serves others too: not even the message
        // gets there.
        drop((waits(rx, &seen, "dropped").await, tx));
        let task = giong::spawn(giong::yield_now());
        let task = waits(task, &seen, "called, then dropped").await;
        until(|| task.is_finished()).await;
    });
    seen.all_refused(&["dropped", "called", "called, then dropped"]);
}

/// A waker that panics when it is called.
struct Panics;

impl std::task::Wake for Panics {
    fn wake(self: Arc<Self>) {
        panic!("a waker of granted work");
    }
}

/// What granted work leaves with a timer or the driver may panic when it is
/// called or dropped there: that ends no worker, on which others run too.
#[test]
fn a_panic_of_what_a_worker_keeps_ends_no_worker() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let seen = Seen::default();
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let silent = TcpStream::connect(to).await.unwrap();
        let stream = listener.accept().await.unwrap();
        let mut timer = Box::pin(giong::time::sleep(Duration::from_millis(100)));
        let work = async {
            let waker = Waker::from(Arc::new(Panics));
            let polled = timer.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
            let buffer = Buffer(Vec::with_capacity(64), ThrowsOnDrop(seen.clone(), "buffer"));
            let read = stream.read(buffer);
            let none = giong::time::timeout(Duration::from_millis(1), read).await;
            assert!(none.is_err());
            Ok::<_, io::Error>(())
        };
        under(nothing(), || work).await.unwrap();
        // The timer fired, and the driver dropped the buffer, while this ran.
        giong::time::sleep(Duration::from_millis(105)).await;
        until(|| seen.len() == 1).await;
        timer.await;
        drop(silent);
    });
    seen.all_refused(&["buffer"]);
}

/// The same for what a companion crate does under the grants an object of
/// its own was made under.
#[test]
fn a_panic_under_the_grants_an_object_was_made_under_stays_there() {
    let seen = Seen::default();
    giong::block_on(async {
        let made = async { Ok::<_, io::Error>(giong::companion::MadeUnder::new()) };
        let made = &under(nothing(), || made).await.unwrap();
        let call = std::panic::AssertUnwindSafe(|| made.call(|| throw(&seen, "call", 0)));
        a_message(std::panic::catch_unwind(call));
        let (s, m) = (seen.clone(), made.clone());
        panics_outside(async move { m.run(async { throw(&s, "future", 0) }).await }).await;
        // A future of the object that is dropped before its end.
        let d = TriesOnDrop(seen.clone(), "dropped");
        drop(made.run(async move { drop(d) }));
        let d = ThrowsOnDrop(seen.clone(), "dropped, panicked");
        drop_outside(made.run(async move { drop(d) }));
    });
    seen.all_refused(&["call", "future", "dropped", "dropped, panicked"]);
}

/// A buffer to read into that drops a `T` with it.
struct Buffer<T>(Vec<u8>, #[allow(dead_code)] T);

// SAFETY: the bytes are the `Vec`'s, on the heap.
unsafe impl<T: 'static> giong::IoBuf for Buffer<T> {
    fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
}

// SAFETY: as above, and passed on to the `Vec`.
unsafe impl<T: 'static> giong::IoBufMut for Buffer<T> {
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
    fn capacity(&self) -> usize {
        self.0.capacity()
    }
    unsafe fn set_init(&mut self, n: usize) {
        // SAFETY: the caller's promise.
        unsafe { self.0.set_len(n) };
    }
}

/// A buffer of granted work that the kernel still uses when the operation is
/// dropped is dropped by the driver later, and has the grant there.
#[test]
fn a_buffer_the_driver_drops_has_the_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let silent = TcpStream::connect(to).await.unwrap();
        let stream = listener.accept().await.unwrap();
        let read = async {
            let buffer = Buffer(Vec::with_capacity(64), TriesOnDrop(seen.clone(), "buffer"));
            let read = stream.read(buffer);
            let none = giong::time::timeout(Duration::from_millis(1), read).await;
            assert!(none.is_err());
            Ok::<_, io::Error>(())
        };
        under(nothing(), || read).await.unwrap();
        until(|| seen.len() == 1).await;
        drop(silent);
    });
    seen.all_refused(&["buffer"]);
}

/// Work that starts itself again under the grant it runs under, as a job
/// that comes round does, has that grant in force once, however often it came
/// round; so have two that start each other.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_grant_in_force_already_is_not_added_again() {
    use std::future::Future;
    use std::pin::Pin;

    /// Runs under the grants in turn, `left` times, each time as a task
    /// started by the one before; then says which grants are in force.
    fn round(
        grants: [Grant; 2],
        left: usize,
        end: giong::sync::oneshot::Sender<Vec<String>>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(async move {
            if left == 0 {
                let live = grant::live();
                let _ = end.send(live.iter().map(|g| g.label().to_owned()).collect());
                return;
            }
            let [this, next] = grants;
            let again = round([next, this.clone()], left - 1, end);
            let run = async {
                let innermost = grant::live().pop().unwrap();
                assert_eq!(innermost.label(), this.label());
                refused(TcpListener::bind("127.0.0.1:0"));
                drop(giong::spawn(again));
                Ok::<_, io::Error>(())
            };
            under(this.clone(), || run).await.unwrap();
        })
    }

    giong::block_on(async {
        let [a, b] = ["a", "b"].map(|l| Grant::builder(l).build().unwrap());
        for (grants, outermost_first) in [
            ([a.clone(), a.clone()], vec!["a"]),
            ([a, b], vec!["a", "b"]),
        ] {
            let (tx, rx) = giong::sync::oneshot::channel();
            drop(giong::spawn(round(grants, 40, tx)));
            assert_eq!(rx.await.unwrap(), outermost_first);
        }
    });
}

/// A scope is a value granted code can be handed: a child it starts in a
/// scope around its own grant runs in that scope, and keeps the grant.
#[test]
fn a_child_of_an_outer_scope_keeps_the_grant_it_was_started_under() {
    let seen = Seen::default();
    giong::block_on(async {
        let target = Untouched::new();
        let port = target.port;
        let outer = Scope::new();
        outer
            .run(async {
                under(nothing(), || async {
                    let _h = outer.spawn(async {
                        seen.note("outer child", try_to_connect(port).await);
                        Ok(())
                    });
                    Ok::<_, io::Error>(())
                })
                .await?;
                // What the scope starts itself is not held.
                let own = outer.spawn(async { Ok(!giong::companion::active()) });
                assert!(own.await);
                Ok(())
            })
            .await
            .unwrap();
        target.check();
    });
    seen.all_refused(&["outer child"]);
}

/// A scope shared by two tasks under different grants: a child one of them
/// starts and the other runs has what both allow.
#[test]
fn a_child_started_under_one_grant_and_run_under_another_has_both() {
    let seen = Seen::default();
    giong::block_on(async {
        let (a, b) = (Untouched::new(), Untouched::new());
        let (a_port, b_port) = (a.port, b.port);
        let only = |label: &str, port| {
            Grant::builder(label)
                .connect(&format!("127.0.0.1:{port}"))
                .build()
                .unwrap()
        };
        let shared = Rc::new(Scope::new());
        let (started, wait) = giong::sync::oneshot::channel::<()>();
        let runs = shared.clone();
        let runner = under(only("a", a_port), || async {
            Ok(giong::spawn(async move {
                // Holds the scope open until the child is in it.
                runs.run(async {
                    wait.await.unwrap();
                    Ok::<_, io::Error>(())
                })
                .await
            }))
        })
        .await
        .unwrap();
        giong::yield_now().await;
        let s = seen.clone();
        under(only("b", b_port), || async {
            let _h = shared.spawn(async move {
                s.note("a's port", try_to_connect(a_port).await);
                s.note("b's port", try_to_connect(b_port).await);
                Ok(())
            });
            Ok::<_, io::Error>(())
        })
        .await
        .unwrap();
        started.send(()).unwrap();
        runner.await.unwrap().unwrap();
        a.check();
        b.check();
    });
    seen.all_refused(&["a's port", "b's port"]);
}

/// A runtime started by granted code on a lane thread (a worker thread
/// cannot start one) has the grant on every worker.
#[test]
fn a_runtime_started_on_a_lane_thread_keeps_the_grant() {
    let seen = Seen::default();
    giong::block_on(async {
        let target = Untouched::new();
        let port = target.port;
        under(nothing(), || async {
            let s = seen.clone();
            giong::spawn_blocking(move || {
                let b = s.clone();
                giong::block_on(async move { b.note("block_on", try_to_connect(port).await) });
                on_runtime(2, move || {
                    let s = s.clone();
                    async move {
                        s.note("run", try_to_connect(port).await);
                        let other = s.clone();
                        // The worker's own context, not this task's.
                        giong::handle()
                            .spawn_on(1, move || async move {
                                other.note("other worker", try_to_connect(port).await)
                            })
                            .await
                            .unwrap();
                    }
                });
            })
            .await
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        target.check();
    });
    seen.all_refused(&["block_on", "run", "other worker"]);
}

/// What a companion crate made outside the grant (a pool, say) works in such
/// a runtime as in any: the tasks it starts there run under the grants it was
/// made under, which are none, and are dropped so. Those of the work itself
/// have the work's.
#[test]
fn a_runtime_that_granted_code_started_runs_a_pools_tasks_under_the_pools_grants() {
    /// Tries to connect when it is dropped.
    struct Last(u16, Arc<Mutex<Vec<Option<Code>>>>);
    impl Drop for Last {
        fn drop(&mut self) {
            let to = std::net::SocketAddr::from(([127, 0, 0, 1], self.0));
            let got = giong::grant::check(giong::grant::Effect::connect(to));
            let got = got.err().and_then(|e| error::code(&e));
            self.1.lock().unwrap().push(got);
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    giong::block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pool = giong::companion::MadeUnder::new();
        let last = seen.clone();
        under(nothing(), || async {
            giong::spawn_blocking(move || {
                giong::block_on(async move {
                    let opens = pool.call(|| giong::spawn(try_to_connect(port)));
                    assert_eq!(opens.await.unwrap(), None);
                    let own = giong::spawn(try_to_connect(port));
                    assert_eq!(own.await.unwrap(), Some(Code::GrantDenied));
                    // Ended by itself, and aborted.
                    for (made, waits) in [(Some(&pool), false), (Some(&pool), true), (None, true)] {
                        let last = Last(port, last.clone());
                        let start = || {
                            giong::spawn(async move {
                                let _last = last;
                                if waits {
                                    std::future::pending::<()>().await;
                                }
                            })
                        };
                        let task = match made {
                            Some(pool) => pool.call(start),
                            None => start(),
                        };
                        giong::yield_now().await;
                        task.abort();
                        let _ = task.await;
                    }
                })
            })
            .await
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    });
    let seen = seen.lock().unwrap();
    assert_eq!(*seen, [None, None, Some(Code::GrantDenied)]);
}

/// A task that is sent to such a runtime through its handle runs under the
/// grants of whoever sends it: not beside those of the runtime, nor under
/// those where the sender has none.
#[test]
fn a_task_sent_to_a_runtime_of_granted_code_has_its_senders_grants() {
    async fn sent(to: &giong::Handle, port: u16) -> [Option<Code>; 2] {
        let one = to.spawn_on(1, move || try_to_connect(port));
        let two = to.spawn_balanced(move || try_to_connect(port));
        [one.await.unwrap(), two.await.unwrap()]
    }

    giong::block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let runtime = giong::Builder::new().workers(2).build().unwrap();
        let to = runtime.handle();
        let pool = giong::companion::MadeUnder::new();
        let runs = under(nothing(), || async {
            let run = || runtime.run(|_| async { giong::shutdown_signal().await });
            Ok(giong::spawn_blocking(run))
        });
        let runs = runs.await.unwrap();

        assert_eq!(sent(&to, port).await, [None; 2]);
        let one = Grant::builder("one server").connect(&format!("127.0.0.1:{port}"));
        let one = one.build().unwrap();
        assert_eq!(one.scope(|| sent(&to, port)).await, [None; 2]);
        let refused = Some(Code::GrantDenied);
        assert_eq!(nothing().scope(|| sent(&to, port)).await, [refused; 2]);
        // What a pool made outside starts there for work under a grant.
        let opens = nothing().scope(|| async {
            let open = || to.spawn_on(1, move || try_to_connect(port));
            pool.call(open).await.unwrap()
        });
        assert_eq!(opens.await, None);

        to.shutdown();
        runs.await.unwrap().unwrap();
    });
}

// ---------------------------------------------------------------- network

/// Nothing connects, listens or sends under a grant that allows nothing.
#[test]
fn no_network_under_a_grant_of_nothing() {
    giong::block_on(async {
        let target = Untouched::new();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], target.port));
        let inbox = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        inbox.set_nonblocking(true).unwrap();
        let to = inbox.local_addr().unwrap();
        under(nothing(), || async {
            refused(TcpStream::connect(addr).await);
            refused(TcpStream::connect(("localhost", target.port)).await);
            // An IPv4 address in its IPv6 form is the same address.
            let mapped = std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped();
            refused(TcpStream::connect((mapped, target.port)).await);
            refused(giong::net::lookup_host("localhost:1").await);
            refused(TcpListener::bind("127.0.0.1:0"));
            refused(TcpListener::bind_balanced("127.0.0.1:0"));
            refused(UdpSocket::bind(addr));
            let socket = UdpSocket::bind("127.0.0.1:0")?;
            refused(socket.connect(to));
            refused(socket.send_to(b"out".to_vec(), to).await.0);
            #[cfg(feature = "unstable-udp-offload")]
            {
                let options = giong::net::SendOptions::new();
                refused(socket.send_to_with(b"out".to_vec(), to, &options).await.0);
                refused(socket.send_segments_to(b"out".to_vec(), to, 1, 0).await.0);
            }
            Ok(())
        })
        .await
        .unwrap();
        target.check();
        let e = inbox.recv(&mut [0; 8]).expect_err("a datagram was sent");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    });
}

/// Granted code may make its own [`Resolver`]: it says which address a name
/// has, which is the caller's word, not the system's. It must not turn a
/// rule for a name into a rule for any address, nor send its queries
/// anywhere.
#[test]
fn a_resolver_of_the_code_is_not_the_systems() {
    giong::block_on(async {
        let target = Untouched::new();
        let port = target.port;
        let g = Grant::builder("by-name")
            .connect(&format!("api.example.com:{port}"))
            .connect(&format!("localhost:{port}"))
            .build()
            .unwrap();
        // A DNS server of the code's own, which must hear nothing.
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let server_addr = server.local_addr().unwrap();
        under(g, || async {
            // 127.0.0.2 is an address no rule here allows; the hosts
            // text says the granted name has it.
            let forged = ResolverConfig::parse("", "127.0.0.2 api.example.com localhost");
            for name in ["api.example.com", "localhost"] {
                let _ = Resolver::new(forged.clone()).lookup_ip(name).await;
            }
            refused(TcpStream::connect(("127.0.0.2", port)).await);
            // Its queries would go to the code's own server, with a
            // granted name as the message.
            let own = ResolverConfig::parse("", "")
                .nameservers([server_addr])
                .timeout(Duration::from_millis(50))
                .attempts(1);
            refused(Resolver::new(own).lookup_ip("api.example.com").await);
            Ok(())
        })
        .await
        .unwrap();
        target.check();
        let e = server.recv(&mut [0; 512]).expect_err("a query was sent");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    });
}

/// The system's configuration with a name server of the code's own is not
/// the system's either.
#[test]
fn the_systems_configuration_with_a_server_of_the_code_is_not_the_systems() {
    /// Says that every name has the address 10.255.255.1.
    async fn answer(server: UdpSocket) {
        while let Ok((query, from)) = server.recv_from().await {
            // The header, and the question: a name and four bytes.
            let name = query[12..].iter().position(|&b| b == 0).unwrap();
            let end = 12 + name + 5;
            let mut reply = query[..end].to_vec();
            reply[2..12].copy_from_slice(&[0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0]);
            if reply[end - 3] == 1 {
                reply[7] = 1;
                reply.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 10, 255, 255, 1]);
            }
            let _ = server.send_to(reply, from).await;
        }
    }
    giong::block_on(async {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = server.local_addr().unwrap();
        drop(giong::spawn(answer(server)));
        let g = Grant::builder("by-name")
            .connect_private("api.example.com:9")
            .connect(&format!("127.0.0.1:{}", at.port()))
            .build()
            .unwrap();
        let work = async {
            let own = ResolverConfig::system()?.nameservers([at]);
            let ips = Resolver::new(own).lookup_ip("api.example.com").await?;
            let ip: std::net::IpAddr = "10.255.255.1".parse().unwrap();
            assert_eq!(ips, [ip]);
            // What a connect there checks.
            refused(grant::check(Effect::connect((ip, 9).into())));
            Ok(())
        };
        under(g, || work).await.unwrap();
    });
}

/// A name of the operator's own resolver that leads to a metadata service is
/// refused, in whichever form the address is written.
#[test]
fn a_granted_name_does_not_lead_to_a_metadata_service() {
    giong::block_on(async {
        for (ip, taken) in [
            ("169.254.169.254", false),
            ("::ffff:169.254.169.254", false),
            ("fd00:ec2::254", false),
            ("fd00:ec2::23", false),
            ("fd20:ce::254", false),
            ("100.100.100.200", false),
            ("168.63.129.16", false),
            ("192.0.0.192", false),
            ("64:ff9b::c000:c0", false),
            ("fd00:a9fe:a9fe::1", false),
            ("64:ff9b::a9fe:a9fe", false),
            ("::127.0.0.1", false),
            ("2002:a9fe:a9fe::1", false),
            ("::ffff:0:a9fe:a9fe", false),
            ("64:ff9b::c000:207", true),
            ("192.0.2.7", true),
        ] {
            let hosts = format!("{ip} api.example.com");
            let resolver = Resolver::new(ResolverConfig::parse("", &hosts));
            let g = Grant::builder("by-name").connect("api.example.com:80");
            let work = async {
                let found = resolver.lookup_ip("api.example.com").await;
                let connect = grant::check(Effect::connect(
                    (ip.parse::<std::net::IpAddr>().unwrap(), 80).into(),
                ));
                if taken {
                    assert_eq!(found?, [ip.parse::<std::net::IpAddr>().unwrap()]);
                    connect?;
                } else {
                    refused(found);
                    refused(connect);
                }
                Ok::<_, io::Error>(())
            };
            under(g.build().unwrap(), || work).await.expect(ip);
        }
    });
}

/// A grant in audit mode takes any address of a name, for itself alone: the
/// grant inside it still refuses a name that leads to this machine.
#[test]
fn an_audit_grant_around_opens_no_special_address() {
    giong::block_on(async {
        let target = Untouched::new();
        let port = target.port;
        let audit = || Grant::builder("audit").audit().build().unwrap();
        let by_name = || {
            let g = Grant::builder("by-name").connect("app.localhost:*");
            g.build().unwrap()
        };
        let work = || async move {
            refused(TcpStream::connect(("app.localhost", port)).await);
            refused(giong::net::lookup_host(("app.localhost", port)).await);
            Ok::<_, io::Error>(())
        };
        for (outer, inner) in [(audit(), by_name()), (by_name(), audit())] {
            let inside = async { under(inner, work).await };
            under(outer, || inside).await.unwrap();
        }
        target.check();
    });
}

/// What an audit grant would refuse for the address a name leads to is in the
/// journal, as what it would refuse for the name is: the rule that is missing
/// is found before the audit ends.
#[cfg(feature = "unstable-grants")]
#[test]
fn an_audit_tells_of_a_name_that_leads_here() {
    let _journal = JOURNAL.write().unwrap_or_else(|e| e.into_inner());
    let (l, port) = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    };
    let audit = |rule: Option<u16>| {
        let g = Grant::builder("leads here")
            .connect("app.localhost:*")
            .audit();
        let g = rule.iter().fold(g, |g, port| {
            g.connect(&format!("127.0.0.1:{port}"))
                .connect(&format!("[::1]:{port}"))
        });
        g.build().unwrap()
    };
    giong::block_on(async {
        for (rule, said) in [(None, true), (Some(port), false)] {
            let g = audit(rule);
            let work = async {
                TcpStream::connect(("app.localhost", port)).await?;
                giong::net::lookup_host(("app.localhost", port)).await?;
                Ok::<_, io::Error>(())
            };
            under(g.clone(), || work).await.unwrap();
            assert_eq!(g.stats().audited >= 2, said, "{:?}", g.stats());
            assert_eq!(g.stats().refused, 0);
        }
        let to = format!("app.localhost -> 127.0.0.1:{port}");
        let journal = grant::recent_decisions();
        // Another test may have had the port before, under a grant of its own.
        let ours = |d: &&grant::Decision| d.grant == "leads here" && d.target == to;
        let of_it: Vec<_> = journal.iter().filter(ours).collect();
        assert_eq!(of_it.len(), 2, "{of_it:?}");
        for d in of_it {
            assert_eq!((d.effect, d.verdict), ("resolve", grant::Verdict::Audited));
        }
    });
    drop(l);
}

/// The companion crates connect once more to the address a name led to: only
/// under grants that allow the name, and that it leads there.
#[test]
fn an_address_reached_by_name_needs_the_name() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        for host in ["localhost", "app.localhost"] {
            let (_, reached) = TcpStream::reach(host, port).await.unwrap();
            let reached = &reached.unwrap();
            let again = |g: Grant| async {
                let work = async { Ok::<_, io::Error>(reached.connect().await) };
                under(g, || work).await.unwrap()
            };
            refused(again(nothing()).await);
            let named = Grant::builder("by name").connect(&format!("{host}:{port}"));
            let named = again(named.build().unwrap()).await;
            if host == "localhost" {
                named.unwrap();
            } else {
                refused(named);
            }
        }
    });
}

/// A name the grant does not allow is never asked for.
#[test]
fn a_refused_name_is_not_looked_up() {
    giong::block_on(async {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        // Made outside the grant, where it may name its server.
        let resolver = Resolver::new(
            ResolverConfig::parse("", "")
                .nameservers([server.local_addr().unwrap()])
                .timeout(Duration::from_millis(50))
                .attempts(1),
        );
        under(nothing(), || async {
            refused(resolver.lookup_ip("api.example.com").await);
            refused(giong::net::lookup_host("api.example.com:80").await);
            refused(TcpStream::connect("api.example.com:80").await);
            Ok(())
        })
        .await
        .unwrap();
        let e = server.recv(&mut [0; 512]).expect_err("a query was sent");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    });
}

/// Work may have itself refused by a grant of its own, which is gone when it
/// is done, as often as it takes to push the rest out of the journal: the
/// grant it was given counts each of them.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_refusal_counts_for_the_grant_around() {
    let given = Grant::builder("given").connect("127.0.0.1:*");
    let given = given.build().unwrap();
    let watch = Grant::builder("watch").audit().build().unwrap();
    let work = async {
        let own = nothing();
        let tries = async {
            for port in 1..=3 {
                assert!(try_to_connect(port).await.is_some());
            }
            Ok::<_, io::Error>(())
        };
        under(own.clone(), || tries).await?;
        assert!(try_to_listen().is_some());
        Ok::<_, io::Error>(own.stats().refused)
    };
    let own = giong::block_on(under(watch.clone(), || under(given.clone(), || work)));
    assert_eq!((own.unwrap(), given.stats().refused), (3, 4));
    assert_eq!(watch.stats(), Default::default(), "it refuses nothing");
}

/// The effects libraries report themselves.
#[test]
fn check_refuses_every_effect() {
    giong::block_on(async {
        under(nothing(), || async {
            let addr = "192.0.2.1:80".parse().unwrap();
            let path = "/tmp/x";
            for effect in [
                Effect::connect(addr),
                Effect::connect_unix(path),
                Effect::listen(addr),
                Effect::read(path),
                Effect::write(path),
                Effect::run(&std::process::Command::new("sh")),
            ] {
                refused(grant::check(effect));
            }
            refused(giong::companion::check_name("example.com", 80));
            refused(
                Resolver::new(ResolverConfig::system()?)
                    .lookup_ip("example.com")
                    .await,
            );
            Ok(())
        })
        .await
        .unwrap();
    });
}

// ------------------------------------------------------------------ files

#[cfg(unix)]
mod files {
    use super::*;
    use giong::fs::{self, File, Root};
    use giong::grant::Access;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// Two directories side by side: `inside`, which a grant covers, and
    /// `outside`, which none does.
    ///
    /// ```text
    /// inside/in.txt        outside/victim.txt
    /// inside/sub/deep.txt  outside/dir/
    /// inside/out         -> ../outside
    /// inside/file        -> ../outside/victim.txt
    /// inside/near        -> in.txt
    /// ```
    struct Tree {
        base: PathBuf,
        inside: PathBuf,
        outside: PathBuf,
    }

    impl Tree {
        fn new(name: &str) -> Self {
            // The paths of sockets are short, and that of the temporary
            // directory of macOS is not.
            let temp = match cfg!(target_os = "macos") {
                true => "/tmp".into(),
                false => std::env::temp_dir(),
            };
            let base = temp.join(format!("giong-escape-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("inside/sub")).unwrap();
            std::fs::create_dir_all(base.join("outside/dir")).unwrap();
            let base = std::fs::canonicalize(base).unwrap();
            let (inside, outside) = (base.join("inside"), base.join("outside"));
            std::fs::write(inside.join("in.txt"), b"in").unwrap();
            std::fs::write(inside.join("sub/deep.txt"), b"deep").unwrap();
            std::fs::write(outside.join("victim.txt"), b"victim").unwrap();
            symlink("../outside", inside.join("out")).unwrap();
            symlink("../outside/victim.txt", inside.join("file")).unwrap();
            symlink("in.txt", inside.join("near")).unwrap();
            Tree {
                base,
                inside,
                outside,
            }
        }

        /// A grant of `inside` for reading and writing.
        fn read_write(&self) -> Grant {
            Grant::builder("inside")
                .files(&self.inside, Access::ReadWrite)
                .build()
                .unwrap()
        }

        /// That nothing outside was touched.
        #[track_caller]
        fn check_outside(&self) {
            let mut names: Vec<_> = std::fs::read_dir(&self.outside)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, ["dir", "victim.txt"]);
            let victim = std::fs::read(self.outside.join("victim.txt")).unwrap();
            assert_eq!(victim, b"victim");
            assert_eq!(
                std::fs::read_dir(self.outside.join("dir")).unwrap().count(),
                0
            );
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// A thread that swaps two entries of a directory, over and over, until
    /// it is dropped: each exchange is one system call, so that a path meets
    /// one or the other at every moment.
    struct Swapper {
        stop: Arc<AtomicBool>,
        swaps: Arc<AtomicU64>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Swapper {
        fn new(a: &Path, b: &Path) -> Self {
            use std::os::unix::ffi::OsStrExt;
            let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            let (a, b) = (c(a), c(b));
            let (stop, swaps) = (Arc::<AtomicBool>::default(), Arc::<AtomicU64>::default());
            let (stopped, counter) = (stop.clone(), swaps.clone());
            let (tell, held) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                // What is tried meanwhile fills the journal.
                let _journal = JOURNAL.read().unwrap_or_else(|e| e.into_inner());
                tell.send(()).unwrap();
                while !stopped.load(Ordering::Relaxed) {
                    // SAFETY: two valid C strings.
                    #[cfg(target_os = "macos")]
                    let r = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
                    // The system call itself: musl has no function for it.
                    // SAFETY: two valid C strings.
                    #[cfg(target_os = "linux")]
                    let r = unsafe {
                        libc::syscall(
                            libc::SYS_renameat2,
                            libc::AT_FDCWD,
                            a.as_ptr(),
                            libc::AT_FDCWD,
                            b.as_ptr(),
                            libc::RENAME_EXCHANGE,
                        )
                    };
                    assert_eq!(r, 0, "{}", io::Error::last_os_error());
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            });
            held.recv().unwrap();
            let thread = Some(thread);
            Self {
                stop,
                swaps,
                thread,
            }
        }

        fn swaps(&self) -> u64 {
            let thread = self.thread.as_ref().expect("until dropped");
            assert!(!thread.is_finished(), "the swaps failed");
            self.swaps.load(Ordering::Relaxed)
        }
    }

    impl Drop for Swapper {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let ended = self.thread.take().map(|t| t.join());
            assert!(std::thread::panicking() || matches!(ended, Some(Ok(()))));
        }
    }

    /// Every operation on `path`, each of which must be refused. `from` is
    /// a file the grant covers, for renames onto the path.
    async fn all_refused(path: &Path, from: &Path) {
        refused(File::open(path).await);
        refused(File::create(path).await);
        refused(fs::read(path).await);
        refused(fs::write(path, b"changed".to_vec()).await);
        refused(File::options().append(true).open(path).await);
        refused(fs::metadata(path).await);
        refused(fs::symlink_metadata(path).await);
        refused(fs::remove_file(path).await);
        refused(fs::remove_dir(path).await);
        refused(fs::create_dir(path).await);
        refused(fs::rename(path, from).await);
        refused(fs::rename(from, path).await);
        refused(fs::read_dir(path).await);
        refused(Root::new(path).await);
    }

    /// Nothing by path under a grant that allows nothing.
    #[test]
    fn no_files_under_a_grant_of_nothing() {
        let t = Tree::new("nothing");
        giong::block_on(async {
            let root = Root::new(&t.outside).await.unwrap();
            under(nothing(), || async {
                all_refused(&t.outside.join("victim.txt"), &t.outside.join("new")).await;
                all_refused(&t.outside.join("dir"), &t.outside.join("new")).await;
                all_refused(&t.outside.join("new"), &t.outside.join("victim.txt")).await;
                refused(root.open("victim.txt").await);
                refused(root.create("new").await);
                refused(root.read("victim.txt").await);
                refused(root.metadata("victim.txt").await);
                refused(root.open_root("dir").await);
                Ok(())
            })
            .await
            .unwrap();
        });
        t.check_outside();
    }

    /// `observe::open_file` and `read_file` (hidden, for giong's own crates)
    /// open the files they are for under any grant, and every other path as
    /// `fs::read` does. `keep_file` keeps no other one: what it has kept is
    /// open to every grant.
    #[test]
    fn a_figure_of_the_process_is_not_any_file() {
        use giong::observe::{keep_file, open_file, read_file};
        let t = Tree::new("memory");
        giong::block_on(async {
            under(nothing(), || async {
                for path in [
                    t.outside.join("victim.txt"),
                    PathBuf::from("/proc/version"),
                    PathBuf::from("/proc/self/environ"),
                    PathBuf::from("/proc/self/../version"),
                    PathBuf::from("/sys/fs/cgroup/cgroup.procs"),
                    PathBuf::from("/sys/fs/cgroup/../../../proc/version"),
                    PathBuf::from("/sys/fs/cgroup/not-ours/memory.max"),
                ] {
                    keep_file(&path);
                    refused(open_file(&path));
                    refused(read_file(&path));
                }
                Ok(())
            })
            .await
            .unwrap();
            under(t.read_write(), || async {
                use std::io::Read;
                let mut text = String::new();
                open_file(&t.inside.join("in.txt"))?.read_to_string(&mut text)?;
                assert_eq!(text, "in");
                assert_eq!(read_file(&t.inside.join("in.txt"))?, "in");
                for link in ["file", "near", "out/victim.txt"] {
                    refused(open_file(&t.inside.join(link)));
                    refused(read_file(&t.inside.join(link)));
                }
                refused(open_file(&t.outside.join("victim.txt")));
                Ok(())
            })
            .await
            .unwrap();
        });
        t.check_outside();
    }

    /// The files that say how much memory is left, and what else the process
    /// tells of itself, are open to a server that starts under a grant, and
    /// its grant is not told of them.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_figures_of_the_process_need_no_rule() {
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let mut paths = vec!["/proc/meminfo".into(), "/proc/uptime".into()];
        for name in ["cgroup", "limits", "stat", "status"] {
            paths.push(Path::new("/proc/self").join(name));
        }
        for line in own.lines() {
            let (controllers, dir) = line.split_once(':').unwrap().1.split_once(':').unwrap();
            let (root, names) = match controllers {
                "" => (
                    "/sys/fs/cgroup",
                    &["memory.max", "memory.current", "cpu.max", "pids.max"][..],
                ),
                "memory" => (
                    "/sys/fs/cgroup/memory",
                    &["memory.limit_in_bytes", "memory.usage_in_bytes"][..],
                ),
                _ => continue,
            };
            // Outside of its cgroup namespace the process has no other.
            let dir = if dir.contains("/..") { "/" } else { dir };
            // Its own cgroup, and the root of them all.
            for dir in [
                Path::new(root).join(dir.trim_start_matches('/')),
                root.into(),
            ] {
                paths.extend(names.iter().map(|name| dir.join(name)));
                paths.push(dir.join("memory.stat"));
            }
        }
        let grant = nothing();
        giong::block_on(async {
            under(grant.clone(), || async {
                for path in &paths {
                    // Not each is there, on every machine.
                    let there = std::fs::File::open(path).map_err(|e| e.kind());
                    let opened = giong::observe::open_file(path).map_err(|e| e.kind());
                    assert_eq!(opened.is_ok(), there.is_ok(), "{path:?}: {opened:?}");
                    let read = giong::observe::read_file(path);
                    assert_eq!(read.is_ok(), there.is_ok(), "{path:?}: {read:?}");
                }
                Ok(())
            })
            .await
            .unwrap();
        });
        #[cfg(feature = "unstable-grants")]
        assert_eq!(grant.stats().refused, 0);
    }

    /// Paths that lead out of the granted directory: through a link on the
    /// way, a link at the end, `..` past a link, and `..` alone.
    #[test]
    fn no_path_leads_out_of_a_granted_directory() {
        let t = Tree::new("paths");
        // Absolute and into /proc, whose links are of the kernel's making.
        symlink(&t.outside, t.inside.join("abs")).unwrap();
        #[cfg(target_os = "linux")]
        let procs = {
            use std::os::fd::AsRawFd;
            symlink("/proc/self/root", t.inside.join("root")).unwrap();
            symlink("/proc/self/fd", t.inside.join("fds")).unwrap();
            let dir = std::fs::File::open(&t.outside).unwrap();
            let fd = dir.as_raw_fd();
            let rest = t.outside.strip_prefix("/").unwrap().join("victim.txt");
            let paths = [
                t.inside.join("root").join(rest),
                t.inside.join(format!("fds/{fd}/victim.txt")),
                PathBuf::from(format!("/proc/self/fd/{fd}/victim.txt")),
            ];
            (dir, paths)
        };
        giong::block_on(async {
            under(t.read_write(), || async {
                let from = t.inside.join("in.txt");
                let out = |p: &str| t.inside.join(p);
                let mut paths = vec![
                    out("out/victim.txt"),
                    out("out/new"),
                    out("out/dir"),
                    out("abs/victim.txt"),
                    out("../outside/victim.txt"),
                    out("sub/../../outside/victim.txt"),
                    t.outside.join("victim.txt"),
                    t.outside.join("../outside/victim.txt"),
                    PathBuf::from(format!("{}-not", t.inside.display())),
                ];
                #[cfg(target_os = "linux")]
                paths.extend(procs.1.iter().cloned());
                // To the kernel `out/..` is the directory that holds
                // `outside`, whatever it reads like. Where giong takes a `..`
                // by the text, it is `inside`, and has no such directories.
                let up = ["out/../outside/victim.txt", "out/../inside/in.txt"].map(out);
                if cfg!(target_os = "linux") {
                    paths.extend(up);
                } else {
                    for path in &up {
                        for done in [
                            File::open(path).await.map(drop),
                            File::create(path).await.map(drop),
                            fs::metadata(path).await.map(drop),
                            fs::remove_file(path).await,
                            fs::create_dir(path).await,
                            fs::rename(path, &from).await,
                            fs::rename(&from, path).await,
                        ] {
                            assert_eq!(done.unwrap_err().kind(), io::ErrorKind::NotFound);
                        }
                    }
                }
                for path in &paths {
                    all_refused(path, &from).await;
                }
                // A link at the end is refused where it would be
                // followed, and is itself where it would not.
                for link in ["file", "near"] {
                    let link = out(link);
                    refused(File::open(&link).await);
                    refused(File::create(&link).await);
                    refused(fs::metadata(&link).await);
                    assert!(fs::symlink_metadata(&link).await?.is_symlink());
                }
                // With a slash after it, a link is what it points to.
                let slash = PathBuf::from(format!("{}/", out("out").display()));
                refused(fs::metadata(&slash).await);
                let itself = fs::symlink_metadata(&slash).await;
                if cfg!(target_os = "linux") {
                    refused(itself);
                } else {
                    // By the text, which has no slash.
                    assert!(itself?.is_symlink());
                }
                assert!(fs::remove_dir(&slash).await.is_err());
                assert!(fs::create_dir(&slash).await.is_err());
                assert!(fs::remove_file(&slash).await.is_err());
                // The links are the granted directory's own.
                fs::rename(out("file"), out("sub/moved")).await?;
                fs::remove_file(out("sub/moved")).await?;
                fs::remove_file(out("out")).await?;
                Ok(())
            })
            .await
            .unwrap();
        });
        t.check_outside();
        assert_eq!(std::fs::read(t.inside.join("in.txt")).unwrap(), b"in");
    }

    /// What the grant allows still works: every operation beneath the
    /// directory, however its path is written.
    #[test]
    fn a_granted_directory_works_by_every_path() {
        let t = Tree::new("allowed");
        giong::block_on(async {
            under(t.read_write(), || async {
                let to = |p: &str| PathBuf::from(format!("{}{p}", t.inside.display()));
                fs::create_dir(to("/a")).await?;
                fs::create_dir(to("/a/b/")).await?;
                fs::write(to("/a/b/f"), b"f".to_vec()).await?;
                for p in [
                    "/a/b/f",
                    "//a//b/f",
                    "/./a/./b/f",
                    "/a/../a/b/f",
                    "/sub/../a/b/f",
                ] {
                    assert_eq!(fs::read(to(p)).await?, b"f", "{p}");
                    assert_eq!(fs::metadata(to(p)).await?.len(), 1, "{p}");
                    assert!(fs::symlink_metadata(to(p)).await?.is_file(), "{p}");
                    fs::rename(to(p), to("/g")).await?;
                    fs::rename(to("//g"), to(p)).await?;
                }
                for p in ["", "/", "/.", "/a/.."] {
                    assert!(fs::metadata(to(p)).await?.is_dir(), "{p}");
                    assert!(fs::symlink_metadata(to(p)).await?.is_dir(), "{p}");
                    // What `mkdir -p` relies on.
                    let e = fs::create_dir(to(p)).await.unwrap_err();
                    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{p}: {e}");
                }
                let e = fs::remove_dir(to("/a")).await.unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::DirectoryNotEmpty, "{e}");
                let e = fs::remove_file(to("/a/missing")).await.unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
                let e = fs::metadata(to("/no/such")).await.unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
                let e = fs::remove_file(to("/in.txt/")).await.unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::NotADirectory, "{e}");
                fs::remove_file(to("/a/b/f")).await?;
                fs::remove_dir(to("/a/b/")).await?;
                fs::remove_dir(to("/a")).await?;
                let mut entries = fs::read_dir(&t.inside).await?;
                while let Some(entry) = entries.next_entry().await? {
                    entry.metadata().await?;
                }
                Ok(())
            })
            .await
            .unwrap();
        });
        t.check_outside();
    }

    /// The granted directory itself is an entry of its parent, which is not
    /// granted: it cannot be removed or moved, nor something moved onto it.
    #[test]
    fn the_granted_directory_itself_stays_where_it_is() {
        let t = Tree::new("itself");
        let empty = t.base.join("empty");
        std::fs::create_dir(&empty).unwrap();
        giong::block_on(async {
            let g = Grant::builder("two")
                .files(&t.inside, Access::ReadWrite)
                .files(&empty, Access::ReadWrite)
                .build()
                .unwrap();
            under(g, || async {
                refused(fs::remove_dir(&empty).await);
                refused(fs::remove_dir(empty.join("")).await);
                refused(fs::rename(&empty, t.inside.join("taken")).await);
                refused(fs::rename(t.inside.join("sub"), &empty).await);
                // `.` names it too; the kernel refuses that by itself.
                let dot = PathBuf::from(format!("{}/.", empty.display()));
                assert!(fs::remove_dir(&dot).await.is_err());
                assert!(fs::rename(&dot, t.inside.join("taken")).await.is_err());
                Ok(())
            })
            .await
            .unwrap();
        });
        assert!(empty.is_dir());
        assert!(t.inside.join("sub/deep.txt").exists());
        assert!(!t.inside.join("taken").exists());
        t.check_outside();
    }

    /// Reading is not writing: nothing in a directory granted for reading
    /// changes.
    #[test]
    fn a_directory_granted_for_reading_does_not_change() {
        let t = Tree::new("read-only");
        giong::block_on(async {
            let g = Grant::builder("ro")
                .files(&t.inside, Access::ReadOnly)
                .build()
                .unwrap();
            under(g, || async {
                let file = t.inside.join("in.txt");
                let new = t.inside.join("new");
                refused(File::create(&new).await);
                refused(File::options().read(true).write(true).open(&file).await);
                // Flags that write without the access mode saying so.
                let truncate = File::options().read(true).custom_flags(libc::O_TRUNC);
                refused(truncate.open(&file).await);
                let create = File::options().read(true).custom_flags(libc::O_CREAT);
                refused(create.open(&new).await);
                refused(fs::remove_file(&file).await);
                refused(fs::remove_dir(t.inside.join("sub")).await);
                refused(fs::create_dir(&new).await);
                refused(fs::rename(&file, &new).await);
                let root = Root::new(&t.inside).await?;
                refused(root.create("new").await);
                // A descriptor opened for reading stays one.
                let open = File::open(&file).await?;
                assert!(open.write_at(b"x".to_vec(), 0).await.0.is_err());
                assert_eq!(fs::read(&file).await?, b"in");
                Ok(())
            })
            .await
            .unwrap();
        });
        assert!(!t.inside.join("new").exists());
        assert_eq!(std::fs::read(t.inside.join("in.txt")).unwrap(), b"in");
    }

    /// Nor does something come in from a directory that is granted for
    /// writing, or go there: a rename changes both.
    #[test]
    fn a_rename_needs_both_directories_for_writing() {
        let t = Tree::new("rename-ro");
        giong::block_on(async {
            let g = Grant::builder("one-each")
                .files(&t.inside, Access::ReadWrite)
                .files(&t.outside, Access::ReadOnly)
                .build()
                .unwrap();
            under(g, || async {
                let (a, b) = (t.inside.join("in.txt"), t.outside.join("victim.txt"));
                refused(fs::rename(&a, t.outside.join("new")).await);
                refused(fs::rename(&a, &b).await);
                refused(fs::rename(&b, t.inside.join("new")).await);
                refused(fs::rename(&b, &a).await);
                Ok(())
            })
            .await
            .unwrap();
        });
        t.check_outside();
        assert_eq!(std::fs::read(t.inside.join("in.txt")).unwrap(), b"in");
        assert!(!t.inside.join("new").exists());
    }

    /// A grant in audit mode refuses nothing, but it does not loosen the
    /// grant around it.
    #[test]
    fn an_audit_grant_inside_a_grant_changes_nothing() {
        let t = Tree::new("audit");
        giong::block_on(async {
            let audit = || Grant::builder("audit").audit().build().unwrap();
            under(t.read_write(), || async {
                under(audit(), || async {
                    let from = t.inside.join("in.txt");
                    all_refused(&t.inside.join("out/victim.txt"), &from).await;
                    all_refused(&t.outside.join("victim.txt"), &from).await;
                    assert_eq!(fs::read(&from).await?, b"in");
                    Ok(())
                })
                .await
            })
            .await
            .unwrap();
            t.check_outside();
            // Alone, it lets everything through, links included.
            under(audit(), || async {
                let through = t.inside.join("out/victim.txt");
                assert_eq!(fs::read(&through).await?, b"victim");
                assert_eq!(fs::metadata(&through).await?.len(), 6);
                fs::rename(&through, t.inside.join("taken")).await?;
                Ok(())
            })
            .await
            .unwrap();
        });
        assert!(t.inside.join("taken").exists());
    }

    /// Held by the tests that change the process's directory, which every
    /// thread shares.
    static CWD: Mutex<()> = Mutex::new(());

    /// A relative path is checked and used from the directory the process
    /// is in then, and a [`Root`] stays the directory it was opened on.
    #[test]
    fn a_change_of_directory_leads_nowhere() {
        let _one = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::current_dir().unwrap();
        let t = Tree::new("chdir");
        // `inside` for writing, `ro` for reading.
        let ro = t.base.join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::write(ro.join("kept"), b"kept").unwrap();
        giong::block_on(async {
            let g = Grant::builder("two")
                .files(&t.inside, Access::ReadWrite)
                .files(&ro, Access::ReadOnly)
                .build()
                .unwrap();
            under(g, || async {
                std::env::set_current_dir(&t.inside)?;
                assert_eq!(fs::read("in.txt").await?, b"in");
                assert_eq!(fs::read("sub/../in.txt").await?, b"in");
                assert!(fs::metadata("./sub").await?.is_dir());
                fs::create_dir("made").await?;
                fs::remove_dir("sub/../made").await?;
                std::env::set_current_dir(&t.outside)?;
                all_refused(Path::new("victim.txt"), &t.inside.join("in.txt")).await;
                all_refused(Path::new("dir"), &t.inside.join("in.txt")).await;
                assert_eq!(fs::read("../inside/in.txt").await?, b"in");
                std::env::set_current_dir(t.inside.join("sub"))?;
                all_refused(
                    Path::new("../../outside/victim.txt"),
                    &t.inside.join("in.txt"),
                )
                .await;
                // A root of the directory granted for reading, by a
                // relative path; then somewhere writing is granted.
                std::env::set_current_dir(&ro)?;
                let root = Root::new(".").await?;
                std::env::set_current_dir(&t.inside)?;
                refused(root.create("new").await);
                refused(root.create("kept").await);
                assert_eq!(root.read("kept").await?, b"kept");
                Ok(())
            })
            .await
            .unwrap();
        });
        std::env::set_current_dir(home).unwrap();
        t.check_outside();
        assert_eq!(std::fs::read(ro.join("kept")).unwrap(), b"kept");
        assert_eq!(std::fs::read_dir(&ro).unwrap().count(), 1);
    }

    /// Runs the test `files::name` in a process of its own, for what belongs
    /// to a whole process. True in that process, which is to do the test, and
    /// false in this one once it has passed there.
    #[cfg(target_os = "linux")]
    fn in_a_process_of_its_own(name: &str) -> bool {
        const CHILD: &str = "GIONG_GRANT_ESCAPE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let name = format!("files::{name}");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "child failed: {said}\n{why}"
        );
        eprint!("{why}");
        false
    }

    /// Runs `work` while another thread switches the working directory of the
    /// process between `a` and `b`: in a process of its own.
    #[cfg(target_os = "linux")]
    fn between<T>(a: &Path, b: &Path, work: impl FnOnce() -> T) -> T {
        let dirs = [a, b];
        std::env::set_current_dir(a).unwrap();
        let done = AtomicBool::new(false);
        let result = std::thread::scope(|threads| {
            threads.spawn(|| {
                for dir in dirs.iter().cycle() {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    std::env::set_current_dir(dir).unwrap();
                }
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            done.store(true, Ordering::Relaxed);
            result
        });
        result.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    }

    /// The directory that the process works in is gone (a deploy removed the
    /// release it was started in): a relative path has no absolute one that a
    /// rule could be compared with, and is refused by each grant that refuses
    /// anything, also by one around a grant in audit mode.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_that_is_gone_leads_nowhere() {
        if !in_a_process_of_its_own("a_directory_that_is_gone_leads_nowhere") {
            return;
        }
        let t = Tree::new("cwd-gone");
        let gone = t.base.join("gone");
        std::fs::create_dir(&gone).unwrap();
        let tries = || async {
            all_refused(Path::new("../outside/victim.txt"), &t.inside.join("in.txt")).await;
            all_refused(Path::new("../outside/new"), &t.inside.join("in.txt")).await;
            refused(Root::new("..").await);
            refused(grant::check(Effect::read("../outside/victim.txt")));
            let read = giong::companion::read_granted(Path::new("../outside/victim.txt"));
            refused(read);
        };
        let audit = Grant::builder("audit").audit().build().unwrap();
        std::env::set_current_dir(&gone).unwrap();
        std::fs::remove_dir(&gone).unwrap();
        std::env::current_dir().expect_err("the directory is gone");
        giong::block_on(async {
            t.read_write().scope(tries).await;
            let outer = t.read_write();
            outer.scope(|| audit.scope(tries)).await;
            // Alone it refuses nothing, and the path is used as it is: Linux
            // still knows what the directory was in.
            let read = audit.scope(|| fs::read("../outside/victim.txt"));
            match read.await {
                Ok(read) => assert_eq!(read, b"victim"),
                Err(e) => assert!(!grant::is_refusal(&e), "{e}"),
            }
        });
        t.check_outside();
    }

    /// The directory of the process changes while a relative path is used:
    /// the socket connected to is the one that was checked.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_change_of_directory_during_a_connect_reaches_no_other_socket() {
        use giong::net::UnixStream;
        use std::os::unix::net::UnixListener;

        if !in_a_process_of_its_own(
            "a_change_of_directory_during_a_connect_reaches_no_other_socket",
        ) {
            return;
        }
        let t = Tree::new("chdir-connect");
        let [granted, other] = [&t.inside, &t.outside].map(|dir| {
            let listener = UnixListener::bind(dir.join("s")).unwrap();
            listener.set_nonblocking(true).unwrap();
            listener
        });
        let g = Grant::builder("inside")
            .connect_unix(t.inside.join("s"))
            .build();
        let g = g.unwrap();
        let reached = between(&t.inside, &t.outside, move || {
            giong::block_on(under(g, || async move {
                let mut reached = 0;
                for _ in 0..5_000 {
                    match UnixStream::connect("s").await {
                        Ok(_) => reached += 1,
                        Err(e) => drop(refused::<()>(Err(e))),
                    }
                    while granted.accept().is_ok() {}
                    let e = other.accept().expect_err("something connected");
                    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
                }
                Ok::<_, io::Error>(reached)
            }))
        });
        assert!(reached.unwrap() > 0);
        std::fs::remove_file(t.outside.join("s")).unwrap();
        t.check_outside();
    }

    /// The same for a [`Root`]: what it lets work do is what the rule for the
    /// directory it holds says.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_change_of_directory_during_an_open_gives_no_root_another_name() {
        if !in_a_process_of_its_own(
            "a_change_of_directory_during_an_open_gives_no_root_another_name",
        ) {
            return;
        }
        let t = Tree::new("chdir-root");
        let g = Grant::builder("two")
            .files(&t.inside, Access::ReadWrite)
            .files(&t.outside, Access::ReadOnly)
            .build()
            .unwrap();
        let made = between(&t.inside, &t.outside, || {
            giong::block_on(under(g, || async {
                let mut made = 0;
                for _ in 0..2_000 {
                    match Root::new(".").await?.create("made").await {
                        Ok(_) => made += 1,
                        Err(e) => drop(refused::<()>(Err(e))),
                    }
                }
                Ok::<_, io::Error>(made)
            }))
        });
        assert!(made.unwrap() > 0);
        t.check_outside();
    }

    /// What the rules allow by a path's text and the kernel then refuses,
    /// because a link on the way leads elsewhere, is a refusal like any
    /// other: it is counted, and in the journal under the path as given.
    #[cfg(feature = "unstable-grants")]
    #[cfg(target_os = "linux")]
    #[test]
    fn a_planted_link_is_in_the_journal() {
        use giong::net::{UnixListener, UnixStream};

        let _journal = JOURNAL.write().unwrap_or_else(|e| e.into_inner());
        let t = Tree::new("journal");
        // A socket when the grant is built, and a link by the time of the
        // connect.
        let app = t.base.join("app.sock");
        let first = std::os::unix::net::UnixListener::bind(&app).unwrap();
        let [g, around] = ["journal", "around"].map(|label| {
            let g = Grant::builder(label).files(&t.inside, Access::ReadWrite);
            g.connect_unix(&app).build().unwrap()
        });
        std::fs::remove_file(&app).unwrap();
        symlink("outside/other.sock", &app).unwrap();
        drop(first);

        let (t, stats) = (&t, || (g.stats().allowed, g.stats().refused));
        /// Tries `work` on `path`, which must be refused once and written
        /// down as `effect` on that path.
        async fn once<T>(
            effect: &str,
            path: &Path,
            stats: impl Fn() -> (u64, u64),
            work: impl std::future::Future<Output = io::Result<T>>,
        ) {
            let (allowed, refusals) = stats();
            refused(work.await);
            assert_eq!(stats(), (allowed, refusals + 1), "{effect} {path:?}");
            let last = grant::recent_decisions().pop().unwrap();
            let said = (last.effect, Path::new(&last.target), last.verdict);
            assert_eq!(said, (effect, path, grant::Verdict::Refused));
            assert_eq!(last.grant, "journal");
        }
        let work = async {
            let file = &t.inside.join("file");
            let (there, new) = (&t.inside.join("out/victim.txt"), &t.inside.join("out/new"));
            let up = &t.inside.join("sub/../../outside/victim.txt");
            once("open", file, stats, File::open(file)).await;
            once("open", there, stats, File::open(there)).await;
            once("open", up, stats, File::open(up)).await;
            once("open for writing", new, stats, File::create(new)).await;
            const META: &str = "read the metadata of";
            once(META, there, stats, fs::metadata(there)).await;
            once("create the directory", new, stats, fs::create_dir(new)).await;
            once("remove", there, stats, fs::remove_file(there)).await;
            let kept = &t.inside.join("in.txt");
            // Two effects, of which the grant allows one.
            refused(fs::rename(kept, new).await);
            let last = grant::recent_decisions().pop().unwrap();
            assert_eq!(
                (last.effect, Path::new(&last.target)),
                ("rename to", new.as_path())
            );
            let bind = async { UnixListener::bind(new) };
            once("bind a Unix socket at", new, stats, bind).await;
            once("connect to", &app, stats, UnixStream::connect(&app)).await;
            Ok::<_, io::Error>(())
        };
        // A grant around this one, with the same rules, counts them too.
        giong::block_on(under(around.clone(), || under(g.clone(), || work))).unwrap();
        assert_eq!(around.stats().refused, g.stats().refused);
        t.check_outside();
    }

    /// Work under a grant that adds an audit grant of its own reads what that
    /// one let through: not where a link leads, which the grant around it
    /// does not say either.
    #[cfg(feature = "unstable-grants")]
    #[cfg(unix)]
    #[test]
    fn an_audit_grant_inside_does_not_tell_where_a_link_leads() {
        let _journal = JOURNAL.write().unwrap_or_else(|e| e.into_inner());
        let t = Tree::new("audit-link");
        let link = t.inside.join("link");
        symlink(t.outside.join("victim.txt"), &link).unwrap();
        let work = async {
            let own = Grant::builder("own").audit().build()?;
            let open = async {
                refused(giong::companion::granted_file(&link));
                Ok::<_, io::Error>(())
            };
            under(own, || open).await?;
            Ok::<_, io::Error>(grant::recent_decisions())
        };
        let told = giong::block_on(under(nothing(), || work)).unwrap();
        let told: Vec<_> = told.iter().map(|d| Path::new(&d.target)).collect();
        assert_eq!(told, [&link, &link]);
    }

    /// A path that ends in `..` leaves the deepest rule it goes through for
    /// the one of the directory above.
    #[test]
    fn a_path_that_ends_in_the_parent_directory_is_of_the_rule_there() {
        let t = Tree::new("ends-in-parent");
        let sub = t.inside.join("sub");
        let g = Grant::builder("deeper first")
            .files(&sub, Access::ReadWrite)
            .files(&t.inside, Access::ReadOnly);
        let read = async { fs::read_dir(sub.join("..")).await.map(drop) };
        giong::block_on(under(g.build().unwrap(), || read)).unwrap();
    }

    /// A short relative path is how a socket is bound and reached in a
    /// directory whose own path is too long for a socket's address.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_relative_socket_path_works_in_a_long_directory() {
        use giong::net::{UnixDatagram, UnixListener, UnixStream};

        let _one = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::current_dir().unwrap();
        let t = Tree::new("long");
        let dir = t.inside.join("d".repeat(120));
        std::fs::create_dir(&dir).unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let app = Path::new("app.sock");
        let r = giong::block_on(async {
            let bind = async {
                drop(UnixDatagram::bind("log.sock")?);
                UnixListener::bind(app)
            };
            let g = Grant::builder("long").files(&dir, Access::ReadWrite);
            let listener = under(g.build()?, || bind).await?;
            assert_eq!(listener.local_addr()?.as_pathname(), Some(app));
            let connect = async {
                for path in [app, &dir.join(app)] {
                    let client = UnixStream::connect(path).await?;
                    drop((client, soon(listener.accept()).await?));
                }
                Ok(())
            };
            let g = Grant::builder("long").connect_unix(dir.join(app));
            under(g.build()?, || connect).await
        });
        std::env::set_current_dir(home).unwrap();
        r.unwrap();
        assert!(dir.join("app.sock").exists() && dir.join("log.sock").exists());
    }

    /// A directory of the granted tree swapped for a link to outside, and
    /// back, while operations go through it: whichever they meet, nothing
    /// outside changes. The check and the operation are one.
    #[test]
    fn a_directory_swapped_for_a_link_leads_nowhere() {
        let t = Tree::new("swap");
        // `flip` is a directory like `outside`, and `other` a link to it.
        let (flip, other) = (t.inside.join("flip"), t.inside.join("other"));
        std::fs::create_dir(&flip).unwrap();
        symlink("../outside", &other).unwrap();
        let swapper = Swapper::new(&flip, &other);
        giong::block_on(async {
            under(t.read_write(), || async {
                let mut round = 0;
                // A few hundred operations with swaps among them.
                while round < 300 || swapper.swaps() < 300 {
                    round += 1;
                    let _ = fs::remove_file(flip.join("victim.txt")).await;
                    let _ = fs::remove_dir(flip.join("dir")).await;
                    let _ = fs::write(flip.join("victim.txt"), b"x".to_vec()).await;
                    let _ = fs::create_dir(flip.join("new")).await;
                    let _ = fs::rename(flip.join("victim.txt"), t.inside.join("got")).await;
                    let _ = fs::rename(t.inside.join("got"), flip.join("new2")).await;
                    if let Ok(meta) = fs::metadata(flip.join("victim.txt")).await {
                        assert_ne!(meta.len(), 6, "the stat of the file outside");
                    }
                    let _ = fs::remove_file(flip.join("new2")).await;
                }
                Ok(())
            })
            .await
            .unwrap();
        });
        drop(swapper);
        t.check_outside();
    }

    /// A grant built inside another, on a directory whose parent is swapped
    /// for a link and back meanwhile: whichever the build met, what the new
    /// grant holds is a directory of the outer one.
    #[test]
    fn a_grant_built_during_a_swap_stays_in_the_outer_one() {
        let t = Tree::new("nested-swap");
        let (flip, other) = (t.inside.join("flip"), t.inside.join("other"));
        std::fs::create_dir_all(flip.join("dir")).unwrap();
        std::fs::write(flip.join("dir/who"), b"inside").unwrap();
        std::fs::write(t.outside.join("dir/who"), b"outside").unwrap();
        symlink("../outside", &other).unwrap();
        let swapper = Swapper::new(&flip, &other);
        giong::block_on(async {
            under(t.read_write(), || async {
                let (mut built, mut read) = (0, 0);
                while built < 3000 || read == 0 || swapper.swaps() < 3000 {
                    let inner = Grant::builder("inner")
                        .files(flip.join("dir"), Access::ReadWrite)
                        .build();
                    let Ok(inner) = inner.inspect_err(|e| {
                        // The link, or neither of the two.
                        assert_eq!(error::code(e), Some(Code::GrantInvalid), "{e}");
                        assert!(!e.to_string().contains("outside"), "{e}");
                    }) else {
                        continue;
                    };
                    built += 1;
                    let got = under(inner, || fs::read(flip.join("dir/who"))).await;
                    if let Ok(who) = got {
                        assert_eq!(who, b"inside", "after {built} grants");
                        read += 1;
                    }
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// A file that a companion crate is named (in a database URL, say) is the
    /// one in the directory the grant was built for, also when another
    /// directory has taken its name.
    #[test]
    fn a_library_reads_in_the_directory_that_was_granted() {
        let t = Tree::new("library-moved");
        let (dir, moved) = (t.inside.clone(), t.base.join("moved"));
        let grant = t.read_write();
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(moved.join("ca.pem"), "granted").unwrap();
        std::fs::write(dir.join("ca.pem"), "another").unwrap();
        let read = async { giong::companion::read_granted(&dir.join("ca.pem")) };
        let read = giong::block_on(under(grant, || read));
        assert_eq!(read.unwrap(), b"granted");
    }

    /// What the companion crates do by path (a file named in a database URL,
    /// a private key, the socket files of giong-mcp and of a hand-over) meets
    /// the directory that was checked, whatever takes its place meanwhile.
    #[test]
    fn a_library_reads_and_binds_in_the_directory_that_was_checked() {
        use std::io::Read;

        let t = Tree::new("library-swap");
        let dir = t.inside.join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("victim.txt"), b"inside").unwrap();
        let swapper = Swapper::new(&dir, &t.inside.join("out"));
        giong::block_on(async {
            under(t.read_write(), || async {
                // A refusal is a swap that was met.
                let (mut read, mut made, mut denied) = (0, 0, 0);
                let known = |e: io::Error| match error::code(&e) {
                    Some(Code::GrantDenied) => 1,
                    code => panic!("{code:?}: {e}"),
                };
                // No socket is made there on macOS, which has no name for an
                // open directory: this work may write to the one above.
                let some = if cfg!(target_os = "linux") { 300 } else { 0 };
                while read < 300 || made < some || denied == 0 || swapper.swaps() < 3000 {
                    match giong::companion::granted_file(&dir.join("victim.txt")) {
                        Ok(file) => {
                            let mut text = String::new();
                            file.expect("a grant is in force")
                                .read_to_string(&mut text)?;
                            assert_eq!(text, "inside", "after {read} files");
                            read += 1;
                        }
                        Err(e) => denied += known(e),
                    }
                    match giong::companion::EntryAt::new(&dir.join("new.sock"), "create") {
                        Ok(entry) => {
                            assert_eq!(entry.real(), entry.path());
                            let bound = entry.with(|path| {
                                let bound = std::os::unix::net::UnixListener::bind(path);
                                drop(bound?);
                                std::fs::rename(path, path.with_extension("old"))
                            });
                            match bound {
                                // With or without a swap.
                                Err(e) if some == 0 => _ = known(e),
                                bound => made += bound.map(|()| 1)?,
                            }
                        }
                        Err(e) => denied += known(e),
                    }
                }
                assert!(some > 0 || made == 0);
                Ok(())
            })
            .await
            .unwrap();
        });
        drop(swapper);
        t.check_outside();
    }

    /// Operations dropped at any point close what they opened: the
    /// directories on the way are descriptors of their own.
    #[test]
    fn a_dropped_operation_leaves_nothing_open() {
        use std::future::{poll_fn, Future};
        use std::pin::Pin;
        use std::task::Poll;

        let t = Tree::new("dropped");
        // Descriptors of this process on something in the tree.
        #[cfg(target_os = "macos")]
        let open = || {
            use std::os::unix::ffi::OsStrExt;
            let leads = |fd| {
                let mut path = [0_u8; libc::PATH_MAX as usize];
                // SAFETY: the place for the path has the size this writes.
                let r = unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) };
                let end = path.iter().position(|b| *b == 0)?;
                let path = std::ffi::OsStr::from_bytes(&path[..end]);
                (r == 0).then(|| PathBuf::from(path))
            };
            let there = (0..1024).filter_map(leads);
            there.filter(|p| p.starts_with(&t.base)).count()
        };
        #[cfg(target_os = "linux")]
        let open = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
                .filter(|p| p.starts_with(&t.base))
                .count()
        };
        giong::block_on(async {
            let g = t.read_write();
            assert_eq!(open(), 1, "the grant's own");
            under(g, || async {
                let to = |p: &str| t.inside.join("sub").join(p);
                for polls in [1, 1, 1, 2, 2, 3, 4, 5, 6] {
                    let ops: [Pin<Box<dyn Future<Output = ()>>>; 7] = [
                        Box::pin(async { drop(fs::remove_file(to("a")).await) }),
                        Box::pin(async { drop(fs::remove_dir(to("b")).await) }),
                        Box::pin(async { drop(fs::create_dir(to("c")).await) }),
                        Box::pin(async { drop(fs::rename(to("a"), to("d")).await) }),
                        Box::pin(async { drop(fs::metadata(to("deep.txt")).await) }),
                        Box::pin(async { drop(fs::symlink_metadata(to("a")).await) }),
                        Box::pin(async { drop(fs::write(to("a"), b"a".to_vec()).await) }),
                    ];
                    for mut op in ops {
                        let mut left = polls;
                        poll_fn(|cx| {
                            let done = op.as_mut().poll(cx).is_ready();
                            left -= 1;
                            if done || left == 0 {
                                return Poll::Ready(());
                            }
                            Poll::Pending
                        })
                        .await;
                    }
                }
                // What was still going ends by itself.
                let give_up = std::time::Instant::now() + Duration::from_secs(60);
                while open() != 1 {
                    assert!(std::time::Instant::now() < give_up, "{} open", open());
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                Ok(())
            })
            .await
            .unwrap();
        });
        assert_eq!(open(), 0);
    }

    /// A Unix socket is a file where it is bound and where it is connected
    /// to: no path leads either out of what is granted.
    #[test]
    fn unix_sockets_stay_where_they_are_granted() {
        #[cfg(target_os = "linux")]
        use giong::net::UnixDatagram;
        use giong::net::{UnixListener, UnixStream};
        use std::os::unix::net as std_unix;

        let t = Tree::new("unix");
        let granted = t.inside.join("app.sock");
        // To the kernel `inside/out/..` is `base`; by the text, `inside`.
        let (twisted, other) = (t.inside.join("out/../app.sock"), t.base.join("app.sock"));
        let other = std_unix::UnixListener::bind(&other).unwrap();
        other.set_nonblocking(true).unwrap();
        let outside = std_unix::UnixListener::bind(t.base.join("outside.sock")).unwrap();
        outside.set_nonblocking(true).unwrap();
        let inbox = std_unix::UnixDatagram::bind(t.base.join("inbox.sock")).unwrap();
        inbox.set_nonblocking(true).unwrap();
        giong::block_on(async {
            let connects = Grant::builder("connects").connect_unix(&granted);
            let connects = connects.build().unwrap();
            let listener = under(t.read_write(), || async {
                // Bound through a link, by `..` past one, and outside.
                let up = t.inside.join("out/../outside/new.sock");
                let e = UnixListener::bind(&up).err().unwrap();
                match cfg!(target_os = "linux") {
                    true => drop(refused::<()>(Err(e))),
                    // By the text: `inside` has no such directory.
                    false => assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}"),
                }
                #[cfg(target_os = "linux")]
                refused(UnixDatagram::bind(&up));
                for path in [t.inside.join("out/new.sock"), t.outside.join("new.sock")] {
                    refused(UnixListener::bind(&path));
                    #[cfg(target_os = "linux")]
                    refused(UnixDatagram::bind(&path));
                }
                // Where it is granted: beneath the directory, however that is
                // written.
                #[cfg(target_os = "linux")]
                drop(UnixDatagram::bind(t.inside.join("sub/dgram.sock"))?);
                UnixListener::bind(t.inside.join("sub/../app.sock"))
            });
            let listener = listener.await.unwrap();
            under(connects, || async {
                refused(UnixStream::connect(t.inside.join("out/new.sock")).await);
                refused(UnixStream::connect(t.base.join("outside.sock")).await);
                #[cfg(target_os = "linux")]
                {
                    let datagram = UnixDatagram::unbound()?;
                    let to = t.base.join("inbox.sock");
                    refused(datagram.connect(&to));
                    refused(datagram.send_to(b"out".to_vec(), &to).await.0);
                    refused(datagram.send_to_with_fds(b"out".to_vec(), &[], &to).await.0);
                }
                let client = UnixStream::connect(&twisted).await?;
                drop((client, soon(listener.accept()).await?));
                Ok(())
            })
            .await
            .unwrap();
        });
        for l in [&other, &outside] {
            let e = l.accept().expect_err("something connected");
            assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        }
        let e = inbox.recv(&mut [0; 8]).expect_err("a datagram was sent");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        t.check_outside();
    }

    /// macOS has no name for an open directory, so a socket is bound by its
    /// path: only where no work under a grant could lead that elsewhere.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_socket_is_bound_where_no_work_can_lead_its_path_elsewhere() {
        use giong::net::UnixListener;

        let t = Tree::new("by-path");
        let nowhere = |path: &str| {
            let path = t.inside.join(path);
            let e = refused(UnixListener::bind(&path)).to_string();
            assert!(e.contains("do this in the granted directory itself"), "{e}");
            assert!(!path.exists());
        };
        let work = || async {
            nowhere("sub/a.sock");
            let bound = UnixListener::bind(t.inside.join("a.sock"))?;
            let addr = bound.local_addr()?;
            assert_eq!(addr.as_pathname(), Some(&*t.inside.join("a.sock")));
            // Another grant whose work may put a link in the place of `inside`.
            let above = Grant::builder("above").files(&t.base, Access::ReadWrite);
            Ok((bound, above))
        };
        giong::block_on(async {
            let g = t.read_write();
            let (_bound, above) = under(g.clone(), work).await.unwrap();
            let above = above.build().unwrap();
            let work = || async {
                nowhere("b.sock");
                Ok(())
            };
            under(g.clone(), work).await.unwrap();
            drop(above);
            let work = || async { UnixListener::bind(t.inside.join("b.sock")).map(drop) };
            under(g, work).await.unwrap();
        });
        t.check_outside();
    }

    /// `bind` takes a path and no directory. One that leads through a
    /// directory the work may write to is made in the directory that was
    /// checked: a link that takes its place meanwhile leads no socket file
    /// outside, not even one that nothing listens on.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_bound_during_a_swap_stays_inside() {
        use giong::net::{UnixDatagram, UnixListener};
        use std::os::unix::fs::FileTypeExt;

        let t = Tree::new("bind-swap");
        let dir = t.inside.join("dir");
        std::fs::create_dir(&dir).unwrap();
        let swapper = Swapper::new(&dir, &t.inside.join("out"));
        giong::block_on(async {
            under(t.read_write(), || async {
                let (mut bound, mut through_the_link) = (0, 0);
                let mut i = 0;
                while bound < 200 || through_the_link < 200 || swapper.swaps() < 1000 {
                    i += 1;
                    let path = dir.join(format!("{i}.sock"));
                    let made = match i % 2 {
                        0 => UnixListener::bind(&path).map(drop),
                        _ => UnixDatagram::bind(&path).map(drop),
                    };
                    match made {
                        Ok(()) => bound += 1,
                        Err(e) => {
                            refused(Err::<(), _>(e));
                            through_the_link += 1;
                        }
                    }
                    // As many as it says are in the directory, whichever
                    // name that has now.
                    if i % 100 == 0 {
                        t.check_outside();
                    }
                }
                drop(swapper);
                let dirs = [&dir, &t.inside.join("out")];
                let real = dirs.into_iter().find(|d| !d.is_symlink()).unwrap();
                let made = std::fs::read_dir(real).unwrap();
                let sockets = made.filter(|e| {
                    let kind = e.as_ref().unwrap().file_type().unwrap();
                    kind.is_socket()
                });
                assert_eq!(sockets.count(), bound);
                Ok(())
            })
            .await
            .unwrap();
        });
        t.check_outside();
    }

    /// A socket is bound by a descriptor of its directory. It says that its
    /// address is the path that was asked for, where it is reached; its peers
    /// see what the kernel was given.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bound_socket_has_the_address_it_was_given() {
        use giong::net::{UnixDatagram, UnixListener, UnixStream};
        use std::os::unix::net::SocketAddr;

        let t = Tree::new("bound");
        let (deep, top) = (t.inside.join("sub/a.sock"), t.inside.join("b.sock"));
        let by_descriptor = |addr: SocketAddr, name: &str| {
            let path = addr.as_pathname().unwrap();
            assert!(path.starts_with("/proc/thread-self/fd"), "{path:?}");
            assert_eq!(path.file_name(), Some(name.as_ref()));
        };
        giong::block_on(async {
            let bound = under(t.read_write(), || async {
                let listener = UnixListener::bind(&deep)?;
                assert_eq!(listener.local_addr()?.as_pathname(), Some(&*deep));
                let answering = UnixDatagram::bind(&top)?;
                assert_eq!(answering.local_addr()?.as_pathname(), Some(&*top));
                let asking = UnixDatagram::bind(t.inside.join("c.sock"))?;
                Ok((listener, answering, asking))
            });
            let (listener, answering, asking) = bound.await.unwrap();
            let g = Grant::builder("connects").connect_unix(&deep);
            under(g.connect_unix(&top).build().unwrap(), || async {
                let client = UnixStream::connect(&deep).await?;
                by_descriptor(client.peer_addr()?, "a.sock");
                drop((client, soon(listener.accept()).await?));
                asking.send_to(b"ask".to_vec(), &top).await.0?;
                let got = soon(answering.recv_from(Vec::with_capacity(8))).await;
                let (_, from) = got.0?;
                // Who answers by it would send to what is open by that number
                // here, or in its own process.
                let e = answering.send_to_addr(b"answer".to_vec(), &from).await.0;
                assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidInput);
                let e = answering.connect_addr(&from).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
                by_descriptor(from, "c.sock");
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Only the name of a socket has to fit in its address, of 80 bytes always.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_has_a_name_that_fits_however_long_its_path_is() {
        use giong::net::UnixListener;

        let t = Tree::new("long-name");
        let dir = t.inside.join("deep".repeat(20)).join("er".repeat(40));
        std::fs::create_dir_all(&dir).unwrap();
        giong::block_on(async {
            under(t.read_write(), || async {
                UnixListener::bind(dir.join("n".repeat(80)))?;
                let e = UnixListener::bind(dir.join("n".repeat(100))).err().unwrap();
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
                assert!(e.to_string().contains("up to 80 bytes"), "{e}");
                Ok(())
            })
            .await
            .unwrap();
        });
        assert!(dir.join("n".repeat(80)).exists());
    }

    /// A thread can have a table of descriptors of its own. The numbers in it
    /// are other files in that of the main thread.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_with_its_own_descriptors_binds_in_its_own_directory() {
        use giong::net::{UnixListener, UnixStream};

        // In a process of its own: ThreadSanitizer knows one table for each
        // process, and what another test closes would be this one's by the
        // number.
        let name = "a_thread_with_its_own_descriptors_binds_in_its_own_directory";
        if !in_a_process_of_its_own(name) {
            return;
        }
        // SAFETY: a thread that has no descriptor, and ends.
        let alone = || match unsafe { libc::unshare(libc::CLONE_FILES) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        };
        match std::thread::spawn(alone).join().unwrap() {
            // As by Docker's own seccomp profile.
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                eprintln!("left out: unshare(CLONE_FILES) is not allowed here");
                return;
            }
            may => may.unwrap(),
        }
        let t = Tree::new("own-table");
        let (alone, start) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let t = &t;
        std::thread::scope(|threads| {
            threads.spawn(move || {
                // SAFETY: this thread has no descriptor that others use yet.
                assert_eq!(unsafe { libc::unshare(libc::CLONE_FILES) }, 0);
                alone.send(()).unwrap();
                wait.recv().unwrap();
                let path = t.inside.join("sub/s");
                let g = Grant::builder("p").files(&t.inside, Access::ReadWrite);
                let g = g.connect_unix(t.base.join("elsewhere")).build().unwrap();
                giong::block_on(under(g, || async { UnixListener::bind(&path).map(drop) }))
                    .unwrap();
                assert!(path.exists());
                let listener = std::os::unix::net::UnixListener::bind(t.base.join("elsewhere"));
                let g = Grant::builder("p").connect_unix(t.base.join("elsewhere"));
                giong::block_on(under(g.build().unwrap(), || async {
                    UnixStream::connect(t.base.join("elsewhere"))
                        .await
                        .map(drop)
                }))
                .unwrap();
                listener.unwrap().accept().unwrap();
            });
            start.recv().unwrap();
            // What the main table has by the numbers that thread gets next.
            let outside = || std::fs::File::open(&t.outside).unwrap();
            let held: Vec<_> = std::iter::repeat_with(outside).take(64).collect();
            go.send(()).unwrap();
            held
        });
        t.check_outside();
    }

    /// The address of a send names the socket file by the number of a
    /// descriptor, which another file may have next. So a send that is dropped
    /// keeps that open until the kernel is done with the address.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dropped_send_keeps_its_socket_until_the_kernel_is_done() {
        use giong::net::UnixDatagram;
        use std::future::{poll_fn, Future};
        use std::os::unix::net as std_unix;
        use std::task::Poll;

        let t = Tree::new("dropped-send");
        let path = t.inside.join("full.sock");
        let _full = std_unix::UnixDatagram::bind(&path).unwrap();
        // With a long queue (`net.unix.max_dgram_qlen`) the send buffer of one
        // socket is used up first: it is full when a new one can send nothing.
        let mut fillers = Vec::new();
        loop {
            let filler = std_unix::UnixDatagram::unbound().unwrap();
            filler.set_nonblocking(true).unwrap();
            let sent = std::iter::repeat_with(|| filler.send_to(b"full", &path));
            let sent = sent.take_while(|r| r.is_ok()).count();
            fillers.push(filler);
            if sent == 0 {
                break;
            }
        }
        // Descriptors of the file, not of the socket bound there.
        let open = || {
            let fds = std::fs::read_dir("/proc/self/fd").unwrap();
            fds.filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
                .filter(|p| *p == path)
                .count()
        };
        // Once the kernel is done, which on epoll it is by now.
        let closed = || async {
            let give_up = std::time::Instant::now() + Duration::from_secs(60);
            while giong::driver_kind() == giong::DriverKind::IoUring && open() != 0 {
                assert!(std::time::Instant::now() < give_up, "still open");
                giong::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(open(), 0);
        };
        giong::block_on(async {
            let g = Grant::builder("sends").connect_unix(&path);
            under(g.build().unwrap(), || async {
                let socket = UnixDatagram::unbound()?;
                let mut send = Box::pin(socket.send_to(b"late".to_vec(), &path));
                let begun = poll_fn(|cx| Poll::Ready(send.as_mut().poll(cx).is_pending()));
                assert!(begun.await);
                assert_eq!(open(), 1);
                drop(send);
                if giong::driver_kind() == giong::DriverKind::IoUring {
                    assert_eq!(open(), 1, "closed while the kernel may use its number");
                }
                closed().await;
                // One that waits for room, between two tries or, on a busy
                // machine, in one.
                let mut send = Box::pin(socket.send_to(b"late".to_vec(), &path));
                let wait = Duration::from_millis(5);
                assert!(giong::time::timeout(wait, &mut send).await.is_err());
                assert_eq!(open(), 1);
                drop(send);
                closed().await;
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Where the path of a bind ends in `.` or `..` there is a directory, and
    /// so no socket is made: not in it, under a name of its own, either.
    #[test]
    fn a_bind_at_a_path_that_ends_in_dots_makes_no_socket() {
        #[cfg(target_os = "linux")]
        use giong::net::UnixDatagram;
        use giong::net::UnixListener;

        let t = Tree::new("bind-dots");
        let listing = || {
            let mut there = Vec::new();
            for dir in [&t.base, &t.inside, &t.inside.join("sub")] {
                let all = std::fs::read_dir(dir).unwrap();
                there.extend(all.map(|e| e.unwrap().path()));
            }
            there.sort();
            there
        };
        let before = listing();
        giong::block_on(under(t.read_write(), || async {
            for end in [".", "./", "..", "sub/.", "sub/..", "sub/../", "sub/../.."] {
                let path = t.inside.join(end);
                // As without a grant (macOS has other errors for some).
                let there = std::os::unix::net::UnixListener::bind(&path).unwrap_err();
                let used = io::ErrorKind::AddrInUse;
                assert!(there.kind() == used || cfg!(not(target_os = "linux")));
                let bound = UnixListener::bind(&path).and_then(|l| l.local_addr());
                let bound = bound.unwrap_err().kind();
                // Where a path is taken by its text, most of these are the
                // granted directory itself or the one above it, and neither
                // is in the granted one.
                let refused = cfg!(not(target_os = "linux")) && end != "sub/.";
                let refused = refused && bound == io::ErrorKind::PermissionDenied;
                assert!(bound == used || refused, "{end}: {bound}");
                #[cfg(target_os = "linux")]
                {
                    let bound = UnixDatagram::bind(&path).and_then(|s| s.local_addr());
                    assert_eq!(bound.unwrap_err().kind(), used, "{end}");
                }
                assert_eq!(listing(), before, "{end}");
            }
            // Dots on the way are like those of every path: the address is
            // the one where the socket is.
            let there = t.inside.join("s.sock");
            let bound = UnixListener::bind(t.inside.join("sub/.././s.sock"))?;
            assert_eq!(bound.local_addr()?.as_pathname(), Some(&*there));
            assert!(there.exists());
            Ok(())
        }))
        .unwrap();
        t.check_outside();
    }

    /// The path a rule names is one socket, not whatever is put there: work
    /// under another grant that may write to its directory moves a link to
    /// another one onto it.
    #[test]
    fn a_link_moved_onto_a_granted_socket_leads_nowhere() {
        #[cfg(target_os = "linux")]
        use giong::net::UnixDatagram;
        use giong::net::UnixStream;
        use std::os::unix::net as std_unix;

        let t = Tree::new("unix-link");
        let other = std_unix::UnixListener::bind(t.outside.join("other.sock")).unwrap();
        other.set_nonblocking(true).unwrap();
        let inbox = std_unix::UnixDatagram::bind(t.outside.join("inbox.sock")).unwrap();
        inbox.set_nonblocking(true).unwrap();
        let (app, log) = (&t.inside.join("app.sock"), &t.inside.join("log.sock"));
        symlink("../outside/other.sock", t.inside.join("to-other")).unwrap();
        symlink("../outside/inbox.sock", t.inside.join("to-inbox")).unwrap();
        let build = || {
            let g = Grant::builder("connects").connect_unix(app);
            g.connect_unix(log).build()
        };
        let connects = build().unwrap();
        giong::block_on(async {
            let plant = async {
                fs::rename(t.inside.join("to-other"), app).await?;
                fs::rename(t.inside.join("to-inbox"), log).await
            };
            under(t.read_write(), || plant).await.unwrap();
            let attack = async {
                let e = refused(UnixStream::connect(app).await).to_string();
                assert!(e.contains("goes through a symbolic link"), "{e}");
                #[cfg(target_os = "linux")]
                {
                    let datagram = UnixDatagram::unbound()?;
                    refused(datagram.connect(log));
                    refused(datagram.send_to(b"out".to_vec(), log).await.0);
                }
                // It says no more to a grant that is built inside.
                let e = build().unwrap_err().to_string();
                assert!(e.contains("app.sock is a symbolic link"), "{e}");
                assert!(!e.contains("other.sock"), "{e}");
                Ok(())
            };
            under(connects, || attack).await.unwrap();
        });
        // Nor does the next grant of the kind follow it, as one per request is.
        assert_eq!(error::code(&build().unwrap_err()), Some(Code::GrantInvalid));
        let e = other.accept().expect_err("something connected");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        let e = inbox.recv(&mut [0; 8]).expect_err("a datagram was sent");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    }

    /// The directory of a rule was moved, and another took its place: a socket
    /// appears in neither the other nor by its name.
    #[test]
    fn a_socket_is_not_bound_where_its_directory_was() {
        use giong::net::UnixListener;

        let t = Tree::new("unix-replaced");
        let (dir, moved) = (t.base.join("a"), t.base.join("b"));
        std::fs::create_dir(&dir).unwrap();
        let grant = Grant::builder("a")
            .files(&dir, Access::ReadWrite)
            .build()
            .unwrap();
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let bind = async { Ok(UnixListener::bind(dir.join("s.sock"))) };
        let bound = giong::block_on(under(grant, || bind)).unwrap();
        assert!(!dir.join("s.sock").exists(), "{bound:?}");
        assert_eq!(moved.join("s.sock").exists(), bound.is_ok(), "{bound:?}");
    }

    /// A rule names no path through a link, and says where the link leads:
    /// `/run/app.sock` for `/var/run/app.sock`.
    #[test]
    fn a_rule_with_a_link_says_where_that_leads() {
        use giong::net::{UnixListener, UnixStream};

        let t = Tree::new("through");
        symlink("outside", t.base.join("run")).unwrap();
        symlink("outside/dir/app.sock", t.base.join("log")).unwrap();
        let real = t.outside.join("dir/app.sock");
        let fix = |g: grant::GrantBuilder, link: &str| {
            let e = g.build().unwrap_err();
            assert_eq!(error::code(&e), Some(Code::GrantInvalid), "{e}");
            let (e, link) = (e.to_string(), t.base.join(link));
            let why = format!("{} is a symbolic link", link.display());
            assert!(e.contains(&why), "{e}");
            let (_, fix) = e.split_once("Fix: write where it leads: `").unwrap();
            let (rule, _) = fix.split_once('`').unwrap();
            Grant::builder("fixed").rules(rule).build().unwrap()
        };
        let connects = |path| Grant::builder("one").connect_unix(t.base.join(path));
        giong::block_on(async {
            // The socket need not be there.
            let early = fix(connects("run/dir/app.sock"), "run");
            let listener = UnixListener::bind(&real).unwrap();
            for g in [
                early,
                fix(connects("run/dir/app.sock"), "run"),
                fix(connects("log"), "log"),
            ] {
                assert_eq!(g.rules(), format!("connect_unix {}\n", real.display()));
                let work = async {
                    let client = UnixStream::connect(&real).await?;
                    drop((client, soon(listener.accept()).await?));
                    // As the rule of a file, it is no rule for the link.
                    refused(UnixStream::connect(t.base.join("log")).await);
                    Ok(())
                };
                under(g, || work).await.unwrap();
            }
            let files = Grant::builder("dir").files(t.base.join("run/dir"), Access::ReadOnly);
            let g = fix(files, "run");
            let dir = t.outside.join("dir");
            assert_eq!(g.rules(), format!("files {} read-only\n", dir.display()));
            under(g, || fs::metadata(&dir)).await.unwrap();
        });
        // One that leads nowhere has no rule in its place.
        symlink("nowhere", t.base.join("dangling")).unwrap();
        let g = Grant::builder("one").files(t.base.join("dangling"), Access::ReadOnly);
        let e = g.build().unwrap_err().to_string();
        assert!(e.contains("Fix: write a path without links"), "{e}");
    }

    /// An abstract address is no path, so no rule covers it: not one for
    /// the directory the process is in.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_unix_address_is_never_granted() {
        use giong::net::{UnixDatagram, UnixListener, UnixStream};
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net as std_unix;

        let name = format!("giong-escape-{}", std::process::id());
        let addr = std_unix::SocketAddr::from_abstract_name(name).unwrap();
        let free = format!("giong-free-{}", std::process::id());
        let nul = PathBuf::from(format!("\0{free}"));
        let free = std_unix::SocketAddr::from_abstract_name(free).unwrap();
        let taken = std_unix::UnixListener::bind_addr(&addr).unwrap();
        taken.set_nonblocking(true).unwrap();
        let _one = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::current_dir().unwrap();
        let t = Tree::new("abstract");
        std::env::set_current_dir(&t.inside).unwrap();
        giong::block_on(async {
            let g = Grant::builder("here").files(&t.inside, Access::ReadWrite);
            under(g.build().unwrap(), || async {
                // Nor does the refusal advise one that there is not.
                let e = refused(UnixListener::bind_addr(&free)).to_string();
                let said = "grant \"here\" refused to bind a Unix socket at an \
                                abstract Unix address: it is no file, so no rule can name it";
                assert!(e.contains(said) && !e.contains("add ."), "{e}");
                // A path that starts with a NUL is such an address too.
                refused(UnixListener::bind(&nul));
                refused(UnixDatagram::bind(&nul));
                refused(UnixStream::connect(&nul).await);
                refused(UnixDatagram::bind_addr(&free));
                refused(UnixStream::connect_addr(&addr).await);
                let datagram = UnixDatagram::unbound()?;
                refused(datagram.connect_addr(&addr));
                refused(datagram.send_to_addr(b"out".to_vec(), &addr).await.0);
                Ok(())
            })
            .await
            .unwrap();
        });
        let e = taken.accept().expect_err("something connected");
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        std::env::set_current_dir(home).unwrap();
        // Nobody bound it.
        drop(std_unix::UnixListener::bind_addr(&free).unwrap());
    }

    /// Building a grant looks at the directories it names: under another
    /// grant it says nothing of what is outside.
    #[test]
    fn a_grant_built_under_another_sees_no_more_of_the_files() {
        let tree = Tree::new("build");
        let build = |dir: PathBuf| {
            Grant::builder("inner")
                .files(dir, Access::ReadOnly)
                .build()
                .map(drop)
        };
        giong::block_on(async {
            under(tree.read_write(), || async {
                let there = refused(build(tree.outside.join("dir")));
                let missing = refused(build(tree.outside.join("no-such")));
                let same = |e: io::Error, name| e.to_string().replace(name, "X");
                assert_eq!(same(there, "outside/dir"), same(missing, "outside/no-such"));
                refused(build(tree.outside.join("victim.txt")));
                // A link in the granted directory is named, not where it leads.
                let link = build(tree.inside.join("out/dir")).unwrap_err();
                assert_eq!(error::code(&link), Some(Code::GrantInvalid), "{link}");
                let link = link.to_string();
                assert!(link.contains("inside/out is a symbolic link"), "{link}");
                assert!(!link.contains("outside"), "{link}");
                // A rule has no `..`, wherever that leads.
                let up = build(tree.inside.join("../outside")).unwrap_err();
                assert_eq!(error::code(&up), Some(Code::GrantInvalid), "{up}");
                build(tree.inside.join("sub")).unwrap();
                let e = build(tree.inside.join("no-such")).unwrap_err();
                assert_ne!(error::code(&e), Some(Code::GrantDenied), "{e}");
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// What giong does where a path leads (building a grant, the files and
    /// sockets of the companion crates) says and does the same whatever is at
    /// a path no grant covers: nothing of what exists, or of where a link
    /// leads.
    #[test]
    fn a_refusal_says_nothing_of_what_is_there() {
        let tree = Tree::new("told");
        let hidden = tree.base.join("hidden");
        std::fs::create_dir_all(hidden.join("a-dir/secret-4711")).unwrap();
        std::fs::write(hidden.join("a-file"), b"").unwrap();
        symlink("a-dir/secret-4711", hidden.join("a-link")).unwrap();
        let names = ["a-dir", "a-file", "a-link", "no-one"];
        let forms = ["X", "X/..", "X/../k", "X/k", "X/k/../..", "X/k/.."];
        let to = |form: &str, name| hidden.join(form.replace('X', name));

        type Does = fn(&Path) -> io::Result<()>;
        let does: [Does; 4] = [
            |path| {
                let g = Grant::builder("inner").files(path, Access::ReadOnly);
                g.build().map(drop)
            },
            |path| giong::companion::granted_file(path).map(drop),
            |path| giong::companion::EntryAt::new(path, "create").map(drop),
            |path| giong::companion::EntryAt::new(path, "create")?.with(|_| Ok(())),
        ];
        giong::block_on(async {
            let g = Grant::builder("tells nothing").files(&tree.inside, Access::ReadWrite);
            let work = async {
                for (n, does) in does.iter().enumerate() {
                    for form in forms {
                        let told = names.map(|name| {
                            let e = does(&to(form, name)).unwrap_err();
                            // A rule has no `..`, wherever that leads.
                            let code = match n == 0 && form.contains("..") {
                                true => Code::GrantInvalid,
                                false => Code::GrantDenied,
                            };
                            assert_eq!(error::code(&e), Some(code), "{e}");
                            let e = e.to_string();
                            assert!(!e.contains("secret-4711"), "{e}");
                            e.replace(name, "X")
                        });
                        assert!(told.iter().all(|e| *e == told[0]), "{n}: {told:#?}");
                    }
                }
                // Nor by what is allowed: `..` is taken by the path's text.
                for name in names {
                    let back = |to: &str| hidden.join(name).join("../../inside").join(to);
                    does[1](&back("in.txt")).unwrap();
                    does[3](&back("new")).unwrap();
                }
                Ok(())
            };
            under(g.build().unwrap(), || work).await.unwrap();
        });
        // The journal, which granted work may read too, has the paths as they
        // were given.
        #[cfg(feature = "unstable-grants")]
        for d in grant::recent_decisions() {
            if &*d.grant == "tells nothing" {
                assert!(!d.target.contains("secret-4711"), "{d:?}");
            }
        }
    }

    /// What is at a path that a grant lets nobody connect to cannot be found
    /// out by a rule for it either.
    #[test]
    fn a_socket_rule_built_under_a_grant_says_nothing_of_what_is_there() {
        use giong::net::{UnixListener, UnixStream};

        let t = Tree::new("unix-told");
        let real = t.outside.join("dir/app.sock");
        let link = t.base.join("link");
        symlink(&real, &link).unwrap();
        let inner = |path: &Path| Grant::builder("inner").connect_unix(path).build();
        giong::block_on(async {
            let listener = UnixListener::bind(&real).unwrap();
            let work = async {
                // A socket, a link to it, a directory, and nothing.
                for path in [&real, &link, &t.outside, &t.outside.join("none")] {
                    let work = async { Ok(refused(UnixStream::connect(path).await)) };
                    let e = under(inner(path)?, || work).await?;
                    assert!(e.to_string().contains("grant \"nothing\" refused"), "{e}");
                }
                Ok(())
            };
            under(nothing(), || work).await.unwrap();

            let around = Grant::builder("around").connect_unix(&real).build();
            let work = async {
                let work = async {
                    let client = UnixStream::connect(&real).await?;
                    drop((client, soon(listener.accept()).await?));
                    Ok::<_, io::Error>(())
                };
                under(inner(&real)?, || work).await
            };
            under(around.unwrap(), || work).await.unwrap();
        });
        std::fs::remove_file(&real).unwrap();
        t.check_outside();
    }

    /// A runtime started on a lane thread records to files, and replays
    /// one, for the code that starts it.
    #[cfg(feature = "unstable-record")]
    #[test]
    fn a_runtime_records_only_where_the_grant_allows() {
        use giong::record::Recording;
        let tree = Tree::new("record");
        symlink("../outside/made", tree.inside.join("dangling")).unwrap();
        std::fs::create_dir(tree.inside.join("planted")).unwrap();
        let file = tree.inside.join("planted/worker-0.giongrec");
        symlink("../../outside/victim.txt", file).unwrap();
        // A link of the file's name that leads nowhere yet: followed, it
        // would make the file it names.
        std::fs::create_dir(tree.inside.join("to-be")).unwrap();
        let file = tree.inside.join("to-be/worker-0.giongrec");
        symlink("../../outside/made", file).unwrap();
        let (inside, outside) = (tree.inside.clone(), tree.outside.clone());
        let work = move || {
            let record = |dir: PathBuf| giong::Builder::new().record(dir).block_on(async {});
            refused(record(outside.join("dir")));
            refused(record(outside.join("new/dir")));
            refused(record(inside.join("out/dir")));
            refused(record(inside.join("dangling")));
            refused(record(inside.join("planted")));
            refused(record(inside.join("to-be")));
            // Told alike, whatever is there.
            let told = |e: io::Error, name| e.to_string().replace(name, "X");
            let there = refused(record(outside.join("dir/..")));
            let missing = refused(record(outside.join("none/..")));
            assert_eq!(told(there, "outside/dir"), told(missing, "outside/none"));
            // For the system the first leads nowhere, and the second to a
            // directory outside: `..` is taken by the path's text.
            for by_text in ["out/none/../../a", "out/dir/../../a"] {
                record(inside.join(by_text)).unwrap();
            }
            record(inside.join("new/dir")).unwrap();
            let made = inside.join("new/dir/worker-0.giongrec");
            Recording::open(&made).unwrap();
            let replay = |file: PathBuf| giong::Builder::new().replay(file).block_on(async {});
            replay(made).unwrap();
            refused(replay(outside.join("victim.txt")));
            refused(replay(inside.join("file")));
            refused(Recording::open(outside.join("victim.txt")).map(drop));
        };
        giong::block_on(under(tree.read_write(), || async {
            giong::spawn_blocking(work).await.unwrap();
            Ok(())
        }))
        .unwrap();
        tree.check_outside();
    }

    /// The same with the directory swapped for a link and back meanwhile:
    /// no recording is written, and none read, outside.
    #[cfg(all(target_os = "linux", feature = "unstable-record"))]
    #[test]
    fn a_recording_during_a_swap_stays_where_it_is_granted() {
        use giong::record::Recording;
        let t = Tree::new("record-swap");
        let (flip, other) = (t.inside.join("flip"), t.inside.join("other"));
        std::fs::create_dir_all(flip.join("dir")).unwrap();
        symlink("../outside", &other).unwrap();
        let record = |dir: PathBuf| giong::Builder::new().record(dir).block_on(async {});
        record(flip.clone()).unwrap();
        let file = "worker-0.giongrec";
        // Reading it would say that it is no recording.
        std::fs::write(t.outside.join(file), b"outside").unwrap();
        let swapper = Swapper::new(&flip, &other);
        let work = move || {
            let (mut read, mut written) = (0, 0);
            while read < 1000 || swapper.swaps() < 1000 {
                match Recording::open(flip.join(file)) {
                    Ok(_) => read += 1,
                    Err(e) => assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}"),
                }
            }
            while written < 100 {
                match record(flip.join("dir")) {
                    Ok(()) => written += 1,
                    Err(e) => assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}"),
                }
            }
        };
        giong::block_on(under(t.read_write(), || async {
            giong::spawn_blocking(work).await.unwrap();
            Ok(())
        }))
        .unwrap();
        std::fs::remove_file(t.outside.join(file)).unwrap();
        t.check_outside();
    }

    /// A path that goes through one granted directory to another is allowed
    /// by what it names, whichever rule comes first.
    #[test]
    fn the_order_of_file_rules_does_not_matter() {
        let t = Tree::new("order");
        let (d, sub) = (&t.inside, t.inside.join("sub"));
        let one = || Grant::builder("two rules");
        let grants = [
            one()
                .files(&sub, Access::ReadWrite)
                .files(d, Access::ReadOnly),
            one()
                .files(d, Access::ReadOnly)
                .files(&sub, Access::ReadWrite),
        ];
        giong::block_on(async {
            for g in grants {
                let work = async {
                    assert_eq!(fs::read(d.join("in.txt")).await?, b"in");
                    assert_eq!(fs::read(d.join("sub/../in.txt")).await?, b"in");
                    assert_eq!(fs::read(d.join("sub/../sub/deep.txt")).await?, b"deep");
                    fs::write(d.join("sub/../sub/new.txt"), b"new".to_vec()).await?;
                    // The other directory is for reading, and what is around
                    // both for nothing.
                    refused(fs::write(d.join("sub/../new.txt"), b"new".to_vec()).await);
                    refused(fs::read(d.join("sub/../../outside/victim.txt")).await);
                    refused(fs::read(d.join("sub/../out/victim.txt")).await);
                    Ok::<_, io::Error>(())
                };
                let g = g.build().unwrap();
                under(g, || work).await.unwrap();
            }
        });
        t.check_outside();
    }

    /// A hard link is the file, under one more name, and nothing tells it
    /// apart: a file of outside that somebody linked into the granted
    /// directory is in it. Granted code cannot make such a link through
    /// giong, which has no operation for it.
    #[test]
    fn a_hard_link_made_before_is_a_file_of_the_directory() {
        let t = Tree::new("hard-link");
        std::fs::hard_link(t.outside.join("victim.txt"), t.inside.join("hard")).unwrap();
        giong::block_on(async {
            under(t.read_write(), || async {
                assert_eq!(fs::read(t.inside.join("hard")).await?, b"victim");
                // Removing the name leaves the file outside.
                fs::remove_file(t.inside.join("hard")).await
            })
            .await
            .unwrap();
        });
        t.check_outside();
    }
}

/// A rule for a program names one program by its path, and gives it the
/// environment of this process: every way to start one asks.
#[cfg(target_os = "linux")]
#[test]
fn a_granted_program_is_the_one_at_its_path() {
    use giong::process::Command;
    let dir = std::env::temp_dir().join(format!("giong-escape-{}-run", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let sh = &dir.join("bin/sh");
    std::os::unix::fs::symlink("/bin/sh", sh).unwrap();
    let other = dir.clone();
    giong::block_on(async move {
        let grant = Grant::builder("run").run(sh).build().unwrap();
        let audit = Grant::builder("audit").audit().build().unwrap();
        under(grant.clone(), || async {
            let bin = dir.join("bin");
            refused(Command::new(sh).env("LD_PRELOAD", "x").spawn().map(drop));
            #[cfg(feature = "unstable-grants")]
            {
                let stats = grant.stats();
                assert_eq!((stats.allowed, stats.refused), (0, 1));
            }
            refused(Command::new(sh).envs([("PATH", &bin)]).status().await);
            refused(Command::new(sh).env("PATH", "").spawn().map(drop));
            let mut inner = Command::new(sh);
            inner.as_std_mut().env("PATH", &bin);
            refused(inner.output().await);
            let mut std = std::process::Command::new(sh);
            std.env("PATH", &bin);
            refused(Command::from(std).spawn().map(drop));
            // The same program by another name.
            refused(Command::new("sh").spawn().map(drop));
            refused(Command::new("bin/sh").current_dir(&dir).spawn().map(drop));
            refused(Command::new("/bin/sh").spawn().map(drop));

            let own = std::env::var_os("PATH").unwrap_or_default();
            let exits = |set: fn(&mut Command) -> &mut Command| {
                let mut command = Command::new(sh);
                set(command.args(["-c", "exit 7"]));
                async move { command.status().await.map(|s| s.code()) }
            };
            assert_eq!(exits(|c| c).await?, Some(7));
            assert_eq!(exits(|c| c.current_dir("/")).await?, Some(7));
            assert_eq!(exits(|c| c.env_clear()).await?, Some(7));
            assert_eq!(exits(|c| c.env_remove("PATH")).await?, Some(7));
            let mut same = Command::new(sh);
            same.args(["-c", "exit 7"]).env_clear().env("PATH", own);
            assert_eq!(same.status().await?.code(), Some(7));
            Ok(())
        })
        .await
        .unwrap();
        // An audit grant reports it and refuses nothing.
        under(audit, || async {
            let mut other = Command::new(sh);
            other.args(["-c", "exit 7"]).env("PATH", dir.join("bin"));
            assert_eq!(other.status().await?.code(), Some(7));
            Ok(())
        })
        .await
        .unwrap();
    });
    let _ = std::fs::remove_dir_all(&other);
}
