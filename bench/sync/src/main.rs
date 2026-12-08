//! giong::sync against tokio::sync: the same workloads on each runtime with
//! its own primitives. One worker each (a giong runtime of one worker, a
//! Tokio current-thread runtime); the `-xthread` workloads run two such
//! runtimes on two threads that share the primitive.
//!
//! `bench-sync <giong|tokio> <workload>` prints one CSV line:
//! `runtime,workload,ops,wall_ns,cpu_ns`. bench/sync.sh runs the matrix.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

fn cpu_ns() -> u64 {
    // SAFETY: getrusage only writes into the struct we pass.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let t = |tv: libc::timeval| tv.tv_sec as u64 * 1_000_000_000 + tv.tv_usec as u64 * 1000;
    t(u.ru_utime) + t(u.ru_stime)
}

/// A yield that both runtimes handle the same way: wake, then pending.
async fn plain_yield() {
    let mut done = false;
    std::future::poll_fn(|cx| {
        if done {
            std::task::Poll::Ready(())
        } else {
            done = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await
}

const UNCONTENDED: u64 = 4_000_000;
const CONTENDED: u64 = 400_000;
const CONTENDERS: u64 = 8;
const XTHREAD: u64 = 1_000_000;
const PINGPONG: u64 = 400_000;
const XPINGPONG: u64 = 100_000;
const SEM_TASKS: u64 = 64;
const SEM_PERMITS: usize = 8;
const FANOUT: u64 = 16;
const SENDS: u64 = 100_000;

#[derive(Clone, Copy, PartialEq)]
enum Rt {
    Giong,
    Tokio,
}

fn block_on<F: Future>(rt: Rt, f: F) -> F::Output {
    match rt {
        Rt::Giong => giong::block_on(f),
        Rt::Tokio => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f),
    }
}

/// Spawns on the current runtime (inside `block_on`).
fn spawn<F: Future<Output = ()> + 'static>(rt: Rt, f: F) -> Box<dyn Future<Output = ()> + Unpin> {
    match rt {
        Rt::Giong => {
            let h = giong::spawn(f);
            Box::new(Box::pin(async move { h.await.unwrap() }))
        }
        Rt::Tokio => {
            let h = tokio::task::spawn_local(f);
            Box::new(Box::pin(async move { h.await.unwrap() }))
        }
    }
}

/// Runs `f` on one worker; Tokio's `spawn_local` needs a `LocalSet`.
fn run<F: Future<Output = ()>>(rt: Rt, f: F) {
    match rt {
        Rt::Giong => giong::block_on(f),
        Rt::Tokio => {
            let local = tokio::task::LocalSet::new();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(local.run_until(f))
        }
    }
}

macro_rules! both {
    ($rt:expr, $giong:path, $tokio:path, |$p:ident| $body:expr) => {
        match $rt {
            Rt::Giong => {
                use $giong as $p;
                $body
            }
            Rt::Tokio => {
                use $tokio as $p;
                $body
            }
        }
    };
}

fn mutex(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let m = s::Mutex::new(0u64);
        run(rt, async {
            for _ in 0..UNCONTENDED {
                *m.lock().await += 1;
            }
        });
    });
    UNCONTENDED
}

fn mutex_contended(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let m = Arc::new(s::Mutex::new(0u64));
        run(rt, async move {
            let mut tasks = Vec::new();
            for _ in 0..CONTENDERS {
                let m = m.clone();
                tasks.push(spawn(rt, async move {
                    for _ in 0..CONTENDED / CONTENDERS {
                        let mut g = m.lock().await;
                        plain_yield().await; // held across the await: everyone queues
                        *g += 1;
                    }
                }));
            }
            for t in tasks {
                t.await;
            }
        });
    });
    CONTENDED
}

fn mutex_xthread(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let m = Arc::new(s::Mutex::new(0u64));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    run(rt, async move {
                        for _ in 0..XTHREAD / 2 {
                            *m.lock().await += 1;
                        }
                    })
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
    });
    XTHREAD
}

fn rwlock_read(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let l = s::RwLock::new(1u64);
        let mut sum = 0;
        run(rt, async {
            for _ in 0..UNCONTENDED {
                sum += *l.read().await;
            }
        });
        assert_eq!(sum, UNCONTENDED);
    });
    UNCONTENDED
}

fn semaphore(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let sem = s::Semaphore::new(1);
        run(rt, async {
            for _ in 0..UNCONTENDED {
                drop(sem.acquire().await.unwrap());
            }
        });
    });
    UNCONTENDED
}

fn semaphore_contended(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let sem = Arc::new(s::Semaphore::new(SEM_PERMITS));
        run(rt, async move {
            let mut tasks = Vec::new();
            for _ in 0..SEM_TASKS {
                let sem = sem.clone();
                tasks.push(spawn(rt, async move {
                    for _ in 0..CONTENDED / SEM_TASKS {
                        let _p = sem.acquire().await.unwrap();
                        plain_yield().await;
                    }
                }));
            }
            for t in tasks {
                t.await;
            }
        });
    });
    CONTENDED
}

fn notify_pingpong(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let ping = Arc::new(s::Notify::new());
        let pong = Arc::new(s::Notify::new());
        run(rt, async move {
            let (p, q) = (ping.clone(), pong.clone());
            let other = spawn(rt, async move {
                for _ in 0..PINGPONG {
                    p.notified().await;
                    q.notify_one();
                }
            });
            for _ in 0..PINGPONG {
                ping.notify_one();
                pong.notified().await;
            }
            other.await;
        });
    });
    PINGPONG
}

fn notify_xthread(rt: Rt) -> u64 {
    both!(rt, giong::sync, tokio::sync, |s| {
        let ping = Arc::new(s::Notify::new());
        let pong = Arc::new(s::Notify::new());
        let (p, q) = (ping.clone(), pong.clone());
        let other = std::thread::spawn(move || {
            run(rt, async move {
                for _ in 0..XPINGPONG {
                    p.notified().await;
                    q.notify_one();
                }
            })
        });
        run(rt, async move {
            for _ in 0..XPINGPONG {
                ping.notify_one();
                pong.notified().await;
            }
        });
        other.join().unwrap();
    });
    XPINGPONG
}

fn watch(rt: Rt) -> u64 {
    both!(rt, giong::sync::watch, tokio::sync::watch, |w| {
        let (tx, rx) = w::channel(0u64);
        run(rt, async move {
            let mut tasks = Vec::new();
            for _ in 0..FANOUT {
                let mut rx = rx.clone();
                tasks.push(spawn(rt, async move {
                    let mut last = 0;
                    while rx.changed().await.is_ok() {
                        let v = *rx.borrow_and_update();
                        assert!(v > last);
                        last = v;
                    }
                }));
            }
            drop(rx);
            for i in 1..=SENDS {
                let _ = tx.send(i);
                plain_yield().await; // let the receivers see each value
            }
            drop(tx);
            for t in tasks {
                t.await;
            }
        });
    });
    SENDS
}

fn broadcast(rt: Rt) -> u64 {
    both!(rt, giong::sync::broadcast, tokio::sync::broadcast, |b| {
        let (tx, rx) = b::channel::<u64>(1024);
        run(rt, async move {
            let mut tasks = Vec::new();
            for _ in 0..FANOUT {
                let mut rx = rx.resubscribe();
                tasks.push(spawn(rt, async move {
                    let mut n = 0;
                    loop {
                        match rx.recv().await {
                            Ok(_) => n += 1,
                            // Both name the end "closed"; anything else is a
                            // lag, which would make the runs incomparable.
                            Err(e) if e.to_string().contains("closed") => break,
                            Err(e) => panic!("a receiver lagged: {e}"),
                        }
                    }
                    assert_eq!(n, SENDS);
                }));
            }
            drop(rx);
            for i in 1..=SENDS {
                tx.send(i).unwrap();
                // Well inside the capacity and both runtimes' budget of 128
                // receives per turn, so no receiver lags.
                if i % 64 == 0 {
                    plain_yield().await;
                }
            }
            drop(tx);
            for t in tasks {
                t.await;
            }
        });
    });
    SENDS * FANOUT
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rt = match args.get(1).map(String::as_str) {
        Some("giong") => Rt::Giong,
        Some("tokio") => Rt::Tokio,
        _ => panic!("usage: bench-sync <giong|tokio> <workload>"),
    };
    let workload = args.get(2).expect("a workload").clone();
    // Warm the runtime up (thread-locals, first allocations).
    block_on(rt, async {});
    let (wall0, cpu0) = (Instant::now(), cpu_ns());
    let ops = match workload.as_str() {
        "mutex" => mutex(rt),
        "mutex-contended" => mutex_contended(rt),
        "mutex-xthread" => mutex_xthread(rt),
        "rwlock-read" => rwlock_read(rt),
        "semaphore" => semaphore(rt),
        "semaphore-contended" => semaphore_contended(rt),
        "notify-pingpong" => notify_pingpong(rt),
        "notify-xthread" => notify_xthread(rt),
        "watch" => watch(rt),
        "broadcast" => broadcast(rt),
        other => panic!("unknown workload {other}"),
    };
    let wall = wall0.elapsed().as_nanos();
    let cpu = cpu_ns() - cpu0;
    let name = if rt == Rt::Giong { "giong" } else { "tokio" };
    println!("{name},{workload},{ops},{wall},{cpu}");
}
